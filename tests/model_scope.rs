//! a read that omits `model` never answers for a silently chosen default model. It answers for every
//! model with runs (under `by_model`, with `models` naming them), or, where it answers for exactly one model
//! (score_runs), refuses with `model_required` and lists the models with data. top_theories says, beside `top`, why
//! each theory it left out is excluded. The world mirrors the trial: question Q4's benchmark has runs on one model only
//! (not the old default), TH-111 has a single run (N=1, no CI) and TH-200 a clear gain.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use emcp_ledger::db::LedgerDb;
use emcp_ledger::github::CodeHost;
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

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

const BENCH: &str = "theory-yield-q4";
const SONNET: &str = "claude-sonnet-5-5";
/// The model the ledger used to fall back to when a read omitted one.
const OLD_DEFAULT: &str = "gemini-4-hydrogen-medium";
const REPO: &str = "acme/bench-theory-yield-q4";
const ITEMS: [&str; 6] = ["vis_01_parse", "vis_02_lint", "hid_01_dag", "hid_02_fmt", "hid_03_r_before_h", "hid_18_fr202_cycle"];

fn outcomes(failing: &[&str]) -> Value {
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

async fn submit(s: &LedgerService, run: Value) {
    let r = s.submit_run_as(req(run), Some("duane")).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
}

async fn world() -> LedgerService {
    world_on(backend::ledger_in_memory()).await
}

async fn world_on(ledger: LedgerDb) -> LedgerService {
    let gh = Arc::new(StubGitHub(HashMap::from([(REPO, vec!["seed"])])));
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let s = LedgerService::new(Arc::new(ledger), Arc::new(ScorerEngine::new(scorers))).with_code_host(gh);
    let r = s
        .create_benchmark_as(req(json!({"benchmark_id": BENCH, "type": "spec_fidelity", "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
            "github_repo": REPO})), Some("duane"))
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    // Q4 links the benchmark and configures no baseline model.
    let r = s.create_question_as(req(json!({"question_id": "Q4", "title": "Theory yield", "benchmark_ids": [BENCH]})), Some("duane")).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    let code = json!({"repo": REPO, "commit": "seed"});
    for (i, failing) in [&["hid_03_r_before_h", "hid_18_fr202_cycle"][..], &["hid_01_dag", "hid_02_fmt"], &["hid_02_fmt", "hid_03_r_before_h"]].iter().enumerate() {
        submit(&s, json!({"run_id": format!("q4-ctrl-{i}"), "control": true, "benchmark_id": BENCH, "model": SONNET,
            "code_ref": code, "outcomes": outcomes(failing)})).await;
    }
    for (tid, runs) in [("TH-200", 3), ("TH-111", 1)] {
        let r = s.submit_theory_as(req(json!({"theory_id": tid, "name": tid, "question_id": "Q4"})), Some("duane")).await.unwrap();
        assert_eq!(r["ok"], true, "{r}");
        for k in 0..runs {
            submit(&s, json!({"run_id": format!("{}-{k}", tid.to_lowercase()), "benchmark_id": BENCH, "theory_id": tid,
                "model": SONNET, "code_ref": code, "outcomes": outcomes(&[])})).await;
        }
    }
    s
}

fn no_default(v: &Value) {
    assert!(!v.to_string().contains(OLD_DEFAULT), "an omitted model answered for the old default: {v}");
}

fn find<'a>(list: &'a Value, theory: &str) -> &'a Value {
    list.as_array().unwrap().iter().find(|r| r["theory_id"] == theory).unwrap_or_else(|| panic!("{theory} not in {list}"))
}

#[tokio::test]
async fn top_theories_without_model_answers_per_model_and_says_why_a_theory_is_excluded() {
    let s = world().await;
    let all = s.top_theories(None, None, None, Some("Q4")).await.unwrap();
    no_default(&all);
    assert_eq!((all["model"].clone(), all["models"].clone()), (Value::Null, json!([SONNET])), "{all}");
    let one = &all["by_model"][0];
    assert_eq!(one["model"], SONNET, "{all}");
    let bench = &one["by_benchmark"][0];
    assert_eq!(bench["benchmark_id"], BENCH, "{all}");
    assert_eq!(find(&bench["top"], "TH-200")["verdict"], "SIGNIFICANT_GAIN", "{all}");
    let th111 = find(&bench["excluded"], "TH-111");
    assert_eq!(th111["reason"], "needs runs: n_control 3, n_treatment 1", "{all}");
    assert_eq!(th111["verdict"], "NEEDS_RUNS", "{all}");

    // One model named: the single-model shape, with the same excluded list.
    let named = s.top_theories(Some(SONNET), None, None, Some("Q4")).await.unwrap();
    assert_eq!(named["model"], SONNET, "{named}");
    assert_eq!(find(&named["by_benchmark"][0]["excluded"], "TH-111")["reason"], "needs runs: n_control 3, n_treatment 1", "{named}");
    // A limit leaves the rest out with that reason.
    let capped = s.top_theories(Some(SONNET), Some(0), Some(false), Some("Q4")).await.unwrap();
    assert_eq!(find(&capped["by_benchmark"][0]["excluded"], "TH-200")["reason"], "beyond limit 0", "{capped}");
    // A model with no runs answers empty, and every theory of the question says it needs runs.
    let other = s.top_theories(Some(OLD_DEFAULT), None, None, Some("Q4")).await.unwrap();
    let ex = &other["by_benchmark"][0]["excluded"];
    assert!(find(ex, "TH-111")["reason"].as_str().unwrap().starts_with("needs runs: no ok run"), "{other}");
}

