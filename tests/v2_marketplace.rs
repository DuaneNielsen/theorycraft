//! EMCP marketplace plugin hosting & SEP-2640 skills-over-MCP integration tests.
//! emcp-testkit needs one process per test: `cargo nextest run --test v2_marketplace`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/issuer.rs"]
mod issuer;
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn yaml(extra: &str) -> String {
    format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n{extra}",
        root().join("scorers").display(),
        root().join("ui").display()
    )
}

#[tokio::test]
async fn marketplace_catalog_archives_bundle_and_get_skill() {
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(""))).await;
    let client = reqwest::Client::new();
    let base = s.mcp_url.trim_end_matches("/mcp");

    let cat: Value = client.get(format!("{base}/marketplace/marketplace.json")).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(cat["name"], "emcp-ledger");
    let plugins = cat["plugins"].as_array().expect("plugins array");
    assert_eq!(plugins.len(), 1, "expected 1 plugin: {cat}");
    let tc = &plugins[0];
    assert_eq!(tc["name"], "theorycraft");
    assert_eq!(tc["version"], "0.4.0");
    assert_eq!(tc["warnings"], json!([]), "unexpected warnings: {tc}");
    assert_eq!(tc["archive"], "/marketplace/archives/theorycraft/0.4.0.zip");
    assert_eq!(tc["download"], "/marketplace/plugins/theorycraft/0.4.0");

    for path in ["/marketplace/plugins/theorycraft/0.4.0", "/marketplace/archives/theorycraft/0.4.0.zip", "/marketplace/bundle.zip"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "GET {path}");
        assert_eq!(resp.headers().get("content-type").and_then(|v| v.to_str().ok()), Some("application/zip"));
        let bytes = resp.bytes().await.unwrap();
        assert!(bytes.starts_with(b"PK\x03\x04"), "{path} is not a ZIP");
    }

    // Legacy get_skill tool continues to work identically for all 4 skills.
    for name in emcp_ledger::skills::SKILL_NAMES {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "get_skill", "arguments": {"name": name}}
        });
        let r: Value = client
            .post(&s.mcp_url)
            .header("accept", "application/json, text/event-stream")
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let text = r["result"]["content"][0]["text"].as_str().expect("tool text");
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["name"], name);
        assert_eq!(parsed["uri"], format!("skill://{name}/SKILL.md"));
        assert!(!parsed["body"].as_str().unwrap().is_empty());
    }
}

#[tokio::test]
async fn marketplace_native_catalogs_with_public_origin() {
    // Safe: cargo nextest runs one process per test.
    unsafe { std::env::set_var("EMCP_LEDGER__APP__PUBLIC_ORIGIN", "https://theorycraft.gigamind.io"); }
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(""))).await;
    let client = reqwest::Client::new();
    let base = s.mcp_url.trim_end_matches("/mcp");

    for path in ["/marketplace/claude/marketplace.json", "/marketplace/antigravity/marketplace.json"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "GET {path}");
        let body: Value = resp.json().await.unwrap();
        let raw = serde_json::to_string(&body).unwrap();
        assert!(raw.contains("https://theorycraft.gigamind.io/marketplace/archives/theorycraft/0.4.0.zip"), "{path} missing archive url: {raw}");
        assert!(raw.contains("theorycraft"), "{path} missing theorycraft: {raw}");
    }
}

#[tokio::test]
async fn skills_over_mcp_list_and_get() {
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(""))).await;
    let client = reqwest::Client::new();
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "test-reader", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}
    });

    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "skills/list",
        "params": {"_meta": meta}
    });
    let list_res: Value = client
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "skills/list")
        .json(&list_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let skills = list_res["result"]["skills"].as_array().unwrap_or_else(|| panic!("expected skills array: {list_res}"));
    let uris: Vec<&str> = skills.iter().filter_map(|sk| sk["uri"].as_str()).collect();
    for name in emcp_ledger::skills::SKILL_NAMES {
        let expected = format!("skill://{name}/SKILL.md");
        assert!(uris.contains(&expected.as_str()), "skills/list missing {expected}: {uris:?}");
    }

    let get_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "skills/get",
        "params": {"uri": "skill://integrate-runner/SKILL.md", "_meta": meta}
    });
    let get_res: Value = client
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "skills/get")
        .json(&get_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_res["result"]["skill"]["uri"], "skill://integrate-runner/SKILL.md", "{get_res}");
}

#[tokio::test]
async fn marketplace_visibility_authenticated_enforces_bearer() {
    unsafe { std::env::set_var("EMCP_LEDGER__APP__MARKETPLACE_VISIBILITY", "authenticated"); }
    let issuer = Issuer::start().await;
    let auth = format!("auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n", issuer.url);
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(&auth))).await;
    let client = reqwest::Client::new();
    let url = format!("{}/marketplace/marketplace.json", s.mcp_url.trim_end_matches("/mcp"));

    let anon = client.get(&url).send().await.unwrap();
    assert_eq!(anon.status(), 401, "expected 401 for anonymous request when visibility=authenticated");

    let tok = issuer.token("user-alice");
    let authed = client.get(&url).bearer_auth(&tok).send().await.unwrap();
    assert_eq!(authed.status(), 200, "expected 200 for authenticated request");
}
