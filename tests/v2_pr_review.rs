//! End-to-end REST & MCP integration tests for owner-gated PR review & merge:
//! - `GET /api/v1/profile/pull-requests` / MCP `list_repo_pull_requests`
//! - `GET /api/v1/forgejo/pulls/{owner}/{repo}/{number}` / MCP `get_pull_request`
//! - `POST /api/v1/forgejo/pulls/{owner}/{repo}/{number}/merge` / MCP `merge_pull_request`
//!
//! Uses `emcp-testkit` (one process per test): run with `cargo nextest run --test v2_pr_review`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/code_mock.rs"]
mod code_mock;
#[path = "support/forgejo_mock.rs"]
mod forgejo_mock;
#[path = "support/issuer.rs"]
mod issuer;

use code_mock::CodeMock;
use forgejo_mock::{ForgejoMock, MockPr, MockPrFile, MockUser};
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn start_ledger(issuer: Option<&Issuer>, extra_app: &str) -> TestServer {
    let auth = match issuer {
        Some(iss) => format!(
            "auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}, api_tokens: {{enabled: true}}}}\n",
            iss.url
        ),
        None => "auth: {enabled: false, mode: optional}\n".to_string(),
    };
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"{extra_app}}}\n{auth}",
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
async fn anonymous_callers_are_rejected_with_401_on_all_three_endpoints() {
    backend::select_testkit_backend();
    // 1. Auth enabled: anonymous gets 401 on REST and MCP for all 3 endpoints
    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss), "").await;

    for (method, path, body) in [
        ("GET", "/api/v1/profile/pull-requests", None),
        ("GET", "/api/v1/forgejo/pulls/theorycraft/Q4/1", None),
        ("POST", "/api/v1/forgejo/pulls/theorycraft/Q4/1/merge", Some(json!({}))),
    ] {
        let (st, _) = s.rest().call(method, path, body.as_ref(), &[]).await;
        assert_eq!(st, 401, "REST {method} {path} must reject anonymous with 401");
    }
    for (tool, args) in [
        ("list_repo_pull_requests", json!({})),
        ("get_pull_request", json!({"owner": "theorycraft", "repo": "Q4", "number": 1})),
        ("merge_pull_request", json!({"owner": "theorycraft", "repo": "Q4", "number": 1})),
    ] {
        let (st, _) = mcp_call(&s, tool, args, None).await;
        assert_eq!(st, 401, "MCP {tool} must reject anonymous with 401");
    }
    s.stop().await;

    // 2. Auth disabled: handlers still fail closed with 401 UNAUTHENTICATED
    let s_off = start_ledger(None, "").await;
    for (method, path, body) in [
        ("GET", "/api/v1/profile/pull-requests", None),
        ("GET", "/api/v1/forgejo/pulls/theorycraft/Q4/1", None),
        ("POST", "/api/v1/forgejo/pulls/theorycraft/Q4/1/merge", Some(json!({}))),
    ] {
        let (st, resp) = s_off.rest().call(method, path, body.as_ref(), &[]).await;
        assert_eq!(st, 401, "REST {method} {path} must fail closed when auth is off: {resp}");
        assert_eq!(resp["error"]["code"], "UNAUTHENTICATED", "{resp}");
    }
    s_off.stop().await;
}

