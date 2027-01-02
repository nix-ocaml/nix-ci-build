use anyhow::Result;
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::form_urlencoded;

use super::{GitHubApp, Installation, Session, client, id, store};
use crate::{ApiError, ApiResult, App, now_ms, sync};

pub fn router() -> Router<App> {
    [
        "/api/session",
        "/api/admin/health",
        "/webhooks/github",
        "/auth/github",
        "/auth/github/callback",
        "/auth/github/installed",
        "/api/connections/refresh",
        "/auth/logout",
    ]
    .into_iter()
    .fold(Router::new(), |router, path| router.route(path, any(route)))
}

fn json(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn redirect(location: &str, cookies: impl IntoIterator<Item = String>) -> ApiResult<Response> {
    let mut response =
        (StatusCode::SEE_OTHER, [(header::CACHE_CONTROL, "no-store")]).into_response();
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(location).map_err(|_| ApiError::new(400, "Invalid redirect"))?,
    );
    for value in cookies {
        response.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_str(&value)
                .map_err(|_| ApiError::new(500, "Could not set cookie"))?,
        );
    }
    Ok(response)
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut entries = headers.get_all(name).iter();
    let value = entries.next()?.to_str().ok()?;
    entries.next().is_none().then_some(value)
}

pub(super) fn require_csrf(session: &Session, headers: &HeaderMap) -> ApiResult<()> {
    if single(headers, "x-csrf-token").is_some_and(|token| {
        !token.is_empty() && bool::from(token.as_bytes().ct_eq(session.csrf.as_bytes()))
    }) {
        Ok(())
    } else {
        Err(ApiError::new(403, "Refresh the page before trying again"))
    }
}

fn anonymous(github: bool) -> Response {
    json(json!({
        "mode": if github { "github" } else { "local" }, "user": null, "connections": [],
        "signInUrl": github.then_some("/auth/github"), "installUrl": null
    }))
}

impl GitHubApp {
    pub(super) async fn session_payload(
        &self,
        headers: &HeaderMap,
        force: bool,
    ) -> ApiResult<Response> {
        if !force && self.session(headers)?.is_none() {
            return Ok(anonymous(true));
        }
        self.refresh_session(headers, force).await?;
        let url = self.install_url().await.map_err(client::api_error)?;
        // A sign-out or permission change may race either of the requests above.
        let hash = self
            .session_hash(headers)
            .ok_or_else(|| ApiError::new(401, super::SIGN_IN))?;
        let payload = self.db.with(|db| {
            let Some(account) = store::session(db, &hash, now_ms())? else { return Ok(None); };
            let connections = if account.fresh() { store::connections(db, &account.user_id)? } else { vec![] };
            Ok(Some(json!({
                "mode":"github", "user":account.user, "connections":connections,
                "refreshedAtMs":account.refreshed_at, "csrfToken":account.csrf,
                "signInUrl":"/auth/github", "installUrl":url, "isAdmin":self.admin_ids.contains(&account.user_id)
            })))
        })?;
        Ok(json(
            payload.ok_or_else(|| ApiError::new(401, super::SIGN_IN))?,
        ))
    }

    pub(super) async fn admin_health(&self, headers: &HeaderMap) -> ApiResult<Response> {
        let session = self.require_session(headers)?;
        if !self.admin_ids.contains(&session.user_id) {
            return Err(ApiError::new(403, "Administrator access required"));
        }
        self.refresh_session(headers, false).await?;
        let hash = self
            .session_hash(headers)
            .ok_or_else(|| ApiError::new(401, super::SIGN_IN))?;
        let health = self.db.with(|db| {
            let Some(account) = store::session(db, &hash, now_ms())? else {
                return Ok(None);
            };
            let ids = store::repository_ids(db, &account.user_id)?;
            let mut repos = store::connected_repositories(db)?;
            repos.retain(|repo| {
                account.fresh()
                    && repo["repositoryId"]
                        .as_str()
                        .is_some_and(|id| ids.contains(id))
            });
            Ok(Some(sync::health(db, &repos)?))
        })?;
        Ok(json(
            health.ok_or_else(|| ApiError::new(401, super::SIGN_IN))?,
        ))
    }

    fn start_sign_in(&self, path: &str) -> ApiResult<Response> {
        let (location, cookie) = self.begin_oauth(path)?;
        redirect(&location, [cookie])
    }
}

