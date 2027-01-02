use super::*;
use std::collections::BTreeSet;

const PAGE: usize = 24;
const PATH_LIMIT: usize = 64;
const COMPARE_LIMIT: usize = 24;
const NODE_LIMIT: usize = 96;
const EDGE_LIMIT: usize = 4096;

fn node(catalog: &Catalog, path: &str) -> Value {
    let row = catalog.get(path);
    let mut item = json!({"drvPath":path,"indexed":row.is_some()});
    if let Some(row) = row {
        if let Some(name) = &row.name {
            item["name"] = json!(name);
        }
        if let Some(system) = &row.system {
            item["system"] = json!(system);
        }
    }
    item
}

struct Explore<'a> {
    start: usize,
    end: usize,
    consumers: bool,
    query: &'a str,
    offset: usize,
}

async fn explore(app: &App, view: &View, filter: Explore<'_>) -> Value {
    let Explore {
        start,
        end,
        consumers,
        query,
        offset,
    } = filter;
    let catalog = &view.catalog;
    let rows = &catalog.rows;
    // Transpose the index once for a forward traversal. No remote reads are
    // required until we reach unindexed terminal inputs.
    let mut inputs = Vec::new();
    if !consumers {
        inputs.resize_with(rows.len(), Vec::new);
        for (i, row) in rows.iter().enumerate() {
            for &parent in &row.reverse {
                inputs[parent].push(i);
            }
        }
    }
    let edges = |i: usize| {
        if consumers {
            &rows[i].reverse
        } else {
            &inputs[i]
        }
    };
    let mut from = vec![usize::MAX; rows.len()];
    let mut hops = vec![0usize; rows.len()];
    from[start] = start;
    let mut queue = vec![start];
    let mut roots = 0;
    let mut missing = 0;
    let mut head = 0;
    while head < queue.len() {
        let i = queue[head];
        head += 1;
        if i != start && !rows[i].attributes.is_empty() {
            roots += 1;
        }
        if !consumers {
            missing += rows[i].input_count.saturating_sub(edges(i).len());
        }
        for &j in edges(i) {
            if from[j] != usize::MAX {
                continue;
            }
            from[j] = i;
            hops[j] = hops[i] + 1;
            queue.push(j);
        }
    }
    if from[end] == usize::MAX {
        return json!({"disconnected":true});
    }
    let mut path = Vec::new();
    let mut skipped = 0;
    let mut i = end;
    while i != start {
        if path.len() < PATH_LIMIT - 1 {
            path.push(node(catalog, &rows[i].drv_path));
        } else {
            skipped += 1;
        }
        i = from[i];
    }
    path.push(node(catalog, &rows[start].drv_path));
    path.reverse();
    let mut candidates = Vec::new();
    let mut add = |path: &str, distance: usize| {
        let row = catalog.get(path);
        let name = row.and_then(|r| r.name.as_deref()).unwrap_or(path);
        let matches = |v: &str| v.to_lowercase().contains(query);
        if !query.is_empty()
            && !matches(path)
            && !matches(name)
            && !row.is_some_and(|r| {
                r.attributes.iter().any(|a| matches(a))
                    || r.identities.iter().any(|id| matches(&id.set))
            })
        {
            return;
        }
        candidates.push((distance, name.to_owned(), path.to_owned()));
    };
    for &i in if query.is_empty() { edges(end) } else { &queue } {
        if i != start || query.is_empty() {
            add(&rows[i].drv_path, hops[i]);
        }
    }
    let mut unavailable = false;
    if !consumers && rows[end].input_count > edges(end).len() {
        match index::definition(app, view, &rows[end]).await {
            Ok(Some(def)) if def["dependencies"].is_array() => {
                for path in strings(&def["dependencies"]).collect::<IndexSet<_>>() {
                    if !catalog.by_path.contains_key(path) {
                        add(path, hops[end] + 1);
                    }
                }
            }
            _ => unavailable = true,
        }
    }
    // The dashboard paginates in localeCompare order. Use Unicode collation
    // for punctuation, accents and case, with the path as the stable tie-breaker.
    let collator = icu_collator::Collator::try_new(Default::default(), Default::default())
        .expect("built-in root collation");
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| collator.compare(&a.1, &b.1))
            .then_with(|| collator.compare(&a.2, &b.2))
    });
    let matched = candidates.len();
    let items: Vec<_> = candidates
        .into_iter()
        .skip(offset)
        .take(PAGE)
        .map(|(distance, _, path)| {
            let mut item = node(catalog, &path);
            item["distance"] = json!(distance);
            item
        })
        .collect();
    json!({"path":path,"skipped":skipped,"hops":hops[end],"reachable":queue.len()-1,"roots":roots,
        "missingEdges":missing,"matched":matched,"offset":offset,"limit":PAGE,"items":items,"unavailable":unavailable})
}

