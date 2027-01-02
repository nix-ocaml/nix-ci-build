use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag, aead::AeadInPlace};
use anyhow::{Context, Result, ensure};
use axum::http::{HeaderMap, header};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use rand::{RngCore, rngs::OsRng};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::{GitHubApp, SESSION_SECONDS, Session, github_status, id, store};
use crate::{digest, now_ms};

pub(super) fn cipher(secret: &str) -> Aes256Gcm {
    let key = Sha256::new()
        .chain_update(b"nix-ci-build/github-credentials/v1\0")
        .chain_update(secret)
        .finalize();
    Aes256Gcm::new(&key)
}

// Keep the Node format, base64url(nonce).base64url(tag).base64url(ciphertext).
// Bind OAuth state to the state hash and credentials to the GitHub user ID.
pub(super) fn seal(key: &Aes256Gcm, value: &Value, context: &str) -> Result<String> {
    let mut nonce = [0; 12];
    OsRng.fill_bytes(&mut nonce);
    let mut message = serde_json::to_vec(value)?;
    let tag = key
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), context.as_bytes(), &mut message)
        .map_err(|_| anyhow::anyhow!("Credential encryption failed"))?;
    Ok(format!(
        "{}.{}.{}",
        B64.encode(nonce),
        B64.encode(tag),
        B64.encode(message)
    ))
}

pub(super) fn open(key: &Aes256Gcm, value: &str, context: &str) -> Result<Value> {
    let mut parts = value.split('.');
    let mut decode =
        || Ok::<_, anyhow::Error>(B64.decode(parts.next().context("Missing credential data")?)?);
    let nonce = decode()?;
    let tag = decode()?;
    let mut data = decode()?;
    ensure!(
        nonce.len() == 12 && tag.len() == 16 && parts.next().is_none(),
        "Malformed credential"
    );
    key.decrypt_in_place_detached(
        Nonce::from_slice(&nonce),
        context.as_bytes(),
        &mut data,
        Tag::from_slice(&tag),
    )
    .map_err(|_| anyhow::anyhow!("Credential authentication failed"))?;
    Ok(serde_json::from_slice(&data)?)
}

fn random() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    B64.encode(bytes)
}

pub(super) fn safe_return(path: &str) -> &str {
    if path.starts_with('/')
        && !path.starts_with("//")
        && path.len() <= 2048
        && !path.bytes().any(|c| c <= 32 || c == b'\\' || c == 127)
    {
        path
    } else {
        "/"
    }
}

impl GitHubApp {
    fn cookie_name(&self, kind: &str) -> String {
        let prefix = if self.public_url.starts_with("https:") {
            "__Host-"
        } else {
            ""
        };
        format!("{prefix}nix_ci_live_{kind}")
    }

    fn cookie_hash(&self, headers: &HeaderMap, kind: &str) -> Option<String> {
        let prefix = self.cookie_name(kind) + "=";
        let mut size = 0;
        let mut candidate = None;
        for header in headers.get_all(header::COOKIE) {
            size += header.len();
            if size > 16_384 {
                return None;
            }
            for part in header.to_str().ok()?.split(';') {
                if let Some(value) = part.trim().strip_prefix(&prefix) {
                    if value.is_empty() || value.len() > 256 || candidate.is_some() {
                        return None;
                    }
                    candidate = Some(value);
                }
            }
        }
        candidate.map(digest)
    }

    fn cookie(&self, kind: &str, value: &str, age: i64) -> String {
        let secure = if self.public_url.starts_with("https:") {
            "; Secure"
        } else {
            ""
        };
        format!(
            "{}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{secure}",
            self.cookie_name(kind)
        )
    }

    pub(super) fn session_hash(&self, headers: &HeaderMap) -> Option<String> {
        self.cookie_hash(headers, "session")
    }

    pub(super) fn session(&self, headers: &HeaderMap) -> Result<Option<Session>> {
        let Some(hash) = self.session_hash(headers) else {
            return Ok(None);
        };
        self.db.with(|db| store::session(db, &hash, now_ms()))
    }

    pub(super) fn logout(&self, headers: &HeaderMap) -> Result<String> {
        if let Some(hash) = self.session_hash(headers) {
            self.db.with(|db| {
                db.execute("DELETE FROM connection_sessions WHERE token_hash=?", [hash])?;
                Ok(())
            })?;
        }
        Ok(self.cookie("session", "", 0))
    }

    pub(super) fn revoke_user(&self, db: &Connection, user_id: &str) -> Result<()> {
        let encrypted = seal(&self.cipher, &json!({}), user_id)?;
        store::revoke_user(db, user_id, &encrypted)?;
        self.cache.lock().unwrap().generation += 1;
        Ok(())
    }

    fn callback(&self) -> String {
        format!("{}/auth/github/callback", self.public_url)
    }

