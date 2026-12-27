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

    // Unknown question: 404 for GET and DELETE; PATCH answers the refusal update_research_question gives.
    assert_eq!(rest.get("/api/v1/questions/Q-UNKNOWN", None).await.0, 404);
    let (st, b) = rest.call("PATCH", "/api/v1/questions/Q-UNKNOWN", Some(&json!({"title": "New"})), &[]).await;
    assert_eq!((st, b["code"].as_str(), b["applied"].as_bool()), (200, Some("unknown_question"), Some(false)), "{b}");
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

    // PATCH validation: an empty title and an invalid status are refused, and neither changes anything.
    let (st, b) = rest.call("PATCH", "/api/v1/questions/Q-LIFE", Some(&json!({"title": "   ", "status": "closed"})), &[]).await;
    assert_eq!((st, b["code"].as_str(), b["details"]["field"].as_str()), (200, Some("INVALID_QUESTION_UPDATE"), Some("title")), "{b}");
    let (st, b) = rest.call("PATCH", "/api/v1/questions/Q-LIFE", Some(&json!({"title": "New", "status": "bogus"})), &[]).await;
    assert_eq!((st, b["code"].as_str(), b["details"]["field"].as_str()), (200, Some("INVALID_QUESTION_UPDATE"), Some("status")), "{b}");
    let (_, q) = rest.get("/api/v1/questions/Q-LIFE", None).await;
    assert_eq!((q["title"].as_str(), q["status"].as_str()), (Some("Original"), Some("open")), "{q}");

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
    assert_eq!(del["deleted"], del["question_id"]);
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

    // 2. Non-owner (bob): PATCH is refused not_owner, DELETE is 403.
    let (st, b) = rest.call("PATCH", "/api/v1/questions/Q-OWNED", Some(&json!({"title": "Bob"})), &bob_h).await;
    assert_eq!((st, b["code"].as_str(), b["details"]["owner"].as_str()), (200, Some("not_owner"), Some("alice")), "{b}");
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
    assert_eq!(b["deleted"], "Q-OWNED");
    assert_eq!(rest.get("/api/v1/questions/Q-OWNED", None).await.0, 404);

    s.stop().await;
}

