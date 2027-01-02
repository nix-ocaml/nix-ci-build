//! GitHub may deliver jobs before runs, and a delayed webhook may be older than
//! our latest REST response. Preserve terminal outcomes and exact job IDs.
use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{now, text, timestamp, valid_repository};
use crate::store;

pub(super) fn positive_id(value: &Value) -> Result<String> {
    match value {
        Value::Number(n) if matches!(n.as_u64(), Some(1..=9_007_199_254_740_991)) => {
            Ok(n.to_string())
        }
        Value::String(id)
            if !id.is_empty() && !id.starts_with('0') && id.bytes().all(|c| c.is_ascii_digit()) =>
        {
            Ok(id.clone())
        }
        _ => anyhow::bail!("Invalid GitHub ID"),
    }
}

fn attempt(value: &Value) -> Result<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| (1..=9_007_199_254_740_991).contains(n))
        .context("Invalid GitHub run attempt")
}

fn metadata(run: &Value) -> Result<Value> {
    let repo = &run["repository"];
    let name = text(&repo["full_name"]);
    ensure!(valid_repository(name), "Invalid GitHub repository");
    let pr = &run["pull_requests"][0];
    let mut meta = json!({
        "repository":name.to_ascii_lowercase(), "repositoryId":positive_id(&repo["id"])?,
        "runId": positive_id(&run["id"])?, "runAttempt": attempt(&run["run_attempt"])?,
        "workflow":text(&run["name"]), "branch":text(&run["head_branch"]),
        "headSha":text(&run["head_sha"]), "title":text(&run["display_title"]),
        "actor":text(&run["actor"]["login"]), "runUrl":text(&run["html_url"]),
        "commitMessage":text(&run["head_commit"]["message"]), "eventName":text(&run["event"]),
        "startedAtMs":timestamp(&run["run_started_at"]), "pullRequestNumber":pr["number"], "baseSha":pr["base"]["sha"]
    });
    meta.as_object_mut()
        .unwrap()
        .retain(|_, v| !v.is_null() && v != "");
    store::normalize_run(&meta)
}

pub(super) fn job(raw: &Value) -> Result<Value> {
    let check_id = text(&raw["check_run_url"])
        .rsplit_once("/check-runs/")
        .map(|(_, id)| id)
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or("");
    let labels: Vec<_> = raw["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let steps: Vec<_> = raw["steps"].as_array().into_iter().flatten().map(|step| {
        json!({
            "number": step["number"].as_i64().or_else(|| text(&step["number"]).parse().ok()),
            "name":text(&step["name"]), "status":text(&step["status"]), "conclusion":text(&step["conclusion"]),
            "startedAt":timestamp(&step["started_at"]), "completedAt":timestamp(&step["completed_at"])
        })
    }).collect();
    Ok(json!({
        "id":positive_id(&raw["id"])?, "checkRunId":check_id, "name":text(&raw["name"]),
        "status":text(&raw["status"]), "conclusion":text(&raw["conclusion"]), "url":text(&raw["html_url"]),
        "runnerName":text(&raw["runner_name"]), "runnerGroupName":text(&raw["runner_group_name"]),
        "labels":labels, "createdAt":timestamp(&raw["created_at"]), "startedAt":timestamp(&raw["started_at"]),
        "completedAt":timestamp(&raw["completed_at"]), "steps":steps,
    }))
}

pub(super) fn normalize(
    raw: &Value,
    source: &str,
    jobs: Vec<Value>,
    truncated: bool,
) -> Result<Value> {
    let meta = metadata(raw)?;
    let linked = raw["pull_requests"]
        .as_array()
        .filter(|prs| prs.len() == 1)
        .map(|prs| &prs[0])
        .unwrap_or(&Value::Null);
    let head_repo = &raw["head_repository"]["id"];
    let verified = !linked.is_null()
        && !head_repo.is_null()
        && linked["head"]["sha"] == raw["head_sha"]
        && linked["head"]["repo"]["id"] == *head_repo
        && linked["base"]["repo"]["id"] == raw["repository"]["id"];
    let mut snapshot = json!({
        "source":source, "metadata":meta, "fetchedAt":now(), "jobsTruncated":truncated,
        "run":{
            "id":meta["runId"], "attempt":meta["runAttempt"], "status":text(&raw["status"]),
            "conclusion":text(&raw["conclusion"]), "url":text(&raw["html_url"]),
            "createdAt":timestamp(&raw["created_at"]), "startedAt":timestamp(&raw["run_started_at"]),
            "updatedAt":timestamp(&raw["updated_at"]), "headSha":text(&raw["head_sha"]),
            "verifiedPullRequest":verified, "baseBranch":text(&linked["base"]["ref"]),
            "headBranch":text(&raw["head_branch"]), "event":text(&raw["event"])
        }
    });
    snapshot["jobs"] = Value::Array(jobs);
    if !head_repo.is_null() {
        snapshot["run"]["headRepositoryId"] = positive_id(head_repo)?.into();
    }
    if source == "api"
        && raw["referenced_workflows"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|workflow| {
                text(&workflow["path"])
                    .starts_with("nix-ocaml/nix-ci-build-action/.github/workflows/build.yml@")
            })
    {
        snapshot["usesAction"] = true.into();
    }
    Ok(snapshot)
}

