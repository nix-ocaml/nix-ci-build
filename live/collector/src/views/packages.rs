use super::*;
use std::sync::OnceLock;

#[derive(Default, serde::Serialize)]
struct Observation {
    name: Option<String>,
    system: Option<String>,
    attributes: Vec<String>,
    job_key: Option<String>,
    status: Option<String>,
    measured: Option<(String, f64, String)>,
    duration: Option<f64>,
    evidence: Vec<String>,
}

#[derive(Default)]
pub(super) struct Source {
    pub key: String,
    pub blocks: Vec<String>,
    pub inline: Arc<Vec<Value>>,
    pub planner_count: usize,
    pub generation: i64,
    pub now: i64,
    pub receiving: bool,
    pub plan: Value,
    started: Value,
    observations: IndexMap<String, Observation>,
    availability: HashMap<String, Vec<String>>,
    planner_inline: IndexMap<String, Value>,
    planner_blocks: IndexSet<String>,
    enriched: bool,
}

impl Source {
    fn read_plan(&mut self, e: &Value) {
        let cache = s(&e["labels"]["rootCache"]);
        if e["kind"] != "plan"
            || cache.is_empty()
            || !cache
                .bytes()
                .all(|c| matches!(c, b'0' | b'1' | b'-' | b','))
        {
            return;
        }
        let entries: Vec<_> = cache.split(',').map(str::to_owned).collect();
        let block = &e["derivationBlock"];
        if block["count"] == entries.len() {
            self.availability
                .insert(s(&block["id"]).to_owned(), entries);
        } else if entries.len() == array(&e["derivations"]).len() {
            for (row, entry) in array(&e["derivations"]).iter().zip(entries) {
                self.availability
                    .insert(s(&row["drvPath"]).to_owned(), vec![entry]);
            }
        }
    }

    fn add_plan(&mut self, e: &Value) {
        if let Some(id) = e["derivationBlock"]["id"].as_str() {
            self.planner_blocks.insert(id.to_owned());
        }
        for row in array(&e["derivations"]) {
            self.planner_inline
                .insert(s(&row["drvPath"]).to_owned(), row.clone());
        }
    }

    pub(super) fn observe(&mut self, e: &Value, j: &Value) {
        self.read_plan(e);
        if e["kind"] == "plan"
            && (!s(&e["labels"]["rootCache"]).is_empty()
                || matches!(s(&j["kind"]), "plan" | "planning" | "planner"))
        {
            self.enriched |= e["labels"]["dictionaryVersion"] == "2";
            self.add_plan(e);
        }
        for group in array(&e["matrixJobs"]) {
            for path in strings(&group["roots"]) {
                let o = self.observations.entry(path.to_owned()).or_default();
                if o.system.is_none() {
                    o.system = group["system"].as_str().map(String::from);
                }
            }
        }
        let Some(drv) = e["drvPath"].as_str() else {
            return;
        };
        if !matches!(s(&e["kind"]), "job" | "failure" | "activity_snapshot") {
            return;
        }
        let o = self.observations.entry(drv.to_owned()).or_default();
        if o.name.is_none() {
            o.name = e["name"].as_str().map(String::from);
        }
        if o.system.is_none() {
            o.system = j["system"].as_str().map(String::from);
        }
        o.job_key = j["key"].as_str().map(String::from);
        if !array(&e["attributes"]).is_empty() {
            o.attributes = strings(&e["attributes"]).map(String::from).collect();
        }
        if e["kind"] == "activity_snapshot" {
            let kind = s(&e["activityType"]);
            if let Ok(seconds) = s(&e["labels"][format!("{kind}Seconds")]).parse::<f64>()
                && seconds > 0.
                && seconds.is_finite()
            {
                o.measured = Some((kind.to_owned(), seconds, s(&j["key"]).to_owned()));
            }
        } else {
            o.status = Some(
                if e["kind"] == "failure" {
                    "failed"
                } else if e["status"] == "cached" {
                    "cached"
                } else {
                    status(s(&e["status"]))
                }
                .to_owned(),
            );
        }
    }

