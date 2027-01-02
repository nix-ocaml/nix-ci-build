use anyhow::{Context, Result, ensure};
use chrono::DateTime;
use serde_json::{Value, json};
use std::collections::HashMap;

use super::{
    ACCESS_TTL, GitHubApp, Installation, Membership, Repository, github_status, id, repo_name,
    store,
};
use crate::now_ms;

#[derive(Default)]
pub(super) struct TokenCache {
    pub generation: u64,
    revisions: HashMap<String, u64>,
    tokens: HashMap<(String, String, bool), (String, i64)>,
}

impl TokenCache {
    fn revision(&self, installation: &str) -> u64 {
        self.revisions
            .get(installation)
            .copied()
            .unwrap_or_default()
    }
}

impl GitHubApp {
    pub(super) fn generation(&self) -> u64 {
        self.cache.lock().unwrap().generation
    }

    // All invalidations run within the DB write lock. Readers observe either
    // the entire new inventory or the old one with the old token generation.
    pub(super) fn invalidate_tokens(&self, installation: &str) {
        let mut cache = self.cache.lock().unwrap();
        cache.generation += 1;
        *cache.revisions.entry(installation.to_owned()).or_default() += 1;
        cache.tokens.retain(|(id, _, _), _| id != installation);
    }

    async fn repositories(&self, path: &str, token: &str) -> Result<Vec<Repository>> {
        self.pages(path, token, Some("repositories"), |value| {
            Ok(Some(
                Repository::parse(value).context("Invalid GitHub repository")?,
            ))
        })
        .await
    }

    pub(super) async fn user_connections(&self, token: &str) -> Result<Vec<Membership>> {
        let installations = self
            .pages(
                "/user/installations",
                token,
                Some("installations"),
                |value| Ok(Installation::parse(value, &self.app_id, false)),
            )
            .await?;
        let mut connections = Vec::with_capacity(installations.len());
        for installation in installations {
            let repositories = if installation.suspended {
                vec![]
            } else {
                let path = format!("/user/installations/{}/repositories", installation.id);
                self.repositories(&path, token).await?
            };
            connections.push(Membership {
                installation,
                repositories,
            });
        }
        Ok(connections)
    }

