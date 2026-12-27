//! Ownership (multi-user step D). Each test mirrors a scene of the rehearsal sim
//! (emcp-results.sim.js, worlds 2 and 3): create_question and create_benchmark record the caller
//! as owner and refuse an existing id with already_owned; the question owner alone links benchmarks and configures
//! the question (not_owner, unknown_benchmark, scorer_not_registered); the benchmark owner alone changes a benchmark.
//! The caller is what the v2 handlers pass (`caller_of`): Some(subject) when authenticated, None with auth off, where
//! every guard passes as before multi-user.
use std::path::PathBuf;
use std::sync::Arc;

use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

const HYDROGEN: &str = "gemini-4-hydrogen-medium";

fn req<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn svc() -> LedgerService {
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
}

fn bench(id: &str) -> Value {
    json!({"benchmark_id": id, "type": "spec_fidelity", "measurement_class": "binary_battery",
           "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
           "github_repo": format!("acme/bench-{id}")})
}

fn code(v: &Value) -> &str {
    v["code"].as_str().unwrap_or("")
}

/// The sim's seed, by its owners: duane owns frontier-spec-ab (hidden_s_test registered) and Q-SPEC; ana owns
/// Q-REASON, which ranks frontier-spec-ab against the Hydrogen control.
async fn world() -> LedgerService {
    let s = svc();
    let r = s.create_benchmark_as(req(bench("frontier-spec-ab")), Some("duane")).await.unwrap();
    assert_eq!(r["owner"], "duane", "{r}");
    let r = s.register_scorer_as("frontier-spec-ab", req(json!({"scorer_id": "hidden_s_test", "unit": "fraction",
        "code_ref": {"repo": "acme/scorers", "commit": "9c8d7e6", "path": "hidden_s_test.mjs"}})), Some("duane")).await.unwrap();
    assert!(r["scorers"].as_array().unwrap().iter().any(|x| x["scorer_id"] == "hidden_s_test"), "{r}");
    s.create_question_as(req(json!({"question_id": "Q-SPEC", "title": "Spec fidelity"})), Some("duane")).unwrap();
    s.create_question_as(req(json!({"question_id": "Q-REASON", "title": "Reasoning", "benchmark_ids": ["frontier-spec-ab"]})), Some("ana")).unwrap();
    let r = s.configure_question("Q-REASON", req(json!({"benchmark_id": "frontier-spec-ab", "scorer_id": "jeffreys_net_bits",
        "baseline": {"arm": "CONTROL", "model": HYDROGEN}})), Some("ana")).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    s
}

fn status_of(s: &LedgerService, id: &str) -> String {
    s.db.get_benchmark(id).unwrap().unwrap().status
}

// ---- 2. Creating a benchmark ----

#[tokio::test]
async fn anyone_adds_a_benchmark_of_their_own_and_owns_it() {
    let s = world().await;
    let mut b = bench("lit-recall");
    b["control_type"] = json!("stochastic");
    let r = s.create_benchmark_as(req(b), Some("kim")).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r["applied"].as_bool(), r["owner"].as_str()), (Some(true), Some(true), Some("kim")), "{r}");
    assert_eq!((r["measurement_class"].as_str(), r["control_type"].as_str()), (Some("binary_battery"), Some("stochastic")));
    assert_eq!(s.db.benchmark_owner("lit-recall").unwrap(), Some(Some("kim".into())));
}

#[tokio::test]
async fn a_new_benchmark_needs_a_measurement_class_when_signed_in() {
    let s = world().await;
    let mut b = bench("lit-recall");
    b.as_object_mut().unwrap().remove("measurement_class");
    let e = s.create_benchmark_as(req(b), Some("kim")).await.unwrap_err();
    assert_eq!(e.message(), "measurement_class is required: binary_battery, continuous or judge_rubric");
    assert!(s.db.get_benchmark("lit-recall").unwrap().is_none());
}

#[tokio::test]
async fn nobody_else_can_claim_a_benchmark_id_that_already_exists() {
    let s = world().await;
    // the sim's call: no measurement_class, another scorer; the claim is refused before anything else is checked
    let r = s.create_benchmark_as(req(json!({"benchmark_id": "frontier-spec-ab", "official_scorer": "overall_pass_rate"})), Some("ana")).await.unwrap();
    assert_eq!(code(&r), "already_owned", "{r}");
    assert_eq!(r["details"], json!({"benchmark_id": "frontier-spec-ab", "owner": "duane"}));
    assert_eq!(s.db.benchmark_owner("frontier-spec-ab").unwrap(), Some(Some("duane".into())));
    assert_eq!(s.db.get_benchmark("frontier-spec-ab").unwrap().unwrap().official_scorer, "jeffreys_net_bits");
    // the owner too: create never overwrites
    let r = s.create_benchmark_as(req(bench("frontier-spec-ab")), Some("duane")).await.unwrap();
    assert_eq!(code(&r), "already_owned", "{r}");
}

