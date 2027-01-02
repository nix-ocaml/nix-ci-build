mod codec;
use crate::{App, archive, canonical, digest, logs, now_ms, store, validate};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::LazyLock};
use tonic::{Request, Response, Status};

pub mod wire {
    tonic::include_proto!("nix_ci_build.v1");
}
use wire::{
    Acknowledgement, EventBatch, RegisterRequest, RegisterResponse, reporting_server::Reporting,
};

pub struct Ingress(pub App);
fn internal(_: impl std::fmt::Debug) -> Status {
    Status::internal("Collector could not persist the request")
}
fn invalid(e: anyhow::Error) -> Status {
    Status::invalid_argument(e.to_string())
}
fn failure(e: anyhow::Error) -> Status {
    match e.downcast::<Status>() {
        Ok(status) => status,
        Err(e) => internal(e),
    }
}
fn conflict(mut err: Status, through: i64) -> Status {
    err.metadata_mut()
        .insert("last-sequence", through.to_string().parse().unwrap());
    err
}

// Maps and repeated fields have no wire representation when empty.
// match grpc-js's defaults:false decoding, including nested derivation fields.
fn clean(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|_, v| {
                !v.is_null()
                    && !v.as_array().is_some_and(Vec::is_empty)
                    && !v.as_object().is_some_and(serde_json::Map::is_empty)
            });
            for v in m.values_mut() {
                clean(v)
            }
        }
        Value::Array(items) => {
            for v in items {
                clean(v)
            }
        }
        _ => {}
    }
}
struct Record {
    sequence: i64,
    stored: String,
    legacy: Option<String>,
    log: Option<(Value, Vec<u8>)>,
}
struct Batch {
    records: Vec<Record>,
    blocks: BTreeMap<String, Vec<u8>>,
}

fn prepare(items: Vec<wire::Event>) -> Result<Batch> {
    static DRV: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^/nix/store/[0-9a-df-np-sv-z]{32}-[a-zA-Z0-9+._?=-]{1,211}\.drv$")
            .unwrap()
    });
    ensure!(items.len() <= 512, "Batch must contain at most 512 events");
    let mut blocks = BTreeMap::new();
    let mut records = Vec::new();
    let mut size = 2;
    for e in items {
        let seq = e.sequence.context("sequence is required")?;
        ensure!(
            (1..=store::MAX_SAFE as u64).contains(&seq),
            "Invalid sequence"
        );
        let sequence = seq as i64;
        let record = if e.kind == "log_chunk" {
            let at = e.occurred_at_ms.context("occurredAtMs is required")?;
            let offset = e.log_offset.unwrap_or(0);
            let bytes = e.log_chunk.context("logChunk is required")?;
            ensure!(
                (0..=store::MAX_SAFE).contains(&at)
                    && DRV.is_match(&e.drv_path)
                    && (offset == 0 || !bytes.is_empty())
                    && bytes.len() <= 128 << 10
                    && offset <= store::MAX_SAFE as u64 - bytes.len() as u64,
                "Invalid derivation log"
            );
            let mut receipt = json!({"sequence":sequence,"occurredAtMs":at,"kind":"log_chunk","drvPath":e.drv_path,"logOffset":offset});
            size += 1 + canonical(&receipt).len() + bytes.len();
            receipt["digest"] = digest(&bytes).into();
            Record {
                sequence,
                stored: canonical(&receipt),
                legacy: None,
                log: Some((receipt, bytes)),
            }
        } else {
            ensure!(
                e.elapsed_seconds.is_none_or(f64::is_finite)
                    && e.duration_seconds.is_none_or(f64::is_finite),
                "Invalid duration"
            );
            let mut event = serde_json::to_value(&e)?;
            clean(&mut event);
            event.as_object_mut().unwrap().remove("logOffset");
            validate::event(&mut event)?;
            let original = canonical(&event);
            size += 1 + original.len();
            if archive::pack_event(&mut event, &mut blocks)? {
                Record {
                    sequence,
                    stored: canonical(&event),
                    legacy: Some(original),
                    log: None,
                }
            } else {
                Record {
                    sequence,
                    stored: original,
                    legacy: None,
                    log: None,
                }
            }
        };
        ensure!(size <= 4 << 20, "Batch exceeds 4 MiB");
        records.push(record);
    }
    Ok(Batch { records, blocks })
}