type Outputs<'a> = Option<BTreeSet<&'a str>>;

fn inputs(def: &Value) -> IndexMap<&str, Outputs<'_>> {
    let mut entries = IndexMap::new();
    for (i, path) in strings(&def["dependencies"]).enumerate() {
        let outputs = &def["inputOutputs"][i]["outputs"];
        let entry = entries.entry(path).or_insert_with(|| Some(BTreeSet::new()));
        if !outputs.is_array() {
            *entry = None;
        } else if let Some(names) = entry {
            names.extend(strings(outputs));
        }
    }
    entries
}

struct Pair<'a> {
    id: usize,
    before: &'a Row,
    after: &'a Row,
}

struct Trace<'a> {
    old: &'a View,
    new: &'a View,
    nodes: Vec<Value>,
    queue: Vec<Pair<'a>>,
    seen: HashSet<&'a str>,
    shared: usize,
    unknown: usize,
    truncated: bool,
}

impl Trace<'_> {
    fn append(
        &mut self,
        parent: Option<usize>,
        left: Option<&str>,
        right: Option<&str>,
        kind: &str,
        via: Option<&str>,
        outputs: (Outputs<'_>, Outputs<'_>),
    ) {
        if self.nodes.len() >= NODE_LIMIT {
            self.truncated = true;
            return;
        }
        let mut item = json!({"parent":parent,"kind":kind,"via":via,"before":left.map(|p|node(&self.old.catalog,p)),
            "after":right.map(|p|node(&self.new.catalog,p))});
        if let Some(old) = outputs.0 {
            item["oldOutputs"] = json!(old);
        } else if left.is_none() {
            item["oldOutputs"] = Value::Null;
        }
        if let Some(new) = outputs.1 {
            item["outputs"] = json!(new);
        }
        if kind == "changed" {
            match (
                left.and_then(|p| self.old.catalog.get(p)),
                right.and_then(|p| self.new.catalog.get(p)),
            ) {
                (Some(_), Some(after)) if self.seen.contains(after.drv_path.as_str()) => {
                    self.shared += 1;
                    item["kind"] = json!("shared");
                }
                (Some(_), Some(_)) if self.queue.len() >= COMPARE_LIMIT => {
                    self.truncated = true;
                    item["kind"] = json!("limit");
                }
                (Some(before), Some(after)) => {
                    self.seen.insert(&after.drv_path);
                    self.queue.push(Pair {
                        id: self.nodes.len(),
                        before,
                        after,
                    });
                }
                _ => item["kind"] = json!("missing"),
            }
        }
        self.nodes.push(item);
    }

    fn compare(&mut self, id: usize, before: &Value, after: &Value) {
        let mut older = inputs(before);
        let mut newer = inputs(after);
        let mut changed = false;
        // Exact paths always take precedence over heuristic pairing. Missing
        // selectors are unknown rather than evidence of a selector change.
        newer.retain(|&path, outputs| {
            let Some(old) = older.shift_remove(path) else {
                return true;
            };
            if outputs.is_none() || old.is_none() {
                self.unknown += 1;
            } else if old != *outputs {
                self.append(
                    Some(id),
                    Some(path),
                    Some(path),
                    "outputs",
                    Some("path"),
                    (old, outputs.take()),
                );
                changed = true;
            }
            false
        });
        if !changed && older.is_empty() && newer.is_empty() {
            self.nodes[id]["kind"] = json!("local");
            return;
        }
        for (path, outputs) in newer {
            if self.nodes.len() >= NODE_LIMIT {
                self.truncated = true;
                break;
            }
            let prior = self
                .new
                .catalog
                .get(path)
                .and_then(|_| self.new.get(path))
                .map(|item| self.old.match_item(&item));
            let old_path = prior
                .as_ref()
                .and_then(|(_, old)| old.as_ref()?.get("drvPath")?.as_str());
            let reciprocal = old_path
                .filter(|&p| older.contains_key(p) && self.old.catalog.get(p).is_some())
                .and_then(|p| self.old.get(p))
                .map(|item| self.new.match_item(&item));
            if let Some(p) = old_path
                && reciprocal
                    .as_ref()
                    .is_some_and(|(_, item)| item.as_ref().is_some_and(|v| v["drvPath"] == path))
            {
                self.append(
                    Some(id),
                    Some(p),
                    Some(path),
                    "changed",
                    prior.as_ref().map(|(via, _)| *via),
                    (older.shift_remove(p).flatten(), outputs),
                );
            } else {
                let ambiguous = matches!(prior, Some(("ambiguous", _)))
                    || matches!(reciprocal, Some(("ambiguous", _)));
                self.append(
                    Some(id),
                    None,
                    Some(path),
                    "added",
                    ambiguous.then_some("ambiguous"),
                    (None, outputs),
                );
            }
        }
        for (path, outputs) in older {
            self.append(Some(id), Some(path), None, "removed", None, (outputs, None));
        }
    }
}

