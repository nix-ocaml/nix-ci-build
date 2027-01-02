//! The connection tables share the events database with the original collector.
//! Only an OAuth inventory can add user access. An App inventory, a webhook or
//! a reporter verification can remove access and establish Checks permissions.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{Installation, Membership, Repository, Session, id};

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS connection_users (
           id TEXT PRIMARY KEY, login TEXT NOT NULL, name TEXT, avatar_url TEXT,
           credentials TEXT NOT NULL, refreshed_at INTEGER NOT NULL DEFAULT 0
         ) STRICT;
         CREATE TABLE IF NOT EXISTS connection_sessions (
           token_hash TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES connection_users(id),
           csrf_token TEXT NOT NULL, expires_at INTEGER NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS connection_sessions_user ON connection_sessions(user_id);
         CREATE TABLE IF NOT EXISTS connection_oauth (
           state_hash TEXT PRIMARY KEY, browser_hash TEXT NOT NULL, verifier TEXT NOT NULL,
           return_to TEXT NOT NULL, expires_at INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS connection_installations (
           id TEXT PRIMARY KEY, account_id TEXT NOT NULL, login TEXT NOT NULL, type TEXT NOT NULL,
           avatar_url TEXT, html_url TEXT, status TEXT NOT NULL, updated_at INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS connection_repositories (
           id TEXT PRIMARY KEY, installation_id TEXT NOT NULL REFERENCES connection_installations(id),
           full_name TEXT NOT NULL, private INTEGER NOT NULL, verified_at INTEGER NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS connection_repositories_owner ON connection_repositories(installation_id);
         CREATE TABLE IF NOT EXISTS connection_check_grants (
           repository_id TEXT PRIMARY KEY REFERENCES connection_repositories(id) ON DELETE CASCADE,
           installation_id TEXT NOT NULL REFERENCES connection_installations(id),
           granted_at INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS connection_user_installations (
           user_id TEXT NOT NULL REFERENCES connection_users(id),
           installation_id TEXT NOT NULL REFERENCES connection_installations(id),
           PRIMARY KEY(user_id, installation_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS connection_user_repositories (
           user_id TEXT NOT NULL REFERENCES connection_users(id),
           repository_id TEXT NOT NULL REFERENCES connection_repositories(id) ON DELETE CASCADE,
           PRIMARY KEY(user_id, repository_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS service_webhook_deliveries (
           id TEXT PRIMARY KEY, digest TEXT NOT NULL, received_at INTEGER NOT NULL
         ) STRICT;",
    )?;
    Ok(())
}

pub(super) fn save_user(db: &Connection, user: &Value, id: &str, encrypted: &str) -> Result<()> {
    db.execute(
        "INSERT INTO connection_users (id, login, name, avatar_url, credentials) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET login=excluded.login, name=excluded.name,
           avatar_url=excluded.avatar_url, credentials=excluded.credentials, refreshed_at=0",
        params![id, user["login"].as_str(), user["name"].as_str(), user["avatar_url"].as_str(), encrypted],
    )?;
    Ok(())
}

pub(super) fn revoke_user(db: &Connection, id: &str, empty_credentials: &str) -> Result<()> {
    db.execute("DELETE FROM connection_sessions WHERE user_id=?", [id])?;
    db.execute(
        "DELETE FROM connection_user_repositories WHERE user_id=?",
        [id],
    )?;
    db.execute(
        "DELETE FROM connection_user_installations WHERE user_id=?",
        [id],
    )?;
    db.execute(
        "UPDATE connection_users SET refreshed_at=0, credentials=? WHERE id=?",
        [empty_credentials, id],
    )?;
    Ok(())
}

pub(super) fn session(db: &Connection, hash: &str, now: i64) -> Result<Option<Session>> {
    Ok(db.prepare_cached(
        "SELECT u.id, u.login, u.name, u.avatar_url, s.csrf_token, u.refreshed_at
         FROM connection_sessions s JOIN connection_users u ON u.id=s.user_id
         WHERE s.token_hash=? AND s.expires_at>?",
    )?.query_row(params![hash, now],
        |row| {
            let user_id: String = row.get(0)?;
            Ok(Session {
                user: json!({
                    "id": user_id, "login": row.get::<_, String>(1)?,
                    "name": row.get::<_, Option<String>>(2)?, "avatarUrl": row.get::<_, Option<String>>(3)?
                }),
                user_id, csrf: row.get(4)?, refreshed_at: row.get(5)?,
            })
        },
    ).optional()?)
}

pub(super) fn repository_ids(db: &Connection, user: &str) -> Result<HashSet<String>> {
    let mut query = db.prepare_cached(
        "SELECT r.id FROM connection_repositories r
         JOIN connection_user_repositories u ON u.repository_id=r.id
         JOIN connection_installations i ON i.id=r.installation_id
         JOIN connection_user_installations ui ON ui.installation_id=i.id AND ui.user_id=u.user_id
         WHERE u.user_id=? AND i.status='active'",
    )?;
    let ids = query.query_map([user], |row| row.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn connections(db: &Connection, user: &str) -> Result<Vec<Value>> {
    let mut installations = db.prepare(
        "SELECT i.id, i.account_id, i.login, i.type, i.avatar_url, i.status, i.html_url
         FROM connection_installations i JOIN connection_user_installations u
         ON i.id=u.installation_id WHERE u.user_id=? ORDER BY i.login COLLATE NOCASE",
    )?;
    let mut repositories = db.prepare(
        "SELECT r.id, r.full_name, r.private FROM connection_repositories r
         JOIN connection_user_repositories u ON r.id=u.repository_id
         WHERE u.user_id=? AND r.installation_id=? ORDER BY r.full_name",
    )?;
    let rows = installations.query_map([user], |row| {
        let id: String = row.get(0)?;
        let status: String = row.get(5)?;
        let repos = if status == "active" {
            repositories
                .query_map([user, &id], |repo| {
                    Ok(json!({
                        "id": repo.get::<_, String>(0)?, "fullName": repo.get::<_, String>(1)?,
                        "private": repo.get::<_, bool>(2)?
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            vec![]
        };
        Ok(json!({
            "id": id, "installationId": id,
            "account": {
                "id": row.get::<_, String>(1)?, "login": row.get::<_, String>(2)?,
                "type": row.get::<_, String>(3)?, "avatarUrl": row.get::<_, Option<String>>(4)?
            },
            "status": status, "settingsUrl": row.get::<_, Option<String>>(6)?, "repositories": repos
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn connected_repositories(db: &Connection) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT r.id, r.full_name FROM connection_repositories r
         JOIN connection_installations i ON i.id=r.installation_id WHERE i.status='active' ORDER BY r.id",
    )?;
    let rows = query.query_map([], |row| {
        Ok(json!({
            "repositoryId": row.get::<_,String>(0)?, "repository": row.get::<_,String>(1)?
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn owner(db: &Connection, repo: &str, name: &str, since: i64) -> Result<Option<String>> {
    Ok(db
        .prepare_cached(
            "SELECT r.installation_id FROM connection_repositories r
         JOIN connection_installations i ON i.id=r.installation_id
         WHERE r.id=? AND r.full_name=? COLLATE NOCASE AND i.status='active' AND r.verified_at>?",
        )?
        .query_row(params![repo, name, since], |row| row.get(0))
        .optional()?)
}

pub(super) fn check_grant(db: &Connection, identity: &Value) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT g.installation_id FROM connection_check_grants g
         JOIN connection_repositories r ON r.id=g.repository_id AND r.installation_id=g.installation_id
         JOIN connection_installations i ON i.id=g.installation_id
         WHERE r.id=? AND r.full_name=? AND i.status='active' AND g.granted_at<=?",
        params![id(&identity["repositoryId"]), identity["repository"].as_str(), identity["startedAtMs"].as_i64()],
        |row| row.get(0),
    ).optional()?)
}

fn status(db: &Connection, installation: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT status FROM connection_installations WHERE id=?",
            [installation],
            |row| row.get(0),
        )
        .optional()?)
}

fn upsert_installation(db: &Connection, app: &Installation, now: i64) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO connection_installations VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET account_id=excluded.account_id, login=excluded.login, type=excluded.type,
           avatar_url=excluded.avatar_url, html_url=excluded.html_url, status=excluded.status, updated_at=excluded.updated_at",
    )?.execute(params![app.id, app.account_id, app.login, app.kind, app.avatar, app.url, app.status(), now])?;
    Ok(())
}

fn upsert_repository(
    db: &Connection,
    installation: &str,
    repo: &Repository,
    now: i64,
) -> Result<()> {
    // Repository IDs survive transfers. Cascade away both kinds of grants
    // before inserting the repository under its new installation.
    db.prepare_cached("DELETE FROM connection_repositories WHERE id=? AND installation_id<>?")?
        .execute([&repo.id, installation])?;
    db.prepare_cached(
        "INSERT INTO connection_repositories VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET full_name=excluded.full_name, private=excluded.private, verified_at=excluded.verified_at",
    )?.execute(params![repo.id, installation, repo.name, repo.private, now])?;
    Ok(())
}

pub(super) fn update_grants(db: &Connection, app: &Installation, now: i64) -> Result<bool> {
    // Preserve the first observation of an uninterrupted grant across scans.
    let count = if app.write_checks && !app.suspended {
        db.execute(
            "INSERT OR IGNORE INTO connection_check_grants
             SELECT r.id, r.installation_id, ? FROM connection_repositories r
             JOIN connection_installations i ON i.id=r.installation_id WHERE r.installation_id=? AND i.status='active'",
            params![now, app.id],
        )?
    } else {
        db.execute(
            "DELETE FROM connection_check_grants WHERE installation_id=?",
            [&app.id],
        )?
    };
    Ok(count > 0)
}

pub(super) fn confirm_repository(
    db: &Connection,
    app: &Installation,
    repo: &Repository,
    now: i64,
) -> Result<bool> {
    upsert_installation(db, app, now)?;
    upsert_repository(db, &app.id, repo, now)?;
    update_grants(db, app, now)
}

fn invalidate(db: &Connection, installation: &str, status: &str, now: i64) -> Result<()> {
    db.execute(
        "UPDATE connection_users SET refreshed_at=0 WHERE id IN
         (SELECT user_id FROM connection_user_installations WHERE installation_id=?)",
        [installation],
    )?;
    db.execute(
        "UPDATE connection_installations SET status=?, updated_at=? WHERE id=?",
        params![status, now, installation],
    )?;
    if status != "active" {
        db.execute(
            "DELETE FROM connection_check_grants WHERE installation_id=?",
            [installation],
        )?;
        db.execute(
            "DELETE FROM connection_user_repositories WHERE repository_id IN
             (SELECT id FROM connection_repositories WHERE installation_id=?)",
            [installation],
        )?;
    }
    Ok(())
}

fn remove_repository(db: &Connection, installation: &str, repo: &str) -> Result<()> {
    db.prepare_cached("DELETE FROM connection_repositories WHERE id=? AND installation_id=?")?
        .execute([repo, installation])?;
    Ok(())
}

pub(super) fn save_connections(
    db: &Connection,
    user: &str,
    connections: &[Membership],
    now: i64,
) -> Result<()> {
    db.execute(
        "DELETE FROM connection_user_repositories WHERE user_id=?",
        [user],
    )?;
    db.execute(
        "DELETE FROM connection_user_installations WHERE user_id=?",
        [user],
    )?;
    for Membership {
        installation,
        repositories,
    } in connections
    {
        upsert_installation(db, installation, now)?;
        db.execute(
            "INSERT INTO connection_user_installations VALUES (?, ?)",
            [user, &installation.id],
        )?;
        for repo in repositories {
            upsert_repository(db, &installation.id, repo, now)?;
            db.prepare_cached("INSERT OR IGNORE INTO connection_user_repositories VALUES (?, ?)")?
                .execute([user, &repo.id])?;
        }
    }
    db.execute(
        "UPDATE connection_users SET refreshed_at=? WHERE id=?",
        params![now, user],
    )?;
    Ok(())
}

pub(super) fn replace_inventory(
    db: &Connection,
    snapshot: &[Membership],
    now: i64,
) -> Result<Vec<String>> {
    let mut pending = db
        .prepare("SELECT id FROM connection_installations WHERE status <> 'deleted'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    let mut members = db.prepare(
        "SELECT id, full_name, private FROM connection_repositories WHERE installation_id=?",
    )?;
    let mut changed = vec![];
    for Membership {
        installation,
        repositories,
    } in snapshot
    {
        let id = &installation.id;
        pending.remove(id);
        let mut modified = status(db, id)?.as_deref() != Some(installation.status());
        let mut before = members
            .query_map([id], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<HashMap<String, (String, bool)>>>()?;
        for repo in repositories {
            if !matches!(before.remove(&repo.id), Some((name, private)) if name == repo.name && private == repo.private)
            {
                modified = true;
            }
        }
        upsert_installation(db, installation, now)?;
        modified |= !before.is_empty();
        if modified {
            invalidate(db, id, installation.status(), now)?;
            for removed in before.keys() {
                remove_repository(db, id, removed)?;
            }
        }
        for repo in repositories {
            upsert_repository(db, id, repo, now)?;
        }
        if update_grants(db, installation, now)? || modified {
            changed.push(id.clone());
        }
    }
    for id in pending {
        invalidate(db, &id, "deleted", now)?;
        changed.push(id);
    }
    Ok(changed)
}

pub(super) fn installation_event(
    db: &Connection,
    event: &str,
    payload: &Value,
    app: &Installation,
    now: i64,
) -> Result<()> {
    let previous = status(db, &app.id)?;
    upsert_installation(db, app, now)?;
    let action = payload["action"].as_str();
    if event == "installation" && matches!(action, Some("deleted" | "suspend")) {
        let status = if action == Some("deleted") {
            "deleted"
        } else {
            "suspended"
        };
        return invalidate(db, &app.id, status, now);
    }
    // A delayed created/added delivery cannot reactivate a revoked installation.
    // Only a fresh GitHub API read can do that.
    let status = previous
        .as_deref()
        .filter(|s| *s != "active")
        .unwrap_or(app.status());
    invalidate(db, &app.id, status, now)?;
    for repo in payload["repositories_removed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Repository::parse)
    {
        remove_repository(db, &app.id, &repo.id)?;
    }
    if status == "active" {
        let added = payload["repositories_added"]
            .as_array()
            .or_else(|| payload["repositories"].as_array());
        for repo in added.into_iter().flatten().filter_map(Repository::parse) {
            upsert_repository(db, &app.id, &repo, now)?;
        }
    }
    update_grants(db, app, now)?;
    Ok(())
}