#[tokio::test]
async fn only_the_owner_of_a_benchmark_can_change_it() {
    let s = world().await;
    let id = "frontier-spec-ab";
    let r = s.set_benchmark_status_as(id, req(json!({"status": "quarantined", "reason": "I dislike it"})), Some("ana")).unwrap();
    assert_eq!(code(&r), "not_owner", "{r}");
    assert_eq!(r["details"], json!({"benchmark_id": id, "owner": "duane", "caller": "ana"}));
    assert_eq!(status_of(&s, id), "active");
}

#[tokio::test]
async fn every_benchmark_setting_is_owner_only() {
    let s = world().await;
    let id = "frontier-spec-ab";
    let ana = Some("ana");
    let refusals = [
        s.create_benchmark_version_as(id, req(json!({"version": "v2", "reason": "redesign"})), ana).unwrap(),
        s.register_scorer_as(id, req(json!({"scorer_id": "oracle_pass_rate"})), ana).await.unwrap(),
        s.set_official_scorer_as(id, req(json!({"scorer_id": "hidden_s_test"})), ana).await.unwrap(),
        s.set_measurement_class_as(id, req(json!({"measurement_class": "continuous"})), ana).unwrap(),
        s.set_control_type_as(id, req(json!({"control_type": "deterministic"})), ana).unwrap(),
        s.set_inference_engine_as(id, req(json!({"inference_engine": "hodges_lehmann"})), ana).unwrap(),
        s.set_benchmark_delta_min_as(id, req(json!({"delta_min": 0.1})), ana).unwrap(),
    ];
    for r in &refusals {
        assert_eq!((code(r), r["details"]["owner"].as_str()), ("not_owner", Some("duane")), "{r}");
    }
    let b = s.db.get_benchmark(id).unwrap().unwrap();
    assert_eq!((b.current_version.as_str(), b.official_scorer.as_str()), ("v1", "jeffreys_net_bits"));
    assert_eq!(s.db.get_control_type(id).unwrap(), "stochastic");
    assert_eq!(s.db.get_inference_engine(id).unwrap(), "welch_t");
    assert_eq!(s.db.get_delta_min(id).unwrap(), None);
    assert!(s.db.get_scorer(id, "oracle_pass_rate").unwrap().is_none());
    // the owner may change every one of them
    let duane = Some("duane");
    assert_eq!(s.set_control_type_as(id, req(json!({"control_type": "deterministic"})), duane).unwrap()["control_type"], "deterministic");
    assert_eq!(s.set_benchmark_delta_min_as(id, req(json!({"delta_min": 0.1})), duane).unwrap()["delta_min"], 0.1);
    let r = s.set_benchmark_status_as(id, req(json!({"status": "quarantined", "reason": "flawed spec"})), duane).unwrap();
    assert_eq!(r["status"], "quarantined", "{r}");
    let r = s.create_benchmark_version_as(id, req(json!({"version": "v2", "reason": "redesign"})), duane).unwrap();
    assert_eq!(r["current_version"], "v2", "{r}");
}

// ---- 3. Opening a research question ----

#[tokio::test]
async fn anyone_creates_an_open_research_question_and_owns_it() {
    let s = world().await;
    let r = s.create_question_as(req(json!({"question_id": "Q-LIT", "title": "Can an agent find the relevant literature?"})), Some("ana")).unwrap();
    assert_eq!((r["ok"].as_bool(), r["owner"].as_str(), r["question_id"].as_str()), (Some(true), Some("ana"), Some("Q-LIT")), "{r}");
    assert_eq!(s.db.question_owner("Q-LIT").unwrap(), Some(Some("ana".into())));
}

#[tokio::test]
async fn a_second_claim_on_an_existing_question_id_is_refused() {
    let s = world().await;
    let r = s.create_question_as(req(json!({"question_id": "Q-SPEC", "title": "mine", "overwrite": true})), Some("kim")).unwrap();
    assert_eq!(code(&r), "already_owned", "{r}");
    assert_eq!(r["details"], json!({"question_id": "Q-SPEC", "owner": "duane"}));
    assert_eq!(s.db.question_owner("Q-SPEC").unwrap(), Some(Some("duane".into())));
    assert_eq!(s.db.get_question("Q-SPEC").unwrap().unwrap().title, "Spec fidelity");
}

