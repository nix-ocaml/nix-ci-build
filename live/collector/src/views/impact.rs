//! Compare requested roots by package set and attribute. Display names and
//! ordering may change across runs and are not evidence of identity.
use super::*;

const KINDS: [&str; 4] = ["changed", "added", "removed", "unchanged"];
const CACHE: [&str; 3] = ["uncached", "unknown", "cached"];

type Key<'a> = (&'a str, &'a str);
type Requests<'a> = HashMap<Key<'a>, (usize, &'a Identity)>;

fn same_outputs(a: &Identity, b: &Identity) -> bool {
    let a = a.outputs.as_deref().unwrap_or_default();
    let b = b.outputs.as_deref().unwrap_or_default();
    a == b || a.iter().collect::<HashSet<_>>() == b.iter().collect::<HashSet<_>>()
}

fn selectors(before: &Identity, after: &Identity) -> String {
    let old: IndexSet<_> = before.outputs.iter().flatten().collect();
    let new: IndexSet<_> = after.outputs.iter().flatten().collect();
    let changes = old
        .difference(&new)
        .map(|v| format!("−{v}"))
        .chain(new.difference(&old).map(|v| format!("+{v}")))
        .collect::<Vec<_>>()
        .join(" ");
    if changes.encode_utf16().count() <= 128 {
        return changes;
    }
    let mut prefix = String::new();
    for c in changes.chars() {
        if prefix.encode_utf16().count() + c.len_utf16() > 127 {
            break;
        }
        prefix.push(c);
    }
    prefix.push('…');
    prefix
}

fn requests(catalog: &Catalog) -> Option<Requests<'_>> {
    let mut entries = Requests::new();
    for (i, row) in catalog.rows.iter().enumerate() {
        if row.attributes.is_empty() {
            continue;
        }
        if row.identities.len() != row.attributes.len() {
            return None;
        }
        for (id, attr) in row.identities.iter().zip(&row.attributes) {
            if id.set.is_empty()
                || attr
                    != if id.attr.is_empty() {
                        &id.set
                    } else {
                        &id.attr
                    }
            {
                return None;
            }
            if let Some((j, prev)) = entries.insert((&id.set, &id.attr), (i, id))
                && (i != j || !same_outputs(id, prev))
            {
                return None;
            }
            if entries.len() > 131_072 {
                return None;
            }
        }
    }
    Some(entries)
}

// A multi-source traversal counts each downstream changed root once, even
// for diamond dependencies or when a path contains intermediate non-roots.
fn downstream(rows: &[Row], changed: &HashSet<usize>) -> usize {
    let mut queue: Vec<_> = changed.iter().copied().collect();
    let mut seen = changed.clone();
    let mut linked = HashSet::new();
    while let Some(i) = queue.pop() {
        for &parent in &rows[i].reverse {
            if changed.contains(&parent) {
                linked.insert(parent);
            }
            if seen.insert(parent) {
                queue.push(parent);
            }
        }
    }
    linked.len()
}

