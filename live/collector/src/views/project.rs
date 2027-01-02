use super::*;

const METRICS: [&str; 7] = [
    "built",
    "cached",
    "actualBuilds",
    "actualDownloads",
    "downloads",
    "imports",
    "uploads",
];

fn seconds(time: &Value) -> Value {
    time.as_f64().map(|v| json!(v / 1000.)).unwrap_or_default()
}
fn duration(start: &Value, finish: &Value) -> Value {
    match (start.as_f64(), finish.as_f64()) {
        (Some(a), Some(b)) if b >= a => json!(b - a),
        _ => Value::Null,
    }
}
fn max(values: impl IntoIterator<Item = Value>) -> Value {
    let v = values
        .into_iter()
        .filter_map(|v| v.as_f64())
        .fold(0., f64::max);
    if v > 0. { json!(v) } else { Value::Null }
}
fn min(values: impl Iterator<Item = Value>) -> Value {
    json!(values.filter_map(|v| v.as_f64()).reduce(f64::min))
}

fn github_status(item: &Value) -> Value {
    if item.is_null() {
        return Value::Null;
    }
    if item["status"] == "completed" {
        return match s(&item["conclusion"]) {
            "skipped" | "neutral" => item["conclusion"].clone(),
            value => json!(status(value)),
        };
    }
    json!(status(s(&item["status"])))
}

fn terminal(status: &str) -> bool {
    matches!(
        status,
        "success" | "failed" | "cancelled" | "blocked" | "incomplete"
    )
}

fn activity_type(e: &Value) -> &str {
    let k = s(first(&[&e["activityType"], &e["labels"]["kind"]]));
    if k.contains("download") || k.contains("substitut") || k.contains("fetch") {
        "download"
    } else if k.contains("upload") || k.contains("publish") {
        "upload"
    } else if k
        .split_once("cache")
        .is_some_and(|(_, rest)| rest.contains("import"))
        || k.contains("cache_reuse")
    {
        "import"
    } else if k.contains("wait") {
        "wait"
    } else if k.contains("request") {
        "request"
    } else if k.contains("build") || k.contains("derivation") || !e["drvPath"].is_null() {
        "build"
    } else if k.is_empty() {
        "activity"
    } else {
        k
    }
}

fn scope(e: &Value) -> String {
    let l = &e["labels"];
    [
        &e["streamId"],
        &l["sourceStream"],
        &l["groupId"],
        &l["attemptId"],
    ]
    .into_iter()
    .map(s)
    .filter(|v| !v.is_empty())
    .collect::<Vec<_>>()
    .join(":")
}

fn entity_key(e: &Value, kind: &str) -> String {
    let entity = first(&[
        &e["entityId"],
        &e["drvPath"],
        &e["outputPath"],
        &e["phase"],
        &e["name"],
    ]);
    format!(
        "{}:{}:{kind}:{}",
        s(&e["invocationId"]),
        scope(e),
        entity.as_str().unwrap_or(kind)
    )
}

fn job_template(m: &Value) -> Value {
    let mut job = json!({
        "kind": m["kind"].as_str().unwrap_or("job"), "system":m["system"],
        "matrix":m.get("matrix").cloned().unwrap_or_else(||json!({})),
        "needs":array(&m["dependencies"]), "planId":m["planId"],
        "stale":false,"terminal":false,"plannedAt":null,"queuedAt":null,
        "startedAt":null,"finishedAt":null,"lastEventAt":null,"heartbeatAt":null,"durationSeconds":null,
        "phases":[],"metrics":{},"progress":null,"url":null,"checkRunId":null,"github":null,"githubStatus":null,
    });
    for metric in METRICS {
        job["metrics"][metric] = Value::Null;
    }
    job
}

#[derive(Default)]
struct Job {
    data: Value,
    last_received: Value,
    rows: Vec<usize>,
    states: IndexMap<(String, String), String>,
    snapshots: HashMap<String, HashMap<&'static str, u64>>,
}

