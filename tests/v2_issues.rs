//! End-to-end REST & MCP integration tests for Forgejo issue listing & reporting:
//! - `GET /api/v1/issues` / MCP `list_issues`
//! - `POST /api/v1/issues` / MCP `report_issue`
//!
//! Uses `emcp-testkit` (one process per test): run with `cargo nextest run --test v2_issues`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/forgejo_mock.rs"]
mod forgejo_mock;
#[path = "support/issuer.rs"]
mod issuer;

use forgejo_mock::{ForgejoMock, MockIssue, MockLabel, MockUser};
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn start_ledger(issuer: Option<&Issuer>) -> TestServer {
    let auth = match issuer {
        Some(iss) => format!(
            "auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}, api_tokens: {{enabled: true}}}}\n",
            iss.url
        ),
        None => "auth: {enabled: false, mode: optional}\n".to_string(),
    };
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n{auth}",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn mcp_call(s: &TestServer, tool: &str, args: Value, token: Option<&str>) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).last().unwrap_or(&text);
    (status, serde_json::from_str(data.trim()).unwrap_or(Value::Null))
}

#[tokio::test]
async fn list_issues_public_search_and_duplicate_check() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(None, true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.repos.insert("theorycraft/theorycraft".into());
        st.issues.insert(
            "theorycraft/theorycraft".into(),
            vec![
                MockIssue {
                    number: 1,
                    title: "SSE reconnect drops last event".into(),
                    body: "When reconnecting with Last-Event-ID, the final event is missed.".into(),
                    state: "open".into(),
                    author: "alice".into(),
                    labels: vec![MockLabel { id: 1, name: "bug".into() }],
                    html_url: format!("{}/theorycraft/theorycraft/issues/1", mock.url),
                    created_at: "2026-12-16T10:00:00Z".into(),
                    updated_at: "2026-12-16T12:00:00Z".into(),
                    sudo: None,
                },
                MockIssue {
                    number: 2,
                    title: "Add CSV export for pooled lift".into(),
                    body: "Would be great to export pooled lift tables as CSV.".into(),
                    state: "open".into(),
                    author: "bob".into(),
                    labels: vec![MockLabel { id: 2, name: "enhancement".into() }],
                    html_url: format!("{}/theorycraft/theorycraft/issues/2", mock.url),
                    created_at: "2026-12-16T11:00:00Z".into(),
                    updated_at: "2026-12-16T11:30:00Z".into(),
                    sudo: None,
                },
                MockIssue {
                    number: 3,
                    title: "Old fixed SSE bug".into(),
                    body: "Already closed.".into(),
                    state: "closed".into(),
                    author: "alice".into(),
                    labels: vec![MockLabel { id: 1, name: "bug".into() }],
                    html_url: format!("{}/theorycraft/theorycraft/issues/3", mock.url),
                    created_at: "2026-12-10T09:00:00Z".into(),
                    updated_at: "2026-12-11T09:00:00Z".into(),
                    sudo: None,
                },
            ],
        );
    }

    // Public read works even with NO admin token configured.
    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ISSUES_REPO");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;

    // 1. Anonymous REST default (open issues)
    let (st, body) = s.rest().get("/api/v1/issues", None).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["repo"], "theorycraft/theorycraft");
    assert_eq!(body["count"], 2);
    assert_eq!(body["issues"][0]["number"], 1);
    assert_eq!(body["issues"][0]["labels"], json!(["bug"]));

    // 2. Anonymous REST search query `q=SSE` (open only -> 1 result)
    let (st, body) = s.rest().get("/api/v1/issues?q=SSE", None).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["count"], 1);
    assert_eq!(body["issues"][0]["number"], 1);

    // 3. Anonymous MCP `list_issues` with `state: "all"` and `q: "SSE"` -> finds both open #1 and closed #3
    let (mst, mbody) = mcp_call(&s, "list_issues", json!({"q": "SSE", "state": "all", "limit": 10}), None).await;
    assert_eq!(mst, 200, "{mbody}");
    assert_eq!(mbody["result"]["isError"], false, "{mbody}");
    let sc = &mbody["result"]["structuredContent"];
    assert_eq!(sc["repo"], "theorycraft/theorycraft");
    assert_eq!(sc["count"], 2);
    assert_eq!(sc["issues"][0]["number"], 1);
    assert_eq!(sc["issues"][1]["number"], 3);
    assert_eq!(sc["issues"][1]["state"], "closed");

    // 4. Invalid state rejected with 400 INVALID_INPUT
    let (st, body) = s.rest().get("/api/v1/issues?state=bogus", None).await;
    assert_eq!(st, 400, "{body}");
    assert_eq!(body["error"]["code"], "INVALID_INPUT");

    s.stop().await;
}

