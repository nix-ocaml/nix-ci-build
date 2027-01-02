//! Authoritative REST reads, resumable discovery, and fair scheduling across
//! active attempts and history. The reader only receives collector credentials.
use anyhow::{Context, Result, ensure};
use bytes::{Bytes, BytesMut};
use indexmap::IndexMap;
use reqwest::{
    Client, StatusCode,
    header::{ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH},
};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Mutex,
    time::Duration,
};
use tokio::sync::Notify;

use super::{API, MINUTE, artifacts, checks, maintenance, now, snapshot, text, valid_repository};
use crate::{App, store};

const INTERVAL: i64 = 30_000;
const CACHE_BYTES: usize = 8 * 1024 * 1024;
const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct Cache {
    entries: IndexMap<String, (HeaderValue, Bytes)>,
    size: usize,
}

impl Cache {
    fn insert(&mut self, key: String, etag: HeaderValue, body: Bytes) {
        if let Some((_, old)) = self.entries.shift_remove(&key) {
            self.size -= old.len();
        }
        if body.len() > CACHE_BYTES {
            return;
        }
        self.size += body.len();
        self.entries.insert(key, (etag, body));
        while self.size > CACHE_BYTES || self.entries.len() > 2048 {
            if let Some((_, (_, data))) = self.entries.shift_remove_index(0) {
                self.size -= data.len();
            }
        }
    }
}

#[derive(Debug)]
struct HttpFailure {
    status: u16,
    retry_ms: i64,
}

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GitHub reconciliation HTTP {}", self.status)
    }
}
impl std::error::Error for HttpFailure {}

fn retry_after(headers: &HeaderMap) -> i64 {
    let ms = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .parse::<i64>()
            .ok()?
            .checked_mul(1000)
    };
    ms("retry-after")
        .filter(|n| *n > 0)
        .or_else(|| ms("x-ratelimit-reset")?.checked_sub(now()))
        .unwrap_or(0)
        .clamp(0, 60 * MINUTE)
}

pub(super) struct Reader {
    client: Client,
    api: String,
    cache: Mutex<Cache>,
}

impl Reader {
    fn new(client: Client) -> Self {
        Self {
            client,
            api: API.to_owned(),
            cache: Mutex::default(),
        }
    }

    pub(super) async fn get(&self, identity: &Value, path: &str, token: &str) -> Result<Value> {
        let scope = identity["repositoryId"]
            .as_str()
            .unwrap_or_else(|| text(&identity["repository"]));
        let key = format!("{scope}:{path}");
        let cached = self.cache.lock().unwrap().entries.get(&key).cloned();
        let mut request = self
            .client
            .get(format!("{}{path}", self.api))
            .bearer_auth(token)
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "nix-ci-build-live")
            .header("x-github-api-version", "2022-11-28")
            .timeout(Duration::from_secs(10));
        if let Some((etag, _)) = &cached {
            request = request.header(IF_NONE_MATCH, etag);
        }
        let mut response = request.send().await?;
        if response.status() == StatusCode::NOT_MODIFIED
            && let Some((_, data)) = cached
        {
            return Ok(serde_json::from_slice(&data)?);
        }
        if !response.status().is_success() {
            return Err(HttpFailure {
                status: response.status().as_u16(),
                retry_ms: retry_after(response.headers()),
            }
            .into());
        }
        let etag = response.headers().get(ETAG).cloned();
        let mut bytes = BytesMut::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= RESPONSE_LIMIT,
                "GitHub response too large"
            );
            bytes.extend_from_slice(&chunk);
        }
        let data = serde_json::from_slice(&bytes)?;
        if let Some(etag) = etag {
            self.cache.lock().unwrap().insert(key, etag, bytes.freeze());
        }
        Ok(data)
    }

    async fn read(&self, identity: &Value, token: &str) -> Result<Value> {
        let name = text(&identity["repository"]);
        let id = snapshot::positive_id(&identity["runId"])?;
        let attempt = identity["runAttempt"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("Invalid GitHub attempt")?;
        ensure!(valid_repository(name), "Invalid GitHub run identity");
        let path = format!("/repos/{name}/actions/runs/{id}/attempts/{attempt}");
        let jobs_path = format!("{path}/jobs?per_page=100&page=");
        let first = format!("{jobs_path}1");
        let (raw, mut page) = tokio::try_join!(
            self.get(identity, &path, token),
            self.get(identity, &first, token)
        )?;
        ensure!(
            snapshot::positive_id(&raw["id"])? == id && raw["run_attempt"] == attempt,
            "GitHub returned a different workflow attempt"
        );
        ensure!(
            identity["repositoryId"].is_null()
                || snapshot::positive_id(&raw["repository"]["id"])?
                    == text(&identity["repositoryId"]),
            "GitHub returned a different repository"
        );
        let total = page["total_count"].as_u64().unwrap_or_default();
        let mut jobs = vec![];
        for n in 1..=10 {
            let list = page["jobs"].as_array().context("Invalid GitHub jobs")?;
            for job in list {
                ensure!(
                    job["run_attempt"].is_null() || job["run_attempt"] == attempt,
                    "GitHub returned jobs from a different workflow attempt"
                );
                jobs.push(snapshot::job(job)?);
            }
            if list.is_empty() || jobs.len() as u64 >= total || n == 10 {
                break;
            }
            page = self
                .get(identity, &format!("{jobs_path}{}", n + 1), token)
                .await?;
        }
        let truncated = (jobs.len() as u64) < total;
        snapshot::normalize(&raw, "api", jobs, truncated)
    }

    async fn discover(&self, identity: &Value, token: &str, number: i64) -> Result<Vec<Value>> {
        let name = text(&identity["repository"]);
        let id = snapshot::positive_id(&identity["repositoryId"])?;
        ensure!(
            valid_repository(name) && number > 0,
            "Invalid GitHub repository identity"
        );
        let suffix = if number == 1 {
            String::new()
        } else {
            format!("&page={number}")
        };
        let path = format!("/repos/{name}/actions/runs?per_page=30{suffix}");
        let data = self.get(identity, &path, token).await?;
        data["workflow_runs"]
            .as_array()
            .context("Invalid GitHub workflow list")?
            .iter()
            .take(30)
            .map(|raw| {
                ensure!(
                    snapshot::positive_id(&raw["repository"]["id"])? == id,
                    "GitHub returned a different repository"
                );
                snapshot::normalize(raw, "discovery", vec![], true)
            })
            .collect()
    }
}