fn webhook(event: &str, payload: &Value) -> Result<Option<Value>> {
    ensure!(payload.is_object(), "Invalid GitHub webhook payload");
    let action = text(&payload["action"]);
    let repo = &payload["repository"];
    let (run, jobs) = match (event, action) {
        ("workflow_run", "requested" | "in_progress" | "completed") => {
            let mut run = payload["workflow_run"].clone();
            ensure!(run.is_object(), "Invalid GitHub workflow run");
            let repo_id = &run["repository"]["id"];
            ensure!(
                repo_id.is_null() || positive_id(repo_id)? == positive_id(&repo["id"])?,
                "Webhook contains conflicting repository identities"
            );
            run["repository"] = repo.clone();
            if text(&run["status"]).is_empty() {
                run["status"] = action.into();
            }
            (run, vec![])
        }
        ("workflow_job", "queued" | "waiting" | "in_progress" | "completed") => {
            let raw = &payload["workflow_job"];
            let mut job = job(raw)?;
            if job["status"] == "" {
                job["status"] = action.into();
            }
            let id = positive_id(&raw["run_id"])?;
            let name = text(&repo["full_name"]);
            // A terminal job alone cannot establish the workflow outcome.
            let status = if matches!(action, "queued" | "waiting") {
                "queued"
            } else {
                "in_progress"
            };
            (
                json!({
                    "id":id, "run_attempt":attempt(&raw["run_attempt"])?, "repository":repo,
                    "name":raw["workflow_name"], "head_sha":raw["head_sha"], "head_branch":raw["head_branch"],
                    "html_url":format!("https://github.com/{name}/actions/runs/{id}"), "status":status
                }),
                vec![job],
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(normalize(&run, "webhook", jobs, true)?))
}

fn rank(record: &Value) -> (u8, i64) {
    let state = match text(&record["status"]) {
        "completed" => 3,
        "in_progress" | "running" => 2,
        "" => 0,
        _ => 1,
    };
    let time = ["updatedAt", "completedAt", "startedAt"]
        .iter()
        .find_map(|key| record[*key].as_i64())
        .unwrap_or_default();
    (state, time)
}

fn merge_record(mut old: Value, mut new: Value) -> Value {
    if !old.is_object() {
        return new;
    }
    if !new.is_object() {
        return old;
    }
    let (state, time) = rank(&new);
    let (previous, observed) = rank(&old);
    let steps = (old["steps"].is_array() || new["steps"].is_array()).then(|| {
        let mut steps = merge_entries(old["steps"].take(), new["steps"].take(), "number");
        steps.sort_by_key(|s| s["number"].as_i64().unwrap_or_default());
        steps
    });
    if state < previous || (state == previous && time != 0 && observed > time) {
        std::mem::swap(&mut old, &mut new);
    }
    if let Value::Object(fields) = new {
        old.as_object_mut()
            .unwrap()
            .extend(fields.into_iter().filter(|(_, v)| !v.is_null() && v != ""));
    }
    if let Some(steps) = steps {
        old["steps"] = Value::Array(steps);
    }
    old
}

fn merge_entries(old: Value, new: Value, key: &str) -> Vec<Value> {
    let mut entries = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for list in [old, new] {
        let Value::Array(items) = list else { continue };
        for item in items {
            let id = item[key]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| item[key].to_string());
            if let Some(&pos) = index.get(&id) {
                entries[pos] = merge_record(std::mem::take(&mut entries[pos]), item);
            } else {
                index.insert(id, entries.len());
                entries.push(item);
            }
        }
    }
    entries
}

fn merge(mut existing: Value, mut incoming: Value) -> Result<Value> {
    ensure!(
        existing.is_object() && incoming.is_object(),
        "Invalid GitHub snapshot"
    );
    let incomplete = incoming["source"] == "webhook"
        || incoming["run"]["status"] != "completed"
        || incoming["jobsTruncated"] == true
        || incoming["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|job| job["status"] != "completed");
    let jobs = merge_entries(existing["jobs"].take(), incoming["jobs"].take(), "id");
    let run = merge_record(existing["run"].take(), incoming["run"].take());
    let Value::Object(fields) = incoming else {
        anyhow::bail!("Invalid GitHub snapshot")
    };
    existing
        .as_object_mut()
        .context("Invalid stored GitHub snapshot")?
        .extend(fields);
    existing["run"] = run;
    existing["jobs"] = Value::Array(jobs);
    existing["needsReconcile"] = incomplete.into();
    Ok(existing)
}

// The caller owns the transaction, including any delivery receipt and revision.
pub fn update_snapshot(db: &Connection, key: &str, snapshot: &Value) -> Result<bool> {
    let old: Option<String> = db
        .query_row("SELECT snapshot FROM github WHERE run_key=?", [key], |r| {
            r.get(0)
        })
        .optional()?;
    let current = old
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_else(|| json!({}));
    let merged = merge(current, snapshot.clone())?;
    let encoded = crate::canonical(&merged);
    ensure!(
        encoded.len() <= 4 * 1024 * 1024,
        "GitHub snapshot exceeds 4 MiB"
    );
    if old.as_deref() == Some(encoded.as_str()) {
        return Ok(false);
    }
    let at = now();
    db.execute("INSERT INTO github(run_key,snapshot,updated_at) VALUES (?,?,?)
                ON CONFLICT(run_key) DO UPDATE SET snapshot=excluded.snapshot,updated_at=excluded.updated_at",
         params![key, encoded, at])?;
    db.execute(
        "UPDATE runs SET updated_at=? WHERE run_key=?",
        params![at, key],
    )?;
    Ok(true)
}

/// Caller supplies the original identity for REST updates. GitHub renames may
/// change its name but may never change the repository ID or workflow attempt.
pub(super) fn save(db: &Connection, identity: &Value, snapshot: &Value) -> Result<(String, bool)> {
    let meta = &snapshot["metadata"];
    ensure!(
        identity["repositoryId"].is_null() || identity["repositoryId"] == meta["repositoryId"],
        "GitHub snapshot belongs to a different repository"
    );
    ensure!(
        identity["runId"] == snapshot["run"]["id"]
            && identity["runAttempt"] == snapshot["run"]["attempt"]
            && identity["runId"] == meta["runId"]
            && identity["runAttempt"] == meta["runAttempt"],
        "GitHub snapshot belongs to a different workflow attempt"
    );
    let (key, changed) = store::upsert_run(db, meta, true)?;
    let changed = update_snapshot(db, &key, snapshot)? || changed;
    if changed {
        store::bump(db, &key)?;
    }
    Ok((key, changed))
}

/// Called by the authenticated webhook handler, inside one write transaction.
/// The durable receipt contains a digest, never the webhook body.
pub fn ingest(db: &Connection, event: &str, delivery_id: &str, payload: &Value) -> Result<Value> {
    ensure!(
        !event.is_empty()
            && event.len() <= 128
            && !delivery_id.is_empty()
            && delivery_id.len() <= 256,
        "Invalid webhook identity"
    );
    let incoming = webhook(event, payload)?;
    let digest = crate::digest(crate::canonical(payload));
    let previous = db
        .query_row(
            "SELECT event,digest,run_key FROM github_deliveries WHERE id=?",
            [delivery_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let (key, changed, duplicate) = if let Some((kind, hash, key)) = previous {
        ensure!(
            kind == event && hash == digest,
            "Conflicting webhook delivery"
        );
        (key, false, true)
    } else {
        let (key, changed) = if let Some(snapshot) = incoming.as_ref() {
            let (key, changed) = save(db, &snapshot["metadata"], snapshot)?;
            (Some(key), changed)
        } else {
            (None, false)
        };
        db.execute(
            "INSERT INTO github_deliveries(id,event,digest,run_key,received_at) VALUES (?,?,?,?,?)",
            params![delivery_id, event, digest, key, now()],
        )?;
        (key, changed, false)
    };
    Ok(
        json!({"runKey":key, "runId":key, "duplicate":duplicate, "changed":changed,
        "ignored":incoming.is_none(), "revision":store::revision(db)?}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_data() -> Value {
        json!({"id":456,"run_id":123,"run_attempt":2,"workflow_name":"Build",
            "check_run_url":"https://api.github.com/repos/test/live/check-runs/789",
            "completed_at":"2026-11-13T00:00:15Z","conclusion":"failure",
            "steps":[{"number":2,"name":"Install Nix","status":"completed","conclusion":"failure"}]})
    }

    #[test]
    fn job_before_run_and_late_webhooks_never_reverse_terminal_state() -> Result<()> {
        let repo = json!({"id":1,"full_name":"Test/Live"});
        let first = webhook(
            "workflow_job",
            &json!({"action":"completed","repository":repo,"workflow_job":job_data()}),
        )?
        .unwrap();
        assert_eq!(first["run"]["status"], "in_progress");
        let mut done = normalize(
            &json!({"id":123,"run_attempt":2,"status":"completed","repository":repo,"conclusion":"failure"}),
            "api",
            vec![],
            false,
        )?;
        done["jobs"] =
            json!([{"id":"456","status":"completed","steps":[{"number":1,"status":"completed"}]}]);
        let current = merge(first, done)?;
        assert_eq!(current["needsReconcile"], false);
        let late = webhook("workflow_job", &json!({"action":"queued","repository":repo,
            "workflow_job":{"id":456,"run_id":123,"run_attempt":2,"steps":[{"number":2,"status":"queued"}]}}))?.unwrap();
        let current = merge(current, late)?;
        assert_eq!(current["needsReconcile"], true);
        assert_eq!(current["run"]["status"], "completed");
        let job = &current["jobs"][0];
        assert_eq!(job["status"], "completed");
        assert_eq!(job["checkRunId"], "789");
        assert_eq!(job["steps"][1]["conclusion"], "failure");
        assert_eq!(job["completedAt"], 1794528015000i64);
        Ok(())
    }

    #[test]
    fn rejects_untrusted_identities() {
        let mut payload = json!({"action":"requested","repository":{"id":1,"full_name":"team/alpha"},
            "workflow_run":{"id":321,"run_attempt":1,"repository":{"id":2}}});
        assert!(webhook("workflow_run", &payload).is_err());
        payload["workflow_run"]["repository"]["id"] = 1.into();
        payload["workflow_run"]["run_attempt"] = 0.into();
        assert!(webhook("workflow_run", &payload).is_err());
        payload["workflow_run"]["run_attempt"] = 2.into();
        payload["workflow_run"]["id"] = json!(9_007_199_254_740_992u64);
        assert!(webhook("workflow_run", &payload).is_err());
        assert!(
            webhook("workflow_job", &json!({"action":"unrelated"}))
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn receipts_survive_restart_and_conflicts_roll_back_with_run_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("events.sqlite");
        let db = crate::Db::open(&path)?;
        let event = "workflow_job";
        let mut payload = json!({"action":"completed","repository":{"id":1,"full_name":"Test/Live"},"workflow_job":job_data()});
        let initial = db.write(|db| ingest(db, event, "unique", &payload))?;
        // Compare against the Node collector's canonical receipt and snapshot
        // for this exact payload with its clock set to 42 milliseconds.
        db.with(|db| {
            let (hash, data): (String, String) = db.query_row(
                "SELECT digest, snapshot FROM github_deliveries JOIN github USING (run_key) WHERE id='unique'",
                [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            assert_eq!(hash, "b888f68a18efc650421a0e587c4eaf742f84d2b076187944c9ae34beed6f8dd5");
            let mut snapshot: Value = serde_json::from_str(&data)?;
            snapshot["fetchedAt"] = 42.into();
            assert_eq!(crate::digest(crate::canonical(&snapshot)), "d76583056c5d910bba4449a573e44a6fc7d4c6cbaf07bf5076d77eb72674e801");
            Ok(())
        })?;
        drop(db);
        let db = crate::Db::open(path)?;
        let again = db.write(|db| ingest(db, event, "unique", &payload))?;
        assert_eq!(again["duplicate"], true);
        assert_eq!(again["revision"], initial["revision"]);
        payload["repository"]["full_name"] = "test/renamed".into();
        assert!(
            db.write(|db| ingest(db, event, "unique", &payload))
                .is_err()
        );
        let renamed = db.write(|db| ingest(db, event, "renamed", &payload))?;
        assert_eq!(renamed["runKey"], initial["runKey"]);
        let run = db
            .with(|db| store::run(db, "github:test/renamed:123:2"))?
            .unwrap();
        assert_eq!(run["id"], initial["runKey"]);
        payload["repository"]["id"] = 123.into();
        assert!(
            db.write(|db| ingest(db, event, "uncommitted", &payload))
                .is_err()
        );
        payload["repository"]["id"] = 1.into();
        payload["workflow_job"]["run_attempt"] = 1.into();
        let other = db.write(|db| ingest(db, event, "uncommitted", &payload))?;
        assert_eq!(other["duplicate"], false);
        assert_ne!(other["runKey"], initial["runKey"]);
        assert_eq!(db.with(store::list_runs)?.len(), 2);
        Ok(())
    }
}
