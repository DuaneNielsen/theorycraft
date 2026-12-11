//! `emcp-ledger-v2 parity-check` (src/parity.rs) on a small generated ledger: a copy of it matches; a copy with one
//! theory renamed does not, and the diff names the field. SQLite files on both sides (the check serves a SQLite ledger from
//! a read-only copy); pointed at a PostgreSQL copy once the framework's `db copy` lands.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use emcp_ledger::db::LedgerDb;
use emcp_ledger::github::CodeHost;
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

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
const MODEL: &str = "gemini-4-hydrogen-medium";
const ITEMS: [&str; 4] = ["vis_01_parse", "vis_02_lint", "hid_01_dag", "hid_02_fmt"];

fn outcomes(failing: &[&str]) -> Value {
    Value::Array(
        ITEMS
            .iter()
            .map(|id| json!({"item_id": id, "split": if id.starts_with("vis") { "visible" } else { "hidden" },
                "category": "spec", "status": if failing.contains(id) { "failed" } else { "passed" }}))
            .collect(),
    )
}

async fn submit(s: &LedgerService, who: &str, run: Value) {
    let r = s.submit_run_as(req(run), Some(who)).await.unwrap();
    assert_eq!(r["ok"], true, "{r}");
}

/// A ledger file with one benchmark, two questions on it, certified controls and two theories with runs.
async fn generate(file: &Path) {
    let gh = Arc::new(StubGitHub(HashMap::from([("acme/bench", vec!["seed"]), ("acme/scorers", vec!["9c8d7e6"])])));
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let ledger = Arc::new(LedgerDb::open(file).unwrap());
    let s = LedgerService::new(ledger.clone(), Arc::new(ScorerEngine::new(scorers))).with_code_host(gh);
    let r = s
        .create_benchmark_as(req(json!({"benchmark_id": BENCH, "type": "spec_fidelity", "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
            "github_repo": "acme/bench"})), Some("duane"))
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    for q in ["Q-SPEC", "Q-OTHER"] {
        let r = s.create_question_as(req(json!({"question_id": q, "title": q, "benchmark_ids": [BENCH]})), Some("duane")).unwrap();
        assert_eq!(r["ok"], true, "{r}");
        let r = s
            .configure_question(q, req(json!({"benchmark_id": BENCH, "scorer_id": "jeffreys_net_bits", "baseline": {"arm": "CONTROL", "model": MODEL}})), Some("duane"))
            .unwrap();
        assert_eq!(r["ok"], true, "{r}");
    }
    let code = json!({"repo": "acme/bench", "commit": "seed"});
    for (i, failing) in [&["hid_01_dag"][..], &["hid_02_fmt", "hid_01_dag"], &["vis_02_lint"]].iter().enumerate() {
        let id = format!("ctrl-{i}");
        submit(&s, "duane", json!({"run_id": id, "control": true, "benchmark_id": BENCH, "model": MODEL, "code_ref": code,
            "outcomes": outcomes(failing)})).await;
        assert_eq!(s.certify_run(&id, req(json!({"note": "seeded"})), Some("duane")).unwrap()["ok"], true);
    }
    for (tid, name, failing) in [("TH-1", "Typed spec first", &[][..]), ("TH-2", "Prose spec", &["hid_01_dag", "hid_02_fmt", "vis_01_parse"])] {
        let r = s.submit_theory_as(req(json!({"theory_id": tid, "name": name, "question_id": "Q-SPEC"})), Some("duane")).await.unwrap();
        assert_eq!(r["ok"], true, "{r}");
        for k in 0..3 {
            submit(&s, "duane", json!({"run_id": format!("{tid}-r{k}"), "benchmark_id": BENCH, "theory_id": tid, "model": MODEL,
                "code_ref": code, "outcomes": outcomes(failing)})).await;
        }
    }
    ledger.db().close();
}

fn parity_check(a: &Path, b: &Path, dir: &Path) -> (i32, Value, String) {
    let report = dir.join("report.json");
    let out = Command::new(env!("CARGO_BIN_EXE_emcp-ledger-v2"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["parity-check", "--a"])
        .arg(a)
        .arg("--b")
        .arg(b)
        .arg("--work-dir")
        .arg(dir.join("work"))
        .arg("--report")
        .arg(&report)
        .args(["--legacy-owner", "duane"])
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let report = std::fs::read(&report).map(|b| serde_json::from_slice(&b).unwrap()).unwrap_or(Value::Null);
    (out.status.code().unwrap_or(-1), report, text)
}

fn reads(report: &Value) -> Vec<String> {
    report["reads"].as_array().unwrap().iter().map(|r| r["read"].as_str().unwrap().to_string()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_a_ledger_serves_the_same_reads() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.sqlite");
    generate(&a).await;
    let b = dir.path().join("b.sqlite");
    std::fs::copy(&a, &b).unwrap();
    let (code, report, text) = tokio::task::spawn_blocking({
        let d = dir.path().to_path_buf();
        move || parity_check(&a, &b, &d)
    })
    .await
    .unwrap();
    assert_eq!(code, 0, "{text}");
    assert_eq!(report["ok"], true, "{text}");
    assert_eq!(
        reads(&report),
        ["list_benchmarks", "list_theories", "list_questions", "top_theories",
         "question_leaderboard Q-OTHER frontier-spec-ab", "question_leaderboard Q-SPEC frontier-spec-ab"],
        "{text}"
    );
    // The reads are real answers, not two matching errors: the leaderboard ranks both theories.
    let lb: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("work/reads/question_leaderboard_Q-SPEC_frontier-spec-ab.a.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(lb["rankings"].as_array().map(Vec::len), Some(2), "{lb}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_altered_copy_fails_with_a_diff_naming_the_field() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.sqlite");
    generate(&a).await;
    let b = dir.path().join("b.sqlite");
    std::fs::copy(&a, &b).unwrap();
    let altered = LedgerDb::open(&b).unwrap();
    altered.db().execute("UPDATE theories SET name = 'Typed spec later' WHERE theory_id = 'TH-1'", &[]).unwrap();
    altered.db().close();
    let (code, report, text) = tokio::task::spawn_blocking({
        let d = dir.path().to_path_buf();
        move || parity_check(&a, &b, &d)
    })
    .await
    .unwrap();
    assert_eq!(code, 1, "{text}");
    assert_eq!(report["ok"], false);
    let theories = report["reads"].as_array().unwrap().iter().find(|r| r["read"] == "list_theories").unwrap();
    assert_eq!(theories["matches"], false);
    let diff = theories["differences"].as_array().unwrap();
    assert!(diff.iter().any(|d| d.as_str().unwrap().ends_with(r#"/name: "Typed spec first" vs "Typed spec later""#)), "{text}");
    assert!(text.contains("MISMATCH") && text.contains("Typed spec later"), "{text}");
    let benchmarks = report["reads"].as_array().unwrap().iter().find(|r| r["read"] == "list_benchmarks").unwrap();
    assert_eq!(benchmarks["matches"], true, "an unrelated read still matches: {text}");
}