pub(super) async fn connected(app: &App, identity: &Value) -> Result<bool> {
    if let Some(github) = app.accounts.as_ref() {
        return github.is_repository_connected(identity).await;
    }
    Ok(true)
}

pub(super) async fn access(app: &App, identity: &Value) -> Result<Option<String>> {
    ensure!(
        valid_repository(text(&identity["repository"])),
        "Invalid GitHub repository"
    );
    if let Some(github) = app.accounts.as_ref() {
        if !connected(app, identity).await? {
            return Ok(None);
        }
        return github.installation_token(identity, false).await;
    }
    Ok(app.github_token.clone())
}

#[derive(Default)]
struct Backoff {
    count: u32,
    retry_at: i64,
}

impl Backoff {
    fn fail(&mut self, error: &anyhow::Error, minimum: i64) {
        self.count = self.count.saturating_add(1);
        let retry = error
            .downcast_ref::<HttpFailure>()
            .map_or(0, |e| e.retry_ms);
        self.retry_at = now()
            + minimum
                .max(retry)
                .max((INTERVAL << self.count.min(4)).min(5 * MINUTE));
    }
}

#[derive(Default)]
struct Schedule {
    cursor: usize,
    discovery: HashMap<String, Backoff>,
    failures: HashMap<String, Backoff>,
    rotation: VecDeque<String>,
    paused: i64,
}

