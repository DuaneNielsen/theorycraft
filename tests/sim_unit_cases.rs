//! The generated unit cases of every sim world against the real tools. Each case
//! starts the ordinary server on the case's world, makes its one call over MCP as the case's user, and compares the
//! answer and the change in state with the sim's.
//!
//! Where the two disagree the place is in `tests/support/sim_differences`, a file per area, with the reason. The test fails
//! on a difference that is not listed, and on a listed one that no longer happens. A case for a tool the server does not have
//! differs in one place, `tool`. Neither the sim nor the server is changed here. A field the
//! server's answer adds and the sim's does not mention is printed, not compared: the sim's answers are shorter.
//!
//! `tests/fixtures/spec/tools` holds the cases; tests/fixtures/spec/README.md says how to generate them again.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use emcp_ledger::clock;
use emcp_ledger::db::LedgerDb;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_differences/mod.rs"]
mod sim_differences;
#[path = "support/sim_process.rs"]
mod sim_process;
#[path = "support/sim_server.rs"]
mod sim_server;
#[allow(dead_code)]
#[path = "support/sim_world.rs"]
mod sim_world;

use sim_process::Server;
use sim_differences::{AREAS, Entry, STAYS};
use sim_world::DifferenceKind::{OnlyActual, OnlyExpected};
use sim_world::{COVERED, Difference, diff, keyed_for_comparison, path_matches, sim_builds, sim_plans};

/// How many cases each world has, by the number in front of its name.
const WORLDS: &[(&str, usize)] =
    &[("0", 26), ("1", 11), ("2", 14), ("3", 8), ("4", 22), ("5", 5), ("6", 2), ("7", 19), ("8", 52), ("9", 23), ("10", 3), ("11", 10), ("12", 6), ("13", 3), ("14", 14), ("15", 0), ("16", 23), ("17", 20)];
/// Cases run at once, each on a server of its own.
const WORKERS: usize = 6;

/// The number of the world a case starts in.
fn world_of(case: &Value) -> &str {
    let (number, _) = case["world"].as_str().unwrap().split_once('.').unwrap_or(("0", ""));
    number
}

/// Every case, each with its tool.
fn cases() -> Vec<(String, Value)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spec/tools");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).collect();
    files.sort();
    let mut out = Vec::new();
    for path in files {
        let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let tool = file["tool"].as_str().unwrap();
        out.extend(file["cases"].as_array().unwrap().iter().map(|case| (tool.to_string(), case.clone())));
    }
    out
}

/// Applies the JSON Patch operations the generator writes (add, replace, remove).
fn patch(state: &mut Value, ops: &Value) {
    for op in ops.as_array().unwrap() {
        let (parent, key) = op["path"].as_str().unwrap().rsplit_once('/').unwrap();
        let key = key.replace("~1", "/").replace("~0", "~");
        let value = op["value"].clone();
        let parent = state.pointer_mut(parent).unwrap_or_else(|| panic!("no parent for {op}"));
        match (op["op"].as_str().unwrap(), parent) {
            ("add" | "replace", Value::Object(map)) => drop(map.insert(key, value)),
            ("remove", Value::Object(map)) => drop(map.remove(&key).unwrap()),
            ("add", Value::Array(list)) if key == "-" => list.push(value),
            ("add", Value::Array(list)) => list.insert(key.parse().unwrap(), value),
            ("replace", Value::Array(list)) => list[key.parse::<usize>().unwrap()] = value,
            ("remove", Value::Array(list)) => drop(list.remove(key.parse().unwrap())),
            _ => panic!("cannot apply {op}"),
        }
    }
}

/// The parts of a state the adapter reads back and the case's world has, without /github (the code host's map, which no
/// tool changes).
fn covered(state: &Value, world: &Value) -> Value {
    let mut out = json!({});
    for key in COVERED.iter().filter(|k| **k != "github" && world.get(k).is_some()) {
        out[*key] = state[*key].clone();
    }
    keyed_for_comparison(&out)
}

/// The lists of an answer that the server orders by id and the sim as added: where, and each item's id (none: the item
/// itself).
const BY_ID: &[(&str, Option<&str>)] = &[
    ("/scorers", Some("scorer_id")),
    ("/other_scorers", Some("scorer_id")),
    ("/outcomes", Some("item_id")),
    ("/questions", Some("question_id")),
    ("/counts_in", Some("question_id")),
    ("/details/registered", None),
    ("/nodes", Some("node_id")),
    ("/at_work", Some("step")),
    ("/results", Some("benchmark_id")),
    ("/settled_on", Some("benchmark_id")),
    ("/needs_runs_on", Some("benchmark_id")),
    ("/topics", Some("topic")),
];

