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
/// run and TH-NONE none; a recall_gold benchmark (no log_gap_score) is linked too and pools nothing.
async fn seed(s: &TestServer) {
    let rest = s.rest();
    for (id, scorer) in [("bm-gap-a", "log_gap_score"), ("bm-gap-b", "log_gap_score"), ("bm-recall", "recall_gold")] {
        let b = json!({"benchmark_id": id, "type": "spec_fidelity", "version": "v1", "official_scorer": scorer, "official_scorer_direction": "higher"});
        let (st, body) = rest.post("/api/v1/benchmarks", &b, None).await;
        assert_eq!(st, 201, "{body}");
    }
    let q = json!({"question_id": "QL", "title": "Lift", "question": "Which theory lifts progress most?", "benchmark_ids": ["bm-gap-a", "bm-gap-b", "bm-recall"]});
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
        ("bm-recall", "m-1", [3, 3, 4, 4], [9, 9, 9, 9], [1, 1, 1, 1]),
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
    assert!(up["studies"].as_array().unwrap().iter().all(|s| s["benchmark_id"] != "bm-recall"), "recall_gold without log_gap_score pools nothing: {up}");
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

#[tokio::test]
async fn question_without_log_gap_score_pools_data_dependent_official_scorer() {
    let s = start().await;
    let rest = s.rest();
    // A question whose sole active benchmark uses theories_extracted (data_dependent, floor=0, ceiling=pool_size),
    // with no log_gap_score registered (the Q4 theory-yield-q4 shape).
    let b = json!({
        "benchmark_id": "theory-yield-q4-test",
        "type": "literature_discovery",
        "version": "pool-v3",
        "official_scorer": "theories_extracted",
        "official_scorer_direction": "higher",
        "official_scorer_unit": "theories",
        "measurement_class": "continuous"
    });
    let (st, body) = rest.post("/api/v1/benchmarks", &b, None).await;
    assert_eq!(st, 201, "{body}");
    let q = json!({
        "question_id": "QY",
        "title": "Yield",
        "question": "Which method extracts more theories?",
        "benchmark_ids": ["theory-yield-q4-test"]
    });
    assert_eq!(rest.post("/api/v1/questions", &q, None).await.0, 201);
    for id in ["TH-Y1", "TH-Y2"] {
        assert_eq!(
            rest.post("/api/v1/theories/submit", &json!({"theory_id": id, "name": id, "question_id": "QY"}), None).await.0,
            201
        );
    }
    let (st, body) = rest.call("PUT", "/api/v1/questions/QY/links", Some(&json!({"theory_ids": ["TH-Y1", "TH-Y2"]})), &[]).await;
    assert_eq!(st, 200, "{body}");

    // Pool of 100 theories: CONTROL yields ~10%, TH-Y1 yields ~35% (3 runs), TH-Y2 yields ~12% (1 run).
    let post_run = |id: &str, theory: Option<&str>, passed: usize| {
        let outcomes: Vec<Value> = (0..100)
            .map(|i| json!({"item_id": format!("T-{i:03}"), "status": if i < passed { "passed" } else { "failed" }}))
            .collect();
        json!({
            "run_id": id,
            "benchmark_id": "theory-yield-q4-test",
            "arm": theory.unwrap_or("CONTROL"),
            "theory_id": theory,
            "model": "claude-sonnet-5-5",
            "wave": "w1",
            "status": "ok",
            "tags": {"question": "QY"},
            "outcomes": outcomes
        })
    };
    for (id, p) in [("c1", 9), ("c2", 10), ("c3", 11)] {
        assert_eq!(rest.post("/api/v1/runs", &post_run(id, None, p), None).await.0, 201);
    }
    for (id, p) in [("t1", 32), ("t2", 35), ("t3", 38)] {
        assert_eq!(rest.post("/api/v1/runs", &post_run(id, Some("TH-Y1"), p), None).await.0, 201);
    }
    assert_eq!(rest.post("/api/v1/runs", &post_run("t4", Some("TH-Y2"), 12), None).await.0, 201);

    let (st, view) = rest.get("/api/v1/questions/QY/pooled-lift", None).await;
    assert_eq!(st, 200, "{view}");
    assert_eq!(view["scorer_id"], "log_gap_score", "{view}");
    assert_eq!(view["lead"], "TH-Y1", "{view}");
    let bo = view["benchmark_order"].as_array().unwrap();
    assert_eq!(bo.len(), 1, "{view}");
    assert_eq!(bo[0]["benchmark_id"], "theory-yield-q4-test", "{view}");
    let ctrl_med = bo[0]["control_median_hardest"].as_f64().unwrap();
    assert!(ctrl_med > 0.0 && ctrl_med < 0.25, "log_gap control progress for 10/100 should be in (0, 0.25): {view}");

    let theories = view["theories"].as_array().unwrap();
    let y1 = theories.iter().find(|t| t["theory_id"] == "TH-Y1").unwrap();
    assert_eq!(y1["rank"], 1, "{y1}");
    assert_eq!(y1["pooled"]["verdict"], "SIGNIFICANT_GAIN", "{y1}");
    assert!(y1["pooled"]["delta"].as_f64().unwrap() > 1.0, "{y1}");
    assert!(y1["treatment_min"].as_f64().unwrap() > ctrl_med, "{y1}");
    assert!(y1["treatment_max"].as_f64().unwrap() > y1["treatment_min"].as_f64().unwrap(), "{y1}");
    let y2 = theories.iter().find(|t| t["theory_id"] == "TH-Y2").unwrap();
    assert_eq!(y2["pooled"]["verdict"], "NEEDS_RUNS", "{y2}");

    // question_answer agrees on lead and lift.
    let qa = tool(&s, "question_answer", json!({"question_id": "QY"})).await;
    assert_eq!(qa["answers"][0]["lead"]["theory_id"], "TH-Y1", "{qa}");
    assert_eq!(qa["answers"][0]["lead"]["lift"], y1["pooled"], "{qa}");
    s.stop().await;
}

#[tokio::test]
async fn jeffreys_net_bits_benchmark_auto_registers_log_gap_score_and_pools() {
    let s = start().await;
    let rest = s.rest();
    let b = json!({
        "benchmark_id": "bm-auto-bits",
        "type": "spec_fidelity",
        "version": "v1",
        "official_scorer": "jeffreys_net_bits",
        "official_scorer_direction": "higher",
        "measurement_class": "binary_battery"
    });
    let (st, body) = rest.post("/api/v1/benchmarks", &b, None).await;
    assert_eq!(st, 201, "{body}");

    // log_gap_score is auto-registered alongside jeffreys_net_bits.
    let (st, bm) = rest.get("/api/v1/benchmarks/bm-auto-bits", None).await;
    assert_eq!(st, 200, "{bm}");
    let scorer_ids: Vec<&str> = bm["scorers"].as_array().unwrap().iter().filter_map(|x| x["scorer_id"].as_str()).collect();
    assert!(scorer_ids.contains(&"jeffreys_net_bits"), "{bm}");
    assert!(scorer_ids.contains(&"log_gap_score"), "log_gap_score should be auto-registered: {bm}");

    // Runs on bm-auto-bits pool into question_pooled_lift using log_gap_score.
    let q = json!({"question_id": "QL", "title": "Auto", "question": "Does log_gap_score pool?", "benchmark_ids": ["bm-auto-bits"]});
    assert_eq!(rest.post("/api/v1/questions", &q, None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-A1", "name": "a1", "question_id": "QL"}), None).await.0, 201);
    assert_eq!(rest.call("PUT", "/api/v1/questions/QL/links", Some(&json!({"theory_ids": ["TH-A1"]})), &[]).await.0, 200);
    for (i, p) in [3, 4, 3, 4].into_iter().enumerate() {
        run(&s, &format!("ac{i}"), "bm-auto-bits", "m-1", None, p).await;
    }
    for (i, p) in [8, 9, 8, 9].into_iter().enumerate() {
        run(&s, &format!("at{i}"), "bm-auto-bits", "m-1", Some("TH-A1"), p).await;
    }
    let (st, view) = rest.get("/api/v1/questions/QL/pooled-lift", None).await;
    assert_eq!(st, 200, "{view}");
    assert_eq!(view["scorer_id"], "log_gap_score", "{view}");
    assert_eq!(view["lead"], "TH-A1", "{view}");
    assert_eq!(view["theories"][0]["pooled"]["verdict"], "SIGNIFICANT_GAIN", "{view}");
    s.stop().await;
}

#[tokio::test]
async fn submit_theory_links_to_question_without_manual_put_links() {
    let s = start().await;
    let rest = s.rest();
    let b = json!({
        "benchmark_id": "bm-submit-link",
        "type": "spec_fidelity",
        "version": "v1",
        "official_scorer": "jeffreys_net_bits",
        "official_scorer_direction": "higher",
        "measurement_class": "binary_battery"
    });
    assert_eq!(rest.post("/api/v1/benchmarks", &b, None).await.0, 201);
    let q = json!({"question_id": "QL", "title": "Submit link", "question": "Does submit_theory auto-link?", "benchmark_ids": ["bm-submit-link"]});
    assert_eq!(rest.post("/api/v1/questions", &q, None).await.0, 201);
    // Submit theory WITHOUT calling PUT /api/v1/questions/QL/links.
    assert_eq!(
        rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-S1", "name": "s1", "question_id": "QL"}), None).await.0,
        201
    );
    for (i, p) in [3, 4, 3, 4].into_iter().enumerate() {
        run(&s, &format!("sc{i}"), "bm-submit-link", "m-1", None, p).await;
    }
    for (i, p) in [8, 9, 8, 9].into_iter().enumerate() {
        run(&s, &format!("st{i}"), "bm-submit-link", "m-1", Some("TH-S1"), p).await;
    }
    let (st, view) = rest.get("/api/v1/questions/QL/pooled-lift", None).await;
    assert_eq!(st, 200, "{view}");
    assert_eq!(view["lead"], "TH-S1", "submit_theory must link TH-S1 into question_theories: {view}");
    assert_eq!(view["theories"][0]["pooled"]["verdict"], "SIGNIFICANT_GAIN", "{view}");
    s.stop().await;
}
