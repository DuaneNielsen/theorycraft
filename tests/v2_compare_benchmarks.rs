//! compare_benchmarks: which benchmark is hardest and which is most sensitive, in one read, over MCP and
//! REST alike, with the not-rankable benchmarks listed with their reasons; question_answer reuses it for its benchmarks.
//!
//! emcp-testkit needs one process per test, so run this file with nextest: `cargo nextest run --test v2_compare_benchmarks`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn start() -> TestServer {
    backend::select_testkit_backend();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display()
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn tool(s: &TestServer, name: &str, args: Value) -> Value {
    let r = s.mcp(None).await.call(name, args, Default::default()).await;
    assert_eq!(r["isError"].as_bool(), Some(false), "{name}: {r}");
    r["structuredContent"].clone()
}

async fn post_run(s: &TestServer, id: &str, bench: &str, model: &str, theory: Option<&str>, outcomes: Vec<Value>) {
    let r = json!({"run_id": id, "benchmark_id": bench, "arm": theory.unwrap_or("CONTROL"), "theory_id": theory, "model": model,
        "wave": "w1", "status": "ok", "tags": {"question": "QC"}, "outcomes": outcomes});
    let (st, b) = s.rest().post("/api/v1/runs", &r, None).await;
    assert_eq!(st, 201, "{b}");
}

/// One run on `bench` passing the first `passed` of ten items.
async fn run(s: &TestServer, id: &str, bench: &str, model: &str, theory: Option<&str>, passed: usize) {
    let outcomes = (0..10).map(|i| json!({"item_id": format!("t{i}"), "status": if i < passed { "passed" } else { "failed" }})).collect();
    post_run(s, id, bench, model, theory, outcomes).await;
}

/// Benchmarks:
/// - bm-gap-a, bm-gap-b (log_gap_score): three and two theories; a's controls are tight and its theories move the
///   score a lot, b's controls are noisy and its theories barely move it, so a is the more sensitive.
/// - bm-thin (log_gap_score): one theory, so its sensitivity is not rankable. A theory counts only on the benchmarks its
///   questions link, so QC links bm-thin; bm-one and bm-quar fail on their controls and status whatever they link.
/// - bm-pass (overall_pass_rate): no logit lift; m-1's control median passes 0.9, m-2's 0.05.
/// - bm-speed (speedup_eval): no saturation bound, so ranked apart.
/// - bm-one: a single control run. bm-quar: quarantined.
async fn seed(s: &TestServer) {
    let rest = s.rest();
    for (id, scorer) in [
        ("bm-gap-a", "log_gap_score"), ("bm-gap-b", "log_gap_score"), ("bm-thin", "log_gap_score"),
        ("bm-pass", "overall_pass_rate"), ("bm-speed", "speedup_eval"), ("bm-one", "overall_pass_rate"), ("bm-quar", "overall_pass_rate"),
    ] {
        let b = json!({"benchmark_id": id, "type": "spec_fidelity", "version": "v1", "official_scorer": scorer, "official_scorer_direction": "higher"});
        let (st, body) = rest.post("/api/v1/benchmarks", &b, None).await;
        assert_eq!(st, 201, "{body}");
    }
    let q = json!({"question_id": "QC", "title": "Compare", "question": "Which theory helps?", "benchmark_ids": ["bm-gap-a", "bm-gap-b", "bm-thin", "bm-pass"]});
    assert_eq!(rest.post("/api/v1/questions", &q, None).await.0, 201);
    for id in ["TH-UP", "TH-FLAT", "TH-DOWN"] {
        assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": id, "name": id.to_lowercase(), "question_id": "QC"}), None).await.0, 201);
    }
    let (st, body) = rest.call("PUT", "/api/v1/questions/QC/links", Some(&json!({"theory_ids": ["TH-UP", "TH-FLAT", "TH-DOWN"]})), &[]).await;
    assert_eq!(st, 200, "{body}");
    let mut n = 0;
    let mut next = || { n += 1; format!("r{n}") };
    let arms: [(&str, &str, Option<&str>, &[usize]); 16] = [
        ("bm-gap-a", "m-1", None, &[3, 4, 3, 4]),
        ("bm-gap-a", "m-1", Some("TH-UP"), &[8, 9, 8, 9]),
        ("bm-gap-a", "m-1", Some("TH-FLAT"), &[3, 4, 4, 3]),
        ("bm-gap-a", "m-1", Some("TH-DOWN"), &[1, 1, 0, 1]),
        ("bm-gap-b", "m-1", None, &[4, 9, 3, 8]),
        ("bm-gap-b", "m-1", Some("TH-UP"), &[6, 7, 6, 7]),
        ("bm-gap-b", "m-1", Some("TH-FLAT"), &[6, 6, 5, 6]),
        ("bm-thin", "m-1", None, &[4, 5]),
        ("bm-thin", "m-1", Some("TH-UP"), &[6, 7]),
        ("bm-pass", "m-1", None, &[9, 9, 8, 9]),
        ("bm-pass", "m-1", Some("TH-UP"), &[9, 9]),
        ("bm-pass", "m-2", None, &[0, 1, 0, 1]),
        ("bm-one", "m-1", None, &[5]),
        ("bm-one", "m-1", Some("TH-UP"), &[6]),
        ("bm-quar", "m-1", None, &[2, 3]),
        ("bm-quar", "m-1", Some("TH-UP"), &[5]),
    ];
    for (bench, model, theory, passes) in arms {
        for p in passes {
            run(s, &next(), bench, model, theory, *p).await;
        }
    }
    for v in [1.1, 1.3, 1.2] {
        post_run(s, &next(), "bm-speed", "m-1", None, vec![json!({"item_id": "i1", "status": "passed", "numeric_value": v})]).await;
    }
    let (st, body) = rest.call("PATCH", "/api/v1/benchmarks/bm-quar/status", Some(&json!({"status": "quarantined", "reason": "leaky"})), &[]).await;
    assert_eq!(st, 200, "{body}");
}

