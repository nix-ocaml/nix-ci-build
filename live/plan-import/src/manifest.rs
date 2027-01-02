//! An execution plan usually puts the graph first, before the root requests
//! and attributes needed to interpret it. Spool just the graph to an anonymous
//! file. Replay in canonical key order for the shared plan ID, then in JS
//! enumeration order for the reporter-compatible dictionary.
use std::cmp::Ordering;
use std::fmt;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};

use anyhow::{Result, ensure};
use md5::{Digest, Md5};
use serde::de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserializer, Serialize, Serializer};
use serde_json::{Map, Number, Value, value::RawValue};

const MAX_INPUT: u64 = 96 << 20;
const MAX_NODES: usize = 65_536;
const MAX_NODE: usize = 1 << 20;

pub struct Manifest {
    pub id: String,
    pub metadata: Map<String, Value>,
    nodes: Vec<Node>,
    file: File,
}

struct Node {
    name: String,
    offset: u64,
    len: usize,
}

// Object.keys() puts canonical array indices first, then non-index keys
// in insertion order. 2^32 - 1 is not a valid array index.
pub fn index(key: &str) -> u32 {
    if key.starts_with('+') || (key.len() > 1 && key.starts_with('0')) {
        return u32::MAX;
    }
    key.parse().unwrap_or(u32::MAX)
}

fn key_order(a: &str, b: &str) -> Ordering {
    index(a).cmp(&index(b)).then_with(|| {
        if a.is_ascii() && b.is_ascii() {
            a.cmp(b)
        } else {
            a.encode_utf16().cmp(b.encode_utf16())
        }
    })
}

// Serialize borrowed values in the same order as JSON.stringify(canonical(x)).
// Sorting references avoids a second in-memory copy of every root and alias.
pub struct Canonical<'a>(pub &'a Value);

impl Serialize for Canonical<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Array(items) => s.collect_seq(items.iter().map(Canonical)),
            Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_unstable_by(|a, b| key_order(a.0, b.0));
                s.collect_map(entries.into_iter().map(|(k, v)| (k, Canonical(v))))
            }
            other => other.serialize(s),
        }
    }
}

pub struct JsNumbers;
impl serde_json::ser::Formatter for JsNumbers {
    fn write_f64<W: Write + ?Sized>(&mut self, w: &mut W, n: f64) -> std::io::Result<()> {
        w.write_all(ryu_js::Buffer::new().format(n).as_bytes())
    }
}

impl Manifest {
    fn shared_plan_id(&mut self) -> Result<String> {
        // The legacy identifier is part of the wire format (normalize.mjs).
        let mut hash = BufWriter::new(Md5::new());
        let mut keys: Vec<_> = self.metadata.keys().map(String::as_str).collect();
        keys.push("graph");
        keys.sort_unstable_by(|a, b| key_order(a, b));
        hash.write_all(b"{")?;
        for (i, key) in keys.into_iter().enumerate() {
            if i > 0 {
                hash.write_all(b",")?;
            }
            serde_json::to_writer(&mut hash, key)?;
            hash.write_all(b":")?;
            if key != "graph" {
                Canonical(&self.metadata[key]).serialize(
                    &mut serde_json::Serializer::with_formatter(&mut hash, JsNumbers),
                )?;
                continue;
            }
            let mut ordered: Vec<_> = self.nodes.iter().collect();
            ordered.sort_unstable_by(|a, b| key_order(&a.name, &b.name));
            ensure!(
                ordered.windows(2).all(|w| w[0].name != w[1].name),
                "duplicate graph key"
            );
            let mut reader = NodeReader::new(&mut self.file)?;
            hash.write_all(b"{")?;
            for (j, node) in ordered.into_iter().enumerate() {
                if j > 0 {
                    hash.write_all(b",")?;
                }
                serde_json::to_writer(&mut hash, &node.name)?;
                hash.write_all(b":")?;
                let value = reader.read(node)?;
                Canonical(&value).serialize(&mut serde_json::Serializer::with_formatter(
                    &mut hash, JsNumbers,
                ))?;
            }
            hash.write_all(b"}")?;
        }
        hash.write_all(b"}")?;
        let hash = hash.into_inner()?.finalize();
        Ok(format!("plan-{hash:x}"))
    }

    pub fn for_each_node(&mut self, mut f: impl FnMut(&str, Value) -> Result<()>) -> Result<()> {
        let mut reader = NodeReader::new(&mut self.file)?;
        for node in &self.nodes {
            f(&node.name, reader.read(node)?)?;
        }
        Ok(())
    }
}