#[tokio::test]
async fn report_issue_rejects_anonymous_401_empty_400_and_unlinked_422() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(Some("token mock-admin-token".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.repos.insert("theorycraft/theorycraft".into());
    }
    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "mock-admin-token");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "1");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ISSUES_REPO");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;

    // 1. Anonymous rejected with 401 on REST & MCP
    let (st, _) = s.rest().post("/api/v1/issues", &json!({"title": "Bug", "body": "Details"}), None).await;
    assert_eq!(st, 401);
    let (mst, _) = mcp_call(&s, "report_issue", json!({"title": "Bug", "body": "Details"}), None).await;
    assert_eq!(mst, 401);

    let unlinked_jwt = iss.token_with(
        "user_unlinked_999",
        json!({"email": "unlinked@example.com", "email_verified": true}),
    );
    let auth_hdr = format!("Bearer {unlinked_jwt}");

    // 2. Empty title or body rejected with 400 INVALID_INPUT
    let (st, body) = s
        .rest()
        .call("POST", "/api/v1/issues", Some(&json!({"title": "   ", "body": "Details"})), &[("authorization", &auth_hdr)])
        .await;
    assert_eq!(st, 400, "{body}");
    assert_eq!(body["error"]["code"], "INVALID_INPUT");

    let (st, body) = s
        .rest()
        .call("POST", "/api/v1/issues", Some(&json!({"title": "Valid", "body": ""})), &[("authorization", &auth_hdr)])
        .await;
    assert_eq!(st, 400, "{body}");
    assert_eq!(body["error"]["code"], "INVALID_INPUT");

    // 3. Authenticated but unlinked Forgejo caller rejected with 422 FORGEJO_ACCOUNT_NOT_LINKED (REST & MCP)
    let (st, body) = s
        .rest()
        .call("POST", "/api/v1/issues", Some(&json!({"title": "Bug", "body": "Repro"})), &[("authorization", &auth_hdr)])
        .await;
    assert_eq!(st, 422, "{body}");
    assert_eq!(body["error"]["code"], "FORGEJO_ACCOUNT_NOT_LINKED");

    let (mst, mbody) = mcp_call(
        &s,
        "report_issue",
        json!({"title": "Bug", "body": "Repro"}),
        Some(&unlinked_jwt),
    )
    .await;
    assert_eq!(mst, 200, "{mbody}");
    assert_eq!(mbody["result"]["isError"], true, "{mbody}");
    assert!(
        mbody.to_string().contains("FORGEJO_ACCOUNT_NOT_LINKED"),
        "expected FORGEJO_ACCOUNT_NOT_LINKED in MCP error: {mbody}"
    );

    // Zero issues created on Forgejo
    assert!(mock.state.lock().unwrap().issues.get("theorycraft/theorycraft").is_none());

    s.stop().await;

    // 4. Auth disabled still fails closed with 401 UNAUTHENTICATED
    let s_off = start_ledger(None).await;
    let (st, body) = s_off.rest().post("/api/v1/issues", &json!({"title": "Bug", "body": "Repro"}), None).await;
    assert_eq!(st, 401, "{body}");
    assert_eq!(body["error"]["code"], "UNAUTHENTICATED");
    s_off.stop().await;
}

