//! The generated unit cases of the sim worlds in `WORLDS` against the real tools. Each case
//! starts the ordinary server on the case's world, makes its one call over MCP as the case's user, and compares the
//! answer and the change in state with the sim's.
//!
//! Where the two disagree the place is in `DIFFERENCES` with the reason. The test fails on a difference that is not
//! listed, and on a listed one that no longer happens. Neither the sim nor the server is changed here. A field the
//! server's answer adds and the sim's does not mention is printed, not compared: the sim's answers are shorter.
//!
//! `tests/fixtures/spec/tools` holds the cases; tests/fixtures/spec/README.md says how to generate them again.
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

/// The worlds covered, by the number in front of their name, and how many cases each has. They all start from one state.
const WORLDS: &[(&str, usize)] = &[("1", 11), ("2", 10), ("3", 8), ("4", 20), ("5", 6), ("6", 2)];
const STATE: &str = include_str!("fixtures/spec/2-creating-a-benchmark-and-its-controls.json");
/// Cases run at once, each on a server of its own.
const WORKERS: usize = 6;

const HIDDEN_ONLY: &str = "FINDING: the server's jeffreys_net_bits scores only the hidden outcomes of a run that has any; the sim scores them all";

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
    ("create_question", "result/error/message", Differs, "both answer 401; the server's body is a JSON error"),
    ("create_question", "state/questions/*/status", OnlyActual, "the server gives every question a status (open); the sim's questions have none"),
    ("configure_question", "result/details/registered/log_gap_score", OnlyActual, "as in create_benchmark"),
    ("whoami", "result/issuer", Differs, "the test's own issuer has another address"),
    ("whoami", "result/issuer", OnlyActual, "signed out, the server's issuer is empty text; the sim's is null"),
    ("whoami", "result/session", OnlyExpected, "the test server keeps no MCP sessions; the sim names the client"),
    ("health", "result/status", OnlyExpected, "the server says ok: true"),
    ("health", "result/benchmarks", OnlyExpected, "the server's health does not count the ledger"),
    ("health", "result/runs", OnlyExpected, "as benchmarks"),
    ("list_runs", "result/runs/*/benchmark_rev", OnlyExpected, "not in the server's short row"),
    ("list_runs", "result/runs/*/outcome_count", OnlyExpected, "as benchmark_rev"),
    ("submit_run", "result/reason", Differs, "as in create_benchmark"),
    ("submit_run", "result/notable_event/code_ref", OnlyExpected, "the server's event does not carry the run's code"),
    ("submit_run", "result/notable_event/event", OnlyExpected, "the server's answer does not name the event"),
    ("check_theory_confidence", "result/by_model", OnlyActual, "the server answers per model; the sim for one"),
    ("list_rerun_candidates", "result/by_model", OnlyActual, "as in check_theory_confidence"),
    ("set_official_scorer", "result/by_model", OnlyActual, "as in check_theory_confidence"),
    ("score_runs", "result/control_mean", Differs, HIDDEN_ONLY),
    ("score_runs", "result/rankings/*/control_mean", Differs, HIDDEN_ONLY),
    ("score_runs", "result/rankings/*/treatment_mean", Differs, HIDDEN_ONLY),
    ("set_official_scorer", "result/control_mean", Differs, HIDDEN_ONLY),
    ("set_official_scorer", "result/rankings/*/control_mean", Differs, HIDDEN_ONLY),
    ("set_official_scorer", "result/rankings/*/treatment_mean", Differs, HIDDEN_ONLY),
];

/// The number of the world a case starts in.
fn world_of(case: &Value) -> &str {
    case["world"].as_str().unwrap().split('.').next().unwrap()
}

/// The cases of the covered worlds, each with its tool.
fn cases() -> Vec<(String, Value)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spec/tools");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).collect();
    files.sort();
    let mut out = Vec::new();
    for path in files {
        let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for case in file["cases"].as_array().unwrap() {
            if WORLDS.iter().any(|(w, _)| *w == world_of(case)) {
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

/// The lists of an answer that the server orders by id and the sim as added: where, and each item's id (none: the item
/// itself).
const BY_ID: &[(&str, Option<&str>)] =
    &[("/scorers", Some("scorer_id")), ("/outcomes", Some("item_id")), ("/questions", Some("question_id")), ("/details/registered", None)];

/// An answer with the lists of `BY_ID` as maps by id.
fn lists_by_id(mut answer: Value) -> Value {
    for (at, key) in BY_ID {
        if let Some(list) = answer.pointer_mut(at).filter(|l| l.is_array()) {
            let items: Vec<Value> = list.as_array().unwrap().clone();
            let ids: Vec<String> = items.iter().map(|i| key.map_or(i, |k| &i[k]).as_str().unwrap().to_string()).collect();
            *list = ids.into_iter().zip(items).collect();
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
        println!("  not in the sim: {}", d.path);
    }
    added
}

/// Runs one case and lists where the server's answer and new state differ from the sim's. A difference the seeded
/// ledger had before the call is the adapter's (tests/sim_world_adapter.rs), not this call's, and is left out.
async fn run(tool: &str, case: &Value) -> Vec<Difference> {
    let mut world: Value = serde_json::from_str(STATE).unwrap();
    patch(&mut world, &case["setup"]);
    let server = Server::start(&world).await;
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let reader = LedgerService::new(Arc::new(LedgerDb::open(server.db_file()).unwrap()), Arc::new(ScorerEngine::new(scorers)));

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

    let mut answer = server.ask(case["principal"].as_str(), tool, case["args"].clone()).await.unwrap_or_else(|e| refused(&e));
    let after = without_seeded(sim_world::snapshot(&reader));
    let mut expected = world;
    patch(&mut expected, &case["changes"]);

    let place = |part: &str, d: Difference| Difference { path: format!("{part}{}", d.path), ..d };
    let scripted = lists_by_id(case.get("result").cloned().unwrap_or_else(|| refused(case["error"].as_str().unwrap())));
    let shape = one_model(&scripted, &mut answer);
    let answer = lists_by_id(answer);
    let result = diff(&scripted, &answer).into_iter().filter(|d| !added_field(&scripted, d)).chain(shape).map(|d| place("result", d));
    let state = diff(&covered(&expected), &after).into_iter().filter(|d| !known.contains(d)).map(|d| place("state", d));
    result.chain(state).collect()
}

/// [`run`] on every case. The loader fixes its thread's clock, so each worker is a thread with a runtime of its own.
fn run_all(cases: &[(String, Value)]) -> Vec<Vec<Difference>> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(vec![None; cases.len()]);
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                while let Some((i, (tool, case))) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|i| Some((i, cases.get(i)?))) {
                    let found = runtime.block_on(run(tool, case));
                    done.lock().unwrap()[i] = Some(found);
                }
            });
        }
    });
    done.into_inner().unwrap().into_iter().map(Option::unwrap).collect()
}

#[test]
fn every_case_agrees_with_the_server_except_where_listed() {
    let cases = cases();
    for (world, n) in WORLDS {
        assert_eq!(cases.iter().filter(|(_, c)| world_of(c) == *world).count(), *n, "the number of cases in world {world}");
    }
    let mut used = vec![false; DIFFERENCES.len()];
    let mut unlisted = Vec::new();
    for ((tool, case), differences) in cases.iter().zip(run_all(&cases)) {
        let (id, review) = (case["id"].as_str().unwrap(), case["review"].as_str().unwrap());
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