    fn activity(&mut self, row: &Value) {
        let Some(path) = row["drvPath"].as_str() else {
            return;
        };
        let kind = s(&row["kind"]);
        if !matches!(kind, "build" | "download") {
            return;
        }
        let o = self.observations.entry(path.to_owned()).or_default();
        if !o.evidence.iter().any(|k| k == kind) {
            o.evidence.push(kind.to_owned());
        }
        if o.name.is_none() {
            o.name = row["name"].as_str().map(String::from);
        }
        let built =
            kind == "build" && row["status"] == "success" && row["reportedStatus"] == "built";
        let downloaded =
            kind == "download" && row["status"] == "success" && row["reportedStatus"] != "built";
        match o.status.as_deref() {
            Some("failed" | "blocked" | "cancelled")
                if o.job_key.as_deref() == row["jobKey"].as_str() =>
            {
                return;
            }
            Some("built") if !built => return,
            Some("downloaded" | "cached" | "success") if !built && !downloaded => return,
            _ => {}
        }
        o.status = Some(
            if built {
                "built"
            } else if downloaded {
                "downloaded"
            } else {
                s(&row["status"])
            }
            .to_owned(),
        );
        o.job_key = row["jobKey"].as_str().map(String::from);
        o.duration = match &o.measured {
            Some((k, t, key)) if k == kind && Some(key) == o.job_key.as_ref() => Some(*t),
            _ => row["durationSeconds"].as_f64(),
        };
    }

    pub(super) fn load(
        conn: &Connection,
        run: &Value,
        now: i64,
        stale: i64,
        generation: i64,
    ) -> Result<Self> {
        let mut source = Self {
            now,
            generation,
            ..Default::default()
        };
        let mut report = project::project(conn, run, now, stale, false, Some(&mut source))?;
        for row in array(&report["activities"]) {
            source.activity(row);
        }
        let projected = &report["run"];
        source.receiving = projected["telemetryStatus"] == "receiving";
        source.started = projected["startedAt"].clone();
        source.plan = projected["planSummary"].clone();
        // Older reporters lack package identities. A verified archive may
        // enrich that dictionary only if the planner IDs match.
        let mut replaced = IndexSet::new();
        if (!source.enriched || source.availability.is_empty()) && !projected["planId"].is_null() {
            for header in crate::store::artifact_headers(conn, s(&run["id"]), None)? {
                let job = &header["registration"]["job"];
                if job["kind"] != "planner" || job["planId"] != projected["planId"] {
                    continue;
                }
                let mut plans = Vec::new();
                crate::store::for_each_artifact_event(conn, &header, false, |e| {
                    if e["kind"] == "plan" {
                        plans.push(e);
                    }
                })?;
                let replace = !source.enriched
                    && plans
                        .iter()
                        .any(|e| e["labels"]["dictionaryVersion"] == "2");
                if replace {
                    replaced = std::mem::take(&mut source.planner_blocks);
                    source.planner_inline.clear();
                    for plan in &plans {
                        source.add_plan(plan);
                    }
                }
                for plan in &plans {
                    source.read_plan(plan);
                }
                if replace || (source.enriched && !source.availability.is_empty()) {
                    break;
                }
            }
        }
        for block in array(&report["derivationBlocks"]) {
            let id = s(&block["id"]);
            if !replaced.contains(id) {
                source.planner_blocks.insert(id.to_owned());
            }
        }
        source.blocks = std::mem::take(&mut source.planner_blocks)
            .into_iter()
            .collect();
        source.planner_count = source.planner_inline.len();
        if let Value::Array(rows) = report["derivations"].take() {
            for row in rows {
                source
                    .planner_inline
                    .entry(s(&row["drvPath"]).to_owned())
                    .or_insert(row);
            }
        }
        source.inline = Arc::new(
            std::mem::take(&mut source.planner_inline)
                .into_values()
                .collect(),
        );
        source.key = crate::digest(serde_json::to_vec(&(
            2,
            &source.blocks,
            source.inline.as_slice(),
            source.planner_count,
        ))?);
        Ok(source)
    }

