//! End-to-end integration tests for the `submit_theory` clarity/jargon-rejecter gate
//! backed by the TypeSafe System One (Jev) `/v1/systemone` API.
//!
//! Uses `emcp-testkit` (one process per test): run with `cargo nextest run --test v2_clarity_gate`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn start_ledger() -> TestServer {
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\nauth: {{enabled: false, mode: optional}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn create_question(s: &TestServer, qid: &str) {
    let (st, body) = s
        .rest()
        .post(
            "/api/v1/questions",
            &json!({
                "question_id": qid,
                "title": "How to improve code-generation accuracy?",
                "baseline_model": "test-model-1"
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "create_question failed: {body}");
}

async fn mcp_call(s: &TestServer, tool: &str, args: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": args}
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let data = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .last()
        .unwrap_or(&text);
    (status, serde_json::from_str(data.trim()).unwrap_or(Value::Null))
}

#[derive(Clone)]
struct MockJev {
    status: StatusCode,
    response: Value,
    calls: Arc<AtomicUsize>,
    last_body: Arc<Mutex<Option<Value>>>,
}

async fn spawn_mock_jev(
    status: StatusCode,
    response: Value,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Option<Value>>>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let last_body = Arc::new(Mutex::new(None));
    let state = MockJev {
        status,
        response,
        calls: calls.clone(),
        last_body: last_body.clone(),
    };
    let app = Router::new()
        .route(
            "/v1/systemone",
            post(|State(st): State<MockJev>, Json(body): Json<Value>| async move {
                st.calls.fetch_add(1, Ordering::SeqCst);
                *st.last_body.lock().unwrap() = Some(body);
                (st.status, Json(st.response.clone()))
            }),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), calls, last_body)
}

#[tokio::test]
async fn unconfigured_clarity_judge_passes_through() {
    backend::select_testkit_backend();
    unsafe {
        std::env::remove_var("TYPESAFE_API_KEY");
        std::env::remove_var("THEORYCRAFT_JEV_API_KEY");
        std::env::remove_var("THEORYCRAFT_JEV_BASE_URL");
    }

    let s = start_ledger().await;
    create_question(&s, "Q1").await;

    let (st, body) = s
        .rest()
        .post(
            "/api/v1/theories/submit",
            &json!({
                "theory_id": "TH-100",
                "name": "Phase 3a v5",
                "question_id": "Q1",
                "hypothesis": "Ablation of TH-156"
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "expected 201 pass-through, got {st}: {body}");
    assert_eq!(body["ok"], true);

    let (lst, list_body) = s.rest().get("/api/v1/theories", None).await;
    assert_eq!(lst, 200);
    let theories = list_body["theories"].as_array().expect("theories array");
    assert!(theories.iter().any(|t| t["theory_id"] == "TH-100"));
}

#[tokio::test]
async fn jev_clear_verdict_persists_theory() {
    backend::select_testkit_backend();
    let (base_url, calls, last_body) = spawn_mock_jev(
        StatusCode::OK,
        json!({
            "model": "jev-1.14.0",
            "answers": {
                "self_contained": {"type": "noul", "noul": 0.94},
                "free_of_internal_jargon": {"type": "noul", "noul": 0.94}
            },
            "usage": {"input_tokens": 412, "output_tokens": 40}
        }),
    )
    .await;
    unsafe {
        std::env::set_var("TYPESAFE_API_KEY", "test-key");
        std::env::set_var("THEORYCRAFT_JEV_BASE_URL", &base_url);
        std::env::remove_var("THEORYCRAFT_JEV_THRESHOLD");
    }

    let s = start_ledger().await;
    create_question(&s, "Q1").await;

    let (st, body) = s
        .rest()
        .post(
            "/api/v1/theories/submit",
            &json!({
                "theory_id": "TH-200",
                "name": "Self-consistency majority voting (N=4)",
                "question_id": "Q1",
                "hypothesis": "Sample 4 independent chain-of-thought solutions at temperature 0.7 and select the majority answer."
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "expected 201 created, got {st}: {body}");
    assert_eq!(body["ok"], true);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let sent = last_body
        .lock()
        .unwrap()
        .clone()
        .expect("Jev should have received request body");
    assert_eq!(
        sent["state"]["context"],
        "Research question (Q1): How to improve code-generation accuracy?"
    );

    let (lst, list_body) = s.rest().get("/api/v1/theories", None).await;
    assert_eq!(lst, 200);
    let theories = list_body["theories"].as_array().expect("theories array");
    assert!(theories.iter().any(|t| t["theory_id"] == "TH-200"));
}

#[tokio::test]
async fn jev_jargon_verdict_rejects_422_and_does_not_persist() {
    backend::select_testkit_backend();
    let (base_url, calls, _last_body) = spawn_mock_jev(
        StatusCode::OK,
        json!({
            "model": "jev-1.14.0",
            "answers": {
                "self_contained": {"type": "noul", "noul": 0.23},
                "free_of_internal_jargon": {"type": "noul", "noul": 0.02}
            },
            "usage": {"input_tokens": 471, "output_tokens": 43}
        }),
    )
    .await;
    unsafe {
        std::env::set_var("TYPESAFE_API_KEY", "test-key");
        std::env::set_var("THEORYCRAFT_JEV_BASE_URL", &base_url);
        std::env::remove_var("THEORYCRAFT_JEV_THRESHOLD");
    }

    let s = start_ledger().await;
    create_question(&s, "Q1").await;

    // 1. REST submit_theory -> HTTP 422 JARGON_REJECTED
    let (st, body) = s
        .rest()
        .post(
            "/api/v1/theories/submit",
            &json!({
                "theory_id": "TH-300",
                "name": "Ablation of TH-156: Phase 3a without Phase 3b on v5/v2",
                "question_id": "Q1",
                "hypothesis": "Run Phase 3a without Phase 3b on v5/v2."
            }),
            None,
        )
        .await;
    assert_eq!(st, 422, "expected 422 JARGON_REJECTED, got {st}: {body}");
    assert_eq!(body["error"]["code"], "JARGON_REJECTED");
    let details = &body["error"]["details"];
    assert_eq!(details["scores"]["self_contained"], 0.23);
    assert_eq!(details["scores"]["free_of_internal_jargon"], 0.02);
    assert_eq!(details["threshold"], 0.5);
    let failed = details["failed_checks"].as_array().expect("failed_checks");
    assert_eq!(failed.len(), 2);
    assert!(failed.iter().any(|v| v == "self_contained"));
    assert!(failed.iter().any(|v| v == "free_of_internal_jargon"));
    assert!(
        details["rewrite_guidance"]
            .as_str()
            .unwrap_or("")
            .contains("plain, self-contained English")
    );

    // 2. MCP submit_theory -> rejected with JARGON_REJECTED
    let (mcp_st, mcp_body) = mcp_call(
        &s,
        "submit_theory",
        json!({
            "theory_id": "TH-301",
            "name": "Phase 3a v5",
            "question_id": "Q1",
            "hypothesis": "Ablation of TH-156"
        }),
    )
    .await;
    assert_eq!(mcp_st, 200);
    assert_eq!(mcp_body["result"]["isError"], true, "MCP must flag isError: {mcp_body}");
    let mcp_text = mcp_body["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        mcp_text.contains("JARGON_REJECTED"),
        "expected JARGON_REJECTED in MCP error: {mcp_body}"
    );

    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 3. Neither rejected theory was persisted
    let (lst, list_body) = s.rest().get("/api/v1/theories", None).await;
    assert_eq!(lst, 200);
    let theories = list_body["theories"].as_array().expect("theories array");
    assert!(
        !theories.iter().any(|t| t["theory_id"] == "TH-300" || t["theory_id"] == "TH-301"),
        "rejected theories must not be persisted: {theories:?}"
    );
}

#[tokio::test]
async fn jev_503_fails_open_gracefully() {
    backend::select_testkit_backend();
    let (base_url, calls, _last_body) = spawn_mock_jev(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": "service unavailable"}),
    )
    .await;
    unsafe {
        std::env::set_var("TYPESAFE_API_KEY", "test-key");
        std::env::set_var("THEORYCRAFT_JEV_BASE_URL", &base_url);
        std::env::remove_var("THEORYCRAFT_JEV_THRESHOLD");
    }

    let s = start_ledger().await;
    create_question(&s, "Q1").await;

    let (st, body) = s
        .rest()
        .post(
            "/api/v1/theories/submit",
            &json!({
                "theory_id": "TH-400",
                "name": "Phase 3a v5",
                "question_id": "Q1",
                "hypothesis": "Ablation of TH-156"
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "503 must fail open to 201, got {st}: {body}");
    assert_eq!(body["ok"], true);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let (lst, list_body) = s.rest().get("/api/v1/theories", None).await;
    assert_eq!(lst, 200);
    let theories = list_body["theories"].as_array().expect("theories array");
    assert!(theories.iter().any(|t| t["theory_id"] == "TH-400"));
}

#[tokio::test]
async fn jev_rate_limit_returns_429_without_calling_jev_or_persisting() {
    backend::select_testkit_backend();
    let (base_url, calls, _last_body) = spawn_mock_jev(
        StatusCode::OK,
        json!({
            "model": "jev-1.14.0",
            "answers": {
                "self_contained": {"type": "noul", "noul": 0.94},
                "free_of_internal_jargon": {"type": "noul", "noul": 0.94}
            },
            "usage": {"input_tokens": 412, "output_tokens": 40}
        }),
    )
    .await;
    unsafe {
        std::env::set_var("TYPESAFE_API_KEY", "test-key");
        std::env::set_var("THEORYCRAFT_JEV_BASE_URL", &base_url);
        std::env::set_var("THEORYCRAFT_JEV_RATE_LIMIT_PER_MIN", "2");
        std::env::set_var("THEORYCRAFT_JEV_RATE_LIMIT_PER_HOUR", "10");
        std::env::remove_var("THEORYCRAFT_JEV_THRESHOLD");
    }

    let s = start_ledger().await;
    create_question(&s, "Q1").await;

    // First 2 submissions succeed and call Jev.
    for (idx, tid) in ["TH-501", "TH-502"].iter().enumerate() {
        let (st, body) = s
            .rest()
            .post(
                "/api/v1/theories/submit",
                &json!({
                    "theory_id": tid,
                    "name": format!("Self-consistency sampling run {}", idx + 1),
                    "question_id": "Q1",
                    "hypothesis": "Sample multiple independent completions and take the majority answer."
                }),
                None,
            )
            .await;
        assert_eq!(st, 201, "submission {tid} should succeed: {body}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 3rd submission within the 1-minute window is rate-limited (429 RATE_LIMITED)
    // WITHOUT calling Jev and WITHOUT persisting TH-503.
    let (st, body) = s
        .rest()
        .post(
            "/api/v1/theories/submit",
            &json!({
                "theory_id": "TH-503",
                "name": "Third submission exceeding per-minute limit",
                "question_id": "Q1",
                "hypothesis": "Sample multiple independent completions and take the majority answer."
            }),
            None,
        )
        .await;
    assert_eq!(st, 429, "expected 429 RATE_LIMITED, got {st}: {body}");
    assert_eq!(body["error"]["code"], "RATE_LIMITED");
    let details = &body["error"]["details"];
    assert_eq!(details["limit_per_min"], 2);
    assert_eq!(details["limit_per_hour"], 10);
    assert!(details["retry_after_secs"].as_u64().unwrap_or(0) >= 1);

    // Jev was NOT called a 3rd time.
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // TH-503 was NOT persisted.
    let (lst, list_body) = s.rest().get("/api/v1/theories", None).await;
    assert_eq!(lst, 200);
    let theories = list_body["theories"].as_array().expect("theories array");
    assert!(
        !theories.iter().any(|t| t["theory_id"] == "TH-503"),
        "rate-limited theory must not be persisted"
    );
}
