//! Translate builder artifacts into the same compact events as live/normalize.mjs.
//! Never copy unrecognized keys, arbitrary builder messages or graph references.
use super::{Result, Timeline, Value, ensure, json};
use serde_json::Map;
use std::collections::HashMap;

pub(super) fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
pub(super) fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
pub(super) fn string(v: &Value) -> String {
    if let Some(v) = v.as_str() {
        v.into()
    } else if v.is_null() {
        String::new()
    } else {
        crate::canonical(v)
    }
}
fn compact(mut v: Value) -> Value {
    v.as_object_mut()
        .unwrap()
        .retain(|_, x| !x.is_null() && *x != "");
    v
}
fn first<'a>(values: &[&'a Value]) -> &'a Value {
    values
        .iter()
        .copied()
        .find(|v| !v.is_null() && **v != "")
        .unwrap_or(&Value::Null)
}
fn txt(v: &Value) -> String {
    let mut size = 0;
    s(v).chars()
        .take_while(|c| {
            size += c.len_utf16();
            size <= 1024
        })
        .collect()
}
fn strings(v: &Value) -> Vec<String> {
    array(v).iter().filter(|x| x.is_string()).map(txt).collect()
}
fn number(v: &Value) -> Option<&Value> {
    v.as_f64().filter(|x| *x >= 0.0).map(|_| v)
}
pub(super) fn ms(v: &Value) -> Option<i64> {
    number(v).map(|n| (n.as_f64().unwrap() * 1000.0).round() as i64)
}
fn count(v: &Value) -> String {
    if v.is_null() {
        return "0".into();
    }
    string(v)
}
fn positive(v: &Value) -> bool {
    v.as_f64().is_some_and(|x| x > 0.0)
}
fn labels(raw: &Value, source: &str, seq: usize) -> Value {
    compact(
        json!({"sourceStream":source,"sourceSequence":if raw["sequence"].is_null(){seq.to_string()}else{string(&raw["sequence"])},
        "sourceType":txt(&raw["type"]),"groupId":txt(&raw["groupId"]),"attemptId":txt(&raw["attemptId"]),"planId":txt(&raw["planId"])}),
    )
}

fn chunk(
    items: impl IntoIterator<Item = Value>,
    mut emit: impl FnMut(Vec<Value>) -> Result<()>,
) -> Result<()> {
    let mut current = vec![];
    let mut bytes = 0;
    for item in items {
        let size = serde_json::to_vec(&item)?.len();
        if !current.is_empty() && (current.len() >= 128 || bytes + size > 256 << 10) {
            emit(std::mem::take(&mut current))?;
            bytes = 0;
        }
        bytes += size;
        current.push(item);
    }
    if !current.is_empty() {
        emit(current)?
    }
    Ok(())
}

pub(super) fn plan(out: &mut Timeline, plan: &Value, at: i64, chunks: Vec<Value>) -> Result<()> {
    let id = &plan["planId"];
    let base = json!({"occurredAtMs":at,"entityId":id,"labels":{"sourceStream":"execution-plan.json","planId":id}});
    if plan["total"] != 0 {
        let mut summary = base.clone();
        summary["kind"] = "plan_summary".into();
        summary["current"] = plan["hits"].clone();
        summary["total"] = plan["total"].clone();
        out.push(summary)?;
    }
    let groups = array(&plan["groups"]);
    let mut stages = HashMap::new();
    let mut pending = groups.to_vec();
    let mut incoming = HashMap::new();
    for g in groups {
        incoming.insert(s(&g["id"]), array(&g["needs"]));
    }
    while !pending.is_empty() {
        let before = pending.len();
        pending.retain(|g| {
            let mut stage = 0;
            for dep in array(&g["needs"]) {
                let dep = s(dep);
                if incoming.contains_key(dep) && !stages.contains_key(dep) {
                    return true;
                }
                stage = stage.max(1 + stages.get(dep).copied().unwrap_or(0));
            }
            stages.insert(string(&g["id"]), stage);
            false
        });
        ensure!(pending.len() < before, "Cyclic execution plan");
    }
    chunk(groups.iter().map(|g|{
        let name=strings(&g["consumers"]).join(" / ");
        let group=txt(&g["id"]);
        let system=txt(&g["system"]);
        let runner=if g["runner"].is_string(){s(&g["runner"])}else{s(&plan["runners"][&system])};
        let roots:Vec<_>=array(&g["roots"]).iter().map(|r|txt(&r["drvPath"])).filter(|x|!x.is_empty()).collect();
        json!({"id":group,"name":if name.is_empty(){&group}else{&name},"kind":txt(&g["kind"]),"system":system,
            "dependencies":strings(&g["needs"]),"consumers":strings(&g["consumers"]),"stage":stages.get(&group),
            "runner":runner,"roots":roots,"planId":id,"matrix":{"group":group,"system":system}})
    }),|rows|{
        let mut v=base.clone();v["kind"]="matrix_plan".into();v["matrixJobs"]=rows.into();out.push(v)
    })?;
    for mut item in chunks {
        let mut v = base.clone();
        v["kind"] = "plan".into();
        v["labels"]["dictionaryVersion"] = "2".into();
        if let Some(cache) = item.as_object_mut().unwrap().remove("rootCache") {
            v["labels"]["rootCache"] = cache
        }
        v.as_object_mut()
            .unwrap()
            .append(item.as_object_mut().unwrap());
        out.push(v)?;
    }
    Ok(())
}