    pub(super) fn cost(&self) -> Result<usize> {
        let size =
            serde_json::to_vec(&(&self.blocks, self.inline.as_slice(), &self.availability))?.len();
        let mut cost = 1024 + size * 3;
        for (path, o) in &self.observations {
            cost += 256 + path.len() + serde_json::to_vec(o)?.len();
        }
        Ok(cost)
    }
}

type Lookup = HashMap<(String, String), Option<Arc<str>>>;

#[derive(Default)]
struct Matches {
    names: Lookup,
    attrs: Lookup,
    identities: Lookup,
}

fn add(map: &mut Lookup, set: &str, attr: &str, path: &Arc<str>) {
    map.entry((set.to_owned(), attr.to_owned()))
        .and_modify(|current| {
            if current.as_ref() != Some(path) {
                *current = None;
            }
        })
        .or_insert_with(|| Some(path.clone()));
}

// Borrow search fields from the shared dictionary. Materialize only the
// requested page, rather than 25,000 JSON objects for a single search.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Package<'a> {
    drv_path: &'a str,
    name: &'a str,
    attributes: &'a [String],
    #[serde(skip_serializing_if = "<[Identity]>::is_empty")]
    identities: &'a [Identity],
    system: Option<&'a str>,
    cached_at_planning: bool,
    uncached_at_planning: bool,
    status: &'a str,
    job_key: Option<&'a str>,
    duration_seconds: Option<f64>,
    evidence: &'a [String],
}

pub(super) struct View {
    pub source: Arc<Source>,
    pub catalog: Arc<Catalog>,
    pub pending: bool,
    pub unavailable: bool,
    pub partial: bool,
    matches: OnceLock<Matches>,
}

fn identities(item: &Value) -> impl Iterator<Item = (String, String)> + '_ {
    array(&item["identities"])
        .iter()
        .map(|id| (s(&id["set"]).to_owned(), s(&id["attr"]).to_owned()))
}

fn same_identity(old: &Value, current: &Value) -> bool {
    let prior: HashSet<_> = identities(old).collect();
    !prior.is_empty()
        && !array(&current["identities"]).is_empty()
        && identities(current).all(|id| prior.contains(&id))
}

impl View {
    pub fn new(source: Arc<Source>) -> Self {
        Self {
            source,
            catalog: Arc::default(),
            pending: false,
            unavailable: false,
            partial: false,
            matches: OnceLock::new(),
        }
    }

    fn entry(&self, row: &Row) -> Option<&str> {
        let entries = &self.source.availability;
        match row.block {
            None => entries.get(&row.drv_path)?.first(),
            Some(b) => entries.get(self.source.blocks.get(b)?)?.get(row.offset),
        }
        .map(String::as_str)
    }

