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

use emcp_ledger::clock;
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
use sim_world::{COVERED, Difference, diff, keyed_for_comparison, path_matches, sim_plans};

const STATE: &str = include_str!("fixtures/spec/2-creating-a-benchmark-and-its-controls.json");
const STATE_11: &str = include_str!("fixtures/spec/11-planning-and-tracking-an-experiment.json");
const STATE_12: &str = include_str!("fixtures/spec/12-tracking-an-experiment-launching-the-wave.json");
const STATE_8: &str = include_str!("fixtures/spec/8-building-a-benchmark-starting-the-build.json");
const STATE_9: &str = include_str!("fixtures/spec/9-building-a-benchmark-from-pilot-to-version-1.json");
/// The worlds covered, by the number in front of their name, how many cases each has, and the state it starts from.
const WORLDS: &[(&str, usize, &str)] = &[
    ("1", 11, STATE),
    ("2", 10, STATE),
    ("3", 8, STATE),
    ("4", 20, STATE),
    ("5", 6, STATE),
    ("6", 2, STATE),
    ("7", 21, STATE),
    ("8", 9, STATE_8),
    ("9", 7, STATE_9),
    ("11", 8, STATE_11),
    ("12", 6, STATE_12),
];
/// Cases run at once, each on a server of its own.
const WORKERS: usize = 6;

const HIDDEN_ONLY: &str = "FINDING: the server's jeffreys_net_bits scores only the hidden outcomes of a run that has any; the sim scores them all";

/// FINDING: in world 7 a run cites a commit of its question's own Forgejo repo; the server looks for run code on GitHub
/// and refuses, so none of these three runs is recorded.
const DUMP_CODE: &str = "FINDING: the server refuses code_ref questions/Q-SPEC (code_not_found); the sim records the run";
/// FINDING: all three calibration runs of world 11 pass every item, and the sim calls that inside the working range.
const OUT_OF_BAND: &str = "FINDING: the server refuses to pass a calibration whose CONTROL passes 100% (band 20-75%); the sim passes it";
/// Worlds 11 and 12 redesign the plan tools to hand an agent one task at a time. The server has none of it yet.
const ONE_TASK: &str = "the one-task-at-a-time answer of worlds 11 and 12, which the server does not have yet";
/// FINDING: a benchmark being built has no question yet, but the server takes no run without one, so the build's pilot and
/// first control runs cannot be recorded with record_run.
const NEEDS_QUESTION: &str = "FINDING: the server refuses a run without tags.question (question_required); the sim records a build's runs without";
/// FINDING: in world 8 the owner registers a scorer from the benchmark's repo and makes it official. The server knows only
/// its own scorers, and allows a binary_battery benchmark jeffreys_net_bits alone.
const OWN_SCORER: &str = "FINDING: the server refuses a scorer it has no plugin for; the sim takes one from the owner's repo and lets it be official";
/// Worlds 8 and 9 are the benchmark build, whose state (/builds, a run's progress) the server does not have yet.
const NO_BUILDS: &str = "part of the benchmark build, which the server does not have yet";
/// World 7's short plan states a step's run counts by hand.
const COUNTS: &str = "the server counts a step's runs from the ledger, under observed; the sim states them on the step";

