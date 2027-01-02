//! Recover structured build evidence from the reusable workflow's artifacts.
//! Download into a private, short-lived seekable file. The installation token
//! is only sent to GitHub and is never forwarded to the archive host.
use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use indexmap::IndexMap;
use regex::Regex;
use reqwest::{StatusCode, header::LOCATION};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::LazyLock, time::Duration};
use tempfile::TempPath;
use tokio::io::AsyncWriteExt;
use url::Url;

use super::{
    API, DAY, now,
    reconcile::{Reader, access, connected},
    snapshot::positive_id,
    text, valid_repository,
};
use crate::{App, archive, store};

const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;
static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"^(nix-ci-[0-9a-f-]{36})-(plan|report|worker-(?:package|shared)-[0-9a-f]{32})(?:-([1-9][0-9]*))?$"
).unwrap()
});

#[derive(Default)]
struct Set {
    plan: Option<String>,
    report: Option<String>,
    workers: Vec<(String, String)>,
}

fn collect(sets: &mut IndexMap<String, Set>, identity: &Value, artifacts: &[Value]) {
    for item in artifacts {
        let Some(parts) = NAME.captures(text(&item["name"])) else {
            continue;
        };
        if item["expired"] == true
            || item["size_in_bytes"]
                .as_u64()
                .is_some_and(|n| n > MAX_ARCHIVE)
        {
            continue;
        }
        let owner = &item["workflow_run"];
        if !owner.is_null()
            && (positive_id(&owner["id"]).as_deref().ok() != identity["runId"].as_str()
                || (identity["repositoryId"].is_string()
                    && positive_id(&owner["repository_id"]).as_deref().ok()
                        != identity["repositoryId"].as_str()))
        {
            continue;
        }
        let kind = &parts[2];
        if kind == "plan" {
            if parts.get(3).is_some() {
                continue;
            }
        } else if parts.get(3).and_then(|n| n.as_str().parse::<i64>().ok())
            != identity["runAttempt"].as_i64()
        {
            continue;
        }
        let Ok(id) = positive_id(&item["id"]) else {
            continue;
        };
        let set = sets.entry(parts[1].to_owned()).or_default();
        match kind {
            "plan" => set.plan = Some(id),
            "report" => set.report = Some(id),
            _ => set.workers.push((id, kind[7..].to_owned())),
        }
    }
}

async fn download(app: &App, repo: &str, id: &str, bearer: &str) -> Result<TempPath> {
    ensure!(
        valid_repository(repo) && !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()),
        "Invalid artifact identity"
    );
    let response = app
        .client
        .get(format!("{API}/repos/{repo}/actions/artifacts/{id}/zip"))
        .bearer_auth(bearer)
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "nix-ci-build-live")
        .send()
        .await?;
    ensure!(
        response.status() == StatusCode::FOUND,
        "Archive unavailable"
    );
    let url = Url::parse(
        response
            .headers()
            .get(LOCATION)
            .context("Missing artifact URL")?
            .to_str()?,
    )?;
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
        "Invalid download redirect"
    );
    let response = app.client.get(url).send().await?;
    ensure!(
        response.status().is_success()
            && response.content_length().unwrap_or_default() <= MAX_ARCHIVE,
        "Archive download failed"
    );
    let (file, path) = tempfile::Builder::new()
        .prefix("nix-ci-evidence-")
        .suffix(".zip")
        .tempfile()?
        .into_parts();
    let mut output = tokio::fs::File::from_std(file);
    let mut bytes = response.bytes_stream();
    let mut size = 0;
    while let Some(chunk) = bytes.next().await {
        let chunk = chunk?;
        size += chunk.len() as u64;
        ensure!(size <= MAX_ARCHIVE, "Archive exceeds size limit");
        output.write_all(&chunk).await?;
    }
    output.flush().await?;
    Ok(path)
}

struct Import<'a> {
    app: &'a App,
    run: &'a Value,
    jobs: &'a [Value],
    bearer: String,
    dictionary: Option<&'a str>,
    budget: usize,
}

