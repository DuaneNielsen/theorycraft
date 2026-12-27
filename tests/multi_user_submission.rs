//! Submission and certification (multi-user step E). Each test mirrors a scene
//! of the rehearsal sim (emcp-results.sim.js, worlds 2-4): anyone submits theories and runs (a run
//! of someone else's theory is labelled reproduced_by its submitter), every run starts uncertified, and only the
//! benchmark's owner certifies it, once. The code a benchmark, scorer or run names must exist on GitHub: the check is
//! the `CodeHost` trait, stubbed here as the sim's `s.github` (never GitHub itself). The caller is what the v2 handlers
//! pass (`caller_of`): Some(subject) signed in, None with auth off, where nothing is required or checked.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use emcp_ledger::github::CodeHost;
use emcp_ledger::models::{LedgerResult, RunProvenance};
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

/// The sim's GitHub: repo -> commits. Counts the existence checks it answers.
struct StubGitHub {
    repos: HashMap<&'static str, Vec<&'static str>>,
    calls: AtomicUsize,
}

impl CodeHost for StubGitHub {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let found = self.repos.get(repo).is_some_and(|c| commit.is_none_or(|x| c.contains(&x)));
        Box::pin(async move { Ok(found) })
    }
}

fn github() -> Arc<StubGitHub> {
    Arc::new(StubGitHub {
        repos: HashMap::from([
            ("acme/bench-frontier-spec-ab", vec!["seed"]),
            ("acme/scorers", vec!["9c8d7e6"]),
            ("ana/th-300", vec!["b4d1e5f"]),
            ("kim/ctrl", vec!["c0ffee"]),
            ("kim/th-201", vec!["a1b2c3d"]),
            ("kim/bench-lit-recall", vec![]),
        ]),
        calls: AtomicUsize::new(0),
    })
}

fn req<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn code(v: &Value) -> &str {
    v["code"].as_str().unwrap_or("")
}

/// A code refusal's details without the how-to every one carries (asserted present; its content: tests/run_code_required.rs).
fn sans_how_to(r: &Value) -> Value {
    let mut d = r["details"].clone();
    assert!(d["how_to"]["message"].as_str().is_some_and(|m| m.contains("submitting-runs")), "no how_to: {r}");
    d.as_object_mut().unwrap().remove("how_to");
    d
}

fn bench(id: &str, repo: &str) -> Value {
    json!({"benchmark_id": id, "type": "spec_fidelity", "measurement_class": "binary_battery",
           "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
           "github_repo": repo})
}

fn outcomes() -> Value {
    json!([{"item_id": "vis_01_parse", "split": "visible", "category": "parser", "status": "passed"},
           {"item_id": "hid_01_dag", "split": "hidden", "category": "graph", "status": "passed"}])
}

fn run(id: &str, theory: &str, repo: &str, commit: &str) -> Value {
    json!({"run_id": id, "benchmark_id": "frontier-spec-ab", "theory_id": theory, "code_ref": {"repo": repo, "commit": commit},
           "tokens": 90000, "agent_time_s": 140, "outcomes": outcomes()})
}

fn prov(s: &LedgerService, run_id: &str) -> RunProvenance {
    s.db.run_provenance(run_id).unwrap().unwrap_or_else(|| panic!("no run {run_id}"))
}

/// The sim's multi-user seed: duane owns frontier-spec-ab and Q-SPEC; ana owns Q-REASON (which includes duane's
/// benchmark) and submitted TH-300 with two uncertified runs; kim has an uncertified control run on frontier-spec-ab.
async fn world() -> (LedgerService, Arc<StubGitHub>) {
    let gh = github();
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let s = LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
        .with_code_host(gh.clone());
    let r = s.create_benchmark_as(req(bench("frontier-spec-ab", "acme/bench-frontier-spec-ab")), Some("duane")).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
    s.create_question_as(req(json!({"question_id": "Q-SPEC", "title": "Typed spec", "benchmark_ids": ["frontier-spec-ab"]})), Some("duane")).unwrap();
    s.create_question_as(req(json!({"question_id": "Q-REASON", "title": "Self-checking", "benchmark_ids": ["frontier-spec-ab"]})), Some("ana")).unwrap();
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-300", "name": "Chain-of-verification", "question_id": "Q-REASON"})), Some("ana")).await.unwrap();
    assert_eq!(r["submitted_by"], "ana", "{r}");
    for id in ["ana-1", "ana-2"] {
        let r = s.submit_run_as(req(run(id, "TH-300", "ana/th-300", "b4d1e5f")), Some("ana")).await.unwrap();
        assert_eq!(r["ok"], true, "{r}");
    }
    let r = s.submit_run_as(req(json!({"run_id": "kim-ctrl-0", "control": true, "benchmark_id": "frontier-spec-ab",
        "code_ref": {"repo": "kim/ctrl", "commit": "c0ffee"}, "outcomes": outcomes()})), Some("kim")).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
    gh.calls.store(0, Ordering::SeqCst);
    (s, gh)
}