    pub async fn reconcile_installations(&self) -> Result<bool> {
        let generation = self.generation();
        let installations = self
            .pages("/app/installations", &self.app_jwt()?, None, |value| {
                Ok(Some(
                    Installation::parse(value, &self.app_id, true)
                        .context("Unexpected GitHub installation")?,
                ))
            })
            .await?;
        let mut snapshot = Vec::with_capacity(installations.len());
        for installation in installations {
            let repositories = if installation.suspended {
                vec![]
            } else {
                let path = format!("/app/installations/{}/access_tokens", installation.id);
                let body = json!({"permissions":{"metadata":"read"}});
                let grant = self.post(&path, &self.app_jwt()?, Some(body)).await?;
                let token = grant["token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("Missing installation token")?;
                self.repositories("/installation/repositories", token)
                    .await?
            };
            snapshot.push(Membership {
                installation,
                repositories,
            });
        }
        // Only a complete scan may replace the inventory. A concurrent signed
        // revocation always wins, even over the final page of an older scan.
        self.db.write(|tx| {
            ensure!(
                generation == self.generation(),
                "Installation list changed during refresh"
            );
            let changed = store::replace_inventory(tx, &snapshot, now_ms())?;
            for id in &changed {
                self.invalidate_tokens(id);
            }
            Ok(!changed.is_empty())
        })
    }

    pub async fn connected_repositories(&self) -> Result<Vec<Value>> {
        self.db.with(store::connected_repositories)
    }

    async fn scoped_token(
        &self,
        installation: &str,
        repo: &str,
        checks: bool,
        revision: u64,
    ) -> Result<Option<String>> {
        let key = (installation.to_owned(), repo.to_owned(), checks);
        let _lock = self
            .pending(format!("token:{installation}:{repo}:{checks}"))
            .lock_owned()
            .await;
        {
            let cache = self.cache.lock().unwrap();
            ensure!(
                cache.revision(installation) == revision,
                "Permissions changed before token request"
            );
            if let Some((token, expires)) = cache.tokens.get(&key)
                && *expires > now_ms() + 60_000
            {
                return Ok(Some(token.clone()));
            }
        }
        let path = format!("/app/installations/{installation}/access_tokens");
        let permissions = if checks {
            json!({"checks":"write"})
        } else {
            json!({"actions":"read","metadata":"read"})
        };
        let body = json!({"repository_ids":[repo.parse::<u64>()?], "permissions":permissions});
        let result = self.post(&path, &self.app_jwt()?, Some(body)).await?;
        let token = result["token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing installation token")?
            .to_owned();
        let expires = DateTime::parse_from_rfc3339(
            result["expires_at"]
                .as_str()
                .context("Missing token expiry")?,
        )?
        .timestamp_millis();
        ensure!(expires > now_ms(), "Expired GitHub installation token");
        if checks && result["permissions"]["checks"] != "write" {
            return Ok(None);
        }
        let mut cache = self.cache.lock().unwrap();
        ensure!(
            cache.revision(installation) == revision,
            "Permissions changed while obtaining token"
        );
        cache.tokens.retain(|_, (_, expiry)| *expiry > now_ms());
        cache.tokens.insert(key, (token.clone(), expires));
        Ok(Some(token))
    }

    async fn confirm_repository(
        &self,
        repo: &str,
        name: &str,
        expected: Option<&str>,
    ) -> Result<bool> {
        let generation = self.generation();
        let path = format!("/repos/{name}");
        let (_, value) = self
            .get(&format!("{path}/installation"), &self.app_jwt()?)
            .await?;
        let Some(app) = Installation::parse(&value, &self.app_id, false) else {
            return Ok(false);
        };
        if app.suspended || expected.is_some_and(|id| app.id != id) {
            return Ok(false);
        }
        let revision = self.cache.lock().unwrap().revision(&app.id);
        let Some(token) = self.scoped_token(&app.id, repo, false, revision).await? else {
            return Ok(false);
        };
        let (_, confirmed) = self.get(&path, &token).await?;
        let Some(confirmed) = Repository::parse(&confirmed) else {
            return Ok(false);
        };
        if confirmed.id != repo || !confirmed.name.eq_ignore_ascii_case(name) {
            return Ok(false);
        }
        self.db.write(|tx| {
            if self.generation() != generation {
                return Ok(false);
            }
            if store::confirm_repository(tx, &app, &confirmed, now_ms())? {
                self.invalidate_tokens(&app.id);
            }
            Ok(true)
        })
    }

    pub async fn is_repository_connected(&self, identity: &Value) -> Result<bool> {
        let Some(repo) = id(&identity["repositoryId"]) else {
            return Ok(false);
        };
        let Some(name) = repo_name(&identity["repository"]) else {
            return Ok(false);
        };
        let expected = id(&identity["installationId"]);
        if !identity["installationId"].is_null() && expected.is_none() {
            return Ok(false);
        }
        let _lock = self.pending(format!("repo:{repo}")).lock_owned().await;
        if let Some(owner) = self
            .db
            .with(|db| store::owner(db, &repo, name, now_ms() - ACCESS_TTL))?
            && expected.as_ref().is_none_or(|id| *id == owner)
        {
            return Ok(true);
        }
        match self
            .confirm_repository(&repo, name, expected.as_deref())
            .await
        {
            Err(e) if matches!(github_status(&e), Some(401 | 403 | 404 | 422)) => Ok(false),
            result => result,
        }
    }

    pub async fn can_publish_checks(&self, identity: &Value) -> Result<bool> {
        Ok(self
            .db
            .with(|db| store::check_grant(db, identity))?
            .is_some())
    }

    // A stored grant only determines eligibility. Verify the actual GitHub
    // permissions before issuing or reusing a Checks token and before POST.
    async fn verified_grant(&self, identity: &Value) -> Result<Option<(String, u64)>> {
        let Some(name) = repo_name(&identity["repository"]) else {
            return Ok(None);
        };
        let Some((owner, revision)) = self.db.with(|db| {
            Ok(store::check_grant(db, identity)?.map(|owner| {
                let revision = self.cache.lock().unwrap().revision(&owner);
                (owner, revision)
            }))
        })?
        else {
            return Ok(None);
        };
        let response = self
            .get(&format!("/repos/{name}/installation"), &self.app_jwt()?)
            .await;
        let (_, value) = match response {
            Err(e) if github_status(&e) == Some(404) => return Ok(None),
            result => result?,
        };
        let Some(app) = Installation::parse(&value, &self.app_id, true) else {
            return Ok(None);
        };
        self.db.write(|tx| {
            if app.id != owner
                || self.cache.lock().unwrap().revision(&owner) != revision
                || store::check_grant(tx, identity)?.as_ref() != Some(&owner)
            {
                return Ok(None);
            }
            if app.suspended || !app.write_checks {
                store::update_grants(tx, &app, now_ms())?;
                self.invalidate_tokens(&owner);
                return Ok(None);
            }
            Ok(Some((owner, revision)))
        })
    }

    pub async fn verify_checks(&self, identity: &Value) -> Result<bool> {
        Ok(self.verified_grant(identity).await?.is_some())
    }

    pub async fn installation_token(
        &self,
        identity: &Value,
        checks: bool,
    ) -> Result<Option<String>> {
        let Some(repo) = id(&identity["repositoryId"]) else {
            return Ok(None);
        };
        let Some(name) = repo_name(&identity["repository"]) else {
            return Ok(None);
        };
        let owner = if checks {
            self.verified_grant(identity).await?
        } else {
            if !self.is_repository_connected(identity).await? {
                return Ok(None);
            }
            self.db.with(|db| {
                Ok(store::owner(db, &repo, name, now_ms() - ACCESS_TTL)?
                    .filter(|owner| {
                        identity["installationId"].is_null()
                            || id(&identity["installationId"]).as_ref() == Some(owner)
                    })
                    .map(|owner| {
                        let revision = self.cache.lock().unwrap().revision(&owner);
                        (owner, revision)
                    }))
            })?
        };
        let Some((owner, revision)) = owner else {
            return Ok(None);
        };
        self.scoped_token(&owner, &repo, checks, revision).await
    }
}