impl Import<'_> {
    fn has(&self, id: &str) -> Result<bool> {
        self.app
            .db
            .with(|db| store::has_artifact(db, text(&self.run["id"]), id))
    }

    async fn planner(&self, id: &str, full: bool) -> Result<Option<Value>> {
        let key = text(&self.run["id"]).to_owned();
        let id = id.to_owned();
        self.app
            .db
            .read(move |db| {
                let Some(mut planner) = store::artifact_headers(db, &key, Some(&id))?
                    .into_iter()
                    .next()
                else {
                    return Ok(None);
                };
                if full {
                    let events = store::artifact_events(db, &planner)?;
                    planner["events"] = Value::Array(events);
                }
                Ok(Some(planner))
            })
            .await
    }

    async fn save(&mut self, id: &str, options: Value) -> Result<bool> {
        let key = if self.dictionary.is_some() {
            format!("{id}:dictionary-v2")
        } else {
            id.to_owned()
        };
        if self.has(&key)? {
            return Ok(true);
        }
        if self.budget == 0 || !connected(self.app, self.run).await? {
            return Ok(false);
        }
        self.budget -= 1;
        let archive_path =
            download(self.app, text(&self.run["repository"]), id, &self.bearer).await?;
        let prepared = archive::prepare(
            archive_path.to_path_buf(),
            self.run.clone(),
            self.jobs.to_vec(),
            options,
        )
        .await?;
        if !connected(self.app, self.run).await? {
            return Ok(false);
        }
        if let Some(plan) = self.dictionary
            && prepared.headers[0]["registration"]["job"]["planId"] != plan
        {
            return Ok(false);
        }
        let run_key = text(&self.run["id"]);
        if self
            .app
            .db
            .write(|db| archive::save(db, run_key, &key, &prepared))?
        {
            self.app.changed(Some(run_key));
        }
        Ok(true)
    }

    async fn process(&mut self, sets: IndexMap<String, Set>) -> Result<bool> {
        let mut combined = false;
        for set in sets.into_values() {
            if self.dictionary.is_some() {
                // Only enrich archives that are already part of this run.
                if let Some(id) = set.report
                    && self.has(&id)?
                    && self.save(&id, json!({"kind":"dictionary"})).await?
                {
                    return Ok(true);
                }
                continue;
            }
            if let Some(id) = set.report {
                let mut options = json!({"kind":"report"});
                if let Some(plan) = set.plan.as_deref()
                    && !self.has(&id)?
                    && let Some(previous) = self.planner(plan, true).await?
                {
                    options["previous"] = previous;
                }
                if self.save(&id, options).await? {
                    combined = true;
                    continue;
                }
            }
            let Some(plan) = set.plan else { continue };
            if !self.save(&plan, json!({"kind":"plan"})).await? || set.workers.is_empty() {
                continue;
            }
            let Some(planner) = self.planner(&plan, false).await? else {
                continue;
            };
            for (id, group) in set.workers {
                if self.budget == 0 {
                    break;
                }
                self.save(
                    &id,
                    json!({"kind":"worker","planner":planner,"groupId":group}),
                )
                .await?;
            }
        }
        Ok(combined)
    }
}

