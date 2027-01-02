//! GitHub ingestion, periodic reconciliation and impact checks. All external
//! requests go to fixed API paths derived from validated repository identities.
mod artifacts;
mod checks;
mod maintenance;
mod reconcile;
mod snapshot;

use anyhow::Result;
use chrono::DateTime;
use rusqlite::Connection;
use serde_json::Value;
use tokio::sync::Notify;

use crate::{App, now_ms as now};

pub use maintenance::health;
pub use snapshot::{ingest, update_snapshot};

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
const API: &str = "https://api.github.com";

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn timestamp(value: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(text(value))
        .ok()
        .map(|d| d.timestamp_millis())
}

fn valid_repository(name: &str) -> bool {
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    };
    name.split_once('/')
        .is_some_and(|(owner, repo)| valid(owner) && valid(repo))
}

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch("
      CREATE TABLE IF NOT EXISTS github_scans (
        scope TEXT PRIMARY KEY, succeeded INTEGER, failed INTEGER,
        started INTEGER, next_page INTEGER, discovered INTEGER NOT NULL DEFAULT 0
      ) STRICT;
      CREATE TABLE IF NOT EXISTS github_retries (
        guid TEXT PRIMARY KEY, delivery_id INTEGER NOT NULL, failed INTEGER NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL, recovered INTEGER
      ) STRICT;
      CREATE TABLE IF NOT EXISTS impact_checks (
        run_key TEXT PRIMARY KEY, target TEXT NOT NULL, due INTEGER, attempts INTEGER NOT NULL DEFAULT 0
      ) STRICT;
    ")?;
    Ok(())
}

pub async fn run(app: App) {
    if app.accounts.is_none() && app.github_token.is_none() {
        return;
    }
    let ready = Notify::new();
    let background = async {
        tokio::join!(
            maintenance::run(&app),
            reconcile::run(&app, &ready),
            checks::run(&app, &ready)
        );
    };
    tokio::select! {
        _ = app.shutdown.cancelled() => (),
        _ = background => (),
    }
}
