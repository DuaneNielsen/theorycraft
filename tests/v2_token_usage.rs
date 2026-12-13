//! Integration tests for GET /api/v1/token-usage and MCP get_token_usage.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::json;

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

async fn seed(s: &TestServer) {
    let rest = s.rest();
    assert_eq!(
        rest.post(
            "/api/v1/benchmarks",
            &json!({"benchmark_id": "bm-a", "type": "eval", "version": "v1", "official_scorer": "overall_pass_rate"}),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.post(
            "/api/v1/benchmarks",
            &json!({"benchmark_id": "bm-b", "type": "eval", "version": "v1", "official_scorer": "overall_pass_rate"}),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.post(
            "/api/v1/questions",
            &json!({"question_id": "Q1", "title": "Question One", "benchmark_ids": ["bm-a", "bm-b"]}),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.post(
            "/api/v1/questions",
            &json!({"question_id": "Q2", "title": "Question Two", "benchmark_ids": ["bm-b"]}),
            None
        )
        .await
        .0,
        201
    );
    // Two theories: TH-A on Q1 and TH-B on Q2 (both start as testing per status_guard)
    assert_eq!(
        rest.post(
            "/api/v1/theories",
            &json!({"theory_id": "TH-DEC", "name": "Theory One", "owner_question_id": "Q1", "status": "testing"}),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.post(
            "/api/v1/theories",
            &json!({"theory_id": "TH-INC", "name": "Inconclusive Theory", "owner_question_id": "Q2", "status": "testing"}),
            None
        )
        .await
        .0,
        201
    );

    // Control runs on bm-a (Hydrogen, 2 runs with different pass rates so control_sd > 0)
    assert_eq!(
        rest.post(
            "/api/v1/runs",
            &json!({
                "run_id": "ctrl-1", "benchmark_id": "bm-a", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium",
                "wave": "w1", "status": "ok", "tokens": 1000, "agent_time_s": 10.0, "tags": {"question": "Q1"},
                "outcomes": [{"item_id": "i1", "status": "passed"}, {"item_id": "i2", "status": "failed"}]
            }),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.post(
            "/api/v1/runs",
            &json!({
                "run_id": "ctrl-2", "benchmark_id": "bm-a", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium",
                "wave": "w1", "status": "ok", "tokens": 2000, "agent_time_s": 20.0, "tags": {"question": "Q1"},
                "outcomes": [{"item_id": "i1", "status": "passed"}, {"item_id": "i2", "status": "passed"}]
            }),
            None
        )
        .await
        .0,
        201
    );
    // Decided theory run (Sonnet)
    assert_eq!(
        rest.post(
            "/api/v1/runs",
            &json!({
                "run_id": "dec-1", "benchmark_id": "bm-a", "arm": "TH-DEC", "theory_id": "TH-DEC",
                "model": "claude-sonnet-5-5", "wave": "w1", "status": "ok", "tokens": 4000, "agent_time_s": 30.0,
                "tags": {"question": "Q1"},
                "outcomes": [{"item_id": "i1", "status": "passed"}, {"item_id": "i2", "status": "passed"}]
            }),
            None
        )
        .await
        .0,
        201
    );
    // Inconclusive theory run (Codex) on Q2 / bm-b
    assert_eq!(
        rest.post(
            "/api/v1/runs",
            &json!({
                "run_id": "inc-1", "benchmark_id": "bm-b", "arm": "TH-INC", "theory_id": "TH-INC",
                "model": "gpt-6-codex", "wave": "w2", "status": "ok", "tokens": 6000, "agent_time_s": 40.0,
                "tags": {"question": "Q2"},
                "outcomes": [{"item_id": "i1", "status": "failed"}]
            }),
            None
        )
        .await
        .0,
        201
    );
    // Invalid run: record ok then invalidate (excluded by default)
    assert_eq!(
        rest.post(
            "/api/v1/runs",
            &json!({
                "run_id": "bad-1", "benchmark_id": "bm-b", "arm": "TH-INC", "theory_id": "TH-INC",
                "model": "gpt-6-codex", "wave": "w2", "status": "ok", "tokens": 99999, "agent_time_s": 1.0,
                "tags": {"question": "Q2"},
                "outcomes": [{"item_id": "i1", "status": "failed"}]
            }),
            None
        )
        .await
        .0,
        201
    );
    let (ist, ibody) = rest
        .post(
            "/api/v1/runs/invalidate",
            &json!({"run_ids": ["bad-1"], "reason": "instrument defect", "cause": "instrument_defect", "analysis_ref": "docs/defect.md"}),
            None,
        )
        .await;
    assert_eq!(ist, 200, "{ibody}");
    assert_eq!(ibody["count"], 1, "{ibody}");
}

#[tokio::test]
async fn token_usage_views_filters_and_efficiency() {
    let s = start().await;
    seed(&s).await;

    let (st, body) = s.rest().get("/api/v1/token-usage", None).await;
    assert_eq!(st, 200, "{body}");

    // Summary excludes invalid run (99999) by default: 1000 + 2000 + 4000 + 6000 = 13000
    assert_eq!(body["summary"]["total_tokens"], 13000);
    assert_eq!(body["summary"]["total_runs"], 4);
    assert_eq!(body["summary"]["control_tokens"], 3000);
    assert_eq!(body["summary"]["decided_tokens"], 0);
    assert_eq!(body["summary"]["inconclusive_tokens"], 10000);
    assert_eq!(body["summary"]["decided_share_pct"], 0.0);

    // 1. Per question
    let qs = body["by_question"].as_array().unwrap();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[0]["question_id"], "Q1");
    assert_eq!(qs[0]["total_tokens"], 7000);
    assert_eq!(qs[1]["question_id"], "Q2");
    assert_eq!(qs[1]["total_tokens"], 6000);

    // 2. Per theory (ranked by tokens desc)
    let ths = body["by_theory"].as_array().unwrap();
    assert_eq!(ths.len(), 2);
    assert_eq!(ths[0]["theory_id"], "TH-INC");
    assert_eq!(ths[0]["total_tokens"], 6000);
    assert_eq!(ths[1]["theory_id"], "TH-DEC");
    assert_eq!(ths[1]["total_tokens"], 4000);

    // 3. Per benchmark (with control noise on bm-a)
    let bms = body["by_benchmark"].as_array().unwrap();
    let bm_a = bms.iter().find(|b| b["benchmark_id"] == "bm-a").unwrap();
    assert_eq!(bm_a["total_tokens"], 7000);
    assert_eq!(bm_a["control_n"], 2);
    assert!(bm_a["control_sd"].as_f64().unwrap() > 0.0);

    // 4. Per pool (Codex 6000, Sonnet 4000, Hydrogen 3000)
    let pools = body["by_pool"].as_array().unwrap();
    assert_eq!(pools[0]["pool"], "Codex");
    assert_eq!(pools[1]["pool"], "Sonnet");
    assert_eq!(pools[2]["pool"], "Hydrogen");

    // 5. Over time (by_day and by_wave)
    assert!(!body["over_time"]["by_day"].as_array().unwrap().is_empty());
    let waves = body["over_time"]["by_wave"].as_array().unwrap();
    assert_eq!(waves.len(), 2);

    // Filter by question=Q1 and pool=Sonnet
    let (st2, filtered) = s.rest().get("/api/v1/token-usage?question=Q1&pool=Sonnet", None).await;
    assert_eq!(st2, 200, "{filtered}");
    assert_eq!(filtered["summary"]["total_tokens"], 4000);
    assert_eq!(filtered["summary"]["total_runs"], 1);

    // Also callable via MCP tool get_token_usage
    let mcp = s.mcp(None).await.call("get_token_usage", json!({"question": "Q2"}), Default::default()).await;
    assert_eq!(mcp["isError"].as_bool(), Some(false), "{mcp}");
    assert_eq!(mcp["structuredContent"]["summary"]["total_tokens"], 6000);
}
