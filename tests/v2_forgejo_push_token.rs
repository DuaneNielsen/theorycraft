//! End-to-end REST & MCP integration tests for `forgejo_push_token` / `POST /api/v1/forgejo/push-token`.
//! Uses `emcp-testkit` (one process per test): run with `cargo nextest run --test v2_forgejo_push_token`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/forgejo_mock.rs"]
mod forgejo_mock;
#[path = "support/issuer.rs"]
mod issuer;

use forgejo_mock::ForgejoMock;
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
async fn unauthenticated_callers_are_rejected_with_401_even_when_auth_off() {
    backend::select_testkit_backend();
    // 1. auth.enabled = true: anonymous rejected 401 on REST and MCP
    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;
    let (st, _) = s.rest().call("POST", "/api/v1/forgejo/push-token", Some(&json!({})), &[]).await;
    assert_eq!(st, 401, "REST must reject anonymous with 401");
    let (mcp_st, _) = mcp_call(&s, "forgejo_push_token", json!({}), None).await;
    assert_eq!(mcp_st, 401, "MCP must reject anonymous with 401");
    s.stop().await;

    // 2. auth.enabled = false: handler still fails closed with 401 UNAUTHENTICATED
    let s_off = start_ledger(None).await;
    let (st, body) = s_off.rest().call("POST", "/api/v1/forgejo/push-token", Some(&json!({})), &[]).await;
    assert_eq!(st, 401, "must fail closed when auth is off: {body}");
    assert_eq!(body["error"]["code"], "UNAUTHENTICATED", "{body}");
    s_off.stop().await;
}

