//! Multi-user multi-user step C: the auth switch. With auth off (the default, and the shipped config's auth block) the ledger
//! answers byte-for-byte as before; with auth on (mode: optional) every write is refused 401 with the
//! protected-resource challenge on REST and MCP, reads stay open, and a verified token's subject is the caller.
//!
//! The issuer is the framework's mock (emcp-tests/tests/auth.rs): a disposable ES256 key served over loopback
//! discovery. emcp-testkit needs one process per test: `cargo nextest run --test v2_auth`.
use std::path::PathBuf;

use emcp_testkit::{McpClient, RestClient, TestConfig, TestServer};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
use issuer::{Issuer, RESOURCE};
use serde_json::{Value, json};
const CHALLENGE: &str = "Bearer resource_metadata=\"https://theorycraft.example/.well-known/oauth-protected-resource\"";
const META: &str = "/.well-known/oauth-protected-resource";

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

/// The `auth:` block of the shipped config/emcp-ledger-v2.yaml, as written (enabled: false).
fn shipped_auth_block() -> String {
    let cfg = std::fs::read_to_string(root().join("config/emcp-ledger-v2.yaml")).unwrap();
    let mut out = String::new();
    let mut inside = false;
    for line in cfg.lines() {
        if line.starts_with("auth:") {
            inside = true;
        } else if inside && !line.starts_with(' ') && !line.trim().is_empty() {
            break;
        }
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    assert!(out.contains("enabled: false") && out.contains("mode: optional"), "the shipped auth block is off and optional:\n{out}");
    out
}

impl Issuer {
    async fn ledger(&self) -> TestServer {
        let auth = format!("auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n", self.url);
        TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(&auth))).await
    }
}

/// Every mutating REST route (method, path, handler): each is `REQUIRES_AUTH`.
const WRITES: &[(&str, &str, &str)] = &[
    ("POST", "/api/v1/benchmarks", "create_benchmark"),
    ("PATCH", "/api/v1/benchmarks/bm", "update_benchmark"),
    ("PATCH", "/api/v1/benchmarks/bm/status", "set_benchmark_status"),
    ("POST", "/api/v1/benchmarks/bm/versions", "create_benchmark_version"),
    ("POST", "/api/v1/benchmarks/bm/scorers", "register_scorer"),
    ("POST", "/api/v1/benchmarks/bm/challenges", "challenge_benchmark"),
    ("POST", "/api/v1/challenges/CH-1/answer", "answer_challenge"),
    ("POST", "/api/v1/challenges/CH-1/withdraw", "withdraw_challenge"),
    ("PUT", "/api/v1/benchmarks/bm/star", "star_benchmark"),
    ("PUT", "/api/v1/questions/Q1/star", "star_question"),
    ("PATCH", "/api/v1/benchmarks/bm/official-scorer", "set_official_scorer"),
    ("PATCH", "/api/v1/benchmarks/bm/delta-min", "set_delta_min"),
    ("PATCH", "/api/v1/benchmarks/bm/class", "set_measurement_class"),
    ("PATCH", "/api/v1/benchmarks/bm/inference-engine", "set_inference_engine"),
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
    ("POST", "/api/v1/gates", "record_gate"),
    ("POST", "/api/v1/runs", "record_run"),
    ("POST", "/api/v1/runs/submit", "submit_run"),
    ("POST", "/api/v1/runs/r1/certify", "certify_run"),
    ("POST", "/api/v1/runs/invalidate", "invalidate_runs"),
    ("POST", "/api/v1/runs/r1/rescore", "rescore_run"),
    ("POST", "/api/v1/runs/r1/outcomes", "append_run_outcomes"),
    ("POST", "/api/v1/runs/r1/progress", "report_run_progress"),
    ("PATCH", "/api/v1/runs/r1/complete", "complete_run"),
    ("PATCH", "/api/v1/runs/r1/status", "update_run_status"),
    ("PATCH", "/api/v1/runs/r1/evidence", "set_run_evidence"),
    ("PATCH", "/api/v1/runs/r1", "patch_run"),
    ("POST", "/api/v1/runs/attribute-theory", "set_run_theory"),
    ("POST", "/api/v1/questions", "create_research_question"),
    ("PATCH", "/api/v1/questions/Q1", "update_research_question"),
    ("DELETE", "/api/v1/questions/Q1", "delete_research_question"),
    ("PUT", "/api/v1/questions/Q1/links", "set_question_links"),
    ("PUT", "/api/v1/questions/Q1/config", "configure_question"),
    ("POST", "/api/v1/questions/Q1/reanalyses", "record_reanalysis"),
    ("POST", "/api/v1/questions/Q1/plan", "create_experiment_plan"),
    ("PATCH", "/api/v1/questions/Q1/plan/nodes/N1", "update_experiment_step"),
    ("POST", "/api/v1/questions/Q1/plan/nodes/N1/complete", "complete_experiment_step"),
    ("POST", "/api/v1/questions/Q1/plan/amend", "amend_experiment_plan"),
    ("POST", "/api/v1/questions/Q1/plan/decisions", "raise_plan_decision"),
    ("POST", "/api/v1/questions/Q1/plan/decisions/D1/answer", "answer_plan_decision"),
    ("POST", "/api/v1/questions/Q1/papers", "add_papers_to_dump"),
    ("POST", "/api/v1/theories", "create_theory"),
    ("POST", "/api/v1/theories/submit", "submit_theory"),
    ("PUT", "/api/v1/theories/TH-1/benchmarks", "set_theory_benchmarks"),
    ("POST", "/api/v1/theories/TH-1/logs", "attach_theory_log"),
    ("POST", "/api/v1/forgejo/push-token", "get_repo_push_token"),
    ("GET", "/api/v1/profile/pull-requests", "list_repo_pull_requests"),
    ("GET", "/api/v1/forgejo/pulls/theorycraft/Q1/1", "get_pull_request"),
    ("POST", "/api/v1/forgejo/pulls/theorycraft/Q1/1/merge", "merge_pull_request"),
    ("POST", "/api/v1/issues", "report_issue"),
    ("GET", "/api/v1/me/agent", "my_agent"),
    ("GET", "/api/v1/me/messages", "my_messages"),
    ("POST", "/api/v1/me/messages", "write_to_agent"),
];

