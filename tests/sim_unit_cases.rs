//! The generated unit cases of sim world 2 ("Creating a benchmark and its controls") against the real tools. Each case
//! starts the ordinary server on the case's world, makes its one call over MCP as the case's user, and compares the
//! answer and the change in state with the sim's.
//!
//! Where the two disagree the place is in `DIFFERENCES` with the reason. The test fails on a difference that is not
//! listed, and on a listed one that no longer happens. Neither the sim nor the server is changed here. A field the
//! server's answer adds and the sim's does not mention is printed, not compared: the sim's answers are shorter.
//!
//! `tests/fixtures/spec/tools` holds the cases; tests/fixtures/spec/README.md says how to generate them again.
use std::path::PathBuf;
use std::sync::Arc;

use emcp_ledger::db::LedgerDb;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_process.rs"]
mod sim_process;
#[path = "support/sim_server.rs"]
mod sim_server;
#[allow(dead_code)]
#[path = "support/sim_world.rs"]
mod sim_world;

use sim_process::Server;
use sim_world::DifferenceKind::{self, Differs, OnlyActual, OnlyExpected};
use sim_world::{COVERED, Difference, diff, keyed_for_comparison, path_matches};

const FIXTURE: &str = "fixtures/2-creating-a-benchmark-and-its-controls.json";
const WORLD_2: &str = include_str!("fixtures/spec/2-creating-a-benchmark-and-its-controls.json");
const TOOLS: &[&str] = &[
    include_str!("fixtures/spec/tools/certify_run.json"),
    include_str!("fixtures/spec/tools/create_benchmark.json"),
    include_str!("fixtures/spec/tools/question_leaderboard.json"),
    include_str!("fixtures/spec/tools/register_scorer.json"),
    include_str!("fixtures/spec/tools/set_benchmark_status.json"),
    include_str!("fixtures/spec/tools/submit_run.json"),
];

/// What the sim and the server disagree about: the tool, where (`result/...` or `state/...`, `*` is any one segment), and
/// why.
const DIFFERENCES: &[(&str, &str, DifferenceKind, &str)] = &[
    ("create_benchmark", "result/version", OnlyExpected, "the server calls the field current_version"),
    ("create_benchmark", "result/reason", Differs, "the same refusal; the server's text goes on to say how to cite the code"),
    ("create_benchmark", "state/benchmarks/*/status_reason", Differs, "the sim records why a new version is active (created); the server leaves it empty"),
    ("create_benchmark", "state/benchmarks/*/versions/*/reason", Differs, "as status_reason"),
    ("create_benchmark", "state/benchmarks/*/scorers/*/description", Differs, "the server describes the official scorer from its plugin; the sim repeats its id"),
    ("create_benchmark", "state/benchmarks/*/scorers/log_gap_score", OnlyActual, "the server registers log_gap_score on every compatible benchmark at create; the sim does not"),
    ("register_scorer", "result/scorers/log_gap_score", OnlyActual, "as in create_benchmark"),
    ("register_scorer", "result/scorers/*/code_ref", OnlyExpected, "the server gives the new scorer's code_ref beside the list, not in it"),
];

