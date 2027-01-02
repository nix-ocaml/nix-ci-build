//! Bounds shared by the typed reporter protocol and the archive importer.
//! Only normalized, allowlisted fields are passed in from archives.
use crate::store::{MAX_SAFE, normalize_run, text};
use anyhow::{Context, Result, ensure};
use serde_json::Value;

fn fields(v: &mut Value, limits: &[(&str, usize)], required: &[&str]) -> Result<()> {
    let m = v.as_object_mut().context("Expected an object")?;
    m.retain(|_, val| !val.is_null());
    for &(k, max) in limits {
        if m.get(k).is_some_and(|val| val == "") {
            m.remove(k);
        }
        if let Some(val) = m.get(k) {
            ensure!(val.as_str().is_some_and(|s| text(s, max)), "Invalid {k}")
        }
    }
    for &k in required {
        ensure!(m.contains_key(k), "{k} is required")
    }
    Ok(())
}
fn unsigned(v: &Value, fields: &[&str]) -> Result<()> {
    for &k in fields {
        if let Some(n) = v.get(k) {
            ensure!(
                n.as_u64().is_some_and(|n| n <= MAX_SAFE as u64),
                "Invalid {k}"
            )
        }
    }
    Ok(())
}
fn list(v: &Value, fields: &[&str]) -> Result<()> {
    for &k in fields {
        if let Some(items) = v.get(k) {
            ensure!(
                items.as_array().is_some_and(|arr| arr.len() <= 4096
                    && arr
                        .iter()
                        .all(|item| item.as_str().is_some_and(|s| text(s, 2048)))),
                "Invalid {k}"
            )
        }
    }
    Ok(())
}
fn map(v: &Value, k: &str) -> Result<()> {
    if let Some(dict) = v.get(k) {
        ensure!(
            dict.as_object().is_some_and(|m| m.len() <= 64
                && m.iter().all(|(key, val)| text(key, 128)
                    && val.as_str().is_some_and(|s| s.is_empty() || text(s, 2048)))),
            "Invalid {k}"
        )
    }
    Ok(())
}
pub fn registration(mut v: Value) -> Result<Value> {
    fields(
        &mut v,
        &[("invocationId", 256)],
        &["invocationId", "run", "job"],
    )?;
    v["run"] = normalize_run(&v["run"])?;
    let job = &mut v["job"];
    fields(
        job,
        &[
            ("jobId", 256),
            ("name", 1024),
            ("logicalJob", 256),
            ("system", 128),
            ("groupId", 256),
            ("planId", 256),
            ("kind", 128),
            ("githubJobUrl", 2048),
            ("checkRunId", 128),
        ],
        &["jobId"],
    )?;
    map(job, "matrix")?;
    list(job, &["dependencies"])?;
    unsigned(job, &["jobAttempt", "startedAtMs"])?;
    if job["jobAttempt"].is_null() {
        job["jobAttempt"] = 1.into()
    }
    ensure!(job["jobAttempt"] != 0, "Invalid jobAttempt");
    Ok(v)
}
fn matrix(v: &mut Value) -> Result<()> {
    fields(
        v,
        &[
            ("id", 256),
            ("name", 1024),
            ("kind", 128),
            ("system", 128),
            ("runner", 512),
            ("planId", 256),
        ],
        &["id"],
    )?;
    map(v, "matrix")?;
    list(v, &["dependencies", "consumers", "roots"])?;
    unsigned(v, &["stage"])
}
fn len(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}
fn derivation(v: &mut Value) -> Result<()> {
    fields(
        v,
        &[("drvPath", 2048), ("name", 1024), ("system", 128)],
        &["drvPath"],
    )?;
    list(v, &["outputs", "dependencies", "attributes", "outputNames"])?;
    for (field, aligned) in [("inputOutputs", "dependencies"), ("outputNames", "outputs")] {
        let n = len(&v[field]);
        ensure!(
            n == 0 || n == len(&v[aligned]),
            "Invalid derivation metadata"
        );
    }
    v.as_object_mut().unwrap().retain(|k, val| {
        !matches!(k.as_str(), "identities" | "inputOutputs" | "outputNames") || len(val) > 0
    });
    for field in ["identities", "inputOutputs"] {
        if let Some(items) = v.get_mut(field).and_then(Value::as_array_mut) {
            ensure!(items.len() <= 4096, "Invalid derivation metadata");
            for item in items {
                if field == "identities" {
                    fields(item, &[("set", 1024)], &["set", "attr"])?;
                    ensure!(
                        item["attr"] == "" || item["attr"].as_str().is_some_and(|s| text(s, 1024)),
                        "Invalid attribute"
                    );
                } else if item.get("outputs").is_none() {
                    item["outputs"] = Value::Array(Vec::new())
                }
                list(item, &["outputs"])?;
            }
        }
    }
    Ok(())
}
pub fn event(v: &mut Value) -> Result<()> {
    fields(
        v,
        &[
            ("kind", 128),
            ("entityId", 1024),
            ("parentId", 1024),
            ("name", 1024),
            ("status", 1024),
            ("drvPath", 1024),
            ("phase", 1024),
            ("message", 2048),
            ("outputPath", 1024),
            ("activityType", 1024),
            ("result", 1024),
        ],
        &["kind", "sequence", "occurredAtMs"],
    )?;
    unsigned(
        v,
        &[
            "sequence",
            "occurredAtMs",
            "current",
            "total",
            "startedAtMs",
            "finishedAtMs",
        ],
    )?;
    ensure!(
        v["sequence"] != 0 && v["kind"] != "log_chunk",
        "Invalid event"
    );
    for k in ["elapsedSeconds", "durationSeconds"] {
        if let Some(n) = v.get(k) {
            ensure!(
                n.as_f64()
                    .is_some_and(|x| (0.0..=MAX_SAFE as f64).contains(&x)),
                "Invalid duration"
            )
        }
    }
    map(v, "labels")?;
    list(v, &["dependencies", "attributes", "outputs"])?;
    for k in ["matrixJobs", "derivations"] {
        if let Some(items) = v.get_mut(k).and_then(Value::as_array_mut) {
            ensure!(items.len() <= 4096, "Too many definitions");
            for item in items {
                if k == "derivations" {
                    derivation(item)?
                } else {
                    matrix(item)?
                }
            }
        }
    }
    ensure!(
        serde_json::to_vec(v)?.len() <= 1 << 20,
        "Event exceeds 1 MiB"
    );
    Ok(())
}