/// The MCP tools among the writes (the rest are REST-only).
const WRITE_TOOLS: &[&str] = &[
    "create_benchmark", "update_benchmark", "create_benchmark_version", "register_scorer", "record_gate", "record_run", "report_run_progress", "certify_run", "invalidate_runs", "rescore_run", "append_run_outcomes", "complete_run", "set_run_theory",
    "create_research_question", "update_research_question", "delete_research_question", "record_reanalysis",
    "create_experiment_plan", "update_experiment_step", "complete_experiment_step", "amend_experiment_plan", "raise_plan_decision", "answer_plan_decision",
    "add_papers_to_dump",
    "submit_theory", "attach_theory_log",
    "get_repo_push_token", "list_repo_pull_requests", "get_pull_request", "merge_pull_request", "report_issue",
    "create_benchmark_build", "configure_benchmark_build", "set_build_activity", "submit_writeup",
    "record_build_evidence", "request_writeup_change", "accept_writeup", "waive_build_criterion",
    "submit_review", "hand_review_to_agent", "ask_build_question", "answer_build_question",
    "challenge_benchmark", "answer_challenge", "withdraw_challenge", "star",
    "read_my_inbox", "take_topic", "leave_topic", "reply_in_app",
];

/// A raw MCP tools/call POST (the testkit client panics on a 401).
async fn mcp_call(s: &TestServer, tool: &str, args: Value, token: Option<&str>) -> reqwest::Response {
    let mut req = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req.send().await.unwrap()
}

async fn rpc_result(r: reqwest::Response) -> Value {
    let text = r.text().await.unwrap();
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).last().unwrap_or(&text);
    serde_json::from_str::<Value>(data.trim()).unwrap()["result"].clone()
}