/// What the sim and the server disagree about: the tool (or a case id without its number), where (`result/...` or `state/...`, `*` is any one segment), and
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
    ("submit_run", "state/runs/*/tags", OnlyActual, "the server records the run's question in its tags; the sim's run has no tags"),
    ("submit_run-b70f279a", "result/ok", Differs, DUMP_CODE),
    ("submit_run-b70f279a", "result/applied", Differs, DUMP_CODE),
    ("submit_run-b70f279a", "result/run_id", OnlyExpected, DUMP_CODE),
    ("submit_run-b70f279a", "result/certification", OnlyExpected, DUMP_CODE),
    ("submit_run-b70f279a", "result/badge", OnlyExpected, DUMP_CODE),
    ("submit_run-b70f279a", "result/notable_result", OnlyExpected, DUMP_CODE),
    ("submit_run-b70f279a", "result/notable_event", OnlyExpected, DUMP_CODE),
    ("submit_run-b70f279a", "state/runs/*", OnlyExpected, DUMP_CODE),
    ("get_question", "result/keywords", OnlyExpected, "the server's question record has no keywords"),
    ("get_question", "result/summary", OnlyExpected, "the server's question record has no summary"),
    ("get_question", "result/repo_url", OnlyExpected, "the server gives a question's repo in get_question_repo"),
    ("question_answer", "result/answer_summary", OnlyExpected, "as summary in get_question; the server answers with the figures"),
    ("search_questions", "result/matches/*/summary_evidence", Differs, "as summary in get_question; the server names the linked benchmarks instead"),
    ("get_question_repo", "result/branches/*", OnlyExpected, "the server keeps a repo's default branch only"),
    ("add_papers_to_dump", "result/commit_sha", Differs, "each side makes up the commit's id"),
    ("add_papers_to_dump", "state/questionRepos/*/commits/*", Differs, "the server keeps the last commit only, under its own id"),
    ("add_papers_to_dump", "state/questionRepos/*/commits/*", OnlyExpected, "as the line above"),
    ("add_papers_to_dump", "state/questionRepos/*/papers/*/cited_by/*", OnlyActual, "FINDING: the sim does not add a new paper to the cited_by of the papers it cites"),
    ("read_experiment_plan", "result/nodes/*/hours_since_activity", OnlyExpected, "the server calls the field age_hours"),
    ("read_experiment_plan", "result/nodes/*/ok", OnlyExpected, COUNTS),
    ("read_experiment_plan", "result/nodes/*/running", OnlyExpected, COUNTS),
    ("read_experiment_plan", "result/nodes/*/remaining", OnlyExpected, COUNTS),
    ("amend_experiment_plan", "result/added_nodes/*/ok", OnlyExpected, COUNTS),
    ("amend_experiment_plan", "result/added_nodes/*/running", OnlyExpected, COUNTS),
    ("amend_experiment_plan", "result/added_nodes/*/remaining", OnlyExpected, COUNTS),
    ("amend_experiment_plan", "result/added_nodes/*/status", Differs, "the server calls a step not started pending; the sim says planned"),
    ("amend_experiment_plan", "state/experimentPlans/*/nodes/*/ok", OnlyExpected, COUNTS),
    ("amend_experiment_plan", "state/experimentPlans/*/nodes/*/running", OnlyExpected, COUNTS),
    ("amend_experiment_plan", "state/experimentPlans/*/nodes/*/status", Differs, "as added_nodes status"),
    ("create_experiment_plan", "result/ok", OnlyExpected, "the server answers with the plan itself"),
    ("create_experiment_plan", "result/applied", OnlyExpected, "as ok"),
    ("create_experiment_plan", "result/ahead", OnlyExpected, ONE_TASK),
    ("create_experiment_plan", "result/steps", OnlyExpected, ONE_TASK),
    ("create_experiment_plan", "result/task", OnlyExpected, ONE_TASK),
    ("create_experiment_plan", "result/turn", OnlyExpected, ONE_TASK),
    ("create_experiment_plan", "state/plans/*/nodes/Q-SPEC-CALIB/instructions", Differs, "the server's text for the calibration step has since got longer"),
    ("create_experiment_plan", "state/plans/*/nodes/W2-BATCH/spec/arms", OnlyExpected, "the server has a wave's arms in its run targets, not in the step"),
    ("create_experiment_plan", "state/plans/*/nodes/W2-BATCH/spec/benchmarks", OnlyExpected, "as arms"),
    ("next_experiment_steps", "result/steps", OnlyExpected, ONE_TASK),
    ("next_experiment_steps", "result/task", OnlyExpected, ONE_TASK),
    ("next_experiment_steps", "result/turn", OnlyExpected, ONE_TASK),
    ("raise_plan_decision", "result/ok", OnlyExpected, "the server answers with the decision itself"),
    ("raise_plan_decision", "result/applied", OnlyExpected, "as ok"),
    ("raise_plan_decision", "result/next", OnlyExpected, ONE_TASK),
    ("raise_plan_decision", "result/now_at", OnlyExpected, ONE_TASK),
    ("raise_plan_decision", "result/turn", OnlyExpected, ONE_TASK),
    ("complete_experiment_step", "result/completed", OnlyExpected, "the server calls the field node_id"),
    ("complete_experiment_step", "result/question_id", OnlyExpected, "not in the server's answer"),
    ("complete_experiment_step", "result/next", OnlyExpected, ONE_TASK),
    ("complete_experiment_step", "result/now_at", OnlyExpected, ONE_TASK),
    ("complete_experiment_step", "result/turn", OnlyExpected, ONE_TASK),
    ("complete_experiment_step", "state/plans/*/revision", Differs, "only an amendment makes a new revision on the server; the sim counts a finished step too"),
    ("complete_experiment_step", "state/plans/*/nodes/*/spec/outcome", OnlyActual, "the server repeats the outcome in the step's spec"),
    ("complete_experiment_step-9f590a59", "result/ok", Differs, OUT_OF_BAND),
    ("complete_experiment_step-9f590a59", "result/applied", Differs, OUT_OF_BAND),
    ("complete_experiment_step-9f590a59", "state/plans/*/nodes/Q-SPEC-CALIB/status", Differs, OUT_OF_BAND),
    ("complete_experiment_step-9f590a59", "state/plans/*/nodes/Q-SPEC-CALIB/outcome", OnlyExpected, OUT_OF_BAND),
    ("complete_experiment_step-9f590a59", "state/plans/*/nodes/Q-SPEC-CALIB/outcome_note", OnlyExpected, OUT_OF_BAND),
    ("complete_experiment_step-9f590a59", "state/plans/*/nodes/Q-SPEC-CALIB/evidence", OnlyExpected, OUT_OF_BAND),
    ("complete_experiment_step-9f590a59", "state/plans/*/nodes/Q-SPEC-CALIB/completed_by", OnlyExpected, OUT_OF_BAND),
    ("get_controls_summary-3241e220", "result/models/*/mean", Differs, HIDDEN_ONLY),
    ("get_controls_summary-3241e220", "result/models/*/sd", Differs, HIDDEN_ONLY),
    ("get_controls_summary-3241e220", "result/models/*/cv_pct", OnlyActual, HIDDEN_ONLY),
    ("get_controls_summary-3241e220", "result/models/*/variance_band", Differs, HIDDEN_ONLY),
    ("record_run", "result/ok", Differs, NEEDS_QUESTION),
    ("record_run", "result/applied", Differs, NEEDS_QUESTION),
    ("record_run", "result/run_id", OnlyExpected, NEEDS_QUESTION),
    ("record_run", "result/status", OnlyExpected, NEEDS_QUESTION),
    ("record_run", "result/benchmark_rev", OnlyExpected, NEEDS_QUESTION),
    ("record_run", "result/outcome_count", OnlyExpected, NEEDS_QUESTION),
    ("record_run", "state/runs/*", OnlyExpected, NEEDS_QUESTION),
    ("record_run", "result/build_readiness", OnlyExpected, NO_BUILDS),
    ("record_run", "result/below_standard", OnlyExpected, NO_BUILDS),
    ("complete_run", "state/runs/*/partial", OnlyExpected, NO_BUILDS),
    ("complete_run", "state/runs/*/phase", OnlyExpected, NO_BUILDS),
    ("complete_run", "result/benchmark_id", OnlyExpected, "not in the server's answer"),
    ("complete_run", "result/benchmark_rev", OnlyExpected, "as benchmark_id"),
    ("complete_run", "result/outcome_count", OnlyExpected, "the server calls the field total_outcomes"),
    ("append_run_outcomes", "state/runs/*/outcomes/*/category", OnlyActual, "the server gives an outcome without a category an empty one"),
    ("create_benchmark_version", "result/build", OnlyExpected, NO_BUILDS),
    ("set_inference_engine", "state/benchmarks/*/inference_engine_chosen", OnlyExpected, NO_BUILDS),
    ("set_inference_engine", "result/ok", OnlyExpected, "the server answers with the setting itself"),
    ("set_inference_engine", "result/applied", OnlyExpected, "as ok"),
    ("set_delta_min", "result/ok", OnlyExpected, "the server answers with the setting itself"),
    ("set_delta_min", "result/applied", OnlyExpected, "as ok"),
    ("set_delta_min", "result/delta_min_mode", OnlyExpected, "the server calls the field mode"),
    ("set_delta_min", "result/delta_min_note", OnlyExpected, "the server calls the field note"),
    ("get_benchmark", "result/run_count", OnlyExpected, "not in the server's answer"),
    ("get_benchmark", "result/scorers/log_gap_score", OnlyActual, "as in create_benchmark"),
    ("create_benchmark", "result/details/allowed", OnlyExpected, "the server calls the field allowed_scorers"),
    ("list_scorers", "result/measurement_classes", OnlyExpected, "the server's answer does not say which scorers each class allows"),
    ("list_scorers", "result/scorers/*/explanation", Differs, "the server explains a scorer from its plugin; the sim repeats the description"),
    ("list_scorers", "result/scorers/*/unit", Differs, "the server takes a scorer's unit from its plugin; the sim's seeded scorers have none"),
    ("list_scorers", "result/scorers/log_gap_score", OnlyActual, "as in create_benchmark"),
    ("register_scorer-d26b5fdb", "result/code", Differs, OWN_SCORER),
    ("register_scorer-d26b5fdb", "result/reason", Differs, OWN_SCORER),
    ("register_scorer-d26b5fdb", "result/details/scorer_id", OnlyExpected, OWN_SCORER),
    ("register_scorer-d26b5fdb", "result/benchmark_id", OnlyExpected, OWN_SCORER),
    ("register_scorer-d26b5fdb", "result/official_scorer", OnlyExpected, OWN_SCORER),
    ("register_scorer-d26b5fdb", "result/scorers", OnlyExpected, OWN_SCORER),
    ("register_scorer-d26b5fdb", "state/benchmarks/promql-fix/scorers/promql_repair_bits", OnlyExpected, OWN_SCORER),
    ("set_official_scorer-d26b5fdb", "result/*", OnlyExpected, OWN_SCORER),
    ("set_official_scorer-d26b5fdb", "state/benchmarks/promql-fix/official_scorer", Differs, OWN_SCORER),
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
            if WORLDS.iter().any(|(w, ..)| *w == world_of(case)) {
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
const BY_ID: &[(&str, Option<&str>)] =
    &[("/scorers", Some("scorer_id")), ("/outcomes", Some("item_id")), ("/questions", Some("question_id")), ("/details/registered", None), ("/nodes", Some("node_id"))];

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
    let (_, _, state) = WORLDS.iter().find(|(w, ..)| *w == world_of(case)).unwrap();
    let mut world: Value = serde_json::from_str(state).unwrap();
    patch(&mut world, &case["setup"]);
    // The server runs on the real clock and says how long ago a step was touched: seed the sim's times as seen from now.
    let since = chrono::Duration::seconds((clock::now() - sim_plans::sim_now()).num_seconds());
    let mut seed = world.clone();
    for part in sim_plans::TIMED {
        if let Some(v) = seed.get_mut(*part) {
            sim_plans::move_times(v, since);
        }
    }
    let server = Server::start(&seed).await;
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let reader = LedgerService::new(Arc::new(LedgerDb::open(server.db_file()).unwrap()), Arc::new(ScorerEngine::new(scorers)));

    // The sim's certification log has none of the certifications its seeded runs already carry.
    let logged = world["certifications"].clone();
    let before = sim_world::snapshot(&reader);
    let seeded: Vec<Value> =
        before["certifications"].as_array().unwrap().iter().filter(|c| !logged.as_array().unwrap().contains(c)).cloned().collect();
    let without_seeded = |mut state: Value| {
        state["certifications"].as_array_mut().unwrap().retain(|c| !seeded.contains(c));
        sim_plans::TIMED.iter().for_each(|part| sim_plans::move_times(&mut state[*part], -since));
        covered(&state, &world)
    };
    let known = diff(&covered(&world, &world), &without_seeded(before));

    let mut answer = server.ask(case["principal"].as_str(), tool, case["args"].clone()).await.unwrap_or_else(|e| refused(&e));
    let after = without_seeded(sim_world::snapshot(&reader));
    sim_plans::move_times(&mut answer, -since);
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
    for (world, n, _) in WORLDS {
        assert_eq!(cases.iter().filter(|(_, c)| world_of(c) == *world).count(), *n, "the number of cases in world {world}");
    }
    let mut used = vec![false; DIFFERENCES.len()];
    let mut unlisted = Vec::new();
    for ((_, case), differences) in cases.iter().zip(run_all(&cases)) {
        let (id, review) = (case["id"].as_str().unwrap(), case["review"].as_str().unwrap());
        println!("{id} ({review}): {} difference(s)", differences.len());
        for d in differences {
            println!("  {d}");
            match DIFFERENCES.iter().position(|(t, pattern, kind, _)| id.starts_with(&format!("{t}-")) && *kind == d.kind && path_matches(pattern, &d.path)) {
                Some(i) => used[i] = true,
                None => unlisted.push(format!("{id} ({review}) {d}")),
            }
        }
    }
    assert!(unlisted.is_empty(), "{} unlisted difference(s):\n{}", unlisted.len(), unlisted.join("\n"));
    let unused: Vec<_> = DIFFERENCES.iter().zip(&used).filter(|(_, used)| !**used).map(|((tool, path, ..), _)| format!("{tool} {path}")).collect();
    assert!(unused.is_empty(), "listed as a difference but it no longer happens: {unused:?}");
}
