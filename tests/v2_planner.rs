//! Native per-question experiment planner over REST, MCP, SSE, and multi-user auth.
//! Run with: `cargo nextest run --test v2_planner`.
use std::path::PathBuf;
use std::time::Duration;

use emcp_testkit::{TestConfig, TestServer};
use futures::StreamExt;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/code_mock.rs"]
mod code_mock;
#[path = "support/issuer.rs"]
mod issuer;
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn open_ledger() -> TestServer {
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn auth_ledger(issuer: &Issuer) -> TestServer {
    let code = code_mock::CodeMock::start().await;
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", {}}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}, api_tokens: {{enabled: true}}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        code.app_yaml(),
        issuer.url
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn mcp_call(s: &TestServer, tool: &str, args: Value, token: Option<&str>) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let r = req
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let body = serde_json::from_str(&text)
        .or_else(|_| {
            text.lines()
                .find_map(|l| l.strip_prefix("data: "))
                .ok_or(())
                .and_then(|d| serde_json::from_str(d).map_err(|_| ()))
        })
        .unwrap_or(json!({"raw": text}));
    (status, body)
}

fn mcp_result_json(body: &Value) -> Value {
    let text = body["result"]["content"][0]["text"].as_str().expect("mcp text content");
    serde_json::from_str(text).expect("json tool output")
}

async fn mint_token(s: &TestServer, jwt: &str, label: &str) -> String {
    let (status, body) = mcp_call(s, "create_api_token", json!({"label": label}), Some(jwt)).await;
    assert_eq!(status, 200, "create_api_token: {body}");
    mcp_result_json(&body)["token"].as_str().expect("api token").to_string()
}

#[tokio::test]
async fn planner_full_lifecycle_rest_mcp_and_sse() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();

    // Seed benchmark, question, and theory over REST.
    let r = http
        .post(format!("{}/api/v1/benchmarks", s.base_url))
        .json(&json!({
            "benchmark_id": "toy-add",
            "type": "spec_fidelity",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "measurement_class": "binary_battery"
        }))
        .send()
        .await
        .unwrap();
    let st = r.status();
    let body = r.text().await.unwrap();
    assert_eq!(st, 201, "create_benchmark: {body}");

    let r = http
        .post(format!("{}/api/v1/questions", s.base_url))
        .json(&json!({
            "question_id": "Q1",
            "title": "Does 1+1=2?",
            "question": "Toy arithmetic benchmark test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .put(format!("{}/api/v1/questions/Q1/links", s.base_url))
        .json(&json!({"benchmark_ids": ["toy-add"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Subscribe to SSE filtered by ?question_id=Q1 before mutating plan.
    let sse_resp = http
        .get(format!("{}/api/v1/events?question_id=Q1", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), 200);
    let mut stream = sse_resp.bytes_stream();

    // 1. Create plan over REST.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan", s.base_url))
        .json(&json!({
            "playbook": "standard-research-loop-v1",
            "wave": "q1w1",
            "benchmarks": ["toy-add"],
            "model": "toy-model",
            "arms": ["CONTROL", "TH-001"],
            "n": 1,
            "calibration_n": 1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let plan: Value = r.json().await.unwrap();
    assert_eq!(plan["question_id"], "Q1");
    assert_eq!(plan["nodes"].as_array().unwrap().len(), 11);
    assert_eq!(plan["summary"]["ready_nodes"], json!(["Q1-FRAME"]));

    // 2. Read plan + next steps over MCP.
    let (st, body) = mcp_call(&s, "next_experiment_steps", json!({"question_id": "Q1"}), None).await;
    assert_eq!(st, 200);
    let next = mcp_result_json(&body);
    assert_eq!(next["ready"][0]["node_id"], "Q1-FRAME");

    // 3. Update & complete FRAME over MCP.
    let (st, _) = mcp_call(
        &s,
        "update_experiment_step",
        json!({"question_id": "Q1", "node_id": "Q1-FRAME", "status": "in_progress"}),
        None,
    )
    .await;
    assert_eq!(st, 200);

    let (st, body) = mcp_call(
        &s,
        "complete_experiment_step",
        json!({"question_id": "Q1", "node_id": "Q1-FRAME", "outcome_note": "baseline set"}),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(mcp_result_json(&body)["ready_nodes"], json!(["Q1-CALIB"]));

    // 4. Record a running CONTROL run, then complete it -> triggers plan.target_reached on Q1-CALIB.
    let r = http
        .post(format!("{}/api/v1/runs", s.base_url))
        .json(&json!({
            "run_id": "RUN-TOY-CTRL-1",
            "benchmark_id": "toy-add",
            "benchmark_rev": "v1",
            "arm": "CONTROL",
            "model": "toy-model",
            "status": "running",
            "tags": {"question": "Q1", "stage": "scored", "task_subset": "all"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .patch(format!("{}/api/v1/runs/RUN-TOY-CTRL-1/complete", s.base_url))
        .json(&json!({"status": "ok", "tokens": 100, "agent_time_s": 0.5}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // 5. Raise & answer a decision checkpoint.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions", s.base_url))
        .json(&json!({
            "decision_id": "Q1-DEC-1",
            "node_id": "Q1W1-PILOT-GATE",
            "question_text": "Approve wave 1?",
            "options": [
                {"key": "approve", "label": "Approve", "text": "Launch scored wave"},
                {"key": "hold", "label": "Hold", "text": "Wait"}
            ],
            "recommended": "approve"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions/Q1-DEC-1/answer", s.base_url))
        .json(&json!({"answer_key": "approve", "answer_note": "ship it"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let ans: Value = r.json().await.unwrap();
    assert_eq!(ans["status"], "answered");
    assert_eq!(ans["answer_key"], "approve");

    // 6. Amend plan to append wave 2.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/amend", s.base_url))
        .json(&json!({
            "reason": "Launch follow-up wave 2",
            "add_wave": "q1w2",
            "benchmarks": ["toy-add"],
            "model": "toy-model",
            "arms": ["CONTROL", "TH-001"],
            "n": 2
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let amended: Value = r.json().await.unwrap();
    assert_eq!(amended["revision"], 2);
    assert!(amended["nodes"].as_array().unwrap().len() > 11);

    // 7. Collect SSE chunks and confirm plan.updated, plan.target_reached, and plan.decision_answered arrived.
    let mut buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                if buf.contains("plan.updated")
                    && buf.contains("plan.target_reached")
                    && buf.contains("plan.decision_answered")
                {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(buf.contains("plan.updated"), "missing plan.updated in SSE: {buf}");
    assert!(buf.contains("plan.target_reached"), "missing plan.target_reached in SSE: {buf}");
    assert!(buf.contains("plan.decision_answered"), "missing plan.decision_answered in SSE: {buf}");
}

#[tokio::test]
async fn planner_auth_runner_token_and_jwt_only_decision_answer() {
    let issuer = Issuer::start().await;
    let s = auth_ledger(&issuer).await;
    let http = reqwest::Client::new();

    let alice_jwt = issuer.token("alice");
    let bob_jwt = issuer.token("bob");

    // Alice creates Q1.
    let r = http
        .post(format!("{}/api/v1/questions", s.base_url))
        .bearer_auth(&alice_jwt)
        .json(&json!({"question_id": "Q1", "title": "Alice Q1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // Mint runner tokens for Alice and Bob.
    let alice_pat = mint_token(&s, &alice_jwt, "alice-runner").await;
    let bob_pat = mint_token(&s, &bob_jwt, "bob-runner").await;

    // Bob's runner token is refused 403 RUNNER_TOKEN_FORBIDDEN on Alice's Q1.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan", s.base_url))
        .bearer_auth(&bob_pat)
        .json(&json!({"playbook": "calibration-only", "benchmarks": ["toy-add"], "model": "m1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["code"], "RUNNER_TOKEN_FORBIDDEN");

    // Alice's runner token CAN create the plan and raise a decision on Alice's Q1.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan", s.base_url))
        .bearer_auth(&alice_pat)
        .json(&json!({"playbook": "calibration-only", "benchmarks": ["toy-add"], "model": "m1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions", s.base_url))
        .bearer_auth(&alice_pat)
        .json(&json!({
            "decision_id": "Q1-DEC-1",
            "node_id": "Q1-CALIB",
            "question_text": "Approve?",
            "options": [{"key": "yes", "label": "Yes", "text": "Proceed"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // Alice's runner token CANNOT answer a human decision (JWT-only!).
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions/Q1-DEC-1/answer", s.base_url))
        .bearer_auth(&alice_pat)
        .json(&json!({"answer_key": "yes"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["code"], "RUNNER_TOKEN_FORBIDDEN");

    // Alice's JWT CAN answer the decision.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions/Q1-DEC-1/answer", s.base_url))
        .bearer_auth(&alice_jwt)
        .json(&json!({"answer_key": "yes", "answer_note": "approved by human"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["status"], "answered");
    assert_eq!(body["answered_by"], "alice");
}