// ---- auth off: identical answers ----

/// Timestamps and per-request ids differ between two servers; everything else must not.
fn normalize(v: &mut Value) {
    for key in ["request_id", "log_id"] {
        if let Some(id) = v.get_mut(key).filter(|id| id.is_string()) {
            *id = json!(format!("<{key}>"));
        }
    }
    match v {
        Value::String(s) if s.len() >= 19 && s.as_bytes()[4] == b'-' && s.as_bytes()[10] == b'T' && s[..4].bytes().all(|b| b.is_ascii_digit()) => {
            *s = "<timestamp>".into();
        }
        Value::Array(a) => a.iter_mut().for_each(normalize),
        Value::Object(o) => o.values_mut().for_each(normalize),
        _ => {}
    }
}

/// One fixed script over REST and MCP: reads, writes, refusals, faults, discovery and the viewer. Each answer is
/// (label, status, body) with timestamps masked.
async fn script(s: &TestServer, headers: &[(&str, &str)]) -> Vec<(String, u16, String)> {
    let rest = s.rest();
    let base = s.mcp_url.trim_end_matches("/mcp").to_string();
    let bench = json!({"benchmark_id": "bm", "type": "spec_fidelity", "version": "v1", "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"});
    let steps: Vec<(&str, String, Option<Value>)> = vec![
        ("GET", "/api/v1/health".into(), None),
        ("GET", "/api/v1/whoami".into(), None),
        ("POST", "/api/v1/questions".into(), Some(json!({"question_id": "Q1", "title": "Fixture"}))),
        ("POST", "/api/v1/questions".into(), Some(json!({"question_id": "Q1", "title": "Again"}))),
        ("POST", "/api/v1/benchmarks".into(), Some(bench.clone())),
        ("POST", "/api/v1/benchmarks".into(), Some(json!({"benchmark_id": " ", "official_scorer": "overall_pass_rate"}))),
        ("PUT", "/api/v1/questions/Q1/links".into(), Some(json!({"benchmark_ids": ["bm"]}))),
        ("PUT", "/api/v1/questions/Q1/config".into(), Some(json!({"benchmark_id": "bm", "scorer_id": "overall_pass_rate", "baseline": {"arm": "CONTROL", "model": "gemini-x"}}))),
        ("POST", "/api/v1/runs".into(), Some(json!({"tags": {"question": "Q1"}, "run_id": "c1", "benchmark_id": "bm", "arm": "CONTROL", "model": "gemini-x", "status": "running", "outcomes": []}))),
        ("POST", "/api/v1/runs/c1/outcomes".into(), Some(json!({"outcomes": [{"item_id": "a", "status": "passed"}, {"item_id": "b", "status": "failed"}]}))),
        ("PATCH", "/api/v1/runs/c1/complete".into(), Some(json!({"status": "ok"}))),
        ("POST", "/api/v1/theories/submit".into(), Some(json!({"theory_id": "TH-1", "name": "A theory", "question_id": "Q1"}))),
        ("POST", "/api/v1/runs/submit".into(), Some(json!({"run_id": "t1", "benchmark_id": "bm", "theory_id": "TH-1", "model": "gemini-x",
            "outcomes": [{"item_id": "a", "status": "passed"}, {"item_id": "b", "status": "passed"}]}))),
        ("POST", "/api/v1/runs/t1/certify".into(), Some(json!({"note": "read the code"}))),
        ("POST", "/api/v1/runs/t1/certify".into(), Some(json!({}))),
        ("POST", "/api/v1/theories/TH-1/logs".into(), Some(json!({"kind": "decision", "body": "keep going"}))),
        ("GET", "/api/v1/runs/t1".into(), None),
        ("GET", "/api/v1/runs?benchmark_id=bm".into(), None),
        ("GET", "/api/v1/benchmarks".into(), None),
        ("GET", "/api/v1/questions".into(), None),
        ("GET", "/api/v1/theories".into(), None),
        ("GET", "/api/v1/questions/Q1/leaderboard?benchmark_id=bm".into(), None),
        ("GET", "/api/v1/leaderboard/top".into(), None),
        ("GET", "/api/v1/benchmarks/bm/controls".into(), None),
        ("PATCH", "/api/v1/benchmarks/bm/status".into(), Some(json!({"status": "quarantined", "reason": "flawed"}))),
        ("PATCH", "/api/v1/benchmarks/nope/status".into(), Some(json!({"status": "quarantined", "reason": "x"}))),
        ("POST", "/api/v1/runs".into(), Some(json!({"benchmark_id": "bm"}))),
        ("GET", "/api/v1/whoami".into(), None),
        ("GET", "/_emcp/handlers".into(), None),
        ("GET", META.into(), None),
    ];
    let mut out = Vec::new();
    for (m, p, body) in steps {
        let (st, mut b) = rest.call(m, &p, body.as_ref(), headers).await;
        normalize(&mut b);
        out.push((format!("{m} {p}"), st, b.to_string()));
    }
    // The static viewer: same bytes.
    let mut req = reqwest::Client::new().get(format!("{base}/"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let r = req.send().await.unwrap();
    out.push(("GET /".into(), r.status().as_u16(), r.text().await.unwrap()));
    // MCP: the tool list (names, descriptions, schemas) and a read, a write, a refusal.
    let m: McpClient = s.mcp_with_headers(headers).await;
    out.push(("tools/list".into(), 200, Value::Array(m.list_tools().await).to_string()));
    for (tool, args) in [
        ("whoami", json!({})),
        ("create_research_question", json!({"question_id": "Q2", "title": "Over MCP"})),
        ("update_benchmark", json!({"benchmark_id": "bm", "status": "quarantined", "reason": ""})),
        ("list_theories_without_evidence", json!({})),
    ] {
        let mut r = m.call(tool, args, Default::default()).await;
        normalize(&mut r);
        out.push((format!("mcp {tool}"), 200, r.to_string()));
    }
    out
}

const TOKEN_TOOLS: &[&str] = &["create_api_token", "list_api_tokens", "revoke_api_token"];

/// Drops the token tools from the handler list and tools/list answers, asserting `listed` of them were there.
fn without_token_tools(answers: &mut [(String, u16, String)], listed: usize) {
    for (label, _, body) in answers.iter_mut().filter(|(l, _, _)| l == "GET /_emcp/handlers" || l == "tools/list") {
        let mut v: Value = serde_json::from_str(body).unwrap();
        let list = v.as_array_mut().unwrap_or_else(|| panic!("{label} is a list: {body}"));
        let before = list.len();
        list.retain(|h| !TOKEN_TOOLS.contains(&h["name"].as_str().unwrap_or("")));
        assert_eq!(before - list.len(), listed, "{label}: the token tools listed");
        *body = v.to_string();
    }
}

/// The hard test: with auth off the ledger is single-user exactly as before. A server with no auth block, one with
/// the shipped (disabled) block, and that one again with a junk bearer token on every request answer the same script
/// with the same bytes (timestamps masked), never 401, and serve no protected-resource metadata.
#[tokio::test]
async fn auth_off_answers_are_identical_with_or_without_the_auth_block() {
    backend::select_testkit_backend();
    let plain = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(""))).await;
    let want = script(&plain, &[]).await;
    plain.stop().await;

    let shipped = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(&shipped_auth_block()))).await;
    let got = script(&shipped, &[]).await;
    shipped.stop().await;

    let junk = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(&shipped_auth_block()))).await;
    let with_token = script(&junk, &[("authorization", "Bearer not-a-token")]).await;
    junk.stop().await;

    // The shipped block turns on auth.api_tokens. With auth off that adds exactly the three token tools to the handler and
    // tool lists (they refuse without a user JWT); every other answer is byte-for-byte the same.
    let (mut want, mut got, mut with_token) = (want, got, with_token);
    without_token_tools(&mut want, 0);
    without_token_tools(&mut got, 3);
    without_token_tools(&mut with_token, 3);
    assert_eq!(want.len(), got.len());
    for ((a, b), c) in want.iter().zip(&got).zip(&with_token) {
        assert_eq!(a, b, "auth block (off) changed an answer");
        assert_eq!(a, c, "a bearer token changed an answer with auth off");
        assert_ne!(a.1, 401, "{a:?}");
    }
    let find = |label: &str| want.iter().find(|(l, _, _)| l == label).unwrap();
    assert_eq!(find(&format!("GET {META}")).1, 404);
    // whoami answers as the local user, who owns what it created.
    let who: Value = serde_json::from_str(&want.iter().rev().find(|(l, _, _)| l == "GET /api/v1/whoami").unwrap().2).unwrap();
    assert_eq!(who, json!({"identity": "local", "issuer": null, "authenticated": false, "multi_user": false, "session": null,
        "owns": {"questions": ["Q1"], "benchmarks": ["bm"]}}));
    assert_eq!(find("POST /api/v1/runs/t1/certify").1, 200);
}

