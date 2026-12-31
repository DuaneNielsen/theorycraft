//! Runner tokens: with auth.api_tokens on, a user signed in over MCP mints a personal API
//! token with create_api_token, and a request authenticated by it may read and submit runs only (Duane 2026-12-11):
//! record_run, submit_run, append_run_outcomes, complete_run, report_run_progress, set_run_evidence and update_run_status; and record_gate on
//! work its minter owns (a benchmark it owns, or one a question it owns links). Every other write, and record_gate on anyone else's benchmark,
//! is refused 403 with code RUNNER_TOKEN_FORBIDDEN, a message naming the tool and details {tool}, on REST and MCP, by the ledger's
//! authorizer (src/v2/handlers.rs, runner_token_policy). The token acts as its minter; revocation is a 401 on the next
//! request; JWT callers are unaffected.
//!
//! The issuer is the framework's mock (tests/support/issuer.rs). emcp-testkit needs one process per test:
//! `cargo nextest run --test v2_runner_tokens` (and `--profile pg` for PostgreSQL).
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/code_mock.rs"]
mod code_mock;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_tools.rs"]
mod sim_tools;
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The ledger with auth on, as the shipped config has it plus the issuer: mode optional, api_tokens on. Its code check
/// asks a loopback mock (support/code_mock.rs): GitHub, and the GitLab named gitlab.example the fixtures' code is on.
async fn ledger(issuer: &Issuer) -> TestServer {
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

/// The writes a runner token may make.
const RUNNER: &[&str] = &["record_run", "submit_run", "append_run_outcomes", "complete_run", "report_run_progress", "set_run_evidence", "update_run_status", "record_reanalysis"];

/// Every other ledger write (REST method, path, handler). All of them are refused for a runner token.
const REFUSED: &[(&str, &str, &str)] = &[
    ("POST", "/api/v1/benchmarks", "create_benchmark"),
    ("PATCH", "/api/v1/benchmarks/bm", "update_benchmark"),
    ("PATCH", "/api/v1/benchmarks/bm/status", "set_benchmark_status"),
    ("POST", "/api/v1/benchmarks/bm/scorers", "register_scorer"),
    ("PATCH", "/api/v1/benchmarks/bm/official-scorer", "set_official_scorer"),
    ("PATCH", "/api/v1/benchmarks/bm/class", "set_measurement_class"),
    ("PATCH", "/api/v1/benchmarks/bm/control-type", "set_control_type"),
    ("POST", "/api/v1/benchmarks/bm/build", "create_benchmark_build"),
    ("PATCH", "/api/v1/benchmarks/bm/build", "configure_benchmark_build"),
    ("PUT", "/api/v1/benchmarks/bm/build/activity", "set_build_activity"),
    ("POST", "/api/v1/benchmarks/bm/build/writeup", "submit_writeup"),
    ("POST", "/api/v1/benchmarks/bm/build/criteria/ISOLATION/evidence", "record_build_evidence"),
    ("POST", "/api/v1/benchmarks/bm/build/writeup/change-request", "request_writeup_change"),
    ("POST", "/api/v1/benchmarks/bm/build/writeup/accept", "accept_writeup"),
    ("POST", "/api/v1/benchmarks/bm/build/question", "ask_build_question"),
    ("POST", "/api/v1/benchmarks/bm/build/question/answer", "answer_build_question"),
    ("POST", "/api/v1/benchmarks/bm/build/criteria/ISOLATION/waive", "waive_build_criterion"),
    ("POST", "/api/v1/benchmarks/bm/build/reviews/item_review", "submit_review"),
    ("POST", "/api/v1/benchmarks/bm/build/reviews/item_review/hand-to-agent", "hand_review_to_agent"),
    ("POST", "/api/v1/benchmarks/bm/challenges", "challenge_benchmark"),
    ("POST", "/api/v1/challenges/CH-1/answer", "answer_challenge"),
    ("POST", "/api/v1/challenges/CH-1/withdraw", "withdraw_challenge"),
    ("PUT", "/api/v1/benchmarks/bm/star", "star_benchmark"),
    ("PUT", "/api/v1/questions/Q1/star", "star_question"),
    ("POST", "/api/v1/runs/t1/certify", "certify_run"),
    ("POST", "/api/v1/runs/invalidate", "invalidate_runs"),
    ("POST", "/api/v1/questions", "create_research_question"),
    ("PATCH", "/api/v1/questions/Q1", "update_research_question"),
    ("DELETE", "/api/v1/questions/Q1", "delete_research_question"),
    ("PUT", "/api/v1/questions/Q1/links", "set_question_links"),
    ("PUT", "/api/v1/questions/Q1/config", "configure_question"),
    ("POST", "/api/v1/questions/Q1/plan/decisions/D1/answer", "answer_plan_decision"),
    ("POST", "/api/v1/questions/Q1/papers", "add_papers_to_dump"),
    ("POST", "/api/v1/theories", "create_theory"),
    ("PUT", "/api/v1/theories/TH-1/benchmarks", "set_theory_benchmarks"),
    ("POST", "/api/v1/forgejo/push-token", "get_repo_push_token"),
    ("POST", "/api/v1/forgejo/pulls/theorycraft/Q1/1/merge", "merge_pull_request"),
    ("POST", "/api/v1/issues", "report_issue"),
    ("GET", "/api/v1/me/agent", "my_agent"),
    ("GET", "/api/v1/me/messages", "my_messages"),
    ("POST", "/api/v1/me/messages", "write_to_agent"),
];

/// The refused writes that are MCP tools, with arguments that would apply for the benchmark's owner.
fn refused_tool_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("create_benchmark", json!({"benchmark_id": "bm-2", "type": "spec_fidelity", "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "github_repo": "https://gitlab.example/alice/bm2"})),
        ("update_benchmark", json!({"benchmark_id": "bm", "delta_min": 0.2, "reason": "token"})),
        ("register_scorer", json!({"benchmark_id": "bm", "scorer_id": "overall_pass_rate"})),
        ("certify_run", json!({"run_id": "t1", "note": "by token"})),
        ("invalidate_runs", json!({"run_ids": ["t1"], "reason": "token", "cause": "infra_failure"})),
        ("create_research_question", json!({"question_id": "Q9", "title": "By token"})),
        ("update_research_question", json!({"question_id": "Q1", "title": "By token"})),
        ("delete_research_question", json!({"question_id": "Q1"})),
        ("update_research_question", json!({"question_id": "Q1", "benchmark_ids": ["bm"], "scoring": {"bm": "jeffreys_net_bits"}})),
        ("answer_plan_decision", json!({"question_id": "Q1", "decision_id": "D1", "answer_key": "approve"})),
        ("add_papers_to_dump", json!({"question_id": "Q1", "papers": [{"paper_id": "arxiv:0000.00001", "title": "By token"}]})),
        ("get_repo_push_token", json!({})),
        ("merge_pull_request", json!({"owner": "theorycraft", "repo": "Q1", "number": 1})),
        ("report_issue", json!({"title": "By token", "body": "repro steps"})),
        ("create_benchmark_build", json!({"benchmark_id": "bm"})),
        ("configure_benchmark_build", json!({"benchmark_id": "bm", "pilot_model": "m-1"})),
        ("set_build_activity", json!({"benchmark_id": "bm", "note": "By token"})),
        ("submit_writeup", json!({"benchmark_id": "bm", "markdown": "# bm"})),
        ("record_build_evidence", json!({"benchmark_id": "bm", "criterion_id": "ISOLATION", "evidence": {"ref": "x"}})),
        ("request_writeup_change", json!({"benchmark_id": "bm", "text": "By token"})),
        ("accept_writeup", json!({"benchmark_id": "bm"})),
        ("ask_build_question", json!({"benchmark_id": "bm", "question": "By token?"})),
        ("answer_build_question", json!({"benchmark_id": "bm", "text": "By token"})),
        ("waive_build_criterion", json!({"benchmark_id": "bm", "criterion_id": "ISOLATION", "reason": "By token"})),
        ("submit_review", json!({"benchmark_id": "bm", "queue": "item_review", "reviews": [{"entry_id": "i1", "verdict": "fair"}]})),
        ("hand_review_to_agent", json!({"benchmark_id": "bm", "queue": "pilot_audit"})),
        ("challenge_benchmark", json!({"benchmark_id": "bm", "about": "benchmark", "title": "By token", "text": "By token"})),
        ("answer_challenge", json!({"challenge_id": "CH-1", "accepted": true, "answer": "By token"})),
        ("withdraw_challenge", json!({"challenge_id": "CH-1"})),
        ("star", json!({"benchmark_id": "bm", "starred": true})),
        ("read_my_inbox", json!({})),
        ("take_topic", json!({"topic": "general", "worker": "by token"})),
        ("leave_topic", json!({"topic": "general", "reason": "by token"})),
        ("reply_in_app", json!({"topic": "general", "text": "By token"})),
    ]
}

fn bearer(t: &str) -> String {
    format!("Bearer {t}")
}

/// A raw MCP tools/call POST (the testkit client panics on a 401/403): (HTTP status, JSON-RPC body or error envelope).
async fn mcp_call(s: &TestServer, tool: &str, args: Value, token: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .bearer_auth(token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": tool, "arguments": args}}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).last().unwrap_or(&text);
    (status, serde_json::from_str(data.trim()).unwrap_or(Value::Null))
}

/// The error a refused call carries: the REST envelope's error, or a tools/call error result's structured error.
fn error_of(body: &Value) -> Value {
    if body["error"].is_object() {
        return body["error"].clone();
    }
    let r = &body["result"];
    assert_eq!(r["isError"], json!(true), "not an error result: {body}");
    if r["structuredContent"]["error"].is_object() {
        return r["structuredContent"]["error"].clone();
    }
    let text = r["content"][0]["text"].as_str().unwrap_or_default();
    let v: Value = serde_json::from_str(text).unwrap_or(json!({"message": text}));
    v.get("error").cloned().unwrap_or(v)
}

fn assert_runner_refusal(name: &str, error: &Value) {
    let msg = error["message"].as_str().unwrap_or_default();
    assert_eq!(error["code"], "RUNNER_TOKEN_FORBIDDEN", "{name}: {error}");
    assert!(msg.starts_with(&format!("{name} is refused for an API token")), "{name}: {error}");
    assert_eq!(error["details"]["tool"], name, "{name}: {error}");
}

/// The tool result of an applied MCP call (structuredContent), asserting it is not an error or a refusal.
fn applied(name: &str, status: u16, body: &Value) -> Value {
    assert_eq!(status, 200, "{name}: {body}");
    let r = &body["result"];
    assert_ne!(r["isError"], json!(true), "{name}: {body}");
    let out = r["structuredContent"].clone();
    assert_ne!(out["ok"], json!(false), "{name} was refused: {out}");
    out
}

fn applied_rest(name: &str, (status, body): (u16, Value)) -> Value {
    assert!(status == 200 || status == 201, "{name}: {status} {body}");
    assert_ne!(body["ok"], json!(false), "{name} was refused: {body}");
    body
}

/// Alice (a JWT) owns question Q1, benchmark bm and theory TH-1; then mints a runner token over MCP.
struct World {
    s: TestServer,
    alice: String,
    token: String,
    token_id: String,
}

async fn world(issuer: &Issuer) -> World {
    let s = ledger(issuer).await;
    let alice = bearer(&issuer.token("alice"));
    let h = [("authorization", alice.as_str())];
    let rest = s.rest();
    applied_rest("create_question", rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q1", "title": "Fixture"})), &h).await);
    applied_rest("create_benchmark", rest.call("POST", "/api/v1/benchmarks", Some(&json!({"benchmark_id": "bm", "type": "spec_fidelity",
        "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher",
        "official_scorer_unit": "bits", "github_repo": "https://gitlab.example/alice/bm"})), &h).await);
    applied_rest("set_question_links", rest.call("PUT", "/api/v1/questions/Q1/links", Some(&json!({"benchmark_ids": ["bm"]})), &h).await);
    applied_rest("submit_theory", rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-1", "name": "A theory", "question_id": "Q1"})), &h).await);

    // Signed in over MCP: the token tools are listed, and create_api_token mints one (the plaintext once).
    let m = s.mcp_with_headers(&h).await;
    let tools = m.list_tools().await;
    for name in ["create_api_token", "list_api_tokens", "revoke_api_token"] {
        assert!(tools.iter().any(|t| t["name"] == name), "{name} in tools/list");
    }
    // The framework adds these three itself when auth.api_tokens is on. Everything else listed is the sim's tool list.
    let ours: Vec<Value> = tools.iter().filter(|t| !t["name"].as_str().unwrap().ends_with("_api_token") && t["name"] != "list_api_tokens").cloned().collect();
    assert_eq!(ours.len(), tools.len() - 3);
    assert_eq!(sim_tools::differences(&ours), Vec::<String>::new());
    let minted = m.call("create_api_token", json!({"label": "research runners testhost"}), Default::default()).await;
    let t = &minted["structuredContent"];
    let token = t["token"].as_str().unwrap_or_else(|| panic!("minted: {minted}")).to_string();
    assert!(token.starts_with("emcp_pat_"), "{t}");
    assert_eq!(t["label"], "research runners testhost");
    assert_eq!(t["expires_at"], Value::Null, "the ledger sets no lifetime: a runner token lasts until revoked");
    World { token_id: t["id"].as_str().unwrap().to_string(), s, alice, token }
}

/// The code a fixture run cites (record_run requires it signed in, docs/submitting-runs.md); on the mock GitLab.
fn code() -> Value {
    json!({"repo": "https://gitlab.example/alice/runner", "commit": "abc123"})
}

fn outcomes() -> Value {
    json!([{"item_id": "a", "split": "visible", "status": "passed"}, {"item_id": "b", "split": "visible", "status": "failed"}])
}

#[tokio::test]
async fn a_runner_token_submits_runs_over_rest_and_mcp_as_its_minter() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let w = world(&issuer).await;
    let pat = bearer(&w.token);
    let h = [("authorization", pat.as_str())];
    let rest = w.s.rest();

    // whoami: the token acts as alice, who owns the benchmark.
    let (st, who) = rest.call("GET", "/api/v1/whoami", None, &h).await;
    assert_eq!(st, 200);
    assert_eq!((who["identity"].as_str(), who["authenticated"].clone()), (Some("alice"), json!(true)), "{who}");
    assert_eq!(who["owns"]["benchmarks"], json!(["bm"]), "{who}");

    // REST: every runner write applies.
    let run = |id: &str| json!({"tags": {"question": "Q1"}, "run_id": id, "benchmark_id": "bm", "arm": "CONTROL", "model": "gemini-x", "status": "running", "outcomes": [], "code_ref": code()});
    applied_rest("record_run", rest.call("POST", "/api/v1/runs", Some(&run("c1")), &h).await);
    applied_rest("append_run_outcomes", rest.call("POST", "/api/v1/runs/c1/outcomes", Some(&json!({"outcomes": outcomes()})), &h).await);
    applied_rest("complete_run", rest.call("PATCH", "/api/v1/runs/c1/complete", Some(&json!({"status": "ok"})), &h).await);
    applied_rest("set_run_evidence", rest.call("PATCH", "/api/v1/runs/c1/evidence", Some(&json!({"evidence_path": "/archive/c1.tar"})), &h).await);
    applied_rest("record_run", rest.call("POST", "/api/v1/runs", Some(&run("c2")), &h).await);
    applied_rest("update_run_status", rest.call("PATCH", "/api/v1/runs/c2/status",
        Some(&json!({"status": "invalid", "reason": "runner crashed", "cause": "infra_failure"})), &h).await);
    let sub = |id: &str| json!({"run_id": id, "benchmark_id": "bm", "theory_id": "TH-1", "model": "gemini-x",
        "code_ref": {"repo": "https://gitlab.example/alice/runner", "commit": "abc123"}, "outcomes": outcomes()});
    let r = applied_rest("submit_run", rest.call("POST", "/api/v1/runs/submit", Some(&sub("t1")), &h).await);
    // The run is owned by the minting user.
    assert_eq!(r["submitted_by"], "alice", "{r}");

    let (_, c1) = rest.call("GET", "/api/v1/runs/c1", None, &h).await;
    assert_eq!((c1["status"].as_str(), c1["evidence_path"].as_str()), (Some("ok"), Some("/archive/c1.tar")), "{c1}");
    let (_, c2) = rest.call("GET", "/api/v1/runs/c2", None, &h).await;
    assert_eq!(c2["status"], "invalid", "{c2}");
    // Recorded as the minter's: Bob's runner token submits a run of Alice's theory, and the leaderboard labels the run
    // reproduced_by bob.
    let bob = bearer(&issuer.token("bob"));
    let bm = w.s.mcp_with_headers(&[("authorization", bob.as_str())]).await;
    let minted = bm.call("create_api_token", json!({"label": "research runners bobhost"}), Default::default()).await;
    let bob_pat = bearer(minted["structuredContent"]["token"].as_str().unwrap());
    let r = applied_rest("submit_run (bob's token)", rest.call("POST", "/api/v1/runs/submit", Some(&sub("t3")), &[("authorization", bob_pat.as_str())]).await);
    assert_eq!((r["submitted_by"].as_str(), r["reproduced_by"].as_str()), (Some("bob"), Some("bob")), "{r}");
    let jwt = [("authorization", w.alice.as_str())];
    applied_rest("configure_question (JWT)", rest.call("PUT", "/api/v1/questions/Q1/config",
        Some(&json!({"benchmark_id": "bm", "scorer_id": "jeffreys_net_bits", "baseline": {"arm": "CONTROL", "model": "gemini-x"}})), &jwt).await);
    let (_, lb) = rest.call("GET", "/api/v1/questions/Q1/leaderboard?benchmark_id=bm", None, &[]).await;
    assert!(lb.to_string().contains(r#""reproduced_by":["bob"]"#), "{lb}");

    // MCP: the runner writes that are tools apply.
    let (st, b) = mcp_call(&w.s, "record_run", run("c3"), &w.token).await;
    applied("record_run", st, &b);
    let (st, b) = mcp_call(&w.s, "report_run_progress", json!({"run_id": "c3", "phase": "running items", "items_done": 1}), &w.token).await;
    applied("report_run_progress", st, &b);
    let (st, b) = mcp_call(&w.s, "append_run_outcomes", json!({"run_id": "c3", "outcomes": outcomes()}), &w.token).await;
    applied("append_run_outcomes", st, &b);
    let (st, b) = mcp_call(&w.s, "complete_run", json!({"run_id": "c3", "status": "ok"}), &w.token).await;
    applied("complete_run", st, &b);
    let (st, b) = mcp_call(&w.s, "record_run", sub("t2"), &w.token).await;
    let out = applied("record_run", st, &b);
    assert_eq!(out["as"], "alice", "{out}");

    // Reads work with the token, on both surfaces.
    for p in ["/api/v1/benchmarks", "/api/v1/runs?benchmark_id=bm", "/api/v1/questions", "/api/v1/theories",
        "/api/v1/questions/Q1/leaderboard?benchmark_id=bm", "/api/v1/benchmarks/bm/controls", "/api/v1/leaderboard/top"] {
        assert_eq!(rest.call("GET", p, None, &h).await.0, 200, "{p}");
    }
    for (tool, args) in [("whoami", json!({})), ("list_theories", json!({})), ("get_research_question", json!({"question_id": "Q1"})),
        ("list_benchmarks", json!({})), ("list_api_tokens", json!({}))] {
        let (st, b) = mcp_call(&w.s, tool, args, &w.token).await;
        applied(tool, st, &b);
    }
    let (st, b) = mcp_call(&w.s, "whoami", json!({}), &w.token).await;
    assert_eq!(applied("whoami", st, &b)["identity"], "alice");
    w.s.stop().await;
}

#[tokio::test]
async fn a_runner_token_is_refused_every_other_write_and_jwt_is_unaffected() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let w = world(&issuer).await;
    let pat = bearer(&w.token);
    let h = [("authorization", pat.as_str())];
    let jwt = [("authorization", w.alice.as_str())];
    let rest = w.s.rest();
    applied_rest("submit_run", rest.call("POST", "/api/v1/runs/submit", Some(&json!({"run_id": "t1", "benchmark_id": "bm", "theory_id": "TH-1",
        "model": "gemini-x", "code_ref": {"repo": "https://gitlab.example/alice/runner", "commit": "abc123"}, "outcomes": outcomes()})), &h).await);
    applied_rest("record_run", rest.call("POST", "/api/v1/runs", Some(&json!({"tags": {"question": "Q1"}, "run_id": "c1", "benchmark_id": "bm",
        "arm": "CONTROL", "model": "gemini-x", "status": "ok", "outcomes": outcomes(), "code_ref": code()})), &h).await);

    // REST: each refused write is a 403 naming the tool, before its handler runs (even with an empty body).
    for (m, p, name) in REFUSED {
        let (st, b) = rest.call(m, p, Some(&json!({})), &h).await;
        assert_eq!(st, 403, "{m} {p}: {b}");
        assert_runner_refusal(name, &b["error"]);
    }
    // MCP: each refused write that is a tool, with arguments that would apply for alice.
    for (tool, args) in refused_tool_calls() {
        let (st, b) = mcp_call(&w.s, tool, args, &w.token).await;
        assert!(st == 200 || st == 403, "{tool}: {st} {b}");
        assert_runner_refusal(tool, &error_of(&b));
    }
    // Every write tool is covered: the refused tools plus the runner tools are exactly the ledger's MCP writes.
    let listed: Vec<String> = w.s.mcp(None).await.list_tools().await.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    for (_, _, name) in REFUSED {
        assert_eq!(listed.iter().any(|t| t == name), refused_tool_calls().iter().any(|(t, _)| t == name), "{name}: a tool iff in refused_tool_calls");
    }

    // Nothing the token tried applied.
    let (_, t1) = rest.call("GET", "/api/v1/runs/t1", None, &jwt).await;
    assert_eq!(t1["status"], "ok", "{t1}");
    assert!(!t1.to_string().contains("by token"), "{t1}");
    let (_, qs) = rest.call("GET", "/api/v1/questions", None, &jwt).await;
    assert!(!qs.to_string().contains("Q9"), "{qs}");
    let (_, th) = rest.call("GET", "/api/v1/theories", None, &jwt).await;
    assert!(!th.to_string().contains("TH-9"), "{th}");
    let (_, bms) = rest.call("GET", "/api/v1/benchmarks", None, &jwt).await;
    assert!(!bms.to_string().contains("bm-2") && !bms.to_string().contains("quarantined"), "{bms}");

    // Token management needs the user's JWT: minting and revoking with the token are refused on both surfaces.
    let (st, b) = rest.call("POST", "/v1/create_api_token", Some(&json!({"label": "escalate"})), &h).await;
    assert_eq!(st, 403, "{b}");
    let (st, b) = rest.call("POST", "/v1/revoke_api_token", Some(&json!({"id": w.token_id})), &h).await;
    assert_eq!(st, 403, "{b}");
    let (st, b) = mcp_call(&w.s, "create_api_token", json!({"label": "escalate"}), &w.token).await;
    assert_eq!(st, 403, "{b}");
    assert_eq!(error_of(&b)["code"], "FORBIDDEN", "{b}");
    let (st, b) = mcp_call(&w.s, "revoke_api_token", json!({"id": w.token_id}), &w.token).await;
    assert_eq!(st, 403, "{b}");
    let (st, b) = rest.call("POST", "/v1/list_api_tokens", Some(&json!({})), &jwt).await;
    assert_eq!((st, b["tokens"].as_array().map(Vec::len)), (200, Some(1)), "only the one token was minted: {b}");

    // JWT callers are unaffected: alice certifies the token's run and invalidates a control, records a gate.
    // (the token's refused certify_run did not certify it: this one applies, and a second is already_certified)
    let (st, b) = rest.call("POST", "/api/v1/runs/t1/certify", Some(&json!({"note": "read the code"})), &jwt).await;
    assert_eq!((st, b["certification"].as_str(), b["certified_by"].as_str()), (200, Some("certified"), Some("alice")), "{b}");
    let (_, b) = rest.call("POST", "/api/v1/runs/t1/certify", Some(&json!({})), &jwt).await;
    assert_eq!(b["code"], "already_certified", "{b}");
    let r = rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q2", "title": "Still Alice's"})), &jwt).await;
    applied_rest("create_question (JWT)", r);
    let m = w.s.mcp_with_headers(&jwt).await;
    let r = m.call("invalidate_runs", json!({"run_ids": ["c1"], "reason": "bad seed", "cause": "infra_failure"}), Default::default()).await;
    assert_ne!(r["isError"], json!(true), "{r}");
    assert_ne!(r["structuredContent"]["ok"], json!(false), "{r}");
    w.s.stop().await;
}

/// The policy covers every registered route: with the token, a route answers 403 RUNNER_TOKEN_FORBIDDEN if and only if
/// it is a refused write or token management. Reads and runner writes with made-up ids and an empty body may 404, 422
/// or refuse, never that.
#[tokio::test]
async fn the_runner_token_policy_classifies_every_registered_route() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let w = world(&issuer).await;
    let http = reqwest::Client::new();
    let base = w.s.mcp_url.trim_end_matches("/mcp").to_string();
    let (_, handlers) = w.s.rest().get("/_emcp/handlers", None).await;
    let mut refused = Vec::new();
    for h in handlers.as_array().unwrap() {
        let (Some(name), Some(m), Some(p)) = (h["name"].as_str(), h["rest"]["method"].as_str(), h["rest"]["path"].as_str()) else { continue };
        if name == "revoke_api_token"
            || emcp_ledger::v2::handlers::RUNNER_OWNED_WRITES.contains(&name)
            || emcp_ledger::v2::handlers::RUNNER_PREREG_WRITES.contains(&name)
        {
            continue; // checked with real owned/unowned/prereg targets in dedicated tests
        }
        let path = p.replace('{', "").replace('}', "");
        let mut req = http.request(m.parse().unwrap(), format!("{base}{path}")).bearer_auth(&w.token);
        if m != "GET" {
            req = req.json(&json!({}));
        }
        let r = req.send().await.unwrap();
        let st = r.status().as_u16();
        let body: Value = r.json().await.unwrap_or(Value::Null);
        let denied = st == 403 && body["error"]["code"] == "RUNNER_TOKEN_FORBIDDEN";
        let expect = REFUSED.iter().any(|w| w.2 == name) || name == "create_api_token";
        assert_eq!(denied, expect, "{m} {p} ({name}) answered {st} {body}");
        assert_ne!(st, 401, "{m} {p} ({name}): the token is valid");
        if denied {
            refused.push(name.to_string());
        }
        if RUNNER.contains(&name) {
            assert_ne!(st, 403, "{name} is a runner write");
        }
    }
    assert_eq!(refused.len(), REFUSED.len() + 1, "every refused write is a registered route: {refused:?}");
    w.s.stop().await;
}

/// A wave's smoke gate (allow-owned): a runner token records a gate on a benchmark its minter owns, or on one a
/// question its minter owns links, on REST and MCP; on any other benchmark (someone else's, or unknown) it gets 403
/// RUNNER_TOKEN_FORBIDDEN and nothing is recorded. The token still cannot certify or invalidate, even on owned work.
#[tokio::test]
async fn a_runner_token_records_gates_only_on_its_minters_work() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let w = world(&issuer).await;
    let rest = w.s.rest();
    let pat = bearer(&w.token);
    let h = [("authorization", pat.as_str())];
    let jwt = [("authorization", w.alice.as_str())];
    let bob = bearer(&issuer.token("bob"));
    let hb = [("authorization", bob.as_str())];
    let bench = |id: &str| json!({"benchmark_id": id, "type": "spec_fidelity", "measurement_class": "binary_battery",
        "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
        "github_repo": format!("https://gitlab.example/bob/{id}")});
    // Bob owns bm-bob (unlinked) and bm-linked, which alice's question Q1 links.
    applied_rest("create_benchmark (bob)", rest.call("POST", "/api/v1/benchmarks", Some(&bench("bm-bob")), &hb).await);
    applied_rest("create_benchmark (bob)", rest.call("POST", "/api/v1/benchmarks", Some(&bench("bm-linked")), &hb).await);
    applied_rest("set_question_links (alice)", rest.call("PUT", "/api/v1/questions/Q1/links", Some(&json!({"benchmark_ids": ["bm", "bm-linked"]})), &jwt).await);
    let gate = |id: &str, bm: &str| json!({"gate_id": id, "benchmark_id": bm, "wave": "w1", "kind": "smoke", "passed": true,
        "run_ids": [], "evidence_path": "/evidence/w1", "reason": "smoke wave w1"});

    // Owned benchmark and question-linked benchmark: applied on REST and MCP.
    let g = applied_rest("record_gate (owned bm, REST)", rest.call("POST", "/api/v1/gates", Some(&gate("g-own", "bm")), &h).await);
    assert_eq!(g["gate"]["gate_id"], "g-own", "{g}");
    applied_rest("record_gate (question-linked, REST)", rest.call("POST", "/api/v1/gates", Some(&gate("g-linked", "bm-linked")), &h).await);
    let (st, b) = mcp_call(&w.s, "record_gate", gate("g-own-mcp", "bm"), &w.token).await;
    applied("record_gate (owned bm, MCP)", st, &b);
    let (st, b) = mcp_call(&w.s, "record_gate", gate("g-linked-mcp", "bm-linked"), &w.token).await;
    applied("record_gate (question-linked, MCP)", st, &b);
    // An owned-gate body that fails validation is the normal refusal, not RUNNER_TOKEN_FORBIDDEN.
    let (st, b) = rest.call("POST", "/api/v1/gates", Some(&json!({"gate_id": "g-bad", "benchmark_id": "bm", "wave": "w1", "kind": "nope",
        "passed": true, "run_ids": [], "evidence_path": "/e", "reason": "r"})), &h).await;
    assert_eq!((st, b["ok"].clone()), (200, json!(false)), "{b}");

    // Someone else's benchmark, an unknown one: 403 RUNNER_TOKEN_FORBIDDEN on both surfaces.
    for bm in ["bm-bob", "bm-unknown"] {
        let (st, b) = rest.call("POST", "/api/v1/gates", Some(&gate("g-no", bm)), &h).await;
        assert_eq!(st, 403, "{bm}: {b}");
        assert_runner_refusal("record_gate", &b["error"]);
        assert_eq!(b["error"]["details"]["benchmark_id"], bm, "{b}");
        let (st, b) = mcp_call(&w.s, "record_gate", gate("g-no-mcp", bm), &w.token).await;
        assert!(st == 200 || st == 403, "{bm}: {st} {b}");
        assert_runner_refusal("record_gate", &error_of(&b));
    }
    // Bob's token cannot gate alice's benchmark either.
    let bm_mcp = w.s.mcp_with_headers(&hb).await;
    let minted = bm_mcp.call("create_api_token", json!({"label": "research runners bobhost"}), Default::default()).await;
    let bob_pat = bearer(minted["structuredContent"]["token"].as_str().unwrap());
    let (st, b) = rest.call("POST", "/api/v1/gates", Some(&gate("g-bob-on-alice", "bm")), &[("authorization", bob_pat.as_str())]).await;
    assert_eq!(st, 403, "{b}");
    assert_runner_refusal("record_gate", &b["error"]);
    // ...but can gate his own.
    applied_rest("record_gate (bob's token, own bm)", rest.call("POST", "/api/v1/gates", Some(&gate("g-bob", "bm-bob")), &[("authorization", bob_pat.as_str())]).await);

    // Exactly the allowed gates were recorded.
    let (_, gates) = rest.call("GET", "/api/v1/gates", None, &jwt).await;
    let mut ids: Vec<String> = gates["gates"].as_array().unwrap().iter().map(|g| g["gate_id"].as_str().unwrap().to_string()).collect();
    ids.sort();
    assert_eq!(ids, ["g-bob", "g-linked", "g-linked-mcp", "g-own", "g-own-mcp"], "{gates}");

    // Owned work still does not open certify or invalidate to the token.
    applied_rest("record_run", rest.call("POST", "/api/v1/runs", Some(&json!({"tags": {"question": "Q1"}, "run_id": "c1", "benchmark_id": "bm",
        "arm": "CONTROL", "model": "gemini-x", "status": "ok", "wave": "w1", "outcomes": outcomes(), "code_ref": code()})), &h).await);
    for (m, p, name) in [("POST", "/api/v1/runs/c1/certify", "certify_run"), ("POST", "/api/v1/runs/invalidate", "invalidate_runs")] {
        let (st, b) = rest.call(m, p, Some(&json!({"run_ids": ["c1"], "reason": "r", "cause": "infra_failure"})), &h).await;
        assert_eq!(st, 403, "{name}: {b}");
        assert_runner_refusal(name, &b["error"]);
    }

    // rescore_run follows the same allow-owned rule as record_gate on REST and MCP.
    applied_rest("record_run (bm-linked)", rest.call("POST", "/api/v1/runs", Some(&json!({"tags": {"question": "Q1"}, "run_id": "c-linked", "benchmark_id": "bm-linked",
        "arm": "CONTROL", "model": "gemini-x", "status": "ok", "wave": "w1", "outcomes": outcomes(), "code_ref": code()})), &h).await);
    applied_rest("record_run (bm-bob)", rest.call("POST", "/api/v1/runs", Some(&json!({"tags": {"question": "Q1"}, "run_id": "c-bob", "benchmark_id": "bm-bob",
        "arm": "CONTROL", "model": "gemini-x", "status": "ok", "wave": "w1", "outcomes": outcomes(), "code_ref": code()})), &[("authorization", bob_pat.as_str())]).await);
    let rescore_body = json!({"outcomes": outcomes(), "scorer_revision": "pool-v4", "reason": "pool grew"});
    applied_rest("rescore_run (owned bm, REST)", rest.call("POST", "/api/v1/runs/c1/rescore", Some(&rescore_body), &h).await);
    applied_rest("rescore_run (question-linked, REST)", rest.call("POST", "/api/v1/runs/c-linked/rescore", Some(&rescore_body), &h).await);
    let (st, b) = mcp_call(&w.s, "rescore_run", json!({"run_id": "c1", "outcomes": outcomes(), "scorer_revision": "pool-v5", "reason": "mcp rescore"}), &w.token).await;
    applied("rescore_run (owned bm, MCP)", st, &b);
    let (st, b) = rest.call("POST", "/api/v1/runs/c-bob/rescore", Some(&rescore_body), &h).await;
    assert_eq!(st, 403, "rescore_run on bob's bm: {b}");
    assert_runner_refusal("rescore_run", &b["error"]);
    let (st, b) = mcp_call(&w.s, "rescore_run", json!({"run_id": "c-bob", "outcomes": outcomes(), "scorer_revision": "pool-v4", "reason": "nope"}), &w.token).await;
    assert!(st == 200 || st == 403, "{st} {b}");
    assert_runner_refusal("rescore_run", &error_of(&b));

    // attach_theory_log follows the same allow-owned rule on REST and MCP.
    applied_rest("create_question (bob)", rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q-BOB", "title": "Bob Q"})), &hb).await);
    applied_rest("submit_theory (bob)", rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-BOB", "name": "Bob theory", "question_id": "Q-BOB"})), &hb).await);
    let log_body = json!({"kind": "note", "body": "wave write-up from runner"});
    applied_rest("attach_theory_log (owned theory, REST)", rest.call("POST", "/api/v1/theories/TH-1/logs", Some(&log_body), &h).await);
    let (st, b) = mcp_call(&w.s, "attach_theory_log", json!({"theory_id": "TH-1", "kind": "note", "body": "mcp write-up"}), &w.token).await;
    applied("attach_theory_log (owned theory, MCP)", st, &b);
    for th in ["TH-BOB", "TH-UNKNOWN"] {
        let (st, b) = rest.call("POST", &format!("/api/v1/theories/{th}/logs"), Some(&log_body), &h).await;
        assert_eq!(st, 403, "attach_theory_log on {th}: {b}");
        assert_runner_refusal("attach_theory_log", &b["error"]);
        let (st, b) = mcp_call(&w.s, "attach_theory_log", json!({"theory_id": th, "kind": "note", "body": "nope"}), &w.token).await;
        assert!(st == 200 || st == 403, "{th}: {st} {b}");
        assert_runner_refusal("attach_theory_log", &error_of(&b));
    }

    // submit_theory follows the same allow-owned rule (new testing-only theories on minter's own question).
    let created = applied_rest(
        "submit_theory (owned question, REST)",
        rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-NEW", "name": "Stacked arm", "question_id": "Q1", "status": "testing"})), &h).await,
    );
    assert_eq!((created["theory_id"].as_str(), created["status"].as_str()), (Some("TH-NEW"), Some("testing")), "{created}");
    let (st, b) = mcp_call(&w.s, "submit_theory", json!({"theory_id": "TH-NEW-MCP", "name": "Stacked MCP", "question_id": "Q1"}), &w.token).await;
    applied("submit_theory (owned question, MCP)", st, &b);

    // Refusal 1: existing theory_id -> already_exists (REST + MCP).
    let (st, b) = rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-1", "name": "Dup", "question_id": "Q1"})), &h).await;
    assert_eq!((st, b["ok"].clone(), b["code"].clone()), (200, json!(false), json!("already_exists")), "{b}");
    let (st, b) = mcp_call(&w.s, "submit_theory", json!({"theory_id": "TH-1", "name": "Dup", "question_id": "Q1"}), &w.token).await;
    assert_eq!((st, b["result"]["structuredContent"]["ok"].clone(), b["result"]["structuredContent"]["code"].clone()), (200, json!(false), json!("already_exists")), "{b}");

    // Refusal 2: status other than 'testing' -> refused (REST + MCP).
    for bad_status in ["accepted", "rejected", "retired"] {
        let (st, b) = rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-BAD-ST", "name": "Bad status", "question_id": "Q1", "status": bad_status})), &h).await;
        assert_eq!((st, b["ok"].clone()), (200, json!(false)), "{bad_status}: {b}");
        let (st, b) = mcp_call(&w.s, "submit_theory", json!({"theory_id": "TH-BAD-ST", "name": "Bad status", "question_id": "Q1", "status": bad_status}), &w.token).await;
        assert_eq!((st, b["result"]["structuredContent"]["ok"].clone()), (200, json!(false)), "{bad_status}: {b}");
    }

    // Refusal 3: someone else's question (or unknown question) -> 403 RUNNER_TOKEN_FORBIDDEN (REST + MCP).
    for qid in ["Q-BOB", "Q-UNKNOWN"] {
        let (st, b) = rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-OTHER-Q", "name": "Other Q", "question_id": qid})), &h).await;
        assert_eq!(st, 403, "{qid}: {b}");
        assert_runner_refusal("submit_theory", &b["error"]);
        let (st, b) = mcp_call(&w.s, "submit_theory", json!({"theory_id": "TH-OTHER-Q", "name": "Other Q", "question_id": qid}), &w.token).await;
        assert!(st == 200 || st == 403, "{qid}: {st} {b}");
        assert_runner_refusal("submit_theory", &error_of(&b));
    }

    // Refusal 4: overwrite=true -> refused (REST + MCP).
    let (st, b) = rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-NEW", "name": "Overwrite", "question_id": "Q1", "overwrite": true})), &h).await;
    assert_eq!((st, b["ok"].clone()), (200, json!(false)), "{b}");
    let (st, b) = mcp_call(&w.s, "submit_theory", json!({"theory_id": "TH-NEW", "name": "Overwrite", "question_id": "Q1", "overwrite": true}), &w.token).await;
    assert_eq!((st, b["result"]["structuredContent"]["ok"].clone()), (200, json!(false)), "{b}");
    w.s.stop().await;
}

#[tokio::test]
async fn a_revoked_runner_token_gets_401() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let w = world(&issuer).await;
    let pat = bearer(&w.token);
    let h = [("authorization", pat.as_str())];
    let rest = w.s.rest();
    assert_eq!(rest.call("GET", "/api/v1/whoami", None, &h).await.0, 200);

    // Alice, signed in over MCP, revokes it.
    let m = w.s.mcp_with_headers(&[("authorization", w.alice.as_str())]).await;
    let r = m.call("revoke_api_token", json!({"id": w.token_id}), Default::default()).await;
    assert_ne!(r["isError"], json!(true), "{r}");

    let (st, b) = rest.call("GET", "/api/v1/whoami", None, &h).await;
    assert_eq!(st, 401, "{b}");
    let (st, b) = rest.call("GET", "/api/v1/benchmarks", None, &h).await;
    assert_eq!(st, 401, "{b}");
    let (st, b) = rest.call("POST", "/api/v1/runs", Some(&json!({"tags": {"question": "Q1"}, "run_id": "c9", "benchmark_id": "bm", "arm": "CONTROL",
        "model": "gemini-x", "status": "running", "outcomes": []})), &h).await;
    assert_eq!(st, 401, "{b}");
    let (st, b) = mcp_call(&w.s, "whoami", json!({}), &w.token).await;
    assert_eq!(st, 401, "{b}");
    let (st, b) = mcp_call(&w.s, "record_run", json!({"run_id": "c9", "benchmark_id": "bm"}), &w.token).await;
    assert_eq!(st, 401, "{b}");
    let (_, runs) = rest.call("GET", "/api/v1/runs?benchmark_id=bm", None, &[]).await;
    assert!(!runs.to_string().contains("c9"), "{runs}");
    w.s.stop().await;
}

/// Readable names: a signed-in user's write records the display name its token claims carry
/// (`name`, else `email`); the reads join it, and a runner token's runs show its minter's name. A caller whose token
/// carries neither is shown by id.
#[tokio::test]
async fn reads_name_owners_and_submitters_from_the_writers_token_claims() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let s = ledger(&issuer).await;
    let rest = s.rest();
    let alice = bearer(&issuer.token_with("user_alice", json!({"name": "Alice Example", "email": "alice@example.com"})));
    let bob = bearer(&issuer.token_with("user_bob", json!({"email": "bob@example.com"})));
    let carol = bearer(&issuer.token("user_carol"));
    let ha = [("authorization", alice.as_str())];
    applied_rest("create_question", rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q1", "title": "Fixture"})), &ha).await);
    applied_rest("create_benchmark", rest.call("POST", "/api/v1/benchmarks", Some(&json!({"benchmark_id": "bm", "type": "spec_fidelity",
        "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher",
        "official_scorer_unit": "bits", "github_repo": "https://gitlab.example/alice/bm"})), &ha).await);
    applied_rest("set_question_links", rest.call("PUT", "/api/v1/questions/Q1/links", Some(&json!({"benchmark_ids": ["bm"]})), &ha).await);
    applied_rest("submit_theory", rest.call("POST", "/api/v1/theories/submit", Some(&json!({"theory_id": "TH-1", "name": "A theory", "question_id": "Q1"})), &ha).await);
    let hb = [("authorization", bob.as_str())];
    applied_rest("create_question", rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q2", "title": "Bob's"})), &hb).await);
    let hc = [("authorization", carol.as_str())];
    applied_rest("create_question", rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q3", "title": "Carol's"})), &hc).await);

    let (_, qs) = rest.call("GET", "/api/v1/questions", None, &[]).await;
    let named: Vec<(String, String)> = qs["questions"].as_array().unwrap().iter()
        .map(|q| (q["owner"].as_str().unwrap().to_string(), q["owner_name"].as_str().unwrap().to_string())).collect();
    assert_eq!(named, [("user_alice", "Alice Example"), ("user_bob", "bob@example.com"), ("user_carol", "user_carol")]
        .map(|(a, b)| (a.to_string(), b.to_string())), "{qs}");
    let (_, bs) = rest.call("GET", "/api/v1/benchmarks", None, &[]).await;
    assert_eq!((bs["benchmarks"][0]["owner"].as_str(), bs["benchmarks"][0]["owner_name"].as_str()), (Some("user_alice"), Some("Alice Example")), "{bs}");
    // over MCP the benchmark itself names its owner
    let m = s.mcp_with_headers(&ha).await;
    let r = m.call("get_benchmark", json!({"benchmark_id": "bm"}), Default::default()).await;
    assert_eq!(r["structuredContent"]["owner_name"], "Alice Example", "{r}");

    // Alice mints a runner token; its runs are hers, named from her claims.
    let minted = m.call("create_api_token", json!({"label": "research runners testhost"}), Default::default()).await;
    let pat = bearer(minted["structuredContent"]["token"].as_str().unwrap());
    let hp = [("authorization", pat.as_str())];
    applied_rest("record_run", rest.call("POST", "/api/v1/runs", Some(&json!({"tags": {"question": "Q1"}, "run_id": "c1", "benchmark_id": "bm",
        "arm": "CONTROL", "model": "gemini-x", "status": "ok", "outcomes": outcomes(), "code_ref": code()})), &hp).await);
    applied_rest("submit_run", rest.call("POST", "/api/v1/runs/submit", Some(&json!({"run_id": "t1", "benchmark_id": "bm", "theory_id": "TH-1",
        "model": "gemini-x", "code_ref": {"repo": "https://gitlab.example/alice/runner", "commit": "abc123"}, "outcomes": outcomes()})), &hp).await);
    let (_, runs) = rest.call("GET", "/api/v1/runs?benchmark_id=bm&fields=submitted_by,submitted_by_name", None, &[]).await;
    for r in runs["runs"].as_array().unwrap() {
        assert_eq!((r["submitted_by"].as_str(), r["submitted_by_name"].as_str()), (Some("user_alice"), Some("Alice Example")), "{r}");
    }
    let (_, t1) = rest.call("GET", "/api/v1/runs/t1", None, &[]).await;
    assert_eq!(t1["submitted_by_name"], "Alice Example", "{t1}");
    let (_, ranked) = rest.call("POST", "/api/v1/benchmarks/bm/score", Some(&json!({"scorer_id": "jeffreys_net_bits", "model": "gemini-x"})), &[]).await;
    let row = ranked["rankings"].as_array().unwrap().iter().find(|r| r["theory_id"] == "TH-1").unwrap_or_else(|| panic!("{ranked}"));
    assert_eq!(row["submitters"], json!([{"id": "user_alice", "name": "Alice Example"}]), "{row}");
    s.stop().await;
}

/// set_delta_min is a tool with the REST route's owner check: a signed-in non-owner is refused
/// not_owner on both surfaces, the owner applies it over MCP, and the two surfaces answer alike.
#[tokio::test]
async fn delta_min_is_owner_only_over_mcp_and_rest() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let w = world(&issuer).await;
    let (alice, bob) = (issuer.token("alice"), issuer.token("bob"));
    let rest = w.s.rest();
    let anon: [(&str, &str); 0] = [];
    let body = json!({"delta_min": 0.2, "mode": "relative", "note": "20% over the control median"});
    let args = json!({"benchmark_id": "bm", "delta_min": 0.2, "delta_min_mode": "relative", "reason": "20% over the control median"});

    // bob is signed in but does not own bm: the ledger's not_owner refusal, as data, on MCP and REST alike.
    let (st, b) = mcp_call(&w.s, "update_benchmark", args.clone(), &bob).await;
    assert_eq!(st, 200, "{b}");
    let refused = b["result"]["structuredContent"].clone();
    assert_eq!((refused["ok"].clone(), refused["code"].as_str()), (json!(false), Some("not_owner")), "{b}");
    let (st, r) = rest.call("PATCH", "/api/v1/benchmarks/bm/delta-min", Some(&body), &[("authorization", bearer(&bob).as_str())]).await;
    assert_eq!((st, r), (200, refused));
    let (_, bm) = rest.call("GET", "/api/v1/benchmarks/bm", None, &anon).await;
    assert!(bm["delta_min"].is_null(), "bob's call applied nothing: {bm}");

    // alice owns it: applied over MCP, and over the REST route.
    let (st, b) = mcp_call(&w.s, "update_benchmark", args, &alice).await;
    applied("update_benchmark", st, &b);
    let (_, bm) = rest.call("GET", "/api/v1/benchmarks/bm", None, &anon).await;
    assert_eq!((bm["delta_min"].clone(), bm["delta_min_mode"].clone()), (json!(0.2), json!("relative")), "{bm}");
    let (st, r) = rest.call("PATCH", "/api/v1/benchmarks/bm/delta-min", Some(&body), &[("authorization", w.alice.as_str())]).await;
    assert_eq!((st, r), (200, json!({"benchmark_id": "bm", "delta_min": 0.2, "mode": "relative", "note": "20% over the control median"})));

    // the validation refusals come from the same service function
    let (st, b) = mcp_call(&w.s, "update_benchmark", json!({"benchmark_id": "bm", "delta_min": 50.0, "delta_min_mode": "relative"}), &alice).await;
    assert_eq!(st, 200, "{b}");
    assert_eq!(b["result"]["structuredContent"]["code"], "DELTA_MIN_RELATIVE_RANGE", "{b}");
    w.s.stop().await;
}

/// Pre-registered benchmark updates for runner tokens (`THEORYCRAFT-T-PREREG-BENCH-WRITES`):
/// - Without a matching approved PREREG step, runner tokens get 403 RUNNER_TOKEN_FORBIDDEN on
///   `create_benchmark_version` (REST + MCP), `set_delta_min` and `set_inference_engine` (REST only).
/// - A runner token CANNOT self-approve a PREREG step (closing PREREG with a runner token alone still refuses).
/// - Closing PREREG via a signed-in non-runner owner session OR approving via an owner-answered `plan_decision`
///   authorizes ONLY the exact declared benchmark updates on benchmarks owned by the token's minter and linked
///   to the question.
/// - Any parameter mismatch (different version, delta_min, mode, inference_engine, benchmark_id) or another
///   owner's benchmark is refused 403 RUNNER_TOKEN_FORBIDDEN.
#[tokio::test]
async fn a_runner_token_prereg_benchmark_writes_require_approved_matching_prereg() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let w = world(&issuer).await;
    let rest = w.s.rest();
    let pat = bearer(&w.token);
    let hp = [("authorization", pat.as_str())];
    let jwt = [("authorization", w.alice.as_str())];
    let bob = bearer(&issuer.token("bob"));
    let hb = [("authorization", bob.as_str())];

    let bench_req = |id: &str, owner: &str| {
        json!({
            "benchmark_id": id,
            "type": "spec_fidelity",
            "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "official_scorer_unit": "bits",
            "github_repo": format!("https://gitlab.example/{owner}/{id}")
        })
    };

    // 1. Default refusal: NO prereg -> 403 RUNNER_TOKEN_FORBIDDEN on REST + MCP for all three operations.
    for (m, p, body, tool, mcp_args) in [
        (
            "POST",
            "/api/v1/benchmarks/bm/versions",
            json!({"version": "v2", "reason": "prereg redesign"}),
            "create_benchmark_version",
            Some(json!({"benchmark_id": "bm", "version": "v2", "reason": "prereg redesign"})),
        ),
        (
            "PATCH",
            "/api/v1/benchmarks/bm/delta-min",
            json!({"delta_min": 0.2, "mode": "relative", "note": "prereg"}),
            "set_delta_min",
            None,
        ),
        (
            "PATCH",
            "/api/v1/benchmarks/bm/inference-engine",
            json!({"inference_engine": "hodges_lehmann"}),
            "set_inference_engine",
            None,
        ),
    ] {
        let (st, b) = rest.call(m, p, Some(&body), &hp).await;
        assert_eq!(st, 403, "no-prereg REST {tool}: {b}");
        assert_runner_refusal(tool, &b["error"]);
        if let Some(mcp_args) = mcp_args {
            let (st, b) = mcp_call(&w.s, tool, mcp_args, &w.token).await;
            assert!(st == 200 || st == 403, "no-prereg MCP {tool}: {st} {b}");
            assert_runner_refusal(tool, &error_of(&b));
        }
    }

    // 2. Runner token CANNOT self-approve PREREG: closing PREREG via runner token without an owner plan_decision
    //    must still refuse all three benchmark updates.
    applied_rest(
        "create_experiment_plan (wave-only)",
        rest.call(
            "POST",
            "/api/v1/questions/Q1/plan",
            Some(&json!({
                "playbook": "wave-only",
                "wave": "w1",
                "benchmarks": ["bm"],
                "model": "gemini-x",
                "arms": ["CONTROL", "TH-1"]
            })),
            &jwt,
        )
        .await,
    );
    let prereg_updates = json!([
        {"benchmark_id": "bm", "operation": "create_benchmark_version", "version": "v2"},
        {"benchmark_id": "bm", "operation": "set_delta_min", "delta_min": 0.2, "delta_min_mode": "relative"},
        {"benchmark_id": "bm", "operation": "set_inference_engine", "inference_engine": "hodges_lehmann"}
    ]);
    applied_rest(
        "complete Q1 W1-LIT",
        rest.call(
            "POST",
            "/api/v1/questions/Q1/plan/nodes/W1-LIT/complete",
            Some(&json!({"outcome_note": "lit review done", "outcome": "passed"})),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete Q1 W1-THEORIES",
        rest.call(
            "POST",
            "/api/v1/questions/Q1/plan/nodes/W1-THEORIES/complete",
            Some(&json!({"outcome_note": "TH-1 bound in wave w1", "outcome": "passed"})),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete PREREG via runner token",
        rest.call(
            "POST",
            "/api/v1/questions/Q1/plan/nodes/W1-PREREG/complete",
            Some(&json!({
                "outcome_note": "runner froze PREREG",
                "outcome": "passed",
                "evidence": {"benchmark_updates": prereg_updates}
            })),
            &hp,
        )
        .await,
    );
    for (m, p, body, tool) in [
        ("POST", "/api/v1/benchmarks/bm/versions", json!({"version": "v2", "reason": "self-approved?"}), "create_benchmark_version"),
        ("PATCH", "/api/v1/benchmarks/bm/delta-min", json!({"delta_min": 0.2, "mode": "relative"}), "set_delta_min"),
        ("PATCH", "/api/v1/benchmarks/bm/inference-engine", json!({"inference_engine": "hodges_lehmann"}), "set_inference_engine"),
    ] {
        let (st, b) = rest.call(m, p, Some(&body), &hp).await;
        assert_eq!(st, 403, "runner self-closed PREREG must refuse {tool}: {b}");
        assert_runner_refusal(tool, &b["error"]);
    }

    // 3. Rejected owner decision on PREREG keeps it refused; approving owner decision unlocks exact updates.
    let d1 = applied_rest(
        "raise_plan_decision (d1)",
        rest.call(
            "POST",
            "/api/v1/questions/Q1/plan/decisions",
            Some(&json!({
                "decision_id": "Q1-DEC-1",
                "node_id": "W1-PREREG",
                "question_text": "Approve wave w1 benchmark updates?",
                "options": [
                    {"key": "approve", "label": "Approve"},
                    {"key": "reject", "label": "Reject"}
                ]
            })),
            &hp,
        )
        .await,
    );
    let d1_id = d1["decision_id"].as_str().unwrap().to_string();
    // Runner token cannot answer the decision itself.
    let (st, b) = rest
        .call(
            "POST",
            &format!("/api/v1/questions/Q1/plan/decisions/{d1_id}/answer"),
            Some(&json!({"answer_key": "approve"})),
            &hp,
        )
        .await;
    assert_eq!(st, 403, "runner cannot answer plan_decision: {b}");
    assert_runner_refusal("answer_plan_decision", &b["error"]);

    // Owner rejects d1 -> still refused.
    applied_rest(
        "answer_plan_decision (reject)",
        rest.call(
            "POST",
            &format!("/api/v1/questions/Q1/plan/decisions/{d1_id}/answer"),
            Some(&json!({"answer_key": "reject", "answer_note": "wait"})),
            &jwt,
        )
        .await,
    );
    let (st, b) = rest
        .call("PATCH", "/api/v1/benchmarks/bm/delta-min", Some(&json!({"delta_min": 0.2, "mode": "relative"})), &hp)
        .await;
    assert_eq!(st, 403, "rejected PREREG decision must refuse: {b}");
    assert_runner_refusal("set_delta_min", &b["error"]);

    // Owner approves a fresh decision on W1-PREREG -> exact declared updates now succeed!
    let d2 = applied_rest(
        "raise_plan_decision (d2)",
        rest.call(
            "POST",
            "/api/v1/questions/Q1/plan/decisions",
            Some(&json!({
                "decision_id": "Q1-DEC-2",
                "node_id": "W1-PREREG",
                "question_text": "Approve wave w1 benchmark updates (rev 2)?",
                "options": [
                    {"key": "approve", "label": "Approve"},
                    {"key": "reject", "label": "Reject"}
                ]
            })),
            &hp,
        )
        .await,
    );
    let d2_id = d2["decision_id"].as_str().unwrap().to_string();
    applied_rest(
        "answer_plan_decision (approve)",
        rest.call(
            "POST",
            &format!("/api/v1/questions/Q1/plan/decisions/{d2_id}/answer"),
            Some(&json!({"answer_key": "approve", "answer_note": "approved for wave w1"})),
            &jwt,
        )
        .await,
    );

    // Exact matches succeed.
    let v_res = applied_rest(
        "create_benchmark_version via runner token (approved prereg, REST)",
        rest.call("POST", "/api/v1/benchmarks/bm/versions", Some(&json!({"version": "v2", "reason": "prereg v2"})), &hp).await,
    );
    assert_eq!(v_res["current_version"], "v2", "{v_res}");
    let dm_res = applied_rest(
        "set_delta_min via runner token (approved prereg)",
        rest.call("PATCH", "/api/v1/benchmarks/bm/delta-min", Some(&json!({"delta_min": 0.2, "mode": "relative", "note": "prereg"})), &hp).await,
    );
    assert_eq!((dm_res["delta_min"].clone(), dm_res["mode"].clone()), (json!(0.2), json!("relative")), "{dm_res}");
    let eng_res = applied_rest(
        "set_inference_engine via runner token (approved prereg)",
        rest.call("PATCH", "/api/v1/benchmarks/bm/inference-engine", Some(&json!({"inference_engine": "hodges_lehmann"})), &hp).await,
    );
    assert_eq!(eng_res["inference_engine"], "hodges_lehmann", "{eng_res}");

    // 4. Parameter mismatches are STILL refused with 403 RUNNER_TOKEN_FORBIDDEN.
    for (m, p, body, tool) in [
        ("POST", "/api/v1/benchmarks/bm/versions", json!({"version": "v3", "reason": "undeclared"}), "create_benchmark_version"),
        ("PATCH", "/api/v1/benchmarks/bm/delta-min", json!({"delta_min": 0.25, "mode": "relative"}), "set_delta_min"),
        ("PATCH", "/api/v1/benchmarks/bm/delta-min", json!({"delta_min": 0.2, "mode": "absolute"}), "set_delta_min"),
        ("PATCH", "/api/v1/benchmarks/bm/inference-engine", json!({"inference_engine": "cluster_bootstrap"}), "set_inference_engine"),
    ] {
        let (st, b) = rest.call(m, p, Some(&body), &hp).await;
        assert_eq!(st, 403, "mismatched {tool} ({body}) must refuse: {b}");
        assert_runner_refusal(tool, &b["error"]);
    }

    // 5. Owner-closed PREREG (JWT session, no plan_decision needed) authorizes exact updates on bm2,
    //    while undeclared benchmarks remain refused.
    applied_rest("create_benchmark (bm2)", rest.call("POST", "/api/v1/benchmarks", Some(&bench_req("bm2", "alice")), &jwt).await);
    applied_rest("create_question (Q2)", rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q2", "title": "Q2"})), &jwt).await);
    applied_rest("set_question_links (Q2 -> bm2)", rest.call("PUT", "/api/v1/questions/Q2/links", Some(&json!({"benchmark_ids": ["bm2"]})), &jwt).await);

    // Before Q2's PREREG is closed, bm2 is refused even though bm was approved on Q1.
    let (st, b) = rest
        .call("PATCH", "/api/v1/benchmarks/bm2/delta-min", Some(&json!({"delta_min": 0.15, "mode": "absolute"})), &hp)
        .await;
    assert_eq!(st, 403, "bm2 without PREREG must refuse: {b}");
    assert_runner_refusal("set_delta_min", &b["error"]);

    applied_rest(
        "create_experiment_plan (Q2)",
        rest.call(
            "POST",
            "/api/v1/questions/Q2/plan",
            Some(&json!({
                "playbook": "wave-only",
                "wave": "q2w1",
                "benchmarks": ["bm2"],
                "model": "gemini-x",
                "arms": ["CONTROL"]
            })),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete Q2 Q2W1-LIT",
        rest.call(
            "POST",
            "/api/v1/questions/Q2/plan/nodes/Q2W1-LIT/complete",
            Some(&json!({"outcome_note": "Q2 lit done", "outcome": "passed"})),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete Q2 Q2W1-THEORIES",
        rest.call(
            "POST",
            "/api/v1/questions/Q2/plan/nodes/Q2W1-THEORIES/complete",
            Some(&json!({"outcome_note": "Q2 theories ready", "outcome": "passed"})),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete Q2 PREREG via owner JWT",
        rest.call(
            "POST",
            "/api/v1/questions/Q2/plan/nodes/Q2W1-PREREG/complete",
            Some(&json!({
                "outcome_note": "alice froze Q2 PREREG",
                "outcome": "passed",
                "evidence": {
                    "benchmark_updates": [
                        {"benchmark_id": "bm2", "operation": "create_benchmark_version", "version": "v2"},
                        {"benchmark_id": "bm2", "operation": "set_delta_min", "delta_min": 0.15, "delta_min_mode": "absolute"},
                        {"benchmark_id": "bm2", "operation": "set_inference_engine", "inference_engine": "hodges_lehmann"}
                    ]
                }
            })),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "bm2 create_benchmark_version via runner token (owner-closed PREREG)",
        rest.call("POST", "/api/v1/benchmarks/bm2/versions", Some(&json!({"version": "v2", "reason": "owner prereg"})), &hp).await,
    );
    applied_rest(
        "bm2 set_delta_min via runner token (owner-closed PREREG)",
        rest.call("PATCH", "/api/v1/benchmarks/bm2/delta-min", Some(&json!({"delta_min": 0.15, "mode": "absolute"})), &hp).await,
    );
    applied_rest(
        "bm2 set_inference_engine via runner token (owner-closed PREREG)",
        rest.call("PATCH", "/api/v1/benchmarks/bm2/inference-engine", Some(&json!({"inference_engine": "hodges_lehmann"})), &hp).await,
    );

    // 6. Benchmark owned by a different user (bob) is ALWAYS refused 403, even if linked to alice's question
    //    and declared in alice's owner-closed PREREG.
    applied_rest("create_benchmark (bm-bob)", rest.call("POST", "/api/v1/benchmarks", Some(&bench_req("bm-bob", "bob")), &hb).await);
    applied_rest("create_question (Q3)", rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q3", "title": "Q3"})), &jwt).await);
    applied_rest("set_question_links (Q3 -> bm-bob)", rest.call("PUT", "/api/v1/questions/Q3/links", Some(&json!({"benchmark_ids": ["bm-bob"]})), &jwt).await);
    applied_rest(
        "create_experiment_plan (Q3)",
        rest.call(
            "POST",
            "/api/v1/questions/Q3/plan",
            Some(&json!({
                "playbook": "wave-only",
                "wave": "q3w1",
                "benchmarks": ["bm-bob"],
                "model": "gemini-x",
                "arms": ["CONTROL"]
            })),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete Q3 Q3W1-LIT",
        rest.call(
            "POST",
            "/api/v1/questions/Q3/plan/nodes/Q3W1-LIT/complete",
            Some(&json!({"outcome_note": "Q3 lit done", "outcome": "passed"})),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete Q3 Q3W1-THEORIES",
        rest.call(
            "POST",
            "/api/v1/questions/Q3/plan/nodes/Q3W1-THEORIES/complete",
            Some(&json!({"outcome_note": "Q3 theories ready", "outcome": "passed"})),
            &jwt,
        )
        .await,
    );
    applied_rest(
        "complete Q3 PREREG via alice JWT",
        rest.call(
            "POST",
            "/api/v1/questions/Q3/plan/nodes/Q3W1-PREREG/complete",
            Some(&json!({
                "outcome_note": "alice tried to declare update on bob's bm",
                "outcome": "passed",
                "evidence": {
                    "benchmark_updates": [
                        {"benchmark_id": "bm-bob", "operation": "set_delta_min", "delta_min": 0.1, "delta_min_mode": "absolute"},
                        {"benchmark_id": "bm-bob", "operation": "set_inference_engine", "inference_engine": "hodges_lehmann"},
                        {"benchmark_id": "bm-bob", "operation": "create_benchmark_version", "version": "v2"}
                    ]
                }
            })),
            &jwt,
        )
        .await,
    );
    for (m, p, body, tool) in [
        ("PATCH", "/api/v1/benchmarks/bm-bob/delta-min", json!({"delta_min": 0.1, "mode": "absolute"}), "set_delta_min"),
        ("PATCH", "/api/v1/benchmarks/bm-bob/inference-engine", json!({"inference_engine": "hodges_lehmann"}), "set_inference_engine"),
        ("POST", "/api/v1/benchmarks/bm-bob/versions", json!({"version": "v2", "reason": "nope"}), "create_benchmark_version"),
    ] {
        let (st, b) = rest.call(m, p, Some(&body), &hp).await;
        assert_eq!(st, 403, "bob's benchmark must refuse {tool}: {b}");
        assert_runner_refusal(tool, &b["error"]);
    }

    w.s.stop().await;
}
