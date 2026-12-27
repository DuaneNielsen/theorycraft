//! Certified leaderboards and the controls summary (multi-user step F). Each test
//! mirrors a scene of the rehearsal sim (emcp-results.sim.js, worlds 2, 4 and 5): every run and
//! control ranks by default; each row says how many of its runs the benchmark's owner certified and who reproduced the
//! theory; the baseline's uncertified controls are flagged; `certified_only: true` narrows question_leaderboard,
//! top_theories and the controls summary to certified runs. A certification belongs to the benchmark, so it counts in
//! every question that includes it. get_controls_summary reads one benchmark across every model in one call.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use emcp_ledger::github::CodeHost;
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

/// The sim's GitHub (repo -> commits); never GitHub itself.
struct StubGitHub(HashMap<&'static str, Vec<&'static str>>);

impl CodeHost for StubGitHub {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        let found = self.0.get(repo).is_some_and(|c| commit.is_none_or(|x| c.contains(&x)));
        Box::pin(async move { Ok(found) })
    }
}

fn req<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

const BENCH: &str = "frontier-spec-ab";
const HYDROGEN: &str = "gemini-4-hydrogen-medium";
const ITEMS: [&str; 6] = ["vis_01_parse", "vis_02_lint", "hid_01_dag", "hid_02_fmt", "hid_03_r_before_h", "hid_18_fr202_cycle"];

/// The sim's fsOutcomes: the six frontier-spec-ab items, the named ones failing.
fn fs(failing: &[&str]) -> Value {
    Value::Array(
        ITEMS
            .iter()
            .map(|id| {
                let split = if id.starts_with("vis") { "visible" } else { "hidden" };
                let status = if failing.contains(id) { "failed" } else { "passed" };
                json!({"item_id": id, "split": split, "category": "spec", "status": status})
            })
            .collect(),
    )
}

async fn submit(s: &LedgerService, who: &str, run: Value) {
    let r = s.submit_run_as(req(run), Some(who)).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
}

async fn control(s: &LedgerService, who: &str, id: &str, model: &str, repo: &str, commit: &str, failing: &[&str]) {
    submit(s, who, json!({"run_id": id, "control": true, "benchmark_id": BENCH, "model": model,
        "code_ref": {"repo": repo, "commit": commit}, "outcomes": fs(failing)})).await;
}

async fn theory_run(s: &LedgerService, who: &str, id: &str, theory: &str, repo: &str, commit: &str, failing: &[&str]) {
    submit(s, who, json!({"run_id": id, "benchmark_id": BENCH, "theory_id": theory,
        "code_ref": {"repo": repo, "commit": commit}, "outcomes": fs(failing)})).await;
}

fn certify(s: &LedgerService, who: &str, run_id: &str, note: &str) {
    let r = s.certify_run(run_id, req(json!({"note": note})), Some(who)).unwrap();
    assert_eq!(r["ok"], true, "{r}");
}