pub(super) fn impact(view: &View, baseline: Option<&View>, query: &Query) -> ApiResult<Value> {
    let error = "Invalid impact query";
    let status = query
        .get("status")
        .map(String::as_str)
        .unwrap_or("affected");
    let cache = parameter(query, "cache");
    let q = parameter(query, "q").trim().to_lowercase();
    let limit = page_number(query, "limit", 40, 1, 100, error)?;
    let offset = page_number(query, "offset", 0, 0, 9_007_199_254_740_991, error)?;
    let brief = query.contains_key("brief");
    if (!KINDS.contains(&status) && !matches!(status, "all" | "affected"))
        || (!cache.is_empty() && !CACHE.contains(&cache))
        || q.encode_utf16().count() > 2048
    {
        return Err(ApiError::new(400, error));
    }
    let mut incomplete = json!({"complete":false,"pending":false,"unavailable":false,"items":[]});
    let Some(baseline) = baseline else {
        incomplete["warning"] = json!("Choose an earlier run to compare plans.");
        return Ok(incomplete);
    };
    if view.pending || baseline.pending || view.unavailable || baseline.unavailable {
        incomplete["pending"] = json!(view.pending || baseline.pending);
        incomplete["unavailable"] = json!(view.unavailable || baseline.unavailable);
        return Ok(incomplete);
    }
    if [view, baseline]
        .iter()
        .any(|v| v.source.plan["total"] != v.catalog.roots)
    {
        incomplete["warning"] = json!(
            "Impact needs both complete plans. One or both runs are missing requested roots."
        );
        return Ok(incomplete);
    }
    let (Some(before), Some(after)) = (requests(&baseline.catalog), requests(&view.catalog)) else {
        let same = view
            .catalog
            .rows
            .iter()
            .filter(|row| {
                !row.attributes.is_empty()
                    && baseline
                        .catalog
                        .get(&row.drv_path)
                        .is_some_and(|r| !r.attributes.is_empty())
            })
            .count();
        incomplete["same"] = json!(same);
        incomplete["warning"] = json!(
            "One or both plans lack unique package set and attribute pairs. Only exact path overlap is known."
        );
        return Ok(incomplete);
    };
    let mut attrs = [0usize; 4];
    let mut sets = HashSet::new();
    let mut affected = HashSet::new();
    let mut changed = HashSet::new();
    let mut retained = HashSet::new();
    let mut surviving = HashSet::new();
    let mut unknown = 0;
    let mut items = Vec::new();
    for &key in after
        .keys()
        .chain(before.keys().filter(|id| !after.contains_key(*id)))
    {
        let (set, attr) = key;
        let old = before.get(&key).copied();
        let current = after.get(&key).copied();
        let left = old.map(|(i, _)| &baseline.catalog.rows[i]);
        let right = current.map(|(i, _)| &view.catalog.rows[i]);
        let kind = match (old, current) {
            (Some((a, previous)), Some((b, next))) => {
                surviving.insert(a);
                retained.insert(b);
                let same = baseline.catalog.rows[a].drv_path == view.catalog.rows[b].drv_path;
                let known = [previous, next]
                    .iter()
                    .all(|id| id.outputs.as_ref().is_some_and(|v| !v.is_empty()));
                if same && !known {
                    unknown += 1;
                }
                if same && (!known || same_outputs(previous, next)) {
                    3
                } else {
                    changed.insert(b);
                    0
                }
            }
            (None, Some(_)) => 1,
            _ => 2,
        };
        attrs[kind] += 1;
        sets.insert(set);
        if kind != 3 {
            affected.insert(set);
        }
        if brief
            || match status {
                "affected" => kind == 3,
                "all" => false,
                _ => status != KINDS[kind],
            }
        {
            continue;
        }
        let hit = right.map(|r| view.cache_state(r));
        if !cache.is_empty() && hit != Some(cache) {
            continue;
        }
        let prior = left.map(|r| r.drv_path.as_str());
        let next = right.map(|r| r.drv_path.as_str());
        if !q.is_empty()
            && ![Some(set), Some(attr), prior, next]
                .into_iter()
                .flatten()
                .any(|v| v.to_lowercase().contains(&q))
        {
            continue;
        }
        let consumers = right.or(left).unwrap().reverse.len();
        let rank = CACHE.iter().position(|&v| Some(v) == hit).unwrap_or(3);
        items.push((
            (kind, rank, std::cmp::Reverse(consumers), attr, set),
            prior,
            next,
            hit,
        ));
    }
    let mut hits = json!({"cached":0,"uncached":0,"unknown":0});
    let mut added = hits.clone();
    for (i, row) in view.catalog.rows.iter().enumerate() {
        if row.attributes.is_empty() {
            continue;
        }
        let counts = if changed.contains(&i) {
            &mut hits
        } else if !retained.contains(&i) {
            &mut added
        } else {
            continue;
        };
        let state = view.cache_state(row);
        counts[state] = json!(counts[state].as_u64().unwrap() + 1);
    }
    let total = view.catalog.roots;
    let summary = json!({"total":total,"changed":changed.len(),"unchanged":retained.len()-changed.len(),
        "added":total-retained.len(),"removed":baseline.catalog.roots-surviving.len(),"cached":hits["cached"],
        "uncached":hits["uncached"],"unknown":hits["unknown"],"addedCache":added,"sets":sets.len(),
        "affectedSets":affected.len(),"attributes":{"changed":attrs[0],"added":attrs[1],"removed":attrs[2],"unchanged":attrs[3]},
        "unknownSelections":unknown,"downstream":downstream(&view.catalog.rows,&changed)});
    items.sort_unstable_by_key(|i| i.0);
    let matched = items.len();
    let page:Vec<_>=items.into_iter().skip(offset).take(limit).map(|((kind,_,consumers,attr,set),left,right,hit)| {
        let mut item=json!({"set":set,"attr":attr,"status":KINDS[kind],"cache":hit,"before":left,"after":right,"consumers":consumers.0});
        if kind==0 && left==right {
            item["selectorChanges"]=json!(selectors(before[&(set,attr)].1,after[&(set,attr)].1));
        }
        item
    }).collect();
    Ok(
        json!({"complete":true,"pending":false,"unavailable":false,"summary":summary,"offset":offset,"limit":limit,"matched":matched,"items":page}),
    )
}