struct NodeReader<'a> {
    file: BufReader<&'a mut File>,
    buffer: Vec<u8>,
    pos: u64,
}

impl<'a> NodeReader<'a> {
    fn new(file: &'a mut File) -> Result<Self> {
        file.rewind()?;
        Ok(Self {
            file: BufReader::with_capacity(64 << 10, file),
            buffer: Vec::new(),
            pos: 0,
        })
    }

    fn read(&mut self, node: &Node) -> Result<Value> {
        if self.pos != node.offset {
            self.file
                .seek_relative(node.offset as i64 - self.pos as i64)?;
        }
        self.buffer.resize(node.len, 0);
        self.file.read_exact(&mut self.buffer)?;
        self.pos = node.offset + node.len as u64;
        let mut de = serde_json::Deserializer::from_slice(&self.buffer);
        let value = Budget(8 << 20).deserialize(&mut de)?;
        ensure!(value.is_object(), "invalid graph node");
        Ok(value)
    }
}

pub fn parse(input: impl Read) -> Result<Manifest> {
    let mut input = input.take(MAX_INPUT + 1);
    let mut de =
        serde_json::Deserializer::from_reader(BufReader::with_capacity(64 << 10, &mut input));
    let mut manifest = de.deserialize_map(Plan)?;
    de.end()?;
    ensure!(input.limit() != 0, "plan exceeds size limit");
    manifest.id = manifest.shared_plan_id()?;
    Ok(manifest)
}

struct Plan;
impl<'de> Visitor<'de> for Plan {
    type Value = Manifest;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an execution plan")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Manifest, M::Error> {
        let mut metadata = Map::new();
        let mut graph = None;
        let mut budget = Budget(128 << 20);
        while let Some(k) = map.next_key::<String>()? {
            if k == "graph" {
                if graph.is_some() {
                    return Err(M::Error::custom("duplicate graph"));
                }
                graph = Some(map.next_value_seed(Graph)?);
            } else {
                budget.spend(k.len() + 32)?;
                if metadata.contains_key(&k) {
                    return Err(M::Error::custom("duplicate plan field"));
                }
                metadata.insert(k, map.next_value_seed(&mut budget)?);
            }
        }
        let (nodes, file) = graph.ok_or_else(|| M::Error::custom("missing graph"))?;
        Ok(Manifest {
            id: String::new(),
            metadata,
            nodes,
            file,
        })
    }
}

struct Graph;
impl<'de> DeserializeSeed<'de> for Graph {
    type Value = (Vec<Node>, File);
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}
impl<'de> Visitor<'de> for Graph {
    type Value = (Vec<Node>, File);
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a derivation graph")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut file =
            BufWriter::with_capacity(64 << 10, tempfile::tempfile().map_err(M::Error::custom)?);
        let mut nodes = Vec::new();
        let mut offset = 0;
        while let Some(name) = map.next_key::<String>()? {
            if nodes.len() >= MAX_NODES || name.len() > 2048 {
                return Err(M::Error::custom("graph exceeds limits"));
            }
            let raw: Box<RawValue> = map.next_value()?;
            let bytes = raw.get().as_bytes();
            if bytes.len() > MAX_NODE {
                return Err(M::Error::custom("graph node too large"));
            }
            file.write_all(bytes).map_err(M::Error::custom)?;
            nodes.push(Node {
                name,
                offset,
                len: bytes.len(),
            });
            offset += bytes.len() as u64;
        }
        nodes.sort_by_key(|n| index(&n.name));
        Ok((nodes, file.into_inner().map_err(M::Error::custom)?))
    }
}

// A byte limit alone permits millions of tiny nested maps. Charge each
// retained value and string and reject duplicate keys before normalization.
struct Budget(usize);

/// Apply the same retained-value limit to worker JSON as to plan metadata.
/// An archive's decompressed byte count alone does not bound the number of
/// entries serde_json can allocate.
pub fn bounded_json(input: impl Read, budget: usize) -> Result<Value> {
    let mut de = serde_json::Deserializer::from_reader(input);
    let value = (&mut Budget(budget)).deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}