// ---- auth on: protected writes, open reads ----

#[tokio::test]
async fn writes_need_a_token_on_rest_and_mcp_and_reads_stay_open() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let s = issuer.ledger().await;
    let http = reqwest::Client::new();
    let base = s.mcp_url.trim_end_matches("/mcp").to_string();

    // Protected-resource metadata names the issuer.
    let (st, meta) = s.rest().get(META, None).await;
    assert_eq!(st, 200);
    assert_eq!((meta["resource"].as_str(), meta["authorization_servers"].clone()), (Some(RESOURCE), json!([issuer.url])), "{meta}");

    // Every write without a token: 401, the challenge, and the handler named.
    for (m, p, name) in WRITES {
        let r = http.request(m.parse().unwrap(), format!("{base}{p}")).json(&json!({})).send().await.unwrap();
        assert_eq!(r.status(), 401, "{m} {p}");
        assert_eq!(r.headers()["www-authenticate"], CHALLENGE, "{m} {p}");
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["details"]["handler"], *name, "{m} {p}");
    }
    for tool in WRITE_TOOLS {
        let r = mcp_call(&s, tool, json!({}), None).await;
        assert_eq!(r.status(), 401, "{tool}");
        assert_eq!(r.headers()["www-authenticate"], CHALLENGE, "{tool}");
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["details"]["handler"], *tool);
    }
    // Exactly the writes are protected: every registered REST route answers an anonymous call with 401 if and only if
    // it is in WRITES (a read with made-up ids may 404 or 422, never 401), and every write is registered.
    let (_, handlers) = s.rest().get("/_emcp/handlers", None).await;
    let mut seen = Vec::new();
    for h in handlers.as_array().unwrap() {
        let (Some(name), Some(m), Some(p)) = (h["name"].as_str(), h["rest"]["method"].as_str(), h["rest"]["path"].as_str()) else { continue };
        let path = p.replace('{', "").replace('}', "");
        let mut req = http.request(m.parse().unwrap(), format!("{base}{path}"));
        if m != "GET" {
            req = req.json(&json!({}));
        }
        let st = req.send().await.unwrap().status().as_u16();
        let write = WRITES.iter().any(|w| w.2 == name);
        assert_eq!(st == 401, write, "{m} {p} ({name}) answered {st} without a token");
        if write {
            seen.push(name.to_string());
        }
    }
    assert_eq!(seen.len(), WRITES.len(), "every write is a registered route: {seen:?}");
    let mcp_tools: Vec<String> = s.mcp(None).await.list_tools().await.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    for (_, _, name) in WRITES {
        assert_eq!(mcp_tools.iter().any(|t| t == name), WRITE_TOOLS.contains(name), "{name}: WRITE_TOOLS lists every write that is an MCP tool");
    }

    // Reads, whoami, tools/list, SSE and the viewer need no token.
    for p in ["/api/v1/benchmarks", "/api/v1/questions", "/api/v1/theories", "/api/v1/leaderboard/top", "/api/v1/health", "/"] {
        assert_eq!(http.get(format!("{base}{p}")).send().await.unwrap().status(), 200, "{p}");
    }
    let sse = http.get(format!("{base}/api/v1/events")).send().await.unwrap();
    assert_eq!(sse.status(), 200);
    drop(sse);
    let tools = s.mcp(None).await.list_tools().await;
    assert!(tools.iter().any(|t| t["name"] == "whoami") && tools.iter().any(|t| t["name"] == "create_research_question"));
    let (st, anon) = s.rest().get("/api/v1/whoami", None).await;
    assert_eq!(st, 200);
    assert_eq!((anon["identity"].clone(), anon["multi_user"].clone(), anon["authenticated"].clone()), (Value::Null, json!(true), json!(false)), "{anon}");
    assert_eq!(anon["owns"], json!({"questions": [], "benchmarks": []}));
    let r = rpc_result(mcp_call(&s, "whoami", json!({}), None).await).await;
    assert_eq!(r["structuredContent"]["identity"], Value::Null, "{r}");

    // A bad token is 401 even on a read.
    let r = http.get(format!("{base}/api/v1/benchmarks")).bearer_auth("not-a-token").send().await.unwrap();
    assert_eq!(r.status(), 401);
    s.stop().await;
}