fn ids(rows: &Value) -> Vec<&str> {
    rows.as_array().unwrap_or_else(|| panic!("{rows}")).iter().map(|r| r["benchmark_id"].as_str().unwrap()).collect()
}

fn reasons<'a>(list: &'a Value, id: &str) -> &'a Value {
    &list.as_array().unwrap().iter().find(|r| r["benchmark_id"] == id).unwrap_or_else(|| panic!("{id} not in {list}"))["reasons"]
}

#[tokio::test]
async fn compare_benchmarks_ranks_hardest_and_most_sensitive_with_not_rankable_reasons() {
    let s = start().await;
    seed(&s).await;

    // MCP and REST answer the same, with and without a model.
    let (st, all) = s.rest().get("/api/v1/benchmarks/compare", None).await;
    assert_eq!(st, 200, "{all}");
    assert_eq!(tool(&s, "compare_benchmarks", json!({})).await, all, "MCP and REST answer the same");
    let (st, m1) = s.rest().get("/api/v1/benchmarks/compare?model=m-1", None).await;
    assert_eq!(st, 200, "{m1}");
    assert_eq!(tool(&s, "compare_benchmarks", json!({"model": "m-1"})).await, m1, "MCP and REST answer the same for one model");
    assert_eq!(m1["model"], "m-1");

    // Hardest, one model: the control median's share of saturation, lowest first; bm-pass (0.9) is the easiest.
    let h = &m1["hardest"];
    assert_eq!(ids(&h["bounded"]), ["bm-gap-a", "bm-thin", "bm-gap-b", "bm-pass"], "{h}");
    assert_eq!(m1["hardest_benchmark"], "bm-gap-a");
    let shares: Vec<f64> = h["bounded"].as_array().unwrap().iter().map(|r| r["control_share_of_saturation"].as_f64().unwrap()).collect();
    assert!(shares.windows(2).all(|w| w[0] <= w[1]), "{shares:?}");
    // the share is get_controls_summary's progress.control_median, figure for figure
    for row in h["bounded"].as_array().unwrap() {
        let bid = row["benchmark_id"].as_str().unwrap();
        let c = tool(&s, "get_controls_summary", json!({"benchmark_id": bid, "model": "m-1"})).await;
        assert_eq!(row["control_share_of_saturation"], c["models"][0]["progress"]["control_median"], "{bid}: {c}");
    }
    let pass = h["bounded"].as_array().unwrap().iter().find(|r| r["benchmark_id"] == "bm-pass").unwrap();
    assert_eq!(pass["control_share_of_saturation"], 0.9, "{pass}");
    // no saturation bound: ranked apart, never in the bounded list
    assert_eq!(ids(&h["unbounded"]), ["bm-speed"], "{h}");
    assert_eq!(h["unbounded"][0]["scorer_id"], "speedup_eval");
    assert_eq!(h["unbounded"][0]["rank_in_scorer"], 1);
    assert_eq!(reasons(&h["not_rankable"], "bm-one"), &json!(["fewer than 2 control runs (most on one model: 1)"]));
    assert_eq!(reasons(&h["not_rankable"], "bm-quar"), &json!(["status is quarantined: only active benchmarks are compared"]));
    assert_eq!(h["not_rankable"].as_array().unwrap().len(), 2, "{h}");

    // Every model: a benchmark takes its hardest model, so m-2's 0.05 on bm-pass makes it the hardest.
    assert_eq!(all["model"], Value::Null);
    assert_eq!(ids(&all["hardest"]["bounded"])[0], "bm-pass", "{}", all["hardest"]);
    assert_eq!(all["hardest"]["bounded"][0]["model"], "m-2");
    assert_eq!(all["hardest"]["bounded"][0]["control_share_of_saturation"], 0.05);
    assert_eq!(all["hardest_benchmark"], "bm-pass");

    // Most sensitive: median |logit lift| over the control spread; bm-gap-a's tight controls and big lifts win.
    let ms = &m1["most_sensitive"];
    assert_eq!(ids(&ms["ranked"]), ["bm-gap-a", "bm-gap-b"], "{ms}");
    assert_eq!(m1["most_sensitive_benchmark"], "bm-gap-a");
    let a = &ms["ranked"][0];
    assert_eq!(a["theories"], 3, "{a}");
    assert_eq!(a["rank"], 1);
    let ratio = a["median_abs_lift"].as_f64().unwrap() / a["control_spread_used"].as_f64().unwrap();
    assert!((a["sensitivity"].as_f64().unwrap() - ratio).abs() < 1e-12, "{a}");
    assert!(ms["ranked"][1]["sensitivity"].as_f64().unwrap() < a["sensitivity"].as_f64().unwrap());
    // the lift is question_pooled_lift's: with one benchmark and one model a theory's lift is its single study's delta
    let view = tool(&s, "question_pooled_lift", json!({"question_id": "QC"})).await;
    let up = view["theories"].as_array().unwrap().iter().find(|t| t["theory_id"] == "TH-UP").unwrap();
    let study = up["studies"].as_array().unwrap().iter().find(|x| x["benchmark_id"] == "bm-gap-a" && x["model"] == "m-1").unwrap();
    let up_a = a["theory_lifts"].as_array().unwrap().iter().find(|t| t["theory_id"] == "TH-UP").unwrap();
    assert_eq!(up_a["lift"], study["delta"], "{up_a} vs {study}");
    let nr = &ms["not_rankable"];
    assert_eq!(reasons(nr, "bm-thin"), &json!(["fewer than 2 theories with a lift (1: TH-UP)"]));
    assert_eq!(reasons(nr, "bm-pass"), &json!(["not scored with log_gap_score (official scorer overall_pass_rate): the logit lift is computed on log_gap_score only"]));
    assert_eq!(reasons(nr, "bm-quar"), &json!(["status is quarantined: only active benchmarks are compared"]));
    assert_eq!(nr.as_array().unwrap().len(), 5, "bm-thin, bm-pass, bm-speed, bm-one, bm-quar: {nr}");

    // A model with no runs: nothing is rankable, and each benchmark says why.
    let none = tool(&s, "compare_benchmarks", json!({"model": "m-404"})).await;
    assert!(none["hardest_benchmark"].is_null() && none["most_sensitive_benchmark"].is_null(), "{none}");
    assert_eq!(reasons(&none["hardest"]["not_rankable"], "bm-gap-a"), &json!(["fewer than 2 control runs (most on one model: 0)"]));
    s.stop().await;
}

