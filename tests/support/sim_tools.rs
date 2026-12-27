//! The sim's MCP tool list (tests/fixtures/spec/api/tools.json) and how a server's tools/list is held against it.
//! The descriptions, the parameters, what the sim says of each and which are required must be the same.
//!
//! Left out of the comparison: how the two write one schema. The server's schemas come from Rust types, so they also say
//! a parameter may be null, its default and its number format. Where the sim says only "an object" or "a list of
//! objects", the server may describe the fields inside (DETAIL).
use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// What the server may add inside a parameter the sim describes less closely. A parameter itself is never an addition.
const DETAIL: &[&str] =
    &["additionalProperties", "examples", "minimum", "properties", "required", "x-effective-maximum", "x-field-sets"];

pub fn spec() -> Value {
    serde_json::from_str(include_str!("../fixtures/spec/api/tools.json")).unwrap()
}

/// Every place where `tools` (a tools/list answer) is not the sim's list.
pub fn differences(tools: &[Value]) -> Vec<String> {
    let by_name = |list: &[Value]| -> BTreeMap<String, Value> {
        list.iter().map(|t| (t["name"].as_str().unwrap().to_string(), t.clone())).collect()
    };
    let spec = spec();
    let (sim, server) = (by_name(spec["tools"].as_array().unwrap()), by_name(tools));
    let mut out: Vec<String> = server.keys().filter(|n| !sim.contains_key(*n)).map(|n| format!("{n}: not a tool of the sim")).collect();
    for (name, want) in &sim {
        let Some(got) = server.get(name) else {
            out.push(format!("{name}: missing"));
            continue;
        };
        if want["doc"] != got["description"] {
            out.push(format!("{name}: description\n  sim    {}\n  server {}", want["doc"], got["description"]));
        }
        let (want, got) = (plain(&want["inputSchema"]), plain(&got["inputSchema"]));
        let top = |schema: &Value, key: &str, none: Value| schema.get(key).cloned().unwrap_or(none);
        if sorted(&top(&want, "required", json!([]))) != sorted(&top(&got, "required", json!([]))) {
            out.push(format!("{name}: required\n  sim    {}\n  server {}", want["required"], got["required"]));
        }
        if let Some(text) = got.get("description") {
            out.push(format!("{name}: the schema has a text of its own: {text}"));
        }
        properties(name, &top(&want, "properties", json!({})), &top(&got, "properties", json!({})), true, &mut out);
    }
    out
}

/// The same property names on both sides, and each the same.
fn properties(at: &str, sim: &Value, server: &Value, parameters: bool, out: &mut Vec<String>) {
    let (sim, server) = (sim.as_object().unwrap(), server.as_object().unwrap());
    out.extend(server.keys().filter(|k| !sim.contains_key(*k)).map(|k| format!("{at}.{k}: not in the sim")));
    for (key, want) in sim {
        match server.get(key) {
            Some(got) => schema(&format!("{at}.{key}"), want, got, parameters, out),
            None => out.push(format!("{at}.{key}: missing")),
        }
    }
}

fn schema(at: &str, sim: &Value, server: &Value, parameter: bool, out: &mut Vec<String>) {
    let (sim, server) = (sim.as_object().unwrap(), server.as_object().unwrap());
    for (key, got) in server.iter().filter(|(k, _)| !sim.contains_key(*k)) {
        // the framework words the paging parameters of list_runs, where the sim has no text
        let worded = key == "description" && (!parameter || at.starts_with("list_runs."));
        if !worded && !DETAIL.contains(&key.as_str()) {
            out.push(format!("{at}: {key} only on the server: {got}"));
        }
    }
    for (key, want) in sim {
        match (key.as_str(), server.get(key)) {
            (_, None) => out.push(format!("{at}: {key} only in the sim: {want}")),
            ("properties", Some(got)) => properties(at, want, got, false, out),
            ("items", Some(got)) => schema(&format!("{at}[]"), want, got, false, out),
            ("required", Some(got)) if sorted(want) == sorted(got) => {}
            (_, Some(got)) if want == got => {}
            (_, Some(got)) => out.push(format!("{at}: {key}\n  sim    {want}\n  server {got}")),
        }
    }
}

fn sorted(list: &Value) -> Vec<String> {
    let mut names: Vec<String> = list.as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
    names.sort();
    names
}

/// A schema without what only says how it was written: null as one more type, defaults, number formats, titles, and
/// where a text breaks its lines.
fn plain(schema: &Value) -> Value {
    let Some(schema) = schema.as_object() else { return schema.clone() };
    let mut s: Map<String, Value> = schema.clone();
    if let Some(any) = s.get("anyOf").and_then(Value::as_array).cloned() {
        let real: Vec<_> = any.iter().filter(|a| **a != json!({"type": "null"})).collect();
        if let [Value::Object(only)] = real[..] {
            s.remove("anyOf");
            only.iter().for_each(|(k, v)| {
                s.entry(k).or_insert_with(|| v.clone());
            });
        }
    }
    ["$schema", "title", "format", "default"].iter().for_each(|k| {
        s.remove(*k);
    });
    if let Some(types) = s.get("type").and_then(Value::as_array) {
        let real: Vec<Value> = types.iter().filter(|t| **t != json!("null")).cloned().collect();
        s.insert("type".into(), if real.len() == 1 { real[0].clone() } else { json!(real) });
    }
    if let Some(values) = s.get_mut("enum").and_then(Value::as_array_mut) {
        values.retain(|v| !v.is_null());
    }
    if let Some(text) = s.get("description").and_then(Value::as_str) {
        s.insert("description".into(), json!(text.split_whitespace().collect::<Vec<_>>().join(" ")));
    }
    if let Some(props) = s.get_mut("properties").and_then(Value::as_object_mut) {
        props.values_mut().for_each(|p| *p = plain(p));
    }
    if let Some(items) = s.get("items").map(plain) {
        s.insert("items".into(), items);
    }
    Value::Object(s)
}