#[tokio::test]
async fn record_run_rejects_treatment_without_theory_id_and_allows_control_or_attributed() {
    let s = open_ledger().await;
    let rest = s.rest();

    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q-GUARD", "title": "Guard"}), None).await.0, 201);
    assert_eq!(
        rest.post(
            "/api/v1/benchmarks",
            &json!({
                "benchmark_id": "bm-guard",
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
            "/api/v1/theories/submit",
            &json!({"theory_id": "TH-GUARD", "name": "Guard Theory", "question_id": "Q-GUARD"}),
            None
        )
        .await
        .0,
        201
    );

    // 1. Non-CONTROL arm with missing theory_id -> refused, TREATMENT_MISSING_THEORY_ID.
    let (st, b) = rest
        .post(
            "/api/v1/runs",
            &json!({
                "run_id": "r-bad-null",
                "benchmark_id": "bm-guard",
                "arm": "H1",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-GUARD"},
                "outcomes": [{"item_id": "t1", "status": "passed"}]
            }),
            None,
        )
        .await;
    let refused = json!({"ok": false, "applied": false, "code": "TREATMENT_MISSING_THEORY_ID",
        "reason": "a non-CONTROL (treatment) run requires a non-empty theory_id", "details": {"arm": "H1"}});
    assert_eq!((st, &b), (200, &refused));

    // 2. Non-CONTROL arm with whitespace-only theory_id -> the same refusal.
    let (st, b) = rest
        .post(
            "/api/v1/runs",
            &json!({
                "run_id": "r-bad-ws",
                "benchmark_id": "bm-guard",
                "arm": "H1",
                "theory_id": "   ",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-GUARD"},
                "outcomes": [{"item_id": "t1", "status": "passed"}]
            }),
            None,
        )
        .await;
    assert_eq!((st, &b), (200, &refused));

    // 3. MCP record_run also rejects non-CONTROL without theory_id.
    let (st, mcp_resp) = mcp_call(
        &s,
        "record_run",
        json!({
            "run_id": "r-bad-mcp",
            "benchmark_id": "bm-guard",
            "arm": "H1",
            "model": "claude-sonnet-5",
            "status": "ok",
            "tags": {"question": "Q-GUARD"},
            "outcomes": [{"item_id": "t1", "status": "passed"}]
        }),
        None,
    )
    .await;
    assert_eq!(st, 200, "{mcp_resp}");
    assert_eq!((&mcp_resp["result"]["isError"], &mcp_resp["result"]["structuredContent"]), (&json!(false), &refused), "{mcp_resp}");

    // 4. CONTROL (case-insensitive) with null theory_id -> 201 Created.
    let (st, b) = rest
        .post(
            "/api/v1/runs",
            &json!({
                "run_id": "r-ctrl-ok",
                "benchmark_id": "bm-guard",
                "arm": "CONTROL",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-GUARD"},
                "outcomes": [{"item_id": "t1", "status": "passed"}]
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "CONTROL with null theory_id must succeed: {b}");

    // 5. Non-CONTROL with valid theory_id -> 201 Created.
    let (st, b) = rest
        .post(
            "/api/v1/runs",
            &json!({
                "run_id": "r-treat-ok",
                "benchmark_id": "bm-guard",
                "arm": "H1",
                "theory_id": "TH-GUARD",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-GUARD"},
                "outcomes": [{"item_id": "t1", "status": "passed"}]
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "treatment with theory_id must succeed: {b}");

    s.stop().await;
}

#[tokio::test]
async fn patch_run_and_set_run_theory_and_plan_ungated_warnings() {
    let s = open_ledger().await;
    let rest = s.rest();

    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q-ATTR", "title": "Attribution"}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q-OTHER", "title": "Other"}), None).await.0, 201);
    assert_eq!(
        rest.post(
            "/api/v1/benchmarks",
            &json!({
                "benchmark_id": "bm-attr",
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
            "/api/v1/theories/submit",
            &json!({"theory_id": "TH-ATTR-1", "name": "Theory One", "question_id": "Q-ATTR"}),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.post(
            "/api/v1/theories/submit",
            &json!({"theory_id": "TH-ATTR-2", "name": "Theory Two", "question_id": "Q-ATTR"}),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.post(
            "/api/v1/theories/submit",
            &json!({"theory_id": "TH-OTHER", "name": "Other Q Theory", "question_id": "Q-OTHER"}),
            None
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.call(
            "PUT",
            "/api/v1/questions/Q-ATTR/links",
            Some(&json!({"benchmark_ids": ["bm-attr"], "theory_ids": ["TH-ATTR-1", "TH-ATTR-2"]})),
            &[]
        )
        .await
        .0,
        200
    );

    // Create experiment plan on Q-ATTR.
    assert_eq!(
        rest.post(
            "/api/v1/questions/Q-ATTR/plan",
            &json!({
                "playbook": "wave-only",
                "wave": "w1",
                "benchmarks": ["bm-attr"],
                "model": "claude-sonnet-5",
                "arms": ["CONTROL", "H1"],
                "n": 1
            }),
            None
        )
        .await
        .0,
        201
    );

    // Record CONTROL + treatment runs in wave w1 (scored) without a smoke gate.
    assert_eq!(
        rest.post(
            "/api/v1/runs",
            &json!({
                "run_id": "r-attr-ctrl",
                "benchmark_id": "bm-attr",
                "arm": "CONTROL",
                "model": "claude-sonnet-5",
                "wave": "w1",
                "status": "ok",
                "tags": {"question": "Q-ATTR", "stage": "scored"},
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
                "run_id": "r-attr-t1",
                "benchmark_id": "bm-attr",
                "arm": "H1",
                "theory_id": "TH-ATTR-1",
                "model": "claude-sonnet-5",
                "wave": "w1",
                "status": "ok",
                "tags": {"question": "Q-ATTR", "stage": "scored"},
                "outcomes": [{"item_id": "i1", "status": "passed"}, {"item_id": "i2", "status": "passed"}]
            }),
            None
        )
        .await
        .0,
        201
    );

    // Part B: read_experiment_plan and next_experiment_steps warn about ungated (bm-attr, wave=w1).
    let (st, plan) = rest.get("/api/v1/questions/Q-ATTR/plan", None).await;
    assert_eq!(st, 200, "{plan}");
    let warns = plan["warnings"].to_string();
    assert!(
        warns.contains("ungated scored cell") && warns.contains("(bm-attr, wave=w1)") && warns.contains("record_gate"),
        "expected ungated warning in plan: {warns}"
    );
    let (st, next) = rest.get("/api/v1/questions/Q-ATTR/plan/next", None).await;
    assert_eq!(st, 200, "{next}");
    assert!(
        next["warnings"].to_string().contains("(bm-attr, wave=w1)"),
        "expected ungated warning in plan/next: {}",
        next["warnings"]
    );

    // Record passing smoke gate for (bm-attr, w1) -> ungated warning clears.
    let (st, g) = rest
        .post(
            "/api/v1/gates",
            &json!({
                "gate_id": "g-attr-w1",
                "benchmark_id": "bm-attr",
                "benchmark_rev": "v1",
                "wave": "w1",
                "kind": "smoke",
                "passed": true,
                "run_ids": ["r-attr-ctrl"],
                "model_family": "claude",
                "instrument": "unversioned",
                "task_subset": "all",
                "reason": "smoke passed",
                "evidence_path": "smoke.log"
            }),
            None,
        )
        .await;
    assert_eq!(st, 201, "{g}");
    let (st, plan_after_gate) = rest.get("/api/v1/questions/Q-ATTR/plan", None).await;
    assert_eq!(st, 200, "{plan_after_gate}");
    assert!(
        !plan_after_gate["warnings"].to_string().contains("ungated scored cell"),
        "ungated warning should clear after passing smoke gate: {}",
        plan_after_gate["warnings"]
    );

    // Part C: PATCH /api/v1/runs/{run_id} safety checks & idempotency.
    // 1. Idempotent when already attributed to same theory_id.
    let (st, b) = rest
        .call("PATCH", "/api/v1/runs/r-attr-t1", Some(&json!({"theory_id": "TH-ATTR-1"})), &[])
        .await;
    assert_eq!(st, 200, "{b}");
    assert_eq!(b["ok"], true);
    assert_eq!(b["unchanged"], true);

    // 2. Rejects CONTROL run with 400 CANNOT_ATTRIBUTE_CONTROL.
    let (st, b) = rest
        .call("PATCH", "/api/v1/runs/r-attr-ctrl", Some(&json!({"theory_id": "TH-ATTR-1"})), &[])
        .await;
    assert_eq!(st, 400, "{b}");
    assert_eq!(b["error"]["code"], "CANNOT_ATTRIBUTE_CONTROL", "{b}");

    // 3. Rejects unknown theory with 404.
    let (st, b) = rest
        .call("PATCH", "/api/v1/runs/r-attr-t1", Some(&json!({"theory_id": "TH-NOPE"})), &[])
        .await;
    assert_eq!(st, 404, "{b}");

    // 4. Rejects theory belonging to another question with 400 THEORY_QUESTION_MISMATCH.
    let (st, b) = rest
        .call("PATCH", "/api/v1/runs/r-attr-t1", Some(&json!({"theory_id": "TH-OTHER"})), &[])
        .await;
    assert_eq!(st, 400, "{b}");
    assert_eq!(b["error"]["code"], "THEORY_QUESTION_MISMATCH", "{b}");

    // 5. Rejects reassigning to a different theory without force: true with 409 RUN_ALREADY_ATTRIBUTED.
    let (st, b) = rest
        .call("PATCH", "/api/v1/runs/r-attr-t1", Some(&json!({"theory_id": "TH-ATTR-2"})), &[])
        .await;
    assert_eq!(st, 409, "{b}");
    assert_eq!(b["error"]["code"], "RUN_ALREADY_ATTRIBUTED", "{b}");

    // 6. Reassigns with force: true via MCP set_run_theory without touching outcomes!
    let (st, mcp_resp) = mcp_call(
        &s,
        "set_run_theory",
        json!({"run_id": "r-attr-t1", "theory_id": "TH-ATTR-2", "force": true}),
        None,
    )
    .await;
    assert_eq!(st, 200, "{mcp_resp}");
    assert_eq!(mcp_resp["result"]["isError"], false, "{mcp_resp}");
    assert_eq!(mcp_resp["result"]["structuredContent"]["applied"], true);
    assert_eq!(mcp_resp["result"]["structuredContent"]["theory_id"], "TH-ATTR-2");

    // Verify outcomes are intact and run now carries TH-ATTR-2.
    let (st, run_after) = rest.get("/api/v1/runs/r-attr-t1", None).await;
    assert_eq!(st, 200, "{run_after}");
    assert_eq!(run_after["theory_id"], "TH-ATTR-2");
    let (st, outs) = rest.get("/api/v1/runs/r-attr-t1/outcomes", None).await;
    assert_eq!(st, 200, "{outs}");
    assert_eq!(outs["total_matching"], 2, "outcomes must be untouched: {outs}");

    s.stop().await;
}

#[tokio::test]
async fn patch_run_and_set_run_theory_enforce_ownership_and_runner_tokens() {
    let code = CodeMock::start().await;
    let issuer = Issuer::start().await;
    let s = auth_ledger(&code, &issuer).await;
    let rest = s.rest();

    let alice_jwt = issuer.token("user_alice");
    let bob_jwt = issuer.token("user_bob");
    let alice_auth = format!("Bearer {alice_jwt}");
    let bob_auth = format!("Bearer {bob_jwt}");
    let alice_h = [("authorization", alice_auth.as_str())];
    let bob_h = [("authorization", bob_auth.as_str())];

    assert_eq!(rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q-OWN-ATTR", "title": "Owned"})), &alice_h).await.0, 201);
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/benchmarks",
            Some(&json!({
                "benchmark_id": "bm-own-attr",
                "type": "spec_fidelity",
                "version": "v1",
                "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits",
                "official_scorer_direction": "higher",
                "official_scorer_unit": "bits",
                "github_repo": "https://gitlab.example/alice/bm"
            })),
            &alice_h
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/theories/submit",
            Some(&json!({"theory_id": "TH-OWN-1", "name": "T1", "question_id": "Q-OWN-ATTR"})),
            &alice_h
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/theories/submit",
            Some(&json!({"theory_id": "TH-OWN-2", "name": "T2", "question_id": "Q-OWN-ATTR"})),
            &alice_h
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/runs",
            Some(&json!({
                "run_id": "r-own-1",
                "benchmark_id": "bm-own-attr",
                "arm": "H1",
                "theory_id": "TH-OWN-1",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-OWN-ATTR"},
                "code_ref": {"repo": "alice/lab", "commit": "abc1234"},
                "outcomes": [{"item_id": "i1", "status": "passed"}]
            })),
            &alice_h
        )
        .await
        .0,
        201
    );

    // Mint runner tokens for alice and bob.
    let (_, tok_a) = mcp_call(&s, "create_api_token", json!({"label": "alice-runner"}), Some(&alice_jwt)).await;
    let alice_tok = tok_a["result"]["structuredContent"]["token"].as_str().unwrap().to_string();
    let alice_tok_auth = format!("Bearer {alice_tok}");
    let alice_tok_h = [("authorization", alice_tok_auth.as_str())];

    let (_, tok_b) = mcp_call(&s, "create_api_token", json!({"label": "bob-runner"}), Some(&bob_jwt)).await;
    let bob_tok = tok_b["result"]["structuredContent"]["token"].as_str().unwrap().to_string();
    let bob_tok_auth = format!("Bearer {bob_tok}");
    let bob_tok_h = [("authorization", bob_tok_auth.as_str())];

    // Non-owner JWT (bob) -> 403 NOT_OWNER.
    let (st, b) = rest.call("PATCH", "/api/v1/runs/r-own-1", Some(&json!({"theory_id": "TH-OWN-2", "force": true})), &bob_h).await;
    assert_eq!(st, 403, "{b}");
    assert_eq!(b["error"]["code"], "NOT_OWNER", "{b}");

    // Non-owner runner token (bob) -> 403 RUNNER_TOKEN_FORBIDDEN.
    let (st, b) = rest.call("PATCH", "/api/v1/runs/r-own-1", Some(&json!({"theory_id": "TH-OWN-2", "force": true})), &bob_tok_h).await;
    assert_eq!(st, 403, "{b}");
    assert_eq!(b["error"]["code"], "RUNNER_TOKEN_FORBIDDEN", "{b}");

    // Owner runner token (alice) -> 200 OK.
    let (st, b) = rest.call("PATCH", "/api/v1/runs/r-own-1", Some(&json!({"theory_id": "TH-OWN-2", "force": true})), &alice_tok_h).await;
    assert_eq!(st, 200, "{b}");
    assert_eq!(b["theory_id"], "TH-OWN-2");

    s.stop().await;
}

#[tokio::test]
async fn delete_question_with_runs_preserves_records_detaches_runs_and_tombstones_id() {
    use futures::StreamExt;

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

    let (_, tok_a) = mcp_call(&s, "create_api_token", json!({"label": "alice-runner"}), Some(&alice_jwt)).await;
    let alice_runner_tok = tok_a["result"]["structuredContent"]["token"].as_str().unwrap().to_string();
    let alice_runner_auth = format!("Bearer {alice_runner_tok}");
    let alice_runner_h = [("authorization", alice_runner_auth.as_str())];

    // 1. Seed benchmark, question (owned by alice), theory, links, repo link, plan, 2 runs, and 1 reanalysis.
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/benchmarks",
            Some(&json!({
                "benchmark_id": "bm-keep-del",
                "type": "spec_fidelity",
                "version": "v1",
                "measurement_class": "binary_battery",
                "official_scorer": "jeffreys_net_bits",
                "official_scorer_direction": "higher",
                "official_scorer_unit": "bits",
                "github_repo": "https://gitlab.example/alice/bm"
            })),
            &alice_h
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/questions",
            Some(&json!({
                "question_id": "Q-KEEP",
                "title": "Question With Runs",
                "question": "Does treatment improve score?",
                "benchmark_ids": ["bm-keep-del"]
            })),
            &alice_h
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/theories/submit",
            Some(&json!({
                "theory_id": "TH-KEEP",
                "name": "Kept Theory",
                "hypothesis": "Stays intact when Q-KEEP is deleted",
                "question_id": "Q-KEEP"
            })),
            &alice_h
        )
        .await
        .0,
        201
    );
    // Auto-initialize question_repos DB row for Q-KEEP.
    let (st, repo) = rest.get("/api/v1/questions/Q-KEEP/repo", None).await;
    assert_eq!(st, 200, "{repo}");

    // Create an experiment plan on Q-KEEP.
    let (st, plan) = rest
        .call(
            "POST",
            "/api/v1/questions/Q-KEEP/plan",
            Some(&json!({
                "playbook": "standard-research-loop-v1",
                "wave": "qkeepw1",
                "benchmarks": ["bm-keep-del"],
                "model": "claude-sonnet-5",
                "arms": ["CONTROL", "TH-KEEP"],
                "n": 1,
                "calibration_n": 1
            })),
            &alice_h,
        )
        .await;
    assert_eq!(st, 201, "{plan}");

    // Record 2 runs (CONTROL + treatment).
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/runs",
            Some(&json!({
                "run_id": "r-keep-ctrl",
                "benchmark_id": "bm-keep-del",
                "arm": "CONTROL",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-KEEP", "wave": "qkeepw1"},
                "code_ref": {"repo": "alice/lab", "commit": "abc1234"},
                "outcomes": [{"item_id": "i1", "status": "passed"}]
            })),
            &alice_h
        )
        .await
        .0,
        201
    );
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/runs",
            Some(&json!({
                "run_id": "r-keep-th",
                "benchmark_id": "bm-keep-del",
                "arm": "TH-KEEP",
                "theory_id": "TH-KEEP",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-KEEP", "wave": "qkeepw1"},
                "code_ref": {"repo": "alice/lab", "commit": "abc1234"},
                "outcomes": [{"item_id": "i1", "status": "passed"}]
            })),
            &alice_h
        )
        .await
        .0,
        201
    );
    // Record 1 reanalysis on Q-KEEP.
    let (st, ra) = rest
        .call(
            "POST",
            "/api/v1/questions/Q-KEEP/reanalyses",
            Some(&json!({
                "reanalysis_id": "RA-KEEP",
                "theory_id": "TH-KEEP",
                "title": "Bootstrap reanalysis",
                "method": "stratified bootstrap",
                "findings": "Consistent positive signal",
                "source_run_ids": ["r-keep-ctrl", "r-keep-th"],
                "code_ref": {"repo": "alice/lab", "commit": "abc1234"}
            })),
            &alice_h,
        )
        .await;
    assert_eq!(st, 201, "{ra}");

    // 2. Owner DELETE without confirm -> 409 DELETE_CONFIRM_REQUIRED with counts & hint.
    let (st, b) = rest.call("DELETE", "/api/v1/questions/Q-KEEP", None, &alice_h).await;
    assert_eq!(st, 409, "{b}");
    assert_eq!(b["error"]["code"], "DELETE_CONFIRM_REQUIRED", "{b}");
    let details = &b["error"]["details"];
    assert_eq!(details["question_id"], "Q-KEEP");
    assert_eq!(details["run_count"], 2);
    assert_eq!(details["reanalysis_count"], 1);
    assert_eq!(details["theory_count"], 1);
    assert_eq!(details["benchmark_count"], 1);
    let hint = details["hint"].as_str().unwrap_or("");
    assert!(hint.contains("confirm='Q-KEEP'") && hint.contains("archived"), "unexpected hint: {hint}");

    // 3. Owner DELETE with wrong confirm -> 409 DELETE_CONFIRM_REQUIRED.
    let (st, b) = rest.call("DELETE", "/api/v1/questions/Q-KEEP?confirm=Q-WRONG", None, &alice_h).await;
    assert_eq!(st, 409, "{b}");
    assert_eq!(b["error"]["code"], "DELETE_CONFIRM_REQUIRED", "{b}");

    // 4. Non-owner or runner token with valid confirm -> 403.
    let (st, b) = rest.call("DELETE", "/api/v1/questions/Q-KEEP?confirm=Q-KEEP", None, &bob_h).await;
    assert_eq!(st, 403, "non-owner with valid confirm must still 403: {b}");
    assert_eq!(b["error"]["code"], "NOT_OWNER", "{b}");

    let (st, b) = rest.call("DELETE", "/api/v1/questions/Q-KEEP?confirm=Q-KEEP", None, &alice_runner_h).await;
    assert_eq!(st, 403, "runner token with valid confirm must still 403: {b}");
    assert_eq!(b["error"]["code"], "RUNNER_TOKEN_FORBIDDEN", "{b}");

    // Subscribe to SSE before deleting so we verify the `question.deleted` audit event.
    let sse_resp = reqwest::Client::new()
        .get(format!("{}/api/v1/events?question_id=Q-KEEP", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), 200);
    let mut sse_stream = sse_resp.bytes_stream();

    // 5. Owner DELETE with matching confirm (case-insensitive) -> 200 OK with exact counts.
    let (st, del) = rest.call("DELETE", "/api/v1/questions/Q-KEEP?confirm=q-keep", None, &alice_h).await;
    assert_eq!(st, 200, "{del}");
    assert_eq!(del["ok"], true);
    assert_eq!(del["deleted"], del["question_id"]);
    assert_eq!(del["question_id"], "Q-KEEP");
    assert_eq!(del["detached_run_count"], 2);
    assert_eq!(del["preserved_reanalysis_count"], 1);
    assert_eq!(del["unlinked_theory_count"], 1);
    assert_eq!(del["unlinked_benchmark_count"], 1);
    assert_eq!(del["unlinked_repo_count"], 1);

    // 6. Question & plan are gone.
    assert_eq!(rest.get("/api/v1/questions/Q-KEEP", None).await.0, 404);
    assert_eq!(rest.get("/api/v1/questions/Q-KEEP/plan", None).await.0, 404);

    // 7. Runs remain readable by ID & in list_runs, with tags.question removed and tags.former_question set.
    let (st, r_ctrl) = rest.get("/api/v1/runs/r-keep-ctrl", None).await;
    assert_eq!(st, 200, "{r_ctrl}");
    assert!(r_ctrl["tags"].get("question").is_none(), "tags.question must be removed: {r_ctrl}");
    assert_eq!(r_ctrl["tags"]["former_question"], "Q-KEEP");
    assert_eq!(r_ctrl["tags"]["wave"], "qkeepw1");

    let (st, r_th) = rest.get("/api/v1/runs/r-keep-th", None).await;
    assert_eq!(st, 200, "{r_th}");
    assert!(r_th["tags"].get("question").is_none(), "tags.question must be removed: {r_th}");
    assert_eq!(r_th["tags"]["former_question"], "Q-KEEP");
    assert_eq!(r_th["theory_id"], "TH-KEEP");

    let (st, q_runs) = rest.get("/api/v1/runs?question=Q-KEEP", None).await;
    assert_eq!(st, 200, "{q_runs}");
    assert_eq!(q_runs["total"], 0, "detached runs must not match ?question=Q-KEEP: {q_runs}");

    let (st, all_runs) = rest.get("/api/v1/runs", None).await;
    assert_eq!(st, 200, "{all_runs}");
    let run_ids: Vec<&str> = all_runs["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["run_id"].as_str())
        .collect();
    assert!(run_ids.contains(&"r-keep-ctrl") && run_ids.contains(&"r-keep-th"), "detached runs must remain in list_runs: {run_ids:?}");

    // 8. Theory and benchmark remain intact.
    let (st, ths) = rest.get("/api/v1/theories", None).await;
    assert_eq!(st, 200, "{ths}");
    let has_th = ths["theories"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["theory_id"] == "TH-KEEP");
    assert!(has_th, "TH-KEEP must still exist: {ths}");

    assert_eq!(rest.get("/api/v1/benchmarks/bm-keep-del", None).await.0, 200);

    // 9. Audit event `question.deleted` emitted on SSE stream.
    let mut sse_buf = String::new();
    let mut found_event = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(500), sse_stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                sse_buf.push_str(&String::from_utf8_lossy(&chunk));
                if sse_buf.contains("event: question.deleted") && sse_buf.contains("\"detached_run_count\":2") {
                    found_event = true;
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(found_event, "expected question.deleted SSE event with detached_run_count=2, got:\n{sse_buf}");

    // 10. Tombstone blocks ID reuse via POST /api/v1/questions (case-insensitive) -> 409 QUESTION_ID_TOMBSTONED.
    let (st, reuse) = rest
        .call(
            "POST",
            "/api/v1/questions",
            Some(&json!({"question_id": "Q-KEEP", "title": "Reused"})),
            &alice_h,
        )
        .await;
    assert_eq!(st, 409, "reusing deleted question_id must 409: {reuse}");
    assert_eq!(reuse["error"]["code"], "QUESTION_ID_TOMBSTONED", "{reuse}");
    assert_eq!(reuse["error"]["details"]["detached_run_count"], 2);
    assert_eq!(reuse["error"]["details"]["preserved_reanalysis_count"], 1);
    assert!(reuse["error"]["details"]["deleted_at"].as_str().is_some());

    let (st, reuse_ci) = rest
        .call(
            "POST",
            "/api/v1/questions",
            Some(&json!({"question_id": "q-keep", "title": "Reused Lower"})),
            &alice_h,
        )
        .await;
    assert_eq!(st, 409, "case-insensitive reuse of deleted question_id must 409: {reuse_ci}");
    assert_eq!(reuse_ci["error"]["code"], "QUESTION_ID_TOMBSTONED", "{reuse_ci}");

    // 11. MCP `delete_research_question` with `confirm` works end-to-end on a question with a run,
    //     and empty question delete without `confirm` remains backwards-compatible.
    assert_eq!(
        rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q-MCP-DEL", "title": "MCP Del"})), &alice_h)
            .await
            .0,
        201
    );
    assert_eq!(
        rest.call(
            "POST",
            "/api/v1/runs",
            Some(&json!({
                "run_id": "r-mcp-del",
                "benchmark_id": "bm-keep-del",
                "arm": "CONTROL",
                "model": "claude-sonnet-5",
                "status": "ok",
                "tags": {"question": "Q-MCP-DEL"},
                "code_ref": {"repo": "alice/lab", "commit": "abc1234"},
                "outcomes": [{"item_id": "i1", "status": "passed"}]
            })),
            &alice_h
        )
        .await
        .0,
        201
    );
    let (st, mcp_res) = mcp_call(
        &s,
        "delete_research_question",
        json!({"question_id": "Q-MCP-DEL", "confirm": "Q-MCP-DEL"}),
        Some(&alice_jwt),
    )
    .await;
    assert_eq!(st, 200, "{mcp_res}");
    let sc = &mcp_res["result"]["structuredContent"];
    assert_eq!(sc["deleted"], "Q-MCP-DEL", "{mcp_res}");
    assert_eq!(sc["detached_run_count"], 1, "{mcp_res}");

    // Empty question delete without confirm still succeeds.
    assert_eq!(
        rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q-EMPTY-OK", "title": "Empty"})), &alice_h)
            .await
            .0,
        201
    );
    let (st, empty_del) = rest.call("DELETE", "/api/v1/questions/Q-EMPTY-OK", None, &alice_h).await;
    assert_eq!(st, 200, "{empty_del}");
    assert_eq!(empty_del["deleted"], "Q-EMPTY-OK");
    assert_eq!(empty_del["detached_run_count"], 0);

    s.stop().await;
}