fn derivation(node: &Value) -> Value {
    let outputs = &node["outputs"];
    let empty = Map::new();
    let (deps, selected): (Vec<_>, Vec<_>) = if let Some(inputs) = node["inputs"].as_array() {
        inputs
            .iter()
            .filter(|i| !s(&i["drvPath"]).is_empty())
            .map(|i| (txt(&i["drvPath"]), &i["outputs"]))
            .unzip()
    } else {
        node["inputDrvs"]
            .as_object()
            .unwrap_or(&empty)
            .iter()
            .map(|(key, val)| (key.clone(), val))
            .unzip()
    };
    let out = if let Some(obj) = outputs.as_object() {
        obj.values().filter(|v| v.is_string()).map(txt).collect()
    } else {
        strings(outputs)
    };
    let mut v = compact(
        json!({"drvPath":txt(&node["drvPath"]),"name":txt(&node["name"]),"system":txt(&node["system"]),"outputs":out,
        "dependencies":deps,"attributes":strings(&node["attrs"])}),
    );
    if let Some(obj) = outputs.as_object() {
        v["outputNames"] = json!(obj.keys().collect::<Vec<_>>())
    }
    if !selected.is_empty() && selected.iter().all(|i| i.is_array()) {
        v["inputOutputs"] = Value::Array(
            selected
                .into_iter()
                .map(|o| json!({"outputs":strings(o)}))
                .collect(),
        );
    }
    v
}

pub(super) fn event(
    out: &mut Timeline,
    raw: &Value,
    source: &str,
    seq: usize,
    now: i64,
) -> Result<()> {
    let Some(raw_kind) = raw["type"].as_str() else {
        return Ok(());
    };
    let normalized = raw_kind.replace('-', "_");
    let kind = match normalized.as_str() {
        "root_failure" | "evaluation_error" => "failure",
        "upload_finished" | "upload" => "upload_finish",
        "cache_import_start" | "cache_import_finished" => "cache_reuse",
        "invocation_start" | "invocation_finish" | "log_chunk" => return Ok(()),
        k => k,
    };
    let failure = &raw["failure"];
    let drv = txt(first(&[&raw["drvPath"], &failure["drvPath"]]));
    let path = txt(&raw["path"]);
    let group = txt(&raw["groupId"]);
    let attempt = txt(&raw["attemptId"]);
    let status = txt(first(&[&raw["status"], &raw["state"]]));
    let mut attrs = strings(&raw["attrs"]);
    if !raw["attrs"].is_array() && !s(&raw["attr"]).is_empty() {
        attrs.push(txt(&raw["attr"]))
    }
    let mut v = compact(json!({
        "occurredAtMs":ms(&raw["time"]).unwrap_or(now),"kind":kind,
        "entityId":([drv.as_str(),path.as_str(),group.as_str(),kind].into_iter().find(|s|!s.is_empty())),
        "parentId":group,"drvPath":drv,"name":txt(first(&[&raw["name"],&failure["name"]])),"status":status,
        "elapsedSeconds":number(&raw["elapsed"]),"durationSeconds":number(first(&[&raw["durationSeconds"],&raw["seconds"]])),
        "current":number(&raw["active"]),"total":number(&raw["total"]),"phase":txt(&raw["phase"]),"outputPath":path,
        "dependencies":strings(first(&[&raw["needs"],&raw["dependencies"],&raw["drvs"],&raw["requiredPrerequisites"]])),
        "attributes":attrs,"outputs":strings(first(&[&raw["paths"],&raw["outputs"],&raw["imported"],&raw["published"]])),
        "labels":labels(raw,source,seq)
    }));
    let group = if group.is_empty() { source } else { &group };
    match kind {
        "phase_start" | "phase_finish" => {
            let phase = raw["phase"]
                .as_str()
                .filter(|x| !x.is_empty())
                .unwrap_or("phase");
            v["entityId"] = format!("{group}:{attempt}:{phase}").into();
            for (field, label) in [
                ("imported", "importedCount"),
                ("published", "publishedCount"),
                ("refreshedBuilds", "remainingBuilds"),
                ("cachedRoots", "cachedRoots"),
                ("plannedPrerequisites", "plannedPrerequisites"),
                ("requiredPrerequisites", "requiredPrerequisites"),
            ] {
                if let Some(items) = raw[field].as_array() {
                    v["labels"][label] = items.len().to_string().into()
                }
            }
        }
        "attempt_start" | "attempt_finish" => {
            v["entityId"] = format!(
                "{group}:{}",
                if attempt.is_empty() {
                    "attempt"
                } else {
                    &attempt
                }
            )
            .into()
        }
        "activity_start" => {
            v["activityType"] = match status.as_str() {
                "building" => "build",
                "downloading" => "download",
                _ => "wait",
            }
            .into()
        }
        "warning" => v["message"] = "The builder reported a warning; see the job log.".into(),
        "failure" => {
            v["status"] = "failed".into();
            v["message"] = "The builder reported a failure; see the job log.".into()
        }
        "cache_reuse" if raw_kind == "cache-import-start" => v["status"] = "importing".into(),
        "upload_queued" => v["status"] = "queued".into(),
        "retry" | "upload_retry" => v["labels"]["retryAttempt"] = count(&raw["attempt"]).into(),
        "request_wait" | "request_wait_ended" => {
            let waiting = kind == "request_wait";
            v["kind"] = if waiting {
                "activity_start"
            } else {
                "activity_stop"
            }
            .into();
            v["entityId"] = format!("request:{}", txt(&raw["requestId"])).into();
            v["activityType"] = "wait".into();
            v["status"] = if waiting { "waiting" } else { "finished" }.into();
            v["name"] = "Waiting for Nix".into();
        }
        "plan" if raw["plan"].is_object() => {
            let plan = &raw["plan"];
            let mut summary = v.clone();
            summary["current"] = array(&plan["builds"]).len().into();
            summary["total"] = array(&plan["roots"]).len().into();
            summary["labels"]["downloads"] = array(&plan["downloads"]).len().to_string().into();
            out.push(summary)?;
            return chunk(array(&plan["builds"]).iter().map(derivation), |rows| {
                let mut event = v.clone();
                event["derivations"] = rows.into();
                out.push(event)
            });
        }
        _ => {}
    }
    if matches!(kind, "finished" | "attempt_finish" | "run_finish") {
        v["terminal"] = false.into()
    }
    out.push(v)
}