impl Budget {
    fn spend<E: Error>(&mut self, cost: usize) -> Result<(), E> {
        self.0 = self
            .0
            .checked_sub(cost)
            .ok_or_else(|| E::custom("JSON exceeds memory budget"))?;
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for &mut Budget {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        self.spend(128)?;
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut Budget {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Value, M::Error> {
        let mut map = Map::new();
        while let Some(key) = input.next_key::<String>()? {
            self.spend(key.len() + 32)?;
            if map.contains_key(&key) {
                return Err(M::Error::custom("duplicate object key"));
            }
            map.insert(key, input.next_value_seed(&mut *self)?);
        }
        Ok(Value::Object(map))
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Value, S::Error> {
        let mut array = Vec::new();
        while let Some(entry) = seq.next_element_seed(&mut *self)? {
            array.push(entry);
        }
        Ok(Value::Array(array))
    }
    fn visit_str<E: Error>(self, value: &str) -> Result<Value, E> {
        self.spend(value.len())?;
        Ok(value.into())
    }
    fn visit_bool<E: Error>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_i64<E: Error>(self, value: i64) -> Result<Value, E> {
        if value.unsigned_abs() >= 1 << 53 {
            return self.visit_f64(value as f64);
        }
        Ok(value.into())
    }
    fn visit_u64<E: Error>(self, value: u64) -> Result<Value, E> {
        if value >= 1 << 53 {
            return self.visit_f64(value as f64);
        }
        Ok(value.into())
    }
    fn visit_f64<E: Error>(self, value: f64) -> Result<Value, E> {
        if value.fract() == 0.0 && value.abs() < (1u64 << 53) as f64 {
            return Ok((value as i64).into());
        }
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("invalid number"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spools_graph_and_replays_in_source_order() -> Result<()> {
        // Reference digest from live/normalize.mjs sharedPlanId().
        let input =
            br#"{"version":1,"graph":{"b":{"name":"x"},"a":{"name":"y"}},"plan":{"groups":[]}}"#;
        let mut plan = parse(&input[..])?;
        assert_eq!(plan.id, "plan-0a3e5334ab8de101c1292892e0585707");
        assert!(!plan.metadata.contains_key("graph"));
        let mut values = Vec::new();
        plan.for_each_node(|key, value| {
            values.push((key.to_owned(), value["name"].as_str().unwrap().to_owned()));
            Ok(())
        })?;
        assert_eq!(values, [("b".into(), "x".into()), ("a".into(), "y".into())]);
        let reordered =
            br#"{"plan":{"groups":[]},"graph":{"a":{"name":"y"},"b":{"name":"x"}},"version":1.0}"#;
        assert_eq!(parse(&reordered[..])?.id, plan.id);
        Ok(())
    }

    #[test]
    fn js_integer_indices_unicode_and_number_formatting() -> Result<()> {
        let input = r#"{"z":true,"plan":{"groups":[]},"version":1,
            "graph":{"𐀀":{"o":{"":2,"𐀀":1}},"":{},"2":{},"10":{},"01":{}},
            "numbers":[-0,9007199254740993,1e+21,0.0000000002,1.0,100000000000000000000]}"#;
        let mut plan = parse(input.as_bytes())?;
        assert_eq!(plan.id, "plan-e2ba484ebf8e77d361656a81300141f1");
        let mut keys = vec![];
        plan.for_each_node(|key, _| {
            keys.push(key.to_owned());
            Ok(())
        })?;
        assert_eq!(keys, ["2", "10", "𐀀", "", "01"]);
        assert_eq!(index("4294967294"), u32::MAX - 1);
        assert_eq!(index("+1"), u32::MAX);
        Ok(())
    }

    #[test]
    fn bounds_the_graph_and_individual_values() {
        let oversized = format!(
            r#"{{"graph":{{"x":{{"name":"{}"}}}}}}"#,
            "x".repeat(MAX_NODE)
        );
        assert!(parse(oversized.as_bytes()).is_err());

        let mut huge = String::from("{\"graph\":{\"x\":{}");
        for i in 0..MAX_NODES {
            huge.push_str(&format!(",\"{i}\":{{}}"));
        }
        huge.push_str("}}");
        assert!(parse(huge.as_bytes()).is_err());

        let mut de = serde_json::Deserializer::from_str("[[],[],[]]");
        assert!(Budget(256).deserialize(&mut de).is_err());
    }

    #[test]
    fn rejects_ambiguous_or_invalid_manifests() {
        for raw in [
            r#"{}"#,
            r#"{"graph":{"a":{},"a":{}}}"#,
            r#"{"graph":{},"graph":{}}"#,
            r#"{"graph":{"a":{"name":"x","name":"y"}}}"#,
            r#"{"graph":{},"plan":{"groups":[],"groups":[]}}"#,
            r#"{"graph":{"a":false}}"#,
            r#"{"graph":{"a":{}}"#,
            r#"{"graph":{}} {}"#,
        ] {
            assert!(parse(raw.as_bytes()).is_err(), "accepted {raw}");
        }
    }
}
