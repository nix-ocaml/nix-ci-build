//! One process serves the browser and reporter protocols. All changes pass
//! through one durable SQLite writer. Expensive reads get separate WAL snapshots.
pub mod accounts;
pub mod archive;
pub mod auth;
pub mod http;
pub mod logs;
pub mod objects;
pub mod rpc;
pub mod store;
pub mod sync;
mod validate;
pub mod views;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, broadcast};
use tokio_util::sync::CancellationToken;

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}
pub fn canonical(v: &Value) -> String {
    let mut bytes = Vec::new();
    nix_ci_plan_import::Canonical(v)
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut bytes,
            nix_ci_plan_import::JsNumbers,
        ))
        .expect("serializing JSON to memory");
    String::from_utf8(bytes).expect("JSON is UTF-8")
}
pub fn run_path(key: &str) -> String {
    static GITHUB: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i-u)^github:([a-z0-9-]+)/([a-z0-9._-]+):([1-9][0-9]*):([1-9][0-9]*)$")
            .unwrap()
    });
    if let Some(m) = GITHUB.captures(key)
        && !matches!(&m[2], "." | "..")
    {
        return format!(
            "/{}/{}/runs/{}/attempts/{}",
            m[1].to_ascii_lowercase(),
            m[2].to_ascii_lowercase(),
            &m[3],
            &m[4]
        );
    }
    const ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    format!(
        "/runs/{}",
        percent_encoding::utf8_percent_encode(key, ESCAPE)
    )
}
pub fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

#[derive(Clone)]
pub struct Db {
    writer: Arc<Mutex<Connection>>,
    path: Arc<PathBuf>,
    readers: Arc<Semaphore>,
}
// On a single-core machine, even a short synchronous call can queue behind
// a large writer transaction. Let Tokio continue serving health probes,
// sockets and session revocations on a replacement worker meanwhile.
fn sqlite<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if Handle::try_current().is_ok_and(|h| h.runtime_flavor() == RuntimeFlavor::MultiThread) {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}
impl Db {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(include_str!("schema.sql"))?;
        let db = Self {
            writer: Arc::new(Mutex::new(conn)),
            path: Arc::new(path.to_owned()),
            readers: Arc::new(Semaphore::new(3)),
        };
        db.write(|tx| store::backfill(tx))?;
        Ok(db)
    }
    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        sqlite(|| {
            let conn = self
                .writer
                .lock()
                .map_err(|_| anyhow!("writer unavailable"))?;
            f(&conn)
        })
    }
    pub fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        sqlite(|| {
            let mut conn = self
                .writer
                .lock()
                .map_err(|_| anyhow!("writer unavailable"))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = f(&tx)?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.with(f)).await?
    }
    pub async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if self.path.as_path() == Path::new(":memory:") {
            return self.run(f).await;
        }
        let path = self.path.clone();
        let permit = self.readers.clone().acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut conn = Connection::open_with_flags(&*path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_secs(5))?;
            let tx = conn.transaction()?;
            f(&tx)
        })
        .await?
    }
}

#[derive(Clone)]
pub struct App {
    pub db: Db,
    pub accounts: Option<Arc<accounts::GitHubApp>>,
    pub views: Arc<views::Views>,
    pub client: reqwest::Client,
    pub shutdown: CancellationToken,
    pub github_token: Option<String>,
    pub stale_after_ms: i64,
    pub objects: Option<Arc<objects::Bucket>>,
    pub changes: broadcast::Sender<Change>,
    pub viewers: Arc<Semaphore>,
    pub public_url: String,
    pub auth: Arc<auth::Auth>,
    pub compacted: CancellationToken,
}
#[derive(Clone)]
pub enum Change {
    Access,
    Invalidate(Option<String>),
}
impl App {
    pub fn changed(&self, key: Option<&str>) {
        let _ = self.changes.send(Change::Invalidate(key.map(String::from)));
    }
    pub fn access_changed(&self) {
        let _ = self.changes.send(Change::Access);
    }
}

pub fn allowed(ids: Option<&HashSet<String>>, run: &Value) -> bool {
    ids.is_none_or(|set| {
        run["repositoryId"]
            .as_str()
            .is_some_and(|id| set.contains(id))
    })
}
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}
pub type ApiResult<T> = std::result::Result<T, ApiError>;
impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}
impl std::error::Error for ApiError {}
impl From<anyhow::Error> for ApiError {
    fn from(_: anyhow::Error) -> Self {
        Self::new(500, "The request could not be completed")
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(json!({"error":self.message})),
        )
            .into_response()
    }
}

#[cfg(test)]
impl App {
    pub fn test(db: Db) -> Self {
        let compacted = CancellationToken::new();
        compacted.cancel();
        Self {
            db,
            accounts: None,
            views: Arc::new(views::Views::new()),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            shutdown: CancellationToken::new(),
            github_token: None,
            stale_after_ms: 90000,
            objects: None,
            changes: broadcast::channel(128).0,
            viewers: Arc::new(Semaphore::new(32)),
            public_url: "http://127.0.0.1:8799".into(),
            auth: Arc::new(auth::Auth::test()),
            compacted,
        }
    }
}