// ---- 2. Creating a benchmark: its code is on GitHub ----

#[tokio::test]
async fn a_new_benchmark_records_the_github_repo_that_holds_its_code() {
    let (s, gh) = world().await;
    let r = s.create_benchmark_as(req(bench("lit-recall", "kim/bench-lit-recall")), Some("kim")).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r["owner"].as_str(), r["github_repo"].as_str()), (Some(true), Some("kim"), Some("kim/bench-lit-recall")), "{r}");
    assert_eq!(s.db.benchmark_github_repo("lit-recall").unwrap().as_deref(), Some("kim/bench-lit-recall"));
    assert_eq!(gh.calls.load(Ordering::SeqCst), 1, "one GitHub call");
}

#[tokio::test]
async fn a_benchmark_naming_a_repo_that_is_not_on_github_is_refused_and_nothing_is_created() {
    let (s, _) = world().await;
    let r = s.create_benchmark_as(req(bench("lit-recall-2", "kim/bench-lit-recall-2")), Some("kim")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!(sans_how_to(&r), json!({"repo": "kim/bench-lit-recall-2", "commit": null}));
    assert!(s.db.get_benchmark("lit-recall-2").unwrap().is_none());
}

#[tokio::test]
async fn a_new_benchmark_may_start_with_no_code_or_name_its_repo_with_no_commit() {
    let (s, gh) = world().await;
    // no code at all: the benchmark starts from an idea, and its code is attached later
    let mut b = bench("lit-idea", "");
    b.as_object_mut().unwrap().remove("github_repo");
    let r = s.create_benchmark_as(req(b), Some("kim")).await.unwrap();
    assert_eq!(r["owner"], "kim", "{r}");
    assert!(r["code_ref"].is_null(), "{r}");
    assert!(s.db.get_benchmark("lit-idea").unwrap().is_some());
    // a code_ref that names no repo says nothing
    let mut b = bench("lit-recall", "");
    b.as_object_mut().unwrap().remove("github_repo");
    b["code_ref"] = json!({"commit": "c0ffee"});
    let r = s.create_benchmark_as(req(b.clone()), Some("kim")).await.unwrap();
    assert_eq!((code(&r), r["details"]["field"].as_str()), ("FIELD_REQUIRED", Some("code_ref")), "{r}");
    assert!(s.db.get_benchmark("lit-recall").unwrap().is_none());
    assert_eq!(gh.calls.load(Ordering::SeqCst), 0);
    // the repo alone is enough, and it is checked
    b["code_ref"] = json!({"repo": "kim/bench-lit-recall"});
    let r = s.create_benchmark_as(req(b), Some("kim")).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r["github_repo"].as_str()), (Some(true), Some("kim/bench-lit-recall")), "{r}");
    assert_eq!(gh.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_repo_on_a_host_that_is_not_configured_is_refused() {
    let (s, gh) = world().await;
    // no code host is configured here, so the GitLab is as unknown as any other host
    let r = s.create_benchmark_as(req(bench("lit-recall", "http://forge:8929/acme/monorepo")), Some("kim")).await.unwrap();
    assert_eq!(code(&r), "code_host_unsupported", "{r}");
    assert_eq!(sans_how_to(&r), json!({"repo": "http://forge:8929/acme/monorepo", "commit": null, "host": "forge:8929", "supported": ["GitHub"]}));
    assert!(s.db.get_benchmark("lit-recall").unwrap().is_none());
    assert_eq!(gh.calls.load(Ordering::SeqCst), 0, "nothing is asked of an unknown host");
    // whoever only guessed the host is told how to name the repo on GitHub, which is still not asked
    let mut b = bench("lit-recall", "");
    b.as_object_mut().unwrap().remove("github_repo");
    b["code_ref"] = json!({"repo": "kim/bench-lit-recall", "host": "forge"});
    let r = s.create_benchmark_as(req(b), Some("kim")).await.unwrap();
    assert_eq!(code(&r), "code_host_unsupported", "{r}");
    assert!(r["reason"].as_str().unwrap().contains("If you mean kim/bench-lit-recall on GitHub, send the same code_ref without host"), "{r}");
    assert_eq!(gh.calls.load(Ordering::SeqCst), 0);
}

// ---- register_scorer: direction, unit and plugin code ----

fn jeffreys() -> Value {
    json!({"scorer_id": "hidden_s_test", "direction": "higher", "unit": "fraction",
           "code_ref": {"repo": "acme/scorers", "commit": "9c8d7e6", "path": "hidden_s_test.mjs"},
           "description": "hidden-split pass rate"})
}

#[tokio::test]
async fn the_owner_registers_a_scorer_with_its_unit_and_plugin_code() {
    let (s, gh) = world().await;
    let r = s.register_scorer_as("frontier-spec-ab", req(jeffreys()), Some("duane")).await.unwrap();
    assert_eq!(r["code_ref"], json!({"repo": "acme/scorers", "commit": "9c8d7e6", "path": "hidden_s_test.mjs",
        "url": "https://github.com/acme/scorers/tree/9c8d7e6/hidden_s_test.mjs"}), "{r}");
    let x = s.db.get_scorer("frontier-spec-ab", "hidden_s_test").unwrap().unwrap();
    assert_eq!(x.unit, "fraction");
    assert_eq!(s.db.scorer_code_ref("frontier-spec-ab", "hidden_s_test").unwrap().unwrap().commit, "9c8d7e6");
    assert_eq!(s.db.get_benchmark("frontier-spec-ab").unwrap().unwrap().official_scorer, "jeffreys_net_bits", "official unchanged");
    assert_eq!(gh.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_scorer_needs_its_unit_and_code_ref_when_signed_in() {
    let (s, _) = world().await;
    let mut no_unit = jeffreys();
    no_unit.as_object_mut().unwrap().remove("unit");
    assert_eq!(s.register_scorer_as("frontier-spec-ab", req(no_unit), Some("duane")).await.unwrap_err().message(), "unit is required");
    for bad in [json!(null), json!({"commit": "9c8d7e6", "path": "x.mjs"}), json!({"repo": "acme/scorers", "path": "x.mjs"})] {
        let mut b = jeffreys();
        b["code_ref"] = bad;
        let r = s.register_scorer_as("frontier-spec-ab", req(b), Some("duane")).await.unwrap();
        assert_eq!((code(&r), r["details"]["field"].as_str()), ("FIELD_REQUIRED", Some("code_ref")), "{r}");
        assert!(r["reason"].as_str().unwrap().starts_with("code_ref {repo, commit, path?} is required"), "{r}");
    }
    assert!(s.db.get_scorer("frontier-spec-ab", "hidden_s_test").unwrap().is_none());
    // the path is optional: a plugin that is its whole repo cites the repo and commit alone
    let mut b = jeffreys();
    b["code_ref"] = json!({"repo": "acme/scorers", "commit": "9c8d7e6"});
    let r = s.register_scorer_as("frontier-spec-ab", req(b), Some("duane")).await.unwrap();
    assert_eq!(r["code_ref"]["path"], Value::Null, "{r}");
    assert!(s.db.get_scorer("frontier-spec-ab", "hidden_s_test").unwrap().is_some());
}

#[tokio::test]
async fn a_scorer_whose_code_is_not_on_github_is_refused_and_not_registered() {
    let (s, _) = world().await;
    let mut b = jeffreys();
    b["code_ref"]["commit"] = json!("deadbee");
    let r = s.register_scorer_as("frontier-spec-ab", req(b), Some("duane")).await.unwrap();
    assert_eq!((code(&r), sans_how_to(&r)), ("code_not_found", json!({"repo": "acme/scorers", "commit": "deadbee"})), "{r}");
    assert!(s.db.get_scorer("frontier-spec-ab", "hidden_s_test").unwrap().is_none());
}

// ---- 2. Control runs ----

#[tokio::test]
async fn anyone_submits_a_control_run_on_a_benchmark_and_it_starts_uncertified() {
    let (s, gh) = world().await;
    let r = s.submit_run_as(req(json!({"run_id": "kim-ctrl-1", "control": true, "benchmark_id": "frontier-spec-ab",
        "code_ref": {"repo": "kim/ctrl", "commit": "c0ffee"}, "outcomes": outcomes()})), Some("kim")).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r["control"].as_bool(), r["certification"].as_str()), (Some(true), Some(true), Some("uncertified")), "{r}");
    assert!(r.get("reproduced_by").is_none(), "{r}");
    let run = s.db.get_run("kim-ctrl-1").unwrap().unwrap();
    assert_eq!((run.arm.as_str(), run.theory_id.as_deref(), run.status.as_str()), ("CONTROL", None, "ok"));
    let p = prov(&s, "kim-ctrl-1");
    assert_eq!((p.submitted_by.as_deref(), p.code_repo.as_deref(), p.code_commit.as_deref()), (Some("kim"), Some("kim/ctrl"), Some("c0ffee")));
    assert_eq!(p.certified_by, None);
    assert_eq!(gh.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn once_the_benchmark_owner_certifies_a_control_it_is_certified_with_the_note() {
    let (s, _) = world().await;
    let mut r = s.certify_run("kim-ctrl-0", req(json!({"note": "read the harness config"})), Some("duane")).unwrap();
    // the answer names every question whose certified view the run now counts in
    let counts_in = r.as_object_mut().unwrap().remove("counts_in").unwrap();
    let mut questions: Vec<&str> = counts_in.as_array().unwrap().iter().filter_map(|q| q["question_id"].as_str()).collect();
    questions.sort();
    assert_eq!(questions, ["Q-REASON", "Q-SPEC"], "{counts_in}");
    assert_eq!(r, json!({"ok": true, "applied": true, "run_id": "kim-ctrl-0", "certification": "certified",
                         "certified_by": "duane", "note": "read the harness config"}));
    let p = prov(&s, "kim-ctrl-0");
    assert_eq!((p.certified_by.as_deref(), p.certification_note.as_deref()), (Some("duane"), Some("read the harness config")));
    assert!(p.certified_at.is_some());
}

// ---- 4. Adding a theory to a question and tracking progress ----

#[tokio::test]
async fn anyone_submits_a_theory_and_as_many_runs_as_they_like() {
    let (s, gh) = world().await;
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-201", "name": "Schema-first prompting", "question_id": "Q-SPEC"})), Some("kim")).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r["theory_id"].as_str(), r["submitted_by"].as_str()), (Some(true), Some("TH-201"), Some("kim")), "{r}");
    // the question is its first link
    let th = s.db.get_theory("TH-201").unwrap().unwrap();
    assert_eq!((th.owner_question_id.as_deref(), th.status.as_str()), (Some("Q-SPEC"), "testing"));
    assert_eq!(s.db.questions_of_theory("TH-201", th.owner_question_id.as_deref()).unwrap(), vec!["Q-SPEC"]);
    for id in ["kim-1", "kim-2", "kim-3"] {
        let r = s.submit_run_as(req(run(id, "TH-201", "kim/th-201", "a1b2c3d")), Some("kim")).await.unwrap();
        assert_eq!((r["ok"].as_bool(), r["certification"].as_str()), (Some(true), Some("uncertified")), "{r}");
        assert!(r.get("reproduced_by").is_none(), "her own theory is not a reproduction: {r}");
        let run = s.db.get_run(id).unwrap().unwrap();
        assert_eq!((run.arm.as_str(), run.theory_id.as_deref()), ("TH-201", Some("TH-201")));
        assert_eq!(run.tags["question"], "Q-SPEC", "tags.question defaults to the theory's question");
        assert_eq!(prov(&s, id).certified_by, None);
    }
    assert_eq!(gh.calls.load(Ordering::SeqCst), 3, "one GitHub call per run");
}

#[tokio::test]
async fn a_run_whose_commit_is_not_on_github_is_refused_and_not_recorded() {
    let (s, _) = world().await;
    s.submit_theory_as(req(json!({"theory_id": "TH-201", "name": "Schema-first prompting", "question_id": "Q-SPEC"})), Some("kim")).await.unwrap();
    let r = s.submit_run_as(req(run("kim-4", "TH-201", "kim/th-201", "deadbee")), Some("kim")).await.unwrap();
    assert_eq!(code(&r), "code_not_found", "{r}");
    assert_eq!(sans_how_to(&r), json!({"repo": "kim/th-201", "commit": "deadbee"}));
    assert!(s.db.get_run("kim-4").unwrap().is_none());
}

#[tokio::test]
async fn a_run_needs_its_code_ref_when_signed_in() {
    let (s, gh) = world().await;
    for bad in [json!(null), json!({"repo": "ana/th-300"}), json!({"commit": "b4d1e5f"})] {
        let mut b = run("kim-r1", "TH-300", "", "");
        b["code_ref"] = bad;
        let r = s.submit_run_as(req(b), Some("kim")).await.unwrap();
        assert_eq!((code(&r), r["details"]["field"].as_str()), ("FIELD_REQUIRED", Some("code_ref")), "{r}");
        assert!(r["reason"].as_str().unwrap().starts_with("code_ref {repo, commit, path?} is required"), "{r}");
    }
    assert!(s.db.get_run("kim-r1").unwrap().is_none());
    assert_eq!(gh.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn anyone_can_rerun_someone_elses_theory_and_the_run_is_labelled_a_reproduction() {
    let (s, _) = world().await;
    let r = s.submit_run_as(req(run("kim-r1", "TH-300", "ana/th-300", "b4d1e5f")), Some("kim")).await.unwrap();
    assert_eq!((r["reproduced_by"].as_str(), r["theory_submitted_by"].as_str(), r["certification"].as_str()),
               (Some("kim"), Some("ana"), Some("uncertified")), "{r}");
    let p = prov(&s, "kim-r1");
    assert_eq!((p.submitted_by.as_deref(), p.reproduced_by.as_deref(), p.certified_by), (Some("kim"), Some("kim"), None));
    assert_eq!(prov(&s, "ana-1").reproduced_by, None, "ana's own runs are not reproductions");
}

#[tokio::test]
async fn the_owner_of_a_question_cannot_certify_runs_on_someone_elses_benchmark() {
    let (s, _) = world().await;
    let r = s.certify_run("ana-1", req(json!({"note": "looks fine to me"})), Some("ana")).unwrap();
    assert_eq!(code(&r), "not_owner", "{r}");
    assert_eq!(r["details"], json!({"benchmark_id": "frontier-spec-ab", "owner": "duane", "caller": "ana"}));
    assert_eq!(prov(&s, "ana-1").certified_by, None);
}

#[tokio::test]
async fn the_question_owner_reproduces_a_strong_uncertified_theory_then_certifies_it() {
    let (s, _) = world().await;
    let r = s.submit_run_as(req(run("duane-r1", "TH-300", "ana/th-300", "b4d1e5f")), Some("duane")).await.unwrap();
    assert_eq!(r["reproduced_by"], "duane", "{r}");
    for (id, note) in [("ana-1", "reproduced as duane-r1"), ("ana-2", "reproduced as duane-r1"), ("duane-r1", "my own rerun of b4d1e5f")] {
        let r = s.certify_run(id, req(json!({"note": note})), Some("duane")).unwrap();
        assert_eq!((r["certification"].as_str(), r["certified_by"].as_str()), (Some("certified"), Some("duane")), "{r}");
        let p = prov(&s, id);
        assert_eq!((p.certified_by.as_deref(), p.certification_note.as_deref()), (Some("duane"), Some(note)));
    }
}

#[tokio::test]
async fn a_run_is_certified_once() {
    let (s, _) = world().await;
    s.certify_run("ana-1", req(json!({"note": "reproduced as duane-r1"})), Some("duane")).unwrap();
    let r = s.certify_run("ana-1", req(json!({})), Some("duane")).unwrap();
    assert_eq!(code(&r), "already_certified", "{r}");
    assert_eq!(r["details"], json!({"run_id": "ana-1", "certified_by": "duane"}));
    assert_eq!(prov(&s, "ana-1").certification_note.as_deref(), Some("reproduced as duane-r1"), "the first note stays");
}

// ---- refusals: ids are never overwritten ----

#[tokio::test]
async fn a_theory_or_run_id_that_exists_is_refused_never_overwritten() {
    let (s, gh) = world().await;
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-300", "name": "mine now", "question_id": "Q-SPEC"})), Some("kim")).await.unwrap();
    assert_eq!((code(&r), r["details"].clone()), ("already_exists", json!({"theory_id": "TH-300"})), "{r}");
    assert_eq!(s.db.get_theory("TH-300").unwrap().unwrap().name, "Chain-of-verification");
    assert_eq!(s.db.theory_submitted_by("TH-300").unwrap().as_deref(), Some("ana"));
    // the same run again (same identity, which record_run would upsert) and a control over a theory run
    let r = s.submit_run_as(req(run("ana-1", "TH-300", "ana/th-300", "b4d1e5f")), Some("ana")).await.unwrap();
    assert_eq!((code(&r), r["details"].clone()), ("already_exists", json!({"run_id": "ana-1"})), "{r}");
    let r = s.submit_run_as(req(json!({"run_id": "ana-2", "control": true, "benchmark_id": "frontier-spec-ab",
        "code_ref": {"repo": "kim/ctrl", "commit": "c0ffee"}})), Some("kim")).await.unwrap();
    assert_eq!(code(&r), "already_exists", "{r}");
    assert_eq!(s.db.get_run("ana-2").unwrap().unwrap().arm, "TH-300");
    assert_eq!(gh.calls.load(Ordering::SeqCst), 0, "refused before the GitHub call");
}

#[tokio::test]
async fn a_theory_needs_a_question_that_exists() {
    let (s, _) = world().await;
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-201", "name": "x", "question_id": "Q-NOPE"})), Some("kim")).await.unwrap();
    assert_eq!((code(&r), r["details"].clone()), ("unknown_question", json!({"question_id": "Q-NOPE"})), "{r}");
    assert!(s.db.get_theory("TH-201").unwrap().is_none());
}

#[tokio::test]
async fn a_run_names_a_theory_or_is_a_control_never_both() {
    let (s, _) = world().await;
    let mut both = run("kim-x", "TH-300", "ana/th-300", "b4d1e5f");
    both["control"] = json!(true);
    assert!(s.submit_run_as(req(both), Some("kim")).await.unwrap_err().message().contains("takes no theory_id"));
    let mut neither = run("kim-x", "", "ana/th-300", "b4d1e5f");
    neither.as_object_mut().unwrap().remove("theory_id");
    assert!(s.submit_run_as(req(neither), Some("kim")).await.unwrap_err().message().starts_with("theory_id is required"));
    let e = s.submit_run_as(req(run("kim-x", "TH-999", "ana/th-300", "b4d1e5f")), Some("kim")).await.unwrap_err();
    assert_eq!(e.message(), "unknown theory: TH-999");
}

// ---- auth off: nothing is required or checked ----

#[tokio::test]
async fn with_auth_off_submissions_need_no_code_and_nothing_is_checked() {
    let (s, gh) = world().await;
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-400", "name": "local", "question_id": "Q-SPEC"})), None).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r["submitted_by"].clone()), (Some(true), Value::Null), "{r}");
    let mut b = run("local-1", "TH-300", "", "");
    b.as_object_mut().unwrap().remove("code_ref");
    let r = s.submit_run_as(req(b), None).await.unwrap();
    assert_eq!((r["ok"].as_bool(), r.get("reproduced_by")), (Some(true), None), "{r}");
    assert_eq!(prov(&s, "local-1"), RunProvenance::default());
    // a benchmark with a repo GitHub does not have, and a scorer with no unit or code
    let r = s.create_benchmark_as(req(bench("local-bm", "nobody/nothing")), None).await.unwrap();
    assert!(r.get("ok").is_none(), "auth-off output unchanged: {r}");
    let r = s.register_scorer_as("frontier-spec-ab", req(json!({"scorer_id": "hidden_s_test"})), None).await.unwrap();
    assert!(r.get("code_ref").is_none(), "{r}");
    assert_eq!(gh.calls.load(Ordering::SeqCst), 0, "no GitHub call with auth off");
    // the local user certifies
    let r = s.certify_run("local-1", req(json!({})), None).unwrap();
    assert_eq!((r["certified_by"].as_str(), r["note"].clone()), (Some("local"), Value::Null), "{r}");
}

#[tokio::test]
async fn record_run_is_unchanged_by_submission() {
    let (s, _) = world().await;
    let body = json!({"run_id": "rr-1", "benchmark_id": "frontier-spec-ab", "arm": "TH-300", "theory_id": "TH-300", "outcomes": outcomes()});
    let r = s.record_run(req(body.clone())).unwrap();
    assert!(r.get("ok").is_none() && r.get("certification").is_none(), "{r}");
    // record_run's upsert of the same identity still applies
    assert_eq!(s.record_run(req(body)).unwrap()["run_id"], "rr-1");
    assert_eq!(prov(&s, "rr-1"), RunProvenance::default());
}