    pub fn cache_state(&self, row: &Row) -> &'static str {
        let plan = &self.source.plan;
        match self.entry(row) {
            Some(entry) if entry.contains('0') => "uncached",
            Some(entry) if entry.contains('1') => "cached",
            None | Some("")
                if !row.attributes.is_empty()
                    && self.catalog.roots > 0
                    && plan["total"] == self.catalog.roots
                    && plan["cached"] == plan["total"] =>
            {
                "cached"
            }
            _ => "unknown",
        }
    }

    fn paths(&self) -> impl Iterator<Item = &str> {
        self.catalog.rows.iter().map(|r| r.drv_path.as_str()).chain(
            self.source
                .observations
                .keys()
                .filter(|p| !self.catalog.by_path.contains_key(*p))
                .map(String::as_str),
        )
    }

    pub fn get(&self, path: &str) -> Option<Value> {
        self.package(path).map(|p| json!(p))
    }

    fn package<'a>(&'a self, path: &'a str) -> Option<Package<'a>> {
        let row = self.catalog.get(path);
        let observed = self.source.observations.get(path);
        if row.is_none() && observed.is_none() {
            return None;
        }
        let attrs = row
            .map(|r| r.attributes.as_slice())
            .filter(|v| !v.is_empty())
            .or_else(|| observed.map(|o| o.attributes.as_slice()))
            .unwrap_or_default();
        let cache = row.map(|r| self.cache_state(r)).unwrap_or("unknown");
        let pending = self.source.receiving && (observed.is_some() || !attrs.is_empty());
        let state = observed.and_then(|o| o.status.as_deref()).unwrap_or(
            if cache == "unknown" && pending {
                "planned"
            } else {
                cache
            },
        );
        let name = row
            .and_then(|r| r.name.as_deref())
            .or_else(|| observed.and_then(|o| o.name.as_deref()))
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
        let system = row
            .and_then(|r| r.system.as_deref())
            .or_else(|| observed.and_then(|o| o.system.as_deref()));
        Some(Package {
            drv_path: path,
            name,
            attributes: attrs,
            system,
            identities: row.map(|r| r.identities.as_slice()).unwrap_or_default(),
            cached_at_planning: cache == "cached",
            uncached_at_planning: cache == "uncached",
            status: state,
            job_key: observed.and_then(|o| o.job_key.as_deref()),
            duration_seconds: observed.and_then(|o| o.duration),
            evidence: observed.map(|o| o.evidence.as_slice()).unwrap_or_default(),
        })
    }

    fn matches(&self) -> &Matches {
        self.matches.get_or_init(|| {
            let mut m = Matches::default();
            for path in self.paths() {
                let Some(item) = self.package(path) else {
                    continue;
                };
                let path = Arc::<str>::from(path);
                for id in item.identities {
                    add(&mut m.identities, &id.set, &id.attr, &path);
                }
                if let Some(system) = item.system {
                    add(&mut m.names, system, item.name, &path);
                    for attr in item.attributes {
                        add(&mut m.attrs, system, attr, &path);
                    }
                }
            }
            m
        })
    }

    pub fn match_item(&self, current: &Value) -> (&'static str, Option<Value>) {
        let path = s(&current["drvPath"]);
        let same = self.get(path);
        if self.pending || self.unavailable {
            return (if same.is_some() { "path" } else { "missing" }, same);
        }
        if !array(&current["identities"]).is_empty() {
            if same
                .as_ref()
                .is_some_and(|item| same_identity(item, current))
            {
                return ("path", same);
            }
            let ids = &self.matches().identities;
            if !ids.is_empty() {
                let paths: HashSet<_> = identities(current).filter_map(|id| ids.get(&id)).collect();
                if paths.is_empty() {
                    return ("missing", None);
                }
                if paths.len() == 1
                    && let Some(Some(p)) = paths.into_iter().next()
                {
                    return (
                        if p.as_ref() == path {
                            "path"
                        } else {
                            "identity"
                        },
                        self.get(p),
                    );
                }
                return ("ambiguous", None);
            }
        }
        if same.is_some() {
            return ("path", same);
        }
        if let Some(system) = current["system"].as_str() {
            let m = self.matches();
            let name = m
                .names
                .get(&(system.to_owned(), s(&current["name"]).to_owned()));
            if let Some(Some(p)) = name {
                return ("name", self.get(p));
            }
            let paths: HashSet<_> = strings(&current["attributes"])
                .filter_map(|a| m.attrs.get(&(system.to_owned(), a.to_owned())))
                .collect();
            if paths.len() == 1
                && let Some(Some(p)) = paths.iter().next()
            {
                return ("attribute", self.get(p));
            }
            if !paths.is_empty() || name.is_some() {
                return ("ambiguous", None);
            }
        }
        ("missing", None)
    }
}

