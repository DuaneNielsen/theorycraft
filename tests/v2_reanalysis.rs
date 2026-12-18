//! Retrospective re-analyses of existing runs (`record_reanalysis`, `list_reanalyses`):
//! recorded on a question with verified `code_ref` and real `source_run_ids`, allowed for
//! signed-in users and runner tokens, readable publicly, and strictly isolated from
//! controlled-wave verdicts (`top_theories`, `question_pooled_lift`, `question_leaderboard`, `list_runs`).
//!
//! Run with: `testq cargo nextest run --test v2_reanalysis` (and `--profile pg`).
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

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const ANALYSIS_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn ledger(code: &CodeMock, issuer: &Issuer) -> TestServer {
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
        .json(&json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": tool, "arguments": args}}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).last().unwrap_or(&text);
    let body: Value = serde_json::from_str(data.trim()).unwrap_or(Value::Null);
    (status, body)
}

/// Seeds Q6, benchmark `bm`, theory `TH-1`, two runs (`run-ctrl-1`, `run-th-1`), and mints a runner token.
async fn seed_world(s: &TestServer, issuer: &Issuer) -> (String, String) {
    let jwt = issuer.token("alice");
    let auth = format!("Bearer {jwt}");
    let h = [("authorization", auth.as_str())];
    let rest = s.rest();

    for (m, p, b) in [
        ("POST", "/api/v1/questions", json!({"question_id": "Q6", "title": "Re-analysis test question"})),
        ("POST", "/api/v1/benchmarks", json!({
            "benchmark_id": "bm",
            "type": "spec_fidelity",
            "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "official_scorer_unit": "bits",
            "github_repo": "alice/bench-bm"
        })),
        ("PUT", "/api/v1/questions/Q6/links", json!({"benchmark_ids": ["bm"]})),
        ("POST", "/api/v1/theories/submit", json!({
            "theory_id": "TH-1",
            "name": "Structured verification loop",
            "hypothesis": "Structured verification improves pass rate over baseline.",
            "question_id": "Q6"
        })),
        ("POST", "/api/v1/runs/submit", json!({
            "run_id": "run-ctrl-1",
            "benchmark_id": "bm",
            "control": true,
            "model": "gemini-x",
            "code_ref": {"repo": "alice/q6-runs", "commit": SHA},
            "outcomes": [
                {"item_id": "i1", "split": "eval", "status": "passed"},
                {"item_id": "i2", "split": "eval", "status": "failed"}
            ]
        })),
        ("POST", "/api/v1/runs/submit", json!({
            "run_id": "run-th-1",
            "benchmark_id": "bm",
            "theory_id": "TH-1",
            "model": "gemini-x",
            "code_ref": {"repo": "alice/q6-runs", "commit": SHA, "path": "theories/TH-1"},
            "outcomes": [
                {"item_id": "i1", "split": "eval", "status": "passed"},
                {"item_id": "i2", "split": "eval", "status": "passed"}
            ]
        })),
    ] {
        let (st, out) = rest.call(m, p, Some(&b), &h).await;
        assert!((st == 200 || st == 201) && out["ok"] != json!(false), "{m} {p}: {st} {out}");
    }

    let m = s.mcp_with_headers(&h).await;
    let minted = m.call("create_api_token", json!({"label": "reanalysis runner"}), Default::default()).await;
    let token = minted["structuredContent"]["token"]
        .as_str()
        .unwrap_or_else(|| panic!("mint token failed: {minted}"))
        .to_string();
    (jwt, token)
}

#[tokio::test]
async fn record_and_list_reanalysis_over_rest_and_mcp_including_runner_token() {
    backend::select_testkit_backend();
    let (issuer, code) = (Issuer::start().await, CodeMock::start().await);
    let s = ledger(&code, &issuer).await;
    let (jwt, runner_token) = seed_world(&s, &issuer).await;

    let jwt_auth = format!("Bearer {jwt}");
    let rest = s.rest();

    // 1. Record re-analysis via REST with JWT (duplicate source_run_ids should dedupe preserving order)
    let body = json!({
        "title": "Error-mode breakdown of Q6 baseline vs TH-1",
        "method": "Clustered per-item failures across run-ctrl-1 and run-th-1 using script analysis/reanalyze.py",
        "findings": "TH-1 eliminated syntax-level failures on item i2 without regressing i1.",
        "source_run_ids": ["run-ctrl-1", "run-th-1", "run-ctrl-1"],
        "code_ref": {
            "repo": "alice/q6-reanalysis",
            "commit": ANALYSIS_SHA,
            "path": "analysis/reanalyze.py"
        },
        "cost_usd": 1.75,
        "theory_id": "TH-1"
    });
    let (st, created) = rest
        .call("POST", "/api/v1/questions/Q6/reanalyses", Some(&body), &[("authorization", jwt_auth.as_str())])
        .await;
    assert_eq!(st, 201, "POST reanalyses should return 201: {created}");
    assert_eq!(created["reanalysis_id"], "RA-001", "{created}");
    assert_eq!(created["question_id"], "Q6", "{created}");
    assert_eq!(created["theory_id"], "TH-1", "{created}");
    assert_eq!(created["source_run_ids"], json!(["run-ctrl-1", "run-th-1"]), "{created}");
    assert_eq!(created["cost_usd"], json!(1.75), "{created}");
    assert_eq!(created["submitted_by"], "alice", "{created}");
    assert!(created["created_at"].as_str().is_some_and(|t| !t.is_empty()), "{created}");
    let url = created["code_ref"]["url"].as_str().unwrap_or("");
    assert!(
        url.contains("alice/q6-reanalysis") && url.contains(ANALYSIS_SHA) && url.contains("analysis/reanalyze.py"),
        "expected resolved code_ref.url, got: {created}"
    );

    // 2. Record second re-analysis via MCP using runner token (additive-only allowed!)
    let (mst, mbody) = mcp_call(
        &s,
        "record_reanalysis",
        json!({
            "question_id": "Q6",
            "title": "Token-cost Pareto re-analysis",
            "method": "Computed marginal cost per passed item across Q6 runs",
            "findings": "TH-1 remains below 1.2x control cost.",
            "source_run_ids": ["run-ctrl-1", "run-th-1"],
            "code_ref": {
                "repo": "alice/q6-reanalysis",
                "commit": ANALYSIS_SHA,
                "path": "analysis/reanalyze.py"
            },
            "cost_usd": 0.42
        }),
        Some(&runner_token),
    )
    .await;
    assert_eq!(mst, 200, "{mbody}");
    assert_ne!(mbody["result"]["isError"], json!(true), "runner token must be allowed: {mbody}");
    let created2 = &mbody["result"]["structuredContent"];
    assert_eq!(created2["reanalysis_id"], "RA-002", "{created2}");
    assert_eq!(created2["theory_id"], Value::Null, "{created2}");
    assert_eq!(created2["submitted_by"], "alice", "{created2}");
    assert_eq!(created2["cost_usd"], json!(0.42), "{created2}");

    // 3. List re-analyses publicly (no auth) over REST and MCP — newest first
    let (lst, list_rest) = rest.call("GET", "/api/v1/questions/Q6/reanalyses", None, &[]).await;
    assert_eq!(lst, 200, "{list_rest}");
    assert_eq!(list_rest["question_id"], "Q6", "{list_rest}");
    assert_eq!(list_rest["count"], 2, "{list_rest}");
    let items = list_rest["reanalyses"].as_array().expect("reanalyses array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["reanalysis_id"], "RA-002");
    assert_eq!(items[1]["reanalysis_id"], "RA-001");
    assert!(items[1]["code_ref"]["url"].as_str().is_some_and(|u| u.contains(ANALYSIS_SHA)));

    let (mlst, list_mcp_raw) = mcp_call(&s, "list_reanalyses", json!({"question_id": "Q6"}), None).await;
    assert_eq!(mlst, 200, "{list_mcp_raw}");
    assert_ne!(list_mcp_raw["result"]["isError"], json!(true), "{list_mcp_raw}");
    assert_eq!(list_mcp_raw["result"]["structuredContent"], list_rest, "REST and MCP list_reanalyses must match");
}

#[tokio::test]
async fn reanalysis_validation_refusals_and_auth() {
    backend::select_testkit_backend();
    let (issuer, code) = (Issuer::start().await, CodeMock::start().await);
    let s = ledger(&code, &issuer).await;
    let (jwt, _runner_token) = seed_world(&s, &issuer).await;

    let jwt_auth = format!("Bearer {jwt}");
    let h = [("authorization", jwt_auth.as_str())];
    let rest = s.rest();

    let valid_code = json!({
        "repo": "alice/q6-reanalysis",
        "commit": ANALYSIS_SHA,
        "path": "analysis/reanalyze.py"
    });

    // 1. Unauthenticated POST -> 401 UNAUTHORIZED
    let (st, _unauth) = rest
        .call(
            "POST",
            "/api/v1/questions/Q6/reanalyses",
            Some(&json!({
                "title": "t",
                "method": "m",
                "findings": "f",
                "source_run_ids": ["run-ctrl-1"],
                "code_ref": valid_code
            })),
            &[],
        )
        .await;
    assert_eq!(st, 401, "unauthenticated POST must be 401");

    // 2. Empty source_run_ids -> refused
    let (st, empty_runs) = rest
        .call(
            "POST",
            "/api/v1/questions/Q6/reanalyses",
            Some(&json!({
                "title": "t",
                "method": "m",
                "findings": "f",
                "source_run_ids": [],
                "code_ref": valid_code
            })),
            &h,
        )
        .await;
    assert!(
        st == 400 || (st == 200 && empty_runs["ok"] == json!(false)),
        "empty source_run_ids must be refused: {st} {empty_runs}"
    );

    // 3. Unknown source_run_id -> 404 NOT_FOUND naming the missing run ID
    let (st, unknown_run) = rest
        .call(
            "POST",
            "/api/v1/questions/Q6/reanalyses",
            Some(&json!({
                "title": "t",
                "method": "m",
                "findings": "f",
                "source_run_ids": ["run-ctrl-1", "run-missing-999"],
                "code_ref": valid_code
            })),
            &h,
        )
        .await;
    assert_eq!(st, 404, "unknown source_run_id must return 404: {unknown_run}");
    assert!(
        unknown_run.to_string().contains("run-missing-999"),
        "error must name missing run id: {unknown_run}"
    );

    // 4. Unknown question_id -> 404 NOT_FOUND on POST and GET
    let (st, unknown_q) = rest
        .call(
            "POST",
            "/api/v1/questions/Q999/reanalyses",
            Some(&json!({
                "title": "t",
                "method": "m",
                "findings": "f",
                "source_run_ids": ["run-ctrl-1"],
                "code_ref": valid_code
            })),
            &h,
        )
        .await;
    assert_eq!(st, 404, "unknown question POST must return 404: {unknown_q}");

    let (st, unknown_q_get) = rest.call("GET", "/api/v1/questions/Q999/reanalyses", None, &[]).await;
    assert_eq!(st, 404, "unknown question GET must return 404: {unknown_q_get}");

    // 5. Missing code_ref -> refused (FIELD_REQUIRED)
    let (st, no_code) = rest
        .call(
            "POST",
            "/api/v1/questions/Q6/reanalyses",
            Some(&json!({
                "title": "t",
                "method": "m",
                "findings": "f",
                "source_run_ids": ["run-ctrl-1"]
            })),
            &h,
        )
        .await;
    assert_eq!(st, 200, "semantic refusal returns 200: {no_code}");
    assert_eq!(no_code["ok"], json!(false), "{no_code}");
    assert_eq!(no_code["code"], "FIELD_REQUIRED", "{no_code}");

    // 6. Unverified code_ref -> refused (code_not_found, same verifier as submit_run)
    let (st, bad_code) = rest
        .call(
            "POST",
            "/api/v1/questions/Q6/reanalyses",
            Some(&json!({
                "title": "t",
                "method": "m",
                "findings": "f",
                "source_run_ids": ["run-ctrl-1"],
                "code_ref": {"repo": "alice/q6-reanalysis", "commit": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"}
            })),
            &h,
        )
        .await;
    assert_eq!(st, 200, "code_not_found refusal returns 200: {bad_code}");
    assert_eq!(bad_code["ok"], json!(false), "{bad_code}");
    assert_eq!(bad_code["code"], "code_not_found", "{bad_code}");
}

#[tokio::test]
async fn reanalysis_never_affects_leaderboard_pooled_lift_top_theories_or_runs() {
    backend::select_testkit_backend();
    let (issuer, code) = (Issuer::start().await, CodeMock::start().await);
    let s = ledger(&code, &issuer).await;
    let (jwt, _runner_token) = seed_world(&s, &issuer).await;

    let jwt_auth = format!("Bearer {jwt}");
    let h = [("authorization", jwt_auth.as_str())];
    let rest = s.rest();

    // Snapshot all controlled-wave verdict & run endpoints BEFORE recording re-analyses
    let (st1, top_before) = rest.call("GET", "/api/v1/leaderboard/top?question_id=Q6", None, &[]).await;
    let (st2, lift_before) = rest.call("GET", "/api/v1/questions/Q6/pooled-lift", None, &[]).await;
    let (st3, lb_before) = rest.call("GET", "/api/v1/questions/Q6/leaderboard?benchmark_id=bm", None, &[]).await;
    let (st4, runs_before) = rest.call("GET", "/api/v1/runs?benchmark_id=bm", None, &[]).await;
    assert_eq!((st1, st2, st3, st4), (200, 200, 200, 200));

    // Record two re-analyses (one linked to TH-1, one question-level)
    for (title, theory_id) in [
        ("Theory-linked re-analysis", Some("TH-1")),
        ("Question-level re-analysis", None),
    ] {
        let mut body = json!({
            "title": title,
            "method": "Retrospective failure taxonomy",
            "findings": "Post-hoc pattern discovered; must not alter controlled verdicts.",
            "source_run_ids": ["run-ctrl-1", "run-th-1"],
            "code_ref": {
                "repo": "alice/q6-reanalysis",
                "commit": ANALYSIS_SHA,
                "path": "analysis/reanalyze.py"
            },
            "cost_usd": 0.99
        });
        if let Some(tid) = theory_id {
            body["theory_id"] = json!(tid);
        }
        let (st, out) = rest.call("POST", "/api/v1/questions/Q6/reanalyses", Some(&body), &h).await;
        assert_eq!(st, 201, "{out}");
    }

    // Snapshot AFTER and assert 100% unchanged
    let (st1, top_after) = rest.call("GET", "/api/v1/leaderboard/top?question_id=Q6", None, &[]).await;
    let (st2, lift_after) = rest.call("GET", "/api/v1/questions/Q6/pooled-lift", None, &[]).await;
    let (st3, lb_after) = rest.call("GET", "/api/v1/questions/Q6/leaderboard?benchmark_id=bm", None, &[]).await;
    let (st4, runs_after) = rest.call("GET", "/api/v1/runs?benchmark_id=bm", None, &[]).await;
    assert_eq!((st1, st2, st3, st4), (200, 200, 200, 200));

    assert_eq!(top_before, top_after, "top_theories must be 100% unchanged by re-analyses");
    assert_eq!(lift_before, lift_after, "question_pooled_lift must be 100% unchanged by re-analyses");
    assert_eq!(lb_before, lb_after, "question_leaderboard must be 100% unchanged by re-analyses");
    assert_eq!(runs_before, runs_after, "list_runs must be 100% unchanged by re-analyses");
}