impl Job {
    fn new(reg: &Value, key: &str, registered: Value, artifact: bool) -> Self {
        let m = &reg["job"];
        let mut data = job_template(m);
        data["id"] = first(&[&m["groupId"], &m["jobId"]]).clone();
        data["key"] = json!(key);
        data["invocationId"] = json!(key);
        data["source"] = json!(if artifact { "artifact" } else { "live" });
        data["attemptId"] = json!(m["jobAttempt"].as_u64().unwrap_or(1).to_string());
        data["name"] = first(&[&m["name"], &m["logicalJob"], &m["groupId"], &m["jobId"]]).clone();
        data["logicalJob"] = first(&[&m["logicalJob"], &m["jobId"]]).clone();
        data["groupId"] = m["groupId"].clone();
        data["status"] = json!("unknown");
        data["reportedStatus"] = json!("unknown");
        data["statusReason"] = json!("No invocation start or terminal event received");
        data["startedAt"] = seconds(&m["startedAtMs"]);
        data["registeredAt"] = seconds(&registered);
        data["url"] = m["githubJobUrl"].clone();
        data["checkRunId"] = m["checkRunId"].clone();
        Self {
            data,
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct Activities {
    rows: Vec<Value>,
    by_drv: HashMap<String, Vec<usize>>,
    active: HashMap<String, usize>,
    latest: HashMap<String, usize>,
    recovered: HashSet<usize>,
}

impl Activities {
    fn matching<'a>(
        &'a self,
        job: &'a Value,
        e: &'a Value,
    ) -> impl DoubleEndedIterator<Item = usize> + 'a {
        let group = first(&[&e["labels"]["groupId"], &job["groupId"]]);
        let attempt = first(&[&e["labels"]["attemptId"]]);
        self.by_drv
            .get(s(&e["drvPath"]))
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&i| {
                let r = &self.rows[i];
                r["jobKey"] == job["key"]
                    && r["streamId"] == e["streamId"]
                    && r["groupId"] == *group
                    && r["sourceAttemptId"] == *attempt
            })
    }

    fn activity(
        &mut self,
        job: &mut Job,
        e: &Value,
        kind: &str,
        start: bool,
        defs: &IndexMap<String, Value>,
    ) -> usize {
        let key = entity_key(e, kind);
        let j = &job.data;
        let start_time = seconds(first(&[
            &e["startedAtMs"],
            if start {
                &e["occurredAtMs"]
            } else {
                &Value::Null
            },
        ]));
        // Snapshots and tail events are independent streams. Recover only when
        // both the scope and original source start time identify the same row.
        let existing = if start {
            let index = self.matching(j, e).find(|i| {
                self.recovered.contains(i)
                    && self.rows[*i]["kind"] == kind
                    && self.rows[*i]["startedAt"] == start_time
            });
            if let Some(i) = index {
                self.recovered.remove(&i);
            }
            index
        } else {
            self.active.get(&key).copied()
        };
        let i = existing.unwrap_or_else(|| {
            let drv = s(&e["drvPath"]);
            let name = first(&[&e["name"],&e["phase"]]).as_str()
                .or_else(|| defs.get(drv).and_then(|d|d["name"].as_str()))
                .or_else(|| e["drvPath"].as_str()?.rsplit('/').next()).unwrap_or(kind);
            let index = self.rows.len();
            self.rows.push(json!({
                "id":format!("{key}:{}",e["sequence"]), "jobId":j["id"],"jobKey":j["key"],"attemptId":j["attemptId"],
                "groupId":first(&[&e["labels"]["groupId"],&j["groupId"]]),"sourceAttemptId":first(&[&e["labels"]["attemptId"]]),
                "kind":kind,"name":name,"phase":e["phase"],"status":"unknown","reportedStatus":e["status"],
                "startedAt":start_time,"finishedAt":null,"durationSeconds":null,"drvPath":e["drvPath"],"outputPath":e["outputPath"],
                "progress":null,"parentId":e["parentId"],"open":true,"streamId":e["streamId"]
            }));
            if !drv.is_empty() {self.by_drv.entry(drv.to_owned()).or_default().push(index);}
            job.rows.push(index);
            self.latest.insert(key.clone(), index);
            index
        });
        if start {
            self.active.insert(key, i);
        }
        i
    }

    fn stop(
        &mut self,
        job: &mut Job,
        e: &Value,
        kind: &str,
        authoritative: bool,
        defs: &IndexMap<String, Value>,
    ) -> &mut Value {
        let key = entity_key(e, kind);
        let i = self
            .active
            .remove(&key)
            .or_else(|| self.latest.get(&key).copied())
            .unwrap_or_else(|| self.activity(job, e, kind, false, defs));
        self.latest.insert(key, i);
        let row = &mut self.rows[i];
        if !e["startedAtMs"].is_null() {
            row["startedAt"] = seconds(&e["startedAtMs"]);
        }
        row["finishedAt"] = seconds(first(&[&e["finishedAtMs"], &e["occurredAtMs"]]));
        row["durationSeconds"] = e
            .get("durationSeconds")
            .cloned()
            .unwrap_or_else(|| duration(&row["startedAt"], &row["finishedAt"]));
        let next = status(s(first(&[&e["status"], &e["result"]])));
        // activity_stop only establishes inactivity. A later snapshot may
        // provide the actual result of the Nix operation.
        if authoritative || next != "unknown" || row["status"] == "running" {
            row["reportedStatus"] =
                first(&[&e["status"], &e["result"], &row["reportedStatus"]]).clone();
            row["status"] = json!(next);
        }
        row["open"] = json!(false);
        row
    }

