//! Normalize off the async runtime. No rows are visible until a complete
//! artifact (including every referenced block) commits in one transaction.
mod import;
mod normalize;
mod zip_count;
use crate::{Db, canonical, digest, now_ms, store, validate};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Write, path::PathBuf};

type Blocks = BTreeMap<String, Vec<u8>>;
pub struct Prepared {
    pub headers: Value,
    blocks: Blocks,
    timelines: Blocks,
    count: usize,
    retained: usize,
}
impl Default for Prepared {
    fn default() -> Self {
        Self {
            headers: json!([]),
            blocks: Blocks::new(),
            timelines: Blocks::new(),
            count: 0,
            retained: 0,
        }
    }
}
pub async fn prepare(
    path: PathBuf,
    run: Value,
    jobs: Vec<Value>,
    options: Value,
) -> Result<Prepared> {
    // Dropping a timed-out async caller cannot cancel a running blocking
    // task. Keep its permit until all temporary state has actually gone.
    static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let permit = SLOT.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        import::read(&path, &run, &jobs, &options)
    })
    .await?
}
pub fn pack_event(event: &mut Value, blocks: &mut Blocks) -> Result<bool> {
    let Some(rows) = event["derivations"].as_array().filter(|a| !a.is_empty()) else {
        return Ok(false);
    };
    let data = canonical(&event["derivations"]);
    if data.encode_utf16().take(4096).count() < 4096 {
        return Ok(false);
    }
    let id = digest(&data);
    if !blocks.contains_key(&id) {
        blocks.insert(id.clone(), zstd::bulk::compress(data.as_bytes(), 3)?);
    }
    event["derivationBlock"] = json!({"id":id,"count":rows.len()});
    event.as_object_mut().unwrap().remove("derivations");
    Ok(true)
}
pub fn save_blocks(c: &Connection, blocks: &Blocks) -> Result<()> {
    let mut stmt = c.prepare_cached("INSERT OR IGNORE INTO graph_blocks(id,data) VALUES(?,?)")?;
    for (id, data) in blocks {
        stmt.execute(params![id, data])?;
    }
    Ok(())
}
impl Prepared {
    // Bound retained summaries as well as the input and event counts. A
    // small lifecycle event has considerably more heap overhead than JSON.
    fn charge(&mut self, value: &Value) -> Result<()> {
        fn cost(v: &Value) -> usize {
            128 + match v {
                Value::String(s) => s.len(),
                Value::Array(a) => a.iter().map(cost).sum(),
                Value::Object(m) => m.iter().map(|(k, v)| 32 + k.len() + cost(v)).sum(),
                _ => 0,
            }
        }
        self.retained += cost(value);
        ensure!(
            self.retained <= 96 << 20,
            "Report summaries exceed memory limit"
        );
        Ok(())
    }
    fn persist(&self, c: &Connection) -> Result<()> {
        save_blocks(c, &self.blocks)?;
        let mut stmt =
            c.prepare_cached("INSERT OR IGNORE INTO artifact_timelines(id,data) VALUES(?,?)")?;
        for (id, data) in &self.timelines {
            stmt.execute(params![id, data])?;
        }
        Ok(())
    }
}
pub fn save(c: &Connection, key: &str, id: &str, p: &Prepared) -> Result<bool> {
    let inserted = c.execute(
        "INSERT OR IGNORE INTO artifact_reports(run_key,artifact_id,reports) VALUES(?,?,?)",
        params![key, id, p.headers.to_string()],
    )?;
    if inserted == 0 {
        return Ok(false);
    }
    p.persist(c)?;
    c.execute(
        "UPDATE runs SET updated_at=? WHERE run_key=?",
        params![now_ms(), key],
    )?;
    store::bump(c, key)?;
    Ok(true)
}

