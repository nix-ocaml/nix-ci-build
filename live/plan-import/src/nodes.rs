// Keep only the joins needed to project one graph node into the reporter's
// derivation schema. No environment, flake URL or other arbitrary fields flow
// from a manifest into a stored definition.
use crate::manifest::index;
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

const MAX_ITEMS: usize = 4096;

pub struct Definition {
    pub value: Value,
    pub size: usize,
    pub cache: String,
}

struct Alias {
    set: String,
    attr: String,
    outputs: Option<Rc<Vec<String>>>,
}

#[derive(Default)]
struct Selection {
    outputs: Option<HashSet<String>>,
    aliases: Vec<Alias>,
}

pub struct Nodes {
    selections: HashMap<String, Selection>,
    cached: Option<HashSet<String>>,
    hits: usize,
    total: usize,
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn check(s: &str, max: usize) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.encode_utf16().count() <= max
            && !s.bytes().any(|b| matches!(b, 0..=8 | 11..=12 | 14..=31)),
        "invalid derivation text"
    );
    Ok(s)
}

// The reporter clips display text at 1024 JavaScript code units. Never
// silently split a surrogate pair or truncate identity keys.
fn clip(s: &str) -> Result<&str> {
    if s.len() <= 1024 {
        return check(s, 1024);
    }
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units == 1024 {
            return check(&s[..i], 1024);
        }
        units += c.len_utf16();
    }
    check(s, 1024)
}

fn strings<'a>(values: impl Iterator<Item = &'a Value>) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for s in values.filter_map(Value::as_str) {
        ensure!(result.len() < MAX_ITEMS, "too many derivation strings");
        result.push(clip(s)?.to_owned());
    }
    Ok(result)
}

// Object.keys and Object.values both enumerate array-index keys first.
fn entries(value: &Value) -> Result<Vec<(&str, &Value)>> {
    let Some(obj) = value.as_object() else {
        return Ok(Vec::new());
    };
    ensure!(obj.len() <= MAX_ITEMS, "too many derivation entries");
    let mut pairs: Vec<_> = obj.iter().map(|(k, v)| (k.as_str(), v)).collect();
    pairs.sort_by_key(|(key, _)| index(key));
    Ok(pairs)
}

impl Nodes {
    pub fn new(metadata: &Map<String, Value>) -> Result<Self> {
        let mut selections: HashMap<String, Selection> = HashMap::new();
        let mut total = 0;
        let mut requests = HashMap::new();
        let plan = metadata.get("plan").context("missing plan")?;
        for request in array(&plan["requests"]) {
            let mut paths = HashMap::new();
            for root in array(&request["roots"]) {
                let path = root["drvPath"].as_str().context("invalid requested root")?;
                let selection = selections.entry(path.to_owned()).or_default();
                let outputs = selection.outputs.get_or_insert_with(|| {
                    total += 1;
                    HashSet::new()
                });
                let names = array(&root["outputs"]);
                outputs.extend(names.iter().filter_map(Value::as_str).map(str::to_owned));
                if root["outputs"].is_array() {
                    paths.insert(path, Rc::new(strings(names.iter())?));
                }
            }
            if let Some(id) = request["id"].as_str() {
                requests.insert(id, paths);
            }
        }
        if let Some(attributes) = metadata.get("attributes") {
            for alias in array(attributes) {
                let (Some(path), Some(attr)) = (alias["drvPath"].as_str(), alias["attr"].as_str())
                else {
                    continue;
                };
                let set = alias["set"].as_str().unwrap_or("");
                if path.is_empty() || (attr.is_empty() && set.is_empty()) {
                    continue;
                }
                let selected = selections.entry(path.to_owned()).or_default();
                ensure!(
                    selected.aliases.len() < MAX_ITEMS,
                    "too many derivation aliases"
                );
                selected.aliases.push(Alias {
                    set: set.to_owned(),
                    attr: attr.to_owned(),
                    outputs: requests.get(set).and_then(|roots| roots.get(path)).cloned(),
                });
            }
        }
        let cached = metadata
            .get("cachedPaths")
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        Ok(Self {
            selections,
            cached,
            hits: 0,
            total,
        })
    }

    pub fn summary(&self) -> (usize, usize) {
        (self.hits, self.total)
    }