    fn snapshot(&mut self, job: &mut Job, e: &mut Value, defs: &IndexMap<String, Value>) {
        let snapshot = e["kind"] == "activity_snapshot";
        let kind = activity_type(e).to_owned();
        if e["drvPath"].is_null() {
            e["drvPath"] = e["entityId"].clone();
        }
        let Some(drv) = e["drvPath"].as_str() else {
            return;
        };
        if !snapshot {
            job.states
                .insert((scope(e), drv.to_owned()), s(&e["status"]).to_owned());
        }
        let started = seconds(&e["startedAtMs"]);
        let found = self.matching(&job.data, e).rfind(|&i| {
            let row = &self.rows[i];
            matches!(s(&row["kind"]), "build" | "download")
                && (!snapshot
                    || started.is_null()
                    || row["startedAt"].is_null()
                    || row["startedAt"] == started)
        });
        let next = status(s(&e["status"]));
        if let Some(i) = found {
            let row = &mut self.rows[i];
            if !terminal(s(&row["status"])) || terminal(next) {
                if !e["status"].is_null() {
                    row["reportedStatus"] = e["status"].clone();
                }
                row["status"] = json!(next);
            }
            if snapshot {
                if !started.is_null() {
                    row["startedAt"] = started;
                }
                if !e["finishedAtMs"].is_null() {
                    row["finishedAt"] = seconds(&e["finishedAtMs"]);
                }
                if let Some(d) = e.get("durationSeconds") {
                    row["durationSeconds"] = d.clone();
                } else if row["durationSeconds"].is_null() {
                    row["durationSeconds"] = duration(&row["startedAt"], &row["finishedAt"]);
                }
            }
            if terminal(s(&row["status"]))
                || !row["finishedAt"].is_null()
                || e["status"] == "finished"
            {
                row["open"] = json!(false);
            }
        } else if snapshot {
            let i = self.activity(job, e, &kind, false, defs);
            self.recovered.insert(i);
            let row = &mut self.rows[i];
            row["status"] = json!(next);
            row["finishedAt"] = seconds(&e["finishedAtMs"]);
            row["open"] =
                json!(!terminal(next) && row["finishedAt"].is_null() && e["status"] != "finished");
            row["durationSeconds"] = e["durationSeconds"].clone();
        }
    }
}

#[derive(Default)]
struct Projection {
    jobs: IndexMap<String, Job>,
    activities: Activities,
    diagnostics: IndexSet<String>,
    plans: IndexMap<String, Value>,
    definitions: IndexMap<String, Value>,
    blocks: IndexMap<String, Value>,
    plan_summary: Value,
    updated_at: Value,
    summary: bool,
}