pub(super) fn snapshot(out: &mut Timeline, snapshot: &Value, now: i64) -> Result<()> {
    let Some(jobs) = snapshot["jobs"].as_array() else {
        return Ok(());
    };
    let activities = array(&snapshot["derivations"]);
    let context = &snapshot["context"];
    let mut labels = labels(context, "results.json", 0);
    for (items, activity) in [(jobs.as_slice(), false), (activities, true)] {
        for item in items {
            let mut v = compact(
                json!({"occurredAtMs":now,"labels":labels,"entityId":txt(&item["drvPath"]),"drvPath":txt(&item["drvPath"]),
                "name":txt(&item["name"]),"status":txt(&item["state"]),"startedAtMs":ms(&item["startedAt"]),
                "finishedAtMs":ms(&item["finishedAt"]),"durationSeconds":number(&item["seconds"])}),
            );
            if activity {
                v["kind"] = "activity_snapshot".into();
                if v["entityId"].is_null() {
                    v["entityId"] = txt(&item["path"]).into()
                }
                v["outputPath"] = txt(&item["path"]).into();
                v["phase"] = txt(&item["phase"]).into();
                v["current"] = json!(number(&item["active"]));
                v["outputs"] = json!(strings(&item["outputPaths"]));
                v["activityType"] = if item["kind"] == "download"
                    || positive(&item["downloadSeconds"]) && !positive(&item["buildSeconds"])
                {
                    "download"
                } else if positive(&item["buildSeconds"]) || positive(&item["activeBuilds"]) {
                    "build"
                } else {
                    "wait"
                }
                .into();
                for k in ["buildSeconds", "downloadSeconds", "waitSeconds"] {
                    v["labels"][k] = count(&item[k]).into()
                }
            } else {
                v["kind"] = "job".into();
                v["attributes"] = json!(strings(&item["attrs"]));
                v["labels"]["cacheStatus"] = txt(&item["cacheStatus"]).into()
            }
            out.push(v)?;
        }
    }
    let count = |a: &[Value], state: &str| a.iter().filter(|v| v["state"] == state).count();
    let built = count(jobs, "built");
    let cached = count(jobs, "cached");
    let downloads = activities
        .iter()
        .filter(|v| positive(&v["downloadSeconds"]) && v["state"] == "cached")
        .count();
    for (key, n) in [
        ("built", built),
        ("actualBuilds", count(activities, "built")),
        ("cached", cached),
        ("downloads", downloads),
        ("actualDownloads", downloads),
        ("imports", count(array(&snapshot["cacheReuse"]), "imported")),
        ("uploads", count(array(&snapshot["uploads"]), "uploaded")),
        ("rootsBuilt", built),
        ("failed", count(jobs, "failed")),
        ("blocked", count(jobs, "blocked")),
    ] {
        labels[key] = n.to_string().into();
    }
    out.push(compact(json!({"occurredAtMs":now,"kind":"snapshot","labels":labels,"entityId":"results.json","status":txt(&snapshot["status"]),
        "total":jobs.len(),"current":built+cached,"elapsedSeconds":number(&context["elapsedSeconds"])})))
}