// Stream the complete timeline into zstd, retaining only the summary and a
// single pending event. Its digest covers canonical JSON before compression.
struct Timeline<'a> {
    prepared: &'a mut Prepared,
    summary: Vec<Value>,
    tail: Option<Value>,
    cursor: usize,
    encoder: zstd::Encoder<'static, Vec<u8>>,
    hash: Sha256,
}
impl<'a> Timeline<'a> {
    fn new(prepared: &'a mut Prepared) -> Result<Self> {
        Ok(Self {
            prepared,
            summary: vec![],
            tail: None,
            cursor: 0,
            encoder: zstd::Encoder::new(vec![], 3)?,
            hash: Sha256::new(),
        })
    }
    fn write(&mut self, b: &[u8]) -> Result<()> {
        self.encoder.write_all(b)?;
        self.hash.update(b);
        Ok(())
    }
    fn push(&mut self, mut v: Value) -> Result<()> {
        v["sequence"] = (self.cursor + 1).into();
        validate::event(&mut v)?;
        self.pack(v)
    }
    fn pack(&mut self, mut v: Value) -> Result<()> {
        self.prepared.count += 1;
        ensure!(self.prepared.count <= 200000, "Too many events");
        pack_event(&mut v, &mut self.prepared.blocks)?;
        self.write(if self.cursor == 0 { b"[" } else { b"," })?;
        self.write(canonical(&v).as_bytes())?;
        self.cursor += 1;
        self.tail = None;
        if matches!(
            v["kind"].as_str(),
            Some(
                "invocation_start"
                    | "invocation_finish"
                    | "heartbeat"
                    | "plan_summary"
                    | "queued"
                    | "dispatched"
                    | "completed"
                    | "blocked"
            )
        ) || v["matrixJobs"].as_array().is_some_and(|a| !a.is_empty())
        {
            self.prepared.charge(&v)?;
            self.summary.push(v)
        } else {
            self.tail = Some(v)
        }
        Ok(())
    }
    fn finish(mut self, registration: Value, plan_digest: Option<String>) -> Result<()> {
        if let Some(tail) = self.tail.take() {
            self.prepared.charge(&tail)?;
            self.summary.push(tail)
        }
        self.prepared.charge(&registration)?;
        let mut header = json!({});
        header["registration"] = registration;
        if self.summary.len() != self.cursor {
            self.write(b"]")?;
            let id = hex::encode(self.hash.finalize());
            self.prepared
                .timelines
                .insert(id.clone(), self.encoder.finish()?);
            header["timeline"] = id.into();
        }
        header["events"] = Value::Array(self.summary);
        if let Some(d) = plan_digest {
            header["planDigest"] = d.into()
        }
        self.prepared.headers.as_array_mut().unwrap().push(header);
        Ok(())
    }
}

// Prior to graph compaction, one SQLite row could hold an entire pipeline.
// Borrow individual event slices so only one event is decoded at a time.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyReport<'a> {
    registration: Value,
    plan_digest: Option<String>,
    timeline: Option<&'a str>,
    #[serde(borrow)]
    events: Vec<&'a serde_json::value::RawValue>,
}

pub fn compact(db: &Db) -> Result<()> {
    if db.with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key='compact_evidence')",
            [],
            |r| r.get::<_, bool>(0),
        )?)
    })? {
        return Ok(());
    }
    // Immutable records are prepared outside the writer lock and replaced
    // atomically. A restart can safely resume after any committed row.
    for archive in [false, true] {
        let mut cursor = 0_i64;
        loop {
            let sql = if archive {
                "SELECT rowid,reports FROM artifact_reports WHERE rowid>? ORDER BY rowid LIMIT 1"
            } else {
                "SELECT id,event FROM events WHERE id>? AND length(CAST(event AS BLOB))>=4096 ORDER BY id LIMIT 1"
            };
            let Some((id, data)) = db.with(|c| {
                Ok(
                    c.query_row(sql, [cursor], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))
                        .optional()?,
                )
            })?
            else {
                break;
            };
            cursor = id;
            let mut p = Prepared::default();
            let (stmt, encoded) = if archive {
                let reports: Vec<LegacyReport<'_>> = serde_json::from_str(&data)?;
                if reports.iter().any(|r| r.timeline.is_some()) {
                    continue;
                }
                for report in reports {
                    let mut timeline = Timeline::new(&mut p)?;
                    for event in report.events {
                        timeline.pack(serde_json::from_str(event.get())?)?
                    }
                    timeline.finish(report.registration, report.plan_digest)?;
                }
                (
                    "UPDATE artifact_reports SET reports=? WHERE rowid=?",
                    p.headers.to_string(),
                )
            } else {
                let mut v: Value = serde_json::from_str(&data)?;
                if !pack_event(&mut v, &mut p.blocks)? {
                    continue;
                }
                ("UPDATE events SET event=? WHERE id=?", canonical(&v))
            };
            db.write(|tx| {
                p.persist(tx)?;
                tx.execute(stmt, params![encoded, id])?;
                Ok(())
            })?;
        }
    }
    db.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO metadata VALUES('compact_evidence',1)",
            [],
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests;
