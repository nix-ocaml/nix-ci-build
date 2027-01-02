//! Shared, bounded GitHub API transport. Upstream bodies and tokens must not
//! end up in browser errors or logs.
use super::{GitHubApp, SIGN_IN};
use crate::{ApiError, now_ms};
use anyhow::{Context, Result, bail, ensure};
use axum::http::HeaderMap;
use jsonwebtoken::{Algorithm, Header};
use reqwest::Method;
use serde_json::{Value, json};
use std::{fmt, time::Duration};

#[derive(Debug)]
pub(super) struct GitHubStatus(pub(super) u16);
impl fmt::Display for GitHubStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GitHub returned status {}", self.0)
    }
}
impl std::error::Error for GitHubStatus {}

pub fn github_status(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<GitHubStatus>().map(|s| s.0)
}

pub(super) fn api_error(error: anyhow::Error) -> ApiError {
    if github_status(&error) == Some(401) {
        ApiError::new(401, SIGN_IN)
    } else {
        ApiError::new(503, "The request could not be completed")
    }
}

impl GitHubApp {
    pub fn app_jwt(&self) -> Result<String> {
        let now = now_ms() / 1000;
        Ok(jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &json!({"iat":now-60, "exp":now+540, "iss":self.app_id}),
            &self.signing_key,
        )?)
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> Result<(HeaderMap, Value)> {
        let oauth = token.is_none();
        let base = if oauth {
            "https://github.com"
        } else {
            "https://api.github.com"
        };
        #[cfg(test)]
        let base = self.test_origin.as_deref().unwrap_or(base);
        ensure!(path.starts_with('/'), "Invalid GitHub API path");
        let mut request = self
            .client
            .request(method, format!("{base}{path}"))
            .header(
                "accept",
                if oauth {
                    "application/json"
                } else {
                    "application/vnd.github+json"
                },
            )
            .header("x-github-api-version", "2022-11-28")
            .header("user-agent", "nix-ci-build-live")
            .timeout(Duration::from_secs(8));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let unavailable = |_| anyhow::anyhow!("GitHub is temporarily unavailable");
        let mut response = request.send().await.map_err(unavailable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(GitHubStatus(status.as_u16()).into());
        }
        let headers = response.headers().clone();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unavailable)? {
            ensure!(
                bytes.len() + chunk.len() <= 4 * 1024 * 1024,
                "GitHub response exceeded its size limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let body = if status == 202 && bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("GitHub returned an invalid response"))?
        };
        Ok((headers, body))
    }

    pub async fn get(&self, path: &str, token: &str) -> Result<(HeaderMap, Value)> {
        self.request(Method::GET, path, Some(token), None).await
    }

    pub async fn post(&self, path: &str, token: &str, body: Option<Value>) -> Result<Value> {
        Ok(self.request(Method::POST, path, Some(token), body).await?.1)
    }

    pub(super) async fn exchange(&self, mut data: Value) -> Result<Value> {
        data["client_id"] = json!(self.client_id);
        data["client_secret"] = json!(self.client_secret);
        let (_, result) = self
            .request(Method::POST, "/login/oauth/access_token", None, Some(data))
            .await?;
        if result["access_token"].as_str().is_none_or(str::is_empty) || !result["error"].is_null() {
            return Err(GitHubStatus(401).into());
        }
        let expiry = |s: &str| {
            result[s]
                .as_i64()
                .filter(|v| *v > 0)?
                .checked_mul(1000)?
                .checked_add(now_ms())
        };
        Ok(json!({
            "accessToken":result["access_token"],
            "expiresAtMs":expiry("expires_in"),
            "refreshToken":result["refresh_token"].as_str(),
            "refreshExpiresAtMs":expiry("refresh_token_expires_in")
        }))
    }

    // Convert each page to compact records as we go. Repository responses
    // include dozens of fields and URLs which the dashboard never uses.
    pub(super) async fn pages<T>(
        &self,
        path: &str,
        token: &str,
        field: Option<&str>,
        parse: impl Fn(&Value) -> Result<Option<T>>,
    ) -> Result<Vec<T>> {
        let mut rows = vec![];
        let mut count = 0;
        for page in 1..=1000 {
            let (_, response) = self
                .get(&format!("{path}?per_page=100&page={page}"), token)
                .await?;
            let values = field
                .map_or(&response, |key| &response[key])
                .as_array()
                .context("GitHub returned an invalid list")?;
            count += values.len();
            for item in values {
                if let Some(row) = parse(item)? {
                    rows.push(row);
                }
            }
            if values.len() < 100 {
                if field.is_some() && !response["total_count"].is_null() {
                    ensure!(
                        response["total_count"].as_u64() == Some(count as u64),
                        "GitHub returned an incomplete list"
                    );
                }
                return Ok(rows);
            }
        }
        bail!("GitHub returned too many repository pages")
    }

    pub(super) async fn install_url(&self) -> Result<&String> {
        self.install_url
            .get_or_try_init(|| async {
                let (_, app) = self.get("/app", &self.app_jwt()?).await?;
                let slug = app["slug"]
                    .as_str()
                    .filter(|s| {
                        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                    .context("GitHub returned an invalid app name")?;
                Ok(format!("https://github.com/apps/{slug}/installations/new"))
            })
            .await
    }
}