/// The world-2 cases, each with its tool.
fn cases() -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for file in TOOLS {
        let file: Value = serde_json::from_str(file).unwrap();
        for case in file["cases"].as_array().unwrap() {
            if case["fixture"] == FIXTURE {
                out.push((file["tool"].as_str().unwrap().to_string(), case.clone()));
            }
        }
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

/// The parts of a state the adapter reads back, without /github (the code host's map, which no tool changes).
fn covered(state: &Value) -> Value {
    let mut out = json!({});
    for key in COVERED.iter().filter(|k| **k != "github") {
        out[*key] = state[*key].clone();
    }
    keyed_for_comparison(&out)
}

/// An answer with its `scorers`, which the server orders by id, as a map by id.
fn scorers_by_id(answer: &Value) -> Value {
    let mut out = answer.clone();
    if let Some(list) = answer["scorers"].as_array() {
        out["scorers"] = list.iter().map(|s| (s["scorer_id"].as_str().unwrap().to_string(), s.clone())).collect();
    }
    out
}

/// Whether `d` is a field the server's answer adds to a record the sim describes: not one the sim gives as null, not a
/// longer list, and not one more scorer.
fn added_field(scripted: &Value, d: &Difference) -> bool {
    let (parent, _) = d.path.rsplit_once('/').unwrap_or_default();
    let added = d.kind == OnlyActual
        && parent != "/scorers"
        && scripted.pointer(&d.path).is_none()
        && scripted.pointer(parent).is_some_and(Value::is_object);
    if added {
        println!("  not in the sim: {}", d.path);
    }
    added
}

/// Runs one case and lists where the server's answer and new state differ from the sim's. A difference the seeded
/// ledger had before the call is the adapter's (tests/sim_world_adapter.rs), not this call's, and is left out.
async fn run(tool: &str, case: &Value) -> Vec<Difference> {
    let mut world: Value = serde_json::from_str(WORLD_2).unwrap();
    patch(&mut world, &case["setup"]);
    let server = Server::start(&world).await;
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let reader = LedgerService::new(Arc::new(LedgerDb::open(&server.db_file()).unwrap()), Arc::new(ScorerEngine::new(scorers)));

    // The sim's certification log has none of the certifications its seeded runs already carry.
    let logged = world["certifications"].clone();
    let before = sim_world::snapshot(&reader);
    let seeded: Vec<Value> =
        before["certifications"].as_array().unwrap().iter().filter(|c| !logged.as_array().unwrap().contains(c)).cloned().collect();
    let without_seeded = |mut state: Value| {
        state["certifications"].as_array_mut().unwrap().retain(|c| !seeded.contains(c));
        covered(&state)
    };
    let known = diff(&covered(&world), &without_seeded(before));

    let answer = server.call(case["principal"].as_str().unwrap(), tool, case["args"].clone()).await;
    let after = without_seeded(sim_world::snapshot(&reader));
    let mut expected = world;
    patch(&mut expected, &case["changes"]);

    let place = |part: &str, d: Difference| Difference { path: format!("{part}{}", d.path), ..d };
    let (scripted, answer) = (scorers_by_id(&case["result"]), scorers_by_id(&answer));
    let result = diff(&scripted, &answer).into_iter().filter(|d| !added_field(&scripted, d)).map(|d| place("result", d));
    let state = diff(&covered(&expected), &after).into_iter().filter(|d| !known.contains(d)).map(|d| place("state", d));
    result.chain(state).collect()
}

#[tokio::test]
async fn every_world_2_case_agrees_with_the_server_except_where_listed() {
    let cases = cases();
    assert_eq!(cases.len(), 10, "the number of world-2 cases");
    let mut used = vec![false; DIFFERENCES.len()];
    let mut unlisted = Vec::new();
    for (tool, case) in &cases {
        let (id, review) = (case["id"].as_str().unwrap(), case["review"].as_str().unwrap());
        assert!(case.get("result").is_some(), "{id}: the runner compares results only");
        let differences = run(tool, case).await;
        println!("{id} ({review}): {} difference(s)", differences.len());
        for d in differences {
            println!("  {d}");
            match DIFFERENCES.iter().position(|(t, pattern, kind, _)| t == tool && *kind == d.kind && path_matches(pattern, &d.path)) {
                Some(i) => used[i] = true,
                None => unlisted.push(format!("{id} ({review}) {d}")),
            }
        }
    }
    assert!(unlisted.is_empty(), "{} unlisted difference(s):\n{}", unlisted.len(), unlisted.join("\n"));
    let unused: Vec<_> = DIFFERENCES.iter().zip(&used).filter(|(_, used)| !**used).map(|((tool, path, ..), _)| format!("{tool} {path}")).collect();
    assert!(unused.is_empty(), "listed as a difference but it no longer happens: {unused:?}");
}
