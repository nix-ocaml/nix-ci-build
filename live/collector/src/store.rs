use crate::{canonical, now_ms};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const MAX_SAFE: i64 = 9_007_199_254_740_991;
pub fn valid_repository(s: &str) -> bool {
    static RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").unwrap());
    RE.is_match(s)
}
pub fn text(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.encode_utf16().count() <= max
        && !s.bytes().any(|c| matches!(c,0..=8|11|12|14..=31))
}
pub fn normalize_run(input: &Value) -> Result<Value> {
    let mut value = json!({});
    for (field, max) in [
        ("repository", 256),
        ("repositoryId", 128),
        ("runId", 128),
        ("workflow", 512),
        ("branch", 1024),
        ("headSha", 128),
        ("baseSha", 128),
        ("sha", 128),
        ("title", 2048),
        ("actor", 256),
        ("runUrl", 2048),
        ("commitMessage", 4096),
        ("eventName", 128),
    ] {
        if let Some(v) = input.get(field).filter(|v| !v.is_null() && **v != "") {
            ensure!(v.as_str().is_some_and(|s| text(s, max)), "Invalid {field}");
            value[field] = v.clone();
        }
    }
    for field in ["runAttempt", "pullRequestNumber", "startedAtMs"] {
        if let Some(v) = input.get(field).filter(|v| !v.is_null()) {
            ensure!(
                v.as_i64().is_some_and(|n| (0..=MAX_SAFE).contains(&n)),
                "Invalid {field}"
            );
            value[field] = v.clone();
        }
    }
    ensure!(
        value["runId"].is_string() && value["runAttempt"].as_i64().is_some_and(|n| n > 0),
        "Invalid run identity"
    );
    let name = value["repository"]
        .as_str()
        .context("repository is required")?
        .to_ascii_lowercase();
    ensure!(valid_repository(&name), "Invalid repository");
    value["repository"] = name.into();
    Ok(value)
}
pub fn run_key(run: &Value) -> String {
    format!(
        "github:{}:{}:{}",
        run["repository"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        run["runId"].as_str().unwrap_or_default(),
        run["runAttempt"]
    )
}
pub fn revision(c: &Connection) -> Result<i64> {
    Ok(
        c.query_row("SELECT value FROM metadata WHERE key='revision'", [], |r| {
            r.get(0)
        })?,
    )
}
// This and its matching evidence change share the writer transaction. Use
// the committed revision rather than a millisecond timestamp as a cache key.
pub fn bump(c: &Connection, key: &str) -> Result<i64> {
    let revision: i64 = c.query_row(
        "UPDATE metadata SET value=value+1 WHERE key='revision' RETURNING value",
        [],
        |r| r.get(0),
    )?;
    c.execute(
        "INSERT INTO metadata(key,value) VALUES ('view_revision:' || ?,?)
               ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, revision],
    )?;
    Ok(revision)
}

// Pre-migration runs start with a cold, process-local cache and generation zero.
pub fn view_revision(c: &Connection, key: &str) -> Result<i64> {
    Ok(
        c.prepare_cached("SELECT value FROM metadata WHERE key='view_revision:' || ?")?
            .query_row([key], |row| row.get::<_, i64>(0))
            .optional()?
            .unwrap_or(0),
    )
}