/// The sim's multi-user seed on frontier-spec-ab: duane owns the benchmark and Q-SPEC, with three certified controls
/// and three certified theories (TH-093 gain, TH-104 gain, TH-094 harm); ana owns Q-REASON (which includes duane's
/// benchmark) and submitted TH-300 with two uncertified runs, which Q-SPEC links as well; kim has an uncertified control, kim-ctrl-0.
async fn world() -> LedgerService {
    let gh = Arc::new(StubGitHub(HashMap::from([
        ("acme/bench-frontier-spec-ab", vec!["seed"]),
        ("ana/th-300", vec!["b4d1e5f"]),
        ("kim/ctrl", vec!["c0ffee", "b4d1e5f"]),
        ("acme/scorers", vec!["9c8d7e6"]),
    ])));
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let s = LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
        .with_code_host(gh);
    let r = s
        .create_benchmark_as(req(json!({"benchmark_id": BENCH, "type": "spec_fidelity", "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
            "github_repo": "acme/bench-frontier-spec-ab"})), Some("duane"))
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    // The questions rank it by overall pass rate, a scorer its owner registers.
    let r = s
        .register_scorer_as(BENCH, req(json!({"scorer_id": "overall_pass_rate", "direction": "higher", "unit": "fraction",
            "code_ref": {"repo": "acme/scorers", "commit": "9c8d7e6", "path": "overall_pass_rate.mjs"}})), Some("duane"))
        .await
        .unwrap();
    assert_ne!(r["ok"], false, "{r}");
    for (q, who) in [("Q-SPEC", "duane"), ("Q-REASON", "ana")] {
        let r = s.create_question_as(req(json!({"question_id": q, "title": q, "benchmark_ids": [BENCH]})), Some(who)).unwrap();
        assert_eq!(r["ok"], true, "{r}");
        let r = s
            .configure_question(q, req(json!({"benchmark_id": BENCH, "scorer_id": "overall_pass_rate",
                "baseline": {"arm": "CONTROL", "model": HYDROGEN}})), Some(who))
            .unwrap();
        assert_eq!(r["ok"], true, "{r}");
    }
    let seed = "acme/bench-frontier-spec-ab";
    for (i, failing) in [&["hid_03_r_before_h", "hid_18_fr202_cycle"][..], &["hid_01_dag"], &["hid_02_fmt", "hid_03_r_before_h"]].iter().enumerate() {
        let id = format!("fs-ctrl-s{}", i + 1);
        control(&s, "duane", &id, HYDROGEN, seed, "seed", failing).await;
        certify(&s, "duane", &id, "seeded");
    }
    for (tid, name, failing) in [
        ("TH-093", "Typed spec first", &[][..]),
        ("TH-104", "Spec checklist", &["hid_18_fr202_cycle"]),
        ("TH-094", "Prose spec", &["hid_01_dag", "hid_02_fmt", "hid_03_r_before_h", "hid_18_fr202_cycle"]),
    ] {
        let r = s.submit_theory_as(req(json!({"theory_id": tid, "name": name, "question_id": "Q-SPEC"})), Some("duane")).await.unwrap();
        assert_eq!(r["ok"], true, "{r}");
        for k in 1..=3 {
            let id = format!("fs-{}-s{k}", tid.to_lowercase());
            theory_run(&s, "duane", &id, tid, seed, "seed", failing).await;
            certify(&s, "duane", &id, "seeded");
        }
    }
    let r = s.submit_theory_as(req(json!({"theory_id": "TH-300", "name": "Chain-of-verification", "question_id": "Q-REASON"})), Some("ana")).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
    for id in ["ana-1", "ana-2"] {
        theory_run(&s, "ana", id, "TH-300", "ana/th-300", "b4d1e5f", &[]).await;
    }
    // Q-SPEC links ana's theory too, as in the sim's seed
    s.set_question_links("Q-SPEC", req(json!({"theory_ids": ["TH-300"]}))).unwrap();
    control(&s, "kim", "kim-ctrl-0", HYDROGEN, "kim/ctrl", "c0ffee", &["hid_03_r_before_h", "hid_18_fr202_cycle"]).await;
    s
}

fn row<'a>(lb: &'a Value, theory: &str) -> Option<&'a Value> {
    lb["rankings"].as_array().unwrap().iter().find(|r| r["theory_id"] == theory)
}

async fn leaderboard(s: &LedgerService, q: &str, certified_only: bool) -> Value {
    s.question_leaderboard(q, BENCH, certified_only).await.unwrap()
}

// ---- 2. An uncertified control counts by default and is flagged ----

#[tokio::test]
async fn an_uncertified_control_counts_by_default_and_is_flagged() {
    let s = world().await;
    let lb = leaderboard(&s, "Q-SPEC", false).await;
    assert_eq!((lb["control_n"].as_u64(), lb["uncertified_controls"].clone()), (Some(4), json!(["kim-ctrl-0"])), "{lb}");
    assert_eq!((lb["owner"].as_str(), lb["benchmark_owner"].as_str(), lb["certified_only"].as_bool()), (Some("duane"), Some("duane"), Some(false)));
    assert_eq!((lb["scorer_id"].as_str(), lb["baseline"]["model"].as_str()), (Some("overall_pass_rate"), Some(HYDROGEN)));
}

#[tokio::test]
async fn certified_only_narrows_the_baseline_to_certified_controls() {
    let s = world().await;
    let lb = leaderboard(&s, "Q-SPEC", true).await;
    assert_eq!((lb["certified_only"].as_bool(), lb["control_n"].as_u64()), (Some(true), Some(3)), "{lb}");
    assert_eq!(lb["uncertified_controls"], json!([]));
}

#[tokio::test]
async fn once_the_benchmark_owner_certifies_it_the_control_counts_in_the_certified_view_too() {
    let s = world().await;
    certify(&s, "duane", "kim-ctrl-0", "read the harness config");
    let lb = leaderboard(&s, "Q-SPEC", true).await;
    assert_eq!(lb["control_n"], 4, "{lb}");
    assert_eq!(leaderboard(&s, "Q-SPEC", false).await["uncertified_controls"], json!([]));
}

// ---- 4. Every run ranks by default, certified or not ----

