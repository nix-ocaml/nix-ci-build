use crate::{
    ApiError, ApiResult, App, digest,
    http::recheck,
    objects::{BLOCK_SIZE, Block},
    store::MAX_SAFE,
};
use anyhow::{Result, ensure};
use axum::{
    Json,
    body::Body,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use std::collections::HashMap;

fn block(r: &Row) -> rusqlite::Result<Block> {
    Ok(Block {
        id: r.get("digest")?,
        data: r.get("data")?,
        namespace: r.get("remote")?,
        log: Some((r.get("file")?, r.get("start")?, r.get("size")?)),
    })
}

pub fn save(
    c: &Connection,
    run: &str,
    inv: &str,
    event: &Value,
    data: &[u8],
    now: i64,
) -> Result<bool> {
    let drv = event["drvPath"].as_str().unwrap();
    let mut start = event["logOffset"].as_i64().unwrap();
    if start == 0 {
        c.execute(
            "DELETE FROM derivation_logs WHERE invocation_id=? AND drv_path=?",
            params![inv, drv],
        )?;
        if data.is_empty() {
            return Ok(true);
        }
        c.execute(
            "INSERT INTO derivation_logs(run_key,invocation_id,drv_path,total,updated_at)
                   VALUES (?,?,?,0,?)",
            params![run, inv, drv, now],
        )?;
    }
    let file = c
        .query_row(
            "UPDATE derivation_logs SET total=total+?,updated_at=?
         WHERE invocation_id=? AND drv_path=? AND total=? RETURNING id",
            params![data.len() as i64, now, inv, drv, start],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    let Some(file) = file else { return Ok(false) };
    let mut bytes = Vec::new();
    if start != 0
        && let Some(last) = c
            .query_row(
                "SELECT * FROM log_blocks WHERE file=? ORDER BY start DESC LIMIT 1",
                [file],
                block,
            )
            .optional()?
        && let Some(old) = &last.data
        && let Some((_, offset, n)) = last.log
        && n as usize + data.len() <= BLOCK_SIZE
    {
        bytes = last.decode(old)?;
        start = offset;
        c.execute(
            "DELETE FROM log_blocks WHERE file=? AND start=?",
            params![file, start],
        )?;
    }
    bytes.extend_from_slice(data);
    c.execute(
        "INSERT INTO log_blocks(file,start,size,digest,data,modified) VALUES(?,?,?,?,?,?)",
        params![
            file,
            start,
            bytes.len() as i64,
            digest(&bytes),
            zstd::bulk::compress(&bytes, 3)?,
            now
        ],
    )?;
    Ok(true)
}
pub fn trim(c: &Connection, limit: i64) -> Result<()> {
    let usage = || {
        c.query_row(
            "SELECT value FROM metadata WHERE key='log_pending_bytes'",
            [],
            |r| r.get::<_, i64>(0),
        )
    };
    if usage()? <= limit {
        return Ok(());
    }
    while usage()? > limit * 9 / 10 {
        let row=c.query_row("SELECT file,start+size FROM log_blocks WHERE data IS NOT NULL ORDER BY modified,rowid LIMIT 1",[],
            |r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?))).optional()?;
        let Some((file, end)) = row else { break };
        c.execute(
            "DELETE FROM log_blocks WHERE file=? AND start<?",
            params![file, end],
        )?;
        c.execute(
            "UPDATE derivation_logs SET retained_from=? WHERE id=?",
            params![end, file],
        )?;
    }
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct File {
    id: i64,
    total: i64,
    retained_from: i64,
    updated_at: i64,
    invocation_id: String,
    job_id: String,
    truncated: bool,
}
impl File {
    fn lookup(c: &Connection, key: &str, drv: &str, job: Option<&str>) -> Result<Option<Self>> {
        let sql = "SELECT l.id, l.total, l.retained_from, l.updated_at, l.invocation_id,
                          json_extract(i.registration,'$.job.jobId') AS job
                   FROM derivation_logs l JOIN invocations i ON i.id=l.invocation_id
                   WHERE l.run_key=?1 AND l.drv_path=?2
                     AND (?3 IS NULL OR l.invocation_id=?3 OR job=?3)
                   ORDER BY (l.invocation_id=?3) DESC, l.updated_at DESC, l.id DESC LIMIT 1";
        Ok(c.query_row(sql, params![key, drv, job], |r| {
            let retained_from = r.get(2)?;
            Ok(Self {
                id: r.get(0)?,
                total: r.get(1)?,
                retained_from,
                updated_at: r.get(3)?,
                invocation_id: r.get(4)?,
                job_id: r.get(5)?,
                truncated: retained_from > 0,
            })
        })
        .optional()?)
    }
    async fn next(&self, app: &App, start: i64, end: i64) -> Result<bytes::Bytes> {
        let b = app.db.with(|c| {
            Ok(c.query_row(
                "SELECT * FROM log_blocks WHERE file=? AND start<=? ORDER BY start DESC LIMIT 1",
                params![self.id, start],
                block,
            )?)
        })?;
        let (_, offset, n) = b.log.unwrap();
        ensure!(
            offset + n > start && !app.shutdown.is_cancelled(),
            "Missing log block"
        );
        let bytes = bytes::Bytes::from(b.read(app).await?);
        Ok(bytes.slice((start - offset) as usize..n.min(end - offset) as usize))
    }
    async fn page(&self, app: &App, before: Option<i64>, after: Option<i64>) -> Result<Value> {
        let forward = after.is_some_and(|a| a <= self.total);
        let (start, mut end) = if forward {
            let start = after.unwrap().max(self.retained_from);
            (start, self.total.min(start + BLOCK_SIZE as i64))
        } else {
            let end = before
                .unwrap_or(self.total)
                .clamp(self.retained_from, self.total);
            (self.retained_from.max(end - BLOCK_SIZE as i64), end)
        };
        let read_end = if forward && end < self.total {
            end + 1
        } else {
            end
        };
        let mut data = Vec::new();
        while start + (data.len() as i64) < read_end {
            data.extend_from_slice(&self.next(app, start + data.len() as i64, read_end).await?);
        }
        // Move only the open end of the page. A partial UTF-8 character
        // at the live tail will be read again after its last byte arrives.
        let continuation = |i: usize| data.get(i).is_some_and(|b| b & 0xc0 == 0x80);
        let mut skip = 0;
        if forward {
            let min = (start + 1).max(end - 3);
            while end > min && continuation((end - start) as usize) {
                end -= 1
            }
        } else if start > self.retained_from {
            while skip < 3 && skip + 1 < data.len() && continuation(skip) {
                skip += 1
            }
        }
        if end == self.total && data.len() > skip {
            let mut i = data.len() - 1;
            while i > skip && data.len() - i < 4 && continuation(i) {
                i -= 1
            }
            let width = match data[i] {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => 1,
            };
            if data.len() - i < width {
                end = start + i as i64
            }
        }
        let mut v = serde_json::to_value(self)?;
        v["start"] = (start + skip as i64).into();
        v["end"] = end.into();
        v["text"] = String::from_utf8_lossy(&data[skip..(end - start) as usize])
            .into_owned()
            .into();
        Ok(v)
    }
}
pub async fn serve(
    app: App,
    headers: HeaderMap,
    run: Value,
    q: &HashMap<String, String>,
) -> ApiResult<Response> {
    let offset = |key: &str| {
        q.get(key)
            .map(|s| {
                s.parse::<i64>()
                    .ok()
                    .filter(|n| *n <= MAX_SAFE && s.bytes().all(|c| c.is_ascii_digit()))
                    .ok_or_else(|| ApiError::new(400, "Invalid log offset"))
            })
            .transpose()
    };
    let (before, after) = (offset("before")?, offset("after")?);
    if before.is_some() && after.is_some() {
        return Err(ApiError::new(400, "Choose a single log direction"));
    }
    let download = q.get("download").is_some_and(|v| v == "1");
    let file = app.db.with(|c| {
        File::lookup(
            c,
            run["id"].as_str().unwrap(),
            &q["log"],
            q.get("job").map(String::as_str),
        )
    })?;
    let Some(file) = file else {
        return if download {
            Err(ApiError::new(404, "Log not found"))
        } else {
            Ok(Json(json!({"log":null})).into_response())
        };
    };
    let unavailable = |_| ApiError::new(503, "Log data temporarily unavailable");
    if !download {
        let page = file.page(&app, before, after).await.map_err(unavailable)?;
        recheck(&app, &headers, &run).await?;
        return Ok(Json(json!({"log":page})).into_response());
    }
    let length = file.total - file.retained_from;
    if length <= 0 {
        return Err(ApiError::new(404, "Output no longer available"));
    }
    let name = if file.truncated {
        "derivation-partial.log"
    } else {
        "derivation.log"
    };
    let mut cursor = file.retained_from;
    let first = file
        .next(&app, cursor, file.total)
        .await
        .map_err(unavailable)?;
    recheck(&app, &headers, &run).await?;
    let stream = async_stream::stream! {
        cursor+=first.len()as i64;
        yield Ok::<_,anyhow::Error>(first);
        while cursor<file.total{
            match file.next(&app,cursor,file.total).await{
                Ok(bytes) if recheck(&app,&headers,&run).await.is_ok()=>{cursor+=bytes.len()as i64;yield Ok(bytes)}
                _=>{yield Err(anyhow::anyhow!("Log no longer available"));break}
            }
        }
    };
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, length)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        )
        .body(Body::from_stream(stream))
        .unwrap())
}