async fn trace(app: &App, view: &View, baseline: Option<&View>, path: &str) -> Value {
    let Some(old) = baseline else {
        return json!({"reason":"noBaseline"});
    };
    let (via, previous) = old.match_item(&view.get(path).unwrap());
    let Some(previous) = previous else {
        return json!({"reason":via});
    };
    if previous["drvPath"] == path {
        return json!({"reason":"same"});
    }
    let mut trace = Trace {
        old,
        new: view,
        nodes: Vec::new(),
        queue: Vec::new(),
        seen: HashSet::new(),
        unknown: 0,
        shared: 0,
        truncated: false,
    };
    trace.append(
        None,
        previous["drvPath"].as_str(),
        Some(path),
        "changed",
        Some(via),
        (None, None),
    );
    let mut head = 0;
    let mut edges = 0;
    let mut compared = 0;
    let mut unavailable = false;
    while head < trace.queue.len() {
        if edges >= EDGE_LIMIT || trace.nodes.len() >= NODE_LIMIT {
            trace.truncated = true;
            for pair in &trace.queue[head..] {
                trace.nodes[pair.id]["kind"] = json!("limit");
            }
            break;
        }
        let pair = &trace.queue[head];
        let id = pair.id;
        head += 1;
        let (left, right) = tokio::join!(
            index::definition(app, old, pair.before),
            index::definition(app, view, pair.after)
        );
        unavailable |= left.is_err() || right.is_err();
        match (left, right) {
            (Ok(Some(before)), Ok(Some(after)))
                if before["dependencies"].is_array() && after["dependencies"].is_array() =>
            {
                edges += array(&before["dependencies"]).len() + array(&after["dependencies"]).len();
                if edges > EDGE_LIMIT {
                    trace.nodes[id]["kind"] = json!("limit");
                    trace.truncated = true;
                } else {
                    compared += 1;
                    trace.compare(id, &before, &after);
                }
            }
            _ => trace.nodes[id]["kind"] = json!("missing"),
        }
    }
    json!({"nodes":trace.nodes,"compared":compared,"shared":trace.shared,"unknownSelectors":trace.unknown,
        "unavailable":unavailable,"truncated":trace.truncated})
}

pub(super) async fn graph(
    app: &App,
    view: &View,
    baseline: Option<&View>,
    path: &str,
    query: &Query,
) -> ApiResult<Value> {
    let direction = parameter(query, "direction");
    let target = parameter(query, "target");
    let q = parameter(query, "q").trim().to_lowercase();
    let offset = page_number(
        query,
        "offset",
        0,
        0,
        9_007_199_254_740_991,
        "Invalid graph query",
    )?;
    if !matches!(direction, "" | "inputs" | "consumers" | "changes")
        || target.encode_utf16().count() > 2048
        || q.encode_utf16().count() > 2048
    {
        return Err(ApiError::new(400, "Invalid graph query"));
    }
    if view.pending || baseline.is_some_and(|v| v.pending) {
        return Ok(json!({"pending":true}));
    }
    if view.unavailable || baseline.is_some_and(|v| v.unavailable) {
        return Ok(json!({"unavailable":true}));
    }
    let Some(&start) = view.catalog.by_path.get(path) else {
        return Ok(json!({"missing":true}));
    };
    if direction == "changes" {
        return Ok(trace(app, view, baseline, path).await);
    }
    let end = if !target.is_empty() && q.is_empty() {
        let Some(&end) = view.catalog.by_path.get(target) else {
            return Ok(json!({"disconnected":true}));
        };
        end
    } else {
        start
    };
    Ok(explore(
        app,
        view,
        Explore {
            start,
            end,
            consumers: direction == "consumers",
            query: &q,
            offset,
        },
    )
    .await)
}