/// An answer with the lists of `BY_ID` as maps by id.
fn lists_by_id(mut answer: Value) -> Value {
    for (at, key) in BY_ID {
        if let Some(list) = answer.pointer_mut(at).filter(|l| l.is_array()) {
            let items: Vec<Value> = list.as_array().unwrap().clone();
            // a list whose items carry no such id is compared as it is
            let ids: Option<Vec<String>> = items.iter().map(|i| key.map_or(Some(i), |k| i.get(k))?.as_str().map(str::to_owned)).collect();
            if let Some(ids) = ids {
                *list = ids.into_iter().zip(items).collect();
            }
        }
    }
    answer
}

/// The server answers some tools per model (`by_model`) where the sim gives the one model's answer directly. That
/// model's answer is put in the sim's place, so that its content is compared; the shape itself is a difference.
fn one_model(scripted: &Value, answer: &mut Value) -> Option<Difference> {
    if scripted.get("by_model").is_some() || answer["by_model"].as_array().is_none_or(|m| m.len() != 1) {
        return None;
    }
    let by_model = answer.as_object_mut().unwrap().remove("by_model").unwrap();
    for (key, value) in by_model[0].as_object().unwrap() {
        answer.as_object_mut().unwrap().insert(key.clone(), value.clone());
    }
    Some(Difference { path: "/by_model".into(), kind: OnlyActual, expected: Value::Null, actual: json!("one entry") })
}

/// A refused call: its HTTP status apart from the text.
fn refused(error: &str) -> Value {
    let (status, message) = error.split_once(": ").unwrap_or((error, ""));
    json!({"error": {"status": status, "message": message}})
}

/// Whether `d` is a field the server's answer adds to a record the sim describes: not one the sim gives as null, not a
/// longer list, and not one more scorer.
fn added_field(scripted: &Value, d: &Difference) -> bool {
    let (parent, _) = d.path.rsplit_once('/').unwrap_or_default();
    let added = d.kind == OnlyActual
        && d.path != "/error"
        && !BY_ID.iter().any(|(at, _)| *at == parent)
        && scripted.pointer(&d.path).is_none()
        && scripted.pointer(parent).is_some_and(Value::is_object);
    if added {
        println!("  not in the sim: {}: {}", d.path, d.actual.to_string().chars().take(300).collect::<String>());
    }
    added
}

/// Runs one case and lists where the server's answer and new state differ from the sim's. A difference the seeded
/// ledger had before the call is the adapter's (tests/sim_world_adapter.rs), not this call's, and is left out.
async fn run(worlds: &BTreeMap<String, Value>, tool: &str, case: &Value) -> Vec<Difference> {
    let mut world = worlds[world_of(case)].clone();
    patch(&mut world, &case["setup"]);
    // The server runs on the real clock and says how long ago a step was touched: seed the sim's times as seen from now.
    // One second back, so that what the server writes is later than all of it, also within the same second.
    let since = chrono::Duration::seconds((clock::now() - sim_plans::sim_now()).num_seconds() - 1);
    let mut seed = world.clone();
    sim_plans::move_state_times(&mut seed, since);
    // The build's clock is another: minutes since the sim's midnight, and the world says what minute it is.
    let now = world["now"].as_i64().unwrap();
    // In whole seconds, as the server writes its times: with a fraction, a write in the same second would be before "now".
    let started = chrono::DateTime::from_timestamp(clock::now().timestamp(), 0).unwrap();
    let midnight = started - chrono::Duration::minutes(now);
    sim_builds::to_instants(&mut seed, midnight);
    let server = Server::start(&seed).await;
    if !server.tools().await.contains(tool) {
        return vec![Difference { path: "tool".into(), kind: OnlyExpected, expected: json!(tool), actual: Value::Null }];
    }
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let reader = LedgerService::new(Arc::new(LedgerDb::open(server.db_file()).unwrap()), Arc::new(ScorerEngine::new(scorers)));

    // The sim's certification log has none of the certifications its seeded runs already carry.
    let logged = world["certifications"].clone();
    let before = sim_world::snapshot(&reader);
    let seeded: Vec<Value> =
        before["certifications"].as_array().unwrap().iter().filter(|c| !logged.as_array().unwrap().contains(c)).cloned().collect();
    let without_seeded = |mut state: Value| {
        state["certifications"].as_array_mut().unwrap().retain(|c| !seeded.contains(c));
        sim_plans::move_state_times(&mut state, -since);
        sim_builds::to_minutes(&mut state, midnight, Some(now));
        covered(&state, &world)
    };
    let known = diff(&covered(&world, &world), &without_seeded(before));

    let mut answer = server.ask(case["principal"].as_str(), tool, case["args"].clone()).await.unwrap_or_else(|e| refused(&e));
    let after = without_seeded(sim_world::snapshot(&reader));
    sim_plans::move_times(&mut answer, -since);
    // the server draws a person's key at random, the sim names it after them
    if answer["listen_key"].as_str().is_some_and(|k| k.starts_with("listen-")) {
        answer["listen_key"] = json!(format!("listen-{}", case["principal"].as_str().unwrap()));
    }
    // the sim writes a time in a text as its clock shows it
    for waiting in answer["topics"].as_array_mut().into_iter().flatten().flat_map(|t| t["waiting"].as_array_mut().unwrap()) {
        let words = waiting["about"].as_str().unwrap().split(' ').map(|w| match w.parse::<chrono::DateTime<chrono::Utc>>() {
            Ok(at) => format!("{:02}:{:02}", (at - midnight).num_minutes() / 60, (at - midnight).num_minutes() % 60),
            Err(_) => w.to_string(),
        });
        waiting["about"] = json!(words.collect::<Vec<_>>().join(" "));
    }
    let mut expected = world.clone();
    patch(&mut expected, &case["changes"]);

    let place = |part: &str, d: Difference| Difference { path: format!("{part}{}", d.path), ..d };
    let scripted = lists_by_id(case.get("result").cloned().unwrap_or_else(|| refused(case["error"].as_str().unwrap())));
    let shape = one_model(&scripted, &mut answer);
    let answer = lists_by_id(answer);
    let result = diff(&scripted, &answer).into_iter().filter(|d| !added_field(&scripted, d)).chain(shape).map(|d| place("result", d));
    let state = diff(&covered(&expected, &world), &after).into_iter().filter(|d| !known.contains(d)).map(|d| place("state", d));
    result.chain(state).collect()
}