impl Schedule {
    fn next_repository<'a>(&mut self, repos: &'a [Value], at: i64) -> Option<&'a Value> {
        for offset in 0..repos.len() {
            let index = (self.cursor + offset) % repos.len();
            let repo = &repos[index];
            if self
                .discovery
                .get(text(&repo["repositoryId"]))
                .is_none_or(|v| v.retry_at <= at)
            {
                self.cursor = (index + 1) % repos.len();
                return Some(repo);
            }
        }
        None
    }

    async fn discover(&mut self, app: &App, reader: &Reader) -> Result<()> {
        let Some(github) = &app.accounts else {
            return Ok(());
        };
        let repos = github.connected_repositories().await?;
        let Some(identity) = self.next_repository(&repos, now()) else {
            return Ok(());
        };
        let id = text(&identity["repositoryId"]);
        let scope = format!("repo:{id}");
        let delay = self.discovery.entry(id.to_owned()).or_default();
        match discover_pages(app, reader, identity, &scope).await {
            Ok(_) => {
                delay.count = 0;
                delay.retry_at = now() + MINUTE;
            }
            Err(error) => {
                delay.fail(&error, MINUTE);
                if delay.count == 1 {
                    eprintln!(
                        "GitHub run discovery unavailable for {}. Retrying.",
                        text(&identity["repository"])
                    );
                }
                app.db.with(|db| maintenance::failure(db, &scope))?;
            }
        }
        Ok(())
    }

    // Reserve one of five reads for history whenever both queues are busy.
    // New runs join the tail so existing live attempts cannot be starved.
    fn batch(&mut self, ready: Vec<(Value, bool)>, at: i64) -> Vec<Value> {
        let mut queued = HashMap::new();
        let prior: HashSet<_> = self.rotation.iter().cloned().collect();
        for (run, completed) in ready {
            let id = text(&run["id"]);
            if self.failures.get(id).is_some_and(|b| b.retry_at > at) {
                continue;
            }
            if !prior.contains(id) {
                self.rotation.push_back(id.to_owned());
            }
            queued.insert(id.to_owned(), (run, completed));
        }
        self.rotation.retain(|id| queued.contains_key(id));
        let (active, history): (Vec<_>, Vec<_>) =
            self.rotation.iter().partition(|id| !queued[*id].1);
        let mut selected = Vec::new();
        for id in active
            .into_iter()
            .take(if history.is_empty() { 5 } else { 4 })
            .chain(history)
            .take(5)
        {
            if let Some((run, _)) = queued.remove(id) {
                selected.push(run);
            }
        }
        self.rotation.retain(|id| queued.contains_key(id));
        self.rotation
            .extend(selected.iter().map(|run| text(&run["id"]).to_owned()));
        selected
    }

    async fn tick(
        &mut self,
        app: &App,
        reader: &Reader,
        ready: &Notify,
        upgrades: &mut VecDeque<Value>,
    ) -> Result<()> {
        if self.paused > now() {
            return Ok(());
        }
        if self.discover(app, reader).await.is_err() {
            eprintln!("GitHub repository discovery unavailable. Retrying.");
        }
        for run in self.batch(app.db.read(pending).await?, now()) {
            let key = text(&run["id"]);
            if let Err(error) = refresh(app, reader, ready, &run).await {
                let delay = self.failures.entry(key.to_owned()).or_default();
                delay.fail(&error, 0);
                if delay.count == 1 {
                    eprintln!(
                        "GitHub status refresh unavailable for {} run {}. Retrying.",
                        text(&run["repository"]),
                        text(&run["runId"])
                    );
                }
                // A revoked installation must not stall unrelated teams.
                if app.accounts.is_none()
                    && error
                        .downcast_ref::<HttpFailure>()
                        .is_some_and(|e| matches!(e.status, 401 | 403 | 429))
                {
                    self.paused = delay.retry_at;
                    return Ok(());
                }
            } else {
                self.failures.remove(key);
            }
        }
        if let Some(run) = upgrades.pop_front()
            && artifacts::upgrade(app, reader, &run).await.is_err()
        {
            eprintln!(
                "Existing plan metadata unavailable for {} run {}.",
                text(&run["repository"]),
                text(&run["runId"])
            );
        }
        Ok(())
    }
}

fn pending(db: &Connection) -> Result<Vec<(Value, bool)>> {
    // Keep historical job lists in SQLite. Only load metadata for pending work.
    let mut rows = db.prepare("
        SELECT r.run_key, r.metadata, coalesce(json_extract(g.snapshot,'$.run.status')='completed',0) AS completed
        FROM runs r LEFT JOIN github g ON g.run_key = r.run_key
        WHERE r.run_id <> '' AND r.run_id NOT GLOB '*[^0-9]*' AND (
          NOT completed OR json_extract(g.snapshot,'$.reportState')='pending'
          OR json_extract(g.snapshot,'$.needsReconcile') OR json_extract(g.snapshot,'$.jobsTruncated')
          OR EXISTS (SELECT 1 FROM json_each(g.snapshot,'$.jobs') j
                     WHERE json_extract(j.value,'$.status') IS NOT 'completed')
        ) ORDER BY r.registered_at DESC,r.run_key")?;
    let mut result = Vec::new();
    let mut rows = rows.query([])?;
    while let Some(row) = rows.next()? {
        let mut run: Value = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        run["id"] = row.get::<_, String>(0)?.into();
        result.push((run, row.get(2)?));
    }
    Ok(result)
}

fn commit_page(
    db: &Connection,
    scope: &str,
    started: i64,
    next: Option<i64>,
    snapshots: &[Value],
) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    for snapshot in snapshots {
        let meta = &snapshot["metadata"];
        if db.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE repository_id=? AND run_id=? AND run_attempt=?)",
            params![text(&meta["repositoryId"]),text(&meta["runId"]),meta["runAttempt"].as_i64()], |r|r.get::<_,bool>(0))? {
            continue;
        }
        let (key, updated) = snapshot::save(db, meta, snapshot)?;
        if updated {
            changed.push(key);
        }
    }
    maintenance::advance(db, scope, started, next, changed.len() as i64)?;
    Ok(changed)
}