pub(super) async fn reports(
    app: &App,
    reader: &Reader,
    run: &Value,
    snapshot: &Value,
    dictionary: Option<&str>,
) -> Result<bool> {
    let Some(bearer) = access(app, run).await? else {
        return Ok(false);
    };
    let repo = text(&run["repository"]);
    let id = positive_id(&run["runId"])?;
    ensure!(valid_repository(repo), "Invalid artifact repository");
    let mut sets = IndexMap::new();
    for page in 1..=10u64 {
        let path = format!("/repos/{repo}/actions/runs/{id}/artifacts?per_page=100&page={page}");
        let data = reader.get(run, &path, &bearer).await?;
        let artifacts = data["artifacts"]
            .as_array()
            .context("Invalid artifacts list")?;
        collect(&mut sets, run, artifacts);
        if artifacts.is_empty()
            || data["total_count"]
                .as_u64()
                .is_some_and(|n| n <= page * 100)
        {
            break;
        }
    }
    // A worker only needs job identities and URLs. Avoid copying every step
    // and runner label into the archive parser for each completed worker.
    let jobs: Vec<_> = snapshot["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|job|json!({"id":job["id"],"name":job["name"],"url":job["url"],"checkRunId":job["checkRunId"]}))
        .collect();
    let mut importer = Import {
        app,
        run,
        jobs: &jobs,
        bearer,
        dictionary,
        budget: 8,
    };
    tokio::time::timeout(Duration::from_secs(20), importer.process(sets)).await?
}

// Upgrade one recent comparison pair per workflow instead of replaying history.
pub(super) fn upgrades(db: &Connection) -> Result<VecDeque<Value>> {
    let mut query = db.prepare(
        "SELECT r.run_key FROM runs r INNER JOIN github g ON g.run_key=r.run_key
        WHERE r.repository_id IS NOT NULL AND json_extract(r.metadata,'$.startedAtMs')>=?
        AND json_extract(r.metadata,'$.workflow') IS NOT NULL
        AND json_extract(g.snapshot,'$.reportState')='complete'
        ORDER BY json_extract(r.metadata,'$.startedAtMs') DESC",
    )?;
    let keys = query.query_map([now() - 14 * DAY], |r| r.get::<_, String>(0))?;
    let mut latest = IndexMap::new();
    for key in keys {
        let Some(run) = store::run(db, &key?)? else {
            continue;
        };
        let identity = (
            text(&run["repositoryId"]).to_owned(),
            text(&run["workflow"]).to_owned(),
            run["pullRequestNumber"].as_u64().unwrap_or(0) > 0,
        );
        latest.entry(identity).or_insert(run);
    }
    Ok(latest.into_values().collect())
}

pub(super) async fn upgrade(app: &App, reader: &Reader, run: &Value) -> Result<()> {
    let key = text(&run["id"]).to_owned();
    let existing = app
        .db
        .read(move |db| {
            let mut dictionary = None;
            for report in store::artifact_headers(db, &key, None)? {
                let job = &report["registration"]["job"];
                if job["kind"] != "planner" {
                    continue;
                }
                if store::artifact_events(db, &report)?
                    .iter()
                    .any(|e| e["labels"]["dictionaryVersion"] == "2")
                {
                    return Ok(None);
                }
                if dictionary.is_none() {
                    dictionary = job["planId"].as_str().map(str::to_owned);
                }
            }
            Ok(dictionary.zip(store::github(db, &key)?))
        })
        .await?;
    if let Some((plan, snapshot)) = existing {
        reports(app, reader, run, &snapshot, Some(&plan)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn artifacts_bound_to_attempt_repository_and_workflow() {
        let run = json!({"runId":"42","repositoryId":"9","runAttempt":2});
        let prefix = "nix-ci-625070bc-ae38-4e7b-b1de-5c61e2583417";
        let mut sets = IndexMap::new();
        for (i, part) in [
            "plan",
            "report-2",
            "worker-package-01020304050607080910111213141516-2",
            "plan-2",
            "report-1",
            "report",
            "report-2",
            "report-2",
            "report-2",
        ]
        .iter()
        .enumerate()
        {
            let artifact = json!({"id":i+1,"name":format!("{prefix}-{part}"),"expired":i==6,
                "size_in_bytes":if i==7 {MAX_ARCHIVE+1} else {500},
                "workflow_run":{"id":42,"repository_id":if i==8 { 999 } else { 9 }}});
            collect(&mut sets, &run, &[artifact]);
        }
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[prefix].plan.as_deref(), Some("1"));
        assert_eq!(sets[prefix].report.as_deref(), Some("2"));
        assert_eq!(sets[prefix].workers[0].0, "3");
    }
}
