//! Read models for the dashboard. Both the timeline and package views replay
//! the same ordered evidence, including the choice of live vs recovered jobs.
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use indexmap::{IndexMap, IndexSet};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, App};
use index::{Catalog, Identity, Row};
use packages::{Source, View};
use std::sync::{Arc, Mutex};

pub use index::{Views, init, wait_index};

mod graph;
mod impact;
mod index;
mod packages;
mod project;

pub use impact::impact_check;
pub use packages::query;
pub use project::{project_run, project_runs};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn strings(v: &Value) -> impl Iterator<Item = &str> {
    array(v).iter().filter_map(Value::as_str)
}

fn first<'a>(values: &[&'a Value]) -> &'a Value {
    values
        .iter()
        .copied()
        .find(|v| !v.is_null() && *v != "")
        .unwrap_or(&Value::Null)
}

fn status(value: &str) -> &'static str {
    match value {
        "success" | "succeeded" | "built" | "cached" | "downloaded" | "uploaded" | "imported" => {
            "success"
        }
        "failed" | "failure" | "timed_out" | "action_required" => "failed",
        "cancelled" | "canceled" => "cancelled",
        "interrupted" | "incomplete" => "incomplete",
        "blocked" => "blocked",
        "planned" => "planned",
        "queued" | "pending" | "waiting" | "requested" => "queued",
        "running" | "active" | "in_progress" | "building" | "downloading" | "uploading" => {
            "running"
        }
        _ => "unknown",
    }
}

// A name can be repeated in different matrices. Never choose an arbitrary match.
pub fn match_job<'a>(
    jobs: &'a [Value],
    check_id: &str,
    name: &str,
    system: &str,
) -> Option<&'a Value> {
    if !check_id.is_empty() {
        return jobs.iter().find(|job| job["checkRunId"] == check_id);
    }
    let suffix = format!(" / {name}");
    let mut matches: Vec<_> = jobs
        .iter()
        .filter(|job| job["name"] == name || s(&job["name"]).ends_with(&suffix))
        .collect();
    if matches.len() > 1 && !system.is_empty() {
        let system = format!("{system} / ");
        matches.retain(|job| s(&job["name"]).contains(&system));
    }
    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

pub fn worker_name(group: &Value) -> String {
    let name = if group["kind"] == "shared" {
        "Prerequisites"
    } else {
        "Packages"
    };
    format!(
        "{} / {}",
        name,
        strings(&group["consumers"]).collect::<Vec<_>>().join(", ")
    )
}

type Query = HashMap<String, String>;

fn parameter<'a>(query: &'a Query, key: &str) -> &'a str {
    query.get(key).map(String::as_str).unwrap_or("")
}

fn page_number(
    query: &Query,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
    error: &str,
) -> ApiResult<usize> {
    let Some(text) = query.get(key) else {
        return Ok(default);
    };
    if text.bytes().all(|v| v.is_ascii_digit())
        && let Ok(n) = text.parse::<usize>()
        && (min..=max).contains(&n)
    {
        return Ok(n);
    }
    Err(ApiError::new(400, error))
}

#[cfg(test)]
mod tests;