fn list(view: &View, query: &Query) -> ApiResult<Value> {
    let offset = page_number(
        query,
        "offset",
        0,
        0,
        9_007_199_254_740_991,
        "Invalid package page",
    )?;
    let limit = page_number(query, "limit", 50, 1, 100, "Invalid package page")?;
    let q = parameter(query, "q").trim().to_lowercase();
    if q.encode_utf16().count() > 2048 {
        return Err(ApiError::new(400, "Package query too long"));
    }
    let system = parameter(query, "system");
    let state = parameter(query, "status");
    let mut systems = std::collections::BTreeSet::new();
    let mut statuses = std::collections::BTreeSet::new();
    let mut matches = Vec::new();
    let mut total = 0;
    for path in view.paths() {
        let Some(item) = view.package(path) else {
            continue;
        };
        total += 1;
        let sys = item.system.unwrap_or_default();
        if !sys.is_empty() {
            systems.insert(sys);
        }
        statuses.insert(item.status);
        if item.uncached_at_planning {
            statuses.insert("uncached");
        }
        if !system.is_empty() && system != sys {
            continue;
        }
        match state {
            "" => {}
            "uncached" if item.uncached_at_planning => {}
            value if value == item.status => {}
            _ => continue,
        }
        if !q.is_empty()
            && ![path, item.name]
                .into_iter()
                .chain(item.attributes.iter().map(String::as_str))
                .chain(item.identities.iter().map(|id| id.set.as_str()))
                .any(|text| text.to_lowercase().contains(&q))
        {
            continue;
        }
        matches.push((item.duration_seconds.unwrap_or(-1.), (item.name, sys, path)));
    }
    let by_duration = parameter(query, "sort") == "duration";
    matches.sort_unstable_by(|(a, ka), (b, kb)| {
        if by_duration {
            b.total_cmp(a).then_with(|| ka.cmp(kb))
        } else {
            ka.cmp(kb)
        }
    });
    let matched = matches.len();
    let items: Vec<_> = matches
        .into_iter()
        .skip(offset)
        .take(limit)
        .filter_map(|(_, (_, _, path))| view.get(path))
        .collect();
    Ok(
        json!({"total":total,"matched":matched,"systems":systems,"statuses":statuses,"offset":offset,"limit":limit,
        "items":items,"pending":view.pending,"unavailable":view.unavailable}),
    )
}

async fn detail(app: &App, view: &mut View, mut item: Value) -> Value {
    const LIMIT: usize = 500;
    let row = view.catalog.get(s(&item["drvPath"]));
    let mut definition = None;
    if let Some(row) = row {
        match index::definition(app, view, row).await {
            Ok(d) => definition = d,
            Err(_) => view.unavailable = true,
        }
    }
    let reverse = row.map(|r| r.reverse.as_slice()).unwrap_or_default();
    let mut inputs = Vec::new();
    let mut count = 0;
    item["hasMetadata"] = json!(definition.is_some());
    if let Some(def) = definition {
        for path in strings(&def["dependencies"]).collect::<IndexSet<_>>() {
            if let Some(input) = view.package(path) {
                count += 1;
                if count <= LIMIT {
                    inputs.push(json!(input));
                }
            }
        }
        for field in [
            "outputNames",
            "inputOutputs",
            "identities",
            "outputs",
            "dependencies",
        ] {
            if let Some(v) = def.get(field) {
                item[field] = v.clone();
            }
        }
        if let Some(outputs) = def["outputs"].as_array() {
            let cache = row
                .and_then(|r| view.entry(r))
                .unwrap_or_default()
                .as_bytes();
            item["missingOutputs"] = json!(
                outputs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, p)| (cache.get(i) == Some(&b'0')).then_some(p))
                    .collect::<Vec<_>>()
            );
        }
    }
    item["reverseDependencies"] = json!(
        reverse
            .iter()
            .take(LIMIT)
            .filter_map(|&i| view.catalog.rows.get(i).map(|r| &r.drv_path))
            .collect::<Vec<_>>()
    );
    item["reverseDependencyCount"] = json!(reverse.len());
    item["inputs"] = Value::Array(inputs);
    item["inputCount"] = json!(count);
    item["truncated"] = json!(reverse.len() > LIMIT || count > LIMIT);
    item
}