/// The Questions page ranks every benchmark on each visit: scores that are saved are read as they are, not worked out
/// from every outcome of every run again.
#[tokio::test]
async fn a_ranking_whose_scores_are_saved_reads_no_outcomes() {
    // a SQLite file on every backend: the test takes the outcomes away behind the ledger's back
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ledger.sqlite");
    let s = world_on(LedgerDb::open(&file).unwrap()).await;
    let behind = |sql: &str| rusqlite::Connection::open(&file).unwrap().execute_batch(sql).unwrap();
    let ranked = async || s.rank_benchmark(BENCH, None, SONNET, None).await.map(|r| json!(r));
    let first = ranked().await.unwrap();
    assert_eq!(first["rankings"].as_array().unwrap().len(), 2, "{first}");
    behind("ALTER TABLE outcomes RENAME TO outcomes_away");
    assert_eq!(ranked().await.unwrap(), first);
    // a run whose score is not saved is scored from its outcomes
    behind("DELETE FROM run_scores WHERE run_id = 'th-111-0'");
    assert!(ranked().await.is_err());
    behind("ALTER TABLE outcomes_away RENAME TO outcomes");
    assert_eq!(ranked().await.unwrap(), first);
}

#[tokio::test]
async fn controls_without_model_answer_per_model() {
    let s = world().await;
    let c = s.get_controls_summary(None, Some(BENCH), None, None).await.unwrap();
    no_default(&c);
    assert_eq!(c["models"], json!([SONNET]), "{c}");
    assert_eq!((c["by_model"][0]["model"].as_str(), c["by_model"][0]["controls"][0]["n_ok"].as_u64()), (Some(SONNET), Some(3)), "{c}");
    // Named: the old shape, unchanged.
    let one = s.get_controls_by_model(Some(SONNET), Some(BENCH), None, None, false).await.unwrap();
    assert_eq!((one["model"].as_str(), one["controls"][0]["n_ok"].as_u64()), (Some(SONNET), Some(3)), "{one}");
}

#[tokio::test]
async fn theory_results_and_confidence_without_model_answer_per_model() {
    let s = world().await;
    let r = s.get_theory_results("TH-111", None, None).await.unwrap();
    no_default(&r);
    assert_eq!(r["models"], json!([SONNET]), "{r}");
    assert_eq!(r["runs"].as_array().unwrap().len(), 1, "{r}");
    let conf = &r["confidence"]["by_model"][0];
    assert_eq!(conf["model"], SONNET, "{r}");
    assert_eq!(conf["details"][0]["n_control"], 3, "{r}");
    let c = s.check_theory_confidence("TH-200", None, None).await.unwrap();
    no_default(&c);
    assert_eq!((c["model"].clone(), c["models"].clone()), (Value::Null, json!([SONNET])), "{c}");
    assert_eq!(c["by_model"][0]["confident_benchmarks"][0]["verdict"], "SIGNIFICANT_GAIN", "{c}");
}

#[tokio::test]
async fn score_runs_without_model_refuses_naming_the_models_with_data() {
    let s = world().await;
    let r = s.score_runs(BENCH, &req(json!({"scorer_id": "jeffreys_net_bits"}))).await.unwrap();
    assert_eq!((r["ok"].clone(), r["code"].as_str()), (json!(false), Some("model_required")), "{r}");
    assert_eq!(r["details"], json!({"benchmark_id": BENCH, "models": [SONNET]}), "{r}");
    assert!(r["reason"].as_str().unwrap().contains(SONNET), "{r}");
    let ranked = s.score_runs(BENCH, &req(json!({"scorer_id": "jeffreys_net_bits", "model": SONNET}))).await.unwrap();
    assert_eq!(ranked["control_n"], 3, "{ranked}");
}

#[tokio::test]
async fn question_leaderboard_without_baseline_rerun_candidates_and_rerank_answer_per_model() {
    let s = world().await;
    let lb = s.question_leaderboard("Q4", BENCH, false).await.unwrap();
    no_default(&lb);
    assert_eq!((lb["model"].clone(), lb["models"].clone()), (Value::Null, json!([SONNET])), "{lb}");
    assert_eq!(find(&lb["by_model"][0]["rankings"], "TH-200")["rank"], 1, "{lb}");
    let rc = s.list_rerun_candidates(BENCH, None, None).await.unwrap();
    no_default(&rc);
    assert_eq!((rc["models"].clone(), rc["by_model"][0]["model"].clone()), (json!([SONNET]), json!(SONNET)), "{rc}");
    let off = s.set_official_scorer(BENCH, req(json!({"scorer_id": "jeffreys_net_bits"}))).await.unwrap();
    no_default(&off);
    assert_eq!((off["models"].clone(), off["by_model"][0]["control_n"].clone()), (json!([SONNET]), json!(3)), "{off}");
}