// Only numeric counters may reach the public check. Never interpolate names,
// attributes, store paths or other runner-controlled text into Markdown.
pub fn impact_check(report: &Value) -> Option<Value> {
    if report["complete"] != true {
        return None;
    }
    let s = &report["summary"];
    let changed = s["changed"].as_u64()?;
    let unknown = s["unknown"].as_u64()?;
    let uncached = s["uncached"].as_u64()?;
    let mut cache = format!("{uncached} uncached");
    if unknown > 0 {
        cache.push_str(&format!(", {unknown} unknown"));
    }
    let info = if changed > 0 {
        format!(" ({cache})")
    } else {
        String::new()
    };
    let title = format!(
        "{changed} changed{info} · {} added · {} removed · {} unchanged roots",
        s["added"].as_u64()?,
        s["removed"].as_u64()?,
        s["unchanged"].as_u64()?
    );
    let a = &s["addedCache"];
    let attrs = &s["attributes"];
    let mut lines = vec![
        format!(
            "**{} unique roots** in the current plan. Attribute changes span {} of {} package sets.",
            s["total"].as_u64()?,
            s["affectedSets"].as_u64()?,
            s["sets"].as_u64()?
        ),
        format!(
            "| Roots | Cached at planning | Uncached | Unknown |\n| --- | ---: | ---: | ---: |\n| Changed | {} | {uncached} | {unknown} |\n| Added | {} | {} | {} |",
            s["cached"].as_u64()?,
            a["cached"].as_u64()?,
            a["uncached"].as_u64()?,
            a["unknown"].as_u64()?
        ),
    ];
    if changed > 1 {
        lines.push(format!(
            "{} of {changed} changed roots depend on another changed root through recorded inputs.",
            s["downstream"].as_u64()?
        ));
    }
    lines.push(format!("Matching by package set and attribute found {} changed, {} added and {} removed mappings. Aliases count once per root in the totals above.",
        attrs["changed"].as_u64()?,attrs["added"].as_u64()?,attrs["removed"].as_u64()?));
    let missing = s["unknownSelections"].as_u64()?;
    if missing > 0 {
        lines.push(format!("Only derivation paths could be compared for {missing} mappings with missing output selections."));
    }
    Some(json!({"title":title,"summary":lines.join("\n\n")}))
}