#[tokio::test]
async fn a_question_cannot_be_created_with_a_benchmark_that_does_not_exist() {
    let s = world().await;
    let r = s.create_question_as(req(json!({"question_id": "Q-LIT", "title": "x", "benchmark_ids": ["nope"]})), Some("ana")).unwrap();
    assert_eq!((code(&r), r["details"]["unknown"].clone()), ("unknown_benchmark", json!(["nope"])), "{r}");
    assert!(s.db.get_question("Q-LIT").unwrap().is_none());
}

/// Q-LIT, ana's, linking duane's frontier-spec-ab.
async fn with_q_lit() -> LedgerService {
    let s = world().await;
    s.create_question_as(req(json!({"question_id": "Q-LIT", "title": "Can an agent find the relevant literature?"})), Some("ana")).unwrap();
    let r = s.set_question_links_as("Q-LIT", req(json!({"benchmark_ids": ["frontier-spec-ab"]})), Some("ana")).unwrap();
    assert_eq!((r["ok"].as_bool(), r["benchmark_ids"].clone()), (Some(true), json!(["frontier-spec-ab"])), "{r}");
    s
}

#[tokio::test]
async fn the_question_owner_decides_which_benchmarks_are_in_the_question() {
    let s = with_q_lit().await;
    // without duane agreeing: he still owns the benchmark
    assert_eq!(s.db.list_question_benchmarks("Q-LIT").unwrap(), vec!["frontier-spec-ab"]);
    assert_eq!(s.db.benchmark_owner("frontier-spec-ab").unwrap(), Some(Some("duane".into())));
}

#[tokio::test]
async fn a_benchmark_that_does_not_exist_is_refused_by_name() {
    let s = with_q_lit().await;
    let r = s.set_question_links_as("Q-LIT", req(json!({"benchmark_ids": ["nope"]})), Some("ana")).unwrap();
    assert_eq!(code(&r), "unknown_benchmark", "{r}");
    assert_eq!(r["details"], json!({"unknown": ["nope"]}));
    assert_eq!(s.db.list_question_benchmarks("Q-LIT").unwrap(), vec!["frontier-spec-ab"]);
}

#[tokio::test]
async fn the_question_owner_picks_the_baseline_and_the_scoring_metric() {
    let s = with_q_lit().await;
    let r = s.configure_question("Q-LIT", req(json!({"benchmark_id": "frontier-spec-ab", "scorer_id": "hidden_s_test",
        "baseline": {"arm": "CONTROL", "model": HYDROGEN}})), Some("ana")).unwrap();
    assert_eq!(r, json!({"ok": true, "applied": true, "question_id": "Q-LIT",
        "baseline": {"arm": "CONTROL", "model": HYDROGEN}, "scoring": {"frontier-spec-ab": "hidden_s_test"}}));
    // a configure without a baseline keeps it
    let r = s.configure_question("Q-LIT", req(json!({"benchmark_id": "frontier-spec-ab", "scorer_id": "jeffreys_net_bits"})), Some("ana")).unwrap();
    assert_eq!((r["baseline"]["model"].as_str(), r["scoring"]["frontier-spec-ab"].as_str()), (Some(HYDROGEN), Some("jeffreys_net_bits")), "{r}");
}

#[tokio::test]
async fn a_metric_must_be_registered_on_the_benchmark_first_by_its_owner() {
    let s = with_q_lit().await;
    let r = s.configure_question("Q-LIT", req(json!({"benchmark_id": "frontier-spec-ab", "scorer_id": "oracle_pass_rate"})), Some("ana")).unwrap();
    assert_eq!(code(&r), "scorer_not_registered", "{r}");
    assert_eq!(r["details"]["owner"], "duane");
    assert_eq!(r["details"]["registered"], json!(["hidden_s_test", "jeffreys_net_bits", "log_gap_score"]));
    assert!(s.db.question_config("Q-LIT").unwrap().1.is_empty(), "the ranking stays as it was");
}

#[tokio::test]
async fn configure_refuses_a_benchmark_the_question_does_not_link() {
    let s = with_q_lit().await;
    s.create_benchmark_as(req(bench("lit-recall")), Some("kim")).await.unwrap();
    for bid in ["lit-recall", "nope"] {
        let r = s.configure_question("Q-LIT", req(json!({"benchmark_id": bid, "scorer_id": "jeffreys_net_bits"})), Some("ana")).unwrap();
        assert_eq!(code(&r), "unknown_benchmark", "{r}");
        assert_eq!(r["details"], json!({"question_id": "Q-LIT", "benchmarks": ["frontier-spec-ab"]}));
    }
}