fn allowed(run: &Value, repos: Option<&HashSet<String>>) -> bool {
    repos.is_none_or(|set| {
        run["repositoryId"]
            .as_str()
            .is_some_and(|id| set.contains(id))
    })
}

fn previous_runs(
    conn: &Connection,
    run: &Value,
    repos: Option<&HashSet<String>>,
    stale: i64,
) -> Result<Vec<Value>> {
    if run["workflow"].is_null() {
        return Ok(vec![]);
    }
    let start = |item: &Value| -> Result<Option<i64>> {
        if let Some(ms) = item["startedAtMs"].as_i64() {
            return Ok(Some(ms));
        }
        let summary = project_run(conn, item, crate::now_ms(), stale, true)?;
        let row = &summary["run"];
        Ok(row["startedAt"]
            .as_f64()
            .map(|s| (s * 1000.).round() as i64)
            .or_else(|| row["github"]["createdAt"].as_i64()))
    };
    let now = start(run)?;
    let mut recent = Vec::new();
    for mut other in crate::store::list_runs(conn)? {
        if !allowed(&other, repos)
            || other["id"] == run["id"]
            || other["workflow"] != run["workflow"]
        {
            continue;
        }
        if run["repositoryId"] != other["repositoryId"]
            || (run["repositoryId"].is_null() && run["repository"] != other["repository"])
        {
            continue;
        }
        let time = start(&other)?;
        let earlier = if run["runId"] == other["runId"] {
            other["runAttempt"].as_u64() < run["runAttempt"].as_u64()
        } else {
            time.is_some() && time < now
        };
        if earlier {
            other["startedAtMs"] = json!(time);
            recent.push(other);
        }
    }
    recent
        .sort_by_key(|r| std::cmp::Reverse((r["startedAtMs"].as_i64(), r["runAttempt"].as_i64())));
    Ok(recent)
}

fn summary(run: &Value, view: &View) -> Value {
    json!({"id":run["id"],"repository":run["repository"],"workflow":run["workflow"],"githubRunId":run["runId"],
        "runAttempt":run["runAttempt"],"startedAt":run["startedAtMs"].as_f64().map(|v|v/1000.).or_else(||view.source.started.as_f64()),
        "branch":run["branch"],"commitSha":first(&[&run["headSha"],&run["sha"]]),"title":run["title"]})
}