impl Projection {
    fn apply(&mut self, mut event: Value, source: Option<&mut packages::Source>) {
        let Some(job) = self.jobs.get_mut(s(&event["invocationId"])) else {
            return;
        };
        let e = &event;
        let j = &mut job.data;
        if let Some(source) = source {
            source.observe(e, j);
        }
        let time = seconds(&e["occurredAtMs"]);
        let received = seconds(&e["receivedAtMs"]);
        j["lastEventAt"] = max([j["lastEventAt"].take(), time.clone()]);
        job.last_received = max([job.last_received.take(), received.clone()]);
        self.updated_at = max([self.updated_at.take(), received.clone()]);
        if let Some(block) = e.get("derivationBlock") {
            self.blocks
                .insert(s(&block["id"]).to_owned(), block.clone());
        }
        for d in array(&e["derivations"]) {
            self.definitions
                .insert(s(&d["drvPath"]).to_owned(), d.clone());
        }
        for planned in array(&e["matrixJobs"]) {
            let plan = self
                .plans
                .entry(s(&planned["id"]).to_owned())
                .or_insert_with(|| json!({"plannedAt":time}));
            if let Some(fields) = planned.as_object() {
                for (key, value) in fields {
                    // Package roots belong to Source, never to the job list.
                    if key != "roots" {
                        plan[key] = value.clone();
                    }
                }
            }
        }
        let kind = s(&e["kind"]);
        let outcome = first(&[&e["status"], &e["result"]]);
        let a = &mut self.activities;
        let defs = &self.definitions;
        match kind {
            "invocation_start" if j["terminal"] != true => {
                j["reportedStatus"] = json!("running");
                j["statusReason"] = Value::Null;
                j["startedAt"] = time;
            }
            "heartbeat" => {
                j["heartbeatAt"] =
                    max([j["heartbeatAt"].take(), min([time, received].into_iter())]);
            }
            "invocation_finish" if e["terminal"] == true => {
                let next = status(s(outcome));
                if !terminal(next) {
                    self.diagnostics.insert(
                        "An invocation terminal event did not include a recognized outcome".into(),
                    );
                    return;
                }
                if j["terminal"] == true && j["reportedStatus"] != *outcome {
                    j["reportedStatus"] = json!("incomplete");
                    j["statusReason"] = json!("Conflicting invocation terminal events");
                    self.diagnostics
                        .insert("Conflicting invocation terminal events".into());
                } else {
                    j["reportedStatus"] = outcome.clone();
                    j["statusReason"] = if next == "incomplete" {
                        json!("Reporter ended without a confirmed command outcome")
                    } else {
                        Value::Null
                    };
                }
                j["terminal"] = json!(true);
                j["finishedAt"] = time;
                j["durationSeconds"] = e
                    .get("durationSeconds")
                    .cloned()
                    .unwrap_or_else(|| duration(&j["startedAt"], &j["finishedAt"]));
            }
            "plan_summary" => {
                let cached = e.get("current").cloned().unwrap_or(json!(0));
                self.plan_summary = json!({"cached":cached});
                if let Some(total) = e.get("total") {
                    self.plan_summary["total"] = total.clone();
                }
                j["metrics"]["cached"] = cached;
                if j["planId"].is_null() {
                    if let Some(id) = e.get("entityId") {
                        j["planId"] = id.clone();
                    } else if let Some(fields) = j.as_object_mut() {
                        fields.shift_remove("planId");
                    }
                }
            }
            "phase_start" | "attempt_start" | "upload_start" | "activity_start" => {
                let k = if kind == "activity_start" {
                    activity_type(e)
                } else {
                    kind.trim_end_matches("_start")
                };
                let i = a.activity(job, e, k, true, defs);
                let row = &mut a.rows[i];
                if kind != "activity_start"
                    || (!terminal(s(&row["status"])) && row["finishedAt"].is_null())
                {
                    row["status"] = json!("running");
                }
            }
            "phase_finish" | "attempt_finish" | "upload_finish" | "activity_stop" => {
                let k = if kind == "activity_stop" {
                    activity_type(e)
                } else {
                    kind.trim_end_matches("_finish")
                };
                let row = a.stop(job, e, k, kind != "activity_stop", defs);
                if kind == "phase_finish"
                    && row["status"] == "success"
                    && !first(&[
                        &e["labels"]["importedCount"],
                        &e["labels"]["publishedCount"],
                    ])
                    .is_null()
                {
                    row["outputs"] = json!(array(&e["outputs"]));
                }
            }
            "phase" => {
                for &i in a.by_drv.get(s(&e["drvPath"])).into_iter().flatten() {
                    let row = &mut a.rows[i];
                    if row["jobKey"] == j["key"] && row["open"] == true {
                        row["phase"] = first(&[&e["phase"], &e["name"]]).clone();
                    }
                }
            }
            "job" | "activity_snapshot" => a.snapshot(job, &mut event, defs),
            "snapshot" => {
                // Counts are cumulative only within a single reporter scope.
                let snapshot = job.snapshots.entry(scope(e)).or_default();
                for key in METRICS {
                    let field = s(&e["labels"][key]);
                    if field.bytes().all(|b| b.is_ascii_digit())
                        && let Ok(value @ 0..=9_007_199_254_740_991) = field.parse::<u64>()
                    {
                        snapshot.insert(key, value);
                    }
                }
                if !e["current"].is_null() || !e["total"].is_null() {
                    j["progress"] = json!({"done":e["current"],"expected":e["total"]});
                }
            }
            "cache_reuse" => {
                if status(s(&e["status"])) == "running" {
                    let i = a.activity(job, e, "import", true, defs);
                    a.rows[i]["status"] = json!("running");
                } else {
                    a.stop(job, e, "import", true, defs);
                }
            }
            "warning" | "failure" => {
                if kind == "failure" && !self.summary {
                    if j["failures"].is_null() {
                        j["failures"] = json!([]);
                    }
                    let failures = j["failures"].as_array_mut().unwrap();
                    if failures.len() < 50 {
                        failures.push(json!({"kind":e["labels"]["sourceType"].as_str().filter(|v| !v.is_empty()).unwrap_or("failure"),
                            "name":e["name"],"drvPath":e["drvPath"],"phase":e["phase"],"occurredAt":time}));
                    }
                }
                if self.diagnostics.len() < 100
                    && let Some(message) = e["message"].as_str()
                {
                    self.diagnostics.insert(message.to_owned());
                }
            }
            "queued" | "dispatched" | "completed" | "blocked" => {
                let id = s(first(&[&e["labels"]["groupId"], &e["entityId"]]));
                if let Some(plan) = self.plans.get_mut(id) {
                    plan["schedulerStatus"] = json!(match kind {
                        "dispatched" => "running",
                        "queued" => "queued",
                        _ => e["status"].as_str().unwrap_or(kind),
                    });
                    if kind == "queued" {
                        plan["queuedAt"] = time;
                    }
                }
            }
            _ => {}
        }
    }
}