fn resolve(c: &Connection, key: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT run_key FROM run_aliases WHERE alias=?1 UNION ALL SELECT run_key FROM runs WHERE run_key=?1 LIMIT 1",[key],|r|r.get(0)).optional()?)
}
fn parse(r: &Row, field: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(&r.get::<_, String>(field)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}
fn metadata(r: &Row) -> rusqlite::Result<Value> {
    let mut v = parse(r, "metadata")?;
    v["id"] = r.get::<_, String>("run_key")?.into();
    v["registeredAtMs"] = r.get::<_, i64>("registered_at")?.into();
    v["updatedAtMs"] = r.get::<_, i64>("updated_at")?.into();
    Ok(v)
}
pub fn run(c: &Connection, key: &str) -> Result<Option<Value>> {
    let Some(key) = resolve(c, key)? else {
        return Ok(None);
    };
    Ok(
        c.query_row("SELECT * FROM runs WHERE run_key=?", [key], metadata)
            .optional()?,
    )
}
pub fn list_runs(c: &Connection) -> Result<Vec<Value>> {
    Ok(
        c.prepare("SELECT * FROM runs ORDER BY registered_at DESC,run_key")?
            .query_map([], metadata)?
            .collect::<rusqlite::Result<_>>()?,
    )
}
pub fn upsert_run(c: &Connection, input: &Value, overwrite: bool) -> Result<(String, bool)> {
    upsert_at(c, input, overwrite, now_ms())
}
fn upsert_at(c: &Connection, input: &Value, overwrite: bool, at: i64) -> Result<(String, bool)> {
    let mut v = normalize_run(input)?;
    let alias = run_key(&v);
    let named = resolve(c, &alias)?;
    let stable = c
        .query_row(
            "SELECT run_key FROM runs WHERE repository_id=? AND run_id=? AND run_attempt=?",
            params![
                v["repositoryId"].as_str(),
                v["runId"].as_str(),
                v["runAttempt"].as_i64()
            ],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    ensure!(
        named.is_none() || stable.is_none() || named == stable,
        "Run belongs to another repository"
    );
    let key = stable.or(named).unwrap_or_else(|| alias.clone());
    let prev = c
        .query_row("SELECT metadata FROM runs WHERE run_key=?", [&key], |r| {
            r.get::<_, String>(0)
        })
        .optional()?;
    if let Some(old) = &prev {
        let previous: Value = serde_json::from_str(old)?;
        ensure!(
            previous["repositoryId"].is_null()
                || v["repositoryId"].is_null()
                || previous["repositoryId"] == v["repositoryId"],
            "Run belongs to another repository"
        );
        for (k, val) in previous.as_object().context("invalid metadata")? {
            if !overwrite || v.get(k).is_none() {
                v[k] = val.clone()
            }
        }
    }
    let data = canonical(&v);
    let changed = prev.as_deref() != Some(&data);
    if changed {
        c.execute("INSERT INTO runs (run_key,repository_id,run_id,run_attempt,metadata,registered_at,updated_at)
            VALUES (?,?,?,?,?,?,?) ON CONFLICT(run_key) DO UPDATE SET
            repository_id=excluded.repository_id, metadata=excluded.metadata,
            updated_at=excluded.updated_at",
            params![key,v["repositoryId"].as_str(),v["runId"].as_str(),v["runAttempt"].as_i64(),data,at,now_ms()])?;
    }
    c.execute(
        "INSERT OR IGNORE INTO run_aliases(alias,run_key) VALUES (?,?)",
        params![alias, key],
    )?;
    Ok((key, changed))
}
pub fn backfill(c: &Connection) -> Result<()> {
    // Older volumes predate the runs table. Keep immutable invocation IDs and sequence cursors intact.
    let mut stmt = c.prepare(
        "SELECT id,run_key,registration,registered_at FROM invocations
         WHERE NOT EXISTS (SELECT 1 FROM runs WHERE runs.run_key=invocations.run_key)
         ORDER BY registered_at,id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (key, _) = upsert_at(c, &parse(r, "registration")?["run"], false, r.get(3)?)?;
        let old: String = r.get(1)?;
        if old != key {
            if let Some(snapshot) = c
                .query_row("SELECT snapshot FROM github WHERE run_key=?", [old], |s| {
                    parse(s, "snapshot")
                })
                .optional()?
            {
                crate::sync::update_snapshot(c, &key, &snapshot)?;
            }
            c.execute(
                "UPDATE invocations SET run_key=? WHERE id=?",
                params![key, r.get::<_, String>(0)?],
            )?;
        }
    }
    Ok(())
}
pub fn github(c: &Connection, key: &str) -> Result<Option<Value>> {
    let id = resolve(c, key)?;
    Ok(c.query_row(
        "SELECT snapshot,updated_at FROM github WHERE run_key=?",
        [id.as_deref().unwrap_or(key)],
        |r| {
            let mut v = parse(r, "snapshot")?;
            v["observedAtMs"] = r.get::<_, i64>(1)?.into();
            Ok(v)
        },
    )
    .optional()?)
}
pub fn invocations(c: &Connection, key: &str) -> Result<Vec<Value>> {
    let id = resolve(c, key)?;
    Ok(c.prepare(
        "SELECT registration,registered_at FROM invocations
           WHERE run_key=? ORDER BY registered_at,id",
    )?
    .query_map([id.as_deref().unwrap_or(key)], |r| {
        let mut v = parse(r, "registration")?;
        v["registeredAtMs"] = r.get::<_, i64>(1)?.into();
        Ok(v)
    })?
    .collect::<rusqlite::Result<_>>()?)
}
// The partial-index predicate must stay identical to events_summary.
const SUMMARY_SQL:&str = "SELECT invocation_id,stream_id,received_at,event FROM events WHERE id IN (
    SELECT e.id FROM invocations i JOIN events e ON e.invocation_id=i.id
        WHERE i.run_key=?1 AND (json_extract(event,'$.kind') IN (
          'invocation_start','invocation_finish','heartbeat','plan_summary',
          'queued','dispatched','completed','blocked'
        ) OR json_array_length(event,'$.matrixJobs')>0)
    UNION
    SELECT (SELECT max(e.id) FROM events e WHERE e.invocation_id=i.id AND json_extract(e.event,'$.kind') <> 'log_chunk')
        FROM invocations i WHERE i.run_key=?1
    ) ORDER BY id";

const FULL_SQL: &str = "SELECT e.invocation_id,e.stream_id,e.received_at,e.event FROM events e
    JOIN invocations i ON i.id=e.invocation_id
    WHERE i.run_key=?1 AND json_extract(e.event,'$.kind') <> 'log_chunk' ORDER BY e.id";

pub fn events(conn: &Connection, key: &str, summary: bool) -> Result<Vec<Value>> {
    let mut events = Vec::new();
    for_each_event(conn, key, summary, |e| events.push(e))?;
    Ok(events)
}

pub fn for_each_event(
    conn: &Connection,
    key: &str,
    summary: bool,
    mut consume: impl FnMut(Value),
) -> Result<()> {
    let id = resolve(conn, key)?.unwrap_or_else(|| key.to_owned());
    let mut stmt = conn.prepare_cached(if summary { SUMMARY_SQL } else { FULL_SQL })?;
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        let mut event: Value = serde_json::from_slice(row.get_ref(3)?.as_bytes()?)?;
        event["invocationId"] = json!(row.get_ref(0)?.as_str()?);
        event["streamId"] = json!(row.get_ref(1)?.as_str()?);
        event["receivedAtMs"] = json!(row.get::<_, i64>(2)?);
        consume(event);
    }
    Ok(())
}

