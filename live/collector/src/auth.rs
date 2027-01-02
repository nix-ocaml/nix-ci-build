//! Authenticate every RPC, then bind its claims to the immutable registration.
use crate::{App, env, store};
use anyhow::{Context, Result, bail, ensure};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tonic::{Status, metadata::MetadataMap};

const ISSUER: &str = "https://token.actions.githubusercontent.com";
enum Mode {
    Dev(String),
    Oidc {
        validation: Box<Validation>,
        keys: Mutex<Option<(Instant, JwkSet)>>,
    },
}
pub struct Auth {
    mode: Mode,
    repositories: HashSet<String>,
}

fn invalid() -> Status {
    Status::unauthenticated("Reporter authentication failed")
}
fn denied() -> Status {
    Status::permission_denied("Reporter is not authorized for this run")
}
pub struct Principal(Option<Value>);

impl Auth {
    pub fn from_env(github: bool) -> Result<Self> {
        Self::configure(github, env)
    }
    fn configure(github: bool, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let repositories: HashSet<_> = env("NIX_CI_LIVE_REPOSITORIES")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        ensure!(
            (!repositories.is_empty() || github)
                && repositories.iter().all(|s| store::valid_repository(s)),
            "NIX_CI_LIVE_REPOSITORIES must contain an explicit owner/repository allowlist"
        );
        let token_file = env("NIX_CI_LIVE_DEV_TOKEN_FILE");
        let mode = match env("NIX_CI_LIVE_AUTH_MODE").as_deref().unwrap_or("oidc") {
            "dev" => {
                ensure!(
                    !github,
                    "GitHub service mode requires OIDC reporter authentication"
                );
                let path =
                    token_file.context("Dev authentication requires NIX_CI_LIVE_DEV_TOKEN_FILE")?;
                let file = std::fs::File::open(path)?;
                let info = file.metadata()?;
                ensure!(
                    info.is_file() && info.permissions().mode() & 0o077 == 0,
                    "The dev token must be a private regular file (mode 0600)"
                );
                let token = std::io::read_to_string(file)?.trim().to_owned();
                ensure!(
                    (32..=4096).contains(&token.len()),
                    "The dev token must contain 32–4096 bytes"
                );
                Mode::Dev(token)
            }
            "oidc" => {
                ensure!(
                    token_file.is_none(),
                    "A dev token file requires explicit NIX_CI_LIVE_AUTH_MODE=dev"
                );
                let audience = env("NIX_CI_LIVE_OIDC_AUDIENCE")
                    .filter(|s| !s.trim().is_empty())
                    .context("NIX_CI_LIVE_OIDC_AUDIENCE is required")?;
                let mut validation = Validation::new(Algorithm::RS256);
                validation.set_audience(&[audience]);
                validation.set_issuer(&[ISSUER]);
                validation.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
                validation.leeway = 5;
                validation.validate_nbf = true;
                Mode::Oidc {
                    validation: Box::new(validation),
                    keys: Mutex::new(None),
                }
            }
            _ => bail!("Unknown live reporter authentication mode"),
        };
        Ok(Self { mode, repositories })
    }
    fn allowed(&self, name: &str) -> bool {
        store::valid_repository(name)
            && (self.repositories.is_empty() || self.repositories.contains(name))
    }
    pub async fn authenticate(
        &self,
        app: &App,
        metadata: &MetadataMap,
    ) -> Result<Principal, Status> {
        if app.shutdown.is_cancelled() {
            return Err(Status::unavailable("Collector is restarting"));
        }
        let mut values = metadata.get_all("authorization").iter();
        let header = values
            .next()
            .and_then(|v| v.to_str().ok())
            .ok_or_else(invalid)?;
        let (scheme, token) = header.split_once(' ').ok_or_else(invalid)?;
        if values.next().is_some()
            || header.len() > 16384
            || !scheme.eq_ignore_ascii_case("Bearer")
            || token.is_empty()
            || token.contains(char::is_whitespace)
        {
            return Err(invalid());
        }
        match &self.mode {
            Mode::Dev(secret) => {
                if bool::from(token.as_bytes().ct_eq(secret.as_bytes())) {
                    Ok(Principal(None))
                } else {
                    Err(invalid())
                }
            }
            Mode::Oidc { validation, keys } => {
                let header = decode_header(token).map_err(|_| invalid())?;
                if header.alg != Algorithm::RS256 {
                    return Err(invalid());
                }
                let kid = header.kid.ok_or_else(invalid)?;
                let mut cache = keys.lock().await;
                if cache.as_ref().is_none_or(|(at, set)| {
                    at.elapsed() >= Duration::from_secs(600)
                        || (set.find(&kid).is_none() && at.elapsed() >= Duration::from_secs(30))
                }) {
                    let jwks = app
                        .client
                        .get(format!("{ISSUER}/.well-known/jwks"))
                        .timeout(Duration::from_secs(5))
                        .send()
                        .await
                        .and_then(|r| r.error_for_status())
                        .map_err(|_| invalid())?
                        .json::<JwkSet>()
                        .await
                        .map_err(|_| invalid())?;
                    *cache = Some((Instant::now(), jwks));
                }
                let jwk = cache
                    .as_ref()
                    .and_then(|(_, set)| set.find(&kid))
                    .ok_or_else(invalid)?;
                let key = DecodingKey::from_jwk(jwk).map_err(|_| invalid())?;
                drop(cache);
                let mut payload = decode::<Value>(token, &key, validation)
                    .map_err(|_| invalid())?
                    .claims;
                let name = payload["repository"]
                    .as_str()
                    .ok_or_else(invalid)?
                    .to_ascii_lowercase();
                if !self.allowed(&name) {
                    return Err(denied());
                }
                if !payload["iat"].is_number()
                    || payload["sub"].as_str().is_none_or(str::is_empty)
                    || ["repository_id", "run_id", "run_attempt", "check_run_id"]
                        .iter()
                        .any(|k| {
                            payload[k].as_str().is_none_or(|s| {
                                s.is_empty()
                                    || s.starts_with('0')
                                    || !s.bytes().all(|c| c.is_ascii_digit())
                            })
                        })
                {
                    return Err(invalid());
                }
                if let Some(accounts) = &app.accounts
                    && !accounts
                        .is_repository_connected(
                            &json!({"repository":name,"repositoryId":payload["repository_id"]}),
                        )
                        .await
                        .map_err(|_| Status::unavailable("GitHub access unavailable"))?
                {
                    return Err(Status::permission_denied("Repository is not connected"));
                }
                payload["repository"] = name.into();
                Ok(Principal(Some(payload)))
            }
        }
    }
    pub fn authorize(&self, p: &Principal, registration: &Value) -> Result<(), Status> {
        let run = &registration["run"];
        if !self.allowed(run["repository"].as_str().unwrap_or_default()) {
            return Err(denied());
        }
        if let Some(claims) = &p.0
            && (run["repository"] != claims["repository"]
                || run["repositoryId"] != claims["repository_id"]
                || run["runId"] != claims["run_id"]
                || claims["run_attempt"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    != run["runAttempt"].as_u64()
                || registration["job"]["checkRunId"] != claims["check_run_id"])
        {
            return Err(denied());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
impl Auth {
    pub(crate) fn test() -> Self {
        Self {
            mode: Mode::Dev("local-test".into()),
            repositories: ["org/repo".to_owned()].into(),
        }
    }
}
