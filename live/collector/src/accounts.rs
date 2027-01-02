//! Dashboard access is the intersection of an App installation and the
//! signed-in user's own GitHub permissions. Reporter authentication is separate.
mod client;
mod credentials;
mod http;
mod inventory;
mod store;
#[cfg(test)]
mod tests;

use aes_gcm::Aes256Gcm;
use anyhow::{Context, Result, bail, ensure};
use axum::http::HeaderMap;
use jsonwebtoken::EncodingKey;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use url::Url;

use crate::{ApiError, ApiResult, App, Db, now_ms};

pub use client::github_status;
pub use http::router;
use inventory::TokenCache;

const ACCESS_TTL: i64 = 300_000;
const SESSION_SECONDS: i64 = 7 * 24 * 3600;
const SIGN_IN: &str = "Sign in with GitHub to view these builds";

pub struct GitHubApp {
    db: Db,
    client: reqwest::Client,
    pub app_id: String,
    pub public_url: String,
    admin_ids: HashSet<String>,
    client_id: String,
    client_secret: String,
    signing_key: EncodingKey,
    webhook_secret: String,
    cipher: Aes256Gcm,
    install_url: OnceCell<String>,
    cache: Mutex<TokenCache>,
    pending: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    #[cfg(test)]
    test_origin: Option<String>,
}

#[derive(Debug)]
struct Session {
    user_id: String,
    user: Value,
    csrf: String,
    refreshed_at: i64,
}

impl Session {
    fn fresh(&self) -> bool {
        self.refreshed_at > 0 && now_ms() - self.refreshed_at < ACCESS_TTL
    }
}

struct Installation {
    id: String,
    account_id: String,
    login: String,
    kind: String,
    avatar: Option<String>,
    url: Option<String>,
    suspended: bool,
    write_checks: bool,
}

struct Repository {
    id: String,
    name: String,
    private: bool,
}

struct Membership {
    installation: Installation,
    repositories: Vec<Repository>,
}

fn valid_id(value: &str) -> bool {
    !value.starts_with('0')
        && value.bytes().all(|c| c.is_ascii_digit())
        && matches!(value.parse::<u64>(), Ok(1..=9_007_199_254_740_991))
}

fn id(value: &Value) -> Option<String> {
    let text = match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    valid_id(&text).then_some(text)
}