#[tokio::test]
async fn question_answer_ranks_its_benchmarks_with_compare_benchmarks() {
    let s = start().await;
    seed(&s).await;
    let r = tool(&s, "question_answer", json!({"question_id": "QC"})).await;
    let a = &r["answers"][0];
    let bc = &a["benchmark_comparison"];
    assert_eq!(bc["most_sensitive_benchmark"], "bm-gap-a", "{bc}");
    // among the question's own benchmarks (every model): bm-pass is hardest through m-2
    assert_eq!(bc["hardest_benchmark"], "bm-pass", "{bc}");
    let by_id = |id: &str| a["benchmarks"].as_array().unwrap().iter().find(|b| b["benchmark_id"] == id).unwrap()["comparison"].clone();
    let gap_a = by_id("bm-gap-a");
    assert_eq!((gap_a["sensitivity"]["list"].as_str(), gap_a["sensitivity"]["rank"].as_u64()), (Some("ranked"), Some(1)), "{gap_a}");
    assert_eq!(gap_a["hardness"]["list"], "bounded", "{gap_a}");
    let pass = by_id("bm-pass");
    assert_eq!(pass["hardness"]["rank"], 1, "{pass}");
    assert_eq!(pass["sensitivity"]["list"], "not_rankable", "{pass}");
    assert!(pass["sensitivity"]["reasons"][0].as_str().unwrap().starts_with("not scored with log_gap_score"), "{pass}");
    // the same figures as compare_benchmarks run over every benchmark
    let all = tool(&s, "compare_benchmarks", json!({})).await;
    let row = all["most_sensitive"]["ranked"].as_array().unwrap().iter().find(|r| r["benchmark_id"] == "bm-gap-a").unwrap();
    assert_eq!(gap_a["sensitivity"]["sensitivity"], row["sensitivity"], "{gap_a}");
    s.stop().await;
}