fn apply_plan(job: &mut Value, plan: &Value) {
    job["plannedAt"] = plan["plannedAt"].clone();
    job["queuedAt"] = plan["queuedAt"].clone();
    if array(&job["needs"]).is_empty() {
        job["needs"] = json!(array(&plan["dependencies"]));
    }
    for field in ["system", "planId"] {
        if job[field].is_null() {
            job[field] = plan[field].clone();
        }
    }
    job["stage"] = plan["stage"].clone();
    job["runner"] = first(&[&plan["runner"], &job["matrix"]["runner"]]).clone();
    job["consumers"] = json!(array(&plan["consumers"]));
}

fn planned_job(id: &str, plan: &Value, finished: bool) -> Value {
    let mut j = job_template(plan);
    apply_plan(&mut j, plan);
    j["id"] = json!(id);
    j["key"] = json!(format!("planned:{id}"));
    j["invocationId"] = Value::Null;
    j["attemptId"] = Value::Null;
    j["name"] = json!(plan["name"].as_str().unwrap_or(id));
    j["logicalJob"] = json!(id);
    j["groupId"] = json!(id);
    j["runner"] = plan["runner"].clone();
    let reported = plan["schedulerStatus"].as_str().unwrap_or("planned");
    let blocked = reported == "blocked";
    j["status"] = json!(if finished && !blocked {
        "incomplete"
    } else {
        status(reported)
    });
    j["reportedStatus"] = json!(reported);
    j["statusReason"] = json!(if blocked {
        "The scheduler reported that a prerequisite blocked this job."
    } else if finished {
        "Workflow ended without a matching invocation report"
    } else {
        "The plan announced this job. No invocation has reported yet."
    });
    j
}