pub fn has_artifact(c: &Connection, key: &str, id: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM artifact_reports WHERE run_key=? AND artifact_id=?)",
        params![key, id],
        |r| r.get(0),
    )?)
}
pub fn artifact_headers(c: &Connection, key: &str, id: Option<&str>) -> Result<Vec<Value>> {
    let mut stmt = c.prepare(
        "SELECT reports FROM artifact_reports WHERE run_key=?1 AND (?2 IS NULL OR artifact_id=?2)",
    )?;
    let mut rows = stmt.query(params![key, id])?;
    let mut result = Vec::new();
    while let Some(r) = rows.next()? {
        result.extend(serde_json::from_str::<Vec<Value>>(&r.get::<_, String>(0)?)?);
    }
    Ok(result)
}
pub fn artifact_events(c: &Connection, report: &Value) -> Result<Vec<Value>> {
    let mut events = Vec::new();
    for_each_artifact_event(c, report, false, |event| events.push(event))?;
    Ok(events)
}

// Decode an archive one event at a time, including older inline reports.
// A large timeline does not need to coexist with its materialized projection.
pub fn for_each_artifact_event(
    c: &Connection,
    report: &Value,
    summary: bool,
    mut consume: impl FnMut(Value),
) -> Result<()> {
    use serde::de::{Deserializer, SeqAccess, Visitor};
    struct Events<F>(F);
    impl<'de, F: FnMut(Value)> Visitor<'de> for Events<F> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of timeline events")
        }
        fn visit_seq<S: SeqAccess<'de>>(mut self, mut seq: S) -> Result<(), S::Error> {
            while let Some(event) = seq.next_element()? {
                (self.0)(event);
            }
            Ok(())
        }
    }
    if !summary && let Some(id) = report["timeline"].as_str() {
        let data = c.query_row(
            "SELECT data FROM artifact_timelines WHERE id=?",
            [id],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        let reader = std::io::BufReader::new(zstd::Decoder::new(data.as_slice())?);
        let mut decoder = serde_json::Deserializer::from_reader(reader);
        decoder.deserialize_seq(Events(consume))?;
        decoder.end()?;
    } else if let Some(events) = report["events"].as_array() {
        for event in events {
            consume(event.clone());
        }
    }
    Ok(())
}
