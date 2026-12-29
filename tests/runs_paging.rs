//! GET /api/v1/runs and the MCP tool list_runs page by default. A page is {runs, total, limit, offset,
//! next, fields}: 50 runs (at most 500) in the compact field set unless fields= asks for more, so an agent listing a
//! 1500-run ledger reads one small page instead of every run. Runs on SQLite and on the pg profile.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use emcp_ledger::models::{LedgerError, RunRecord};
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::{LedgerService, RUN_FIELDS_ALL, RUN_FIELDS_COMPACT};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

const MODEL: &str = "gemini-4-hydrogen-medium";
/// The live ledger held 1539 runs when paging was added; one default page of it must stay well under this.
const PAGE_BUDGET_BYTES: usize = 50_000;

fn req<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn svc() -> LedgerService {
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
}

async fn ledger_with(benchmarks: &[&str]) -> LedgerService {
    let s = svc();
    for b in benchmarks {
        s.create_benchmark(req(json!({"benchmark_id": b, "type": "spec_fidelity", "official_scorer": "overall_pass_rate",
            "official_scorer_direction": "higher", "official_scorer_unit": "pass rate"}))).await.unwrap();
    }
    s.create_question(req(json!({"question_id": "Q1", "title": "Paging", "question": "Does a run list page?",
        "benchmark_ids": benchmarks}))).unwrap();
    s
}

/// A run as the research runners record them: a theory or CONTROL arm, a wave and the usual tags.
fn run(id: &str, bench: &str, arm: &str, passed: usize) -> Value {
    let theory = (arm != "CONTROL").then_some(arm);
    json!({"run_id": id, "benchmark_id": bench, "arm": arm, "theory_id": theory, "model": MODEL, "status": "ok",
        "wave": "wave12-runs-paging", "tokens": 142_000, "agent_time_s": 310.5,
        "evidence_path": format!("/srv/research-evidence/{bench}/{id}/"),
        "tags": {"question": "Q1", "instrument": "a1b2c3d+tm:9f1e", "task_subset": "all", "stage": "scored"},
        "outcomes": (0..2).map(|i| json!({"item_id": format!("t{i}"), "split": "visible",
            "status": if i < passed { "passed" } else { "failed" }})).collect::<Vec<_>>()})
}

fn page(s: &LedgerService, q: Value) -> Value {
    s.list_runs(&req(q)).unwrap()
}

fn ids(p: &Value) -> Vec<String> {
    p["runs"].as_array().unwrap().iter().map(|r| r["run_id"].as_str().unwrap().to_string()).collect()
}

fn keys(r: &Value) -> BTreeSet<String> {
    r.as_object().unwrap().keys().cloned().collect()
}