impl Job {
    fn finish(
        self,
        rows: &mut [Value],
        plans: &IndexMap<String, Value>,
        github: &Value,
        stale_before: f64,
        summary: bool,
    ) -> Value {
        let mut j = self.data;
        if let Some(p) = plans.get(s(&j["id"])) {
            apply_plan(&mut j, p);
        }
        let completed = github["run"]["status"] == "completed";
        let live = first(&[&j["heartbeatAt"], &self.last_received, &j["registeredAt"]]);
        let stale =
            !completed && j["terminal"] != true && live.as_f64().is_some_and(|t| t < stale_before);
        j["stale"] = json!(stale);
        j["status"] = json!(status(s(&j["reportedStatus"])));
        if stale {
            j["status"] = json!("stale");
            j["statusReason"] = json!("Heartbeat is stale; no terminal outcome has been received");
        } else if completed && j["terminal"] != true {
            j["status"] = json!("incomplete");
            j["statusReason"] = json!("Workflow ended without a final builder report");
        }
        if !self.states.is_empty() {
            if !summary {
                let paths: IndexSet<_> = self
                    .states
                    .iter()
                    .filter_map(|((_, path), state)| (status(state) == "failed").then_some(path))
                    .collect();
                if !paths.is_empty() {
                    j["failedPaths"] = json!(paths.into_iter().take(50).collect::<Vec<_>>());
                }
            }
            for field in ["built", "cached"] {
                let paths: HashSet<_> = self
                    .states
                    .iter()
                    .filter_map(|((_, path), state)| (state == field).then_some(path))
                    .collect();
                j["metrics"][field] = json!(paths.len());
            }
        }
        let mut counts = HashMap::new();
        let mut phases = Vec::new();
        for i in self.rows {
            let r = &mut rows[i];
            let success = r["status"] == "success";
            match s(&r["kind"]) {
                "build" if terminal(s(&r["status"])) => {
                    *counts.entry("actualBuilds").or_insert(0) +=
                        usize::from(success && r["reportedStatus"] == "built")
                }
                "download" => *counts.entry("downloads").or_insert(0) += usize::from(success),
                "upload" => *counts.entry("uploads").or_insert(0) += usize::from(success),
                "import" => *counts.entry("imports").or_insert(0) += usize::from(success),
                _ => {}
            }
            if r["open"] == true {
                if j["terminal"] == true || j["status"] == "incomplete" {
                    r["status"] = json!("incomplete");
                } else if stale {
                    r["status"] = json!("stale");
                }
            }
            if r["kind"] == "phase" {
                phases.push(r.clone());
            }
        }
        for (field, count) in counts {
            j["metrics"][field] = json!(count);
        }
        j["metrics"]["actualDownloads"] = j["metrics"]["downloads"].clone();
        for field in METRICS {
            let mut values = self
                .snapshots
                .values()
                .filter_map(|s| s.get(field))
                .copied();
            if let Some(v) = values.next() {
                j["metrics"][field] = json!(values.fold(v, u64::saturating_add));
            }
        }
        for (phase, key, metric) in [
            ("import_prerequisites", "importedPaths", "imports"),
            ("publish", "publishedPaths", "published"),
        ] {
            let paths: IndexSet<_> = phases
                .iter()
                .filter(|r| r["phase"] == phase)
                .flat_map(|r| strings(&r["outputs"]))
                .collect();
            if !paths.is_empty() {
                j["metrics"][metric] =
                    json!(j["metrics"][metric].as_u64().unwrap_or(0) + paths.len() as u64);
            }
            j[key] = json!(paths.into_iter().collect::<Vec<_>>());
        }
        j["phases"] = Value::Array(phases);
        if let Some(item) = array(&github["jobs"]).iter().find(|candidate| {
            (!j["checkRunId"].is_null() && candidate["checkRunId"] == j["checkRunId"])
                || (!j["url"].is_null() && candidate["url"] == j["url"])
        }) {
            j["github"] = item.clone();
            j["githubStatus"] = github_status(item);
        }
        j
    }
}

fn link_jobs(rows: &mut [Value], github: &Value) {
    let by_group: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, j)| Some((j["groupId"].as_str()?.to_owned(), i)))
        .collect();
    for i in 0..rows.len() {
        let job = &mut rows[i];
        if job["github"].is_null()
            && job["checkRunId"].is_null()
            && !array(&job["consumers"]).is_empty()
            && let Some(item) = match_job(
                array(&github["jobs"]),
                "",
                &worker_name(job),
                s(&job["system"]),
            )
        {
            job["github"] = item.clone();
            job["githubStatus"] = github_status(item);
            if job["url"].is_null() {
                job["url"] = item["url"].clone();
            }
            job["checkRunId"] = item["checkRunId"].clone();
        }
        let job = &rows[i];
        let imports: HashSet<_> = strings(&job["importedPaths"]).collect();
        let mut handoffs = Vec::new();
        for producer in strings(&job["needs"]).filter_map(|id| by_group.get(id).map(|&n| &rows[n]))
        {
            let outputs: Vec<_> = strings(&producer["publishedPaths"])
                .filter(|path| imports.contains(path))
                .collect();
            if !outputs.is_empty() {
                handoffs.push(json!({"from":producer["key"],"outputs":outputs}));
            }
        }
        rows[i]["handoffs"] = Value::Array(handoffs);
    }
}

fn evidence_status(counts: &Value) -> &'static str {
    if counts["total"] == 0 {
        return "unknown";
    }
    for key in [
        "failed",
        "cancelled",
        "running",
        "stale",
        "incomplete",
        "unknown",
        "queued",
        "planned",
        "blocked",
    ] {
        if counts[key] != 0 {
            return if key == "unknown" { "incomplete" } else { key };
        }
    }
    if counts["success"] == counts["total"] {
        "success"
    } else {
        "unknown"
    }
}