#[tokio::test]
async fn the_tokens_subject_is_the_caller_and_owner() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let s = issuer.ledger().await;
    let alice = issuer.token("alice");
    let bob = issuer.token("bob");
    let auth = |t: &str| format!("Bearer {t}");
    let rest: RestClient = s.rest();

    let (st, b) = rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q-A", "title": "Alice's"})), &[("authorization", &auth(&alice))]).await;
    assert_eq!(st, 201, "{b}");
    assert_eq!(b["owner"], "alice", "{b}");
    // Bob cannot claim it; he is signed in, so this is the ledger's refusal, not a 401.
    let (st, b) = rest.call("POST", "/api/v1/questions", Some(&json!({"question_id": "Q-A", "title": "Bob's"})), &[("authorization", &auth(&bob))]).await;
    assert_eq!((st, b["code"].as_str()), (200, Some("already_owned")), "{b}");

    let (st, who) = rest.call("GET", "/api/v1/whoami", None, &[("authorization", &auth(&alice))]).await;
    assert_eq!(st, 200);
    assert_eq!(who["identity"], "alice");
    assert_eq!(who["issuer"], issuer.url.as_str());
    assert_eq!((who["authenticated"].clone(), who["multi_user"].clone()), (json!(true), json!(true)));
    assert_eq!(who["owns"], json!({"questions": ["Q-A"], "benchmarks": []}));

    // The same over MCP: the write applies with the token and whoami names alice.
    let r = rpc_result(mcp_call(&s, "create_research_question", json!({"question_id": "Q-A2", "title": "Over MCP"}), Some(&alice)).await).await;
    assert_eq!(r["structuredContent"]["owner"], "alice", "{r}");
    let r = rpc_result(mcp_call(&s, "whoami", json!({}), Some(&alice)).await).await;
    assert_eq!(r["structuredContent"]["owns"]["questions"], json!(["Q-A", "Q-A2"]), "{r}");
    let r = rpc_result(mcp_call(&s, "whoami", json!({}), Some(&bob)).await).await;
    assert_eq!((r["structuredContent"]["identity"].as_str(), r["structuredContent"]["owns"]["questions"].clone()), (Some("bob"), json!([])), "{r}");
    s.stop().await;
}