#[tokio::test]
async fn a_1500_run_ledger_answers_one_small_compact_page_and_pages_through_every_run() {
    let s = ledger_with(&["bm-a", "bm-b"]).await;
    let n: u64 = 1500;
    for i in 0..n {
        let bench = if i % 3 == 0 { "bm-b" } else { "bm-a" };
        let arm = if i % 5 == 0 { "CONTROL".to_string() } else { format!("TH-{:03}", 100 + i % 7) };
        s.record_run(req(run(&format!("wave12-{bench}-{arm}-s{i:04}").to_lowercase(), bench, &arm, (i % 3) as usize))).unwrap();
    }

    // The default: one page of 50, compact, a total and the next offset, well under the budget.
    let first = page(&s, json!({}));
    assert_eq!((first["total"].as_u64(), first["limit"].as_u64(), first["offset"].as_u64(), first["next"].as_u64()),
        (Some(n), Some(50), Some(0), Some(50)));
    assert_eq!(first["runs"].as_array().unwrap().len(), 50);
    let compact: BTreeSet<String> = RUN_FIELDS_COMPACT.iter().map(|f| f.to_string()).collect();
    for r in first["runs"].as_array().unwrap() {
        assert_eq!(keys(r), compact, "{r}");
    }
    let bytes = serde_json::to_vec(&first).unwrap().len();
    assert!(bytes < PAGE_BUDGET_BYTES, "default page of {n} runs is {bytes} bytes, over {PAGE_BUDGET_BYTES}");
    let full = serde_json::to_vec(&page(&s, json!({"fields": "all"}))).unwrap().len();
    eprintln!("paging sizes for {n} runs: default page {bytes} bytes, fields=all page {full} bytes");
    assert!(full > bytes, "fields=all ({full} bytes) carries more than the compact page ({bytes} bytes)");
    // Every run, unpaged and in every field, is what paging was added for: many times the default page.
    let everything = serde_json::to_vec(&page(&s, json!({"fields": "all", "limit": 500}))).unwrap().len() * 3;
    assert!(everything > 10 * bytes, "{everything} vs {bytes}");

    // Paging with next visits every run exactly once, in order; the last page's next is null.
    let (mut seen, mut offset, mut pages) = (Vec::new(), 0u64, 0);
    loop {
        let p = page(&s, json!({"limit": 500, "offset": offset}));
        assert_eq!(p["total"].as_u64(), Some(n));
        seen.extend(ids(&p));
        pages += 1;
        match p["next"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!((pages, seen.len()), (3, n as usize));
    assert_eq!(seen.iter().collect::<BTreeSet<_>>().len(), n as usize, "no run is listed twice");

    // A limit over the maximum is capped; limit 0 answers only the total; desc lists newest first.
    let capped = page(&s, json!({"limit": 5000}));
    assert_eq!((capped["limit"].as_u64(), capped["runs"].as_array().unwrap().len()), (Some(500), 500));
    let count = page(&s, json!({"limit": 0}));
    assert_eq!((count["total"].as_u64(), count["runs"].as_array().unwrap().len(), count["next"].clone()), (Some(n), 0, Value::Null));
    let newest = page(&s, json!({"order": "desc", "limit": 1}));
    assert_eq!(ids(&newest)[0], *seen.last().unwrap());
    let past = page(&s, json!({"offset": n + 10}));
    assert_eq!((past["runs"].as_array().unwrap().len(), past["next"].clone(), past["total"].as_u64()), (0, Value::Null, Some(n)));

    // Filters narrow total, not just the page.
    let controls = page(&s, json!({"arm": "CONTROL", "benchmark_id": "bm-a", "limit": 500}));
    let want = (0..n).filter(|i| i % 5 == 0 && i % 3 != 0).count() as u64;
    assert_eq!(controls["total"].as_u64(), Some(want));
    assert!(controls["runs"].as_array().unwrap().iter().all(|r| r["arm"] == "CONTROL" && r["benchmark_id"] == "bm-a"));
    let theory = page(&s, json!({"theory_id": "TH-101", "wave": "wave12-runs-paging", "status": "ok", "model": MODEL, "benchmark_rev": "v1"}));
    assert_eq!(theory["total"].as_u64(), Some((0..n).filter(|i| i % 5 != 0 && i % 7 == 1).count() as u64));
}

#[tokio::test]
async fn fields_select_columns_and_bad_queries_are_refused() {
    let s = ledger_with(&["bm"]).await;
    s.record_run(req(run("r1", "bm", "CONTROL", 1))).unwrap();

    let all = page(&s, json!({"fields": "all"}));
    let want: BTreeSet<String> = RUN_FIELDS_ALL.iter().map(|f| f.to_string()).collect();
    assert_eq!(keys(&all["runs"][0]), want);
    assert_eq!(all["fields"].as_array().unwrap().len(), RUN_FIELDS_ALL.len());
    assert_eq!(all["runs"][0]["tags"]["instrument"], "a1b2c3d+tm:9f1e");

    // A list: run_id always comes along, names are trimmed and deduplicated.
    let some = page(&s, json!({"fields": " model, tokens,model "}));
    assert_eq!(some["runs"][0], json!({"run_id": "r1", "model": MODEL, "tokens": 142_000}));
    assert_eq!(some["fields"], json!(["run_id", "model", "tokens"]));
    assert_eq!(keys(&page(&s, json!({"fields": "compact"}))["runs"][0]).len(), RUN_FIELDS_COMPACT.len());

    let bad = |q: Value| match s.list_runs(&req(q)) {
        Err(LedgerError::BadRequest(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let m = bad(json!({"fields": "model,bogus"}));
    assert!(m.starts_with("list_runs: unknown field(s) bogus") && m.contains("submitted_by_name"), "{m}");
    assert!(bad(json!({"order": "sideways"})).contains("asc or desc"));
}

/// A page reads outcome counts, code, rescores and certifications for all its rows at once: each row still says what
/// `get_run` says of that run, and nothing of its neighbours'.
#[tokio::test]
async fn every_row_of_a_page_carries_its_own_runs_details() {
    let s = ledger_with(&["bm"]).await;
    for (id, passed) in [("plain", 1), ("coded", 2), ("certified", 0), ("rescored", 1), ("empty", 0)] {
        let mut r = run(id, "bm", "CONTROL", passed);
        match id {
            "coded" => r["code_ref"] = json!({"repo": "kim/ctrl", "commit": "c0ffee", "path": "runs/a"}),
            "empty" => r["outcomes"] = json!([]),
            _ => {}
        }
        s.record_run(req(r)).unwrap();
    }
    assert_eq!(s.certify_run("certified", req(json!({"note": "reran it"})), None).unwrap()["ok"], true);
    for key in ["key-v2", "key-v3"] {
        let outcomes = json!([{"item_id": "t0", "status": "passed"}, {"item_id": "t1", "status": "passed"}, {"item_id": "t2", "status": "failed"}]);
        let r = s.rescore_run_as("rescored", req(json!({"outcomes": outcomes, "scorer_revision": key, "reason": "new key"})), None).await.unwrap();
        assert_eq!(r["ok"], true, "{r}");
    }

    let p = page(&s, json!({"fields": "all"}));
    let row = |id: &str| p["runs"].as_array().unwrap().iter().find(|r| r["run_id"] == id).unwrap().clone();
    for id in ["plain", "coded", "certified", "rescored", "empty"] {
        let (row, one) = (row(id), s.get_run(id).unwrap());
        for f in ["code_ref", "rescore_history", "certification", "certified_by", "certified_at", "certification_note"] {
            assert_eq!(row[f], one[f], "{f} of {id}");
        }
    }
    let count = |id: &str| row(id)["outcome_count"].as_i64();
    assert_eq!((count("plain"), count("rescored"), count("empty")), (Some(2), Some(3), Some(0)));
    assert_eq!((row("coded")["code_ref"]["commit"].clone(), row("plain")["code_ref"].clone()), (json!("c0ffee"), Value::Null));
    assert_eq!((row("certified")["certification_note"].clone(), row("plain")["certified_by"].clone()), (json!("reran it"), Value::Null));
    let keys_in_order: Vec<_> = row("rescored")["rescore_history"].as_array().unwrap().iter().map(|h| h["scorer_revision"].clone()).collect();
    assert_eq!(keys_in_order, [json!("key-v2"), json!("key-v3")]);
    assert_eq!(row("plain")["rescore_history"], json!([]));
}

/// fields=all is every field of the run record plus score and outcome_count: a field added to RunRecord must be added to RUN_FIELDS_ALL.
#[test]
fn every_run_record_field_is_selectable() {
    let rec: RunRecord = req(json!({"run_id": "r", "benchmark_id": "b", "benchmark_rev": "v1", "arm": "CONTROL",
        "theory_id": null, "model": "m", "wave": null, "status": "ok", "failure_reason": null, "failure_category": null,
        "cause": null, "analysis_ref": null, "tokens": 0, "agent_time_s": 0.0, "paired_control_run_id": null, "tags": {},
        "created_at": "t", "completed_at": null}));
    let mut have = keys(&serde_json::to_value(rec).unwrap());
    have.insert("score".into());
    have.insert("outcome_count".into());
    have.insert("code_ref".into());
    have.insert("rescore_history".into());
    have.insert("certification".into());
    have.insert("certified_by".into());
    have.insert("certified_at".into());
    have.insert("certification_note".into());
    let all: BTreeSet<String> = RUN_FIELDS_ALL.iter().map(|f| f.to_string()).collect();
    assert_eq!(have, all);
    assert!(RUN_FIELDS_COMPACT.iter().all(|f| RUN_FIELDS_ALL.contains(f)));
}

/// score is the official scorer's cached value: null until the run is scored, the score after.
#[tokio::test]
async fn score_is_the_official_scorers_cached_value() {
    let s = ledger_with(&["bm"]).await;
    for (id, arm, passed) in [("c1", "CONTROL", 1), ("c2", "CONTROL", 2), ("t1", "TH-1", 2), ("t2", "TH-1", 0)] {
        s.record_run(req(run(id, "bm", arm, passed))).unwrap();
    }
    assert!(page(&s, json!({})) ["runs"].as_array().unwrap().iter().all(|r| r["score"].is_null()));
    s.score_runs("bm", &req(json!({"scorer_id": "overall_pass_rate", "model": MODEL}))).await.unwrap();
    let p = page(&s, json!({"theory_id": "TH-1"}));
    let score = |id: &str| p["runs"].as_array().unwrap().iter().find(|r| r["run_id"] == id).unwrap()["score"].as_f64();
    assert_eq!((score("t1"), score("t2")), (Some(1.0), Some(0.0)), "{p}");
}