async fn discover_pages(app: &App, reader: &Reader, identity: &Value, scope: &str) -> Result<()> {
    let previous = app.db.with(|db| maintenance::progress(db, scope))?;
    let started = previous.started.unwrap_or_else(now);
    let since = previous.succeeded.map(|ms| ms - maintenance::OVERLAP);
    let first = previous.next_page.unwrap_or(1);
    for number in first..first + 4 {
        let Some(token) = access(app, identity).await? else {
            break;
        };
        let snapshots = reader.discover(identity, &token, number).await?;
        let done = since.is_none()
            || snapshots.len() < 30
            || snapshots.iter().any(|s| {
                s["run"]["createdAt"]
                    .as_i64()
                    .is_some_and(|ms| Some(ms) < since)
            });
        let changed = app.db.write(|db| {
            commit_page(
                db,
                scope,
                started,
                (!done).then_some(number + 1),
                &snapshots,
            )
        })?;
        for key in changed {
            app.changed(Some(&key));
        }
        if done {
            break;
        }
    }
    Ok(())
}

fn uses_action(snapshot: &Value) -> bool {
    snapshot["usesAction"] == true
        || snapshot["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|job| {
                job["steps"].as_array().into_iter().flatten().any(|step| {
                    matches!(
                        text(&step["name"]),
                        "Evaluate sets and validate ownership"
                            | "Import prerequisites and execute the group"
                    )
                })
            })
}

fn save(app: &App, run: &Value, snapshot: &Value) -> Result<String> {
    let (key, changed) = app.db.write(|db| snapshot::save(db, run, snapshot))?;
    if changed {
        app.changed(Some(&key));
    }
    Ok(key)
}

async fn refresh(app: &App, reader: &Reader, ready: &Notify, identity: &Value) -> Result<()> {
    let Some(token) = access(app, identity).await? else {
        return Ok(());
    };
    let mut snapshot = reader.read(identity, &token).await?;
    let (state, attempts) = app.db.with(|db| {
        let previous = store::github(db, text(&identity["id"]))?.unwrap_or_default();
        Ok((
            text(&previous["reportState"]).to_owned(),
            previous["reportAttempts"].as_i64().unwrap_or_default(),
        ))
    })?;
    let complete = snapshot["run"]["status"] == "completed" && snapshot["jobsTruncated"] == false;
    let action = uses_action(&snapshot);
    if complete && action && state.is_empty() {
        snapshot["reportState"] = "pending".into();
    }
    let key = save(app, identity, &snapshot)?;

    // Commit the workflow outcome first. Artifacts can lag the webhook and
    // retries must remain bounded even across collector restarts.
    if (!complete && action) || snapshot["reportState"] == "pending" || state == "pending" {
        let run = app
            .db
            .with(|db| store::run(db, &key))?
            .context("Missing GitHub run")?;
        let imported = artifacts::reports(app, reader, &run, &snapshot, None)
            .await
            .unwrap_or(false);
        if action {
            checks::schedule(app, ready, &run, &snapshot).await?;
        }
        if complete {
            let attempts = attempts + 1;
            let state = if imported {
                "complete"
            } else if attempts >= 3 {
                "unavailable"
            } else {
                "pending"
            };
            snapshot["reportState"] = state.into();
            snapshot["reportAttempts"] = attempts.into();
            save(app, &run, &snapshot)?;
            if state == "unavailable" {
                eprintln!(
                    "Combined build report unavailable for {} run {}.",
                    text(&run["repository"]),
                    text(&run["runId"])
                );
            }
        }
    }
    Ok(())
}