/// The entry of the lists that names `d`, which happened in the case `id`: the area's place, then the entry's.
fn listed(id: &str, d: &Difference) -> Option<(usize, usize)> {
    let names = |(tool, pattern, kind, _): &Entry| id.starts_with(&format!("{tool}-")) && *kind == d.kind && path_matches(pattern, &d.path);
    AREAS.iter().enumerate().find_map(|(a, (_, entries))| Some((a, entries.iter().position(names)?)))
}

/// [`run`] on every case. The loader fixes its thread's clock, so each worker is a thread with a runtime of its own.
fn run_all(worlds: &BTreeMap<String, Value>, cases: &[(String, Value)]) -> Vec<Vec<Difference>> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(vec![None; cases.len()]);
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                while let Some((i, (tool, case))) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|i| Some((i, cases.get(i)?))) {
                    let found = runtime.block_on(run(worlds, tool, case));
                    done.lock().unwrap()[i] = Some(found);
                }
            });
        }
    });
    done.into_inner().unwrap().into_iter().map(Option::unwrap).collect()
}

#[test]
fn every_case_agrees_with_the_server_except_where_listed() {
    let worlds: BTreeMap<String, Value> = sim_world::fixtures().into_iter().collect();
    let cases = cases();
    for (world, n) in WORLDS {
        assert_eq!(cases.iter().filter(|(_, c)| world_of(c) == *world).count(), *n, "the number of cases in world {world}");
    }
    assert_eq!(cases.len(), WORLDS.iter().map(|(_, n)| n).sum::<usize>(), "a case in a world that is not in WORLDS");
    let mut used: Vec<Vec<bool>> = AREAS.iter().map(|(_, entries)| vec![false; entries.len()]).collect();
    let mut unlisted = Vec::new();
    for ((_, case), differences) in cases.iter().zip(run_all(&worlds, &cases)) {
        let (id, review) = (case["id"].as_str().unwrap(), case["review"].as_str().unwrap());
        println!("{id} ({review}): {} difference(s)", differences.len());
        for d in differences {
            println!("  {d}");
            match listed(id, &d) {
                Some((area, i)) => used[area][i] = true,
                None => unlisted.push(format!("{id} ({review}) {d}")),
            }
        }
    }
    assert!(unlisted.is_empty(), "{} unlisted difference(s):\n{}", unlisted.len(), unlisted.join("\n"));
    let entries = AREAS.iter().zip(&used).flat_map(|((area, entries), used)| entries.iter().zip(used).map(move |(e, used)| (area, e, used)));
    let unused: Vec<_> = entries.filter(|(.., used)| !**used).map(|(area, (tool, path, ..), _)| format!("{area}: {tool} {path}")).collect();
    assert!(unused.is_empty(), "listed as a difference but it no longer happens: {unused:#?}");
}

/// Every entry says whether it is still to be closed, and by which area, or why it stays.
#[test]
fn every_listed_difference_is_to_do_in_its_area_or_stays() {
    for (area, entries) in AREAS {
        let to_do = format!("to do, {area}: ");
        for (tool, path, _, why) in *entries {
            assert!(why.starts_with(&to_do) || why.starts_with(STAYS), "{area}: {tool} {path} must begin with {to_do:?} or {STAYS:?}: {why}");
        }
        let open = entries.iter().filter(|(.., why)| why.starts_with(&to_do)).count();
        println!("{area}: {open} to do, {} stay", entries.len() - open);
    }
}