#[tokio::test]
async fn unlinking_a_benchmark_drops_the_questions_metric_for_it() {
    let s = with_q_lit().await;
    s.create_benchmark_as(req(bench("lit-recall")), Some("kim")).await.unwrap();
    s.set_question_links_as("Q-LIT", req(json!({"benchmark_ids": ["frontier-spec-ab", "lit-recall"]})), Some("ana")).unwrap();
    for bid in ["frontier-spec-ab", "lit-recall"] {
        s.configure_question("Q-LIT", req(json!({"benchmark_id": bid, "scorer_id": "jeffreys_net_bits"})), Some("ana")).unwrap();
    }
    // relinking keeps the metric of a benchmark that stays; the dropped one loses it
    s.set_question_links_as("Q-LIT", req(json!({"benchmark_ids": ["lit-recall"]})), Some("ana")).unwrap();
    let scoring = s.db.question_config("Q-LIT").unwrap().1;
    assert_eq!(serde_json::to_value(scoring).unwrap(), json!({"lit-recall": "jeffreys_net_bits"}));
}

#[tokio::test]
async fn a_benchmark_owner_cannot_put_the_benchmark_into_someone_elses_question() {
    let s = world().await;
    s.create_benchmark_as(req(bench("lossy-dna")), Some("duane")).await.unwrap();
    let r = s.set_question_links_as("Q-REASON", req(json!({"benchmark_ids": ["frontier-spec-ab", "lossy-dna"]})), Some("duane")).unwrap();
    assert_eq!(code(&r), "not_owner", "{r}");
    assert_eq!(r["details"], json!({"question_id": "Q-REASON", "owner": "ana", "caller": "duane"}));
    assert_eq!(s.db.list_question_benchmarks("Q-REASON").unwrap(), vec!["frontier-spec-ab"]);
}

#[tokio::test]
async fn only_the_question_owner_changes_its_baseline() {
    let s = world().await;
    let r = s.configure_question("Q-REASON", req(json!({"benchmark_id": "frontier-spec-ab", "scorer_id": "jeffreys_net_bits",
        "baseline": {"arm": "CONTROL", "model": "gpt-6-luna"}})), Some("duane")).unwrap();
    assert_eq!((code(&r), r["details"]["owner"].as_str()), ("not_owner", Some("ana")), "{r}");
    assert_eq!(s.db.question_config("Q-REASON").unwrap().0.unwrap().model, HYDROGEN);
}

#[tokio::test]
async fn an_unknown_question_is_refused_by_name() {
    let s = world().await;
    let r = s.set_question_links_as("Q-NOPE", req(json!({"benchmark_ids": []})), Some("ana")).unwrap();
    assert_eq!((code(&r), r["details"].clone()), ("unknown_question", json!({"question_id": "Q-NOPE"})), "{r}");
    let r = s.configure_question("Q-NOPE", req(json!({"benchmark_id": "frontier-spec-ab", "scorer_id": "jeffreys_net_bits"})), None).unwrap();
    assert_eq!(code(&r), "unknown_question", "{r}");
}

// ---- auth off: every guard passes, as before multi-user ----

#[tokio::test]
async fn with_auth_off_every_guard_passes_as_today() {
    let s = world().await;
    // create_question: same title is idempotent, overwrite replaces, nothing is refused
    let r = s.create_question_as(req(json!({"question_id": "Q-SPEC", "title": "Spec fidelity"})), None).unwrap();
    assert!(r.get("ok").is_none() && r.get("owner").is_none(), "auth-off output unchanged: {r}");
    let r = s.create_question_as(req(json!({"question_id": "Q-SPEC", "title": "Renamed", "overwrite": true})), None).unwrap();
    assert_eq!(r["title"], "Renamed");
    // create_benchmark upserts an existing id
    let mut b = bench("frontier-spec-ab");
    b["description"] = json!("updated");
    let r = s.create_benchmark_as(req(b), None).await.unwrap();
    assert!(r.get("owner").is_none(), "{r}");
    assert_eq!(s.db.get_benchmark("frontier-spec-ab").unwrap().unwrap().description, "updated");
    // owners do not matter: links (any id, as today), configuration and benchmark settings all apply
    let r = s.set_question_links_as("Q-REASON", req(json!({"benchmark_ids": ["frontier-spec-ab", "not-yet-registered"]})), None).unwrap();
    assert_eq!(r["benchmark_ids"], json!(["frontier-spec-ab", "not-yet-registered"]), "{r}");
    let r = s.configure_question("Q-REASON", req(json!({"benchmark_id": "frontier-spec-ab", "scorer_id": "hidden_s_test"})), None).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    let r = s.set_benchmark_status_as("frontier-spec-ab", req(json!({"status": "quarantined", "reason": "flawed"})), None).unwrap();
    assert_eq!(r["status"], "quarantined", "{r}");
    // the owners on record are untouched
    assert_eq!(s.db.question_owner("Q-REASON").unwrap(), Some(Some("ana".into())));
    assert_eq!(s.db.benchmark_owner("frontier-spec-ab").unwrap(), Some(Some("duane".into())));
}