    // Count a shared derivation once, using the union of selected output
    // names. The cache mask is in output order and distinguishes unselected
    // paths from cache misses. A missing name leaves the mask unknown.
    fn root_cache(
        &mut self,
        requested: Option<HashSet<String>>,
        raw: &Value,
        outputs: &[String],
    ) -> String {
        let (Some(requested), Some(cached)) = (requested, &self.cached) else {
            return String::new();
        };
        let paths = requested
            .iter()
            .map(|name| {
                if raw.is_array() {
                    raw.get(index(name) as usize)?.as_str()
                } else {
                    raw.get(name)?.as_str()
                }
            })
            .collect::<Option<HashSet<_>>>();
        let Some(paths) = paths.filter(|p| !p.is_empty()) else {
            return String::new();
        };
        if paths.iter().all(|p| cached.contains(*p)) {
            self.hits += 1;
        }
        let mut mask = String::with_capacity(outputs.len());
        let mut observed = HashSet::new();
        for path in outputs {
            if paths.contains(path.as_str()) {
                observed.insert(path);
                mask.push(if cached.contains(path) { '1' } else { '0' });
            } else {
                mask.push('-');
            }
        }
        if observed.len() == paths.len() {
            mask
        } else {
            String::new()
        }
    }

    pub fn add(&mut self, path: &str, node: Value) -> Result<Definition> {
        ensure!(node.is_object(), "invalid derivation");
        let selection = self.selections.remove(path).unwrap_or_default();
        let raw = &node["outputs"];
        let (outputs, names) = if raw.is_object() {
            let pairs = entries(raw)?;
            let names = pairs
                .iter()
                .map(|(k, _)| check(k, 2048))
                .collect::<Result<Vec<_>>>()?;
            let outputs = strings(pairs.into_iter().map(|(_, v)| v))?;
            ensure!(outputs.len() == names.len(), "invalid named output");
            (outputs, names)
        } else {
            (strings(array(raw).iter())?, Vec::new())
        };
        let cache = self.root_cache(selection.outputs, raw, &outputs);
        let (dependencies, selections) = inputs(&node)?;
        let (attributes, identities) = aliases(selection.aliases, &node["attrs"])?;

        let mut value = json!({"drvPath": clip(path)?});
        if let Some(name) = node["name"].as_str().filter(|s| !s.is_empty()) {
            value["name"] = clip(name)?.into();
        }
        value["outputs"] = outputs.into();
        value["dependencies"] = json!(dependencies);
        value["attributes"] = attributes.into();
        if let Some(system) = node["system"].as_str().filter(|s| !s.is_empty()) {
            value["system"] = check(system, 128)?.into();
        }
        if !identities.is_empty() {
            value["identities"] = identities.into();
        }
        if !names.is_empty() {
            value["outputNames"] = json!(names);
        }
        if !selections.is_empty() {
            value["inputOutputs"] = selections.into();
        }
        // Chunk boundaries are determined before storage drops the empty
        // outputNames array generated from an empty output map.
        let mut size = serde_json::to_vec(&value)?.len();
        if raw.as_object().is_some_and(Map::is_empty) {
            size += r#","outputNames":[]"#.len();
        }
        ensure!(size <= 1024 * 1024, "oversized derivation");
        Ok(Definition { value, size, cache })
    }
}

fn inputs(node: &Value) -> Result<(Vec<&str>, Vec<Value>)> {
    let mut dependencies = Vec::new();
    let mut selected = Vec::new();
    if let Some(inputs) = node["inputs"].as_array() {
        for input in inputs {
            if let Some(path) = input["drvPath"].as_str().filter(|s| !s.is_empty()) {
                ensure!(dependencies.len() < MAX_ITEMS, "too many dependencies");
                dependencies.push(clip(path)?);
                selected.push(&input["outputs"]);
            }
        }
    } else {
        for (path, names) in entries(&node["inputDrvs"])? {
            dependencies.push(check(path, 2048)?);
            selected.push(names);
        }
    }
    let mut input_outputs = Vec::new();
    if !selected.is_empty() && selected.iter().all(|v| v.is_array()) {
        for names in selected {
            input_outputs.push(json!({"outputs": strings(array(names).iter())?}));
        }
    }

    Ok((dependencies, input_outputs))
}

