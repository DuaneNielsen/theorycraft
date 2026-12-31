//! End-to-end REST & MCP integration tests for `get_repo_push_token` / `POST /api/v1/forgejo/push-token`.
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

use forgejo_mock::{ForgejoMock, MockUser};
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
    let (mcp_st, _) = mcp_call(&s, "get_repo_push_token", json!({}), None).await;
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
async fn jwt_persists_oidc_link_and_subsequent_api_token_resolves_linked_forgejo_user() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(Some("token mock-admin-token".into()), true).await;
    // Seed existing Keycloak OIDC user in Forgejo (source_id=1, login_name=Keycloak UUID)
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 1,
            login: "alice-jones".into(),
            login_name: "69b6ec7c-alice-oidc-uuid".into(),
            email: "alice.jones@gigamind.io".into(),
            full_name: "Alice Jones".into(),
            source_id: 1,
        });
        st.repos.insert("theorycraft/Q4".into());
        st.repos.insert("duane/theory-yield-q4".into());
    }

    // Safe: each nextest test runs in its own isolated process.
    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN", "mock-admin-token");
        std::env::set_var("THEORYCRAFT_FORGEJO_ORG", "theorycraft");
        std::env::set_var("THEORYCRAFT_FORGEJO_REPO", "research");
        std::env::set_var("THEORYCRAFT_FORGEJO_OIDC_SOURCE_ID", "1");
        std::env::remove_var("THEORYCRAFT_FORGEJO_READ_TEAM");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_USER");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_PASSWORD");
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss)).await;

    let alice_jwt = iss.token_with(
        "69b6ec7c-alice-oidc-uuid",
        json!({
            "email": "alice.jones@gigamind.io",
            "email_verified": true,
            "name": "Alice Jones"
        }),
    );
    let auth_jwt = format!("Bearer {alice_jwt}");

    // 1. OAuth JWT calls whoami -> persists (oidc_sub, email, email_verified) into `users` table
    let (w_st, _) = s
        .rest()
        .call("GET", "/api/v1/whoami", None, &[("authorization", auth_jwt.as_str())])
        .await;
    assert_eq!(w_st, 200);

    // 2. Mint a Theorycraft API (runner) token as Alice and verify it is REFUSED (403 RUNNER_TOKEN_FORBIDDEN) on BOTH REST & MCP!
    let m = s.mcp_with_headers(&[("authorization", auth_jwt.as_str())]).await;
    let minted_pat = m
        .call("create_api_token", json!({"label": "git-helper"}), Default::default())
        .await;
    let pat = minted_pat["structuredContent"]["token"].as_str().unwrap().to_string();
    let auth_pat = format!("Bearer {pat}");

    let (pat_rest_st, pat_rest_body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({"ttl_hours": 3})),
            &[("authorization", auth_pat.as_str())],
        )
        .await;
    assert_eq!(pat_rest_st, 403, "runner token must be refused on REST: {pat_rest_body}");
    assert_eq!(pat_rest_body["error"]["code"], "RUNNER_TOKEN_FORBIDDEN", "{pat_rest_body}");

    let (pat_mcp_st, pat_mcp_body) = mcp_call(
        &s,
        "get_repo_push_token",
        json!({"ttl_hours": 2}),
        Some(&pat),
    )
    .await;
    assert_eq!(pat_mcp_st, 200, "{pat_mcp_body}");
    assert_eq!(pat_mcp_body["result"]["isError"], json!(true), "runner token must be refused on MCP: {pat_mcp_body}");
    assert!(
        pat_mcp_body.to_string().contains("RUNNER_TOKEN_FORBIDDEN"),
        "expected RUNNER_TOKEN_FORBIDDEN on MCP: {pat_mcp_body}"
    );

    // 2a. Signed-in OAuth JWT via REST resolves `alice-jones` and mints short-lived push token
    let (st1, body1) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({"ttl_hours": 3})),
            &[("authorization", auth_jwt.as_str())],
        )
        .await;
    assert_eq!(st1, 200, "REST JWT call failed: {body1}");
    assert_eq!(body1["username"], "alice-jones");
    assert_eq!(body1["expires_in_seconds"], 3 * 3600);
    assert_eq!(body1["scopes"], json!(["write:repository"]));
    assert_eq!(body1["repo_url"], format!("{}/alice-jones/research.git", mock.url));
    assert_eq!(body1["upstream_url"], format!("{}/theorycraft/research.git", mock.url));
    let tok1 = body1["token"].as_str().unwrap().to_string();
    assert!(!tok1.is_empty());

    // 2b. Signed-in OAuth JWT via MCP forks explicit question repo (theorycraft/Q4 -> alice-jones/Q4) and rotates token
    let (q4_st, q4_body) = mcp_call(
        &s,
        "get_repo_push_token",
        json!({"ttl_hours": 2, "upstream_repo": "theorycraft/Q4"}),
        Some(&alice_jwt),
    )
    .await;
    assert_eq!(q4_st, 200, "{q4_body}");
    assert_ne!(q4_body["result"]["isError"], json!(true), "{q4_body}");
    let q4_sc = &q4_body["result"]["structuredContent"];
    assert_eq!(q4_sc["username"], "alice-jones");
    assert_eq!(q4_sc["repo_url"], format!("{}/alice-jones/Q4.git", mock.url));
    assert_eq!(q4_sc["upstream_url"], format!("{}/theorycraft/Q4.git", mock.url));
    assert_ne!(q4_sc["token"].as_str().unwrap(), tok1.as_str());

    // 2c. JWT via REST forks explicit benchmark repo (duane/theory-yield-q4 -> alice-jones/theory-yield-q4)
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

    // 2d. A new private repo of her own, over MCP; it has no upstream
    let (own_st, own_body) = mcp_call(&s, "get_repo_push_token", json!({"new_private_repo": "my-bench"}), Some(&alice_jwt)).await;
    assert_eq!(own_st, 200, "{own_body}");
    assert_ne!(own_body["result"]["isError"], json!(true), "{own_body}");
    let own = &own_body["result"]["structuredContent"];
    assert_eq!(own["repo_url"], format!("{}/alice-jones/my-bench.git", mock.url));
    assert_eq!(own.get("upstream_url"), None, "{own}");
    assert!(mock.state.lock().unwrap().private_repos.contains("alice-jones/my-bench"));

    // 3. Unlinked identity (including unverified email) is REFUSED with 422 FORGEJO_ACCOUNT_NOT_LINKED and 0 users created
    let unverified_jwt = iss.token_with(
        "unlinked-sub-999",
        json!({"email": "alice.jones@gigamind.io", "email_verified": false}),
    );
    let auth_unverified = format!("Bearer {unverified_jwt}");
    let (u_st, u_body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({})),
            &[("authorization", auth_unverified.as_str())],
        )
        .await;
    assert_eq!(u_st, 422, "unverified email must be refused: {u_body}");
    assert_eq!(u_body["error"]["code"], "FORGEJO_ACCOUNT_NOT_LINKED", "{u_body}");

    // 4. Bare WorkOS-style JWT with NO Forgejo link is REFUSED with 422 FORGEJO_ACCOUNT_NOT_LINKED
    let bare_jwt = iss.token("user_01M9EDPHK_NO_FORGEJO_ACCOUNT");
    let auth_bare_jwt = format!("Bearer {bare_jwt}");
    let (b_st, b_body) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/push-token",
            Some(&json!({})),
            &[("authorization", auth_bare_jwt.as_str())],
        )
        .await;
    assert_eq!(b_st, 422, "unlinked JWT must be refused: {b_body}");
    assert_eq!(b_body["error"]["code"], "FORGEJO_ACCOUNT_NOT_LINKED", "{b_body}");

    // 5. Malformed upstream_repo rejected with 400 INVALID_INPUT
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

    // 6. Explicit missing upstream_repo returns 404 NOT_FOUND (never creates empty repo)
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

    // Verify Forgejo state: still ONLY the 1 original user (0 auto-created!), 0 write teams, and every push token of the calls above still live
    {
        let st = mock.state.lock().unwrap();
        assert_eq!(st.users.len(), 1, "must NEVER auto-create Forgejo users");
        assert!(!st.requests.iter().any(|r| r.method == "POST" && r.path == "/api/v1/admin/users"));
        assert!(st.teams.is_empty());
        assert!(st.repos.contains("alice-jones/research"));
        assert!(st.repos.contains("alice-jones/Q4"));
        assert!(st.repos.contains("alice-jones/theory-yield-q4"));
        assert_eq!(st.tokens.get("alice-jones").unwrap().len(), 4);
    }

    s.stop().await;
}
