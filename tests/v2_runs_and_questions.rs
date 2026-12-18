//! Integration tests for:
//! - `TC-T-PLANNER-07`: strict `GET /api/v1/runs` query validation (400 on unknown params) and
//!   strict `question` / `question_id` filtering by `tags.question`.
//! - `TC-T-PLANNER-09`: single-question resource route (`GET`/`PATCH`/`DELETE /api/v1/questions/{question_id}`),
//!   archive visibility on `GET /api/v1/questions`, `status` in `PUT /api/v1/questions/{question_id}/config`,
//!   and owner/auth/runner-token guards.
//!
//! Portable across SQLite and PostgreSQL (`testq cargo nextest run --test v2_runs_and_questions`).
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/code_mock.rs"]
mod code_mock;
#[path = "support/issuer.rs"]
mod issuer;

use code_mock::CodeMock;
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn open_ledger() -> TestServer {
    backend::select_testkit_backend();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\", require_run_question: false}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn auth_ledger(code: &CodeMock, issuer: &Issuer) -> TestServer {
    backend::select_testkit_backend();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\", {}}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}, api_tokens: {{enabled: true}}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        code.app_yaml(),
        issuer.url,
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn mcp_call(s: &TestServer, tool: &str, args: Value, bearer: Option<&str>) -> (u16, Value) {
    let mut rq = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(t) = bearer {
        rq = rq.bearer_auth(t);
    }
    let r = rq
        .json(&json!({"jsonrpc": "2.0", "id": 19, "method": "tools/call", "params": {"name": tool, "arguments": args}}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).last().unwrap_or(&text);
    let body: Value = serde_json::from_str(data.trim()).unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn runs_unknown_query_param_rejected_with_400_and_question_filter_strict() {
    let s = open_ledger().await;
    let rest = s.rest();

    // OpenAPI advertises `question` (and `question_id`) on GET /api/v1/runs.
    let (st, oa) = rest.get("/api/v1/openapi", None).await;
    assert_eq!(st, 200);
    let run_params: Vec<&str> = oa["paths"]["/api/v1/runs"]["get"]["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(run_params.contains(&"question"), "expected 'question' in {run_params:?}");
    assert!(run_params.contains(&"question_id"), "expected 'question_id' in {run_params:?}");

    // Seed two questions sharing one benchmark, plus runs tagged Q5, Q6, and untagged.
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q5", "title": "Question Five"}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q6", "title": "Question Six"}), None).await.0, 201);
    assert_eq!(
        rest.post(
            "/api/v1/benchmarks",
            &json!({
                "benchmark_id": "bm-shared",
                "type": "spec_fidelity",
                "version": "v1",
                "official_scorer": "overall_pass_rate",
                "official_scorer_direction": "higher"
            }),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(rest.call("PUT", "/api/v1/questions/Q5/links", Some(&json!({"benchmark_ids": ["bm-shared"]})), &[]).await.0, 200);
    assert_eq!(rest.call("PUT", "/api/v1/questions/Q6/links", Some(&json!({"benchmark_ids": ["bm-shared"]})), &[]).await.0, 200);

    for (rid, tags) in [
        ("r-q5", json!({"question": "Q5"})),
        ("r-q6", json!({"question": "Q6"})),
        ("r-untagged", json!({})),
    ] {
        let (st, body) = rest
            .post(
                "/api/v1/runs",
                &json!({
                    "run_id": rid,
                    "benchmark_id": "bm-shared",
                    "arm": "CONTROL",
                    "model": "gemini-x",
                    "status": "ok",
                    "tags": tags,
                    "outcomes": [{"item_id": "i1", "status": "passed"}]
                }),
                None,
            )
            .await;
        assert_eq!(st, 201, "record {rid}: {body}");
    }

    // Unfiltered returns all 3 runs; known nonexistent theory_id returns 0.
    let (st, all) = rest.get("/api/v1/runs", None).await;
    assert_eq!(st, 200);
    assert_eq!(all["total"], 3, "{all}");
    let (st, none) = rest.get("/api/v1/runs?theory_id=NO-SUCH-THEORY", None).await;
    assert_eq!(st, 200);
    assert_eq!(none["total"], 0, "{none}");

    // Unknown query parameter MUST be rejected with HTTP 400 naming the parameter.
    let (st, err) = rest.get("/api/v1/runs?limit=1&bogus_param=zzz", None).await;
    assert_eq!(st, 400, "unknown param must return 400, got {st}: {err}");
    assert!(err.to_string().contains("bogus_param"), "error should name bogus_param: {err}");

    // Strict question filter: only runs with tags.question == Q6 (never guessing from bm-shared).
    let (st, q6) = rest.get("/api/v1/runs?question=Q6", None).await;
    assert_eq!(st, 200, "{q6}");
    assert_eq!(q6["total"], 1, "{q6}");
    assert_eq!(q6["runs"][0]["run_id"], "r-q6");

    // Case-insensitive normalization (`q6` -> `Q6`) and `question_id` alias.
    let (st, q6_lower) = rest.get("/api/v1/runs?question=q6", None).await;
    assert_eq!(st, 200, "{q6_lower}");
    assert_eq!(q6_lower["total"], 1);
    assert_eq!(q6_lower["runs"][0]["run_id"], "r-q6");

    let (st, q6_alias) = rest.get("/api/v1/runs?question_id=q6", None).await;
    assert_eq!(st, 200, "{q6_alias}");
    assert_eq!(q6_alias["total"], 1);
    assert_eq!(q6_alias["runs"][0]["run_id"], "r-q6");

    // Consistent question + question_id succeeds; conflicting returns 400.
    let (st, both_same) = rest.get("/api/v1/runs?question=Q6&question_id=q6", None).await;
    assert_eq!(st, 200, "{both_same}");
    assert_eq!(both_same["total"], 1);

    let (st, conflict) = rest.get("/api/v1/runs?question=Q6&question_id=Q5", None).await;
    assert_eq!(st, 400, "conflicting question and question_id must 400: {conflict}");

    // MCP list_runs supports `question` and rejects unknown fields.
    let (st, mcp_q6) = mcp_call(&s, "list_runs", json!({"question": "Q6"}), None).await;
    assert_eq!(st, 200, "{mcp_q6}");
    let sc = &mcp_q6["result"]["structuredContent"];
    assert_eq!(sc["total"], 1, "{mcp_q6}");
    assert_eq!(sc["runs"][0]["run_id"], "r-q6");

    let (_st, mcp_bad) = mcp_call(&s, "list_runs", json!({"limit": 1, "bogus_param": "zzz"}), None).await;
    assert!(
        mcp_bad["result"]["isError"] == Value::Bool(true) || mcp_bad["error"].is_object(),
        "MCP list_runs must reject unknown param: {mcp_bad}"
    );

    s.stop().await;
}

#[tokio::test]
async fn question_resource_openapi_patch_archive_config_status_and_delete() {
    let s = open_ledger().await;
    let rest = s.rest();

    // OpenAPI exposes /api/v1/questions/{question_id} (get, patch, delete) and config.status.
    let (st, oa) = rest.get("/api/v1/openapi", None).await;
    assert_eq!(st, 200);
    let q_route = &oa["paths"]["/api/v1/questions/{question_id}"];
    assert!(q_route["get"].is_object(), "GET /questions/{{question_id}} missing from OpenAPI");
    assert!(q_route["patch"].is_object(), "PATCH /questions/{{question_id}} missing from OpenAPI");
    assert!(q_route["delete"].is_object(), "DELETE /questions/{{question_id}} missing from OpenAPI");
    let cfg_props = &oa["paths"]["/api/v1/questions/{question_id}/config"]["put"]["requestBody"]["content"]
        ["application/json"]["schema"]["properties"];
    assert!(cfg_props["status"].is_object(), "config PUT schema must include status: {cfg_props}");

    // 404 on unknown question for GET, PATCH, DELETE.
    assert_eq!(rest.get("/api/v1/questions/Q-UNKNOWN", None).await.0, 404);
    assert_eq!(rest.call("PATCH", "/api/v1/questions/Q-UNKNOWN", Some(&json!({"title": "New"})), &[]).await.0, 404);
    assert_eq!(rest.call("DELETE", "/api/v1/questions/Q-UNKNOWN", None, &[]).await.0, 404);

    // Create Q-LIFE and verify GET /api/v1/questions/Q-LIFE.
    assert_eq!(
        rest.post("/api/v1/questions", &json!({"question_id": "Q-LIFE", "title": "Original", "question": "Initial statement?"}), None).await.0,
        201
    );
    let (st, q) = rest.get("/api/v1/questions/Q-LIFE", None).await;
    assert_eq!(st, 200, "{q}");
    assert_eq!(q["question_id"], "Q-LIFE");
    assert_eq!(q["title"], "Original");
    assert_eq!(q["question"], "Initial statement?");
    assert_eq!(q["status"], "open");

    // PATCH validation: empty patch, empty title, invalid status -> 400.
    assert_eq!(rest.call("PATCH", "/api/v1/questions/Q-LIFE", Some(&json!({})), &[]).await.0, 400);
    assert_eq!(rest.call("PATCH", "/api/v1/questions/Q-LIFE", Some(&json!({"title": "   "})), &[]).await.0, 400);
    assert_eq!(rest.call("PATCH", "/api/v1/questions/Q-LIFE", Some(&json!({"status": "bogus"})), &[]).await.0, 400);

    // PATCH title, question, status -> archived.
    let (st, patched) = rest
        .call(
            "PATCH",
            "/api/v1/questions/Q-LIFE",
            Some(&json!({"title": "Renamed", "question": "Updated statement?", "status": "archived"})),
            &[],
        )
        .await;
    assert_eq!(st, 200, "{patched}");
    assert_eq!(patched["ok"], true);
    assert_eq!(patched["title"], "Renamed");
    assert_eq!(patched["question"], "Updated statement?");
    assert_eq!(patched["status"], "archived");

    // Archived questions are hidden by default in GET /api/v1/questions, shown with include_archived=true or status=archived, and readable by ID.
    let (st, default_list) = rest.get("/api/v1/questions", None).await;
    assert_eq!(st, 200);
    let ids = |v: &Value| -> Vec<String> {
        v["questions"].as_array().unwrap().iter().map(|q| q["question_id"].as_str().unwrap().to_string()).collect()
    };
    assert!(!ids(&default_list).contains(&"Q-LIFE".to_string()), "archived question must be hidden by default: {default_list}");

    let (st, with_archived) = rest.get("/api/v1/questions?include_archived=true", None).await;
    assert_eq!(st, 200);
    assert!(ids(&with_archived).contains(&"Q-LIFE".to_string()), "include_archived=true must show Q-LIFE: {with_archived}");

    let (st, only_archived) = rest.get("/api/v1/questions?status=archived", None).await;
    assert_eq!(st, 200);
    assert_eq!(ids(&only_archived), vec!["Q-LIFE".to_string()]);

    let (st, direct) = rest.get("/api/v1/questions/Q-LIFE", None).await;
    assert_eq!(st, 200, "direct GET on archived question must succeed: {direct}");
    assert_eq!(direct["status"], "archived");

    // PUT /api/v1/questions/Q-LIFE/config can change status without requiring benchmark_id/scorer_id.
    let (st, cfg) = rest.call("PUT", "/api/v1/questions/Q-LIFE/config", Some(&json!({"status": "answered"})), &[]).await;
    assert_eq!(st, 200, "{cfg}");
    assert_eq!(cfg["ok"], true);
    assert_eq!(cfg["status"], "answered");
    let (st, after_cfg) = rest.get("/api/v1/questions/Q-LIFE", None).await;
    assert_eq!(st, 200);
    assert_eq!(after_cfg["status"], "answered");

    // DELETE succeeds on a throwaway question with 0 runs (even with links).
    assert_eq!(
        rest.post("/api/v1/questions", &json!({"question_id": "Q-THROW", "title": "Throwaway"}), None).await.0,
        201
    );
    let (st, del) = rest.call("DELETE", "/api/v1/questions/Q-THROW", None, &[]).await;
    assert_eq!(st, 200, "{del}");
    assert_eq!(del["deleted"], true);
    assert_eq!(rest.get("/api/v1/questions/Q-THROW", None).await.0, 404);

    // DELETE refuses with 409 CONFLICT when runs exist, preserving the question and pointing to PATCH status=archived.
    assert_eq!(
        rest.post(
            "/api/v1/benchmarks",
            &json!({
                "benchmark_id": "bm-del",
                "type": "spec_fidelity",
                "version": "v1",
                "official_scorer": "overall_pass_rate",
                "official_scorer_direction": "higher"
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
                "run_id": "r-keep",
                "benchmark_id": "bm-del",
                "arm": "CONTROL",
                "model": "gemini-x",
                "status": "ok",
                "tags": {"question": "Q-LIFE"},
                "outcomes": [{"item_id": "i1", "status": "passed"}]
            }),
            None
        )
        .await
        .0,
        201
    );
    let (st, conflict) = rest.call("DELETE", "/api/v1/questions/Q-LIFE", None, &[]).await;
    assert_eq!(st, 409, "DELETE with existing runs must return 409 CONFLICT: {conflict}");
    assert!(conflict.to_string().contains("archived"), "409 message should recommend archiving: {conflict}");
    assert_eq!(rest.get("/api/v1/questions/Q-LIFE", None).await.0, 200);

    s.stop().await;
}

#[tokio::test]
async fn question_patch_and_delete_enforce_owner_and_runner_token_guards() {
    let code = CodeMock::start().await;
    let issuer = Issuer::start().await;
    let s = auth_ledger(&code, &issuer).await;
    let rest = s.rest();

    let alice_jwt = issuer.token("alice");
    let bob_jwt = issuer.token("bob");
    let alice_auth = format!("Bearer {alice_jwt}");
    let bob_auth = format!("Bearer {bob_jwt}");
    let alice_h = [("authorization", alice_auth.as_str())];
    let bob_h = [("authorization", bob_auth.as_str())];

    // Alice creates Q-OWNED.
    let (st, body) = rest
        .call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q-OWNED", "title": "Alice Q"})), &alice_h)
        .await;
    assert_eq!(st, 201, "{body}");

    // Mint a runner token as Alice.
    let (st, tok) = mcp_call(&s, "create_api_token", json!({"label": "runner-test"}), Some(&alice_jwt)).await;
    assert_eq!(st, 200, "{tok}");
    let runner_token = tok["result"]["structuredContent"]["token"].as_str().unwrap().to_string();
    let runner_auth = format!("Bearer {runner_token}");
    let runner_h = [("authorization", runner_auth.as_str())];

    // 1. Anonymous -> 401 on PATCH and DELETE.
    assert_eq!(rest.call("PATCH", "/api/v1/questions/Q-OWNED", Some(&json!({"title": "Anon"})), &[]).await.0, 401);
    assert_eq!(rest.call("DELETE", "/api/v1/questions/Q-OWNED", None, &[]).await.0, 401);

    // 2. Non-owner (bob) -> 403 on PATCH and DELETE.
    let (st, b) = rest.call("PATCH", "/api/v1/questions/Q-OWNED", Some(&json!({"title": "Bob"})), &bob_h).await;
    assert_eq!(st, 403, "non-owner PATCH must 403: {b}");
    let (st, b) = rest.call("DELETE", "/api/v1/questions/Q-OWNED", None, &bob_h).await;
    assert_eq!(st, 403, "non-owner DELETE must 403: {b}");

    // 3. Runner token (even minted by owner alice) -> 403 RUNNER_TOKEN_FORBIDDEN on PATCH and DELETE.
    let (st, b) = rest.call("PATCH", "/api/v1/questions/Q-OWNED", Some(&json!({"title": "Runner"})), &runner_h).await;
    assert_eq!(st, 403, "runner PATCH must 403: {b}");
    assert_eq!(b["error"]["code"], "RUNNER_TOKEN_FORBIDDEN", "{b}");
    let (st, b) = rest.call("DELETE", "/api/v1/questions/Q-OWNED", None, &runner_h).await;
    assert_eq!(st, 403, "runner DELETE must 403: {b}");
    assert_eq!(b["error"]["code"], "RUNNER_TOKEN_FORBIDDEN", "{b}");

    // 4. Owner (alice) succeeds on PATCH and DELETE.
    let (st, b) = rest.call("PATCH", "/api/v1/questions/Q-OWNED", Some(&json!({"title": "Alice Updated", "status": "closed"})), &alice_h).await;
    assert_eq!(st, 200, "owner PATCH must succeed: {b}");
    assert_eq!(b["title"], "Alice Updated");
    assert_eq!(b["status"], "closed");

    let (st, b) = rest.call("DELETE", "/api/v1/questions/Q-OWNED", None, &alice_h).await;
    assert_eq!(st, 200, "owner DELETE on empty question must succeed: {b}");
    assert_eq!(b["deleted"], true);
    assert_eq!(rest.get("/api/v1/questions/Q-OWNED", None).await.0, 404);

    s.stop().await;
}
