//! Recover missed webhook deliveries. Persist scan cursors and redelivery
//! attempts, but never response bodies, webhook payloads or tokens.
use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, ensure};
use indexmap::IndexMap;
use reqwest::header::{HeaderMap, LINK};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use url::Url;

use super::{DAY, MINUTE, now, text, timestamp};
use crate::{
    App,
    accounts::{GitHubApp, github_status},
};

const WINDOW: i64 = 3 * DAY;
pub(super) const OVERLAP: i64 = 5 * MINUTE;
const MAX_ATTEMPTS: i64 = 5;

#[derive(Default)]
pub(super) struct Scan {
    pub succeeded: Option<i64>,
    pub failed: Option<i64>,
    pub started: Option<i64>,
    pub next_page: Option<i64>,
    discovered: i64,
}

pub(super) fn progress(db: &Connection, scope: &str) -> Result<Scan> {
    Ok(db
        .query_row(
            "SELECT succeeded,failed,started,next_page,discovered FROM github_scans WHERE scope=?",
            [scope],
            |r| {
                Ok(Scan {
                    succeeded: r.get(0)?,
                    failed: r.get(1)?,
                    started: r.get(2)?,
                    next_page: r.get(3)?,
                    discovered: r.get(4)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

fn success(db: &Connection, scope: &str, started: i64) -> Result<()> {
    db.execute("INSERT INTO github_scans(scope,succeeded) VALUES (?,?)
        ON CONFLICT(scope) DO UPDATE SET succeeded=excluded.succeeded,failed=NULL,started=NULL,next_page=NULL",
        params![scope,started])?;
    Ok(())
}

pub(super) fn failure(db: &Connection, scope: &str) -> Result<()> {
    db.execute(
        "INSERT INTO github_scans(scope,failed) VALUES (?,?)
        ON CONFLICT(scope) DO UPDATE SET failed=excluded.failed",
        params![scope, now()],
    )?;
    Ok(())
}

pub(super) fn advance(
    db: &Connection,
    scope: &str,
    started: i64,
    next: Option<i64>,
    count: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO github_scans(scope,started,next_page,discovered) VALUES (?,?,?,?)
        ON CONFLICT(scope) DO UPDATE SET started=excluded.started,next_page=excluded.next_page,
          discovered=discovered+excluded.discovered",
        params![scope, started, next, count],
    )?;
    if next.is_none() {
        success(db, scope, started)?;
    }
    Ok(())
}

pub fn health(db: &Connection, repositories: &[Value]) -> Result<Value> {
    health_at(db, repositories, now())
}

fn health_at(db: &Connection, repos: &[Value], at: i64) -> Result<Value> {
    let scan = |scope: &str, ttl: i64| -> Result<Value> {
        let row = progress(db, scope)?;
        Ok(json!({"lastSuccess":row.succeeded,"lastFailure":row.failed,
            "stale":row.succeeded.is_none_or(|ms| at - ms > ttl),
            "catchingUp":row.next_page.is_some(),"discovered":row.discovered}))
    };
    let mut deliveries = scan("deliveries", 5 * MINUTE)?;
    db.query_row(
        "SELECT count(*), count(recovered), count(*)-count(recovered),
        count(*) FILTER (WHERE recovered IS NULL AND attempts>=? AND retry_at<=?)
        FROM github_retries WHERE failed >= ?",
        params![MAX_ATTEMPTS, at, at - WINDOW],
        |r| {
            for (index, key) in ["failed", "recovered", "outstanding", "exhausted"]
                .iter()
                .enumerate()
            {
                deliveries[*key] = r.get::<_, i64>(index)?.into();
            }
            Ok(())
        },
    )?;
    let mut details = Vec::new();
    for repo in repos {
        let mut item = scan(
            &format!("repo:{}", text(&repo["repositoryId"])),
            repos.len().max(5) as i64 * MINUTE,
        )?;
        item["repository"] = repo["repository"].clone();
        details.push(item);
    }
    Ok(
        json!({"deliveries":deliveries,"installations":scan("installations",15*MINUTE)?,"repositories":details}),
    )
}

fn next_cursor(headers: &HeaderMap) -> Result<Option<String>> {
    for link in headers.get_all(LINK) {
        for part in link.to_str()?.split(',') {
            if !part.split(';').any(|p| p.trim() == "rel=\"next\"") {
                continue;
            }
            let href = part
                .split_once('<')
                .and_then(|(_, rest)| rest.split_once('>'))
                .context("Invalid GitHub delivery link")?
                .0;
            let url = Url::parse(href)?;
            let cursor = url
                .query_pairs()
                .find(|(key, value)| key == "cursor" && !value.is_empty())
                .context("Invalid GitHub delivery cursor")?
                .1
                .into_owned();
            return Ok(Some(cursor));
        }
    }
    Ok(None)
}

#[derive(Default)]
struct History {
    successes: IndexMap<String, i64>,
    failures: IndexMap<String, (i64, i64)>,
}

impl History {
    fn page(&mut self, page: &Value, since: i64) -> Result<bool> {
        let mut more = true;
        for delivery in page.as_array().context("Invalid GitHub delivery history")? {
            let at =
                timestamp(&delivery["delivered_at"]).context("Invalid GitHub delivery time")?;
            if at < since {
                more = false;
                continue;
            }
            // Delivery IDs exceed the JavaScript safe integer range. Keep them as
            // exact signed 64-bit values right through to the POST URL.
            let id = delivery["id"]
                .as_i64()
                .filter(|id| *id > 0)
                .context("Invalid GitHub delivery ID")?;
            let guid = text(&delivery["guid"]);
            ensure!(!guid.is_empty(), "Invalid GitHub delivery GUID");
            if delivery["status"] == "OK"
                || matches!(delivery["status_code"].as_i64(), Some(200..=299))
            {
                self.successes.insert(guid.to_string(), at);
            } else if delivery["status"] != "Pending" {
                self.failures.entry(guid.to_string()).or_insert((id, at));
            }
        }
        Ok(more)
    }

    fn commit(self, db: &Connection, started: i64) -> Result<Vec<Retry>> {
        let mut remember = db.prepare(
            "INSERT OR IGNORE INTO github_retries(guid,delivery_id,failed,retry_at)
            VALUES (?,?,?,?)",
        )?;
        for (guid, (id, at)) in self.failures {
            remember.execute(params![guid, id, at, started])?;
        }
        let mut resolve =
            db.prepare("UPDATE github_retries SET recovered=? WHERE guid=? AND recovered IS NULL")?;
        for (guid, at) in self.successes {
            resolve.execute(params![at, guid])?;
        }
        db.execute(
            "DELETE FROM github_retries WHERE failed < ?",
            [started - WINDOW],
        )?;
        success(db, "deliveries", started)?;
        let mut due = db.prepare(
            "SELECT guid,delivery_id,attempts FROM github_retries
            WHERE recovered IS NULL AND attempts < ? AND retry_at <= ? ORDER BY retry_at LIMIT 10",
        )?;
        Ok(due
            .query_map(params![MAX_ATTEMPTS, started], |r| {
                Ok(Retry {
                    guid: r.get(0)?,
                    id: r.get(1)?,
                    attempts: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

struct Retry {
    guid: String,
    id: i64,
    attempts: i64,
}

impl Retry {
    fn reserve(&self, db: &Connection, at: i64) -> Result<bool> {
        let next = at + (MINUTE << (self.attempts + 1));
        Ok(db.execute(
            "UPDATE github_retries SET attempts=attempts+1,retry_at=?
             WHERE guid=? AND recovered IS NULL AND attempts=? AND retry_at<=?",
            params![next, self.guid, self.attempts, at],
        )? == 1)
    }
}

async fn deliveries(app: &App, github: &GitHubApp) -> Result<()> {
    let started = now();
    let scan = app.db.with(|db| progress(db, "deliveries"))?;
    let since = (started - WINDOW).max(scan.succeeded.unwrap_or(0) - OVERLAP);
    let mut seen = HashSet::new();
    let mut history = History::default();
    let mut cursor = None::<String>;
    loop {
        ensure!(
            seen.len() < 100 && seen.insert(cursor.clone()),
            "Incomplete GitHub delivery scan"
        );
        let mut path = String::from("/app/hook/deliveries?per_page=100");
        if let Some(value) = cursor {
            path.push_str("&cursor=");
            path.extend(url::form_urlencoded::byte_serialize(value.as_bytes()));
        }
        let (headers, page) = github.get(&path, &github.app_jwt()?).await?;
        cursor = next_cursor(&headers)?;
        if !history.page(&page, since)? || cursor.is_none() {
            break;
        }
    }
    let due = app.db.write(|db| history.commit(db, started))?;
    let mut rejected = false;
    for retry in due {
        // Reserve before POST. A timeout can mean GitHub accepted the request.
        // Only a successful delivery in another scan confirms recovery.
        if !app.db.with(|db| retry.reserve(db, now()))? {
            continue;
        }
        let path = format!("/app/hook/deliveries/{}/attempts", retry.id);
        if let Err(error) = github.post(&path, &github.app_jwt()?, None).await {
            if matches!(github_status(&error), Some(401 | 403 | 429)) {
                return Err(error);
            }
            rejected = true;
        }
    }
    ensure!(!rejected, "GitHub redelivery unavailable");
    Ok(())
}

fn warn(app: &App, scope: &str) {
    let first = app.db.with(|db| {
        let first = progress(db, scope)?.failed.is_none();
        failure(db, scope)?;
        Ok(first)
    });
    if first.unwrap_or(true) {
        eprintln!("GitHub {scope} refresh failed. Retrying automatically.");
    }
}

pub(super) async fn run(app: &App) {
    let Some(github) = app.accounts.as_ref() else {
        return;
    };
    let mut next_inventory = 0;
    loop {
        let started = now();
        if started >= next_inventory {
            let scan = async {
                if github.reconcile_installations().await? {
                    app.access_changed();
                }
                app.db.with(|db| success(db, "installations", started))
            };
            if scan.await.is_ok() {
                next_inventory = started + 5 * MINUTE;
            } else {
                warn(app, "installations");
            }
        }
        if deliveries(app, github).await.is_err() {
            warn(app, "deliveries");
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Db, sync::init};

    #[test]
    fn retries_are_durable_across_restarts_and_recovery_needs_a_success() -> Result<()> {
        let at = now();
        let timestamp = chrono::DateTime::from_timestamp_millis(at)
            .unwrap()
            .to_rfc3339();
        let delivery = |id: i64, guid: &str, status: u16| {
            json!({
                "id":id,"guid":guid,"status_code":status,"delivered_at":timestamp
            })
        };
        let mut history = History::default();
        let large_id = 9_007_199_254_740_993_i64;
        history.page(
            &json!([
                delivery(10, "recovered", 200),
                delivery(large_id, "failed", 503)
            ]),
            at - WINDOW,
        )?;
        history.page(
            &json!([delivery(12, "failed", 503), delivery(14, "recovered", 503)]),
            at - WINDOW,
        )?;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("collector.sqlite");
        let db = Db::open(&path)?;
        db.with(init)?;
        let due = db.write(|tx| history.commit(tx, at))?;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, large_id);
        assert!(db.with(|db| due[0].reserve(db, at))?);
        assert!(!db.with(|db| due[0].reserve(db, at))?);
        drop(db);
        let db = Db::open(path)?;
        db.with(init)?;
        let state = db.with(|db| health_at(db, &[], at))?;
        assert_eq!(state["deliveries"]["failed"], 2);
        assert_eq!(state["deliveries"]["recovered"], 1);
        assert_eq!(state["deliveries"]["outstanding"], 1);
        assert!(
            db.write(|tx| History::default().commit(tx, at + MINUTE))?
                .is_empty()
        );
        for i in 1..=5 {
            let time = at + i * 60 * MINUTE;
            let due = db.write(|tx| History::default().commit(tx, time))?;
            if i == 5 {
                assert!(due.is_empty());
                let state = db.with(|db| health_at(db, &[], time))?;
                assert_eq!(state["deliveries"]["exhausted"], 1);
            } else {
                assert_eq!(due.len(), 1);
                assert!(db.with(|db| due[0].reserve(db, time))?);
            }
        }
        let mut acknowledged = History::default();
        acknowledged.page(&json!([delivery(55, "failed", 201)]), at - WINDOW)?;
        db.write(|tx| acknowledged.commit(tx, at + 6 * 60 * MINUTE))?;
        assert_eq!(
            db.with(|db| health_at(db, &[], at))?["deliveries"]["recovered"],
            2
        );
        db.write(|tx| History::default().commit(tx, at + 4 * DAY))?;
        assert_eq!(
            db.with(|db| health_at(db, &[], at + 4 * DAY))?["deliveries"]["failed"],
            0
        );
        Ok(())
    }

    #[test]
    fn malformed_delivery_pages_cannot_advance_checkpoint() -> Result<()> {
        let mut headers = HeaderMap::new();
        headers.insert(LINK,"<https://api.github.com/app/hook/deliveries?cursor=a%26b>; rel=\"next\", <https://other/>; rel=\"prev\"".parse()?);
        assert_eq!(next_cursor(&headers)?.as_deref(), Some("a&b"));
        headers.insert(LINK, "<https://other/>; rel=\"next\"".parse()?);
        assert!(next_cursor(&headers).is_err());
        let mut history = History::default();
        assert!(history.page(&Value::Null, 0).is_err());
        assert!(
            history
                .page(
                    &json!([{"id":u64::MAX,"guid":"large","delivered_at":"2026-11-13T00:00:15Z"}]),
                    0
                )
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn delivery_scan_pages_before_post_and_handles_rejected_redeliveries_independently()
    -> Result<()> {
        use axum::{
            Json, Router,
            http::{Method, StatusCode, Uri},
            response::IntoResponse,
        };
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let posts = calls.clone();
        let timestamp = chrono::Utc::now().to_rfc3339();
        let router=Router::new().fallback(move|uri:Uri,method:Method| {
            let posts=posts.clone();
            let timestamp=timestamp.clone();
            async move {
                if method==Method::POST {
                    posts.lock().unwrap().push(uri.path().to_string());
                    return if uri.path().ends_with("/42/attempts") {StatusCode::UNPROCESSABLE_ENTITY} else {StatusCode::ACCEPTED}.into_response();
                }
                assert_eq!(uri.path(),"/app/hook/deliveries");
                let delivery=|id:i64|json!({"id":id,"guid":format!("failed-{id}"),"status_code":503,"delivered_at":timestamp});
                match uri.query().unwrap() {
                    "per_page=100" => ([(LINK,"<https://api.github.com/app/hook/deliveries?cursor=part%262>; rel=\"next\"")],Json(json!([delivery(42)]))).into_response(),
                    "per_page=100&cursor=part%262" => Json(json!([delivery(9007199254740993)])).into_response(),
                    _ => unreachable!(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let app = App::test(Db::open(":memory:")?);
        let github = crate::accounts::test_application(app.db.clone(), format!("http://{addr}"))?;
        let err = deliveries(&app, &github).await.unwrap_err();
        assert_eq!(err.to_string(), "GitHub redelivery unavailable");
        deliveries(&app, &github).await?;
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "/app/hook/deliveries/42/attempts",
                "/app/hook/deliveries/9007199254740993/attempts"
            ]
        );
        assert_eq!(
            app.db.with(|db| health(db, &[]))?["deliveries"]["outstanding"],
            2
        );
        server.abort();
        Ok(())
    }
}