fn aliases(aliases: Vec<Alias>, attrs: &Value) -> Result<(Vec<String>, Vec<Value>)> {
    let mut attributes = Vec::new();
    let mut identities = Vec::new();
    let mut bytes = 0;
    for alias in aliases {
        let Alias { set, attr, outputs } = alias;
        attributes.push(clip(if attr.is_empty() { &set } else { &attr })?.to_owned());
        if set.is_empty() || set.encode_utf16().count() > 1024 || attr.encode_utf16().count() > 1024
        {
            continue;
        }
        let mut identity = json!({"set": check(&set, 1024)?, "attr":attr});
        if let Some(outputs) = outputs {
            identity["outputs"] = json!(&*outputs);
        }
        // Many aliases can reference the same selection. Bound expanded
        // output before constructing the rest of this definition.
        bytes += serde_json::to_vec(&identity)?.len();
        ensure!(bytes <= 1024 * 1024, "oversized identities");
        identities.push(identity);
    }
    if attributes.is_empty() {
        attributes = strings(array(attrs).iter())?;
    }
    Ok((attributes, identities))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(metadata: Value) -> Nodes {
        Nodes::new(metadata.as_object().unwrap()).unwrap()
    }

    #[test]
    fn counts_each_root_once_and_preserves_each_alias_output_selection() -> Result<()> {
        let mut nodes = nodes(json!({
            "plan":{"requests":[
                {"id":"a","roots":[{"drvPath":"x","outputs":["out"]},{"drvPath":"y","outputs":["out"]}]},
                {"id":"b","roots":[{"drvPath":"x","outputs":["dev"]},{"drvPath":"z","outputs":["other"]}]}
            ]},
            "attributes":[
                {"set":"a","drvPath":"x","attr":"","flake":"private"},
                {"set":"b","drvPath":"x","attr":"alias"}
            ],
            "cachedPaths":["out-path","doc-path"]
        }));
        let x = nodes.add("x",json!({"outputs":{"dev":"dev-path","doc":"doc-path","out":"out-path"},"env":{"secret":"private"}}))?;
        assert_eq!(x.cache, "0-1");
        assert_eq!(
            x.value,
            json!({
                "drvPath":"x","outputs":["dev-path","doc-path","out-path"],"dependencies":[],
                "attributes":["a","alias"], "outputNames":["dev","doc","out"],
                "identities":[{"set":"a","attr":"","outputs":["out"]},{"set":"b","attr":"alias","outputs":["dev"]}]
            })
        );
        assert_eq!(
            nodes.add("y", json!({"outputs":{"out":"out-path"}}))?.cache,
            "1"
        );
        assert_eq!(
            nodes.add("z", json!({"outputs":{"out":"out-path"}}))?.cache,
            ""
        );
        assert_eq!(nodes.summary(), (1, 3));
        Ok(())
    }

    #[test]
    fn preserves_js_order_input_pairing_and_chunk_lengths() -> Result<()> {
        let mut nodes = nodes(json!({"plan":{}}));
        let x = nodes.add(
            "x",
            json!({
                "outputs":{"out":"a","10":"b","3":"c"},
                "inputDrvs":{"z":["doc","out"],"5":["dev"]},
            }),
        )?;
        assert_eq!(x.value["outputNames"], json!(["3", "10", "out"]));
        assert_eq!(x.value["outputs"], json!(["c", "b", "a"]));
        assert_eq!(x.value["dependencies"], json!(["5", "z"]));
        assert_eq!(
            x.value["inputOutputs"],
            json!([{"outputs":["dev"]},{"outputs":["doc","out"]}])
        );
        let mut empty = nodes.add(
            "empty",
            json!({"outputs":{},"attrs":["café"],"inputs":[{"drvPath":"z"}]}),
        )?;
        assert!(empty.value.get("outputNames").is_none());
        assert!(empty.value.get("inputOutputs").is_none());
        empty.value["outputNames"] = json!([]);
        assert_eq!(empty.size, serde_json::to_vec(&empty.value)?.len());
        Ok(())
    }

    #[test]
    fn clips_display_names_and_enforces_store_limits() -> Result<()> {
        let mut nodes = nodes(json!({"plan":{}}));
        let x = nodes.add("x", json!({"name":"🦀".repeat(513)}))?;
        assert_eq!(x.value["name"], "🦀".repeat(512));
        assert!(nodes.add("y", json!({"system":"x".repeat(129)})).is_err());
        assert!(nodes.add("z", json!({"attrs":["bad\u{0}"]})).is_err());
        assert!(
            nodes
                .add("w", json!({"outputs":vec!["x";MAX_ITEMS+1]}))
                .is_err()
        );
        Ok(())
    }
}