#[tokio::test]
async fn every_run_ranks_by_default_and_the_row_says_how_many_are_certified() {
    let s = world().await;
    let lb = leaderboard(&s, "Q-REASON", false).await;
    let th300 = row(&lb, "TH-300").expect("TH-300 ranks on its uncertified runs");
    assert_eq!((th300["n_treatment"].as_u64(), th300["certified_runs"].as_u64()), (Some(2), Some(0)), "{th300}");
    assert_eq!(th300["reproduced_by"], json!([]));
    assert!(row(&lb, "TH-093").is_none(), "duane's theory is Q-SPEC's: sharing the benchmark does not rank it in ana's question");
    assert_eq!((lb["rankings"].as_array().unwrap().len(), th300["rank"].as_u64()), (1, Some(1)), "{lb}");
    assert_eq!((lb["owner"].as_str(), lb["benchmark_owner"].as_str()), (Some("ana"), Some("duane")));
}

#[tokio::test]
async fn certified_only_drops_a_theory_with_no_certified_run() {
    let s = world().await;
    let lb = leaderboard(&s, "Q-REASON", true).await;
    assert!(lb["certified_only"].as_bool().unwrap());
    assert!(row(&lb, "TH-300").is_none(), "{lb}");
    assert_eq!(lb["rankings"], json!([]), "ana's question has no other theory");
    assert_eq!(leaderboard(&s, "Q-SPEC", true).await["rankings"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn the_question_owner_reproduces_a_strong_uncertified_theory_then_certifies_it() {
    let s = world().await;
    let lb = leaderboard(&s, "Q-SPEC", false).await;
    let top2: Vec<&Value> = lb["rankings"].as_array().unwrap().iter().take(2).collect();
    assert!(
        top2.iter().any(|r| r["theory_id"] == "TH-300" && r["verdict"] == "SIGNIFICANT_GAIN" && r["certified_runs"] == 0),
        "TH-300 ties for first on uncertified runs: {lb}"
    );
    let r = s
        .submit_run_as(req(json!({"run_id": "duane-r1", "benchmark_id": BENCH, "theory_id": "TH-300",
            "code_ref": {"repo": "ana/th-300", "commit": "b4d1e5f"}, "outcomes": fs(&[])})), Some("duane"))
        .await
        .unwrap();
    assert_eq!(r["reproduced_by"], "duane", "{r}");
    for id in ["ana-1", "ana-2", "duane-r1"] {
        certify(&s, "duane", id, "reproduced as duane-r1");
    }
    let lb = leaderboard(&s, "Q-SPEC", true).await;
    let th300 = row(&lb, "TH-300").expect("TH-300 now ranks in the certified view");
    assert_eq!((th300["n_treatment"].as_u64(), th300["certified_runs"].as_u64()), (Some(3), Some(3)), "{th300}");
    assert_eq!(th300["reproduced_by"], json!(["duane"]));
    // A certification belongs to the benchmark: it counts in ana's Q-REASON too.
    let lb = leaderboard(&s, "Q-REASON", true).await;
    assert_eq!(row(&lb, "TH-300").map(|r| r["certified_runs"].clone()), Some(json!(3)), "{lb}");
    assert_eq!((lb["owner"].as_str(), lb["benchmark_owner"].as_str()), (Some("ana"), Some("duane")));
}

#[tokio::test]
async fn a_reproduction_by_someone_else_is_listed_on_the_row() {
    let s = world().await;
    theory_run(&s, "kim", "kim-r1", "TH-300", "ana/th-300", "b4d1e5f", &[]).await;
    let lb = leaderboard(&s, "Q-REASON", false).await;
    let th300 = row(&lb, "TH-300").unwrap();
    assert_eq!((th300["n_treatment"].as_u64(), th300["reproduced_by"].clone()), (Some(3), json!(["kim"])), "{th300}");
    // Uncertified, so the certified view leaves the reproduction (and TH-300) out.
    assert!(row(&leaderboard(&s, "Q-REASON", true).await, "TH-300").is_none());
}

#[tokio::test]
async fn the_score_runs_preview_shows_certified_runs() {
    let s = world().await;
    let ranked = s.rank_benchmark(BENCH, Some("overall_pass_rate"), HYDROGEN, None).await.unwrap();
    let th300 = ranked.rankings.iter().find(|r| r.theory_id == "TH-300").unwrap();
    assert_eq!((th300.certified_runs, th300.ci.n_treatment), (0, 2));
}

// ---- only the question's linked benchmarks have a leaderboard ----

#[tokio::test]
async fn a_benchmark_the_question_does_not_link_has_no_leaderboard() {
    let s = world().await;
    let r = s.create_question_as(req(json!({"question_id": "Q-EMPTY", "title": "nothing linked"})), Some("kim")).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    let e = s.question_leaderboard("Q-EMPTY", BENCH, false).await.unwrap_err();
    assert_eq!(e.message(), "frontier-spec-ab is not a benchmark of Q-EMPTY");
    let e = s.question_leaderboard("Q-NOPE", BENCH, false).await.unwrap_err();
    assert_eq!(e.message(), "unknown question: Q-NOPE");
}

// ---- top_theories: certified_only narrows it too ----

#[tokio::test]
async fn top_theories_certified_only_drops_uncertified_runs() {
    let s = world().await;
    let all = s.top_theories(Some(HYDROGEN), Some(10), Some(true), None).await.unwrap();
    let ids = |v: &Value| -> Vec<String> {
        v["by_benchmark"][0]["top"].as_array().unwrap().iter().map(|r| r["theory_id"].as_str().unwrap().to_string()).collect()
    };
    assert!(ids(&all).contains(&"TH-300".to_string()), "{all}");
    assert!(all.get("certified_only").is_none(), "the default output is unchanged");
    let cert = s.top_theories_filtered(Some(HYDROGEN), Some(10), Some(true), None, None, true).await.unwrap();
    assert!(!ids(&cert).contains(&"TH-300".to_string()), "{cert}");
    assert!(ids(&cert).contains(&"TH-093".to_string()));
    assert_eq!(cert["certified_only"], true);
    let th093 = &cert["by_benchmark"][0]["top"].as_array().unwrap().iter().find(|r| r["theory_id"] == "TH-093").unwrap().clone();
    assert_eq!(th093["certified_runs"], 3);
}

// ---- 5. Reviewing a benchmark: one call, every model ----

#[tokio::test]
async fn the_controls_summary_reads_one_benchmark_across_every_model() {
    let s = world().await;
    let seed = "acme/bench-frontier-spec-ab";
    for k in 1..=3 {
        control(&s, "duane", &format!("neon-ctrl-{k}"), "gemini-4-neon-medium", seed, "seed", &[]).await;
    }
    for (k, failing) in [&["hid_01_dag", "hid_02_fmt", "hid_03_r_before_h"][..], &[], &["hid_18_fr202_cycle"]].iter().enumerate() {
        control(&s, "duane", &format!("luna-ctrl-{k}"), "gpt-6-luna", seed, "seed", failing).await;
    }
    let opr = Some("overall_pass_rate");
    let c = s.benchmark_controls(BENCH, None, None, opr, false).await.unwrap();
    assert_eq!((c["benchmark_id"].as_str(), c["version"].as_str(), c["scorer_id"].as_str()), (Some(BENCH), Some("v1"), Some("overall_pass_rate")), "{c}");
    let models: Vec<&str> = c["models"].as_array().unwrap().iter().map(|m| m["model"].as_str().unwrap()).collect();
    assert_eq!(models, ["gemini-4-hydrogen-medium", "gemini-4-neon-medium", "gpt-6-luna"]);
    let m = |name: &str| c["models"].as_array().unwrap().iter().find(|m| m["model"] == name).unwrap().clone();
    assert_eq!((m(HYDROGEN)["n_ok"].as_u64(), m("gemini-4-neon-medium")["variance_band"].as_str()), (Some(4), Some("low")));
    assert!(["moderate", "high"].contains(&m("gpt-6-luna")["variance_band"].as_str().unwrap()), "{c}");
    assert!(m(HYDROGEN).get("benchmark_id").is_none(), "per-model rows carry the model, not the benchmark");
    // certified_only narrows the controls: kim's kim-ctrl-0 and the uncertified neon and luna controls drop out.
    let c = s.benchmark_controls(BENCH, None, None, opr, true).await.unwrap();
    let m = |name: &str| c["models"].as_array().unwrap().iter().find(|m| m["model"] == name).unwrap().clone();
    assert_eq!((m(HYDROGEN)["n_ok"].as_u64(), m("gpt-6-luna")["variance_band"].as_str()), (Some(3), Some("missing")), "{c}");
    // model narrows to one model
    let c = s.benchmark_controls(BENCH, Some("gpt-6-luna"), None, None, false).await.unwrap();
    assert_eq!((c["models"].as_array().unwrap().len(), c["scorer_id"].as_str()), (1, Some("jeffreys_net_bits")), "default: the official scorer");
    // the old per-model shape still answers (GET /api/v1/controls) until the viewer moves
    let old = s.get_controls_summary(Some(HYDROGEN), Some(BENCH), None, opr).await.unwrap();
    assert_eq!((old["model"].as_str(), old["controls"][0]["n_ok"].as_u64()), (Some(HYDROGEN), Some(4)), "{old}");
    let old = s.get_controls_by_model(Some(HYDROGEN), Some(BENCH), None, opr, true).await.unwrap();
    assert_eq!(old["controls"][0]["n_ok"], 3, "{old}");
    let e = s.benchmark_controls("nope", None, None, None, false).await.unwrap_err();
    assert_eq!(e.message(), "unknown benchmark: nope");
}