async fn route(State(app): State<App>, req: Request) -> ApiResult<Response> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path();
    let post = matches!(
        path,
        "/webhooks/github" | "/api/connections/refresh" | "/auth/logout"
    );
    let expected = if post { Method::POST } else { Method::GET };
    if parts.method != expected {
        return Err(ApiError::new(
            405,
            format!("Use {expected} for this endpoint"),
        ));
    }
    let Some(github) = &app.accounts else {
        return match path {
            "/api/session" => Ok(anonymous(false)),
            "/api/admin/health" => Err(ApiError::new(403, "Administrator access required")),
            "/webhooks/github" => Err(ApiError::new(404, "Endpoint not found")),
            _ if post => Err(ApiError::new(403, "Refresh the page before trying again")),
            _ => Err(ApiError::new(404, "GitHub sign-in is not enabled")),
        };
    };
    let headers = &parts.headers;
    let query = |key: &str| {
        form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            .find_map(|(k, v)| (k == key).then(|| v.into_owned()))
            .unwrap_or_default()
    };
    match path {
        "/api/session" => github.session_payload(headers, false).await,
        "/api/admin/health" => github.admin_health(headers).await,
        "/auth/github" => github.start_sign_in(&query("returnTo")),
        "/auth/github/callback" => {
            match github
                .finish_oauth(headers, &query("code"), &query("state"))
                .await
            {
                Ok((target, cookies)) => redirect(&target, cookies),
                // Never echo a code, token or upstream error on failed login.
                Err(_) => redirect("/?auth_error=github", []),
            }
        }
        "/auth/github/installed" => {
            if github.session(headers)?.is_none() {
                github.start_sign_in("/connections")
            } else {
                // Ignore installation_id in this untrusted browser redirect.
                github.refresh_session(headers, true).await?;
                app.access_changed();
                redirect("/connections", [])
            }
        }
        "/webhooks/github" => tokio::time::timeout(
            std::time::Duration::from_secs(30),
            webhook(&app, github, headers, body),
        )
        .await
        .map_err(|_| ApiError::new(408, "Incomplete webhook delivery"))?,
        "/api/connections/refresh" | "/auth/logout" => {
            require_csrf(&github.require_session(headers)?, headers)?;
            let response = if path == "/auth/logout" {
                let mut response = json(json!({"ok":true}));
                let cookie = HeaderValue::from_str(&github.logout(headers)?)
                    .map_err(|_| ApiError::new(500, "Could not clear session"))?;
                response.headers_mut().insert(header::SET_COOKIE, cookie);
                response
            } else {
                github.session_payload(headers, true).await?
            };
            app.access_changed();
            Ok(response)
        }
        _ => Err(ApiError::new(404, "Endpoint not found")),
    }
}

pub(super) fn verify_webhook(body: &[u8], header: Option<&str>, secret: &[u8]) -> bool {
    let Some(signature) = header.and_then(|s| s.strip_prefix("sha256=")) else {
        return false;
    };
    if signature.len() != 64 || signature.bytes().any(|b| b.is_ascii_uppercase()) {
        return false;
    }
    let Ok(bytes) = hex::decode(signature) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(body);
    mac.verify_slice(&bytes).is_ok()
}

async fn webhook(
    app: &App,
    github: &GitHubApp,
    headers: &HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    if headers.contains_key(header::CONTENT_ENCODING)
        && single(headers, "content-encoding") != Some("identity")
    {
        return Err(ApiError::new(415, "Unsupported webhook encoding"));
    }
    let mut bytes = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ApiError::new(400, "Incomplete webhook delivery"))?;
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            return Err(ApiError::new(413, "Webhook delivery exceeds 4 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    if !verify_webhook(
        &bytes,
        single(headers, "x-hub-signature-256"),
        github.webhook_secret.as_bytes(),
    ) {
        return Err(ApiError::new(401, "Invalid webhook signature"));
    }
    let event = single(headers, "x-github-event").unwrap_or_default();
    let delivery = single(headers, "x-github-delivery").unwrap_or_default();
    if !(1..=64).contains(&event.len())
        || !event.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
        || !(1..=128).contains(&delivery.len())
        || !delivery
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(ApiError::new(400, "Invalid webhook identity"));
    }
    let payload: Value =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::new(400, "Invalid webhook JSON"))?;
    if !payload.is_object() {
        return Err(ApiError::new(400, "Invalid webhook payload"));
    }
    let duplicate = match event {
        "workflow_run" | "workflow_job" => {
            let change = app
                .db
                .write(|tx| sync::ingest(tx, event, delivery, &payload))
                .map_err(|err| {
                    if err.is::<rusqlite::Error>() {
                        return ApiError::from(err);
                    }
                    let conflict = matches!(
                        err.to_string().as_str(),
                        "Conflicting webhook delivery" | "Run belongs to another repository"
                    );
                    ApiError::new(
                        if conflict { 409 } else { 400 },
                        "The request could not be completed",
                    )
                })?;
            if change["changed"] == true {
                app.changed(
                    change["runId"]
                        .as_str()
                        .or_else(|| change["runKey"].as_str()),
                );
            }
            change["duplicate"] == true
        }
        "installation" | "installation_repositories" | "github_app_authorization" => {
            let duplicate = github
                .lifecycle(event, delivery, &bytes, &payload)?
                .ok_or_else(|| ApiError::new(409, "Conflicting webhook delivery"))?;
            if !duplicate {
                app.access_changed();
            }
            duplicate
        }
        _ => return Ok(json(json!({"ok":true,"ignored":true}))),
    };
    Ok(json(json!({"ok":true,"duplicate":duplicate})))
}

impl GitHubApp {
    // Lifecycle mutation and delivery receipt commit together. Matching
    // redeliveries are idempotent. A reused ID with another digest conflicts.
    pub(super) fn lifecycle(
        &self,
        event: &str,
        delivery: &str,
        body: &[u8],
        payload: &Value,
    ) -> Result<Option<bool>> {
        let digest = hex::encode(
            Sha256::new()
                .chain_update(event)
                .chain_update(body)
                .finalize(),
        );
        self.db.write(|tx| {
            let previous: Option<String> = tx
                .query_row(
                    "SELECT digest FROM service_webhook_deliveries WHERE id=?",
                    [delivery],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(previous) = previous {
                return Ok((previous == digest).then_some(true));
            }
            let now = now_ms();
            if event == "github_app_authorization" {
                if payload["action"] == "revoked"
                    && let Some(user) = id(&payload["sender"]["id"])
                {
                    self.revoke_user(tx, &user)?;
                }
            } else if let Some(app) =
                Installation::parse(&payload["installation"], &self.app_id, false)
            {
                store::installation_event(tx, event, payload, &app, now)?;
                self.invalidate_tokens(&app.id);
            }
            tx.execute(
                "INSERT INTO service_webhook_deliveries VALUES (?, ?, ?)",
                params![delivery, digest, now],
            )?;
            Ok(Some(false))
        })
    }
}