#[tokio::test]
async fn jwt_and_api_token_callers_provision_personal_fork_and_rotate_push_token() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(Some("token mock-admin-token".into()), true).await;
    // Safe: each nextest test runs in its own isolated process.
    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "mock-admin-token");
        std::env::set_var("THEORYCRAFT_FORGEJO_ORG", "theorycraft");
        std::env::set_var("THEORYCRAFT_FORGEJO_REPO", "research");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "4");
        std::env::remove_var("THEORYCRAFT_FORGEJO_READ_TEAM");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;

    let alice_jwt = iss.token_with(
        "kc-alice-sub",
        json!({"email": "alice.jones@gigamind.io", "name": "Alice Jones", "preferred_username": "alice"}),
    );
    let auth_jwt = format!("Bearer {alice_jwt}");

    // 1. JWT caller via REST POST /api/v1/forgejo/push-token
    let (st, body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({"ttl_hours": 3})),
            &[("authorization", auth_jwt.as_str())],
        )
        .await;
    assert_eq!(st, 200, "REST JWT call failed: {body}");
    assert_eq!(body["username"], "alice-jones");
    assert_eq!(body["expires_in_seconds"], 3 * 3600);
    assert_eq!(body["scopes"], json!(["write:repository"]));
    assert_eq!(body["repo_url"], format!("{}/alice-jones/research.git", mock.url));
    assert_eq!(body["upstream_url"], format!("{}/theorycraft/research.git", mock.url));
    let tok1 = body["token"].as_str().unwrap().to_string();
    assert!(!tok1.is_empty());

    // 2. Mint a Theorycraft API token as Alice, then call BOTH REST & MCP with the API token!
    let m = s.mcp_with_headers(&[("authorization", auth_jwt.as_str())]).await;
    let minted_pat = m
        .call("create_api_token", json!({"label": "git-helper"}), Default::default())
        .await;
    let pat = minted_pat["structuredContent"]["token"].as_str().unwrap().to_string();
    let auth_pat = format!("Bearer {pat}");

    // 2a. API token via REST
    let (st2, body2) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({})),
            &[("authorization", auth_pat.as_str())],
        )
        .await;
    assert_eq!(st2, 200, "REST API token call failed: {body2}");
    assert_eq!(body2["username"], "alice-jones", "API token must resolve existing user via login_name");
    assert_eq!(body2["expires_in_seconds"], 4 * 3600);
    let tok2 = body2["token"].as_str().unwrap().to_string();
    assert_ne!(tok2, tok1, "must mint a fresh token");

    // 2b. API token via MCP tool `forgejo_push_token`
    let (mcp_st, mcp_body) = mcp_call(&s, "forgejo_push_token", json!({"ttl_hours": 2}), Some(&pat)).await;
    assert_eq!(mcp_st, 200, "MCP API token call failed: {mcp_body}");
    assert_ne!(mcp_body["result"]["isError"], json!(true), "{mcp_body}");
    let sc = &mcp_body["result"]["structuredContent"];
    assert_eq!(sc["username"], "alice-jones");
    assert_eq!(sc["expires_in_seconds"], 2 * 3600);
    assert_eq!(sc["scopes"], json!(["write:repository"]));
    assert_eq!(sc["repo_url"], format!("{}/alice-jones/research.git", mock.url));

    // Verify Forgejo state: 1 user (OIDC bound), 0 write teams, personal fork exists, strictly 1 active push token
    {
        let st = mock.state.lock().unwrap();
        assert_eq!(st.users.len(), 1);
        assert_eq!(st.users[0].source_id, 4);
        assert_eq!(st.users[0].login_name, "kc-alice-sub");
        assert!(st.teams.is_empty());
        assert!(st.repos.contains("alice-jones/research"));
        assert_eq!(st.tokens.get("alice-jones").unwrap().len(), 1);
    }

    // 3. Explicit upstream_repo: question repo (theorycraft/Q4) and benchmark repo (duane/theory-yield-q4)
    {
        let mut st = mock.state.lock().unwrap();
        st.repos.insert("theorycraft/Q4".into());
        st.repos.insert("duane/theory-yield-q4".into());
    }
    let (q4_st, q4_body) = mcp_call(
        &s,
        "forgejo_push_token",
        json!({"ttl_hours": 2, "upstream_repo": "theorycraft/Q4"}),
        Some(&pat),
    )
    .await;
    assert_eq!(q4_st, 200, "{q4_body}");
    assert_ne!(q4_body["result"]["isError"], json!(true), "{q4_body}");
    let q4_sc = &q4_body["result"]["structuredContent"];
    assert_eq!(q4_sc["repo_url"], format!("{}/alice-jones/Q4.git", mock.url));
    assert_eq!(q4_sc["upstream_url"], format!("{}/theorycraft/Q4.git", mock.url));

    let (bm_st, bm_body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({"upstream_repo": "duane/theory-yield-q4"})),
            &[("authorization", auth_jwt.as_str())],
        )
        .await;
    assert_eq!(bm_st, 200, "{bm_body}");
    assert_eq!(bm_body["repo_url"], format!("{}/alice-jones/theory-yield-q4.git", mock.url));
    assert_eq!(bm_body["upstream_url"], format!("{}/duane/theory-yield-q4.git", mock.url));

    // 4. Malformed upstream_repo rejected with 400 INVALID_INPUT
    for bad in ["../bad", "a/b/c"] {
        let (bad_st, bad_body) = s
            .rest()
            .call(
                "POST",
                "/api/v1/forgejo/push-token",
                Some(&json!({"upstream_repo": bad})),
                &[("authorization", auth_jwt.as_str())],
            )
            .await;
        assert_eq!(bad_st, 400, "expected 400 for {bad:?}: {bad_body}");
        assert_eq!(bad_body["error"]["code"], "INVALID_INPUT", "{bad_body}");
    }

    // 5. Explicit missing upstream_repo returns 404 NOT_FOUND (never creates empty repo)
    let (nf_st, nf_body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({"upstream_repo": "theorycraft/no-such-repo"})),
            &[("authorization", auth_jwt.as_str())],
        )
        .await;
    assert_eq!(nf_st, 404, "expected 404 for missing upstream: {nf_body}");
    assert_eq!(nf_body["error"]["code"], "NOT_FOUND", "{nf_body}");

    s.stop().await;
}