pub async fn query(
    app: &App,
    id: &str,
    query: &Query,
    repos: Option<&HashSet<String>>,
) -> ApiResult<Value> {
    let _slot = tokio::select! { slot=app.views.acquire()=>slot?, _=app.shutdown.cancelled()=>return Err(ApiError::new(503,"Stopping")) };
    let id = id.to_owned();
    let repos = repos.cloned();
    let list_only = query.contains_key("packages");
    let baseline = query.get("baseline").cloned();
    let need_recent = !list_only
        && (baseline.is_some() || (!query.contains_key("impact") && !query.contains_key("graph")));
    let stale = app.stale_after_ms;
    let (run, recent, selected) = app
        .db
        .read(move |conn| {
            let run = crate::store::run(conn, &id)?.filter(|run| allowed(run, repos.as_ref()));
            let mut recent = Vec::new();
            let mut selected = None;
            if need_recent && let Some(run) = &run {
                recent = previous_runs(conn, run, repos.as_ref(), stale)?;
                if let Some(key) = baseline
                    && let Some(other) = crate::store::run(conn, &key)?
                {
                    selected = recent.iter().find(|r| r["id"] == other["id"]).cloned();
                }
            }
            Ok((run, recent, selected))
        })
        .await?;
    let run = run.ok_or_else(|| ApiError::new(404, "Run not found"))?;
    if list_only {
        let view = index::lookup(app, &run, None).await?;
        let query = query.clone();
        return tokio::task::spawn_blocking(move || list(&view, &query))
            .await
            .map_err(anyhow::Error::from)?;
    }
    let path = query
        .get("graph")
        .filter(|p| !p.is_empty())
        .or_else(|| query.get("package"))
        .map(String::as_str)
        .unwrap_or_default();
    if !query.contains_key("impact") && (path.is_empty() || path.encode_utf16().count() > 2048) {
        return Err(ApiError::new(400, "Invalid package path"));
    }
    if query.contains_key("baseline") && selected.is_none() {
        return Err(ApiError::new(404, "Run not found"));
    }
    let mut view = index::lookup(app, &run, None).await?;
    if query.contains_key("impact") || query.contains_key("graph") {
        let baseline = if let Some(other) = &selected {
            Some(index::lookup(app, other, None).await?)
        } else {
            None
        };
        if query.contains_key("impact") {
            let query = query.clone();
            return tokio::task::spawn_blocking(move || {
                impact::impact(&view, baseline.as_ref(), &query)
            })
            .await
            .map_err(anyhow::Error::from)?;
        }
        return graph::graph(app, &view, baseline.as_ref(), path, query).await;
    }
    let current = view.get(path);
    let item = if let Some(item) = &current {
        detail(app, &mut view, item.clone()).await
    } else {
        Value::Null
    };
    let mut result = json!({"graphRevision":view.source.key,"baseline":null,"history":[],"historyTruncated":false,
        "pending":view.pending,"unavailable":view.unavailable});
    result["package"] = item;
    let Some(current) = current else {
        return Ok(result);
    };
    if run["workflow"].is_null() {
        return Ok(result);
    }
    result["historyTruncated"] = json!(recent.len() > 10);
    let mut entries = HashMap::new();
    let history = &recent[..recent.len().min(10)];
    for other in selected.iter().chain(
        history
            .iter()
            .filter(|o| selected.as_ref().is_none_or(|r| r["id"] != o["id"])),
    ) {
        if app.shutdown.is_cancelled() {
            return Err(ApiError::new(503, "Stopping"));
        }
        let need = selected
            .as_ref()
            .map(|r| r["id"] == other["id"])
            .unwrap_or(result["baseline"].is_null());
        let mut previous = index::lookup(app, other, (!need).then_some(path)).await?;
        if previous.partial
            && !array(&current["identities"]).is_empty()
            && !previous
                .get(path)
                .is_some_and(|p| same_identity(&p, &current))
        {
            previous = index::lookup(app, other, None).await?;
        }
        let (kind, matched) = previous.match_item(&current);
        let mut entry = json!({"run":summary(other,&previous),"match":kind,"pending":previous.pending,"unavailable":previous.unavailable});
        entry["package"] = matched.unwrap_or_default();
        if need && (selected.is_some() || !entry["package"].is_null()) {
            let mut baseline = entry.clone();
            baseline["graphRevision"] = json!(previous.source.key);
            if !entry["package"].is_null() {
                baseline["package"] = detail(app, &mut previous, entry["package"].clone()).await;
            }
            baseline["unavailable"] = json!(previous.unavailable);
            result["baseline"] = baseline;
        }
        entries.insert(s(&other["id"]).to_owned(), entry);
        if previous.pending {
            result["pending"] = json!(true);
        }
        if previous.unavailable {
            result["unavailable"] = json!(true);
        }
    }
    result["history"] = Value::Array(
        history
            .iter()
            .filter_map(|o| entries.remove(s(&o["id"])))
            .collect(),
    );
    Ok(result)
}
