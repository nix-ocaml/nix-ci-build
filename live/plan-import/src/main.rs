//! Translate an execution-plan.json stream into the same immutable graph
//! blocks as the live reporter. Only the final record commits a complete plan.
mod manifest;
mod nodes;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use nodes::{Definition, Nodes};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, BufReader, BufWriter, Read, Write};

// Keep these boundaries identical to normalize.mjs:chunks and evidence.mjs:packEvent.
// They determine the content-addressed keys shared by live and archive imports.
const MAX_ENTRIES: usize = 128;
const MAX_CHUNK: usize = 256 * 1024;
const INLINE: usize = 4096;
const MAX_BYTES: usize = 96 << 20;

#[derive(Default)]
struct Chunk {
    rows: Vec<Value>,
    size: usize,
    cache: String,
}

impl Chunk {
    fn add(&mut self, row: Definition) {
        if !self.rows.is_empty() {
            self.cache.push(',');
        }
        self.cache.push_str(&row.cache);
        self.size += row.size;
        self.rows.push(row.value);
    }

    fn emit(&mut self, out: &mut impl Write, remaining: &mut usize) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let count = self.rows.len();
        let rows = Value::Array(std::mem::take(&mut self.rows));
        let bytes = serde_json::to_vec(&manifest::Canonical(&rows))?;
        *remaining = remaining
            .checked_sub(bytes.len())
            .context("graph exceeds budget")?;
        ensure!(bytes.len() <= 1 << 20, "oversized graph block");
        // String.length in packEvent counts UTF-16 code units. Avoid decoding
        // large blocks that cannot fit inline even as multibyte text.
        let inline = bytes.len() < INLINE * 3
            && std::str::from_utf8(&bytes)?.encode_utf16().count() < INLINE;
        let mut record = if inline {
            json!({"derivations": rows})
        } else {
            let id = format!("{:x}", Sha256::digest(&bytes));
            let data = zstd::bulk::compress(&bytes, 3)?;
            json!({"id":id, "count":count, "data":STANDARD.encode(data)})
        };
        if self.cache.len() <= 2048 && self.cache.contains(['0', '1']) {
            record["rootCache"] = Value::String(std::mem::take(&mut self.cache));
        }
        serde_json::to_writer(&mut *out, &record)?;
        out.write_all(b"\n")?;
        self.size = 0;
        self.cache.clear();
        Ok(())
    }
}

fn import(input: impl Read, mut out: impl Write) -> Result<()> {
    let mut manifest = manifest::parse(input)?;
    let mut metadata = std::mem::take(&mut manifest.metadata);
    ensure!(
        metadata.get("version").and_then(Value::as_f64) == Some(1.0),
        "unsupported plan version"
    );
    let mut nodes = Nodes::new(&metadata)?;
    let mut plan = metadata.remove("plan").context("missing plan")?;
    let mut groups = plan.get_mut("groups").context("missing groups")?.take();
    let groups = groups.as_array_mut().context("missing groups")?;
    ensure!(groups.len() <= 1024, "too many plan groups");
    // Only forward fields needed to construct the matrix. In particular,
    // don't copy the group's entire closure or any caller-supplied flake URLs.
    for group in groups.iter_mut() {
        let object = group.as_object_mut().context("invalid group")?;
        object.retain(|k, _| {
            matches!(
                k.as_str(),
                "id" | "kind" | "system" | "runner" | "needs" | "consumers" | "roots"
            )
        });
        if let Some(roots) = object.get_mut("roots").and_then(Value::as_array_mut) {
            for root in roots {
                if let Some(fields) = root.as_object_mut() {
                    fields.retain(|key, _| key == "drvPath");
                }
            }
        }
    }
    let runners = metadata.remove("runners");
    drop(plan);
    drop(metadata);

    let mut chunk = Chunk::default();
    let mut remaining = MAX_BYTES;
    manifest.for_each_node(|path, value| {
        let row = nodes.add(path, value)?;
        if chunk.rows.len() == MAX_ENTRIES || chunk.size + row.size > MAX_CHUNK {
            chunk.emit(&mut out, &mut remaining)?;
        }
        chunk.add(row);
        Ok(())
    })?;
    chunk.emit(&mut out, &mut remaining)?;
    let (hits, total) = nodes.summary();
    let summary = json!({
        "planId": manifest.id, "groups": groups, "runners": runners, "hits":hits, "total":total
    });
    let bytes = serde_json::to_vec(&summary)?;
    ensure!(bytes.len() <= 8 << 20, "oversized matrix");
    out.write_all(&bytes)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn main() -> Result<()> {
    import(
        BufReader::new(io::stdin().lock()),
        BufWriter::new(io::stdout().lock()),
    )
}