impl Projection {
    fn finish(
        mut self,
        metadata: &Value,
        mut github: Value,
        now: i64,
        stale: i64,
        revision: i64,
    ) -> Value {
        // GitHub sometimes reports created_at as started_at before dispatch.
        if let Some(jobs) = github.get_mut("jobs").and_then(Value::as_array_mut) {
            for job in jobs {
                if status(s(&job["status"])) == "queued" {
                    job["startedAt"] = Value::Null;
                }
            }
        }
        let completed = github["run"]["status"] == "completed";
        let invocations = self.jobs.len();
        let mut jobs: Vec<_> = self
            .jobs
            .into_values()
            .map(|job| {
                job.finish(
                    &mut self.activities.rows,
                    &self.plans,
                    &github,
                    (now - stale) as f64 / 1000.,
                    self.summary,
                )
            })
            .collect();
        let existing: HashSet<String> = jobs.iter().map(|job| s(&job["id"]).to_owned()).collect();
        for (id, p) in self.plans {
            if !existing.contains(&id) {
                jobs.push(planned_job(&id, &p, completed));
            }
        }
        link_jobs(&mut jobs, &github);
        let mut counts = json!({"total":jobs.len(),"planned":0,"queued":0,"running":0,"success":0,"failed":0,
            "cancelled":0,"blocked":0,"unknown":0,"incomplete":0,"stale":0});
        for j in &jobs {
            let key = s(&j["status"]);
            counts[key] = json!(counts[key].as_u64().unwrap_or(0) + 1);
        }
        let reported = evidence_status(&counts);
        let workflow_status = github_status(&github["run"]);
        let workflow_start = seconds(&github["run"]["startedAt"]);
        let workflow_end = if completed {
            seconds(&github["run"]["updatedAt"])
        } else {
            Value::Null
        };
        let all_done = jobs.iter().all(|j| j["terminal"] == true);
        let stale = counts["stale"] != 0;
        let start = if workflow_start.is_null() {
            min(jobs.iter().map(|j| j["startedAt"].clone()))
        } else {
            workflow_start.clone()
        };
        let end = if github.is_null() && all_done {
            max(jobs.iter().map(|j| j["finishedAt"].clone()))
        } else {
            workflow_end.clone()
        };
        let updated = max(jobs.iter().map(|j| j["registeredAt"].clone()).chain([
            self.updated_at,
            seconds(&metadata["updatedAtMs"]),
            seconds(&github["observedAtMs"]),
        ]));
        let telemetry = if invocations == 0 {
            if completed { "not_reported" } else { "waiting" }
        } else if all_done {
            "complete"
        } else if completed || stale {
            "incomplete"
        } else {
            "receiving"
        };
        let mut gh_run = github.get_mut("run").map(Value::take).unwrap_or_default();
        if !github.is_null() {
            gh_run["observedAtMs"] = github["observedAtMs"].take();
        }
        let github_jobs = github.get_mut("jobs").map(Value::take).unwrap_or_default();
        let mut run = json!({
            "id":metadata["id"],"provider":"github","repository":metadata["repository"],"repositoryId":metadata["repositoryId"],
            "workflow":metadata["workflow"],"branch":metadata["branch"],"commitSha":first(&[&metadata["headSha"],&metadata["sha"]]),
            "checkoutSha":metadata["sha"],"baseSha":metadata["baseSha"],"pullRequest":metadata["pullRequestNumber"].as_u64().filter(|&n| n>0),
            "title":metadata["title"],"commitMessage":metadata["commitMessage"],"actor":metadata["actor"],"url":metadata["runUrl"],
            "githubRunId":metadata["runId"],"runAttempt":metadata["runAttempt"],
            "status":if invocations>0 {reported} else {workflow_status.as_str().unwrap_or("queued")},
            "reportedStatus":reported,"stale":stale,"invocationCount":invocations,"planSummary":self.plan_summary,
            "reportState":github["reportState"], "telemetryStatus":telemetry,"workflowStatus":workflow_status,
            "discoveredAt":seconds(&metadata["registeredAtMs"]),
            "firstRunnerStartedAt":min(array(&github_jobs).iter().filter(|j|j["conclusion"]!="skipped").map(|j|seconds(&j["startedAt"]))),
            "workflowStartedAt":workflow_start,"workflowFinishedAt":workflow_end,"workflowDurationSeconds":duration(&workflow_start,&workflow_end),
            "startedAt":start,"finishedAt":end,"updatedAt":updated,"heartbeatAt":max(jobs.iter().map(|j|j["heartbeatAt"].clone())),
            "durationSeconds":duration(&start,&end),"counts":counts,
            "planId":jobs.iter().find_map(|j|j["planId"].as_str())
        });
        run["github"] = gh_run;
        let mut report = json!({"schemaVersion":1,"revision":revision,"now":now as f64/1000.});
        report["run"] = run;
        report["jobs"] = Value::Array(jobs);
        report["activities"] = Value::Array(self.activities.rows);
        report["derivations"] = Value::Array(self.definitions.into_values().collect());
        report["derivationBlocks"] = Value::Array(self.blocks.into_values().collect());
        report["githubJobs"] = if github_jobs.is_null() {
            json!([])
        } else {
            github_jobs
        };
        report["diagnostics"] =
            Value::Array(self.diagnostics.into_iter().map(Value::String).collect());
        report
    }
}