fn repo_name(value: &Value) -> Option<&str> {
    let name = value.as_str()?;
    let (owner, repo) = name.split_once('/')?;
    [owner, repo]
        .iter()
        .all(|s| {
            !matches!(*s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
        .then_some(name)
}

impl Installation {
    fn parse(value: &Value, app_id: &str, require_id: bool) -> Option<Self> {
        let account = &value["account"];
        if !matches!(account["type"].as_str(), Some("User" | "Organization"))
            || ((require_id || !value["app_id"].is_null())
                && id(&value["app_id"]).as_deref() != Some(app_id))
        {
            return None;
        }
        Some(Self {
            id: id(&value["id"])?,
            account_id: id(&account["id"])?,
            login: account["login"].as_str()?.into(),
            kind: account["type"].as_str()?.into(),
            avatar: account["avatar_url"].as_str().map(str::to_owned),
            url: value["html_url"].as_str().map(str::to_owned),
            suspended: !value["suspended_at"].is_null(),
            write_checks: value["permissions"]["checks"] == "write",
        })
    }

    fn status(&self) -> &'static str {
        if self.suspended {
            "suspended"
        } else {
            "active"
        }
    }
}

impl Repository {
    fn parse(value: &Value) -> Option<Self> {
        Some(Self {
            id: id(&value["id"])?,
            name: repo_name(&value["full_name"])?.to_ascii_lowercase(),
            private: value["private"].as_bool().unwrap_or(false),
        })
    }
}

fn origin(value: &str) -> Result<String> {
    let url = Url::parse(value).context("NIX_CI_LIVE_PUBLIC_URL must be an absolute origin")?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/"
            && (url.scheme() == "https" || (url.scheme() == "http" && loopback)),
        "NIX_CI_LIVE_PUBLIC_URL must be an HTTPS origin (HTTP is allowed only on loopback)"
    );
    Ok(url.origin().ascii_serialization())
}

impl GitHubApp {
    pub fn from_env(db: Db, client: reqwest::Client) -> Result<Option<Self>> {
        Self::configure(
            db,
            client,
            |name| env::var(name).ok(),
            |path| Ok(fs::read(path)?),
        )
    }

    fn configure(
        db: Db,
        client: reqwest::Client,
        get: impl Fn(&str) -> Option<String>,
        read_key: impl FnOnce(&str) -> Result<Vec<u8>>,
    ) -> Result<Option<Self>> {
        match get("NIX_CI_LIVE_ACCESS_MODE").as_deref() {
            None | Some("" | "local") => return Ok(None),
            Some("github") => (),
            _ => bail!("NIX_CI_LIVE_ACCESS_MODE must be local or github"),
        }
        let required = |name: &str| {
            get(name)
                .filter(|s| !s.trim().is_empty())
                .with_context(|| format!("{name} is required in GitHub access mode"))
        };
        let public_url = origin(&required("NIX_CI_LIVE_PUBLIC_URL")?)?;
        let app_id = required("NIX_CI_LIVE_GITHUB_APP_ID")?;
        ensure!(
            valid_id(&app_id),
            "NIX_CI_LIVE_GITHUB_APP_ID must be a positive integer"
        );
        let admin_ids = get("NIX_CI_LIVE_ADMIN_IDS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        ensure!(
            admin_ids.iter().all(|s| valid_id(s)),
            "NIX_CI_LIVE_ADMIN_IDS must contain numeric GitHub user IDs"
        );
        let webhook_secret = required("NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET")?;
        ensure!(
            webhook_secret.len() >= 32,
            "NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET must contain at least 32 bytes"
        );
        let session_secret = required("NIX_CI_LIVE_SESSION_SECRET")?;
        ensure!(
            session_secret.len() >= 32,
            "NIX_CI_LIVE_SESSION_SECRET must contain at least 32 bytes"
        );
        let key_file = required("NIX_CI_LIVE_GITHUB_PRIVATE_KEY_FILE")?;
        let key_error = "GitHub App private key must be a readable RSA PEM private key";
        let signing_key = EncodingKey::from_rsa_pem(&read_key(&key_file).context(key_error)?)
            .context(key_error)?;
        let app = Self {
            db,
            client,
            public_url,
            app_id,
            admin_ids,
            webhook_secret,
            signing_key,
            client_id: required("NIX_CI_LIVE_GITHUB_CLIENT_ID")?,
            client_secret: required("NIX_CI_LIVE_GITHUB_CLIENT_SECRET")?,
            cipher: credentials::cipher(&session_secret),
            install_url: OnceCell::new(),
            cache: Mutex::default(),
            pending: Mutex::default(),
            #[cfg(test)]
            test_origin: None,
        };
        // Parsing a PEM does not necessarily check that it can be used for signing.
        app.app_jwt().context(key_error)?;
        app.db.with(store::init)?;
        Ok(Some(app))
    }

    // Serialize refreshes for one user or repository without holding the DB
    // during network IO. Release the keys once all concurrent requests drain.
    fn pending(&self, key: String) -> Arc<AsyncMutex<()>> {
        let mut map = self.pending.lock().unwrap();
        map.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = map.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        map.insert(key, Arc::downgrade(&lock));
        lock
    }

    fn require_session(&self, headers: &HeaderMap) -> ApiResult<Session> {
        self.session(headers)?
            .ok_or_else(|| ApiError::new(401, SIGN_IN))
    }

    async fn refresh_session(&self, headers: &HeaderMap, force: bool) -> ApiResult<Session> {
        let session = self.require_session(headers)?;
        if !force && session.fresh() {
            return Ok(session);
        }
        let _lock = self
            .pending(format!("user:{}", session.user_id))
            .lock_owned()
            .await;
        // Recheck after waiting for any concurrent refresh or sign-in.
        let current = self.require_session(headers)?;
        if !current.fresh() || (force && current.refreshed_at == session.refreshed_at) {
            self.refresh_user(&current.user_id)
                .await
                .map_err(client::api_error)?;
        }
        self.require_session(headers)
    }

    fn cached_ids(&self, headers: &HeaderMap) -> ApiResult<Option<HashSet<String>>> {
        let hash = self
            .session_hash(headers)
            .ok_or_else(|| ApiError::new(401, SIGN_IN))?;
        // Validate session, TTL and grants in the same database snapshot.
        self.db
            .with(|db| {
                let Some(session) = store::session(db, &hash, now_ms())? else {
                    return Ok(None);
                };
                Ok(Some(if session.fresh() {
                    Some(store::repository_ids(db, &session.user_id)?)
                } else {
                    None
                }))
            })?
            .ok_or_else(|| ApiError::new(401, SIGN_IN))
    }
}

pub async fn viewer(app: &App, headers: &HeaderMap) -> ApiResult<Option<HashSet<String>>> {
    let Some(github) = &app.accounts else {
        return Ok(None);
    };
    if let Some(ids) = github.cached_ids(headers)? {
        return Ok(Some(ids));
    }
    github.refresh_session(headers, false).await?;
    cached_viewer(app, headers)
}

// No network IO on the SSE hot path. Empty grants pause notifications while
// permissions are stale. Only a revoked/expired session should cause logout.
pub fn cached_viewer(app: &App, headers: &HeaderMap) -> ApiResult<Option<HashSet<String>>> {
    let Some(github) = &app.accounts else {
        return Ok(None);
    };
    Ok(Some(github.cached_ids(headers)?.unwrap_or_default()))
}

#[cfg(test)]
pub(crate) fn test_application(db: Db, origin: String) -> Result<GitHubApp> {
    let mut app = tests::application(db)?;
    app.test_origin = Some(origin);
    Ok(app)
}