#[tokio::test]
async fn report_issue_authenticated_linked_caller_files_via_sudo_with_diagnostics_and_redaction() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(Some("token mock-admin-token".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.repos.insert("theorycraft/theorycraft".into());
        st.labels.insert(
            "theorycraft/theorycraft".into(),
            vec![
                MockLabel { id: 10, name: "bug".into() },
                MockLabel { id: 11, name: "enhancement".into() },
            ],
        );
        st.users.push(MockUser {
            id: 42,
            login: "alice.researcher".into(),
            login_name: "user_oidc_alice_42".into(),
            email: "alice@example.com".into(),
            full_name: "Alice Researcher".into(),
            source_id: 1,
        });
    }

    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "mock-admin-token");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "1");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ISSUES_REPO");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;

    let alice_jwt = iss.token_with(
        "user_oidc_alice_42",
        json!({"email": "alice@example.com", "email_verified": true}),
    );
    let auth_hdr = format!("Bearer {alice_jwt}");

    // 1. File via REST with accidentally pasted PAT + Bearer token in body
    let (st, body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/issues",
            Some(&json!({
                "title": "record_run returns 500 on empty outcomes",
                "body": "Repro: called with Authorization: Bearer super_secret_jwt_12345 and emcp_pat_leak_987654321",
                "tool_or_route": "POST /api/v1/runs",
                "request_id": "req-abc-123",
                "labels": ["bug"]
            })),
            &[("authorization", &auth_hdr)],
        )
        .await;
    assert_eq!(st, 201, "{body}");
    assert_eq!(body["repo"], "theorycraft/theorycraft");
    assert_eq!(body["number"], 1);
    assert_eq!(body["state"], "open");
    assert_eq!(body["author"], "alice.researcher");
    assert_eq!(body["url"], format!("{}/theorycraft/theorycraft/issues/1", mock.url));

    // Verify Forgejo stored the issue with Sudo, diagnostics footer, label, and redacted tokens
    {
        let st = mock.state.lock().unwrap();
        let issues = st.issues.get("theorycraft/theorycraft").expect("issue created");
        assert_eq!(issues.len(), 1);
        let iss1 = &issues[0];
        assert_eq!(iss1.sudo.as_deref(), Some("alice.researcher"));
        assert_eq!(iss1.author, "alice.researcher");
        assert_eq!(iss1.labels.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["bug"]);
        assert!(!iss1.body.contains("super_secret_jwt_12345"), "bearer leaked: {}", iss1.body);
        assert!(!iss1.body.contains("emcp_pat_leak_987654321"), "PAT leaked: {}", iss1.body);
        assert!(iss1.body.contains("Bearer <redacted>"), "missing bearer redaction: {}", iss1.body);
        assert!(iss1.body.contains("Reported via Theorycraft"), "missing diagnostics header: {}", iss1.body);
        assert!(iss1.body.contains("Caller: `alice.researcher`"), "missing caller: {}", iss1.body);
        assert!(iss1.body.contains("Tool/Route: `POST /api/v1/runs`"), "missing tool_or_route: {}", iss1.body);
        assert!(iss1.body.contains("Request ID: `req-abc-123`"), "missing request_id: {}", iss1.body);
    }

    // 2. File a second issue via MCP `report_issue`
    let (mst, mbody) = mcp_call(
        &s,
        "report_issue",
        json!({
            "title": "Support batch question comparison",
            "body": "Add a side-by-side comparison mode for two questions.",
            "tool_or_route": "get_research_question",
            "labels": ["enhancement"]
        }),
        Some(&alice_jwt),
    )
    .await;
    assert_eq!(mst, 200, "{mbody}");
    assert_eq!(mbody["result"]["isError"], false, "{mbody}");
    let sc = &mbody["result"]["structuredContent"];
    assert_eq!(sc["repo"], "theorycraft/theorycraft");
    assert_eq!(sc["number"], 2);
    assert_eq!(sc["author"], "alice.researcher");

    // 3. Duplicate check via `list_issues` finds the newly filed issue
    let (st, list_body) = s.rest().get("/api/v1/issues?q=empty+outcomes", None).await;
    assert_eq!(st, 200, "{list_body}");
    assert_eq!(list_body["count"], 1);
    assert_eq!(list_body["issues"][0]["number"], 1);
    assert_eq!(list_body["issues"][0]["labels"], json!(["bug"]));

    s.stop().await;
}