#[tokio::test]
async fn list_inspect_and_owner_gated_merge_pull_requests_end_to_end() {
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

    let code = CodeMock::start().await;
    let mock_host = mock.url.trim_start_matches("http://");
    let extra_app = format!(
        ", github_api: \"{}\", code_hosts: [{{kind: forgejo, url: \"{}\", hosts: [\"{mock_host}\"], token_env: \"THEORYCRAFT_FORGEJO_ADMIN_TOKEN\"}}]",
        code.url, mock.url
    );

    // Seed mock Forgejo users and repos before creating benchmarks so code-host verification finds them.
    {
        let mut st = mock.state.lock().unwrap();
        st.users.push(MockUser {
            id: 1,
            login: "alice-jones".into(),
            login_name: "kc-alice-sub".into(),
            email: "alice.jones@gigamind.io".into(),
            full_name: "Alice Jones".into(),
            source_id: 4,
        });
        st.users.push(MockUser {
            id: 2,
            login: "bob-smith".into(),
            login_name: "kc-bob-sub".into(),
            email: "bob.smith@gigamind.io".into(),
            full_name: "Bob Smith".into(),
            source_id: 4,
        });
        st.repos.insert("theorycraft/Q4".into());
        st.repos.insert("alice-jones/bm-forgejo".into());
    }

    let iss = Issuer::start().await;
    let s = start_ledger(Some(&iss), &extra_app).await;

    let alice_jwt = iss.token_with(
        "kc-alice-sub",
        json!({"email": "alice.jones@gigamind.io", "name": "Alice Jones", "preferred_username": "alice"}),
    );
    let bob_jwt = iss.token_with(
        "kc-bob-sub",
        json!({"email": "bob.smith@gigamind.io", "name": "Bob Smith", "preferred_username": "bob"}),
    );
    let alice_auth = format!("Bearer {alice_jwt}");
    let bob_auth = format!("Bearer {bob_jwt}");

    // Alice owns Q4 (question repo: theorycraft/Q4) and bm-forgejo (Forgejo benchmark repo: alice-jones/bm-forgejo)
    // plus bm-github (GitHub benchmark repo — must be skipped by Forgejo PR listing).
    let (st, _) = s
        .rest()
        .call(
            "POST",
            "/api/v1/questions",
            Some(&json!({"question_id": "Q4", "title": "Alice Question"})),
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 201);

    let (st, bm_b) = s
        .rest()
        .call(
            "POST",
            "/api/v1/benchmarks",
            Some(&json!({
                "benchmark_id": "bm-forgejo",
                "type": "spec_fidelity",
                "measurement_class": "binary_battery",
                "version": "v1",
                "official_scorer": "jeffreys_net_bits",
                "official_scorer_direction": "higher",
                "github_repo": format!("{}/alice-jones/bm-forgejo", mock.url),
            })),
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 201, "create bm-forgejo failed: {bm_b}");

    let (st, gh_b) = s
        .rest()
        .call(
            "POST",
            "/api/v1/benchmarks",
            Some(&json!({
                "benchmark_id": "bm-github",
                "type": "spec_fidelity",
                "measurement_class": "binary_battery",
                "version": "v1",
                "official_scorer": "jeffreys_net_bits",
                "official_scorer_direction": "higher",
                "github_repo": "https://github.com/DuaneNielsen/some-bench",
            })),
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 201, "create bm-github failed: {gh_b}");

    // Seed mock Forgejo with PRs on theorycraft/Q4 (1 ready + 1 draft) and alice-jones/bm-forgejo (1 ready).
    {
        let mut st = mock.state.lock().unwrap();
        st.repos.insert("theorycraft/Q4".into());
        st.repos.insert("alice-jones/bm-forgejo".into());
        st.prs.insert(
            "theorycraft/Q4".into(),
            vec![
                MockPr {
                    number: 3,
                    title: "Add paper dump summary".into(),
                    body: "Adds 2 papers and updates index.".into(),
                    author: "bob-smith".into(),
                    state: "open".into(),
                    draft: false,
                    mergeable: true,
                    head_repo: "bob-smith/Q4".into(),
                    head_branch: "add-papers".into(),
                    base_branch: "main".into(),
                    html_url: format!("{}/theorycraft/Q4/pulls/3", mock.url),
                    created_at: "2026-12-17T10:00:00Z".into(),
                    updated_at: "2026-12-17T12:00:00Z".into(),
                    files: vec![
                        MockPrFile {
                            filename: "papers/index.md".into(),
                            status: "modified".into(),
                            additions: 12,
                            deletions: 2,
                            changes: 14,
                            previous_filename: None,
                        },
                        MockPrFile {
                            filename: "papers/2601.00001.md".into(),
                            status: "added".into(),
                            additions: 45,
                            deletions: 0,
                            changes: 45,
                            previous_filename: None,
                        },
                    ],
                },
                MockPr {
                    number: 4,
                    title: "WIP: draft experiment notes".into(),
                    body: "Not ready yet.".into(),
                    author: "bob-smith".into(),
                    state: "open".into(),
                    draft: true,
                    mergeable: true,
                    head_repo: "bob-smith/Q4".into(),
                    head_branch: "wip-notes".into(),
                    base_branch: "main".into(),
                    html_url: format!("{}/theorycraft/Q4/pulls/4", mock.url),
                    created_at: "2026-12-17T11:00:00Z".into(),
                    updated_at: "2026-12-17T13:00:00Z".into(),
                    files: vec![],
                },
            ],
        );
        st.prs.insert(
            "alice-jones/bm-forgejo".into(),
            vec![MockPr {
                number: 1,
                title: "Fix benchmark harness timeout".into(),
                body: "Increases per-item timeout.".into(),
                author: "bob-smith".into(),
                state: "open".into(),
                draft: false,
                mergeable: true,
                head_repo: "bob-smith/bm-forgejo".into(),
                head_branch: "fix-timeout".into(),
                base_branch: "main".into(),
                html_url: format!("{}/alice-jones/bm-forgejo/pulls/1", mock.url),
                created_at: "2026-12-17T09:00:00Z".into(),
                updated_at: "2026-12-17T11:30:00Z".into(),
                files: vec![MockPrFile {
                    filename: "runner.py".into(),
                    status: "modified".into(),
                    additions: 3,
                    deletions: 1,
                    changes: 4,
                    previous_filename: None,
                }],
            }],
        );
    }

    // 1. GET /api/v1/profile/pull-requests (default: excludes drafts from BOTH pull_requests and count)
    let (st, list_body) = s
        .rest()
        .call("GET", "/api/v1/profile/pull-requests", None, &[("authorization", alice_auth.as_str())])
        .await;
    assert_eq!(st, 200, "{list_body}");
    assert_eq!(list_body["username"], "alice-jones");
    assert_eq!(list_body["count"], 2, "draft PR #4 must be excluded from count: {list_body}");
    let prs = list_body["pull_requests"].as_array().unwrap();
    assert_eq!(prs.len(), 2);
    assert_eq!(
        prs[0],
        json!({
            "repo": "theorycraft/Q4",
            "repo_kind": "question",
            "entity_id": "Q4",
            "number": 3,
            "title": "Add paper dump summary",
            "author": "bob-smith",
            "state": "open",
            "draft": false,
            "head_repo": "bob-smith/Q4",
            "head_branch": "add-papers",
            "base_branch": "main",
            "url": format!("{}/theorycraft/Q4/pulls/3", mock.url),
            "created_at": "2026-12-17T10:00:00Z",
            "updated_at": "2026-12-17T12:00:00Z",
        })
    );
    assert_eq!(prs[1]["repo"], "alice-jones/bm-forgejo");
    assert_eq!(prs[1]["repo_kind"], "benchmark");
    assert_eq!(prs[1]["entity_id"], "bm-forgejo");
    assert_eq!(prs[1]["number"], 1);

    // 2. include_drafts=true includes draft PR #4 in both pull_requests and count (REST + MCP)
    let (st, with_drafts) = s
        .rest()
        .call(
            "GET",
            "/api/v1/profile/pull-requests?include_drafts=true",
            None,
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 200, "{with_drafts}");
    assert_eq!(with_drafts["count"], 3);
    assert_eq!(with_drafts["pull_requests"].as_array().unwrap().len(), 3);
    assert!(with_drafts["pull_requests"].as_array().unwrap().iter().any(|p| p["number"] == 4 && p["draft"] == true));

    // Optional repo filter via MCP
    let (mcp_st, mcp_list) = mcp_call(
        &s,
        "list_repo_pull_requests",
        json!({"repo": "theorycraft/Q4", "include_drafts": false}),
        Some(&alice_jwt),
    )
    .await;
    assert_eq!(mcp_st, 200, "{mcp_list}");
    assert_ne!(mcp_list["result"]["isError"], json!(true), "{mcp_list}");
    assert_eq!(mcp_list["result"]["structuredContent"]["count"], 1);
    assert_eq!(mcp_list["result"]["structuredContent"]["pull_requests"][0]["number"], 3);

    // Bob owns neither Q4 nor bm-forgejo -> empty list
    let (st, bob_list) = s
        .rest()
        .call("GET", "/api/v1/profile/pull-requests", None, &[("authorization", bob_auth.as_str())])
        .await;
    assert_eq!(st, 200, "{bob_list}");
    assert_eq!(bob_list["count"], 0);
    assert_eq!(bob_list["pull_requests"], json!([]));

    // 3. get_pull_request returns metadata + changed files (REST & MCP)
    let (st, detail) = s
        .rest()
        .call(
            "GET",
            "/api/v1/forgejo/pulls/theorycraft/Q4/3",
            None,
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 200, "{detail}");
    assert_eq!(detail["repo"], "theorycraft/Q4");
    assert_eq!(detail["number"], 3);
    assert_eq!(detail["title"], "Add paper dump summary");
    assert_eq!(detail["body"], "Adds 2 papers and updates index.");
    assert_eq!(detail["author"], "bob-smith");
    assert_eq!(detail["state"], "open");
    assert_eq!(detail["draft"], false);
    assert_eq!(detail["mergeable"], true);
    assert_eq!(detail["head_repo"], "bob-smith/Q4");
    assert_eq!(detail["head_branch"], "add-papers");
    assert_eq!(detail["base_branch"], "main");
    assert_eq!(detail["additions"], 57);
    assert_eq!(detail["deletions"], 2);
    assert_eq!(detail["changed_files"], 2);
    assert_eq!(detail["files"].as_array().unwrap().len(), 2);
    assert_eq!(detail["files"][0]["filename"], "papers/index.md");
    assert_eq!(detail["files"][1]["filename"], "papers/2601.00001.md");

    let (mcp_st, mcp_detail) = mcp_call(
        &s,
        "get_pull_request",
        json!({"owner": "theorycraft", "repo": "Q4", "number": 3}),
        Some(&alice_jwt),
    )
    .await;
    assert_eq!(mcp_st, 200, "{mcp_detail}");
    assert_eq!(mcp_detail["result"]["structuredContent"]["changed_files"], 2);

    // Missing PR returns 404
    let (st, nf) = s
        .rest()
        .call(
            "GET",
            "/api/v1/forgejo/pulls/theorycraft/Q4/999",
            None,
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 404, "{nf}");

    // 4. merge_pull_request: non-owner Bob is rejected with 403 FORBIDDEN (REST + MCP)
    let (st, forb) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/pulls/theorycraft/Q4/3/merge",
            Some(&json!({"method": "squash"})),
            &[("authorization", bob_auth.as_str())],
        )
        .await;
    assert_eq!(st, 403, "non-owner REST merge must be 403: {forb}");
    assert_eq!(forb["error"]["code"], "FORBIDDEN", "{forb}");

    let (mcp_st, mcp_forb) = mcp_call(
        &s,
        "merge_pull_request",
        json!({"owner": "alice-jones", "repo": "bm-forgejo", "number": 1}),
        Some(&bob_jwt),
    )
    .await;
    assert_eq!(mcp_st, 200, "{mcp_forb}");
    assert_eq!(mcp_forb["result"]["isError"], json!(true), "non-owner MCP merge must error: {mcp_forb}");
    assert!(mock.state.lock().unwrap().merges.is_empty(), "non-owner must never reach Forgejo merge");

    // Invalid merge method returns 400 INVALID_INPUT
    let (st, bad_m) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/pulls/theorycraft/Q4/3/merge",
            Some(&json!({"method": "fast-forward-bogus"})),
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 400, "{bad_m}");
    assert_eq!(bad_m["error"]["code"], "INVALID_INPUT", "{bad_m}");

    // 5. Owner Alice merges Q4#3 via MCP (squash + delete_branch_after_merge) and bm-forgejo#1 via REST (default merge)
    let (mcp_st, mcp_merge) = mcp_call(
        &s,
        "merge_pull_request",
        json!({
            "owner": "theorycraft",
            "repo": "Q4",
            "number": 3,
            "method": "squash",
            "delete_branch_after_merge": true,
        }),
        Some(&alice_jwt),
    )
    .await;
    assert_eq!(mcp_st, 200, "{mcp_merge}");
    assert_ne!(mcp_merge["result"]["isError"], json!(true), "{mcp_merge}");
    let sc = &mcp_merge["result"]["structuredContent"];
    assert_eq!(sc["merged"], true);
    assert_eq!(sc["repo"], "theorycraft/Q4");
    assert_eq!(sc["number"], 3);
    assert_eq!(sc["method"], "squash");
    assert_eq!(sc["merged_by"], "alice-jones");
    assert_eq!(sc["delete_branch_after_merge"], true);
    assert!(sc["note"].as_str().unwrap().contains("does NOT certify"));

    let (st, rest_merge) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/pulls/alice-jones/bm-forgejo/1/merge",
            Some(&json!({})),
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 200, "{rest_merge}");
    assert_eq!(rest_merge["merged"], true);
    assert_eq!(rest_merge["method"], "merge");
    assert_eq!(rest_merge["merged_by"], "alice-jones");

    // Verify Forgejo received Sudo: alice-jones for both merges
    {
        let st = mock.state.lock().unwrap();
        assert_eq!(st.merges.len(), 2);
        assert_eq!(st.merges[0].repo, "theorycraft/Q4");
        assert_eq!(st.merges[0].number, 3);
        assert_eq!(st.merges[0].method, "squash");
        assert!(st.merges[0].delete_branch_after_merge);
        assert_eq!(st.merges[0].sudo.as_deref(), Some("alice-jones"));

        assert_eq!(st.merges[1].repo, "alice-jones/bm-forgejo");
        assert_eq!(st.merges[1].number, 1);
        assert_eq!(st.merges[1].method, "merge");
        assert!(!st.merges[1].delete_branch_after_merge);
        assert_eq!(st.merges[1].sudo.as_deref(), Some("alice-jones"));
    }

    // Re-merging an already-merged PR returns 409 CONFLICT
    let (st, conflict) = s
        .rest()
        .call(
            "POST",
            "/api/v1/forgejo/pulls/theorycraft/Q4/3/merge",
            Some(&json!({})),
            &[("authorization", alice_auth.as_str())],
        )
        .await;
    assert_eq!(st, 409, "{conflict}");
    assert_eq!(conflict["error"]["code"], "CONFLICT", "{conflict}");

    s.stop().await;
}
