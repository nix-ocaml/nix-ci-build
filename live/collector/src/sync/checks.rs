//! Neutral package impact checks. Neither a runner's registration nor an
//! uploaded report may nominate a repository or commit for a check write.
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{DAY, MINUTE, now, text, valid_repository};
use crate::{App, accounts::GitHubApp, run_path, store, views};

const NAME: &str = "Nix package impact";

fn valid_sha(value: &Value) -> bool {
    let sha = text(value);
    sha.len() == 40
        && sha
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn same_attempt(run: &Value, head: &Value) -> bool {
    ["repository", "repositoryId", "runId", "runAttempt"]
        .iter()
        .all(|field| !head[*field].is_null() && run[*field] == head[*field])
}

fn fresh(head: &Value) -> bool {
    head["startedAtMs"]
        .as_i64()
        .is_some_and(|time| time >= now() - DAY)
        && valid_repository(text(&head["repository"]))
        && valid_sha(&head["headSha"])
        && valid_sha(&head["baseSha"])
}

fn eligible(run: &Value, snapshot: &Value) -> bool {
    let head = &snapshot["metadata"];
    let raw = &snapshot["run"];
    snapshot["source"] == "api"
        && raw["event"] == "pull_request"
        && raw["verifiedPullRequest"] == true
        && head["pullRequestNumber"].as_u64().is_some_and(|n| n > 0)
        && same_attempt(run, head)
        && raw["headRepositoryId"] == run["repositoryId"]
        && head["headSha"] == raw["headSha"]
        && fresh(head)
}

pub(super) async fn schedule(
    app: &App,
    ready: &Notify,
    run: &Value,
    snapshot: &Value,
) -> Result<()> {
    let Some(github) = app.accounts.as_ref() else {
        return Ok(());
    };
    let meta = &snapshot["metadata"];
    if !eligible(run, snapshot) || !github.can_publish_checks(meta).await? {
        return Ok(());
    }
    let mut target = json!({"branch":snapshot["run"]["baseBranch"]});
    for field in [
        "repository",
        "repositoryId",
        "runId",
        "runAttempt",
        "workflow",
        "startedAtMs",
        "headSha",
        "baseSha",
    ] {
        if let Some(value) = meta.get(field) {
            target[field] = value.clone();
        }
    }
    let inserted = app.db.with(|db| {
        Ok(db.execute(
            "INSERT OR IGNORE INTO impact_checks(run_key,target,due) VALUES (?,?,?)",
            params![text(&run["id"]), target.to_string(), now()],
        )?)
    })?;
    if inserted > 0 {
        ready.notify_one();
    }
    Ok(())
}

// Prefer the exact base commit, then successful pushes to the same branch.
// Both the SHA and the success must be confirmed by the stored GitHub record.
fn candidates(db: &Connection, head: &Value) -> Result<Vec<Value>> {
    let mut statement = db.prepare("
        SELECT r.run_key, json_extract(r.metadata,'$.headSha') AS sha
        FROM runs r JOIN github g ON g.run_key=r.run_key
        WHERE r.repository_id=?1 AND json_extract(r.metadata,'$.workflow') IS ?2
          AND json_extract(r.metadata,'$.startedAtMs') < ?3 AND NOT coalesce(json_extract(r.metadata,'$.pullRequestNumber'),0)
          AND (sha=?4 OR (?5<>'' AND json_extract(r.metadata,'$.branch')=?5))
          AND length(sha)=40 AND sha NOT GLOB '*[^0-9a-f]*'
          AND json_extract(g.snapshot,'$.run.conclusion')='success'
          AND json_extract(g.snapshot,'$.run.event')='push'
          AND json_extract(g.snapshot,'$.run.headSha')=sha
        ORDER BY sha=?4 DESC, json_extract(r.metadata,'$.startedAtMs') DESC LIMIT 3")?;
    let rows = statement.query_map(
        params![
            text(&head["repositoryId"]),
            head["workflow"].as_str(),
            head["startedAtMs"].as_i64(),
            text(&head["baseSha"]),
            text(&head["branch"])
        ],
        |r| Ok(json!({"id":r.get::<_,String>(0)?,"headSha":r.get::<_,String>(1)?})),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn body(
    public_url: &str,
    key: &str,
    external_id: &str,
    head: &Value,
    base: &Value,
    output: &Value,
) -> Value {
    let comparison = if base["headSha"] == head["baseSha"] {
        "PR base"
    } else {
        "Earlier successful push on the base branch (exact PR base unavailable)"
    };
    let baseline: String =
        url::form_urlencoded::byte_serialize(text(&base["id"]).as_bytes()).collect();
    let details = format!(
        "{public_url}{}?view=impact&baseline={baseline}",
        run_path(key)
    );
    let summary = format!(
        "{comparison} · `{}` → `{}`\n\n{}",
        &text(&base["headSha"])[..12],
        &text(&head["headSha"])[..12],
        text(&output["summary"])
    );
    json!({"name":NAME,"head_sha":head["headSha"],"external_id":external_id,"status":"completed",
        "conclusion":"neutral","details_url":details,"output":{"title":output["title"],"summary":summary}})
}

async fn publish(app: &App, github: &GitHubApp, key: &str, head: &Value) -> Result<bool> {
    let Some(run) = app.db.with(|db| store::run(db, key))? else {
        return Ok(true);
    };
    // An expired or withdrawn grant retires the queue entry. It must not be
    // revived by a later approval.
    if !same_attempt(&run, head) || !fresh(head) || !github.can_publish_checks(head).await? {
        return Ok(true);
    }
    if !github.is_repository_connected(head).await? {
        return Ok(false);
    }
    let allowed = HashSet::from([text(&head["repositoryId"]).to_owned()]);
    let target = head.clone();
    let candidates = app.db.read(move |db| candidates(db, &target)).await?;
    for base in candidates {
        let query = HashMap::from([
            ("impact".into(), String::new()),
            ("brief".into(), String::new()),
            ("baseline".into(), text(&base["id"]).to_owned()),
        ]);
        let read = || async {
            views::query(app, key, &query, Some(&allowed))
                .await
                .map_err(|_| anyhow::anyhow!("Could not read package comparison"))
        };
        let mut report = read().await?;
        if report["pending"] == true {
            views::wait_index(app).await;
            report = read().await?;
        }
        if report["pending"] == true || report["unavailable"] == true {
            return Ok(false);
        }
        let Some(output) = views::impact_check(&report) else {
            continue;
        };
        let Some(token) = github.installation_token(head, true).await? else {
            return Ok(false);
        };
        let path = format!("/repos/{}", text(&head["repository"]));
        let sha = text(&head["headSha"]);
        let external = format!(
            "nix-ci-build:{}:{}",
            text(&head["runId"]),
            head["runAttempt"]
        );
        // The prior POST may have succeeded even if its response was lost.
        let list = format!(
            "{path}/commits/{sha}/check-runs?app_id={}&check_name=Nix%20package%20impact&filter=all&per_page=100",
            github.app_id
        );
        let (_, response) = github.get(&list, &token).await?;
        let checks = response["check_runs"]
            .as_array()
            .context("Invalid GitHub check list")?;
        if checks.iter().any(|check| {
            check["external_id"] == external
                && super::snapshot::positive_id(&check["app"]["id"])
                    .as_ref()
                    .ok()
                    == Some(&github.app_id)
        }) {
            return Ok(true);
        }
        if response["total_count"]
            .as_u64()
            .is_none_or(|n| n > checks.len() as u64)
            || !github.verify_checks(head).await?
        {
            return Ok(false);
        }
        let request = body(&github.public_url, key, &external, head, &base, &output);
        github
            .post(&format!("{path}/check-runs"), &token, Some(request))
            .await?;
        return Ok(true);
    }
    Ok(false)
}

struct Due {
    key: String,
    target: String,
    attempts: u32,
}

fn due(db: &Connection) -> Result<Vec<Due>> {
    let mut statement = db.prepare(
        "SELECT run_key,target,attempts FROM impact_checks WHERE due<=? ORDER BY due LIMIT 3",
    )?;
    Ok(statement
        .query_map([now()], |r| {
            Ok(Due {
                key: r.get(0)?,
                target: r.get(1)?,
                attempts: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

async fn drain(app: &App, github: &GitHubApp) -> Result<()> {
    for item in app.db.with(due)? {
        let head: Value = serde_json::from_str(&item.target)?;
        let done = match publish(app, github, &item.key, &head).await {
            Ok(done) => done,
            Err(_) => {
                if item.attempts == 0 && github.can_publish_checks(&head).await.unwrap_or(false) {
                    eprintln!(
                        "Could not publish package impact for {} run {}.",
                        text(&head["repository"]),
                        text(&head["runId"])
                    );
                }
                false
            }
        };
        let next = (!done && item.attempts < 8)
            .then(|| now() + (30_000_i64 << item.attempts).min(5 * MINUTE));
        app.db.with(|db| {
            let updated = db.execute(
                "UPDATE impact_checks SET due=?, attempts=attempts+1 WHERE run_key=?",
                params![next, item.key],
            )?;
            ensure!(updated == 1, "Missing impact check");
            Ok(())
        })?;
    }
    Ok(())
}

pub(super) async fn run(app: &App, ready: &Notify) {
    let Some(github) = app.accounts.as_ref() else {
        return;
    };
    loop {
        if drain(app, github).await.is_err() {
            eprintln!("Could not process pending impact checks.");
        }
        tokio::select! {
            _ = ready.notified() => (),
            _ = tokio::time::sleep(Duration::from_secs(30)) => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Db, sync::snapshot};

    fn fixture(id: u32, pr: bool) -> Result<Value> {
        let repo = json!({"id":808,"full_name":"test/packages"});
        let sha = id.to_string().repeat(40);
        let start = chrono::DateTime::from_timestamp_millis(now() - (10 - i64::from(id)) * MINUTE)
            .unwrap()
            .to_rfc3339();
        let link = json!({"number":23,"head":{"sha":sha,"repo":repo},"base":{"sha":"1".repeat(40),"ref":"main","repo":repo}});
        snapshot::normalize(
            &json!({
                "repository":repo,"head_repository":repo,"id":id,"run_attempt":1,"name":"CI",
                "status":"completed","conclusion":"success","head_branch":if pr { "feature" } else { "main" },
                "head_sha":sha,"event":if pr { "pull_request" } else { "push" },
                "pull_requests":if pr { vec![link] } else { vec![] },"run_started_at":start
            }),
            "api",
            vec![],
            false,
        )
    }

    #[test]
    fn only_fresh_same_repository_api_pr_can_trigger_checks() -> Result<()> {
        let snapshot = fixture(3, true)?;
        let run = &snapshot["metadata"];
        assert!(eligible(run, &snapshot));
        for (pointer, value) in [
            ("/source", json!("webhook")),
            ("/metadata/startedAtMs", json!(now() - 2 * DAY)),
            ("/run/headRepositoryId", json!("999")),
            ("/run/verifiedPullRequest", json!(false)),
            ("/metadata/headSha", json!("9".repeat(40))),
            ("/metadata/baseSha", json!("invalid")),
            ("/metadata/repositoryId", json!("999")),
            ("/metadata/runAttempt", json!(2)),
        ] {
            let mut changed = snapshot.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(!eligible(run, &changed), "{pointer}");
        }
        Ok(())
    }

    #[test]
    fn neutral_impact_prefers_exact_base_over_more_recent_push() -> Result<()> {
        let db = Db::open(":memory:")?;
        for i in 1..=3 {
            let snapshot = fixture(i, i == 3)?;
            db.write(|tx| snapshot::save(tx, &snapshot["metadata"], &snapshot))?;
        }
        let mut head = fixture(3, true)?["metadata"].take();
        head["branch"] = "main".into();
        let prior = db.with(|db| candidates(db, &head))?;
        assert_eq!(prior.len(), 2);
        assert_eq!(prior[0]["headSha"], "1".repeat(40));
        let output = json!({"title":"Changed","summary":"Updated one package"});
        let request = body(
            "https://ci.example",
            "github:test/packages:3:1",
            "nix-ci-build:3:1",
            &head,
            &prior[0],
            &output,
        );
        assert_eq!(request["conclusion"], "neutral");
        assert!(text(&request["output"]["summary"]).contains("PR base"));
        let url = url::Url::parse(text(&request["details_url"]))?;
        assert_eq!(url.path(), "/test/packages/runs/3/attempts/1");
        assert_eq!(
            url.query_pairs().find(|(k, _)| k == "baseline").unwrap().1,
            text(&prior[0]["id"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn checks_verify_permissions_and_deduplicate_after_a_lost_post_response() -> Result<()> {
        use axum::{
            Json, Router,
            body::Bytes,
            http::{HeaderMap, StatusCode, Uri},
            response::IntoResponse,
        };
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Calls {
            verifies: usize,
            lists: usize,
            writes: Vec<Value>,
        }
        let calls = Arc::new(Mutex::new(Calls::default()));
        let state = calls.clone();
        let router=Router::new().fallback(move |uri:Uri, headers:HeaderMap, payload:Bytes| {
            let calls=state.clone();
            async move {
                let mut seen=calls.lock().unwrap();
                let installation=json!({"id":10,"app_id":12,"account":{"id":500,"type":"Organization","login":"test"},"permissions":{"checks":"write"}});
                let body:Value=serde_json::from_slice(&payload).unwrap_or_default();
                let output=match uri.path(){
                    "/app/installations" => json!([installation]),
                    "/app/installations/10/access_tokens" if body["permissions"]["metadata"]=="read" => json!({"token":"meta"}),
                    "/installation/repositories"=>json!({"repositories":[{"full_name":"test/packages","id":808,"private":true}]}),
                    "/repos/test/packages/installation"=>{seen.verifies+=1;installation}
                    "/app/installations/10/access_tokens"=>{
                        assert_eq!(body,json!({"permissions":{"checks":"write"},"repository_ids":[808]}));
                        json!({"token":"writer","permissions":body["permissions"],"expires_at":"2100-01-01T00:00:00Z"})
                    }
                    "/repos/test/packages/check-runs"=>{
                        assert_eq!(headers["authorization"],"Bearer writer");
                        seen.writes.push(body);
                        // The write succeeded but the worker lost the response.
                        return StatusCode::BAD_GATEWAY.into_response();
                    }
                    path if path.ends_with("/check-runs")=>{
                        assert_eq!(path,format!("/repos/test/packages/commits/{}/check-runs","3".repeat(40)));
                        assert_eq!(headers["authorization"],"Bearer writer");
                        seen.lists+=1;
                        let checks:Vec<_>=seen.writes.iter().map(|w|json!({"app":{"id":12},"external_id":w["external_id"]})).collect();
                        json!({"check_runs":checks,"total_count":checks.len()})
                    }
                    _=>return StatusCode::NOT_FOUND.into_response(),
                };
                Json(output).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut app = App::test(Db::open(":memory:")?);
        app.db.with(views::init)?;
        let github = Arc::new(crate::accounts::test_application(
            app.db.clone(),
            format!("http://{addr}"),
        )?);
        github.reconcile_installations().await?;
        app.accounts = Some(github.clone());

        let ready = Notify::new();
        for i in [1, 3] {
            let mut snapshot = fixture(i, i == 3)?;
            let start = if i == 3 { now() + 1000 } else { now() - MINUTE };
            snapshot["metadata"]["startedAtMs"] = start.into();
            let meta = &snapshot["metadata"];
            let (key, _) = app.db.write(|tx| snapshot::save(tx, meta, &snapshot))?;
            let reports = json!([{
                "registration":{"invocationId":format!("plan-{i}"),"run":meta,
                    "job":{"jobId":"plan","kind":"planner","planId":"manifest","startedAtMs":start}},
                "events":[{"sequence":1,"kind":"invocation_start","occurredAtMs":start},
                    {"sequence":2,"kind":"plan_summary","occurredAtMs":start,"total":1},
                    {"sequence":3,"kind":"plan","occurredAtMs":start,"labels":{"rootCache":"0","dictionaryVersion":"2"},
                     "derivations":[{"name":"private-package","drvPath":format!("/nix/store/{i}-private-package.drv"),
                       "attributes":["private-package"],"identities":[{"set":"example","attr":"private-package","outputs":["out"]}]}]},
                    {"sequence":4,"kind":"invocation_finish","occurredAtMs":start,"terminal":true,"status":"success"}]
            }]);
            app.db.with(|db| {
                db.execute(
                    "INSERT INTO artifact_reports VALUES (?,'combined',?)",
                    params![key, reports.to_string()],
                )?;
                Ok(())
            })?;
            let run = app.db.with(|db| store::run(db, &key))?.unwrap();
            schedule(&app, &ready, &run, &snapshot).await?;
            schedule(&app, &ready, &run, &snapshot).await?;
        }
        assert_eq!(app.db.with(due)?.len(), 1);
        drain(&app, &github).await?;
        app.db.with(|db| {
            db.execute("UPDATE impact_checks SET due=0 WHERE due IS NOT NULL", [])?;
            Ok(())
        })?;
        drain(&app, &github).await?;
        server.abort();
        let seen = calls.lock().unwrap();
        assert_eq!(seen.verifies, 3);
        assert_eq!(seen.lists, 2);
        assert_eq!(seen.writes.len(), 1);
        assert_eq!(seen.writes[0]["conclusion"], "neutral");
        assert!(text(&seen.writes[0]["output"]["title"]).starts_with("1 changed"));
        assert!(!seen.writes[0].to_string().contains("private-package"));
        let due: Option<i64> = app
            .db
            .with(|db| Ok(db.query_row("SELECT due FROM impact_checks", [], |r| r.get(0))?))?;
        assert!(due.is_none());
        Ok(())
    }
}