#[tokio::test]
async fn report_issue_handles_multibyte_utf8_in_title_and_body() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(Some("token mock-admin-token".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.repos.insert("theorycraft/theorycraft".into());
        st.labels.insert(
            "theorycraft/theorycraft".into(),
            vec![MockLabel { id: 10, name: "bug".into() }],
        );
        st.users.push(MockUser {
            id: 42,
            login: "alice.researcher".into(),
            login_name: "user_oidc_alice_42".into(),
            email: "alice@example.com".into(),
            full_name: "Alice Researcher".into(),
            source_id: 1,
        });
    }

    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "mock-admin-token");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "1");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ISSUES_REPO");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
        std::env::remove_var("THEORYCRAFT_FORGEJO_HTTP_TIMEOUT_MS");
        std::env::remove_var("THEORYCRAFT_REPORT_ISSUE_TIMEOUT_MS");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;
    let alice_jwt = iss.token_with(
        "user_oidc_alice_42",
        json!({"email": "alice@example.com", "email_verified": true}),
    );
    let auth_hdr = format!("Bearer {alice_jwt}");

    // Multi-byte UTF-8 characters ('·' at byte 6..8, '—', '→') previously caused a char-boundary panic in redact_secrets
    let (st, body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/issues",
            Some(&json!({
                "title": "status·ready — planner → ledger",
                "body": "Wave 1·done — expected status → ready, got blocked. Bearer secret_token_123456",
                "labels": ["bug"]
            })),
            &[("authorization", &auth_hdr)],
        )
        .await;
    assert_eq!(st, 201, "{body}");
    assert_eq!(body["number"], 1);
    assert_eq!(body["url"], format!("{}/theorycraft/theorycraft/issues/1", mock.url));

    let (mst, mbody) = mcp_call(
        &s,
        "report_issue",
        json!({
            "title": "metric·lift — unicode check 🎉",
            "body": "Second issue with · middle dot and — em-dash."
        }),
        Some(&alice_jwt),
    )
    .await;
    assert_eq!(mst, 200, "{mbody}");
    assert_eq!(mbody["result"]["isError"], false, "{mbody}");
    assert_eq!(mbody["result"]["structuredContent"]["number"], 2);

    s.stop().await;
}