fn append(db: &crate::Db, inv: &str, stream: &str, key: &str, batch: Batch) -> Result<(i64, bool)> {
    db.write(|c| {
        c.execute(
            "INSERT OR IGNORE INTO streams(invocation_id,id) VALUES (?,?)",
            params![inv, stream],
        )?;
        let through: i64 = c.query_row(
            "SELECT last_sequence FROM streams WHERE invocation_id=? AND id=?",
            params![inv, stream],
            |r| r.get(0),
        )?;
        let mut last = through;
        let (mut changed, mut log) = (false, false);
        let now = now_ms();
        let mut insert = c.prepare_cached(
            "INSERT INTO events(invocation_id,stream_id,sequence,received_at,event)
             VALUES(?,?,?,?,?)",
        )?;
        for record in batch.records {
            if record.sequence <= last {
                // A legacy dictionary may still be inline during compaction.
                let previous = c
                    .query_row(
                        "SELECT event FROM events
                     WHERE invocation_id=? AND stream_id=? AND sequence=?",
                        params![inv, stream, record.sequence],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?;
                if previous
                    .as_ref()
                    .is_none_or(|p| p != &record.stored && Some(p) != record.legacy.as_ref())
                {
                    return Err(conflict(
                        Status::already_exists("Conflicting duplicate event"),
                        through,
                    )
                    .into());
                }
                continue;
            }
            if record.sequence != last + 1 {
                return Err(conflict(
                    Status::failed_precondition(format!(
                        "Event sequence gap: expected {}",
                        last + 1
                    )),
                    through,
                )
                .into());
            }
            insert.execute(params![inv, stream, record.sequence, now, record.stored])?;
            if let Some((event, bytes)) = record.log {
                if !logs::save(c, key, inv, &event, &bytes, now)? {
                    return Err(Status::invalid_argument("Non-contiguous log offset").into());
                }
                log = true;
            } else {
                changed = true
            }
            last = record.sequence;
        }
        if last != through {
            if log {
                logs::trim(c, 128 << 20)?
            }
            archive::save_blocks(c, &batch.blocks)?;
            c.execute(
                "UPDATE streams SET last_sequence=? WHERE invocation_id=? AND id=?",
                params![last, inv, stream],
            )?;
        }
        if changed {
            store::bump(c, key)?;
        }
        Ok((last, changed))
    })
}

#[tonic::async_trait]
impl Reporting for Ingress {
    async fn register_invocation(
        &self,
        request: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        let app = &self.0;
        let p = app.auth.authenticate(app, request.metadata()).await?;
        let mut input = serde_json::to_value(request.get_ref()).map_err(internal)?;
        clean(&mut input);
        let registration = validate::registration(input).map_err(invalid)?;
        app.auth.authorize(&p, &registration)?;
        let id = request.into_inner().invocation_id;
        let data = canonical(&registration);
        let inv = &id;
        let (key, changed) = app
            .db
            .write(|c| {
                let existing = c
                    .query_row(
                        "SELECT registration,run_key FROM invocations WHERE id=?",
                        [inv],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()?;
                if let Some((old, key)) = existing {
                    if old != data {
                        return Err(Status::already_exists(
                            "Invocation ID already belongs to different metadata",
                        )
                        .into());
                    }
                    return Ok((key, false));
                }
                let (key, _) = store::upsert_run(c, &registration["run"], false)
                    .map_err(|_| Status::already_exists("Run belongs to another repository"))?;
                c.execute(
                    "INSERT INTO invocations(id,run_key,registration,registered_at)
                 VALUES(?,?,?,?)",
                    params![inv, key, data, now_ms()],
                )?;
                store::bump(c, &key)?;
                Ok((key, true))
            })
            .map_err(failure)?;
        if changed {
            app.changed(Some(&key))
        }
        Ok(Response::new(RegisterResponse {
            invocation_id: id,
            report_url: format!("{}{}", app.public_url, crate::run_path(&key)),
            run_key: key,
            accepts_log_chunks: true,
        }))
    }
    async fn publish(
        &self,
        request: Request<EventBatch>,
    ) -> Result<Response<Acknowledgement>, Status> {
        let app = &self.0;
        let p = app.auth.authenticate(app, request.metadata()).await?;
        let batch = request.into_inner();
        if !store::text(&batch.invocation_id, 256) || !store::text(&batch.stream_id, 256) {
            return Err(Status::invalid_argument("Invalid invocation or stream ID"));
        }
        let (data, key) = app
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT registration,run_key FROM invocations WHERE id=?",
                    [&batch.invocation_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?)
            })
            .map_err(internal)?
            .ok_or_else(|| Status::not_found("Register invocation before publishing"))?;
        app.auth
            .authorize(&p, &serde_json::from_str(&data).map_err(internal)?)?;
        let db = app.db.clone();
        let run = key.clone();
        let (last, changed) = tokio::task::spawn_blocking(move || {
            let events = prepare(batch.events).map_err(invalid)?;
            append(&db, &batch.invocation_id, &batch.stream_id, &run, events).map_err(failure)
        })
        .await
        .map_err(internal)??;
        if changed {
            app.changed(Some(&key))
        }
        Ok(Response::new(Acknowledgement {
            last_sequence: last as u64,
        }))
    }
}
