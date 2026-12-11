//! question_answer and the Questions view agree on the lead and its lift: both come from one service function
//! (question_pooled_lift), which the viewer reads at GET /api/v1/questions/{question_id}/pooled-lift.
//!
//! emcp-testkit needs one process per test, so run this file with nextest: `cargo nextest run --test v2_pooled_lift`.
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

/// One run on `bench` passing the first `passed` of ten items.
async fn run(s: &TestServer, id: &str, bench: &str, model: &str, theory: Option<&str>, passed: usize) {
    let outcomes: Vec<Value> =
        (0..10).map(|i| json!({"item_id": format!("t{i}"), "status": if i < passed { "passed" } else { "failed" }})).collect();
    let r = json!({"run_id": id, "benchmark_id": bench, "arm": theory.unwrap_or("CONTROL"), "theory_id": theory, "model": model,
        "wave": "w1", "status": "ok", "tags": {"question": "QL"}, "outcomes": outcomes});
    let (st, b) = s.rest().post("/api/v1/runs", &r, None).await;
    assert_eq!(st, 201, "{b}");
}

/// QL on two log_gap_score benchmarks and two models: TH-UP lifts the score, TH-FLAT does not, TH-ONE has a single
/// run and TH-NONE none; a jeffreys_net_bits benchmark is linked too and pools nothing.
async fn seed(s: &TestServer) {
    let rest = s.rest();
    for (id, scorer) in [("bm-gap-a", "log_gap_score"), ("bm-gap-b", "log_gap_score"), ("bm-bits", "jeffreys_net_bits")] {
        let b = json!({"benchmark_id": id, "type": "spec_fidelity", "version": "v1", "official_scorer": scorer, "official_scorer_direction": "higher"});
        let (st, body) = rest.post("/api/v1/benchmarks", &b, None).await;
        assert_eq!(st, 201, "{body}");
    }
    let q = json!({"question_id": "QL", "title": "Lift", "question": "Which theory lifts progress most?", "benchmark_ids": ["bm-gap-a", "bm-gap-b", "bm-bits"]});
    assert_eq!(rest.post("/api/v1/questions", &q, None).await.0, 201);
    for id in ["TH-FLAT", "TH-UP", "TH-ONE", "TH-NONE"] {
        assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": id, "name": id.to_lowercase(), "question_id": "QL"}), None).await.0, 201);
    }
    // The Questions view lists the question's linked theories (list_questions.theory_ids).
    let links = json!({"theory_ids": ["TH-FLAT", "TH-UP", "TH-ONE", "TH-NONE"]});
    let (st, body) = rest.call("PUT", "/api/v1/questions/QL/links", Some(&links), &[]).await;
    assert_eq!(st, 200, "{body}");
    let mut n = 0;
    let mut next = || { n += 1; format!("r{n}") };
    for (bench, model, ctrl, up, flat) in [
        ("bm-gap-a", "m-1", [3, 4, 3, 5], [7, 8, 6, 8], [3, 4, 4, 3]),
        ("bm-gap-a", "m-2", [5, 5, 6, 4], [6, 7, 8, 7], [5, 4, 6, 5]),
        ("bm-gap-b", "m-1", [1, 2, 1, 2], [2, 4, 3, 3], [1, 1, 2, 2]),
        ("bm-bits", "m-1", [3, 3, 4, 4], [9, 9, 9, 9], [1, 1, 1, 1]),
    ] {
        for p in ctrl { run(s, &next(), bench, model, None, p).await; }
        for p in up { run(s, &next(), bench, model, Some("TH-UP"), p).await; }
        for p in flat { run(s, &next(), bench, model, Some("TH-FLAT"), p).await; }
    }
    run(s, &next(), "bm-gap-b", "m-2", None, 2).await;
    run(s, &next(), "bm-gap-b", "m-2", None, 3).await;
    run(s, &next(), "bm-gap-b", "m-2", Some("TH-ONE"), 9).await;
}

#[tokio::test]
async fn question_answer_and_the_questions_view_agree_on_the_lead_and_its_lift() {
    let s = start().await;
    seed(&s).await;

    // The view's data (what the viewer renders) over REST, and the same read as an MCP tool.
    let (st, view) = s.rest().get("/api/v1/questions/QL/pooled-lift", None).await;
    assert_eq!(st, 200, "{view}");
    assert_eq!(tool(&s, "question_pooled_lift", json!({"question_id": "QL"})).await, view, "MCP and REST answer the same");
    let theories = view["theories"].as_array().unwrap_or_else(|| panic!("{view}"));
    let order: Vec<&str> = theories.iter().map(|t| t["theory_id"].as_str().unwrap()).collect();
    assert_eq!(view["lead"], "TH-UP", "{view}");
    assert_eq!(order[0], "TH-UP", "{view}");
    assert_eq!(*order.last().unwrap(), "TH-NONE", "a theory with no study is last: {view}");
    let up = &theories[0];
    assert_eq!(up["pooled"]["k"], 3, "three (benchmark x model) studies on the active log-gap benchmarks: {up}");
    assert!(up["pooled"]["delta"].as_f64().unwrap() > 0.0, "{up}");
    assert!(up["studies"].as_array().unwrap().iter().all(|s| s["benchmark_id"] != "bm-bits"), "jeffreys_net_bits pools nothing: {up}");
    let weights: f64 = up["studies"].as_array().unwrap().iter().map(|s| s["weight_pct"].as_f64().unwrap()).sum();
    assert!((weights - 100.0).abs() < 1e-9, "{up}");
    let one = theories.iter().find(|t| t["theory_id"] == "TH-ONE").unwrap();
    assert_eq!(one["pooled"]["verdict"], "NEEDS_RUNS", "a single treatment run is not a powered study: {one}");
    assert!(theories.iter().find(|t| t["theory_id"] == "TH-NONE").unwrap()["pooled"].is_null(), "{view}");

    // question_answer reports the same lead, the same lift and the same order.
    let r = tool(&s, "question_answer", json!({"question_id": "QL"})).await;
    let a = &r["answers"][0];
    assert_eq!(a["lead_basis"], "pooled_logit_lift", "{a}");
    assert_eq!(a["lead"]["theory_id"], view["lead"], "{a}");
    assert_eq!(a["lead"]["lift"], up["pooled"], "the lead's lift is the view's, figure for figure: {a}");
    assert_eq!(a["pooled_lift"], view, "{a}");
    let answered: Vec<&str> = std::iter::once(&a["lead"]).chain(a["runners_up"].as_array().unwrap()).map(|t| t["theory_id"].as_str().unwrap()).collect();
    assert_eq!(answered, order[..answered.len()], "{a}");
    for t in a["runners_up"].as_array().unwrap() {
        let v = theories.iter().find(|x| x["theory_id"] == t["theory_id"]).unwrap();
        assert_eq!(t["lift"], v["pooled"], "{t}");
    }
    // the gated Hedges g pooling stays beside it
    assert!(a["lead"].get("pooled").is_some(), "{a}");

    // REST question_answer agrees too; an unknown question is not found.
    let (_, rest) = s.rest().get("/api/v1/questions/answer?question_id=QL", None).await;
    assert_eq!(rest["answers"][0]["lead"], a["lead"], "{rest}");
    let (st, _) = s.rest().get("/api/v1/questions/Q404/pooled-lift", None).await;
    assert_eq!(st, 404);
    s.stop().await;
}