#[tokio::test]
async fn gateway_auth_hop_mapping_revocation_and_runner_tokens() {
    backend::select_testkit_backend();
    let issuer = Issuer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let hop = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let hop_path = tmp.path().join("hop.token");
    std::fs::write(&hop_path, hop).unwrap();
    let rev_path = tmp.path().join("revocations.json");
    std::fs::write(&rev_path, r#"{"subjects":[],"session_ids":[]}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hop_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&rev_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let identity_issuer = "https://legacy-workos.example";
    let auth = format!(
        "auth:\n  enabled: true\n  mode: optional\n  protect: [mcp, rest]\n  issuer: {}\n  audience: [{RESOURCE}]\n  resource: {RESOURCE}\n  api_tokens: {{enabled: true}}\n  gateway:\n    enabled: true\n    hop_token_file: \"{}\"\n    subject_claim: workos_id\n    identity_issuer: \"{identity_issuer}\"\n    revocations_file: \"{}\"\n",
        issuer.url,
        hop_path.display(),
        rev_path.display()
    );
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(&auth))).await;
    let base = s.mcp_url.trim_end_matches("/mcp").to_string();
    let http = reqwest::Client::new();

    // Direct request without gateway hop header is refused 403.
    let no_hop = http.get(format!("{base}/api/v1/whoami")).send().await.unwrap();
    assert_eq!(no_hop.status(), 403);

    // Anonymous read with hop header succeeds (optional mode).
    let anon = http.get(format!("{base}/api/v1/whoami")).header("x-emcp-gateway-hop", hop).send().await.unwrap();
    assert_eq!(anon.status(), 200);
    let anon_body: Value = anon.json().await.unwrap();
    assert_eq!(anon_body["authenticated"], json!(false));

    // Bad bearer or wrong audience with hop header is 401.
    let bad = http.get(format!("{base}/api/v1/whoami")).header("x-emcp-gateway-hop", hop).bearer_auth("not-a-jwt").send().await.unwrap();
    assert_eq!(bad.status(), 401);
    let wrong_aud = issuer.token_with("kc-sub-1", json!({"workos_id": "user_duane", "aud": "https://other.example"}));
    let wa = http.get(format!("{base}/api/v1/whoami")).header("x-emcp-gateway-hop", hop).bearer_auth(&wrong_aud).send().await.unwrap();
    assert_eq!(wa.status(), 401);

    // Valid JWT maps subject_claim (workos_id) and identity_issuer, and owns created questions.
    let jwt = issuer.token_with("kc-sub-1", json!({"workos_id": "user_duane"}));
    let who = http.get(format!("{base}/api/v1/whoami")).header("x-emcp-gateway-hop", hop).bearer_auth(&jwt).send().await.unwrap();
    assert_eq!(who.status(), 200);
    let who_body: Value = who.json().await.unwrap();
    assert_eq!(who_body["authenticated"], json!(true));
    assert_eq!(who_body["identity"], "user_duane");
    assert_eq!(who_body["issuer"], identity_issuer);

    // Mint a runner token (emcp_pat_) via MCP through the gateway and verify it works with the hop header.
    let mint = http
        .post(&s.mcp_url)
        .header("x-emcp-gateway-hop", hop)
        .header("accept", "application/json, text/event-stream")
        .bearer_auth(&jwt)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"create_api_token","arguments":{"label":"stage-runner"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(mint.status(), 200);
    let mint_body: Value = mint.json().await.unwrap();
    let pat = mint_body["result"]["structuredContent"]["token"].as_str().expect("runner token");
    assert!(pat.starts_with("emcp_pat_"), "unexpected token prefix: {pat}");
    let pat_who = http.get(format!("{base}/api/v1/whoami")).header("x-emcp-gateway-hop", hop).bearer_auth(pat).send().await.unwrap();
    assert_eq!(pat_who.status(), 200);
    let pat_body: Value = pat_who.json().await.unwrap();
    assert_eq!(pat_body["identity"], "user_duane");

    // Subject revocation blocks both JWT and runner token on next request.
    std::fs::write(&rev_path, r#"{"subjects":["user_duane"],"session_ids":[]}"#).unwrap();
    let rev_jwt = http.get(format!("{base}/api/v1/whoami")).header("x-emcp-gateway-hop", hop).bearer_auth(&jwt).send().await.unwrap();
    assert_eq!(rev_jwt.status(), 401);
    let rev_pat = http.get(format!("{base}/api/v1/whoami")).header("x-emcp-gateway-hop", hop).bearer_auth(pat).send().await.unwrap();
    assert_eq!(rev_pat.status(), 401);
    s.stop().await;
}