fn compatible(active: &Value, job: &Value) -> bool {
    if !job["checkRunId"].is_null() && !active["checkRunId"].is_null() {
        return job["checkRunId"] == active["checkRunId"];
    }
    if !job["planId"].is_null() && !active["planId"].is_null() && job["planId"] != active["planId"]
    {
        return false;
    }
    if job["groupId"].is_null() {
        active["kind"] == "planner"
    } else {
        job["groupId"] == active["groupId"]
    }
}

pub(super) fn project(
    conn: &Connection,
    metadata: &Value,
    now: i64,
    stale: i64,
    summary: bool,
    mut source: Option<&mut packages::Source>,
) -> Result<Value> {
    use crate::store;
    let id = s(&metadata["id"]);
    let mut p = Projection {
        summary,
        ..Default::default()
    };
    let mut terminal = HashSet::new();
    for reg in store::invocations(conn, id)? {
        let key = s(&reg["invocationId"]);
        let job = Job::new(&reg, key, reg["registeredAtMs"].clone(), false);
        p.jobs.insert(key.to_owned(), job);
    }
    let headers = store::artifact_headers(conn, id, None)?;
    if !headers.is_empty() {
        let mut stmt = conn.prepare_cached("SELECT DISTINCT e.invocation_id FROM invocations i JOIN events e ON e.invocation_id=i.id
            WHERE i.run_key=? AND json_extract(e.event,'$.kind')='invocation_finish' AND json_extract(e.event,'$.terminal')=1")?;
        for result in stmt.query_map([id], |r| r.get::<_, String>(0))? {
            terminal.insert(result?);
        }
    }
    // A complete live stream wins. A later final batch supersedes a recovered
    // archive on the next read, without changing any stored sequence numbers.
    let mut recovered = Vec::new();
    for header in &headers {
        let reg = &header["registration"];
        let job = &reg["job"];
        let mut matches = p
            .jobs
            .iter()
            .filter(|(_, active)| compatible(&active.data, job));
        let key = match matches.next() {
            Some((key, active))
                if matches.next().is_none()
                    && !terminal.contains(key)
                    && active.data["source"] != "artifact" =>
            {
                key.clone()
            }
            Some(_) => continue,
            None => s(&reg["invocationId"]).to_owned(),
        };
        p.jobs.insert(
            key.clone(),
            Job::new(reg, &key, job["startedAtMs"].clone(), true),
        );
        recovered.push((key, header));
    }
    store::for_each_event(conn, id, summary, |event| {
        if p.jobs
            .get(s(&event["invocationId"]))
            .is_some_and(|job| job.data["source"] != "artifact")
        {
            p.apply(event, source.as_deref_mut());
        }
    })?;
    for (key, header) in recovered {
        store::for_each_artifact_event(conn, header, summary, |mut event| {
            event["invocationId"] = json!(key);
            event["streamId"] = json!("artifact");
            event["receivedAtMs"] = event["occurredAtMs"].clone();
            p.apply(event, source.as_deref_mut());
        })?;
    }
    let gh = store::github(conn, id)?.unwrap_or_default();
    Ok(p.finish(metadata, gh, now, stale, store::revision(conn)?))
}

pub fn project_run(
    conn: &Connection,
    metadata: &Value,
    now_ms: i64,
    stale_after_ms: i64,
    summary: bool,
) -> Result<Value> {
    project(conn, metadata, now_ms, stale_after_ms, summary, None)
}

pub fn project_runs(
    conn: &Connection,
    runs: &[Value],
    now_ms: i64,
    stale_after_ms: i64,
) -> Result<Value> {
    let mut summaries = Vec::with_capacity(runs.len());
    for metadata in runs {
        summaries.push(project_run(conn, metadata, now_ms, stale_after_ms, true)?["run"].take());
    }
    let mut out = json!({"schemaVersion":1,"revision":crate::store::revision(conn)?,"now":now_ms as f64 / 1000.});
    out["runs"] = Value::Array(summaries);
    Ok(out)
}