    pub(super) fn begin_oauth(&self, target: &str) -> Result<(String, String)> {
        let (state, browser, verifier) = (random(), random(), random());
        let state_hash = digest(&state);
        let encrypted = seal(&self.cipher, &json!(verifier), &state_hash)?;
        self.db.write(|tx| {
            let now = now_ms();
            tx.execute("DELETE FROM connection_oauth WHERE expires_at<=?", [now])?;
            tx.execute(
                "INSERT INTO connection_oauth VALUES (?, ?, ?, ?, ?)",
                params![
                    state_hash,
                    digest(&browser),
                    encrypted,
                    safe_return(target),
                    now + 600_000
                ],
            )?;
            Ok(())
        })?;
        let mut url = Url::parse("https://github.com/login/oauth/authorize")?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.callback())
            .append_pair("state", &state)
            .append_pair("code_challenge", &B64.encode(Sha256::digest(verifier)))
            .append_pair("code_challenge_method", "S256");
        Ok((url.into(), self.cookie("oauth", &browser, 600)))
    }

    pub(super) fn consume_oauth(
        &self,
        headers: &HeaderMap,
        state: &str,
    ) -> Result<(Value, String)> {
        ensure!(
            !state.is_empty() && state.len() <= 256,
            "Invalid OAuth state"
        );
        let state = digest(state);
        let browser = self
            .cookie_hash(headers, "oauth")
            .context("Missing browser binding")?;
        self.db.write(|tx| {
            let (encrypted, target): (String, String) = tx.query_row(
                "DELETE FROM connection_oauth WHERE state_hash=? AND browser_hash=? AND expires_at>?
                 RETURNING verifier, return_to", params![state, browser, now_ms()],
                |r| Ok((r.get(0)?, r.get(1)?)))?;
            let verifier = open(&self.cipher, &encrypted, &state)?;
            ensure!(verifier.is_string(), "Invalid verifier");
            Ok((verifier, safe_return(&target).to_owned()))
        })
    }

    pub(super) async fn finish_oauth(
        &self,
        headers: &HeaderMap,
        code: &str,
        state: &str,
    ) -> Result<(String, [String; 2])> {
        let (verifier, target) = self.consume_oauth(headers, state)?;
        ensure!(
            !code.is_empty() && code.len() <= 2048,
            "Invalid authorization code"
        );
        let generation = self.generation();
        let credentials = self
            .exchange(
                json!({"code":code, "code_verifier":verifier, "redirect_uri":self.callback()}),
            )
            .await?;
        let token = credentials["accessToken"]
            .as_str()
            .context("Missing authorization")?;
        let (_, user) = self.get("/user", token).await?;
        let user_id = id(&user["id"])
            .filter(|_| user["login"].is_string())
            .context("Invalid user profile")?;
        let _lock = self.pending(format!("user:{user_id}")).lock_owned().await;
        let connections = self.user_connections(token).await?;
        let session = random();
        let encrypted = seal(&self.cipher, &credentials, &user_id)?;
        self.db.write(|tx| {
            ensure!(
                self.generation() == generation,
                "Permissions changed during sign-in"
            );
            let now = now_ms();
            store::save_user(tx, &user, &user_id, &encrypted)?;
            store::save_connections(tx, &user_id, &connections, now)?;
            tx.execute(
                "DELETE FROM connection_sessions WHERE expires_at<=? OR token_hash=?",
                params![now, self.session_hash(headers)],
            )?;
            tx.execute(
                "INSERT INTO connection_sessions VALUES (?, ?, ?, ?)",
                params![
                    digest(&session),
                    user_id,
                    random(),
                    now + SESSION_SECONDS * 1000
                ],
            )?;
            Ok(())
        })?;
        Ok((
            target,
            [
                self.cookie("session", &session, SESSION_SECONDS),
                self.cookie("oauth", "", 0),
            ],
        ))
    }

    async fn user_token(&self, user: &str) -> Result<String> {
        let encrypted: String = self.db.with(|db| {
            Ok(db
                .query_row(
                    "SELECT credentials FROM connection_users WHERE id=?",
                    [user],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(super::client::GitHubStatus(401))?)
        })?;
        let credentials = open(&self.cipher, &encrypted, user)?;
        let current = credentials["accessToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(super::client::GitHubStatus(401))?;
        if credentials["expiresAtMs"]
            .as_i64()
            .is_none_or(|at| at > now_ms() + 60_000)
        {
            return Ok(current.to_owned());
        }
        let refresh = credentials["refreshToken"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && credentials["refreshExpiresAtMs"]
                        .as_i64()
                        .is_none_or(|at| at > now_ms())
            })
            .ok_or(super::client::GitHubStatus(401))?;
        let renewed = self
            .exchange(json!({"grant_type":"refresh_token", "refresh_token":refresh}))
            .await?;
        // Never overwrite a revocation that arrived while exchanging the token.
        self.db.write(|tx| {
            let updated = tx.execute(
                "UPDATE connection_users SET credentials=? WHERE id=? AND credentials=?",
                params![seal(&self.cipher, &renewed, user)?, user, encrypted],
            )?;
            ensure!(updated == 1, "Credentials changed during refresh");
            Ok(())
        })?;
        Ok(renewed["accessToken"]
            .as_str()
            .context("Missing access token")?
            .to_owned())
    }

    // Caller holds the per-user refresh lock until the full inventory commits.
    pub(super) async fn refresh_user(&self, user: &str) -> Result<()> {
        let generation = self.generation();
        let result = async {
            let token = self.user_token(user).await?;
            let connections = self.user_connections(&token).await?;
            self.db.write(|tx| {
                ensure!(
                    generation == self.generation(),
                    "Permissions changed during refresh"
                );
                store::save_connections(tx, user, &connections, now_ms())
            })
        }
        .await;
        if result
            .as_ref()
            .is_err_and(|e| github_status(e) == Some(401))
        {
            self.db.write(|tx| self.revoke_user(tx, user))?;
        }
        result
    }
}