#[tokio::test]
async fn report_issue_times_out_cleanly_with_failing_step_for_hanging_forgejo() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(Some("token super-secret-admin-tok".into()), true).await;
    {
        let mut st = mock.state.lock().unwrap();
        st.repos.insert("theorycraft/theorycraft".into());
        st.labels.insert(
            "theorycraft/theorycraft".into(),
            vec![MockLabel { id: 10, name: "bug".into() }],
        );
        st.users.push(MockUser {
            id: 42,
            login: "alice.researcher".into(),
            login_name: "user_oidc_alice_42".into(),
            email: "alice@example.com".into(),
            full_name: "Alice Researcher".into(),
            source_id: 1,
        });
    }

    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "super-secret-admin-tok");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "1");
        std::env::set_var("THEORYCRAFT_FORGEJO_HTTP_TIMEOUT_MS", "250");
        std::env::set_var("THEORYCRAFT_REPORT_ISSUE_TIMEOUT_MS", "400");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ISSUES_REPO");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;
    let alice_jwt = iss.token_with(
        "user_oidc_alice_42",
        json!({"email": "alice@example.com", "email_verified": true}),
    );
    let auth_hdr = format!("Bearer {alice_jwt}");
    let hang = Some(std::time::Duration::from_secs(3));

    // 1. Hanging user_lookup times out quickly and names step "user_lookup" (REST & MCP)
    mock.state.lock().unwrap().user_lookup_delay = hang;
    let t0 = std::time::Instant::now();
    let (st, body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/issues",
            Some(&json!({"title": "Hang test", "body": "Details", "labels": ["bug"]})),
            &[("authorization", &auth_hdr)],
        )
        .await;
    assert!(t0.elapsed() < std::time::Duration::from_secs(2), "took {:?}", t0.elapsed());
    assert_eq!(st, 503, "{body}");
    assert_eq!(body["error"]["code"], "UNAVAILABLE");
    assert_eq!(body["error"]["details"]["step"], "user_lookup");
    assert_eq!(body["error"]["details"]["reason"], "timeout");
    assert!(!body.to_string().contains("super-secret-admin-tok"), "leaked secret: {body}");

    let t1 = std::time::Instant::now();
    let (mst, mbody) = mcp_call(
        &s,
        "report_issue",
        json!({"title": "Hang test MCP", "body": "Details", "labels": ["bug"]}),
        Some(&alice_jwt),
    )
    .await;
    assert!(t1.elapsed() < std::time::Duration::from_secs(2), "took {:?}", t1.elapsed());
    assert_eq!(mst, 200, "{mbody}");
    assert_eq!(mbody["result"]["isError"], true, "{mbody}");
    let mtext = mbody.to_string();
    assert!(mtext.contains("timed out") && mtext.contains("user_lookup"), "{mbody}");
    assert!(!mtext.contains("super-secret-admin-tok"), "leaked secret: {mbody}");
    mock.state.lock().unwrap().user_lookup_delay = None;

    // 2. Hanging label_lookup times out quickly and names step "label_lookup"
    mock.state.lock().unwrap().label_lookup_delay = hang;
    let t2 = std::time::Instant::now();
    let (st, body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/issues",
            Some(&json!({"title": "Hang label", "body": "Details", "labels": ["bug"]})),
            &[("authorization", &auth_hdr)],
        )
        .await;
    assert!(t2.elapsed() < std::time::Duration::from_secs(2), "took {:?}", t2.elapsed());
    assert_eq!(st, 503, "{body}");
    assert_eq!(body["error"]["code"], "UNAVAILABLE");
    assert_eq!(body["error"]["details"]["step"], "label_lookup");
    assert_eq!(body["error"]["details"]["reason"], "timeout");
    assert!(!body.to_string().contains("super-secret-admin-tok"), "leaked secret: {body}");
    mock.state.lock().unwrap().label_lookup_delay = None;

    // 3. Hanging create_issue times out quickly and names step "create_issue"
    mock.state.lock().unwrap().create_issue_delay = hang;
    let t3 = std::time::Instant::now();
    let (st, body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/issues",
            Some(&json!({"title": "Hang create", "body": "Details", "labels": ["bug"]})),
            &[("authorization", &auth_hdr)],
        )
        .await;
    assert!(t3.elapsed() < std::time::Duration::from_secs(2), "took {:?}", t3.elapsed());
    assert_eq!(st, 503, "{body}");
    assert_eq!(body["error"]["code"], "UNAVAILABLE");
    assert_eq!(body["error"]["details"]["step"], "create_issue");
    assert_eq!(body["error"]["details"]["reason"], "timeout");
    assert!(!body.to_string().contains("super-secret-admin-tok"), "leaked secret: {body}");
    mock.state.lock().unwrap().create_issue_delay = None;

    s.stop().await;
}