pub(super) async fn run(app: &App, ready: &Notify) {
    let reader = Reader::new(app.client.clone());
    let mut schedule = Schedule::default();
    let mut upgrades = app.db.read(artifacts::upgrades).await.unwrap_or_default();
    loop {
        if schedule
            .tick(app, &reader, ready, &mut upgrades)
            .await
            .is_err()
        {
            eprintln!("GitHub status refresh unavailable. Retrying.");
        }
        tokio::time::sleep(Duration::from_millis(INTERVAL as u64)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::Uri, response::IntoResponse, routing::get};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn attempt_reader_paginates_revalidates_and_keeps_http_errors_private() -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let router = Router::new().fallback(get(move |uri:Uri, headers:HeaderMap| {
            let counter = counted.clone();
            async move {
                counter.fetch_add(1,Ordering::SeqCst);
                assert_eq!(headers["authorization"], "Bearer collector-token");
                if headers.contains_key(IF_NONE_MATCH) {
                    assert_eq!(headers[IF_NONE_MATCH],"\"version\"");
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                let workflow = json!({"id":123,"run_attempt":2,"status":"completed","conclusion":"failure",
                    "repository":{"id":10,"full_name":"team/live"},
                    "referenced_workflows":[{"path":"nix-ocaml/nix-ci-build-action/.github/workflows/build.yml@v1"}]});
                let value = match uri.path() {
                    "/repos/team/live/actions/runs/123/attempts/2" => workflow,
                    "/repos/team/live/actions/runs/123/attempts/2/jobs" => {
                        let id = match uri.query().unwrap() {
                            "per_page=100&page=1" => 456,
                            "per_page=100&page=2" => 457,
                            _ => unreachable!(),
                        };
                        json!({"total_count":2,"jobs":[{"id":id,"run_attempt":2,"status":"completed",
                            "steps":[{"number":1,"name":"Install Nix","conclusion":"failure"}]}]})
                    }
                    "/repos/team/live/actions/runs" => json!({"workflow_runs":[workflow]}),
                    _ => return (StatusCode::TOO_MANY_REQUESTS,[("retry-after","60")],"private error body").into_response(),
                };
                ([(ETAG,"\"version\"")],Json(value)).into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut reader = Reader::new(
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        );
        reader.api = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut run =
            json!({"repository":"team/live","repositoryId":"10","runId":"123","runAttempt":2});
        for _ in 0..2 {
            let fetched = reader.read(&run, "collector-token").await?;
            assert_eq!(fetched["jobs"][1]["id"], "457");
            assert_eq!(fetched["jobs"][0]["steps"][0]["name"], "Install Nix");
            assert_eq!(fetched["jobsTruncated"], false);
            assert!(uses_action(&fetched));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        let runs = reader.discover(&run, "collector-token", 1).await?;
        assert_eq!(runs[0]["source"], "discovery");
        run["repositoryId"] = "999".into();
        assert!(reader.read(&run, "collector-token").await.is_err());
        assert!(reader.discover(&run, "collector-token", 1).await.is_err());
        let err = reader
            .get(&run, "/no-access", "collector-token")
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "GitHub reconciliation HTTP 429");
        assert_eq!(err.downcast_ref::<HttpFailure>().unwrap().retry_ms, 60_000);
        run["repository"] = "../evil".into();
        let count = calls.load(Ordering::SeqCst);
        assert!(reader.read(&run, "collector-token").await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), count);
        server.abort();
        Ok(())
    }

    #[test]
    fn history_and_active_runs_share_slots_without_starvation() {
        let mut schedule = Schedule::default();
        let ready = |total| {
            (1..=total)
                .map(|i| (json!({"id":i.to_string()}), i > 7))
                .collect::<Vec<_>>()
        };
        let first = schedule.batch(ready(9u32), 0);
        let second = schedule.batch(ready(9), 0);
        assert_eq!(first[4]["id"], "8");
        assert_eq!(second[4]["id"], "9");
        let unique: HashSet<_> = first
            .iter()
            .chain(second.iter())
            .map(|v| text(&v["id"]))
            .collect();
        assert_eq!(unique.len(), 9);
        schedule.failures.insert(
            "2".into(),
            Backoff {
                count: 1,
                retry_at: 100,
            },
        );
        let third = schedule.batch(ready(7), 10);
        assert_eq!(third.len(), 5);
        assert!(third.iter().all(|r| r["id"] != "2"));
    }

    #[test]
    fn discovery_resumes_after_restart_and_preserves_known_job_details() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("live.sqlite");
        let db = crate::Db::open(&path)?;
        db.with(crate::sync::init)?;
        let scope = "repo:10";
        let raw = json!({"id":123,"run_attempt":2,"status":"completed","conclusion":"failure",
            "repository":{"id":10,"full_name":"team/live"}});
        let first = snapshot::normalize(&raw, "discovery", vec![], true)?;
        db.write(|db| commit_page(db, scope, 1000, Some(2), std::slice::from_ref(&first)))?;
        assert_eq!(db.with(pending)?.len(), 1);
        let outcome = snapshot::normalize(
            &raw,
            "api",
            vec![json!({"status":"completed","id":"456"})],
            false,
        )?;
        let (key, _) = db.write(|db| snapshot::save(db, &outcome["metadata"], &outcome))?;
        db.with(|db| maintenance::failure(db, scope))?;
        drop(db);
        let db = crate::Db::open(&path)?;
        db.with(crate::sync::init)?;
        let scan = db.with(|db| maintenance::progress(db, scope))?;
        assert_eq!(scan.next_page, Some(2));
        assert_eq!(scan.started, Some(1000));
        assert!(scan.failed.is_some());
        db.write(|db| commit_page(db, scope, 1000, None, &[first]))?;
        let state = db.with(|db| {
            maintenance::health(db, &[json!({"repositoryId":"10","repository":"team/live"})])
        })?;
        assert_eq!(state["repositories"][0]["discovered"], 1);
        assert_eq!(state["repositories"][0]["lastSuccess"], 1000);
        assert!(state["repositories"][0]["lastFailure"].is_null());
        assert!(db.with(pending)?.is_empty());
        assert_eq!(
            db.with(|db| store::github(db, &key))?.unwrap()["jobs"][0]["id"],
            "456"
        );
        Ok(())
    }

    #[tokio::test]
    async fn completed_outcome_precedes_artifact_recovery_and_retry_budget_survives_restart()
    -> Result<()> {
        let polls = Arc::new(AtomicUsize::new(0));
        let requests = polls.clone();
        let router=Router::new().fallback(get(move|uri:Uri,headers:HeaderMap|{
            let requests=requests.clone();
            async move {
                assert_eq!(headers["authorization"],"Bearer collector-token");
                let result=match uri.path() {
                    "/repos/team/live/actions/runs/123/attempts/2" => json!({
                        "id":123,"run_attempt":2,"status":"completed","conclusion":"failure",
                        "repository":{"id":10,"full_name":"team/live"}
                    }),
                    "/repos/team/live/actions/runs/123/attempts/2/jobs" => json!({"total_count":1,
                        "jobs":[{"id":1234,"run_attempt":2,"status":"completed","conclusion":"failure",
                        "steps":[{"number":1,"name":"Import prerequisites and execute the group","status":"completed","conclusion":"failure"}]}]
                    }),
                    "/repos/team/live/actions/runs/123/artifacts" => {
                        requests.fetch_add(1,Ordering::SeqCst);
                        json!({"total_count":0,"artifacts":[]})
                    }
                    _=>unreachable!(),
                };
                Json(result)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("collector.sqlite");
        let meta =
            json!({"repository":"team/live","repositoryId":"10","runId":"123","runAttempt":2});
        let (key, _) = crate::Db::open(&path)?.write(|tx| store::upsert_run(tx, &meta, true))?;
        for attempt in 1..=3 {
            let mut app = App::test(crate::Db::open(&path)?);
            app.github_token = Some("collector-token".into());
            let mut reader = Reader::new(Client::builder().no_proxy().build()?);
            reader.api = format!("http://{addr}");
            let (run, _) = app.db.with(pending)?.pop().unwrap();
            refresh(&app, &reader, &Notify::new(), &run).await?;
            let snapshot = app.db.with(|db| store::github(db, &key))?.unwrap();
            assert_eq!(snapshot["run"]["conclusion"], "failure");
            assert_eq!(snapshot["reportAttempts"], attempt);
            assert_eq!(
                snapshot["reportState"],
                if attempt < 3 {
                    "pending"
                } else {
                    "unavailable"
                }
            );
        }
        assert!(crate::Db::open(&path)?.with(pending)?.is_empty());
        assert_eq!(polls.load(Ordering::SeqCst), 3);
        server.abort();
        Ok(())
    }
}
