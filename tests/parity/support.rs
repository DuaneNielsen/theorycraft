//! Wire client, SSE reader, error assertions (the single place that knows the error body shape) and seeding.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use emcp_testkit::{McpClient, RestClient};
use serde_json::{json, Value};

/// Which server family answers: today's standalone server (`Legacy`: every refusal is HTTP 400 `{"error": msg}`)
/// or the framework-v2 port (`Framework`: semantic refusals are 200 `{ok:false, applied:false, code, reason, details}`,
/// protocol faults the `{error:{code,message,kind,details,request_id,trace_id}}` envelope). Decided once per process.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    Legacy,
    Framework,
}

static SHAPE: OnceLock<Shape> = OnceLock::new();

/// The error shape of the target under test (valid once `Env::start` has run).
pub fn shape() -> Shape {
    *SHAPE.get().expect("Env::start decides the error shape")
}

/// A server under test plus the emcp-testkit clients that drive it (by URL; the kit never starts the server).
pub struct Env {
    pub base: String,
    /// True when this test owns an empty database (in-process target). Exact id-allocation asserts need it.
    pub fresh: bool,
    rest: RestClient,
    mcp: McpClient,
    _tmp: Option<tempfile::TempDir>,
    _v2: Option<emcp_testkit::TestServer>,
    /// The in-process standalone server's ledger (None for the other targets).
    _db: Option<Arc<emcp_ledger::db::LedgerDb>>,
}

pub struct Resp {
    pub status: u16,
    pub body: Value,
}

impl Resp {
    /// Asserts the status and returns the body.
    #[track_caller]
    pub fn expect(self, status: u16) -> Value {
        assert_eq!(self.status, status, "unexpected status; body: {}", self.body);
        self.body
    }
    /// Asserts a 200 or 201 and returns the body (upserts answer either).
    #[track_caller]
    pub fn ok(self) -> Value {
        assert!(self.status == 200 || self.status == 201, "expected 200/201, got {}; body: {}", self.status, self.body);
        self.body
    }
}

fn wrap((status, body): (u16, Value)) -> Resp {
    Resp { status, body }
}

impl Env {
    /// Target selection: `PARITY_BASE_URL` drives an already running throwaway server (never a
    /// production ledger on the default port 4190; the error shape is detected from `/_emcp/health`); `PARITY_TARGET=v2` boots the
    /// framework-v2 port in-process (fresh data directory per test); unset boots today's server in-process on a
    /// free loopback port with a temp sqlite.
    pub async fn start() -> Env {
        if let Ok(u) = std::env::var("PARITY_BASE_URL") {
            let base = u.trim_end_matches('/').to_string();
            assert!(
                !base.contains(":4190"),
                "refusing to run the parity suite against the default ledger port (4190): {base}"
            );
            let rest = RestClient::for_url(&base);
            let framework = rest.get("/_emcp/health", None).await.0 == 200;
            let _ = SHAPE.set(if framework { Shape::Framework } else { Shape::Legacy });
            let mcp = McpClient::connect_url(&format!("{base}/mcp"), None).await;
            return Env { base, fresh: false, rest, mcp, _tmp: None, _v2: None, _db: None };
        }
        if std::env::var("PARITY_TARGET").as_deref() == Ok("v2") {
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let yaml = format!(
                "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
                root.join("scorers").display(),
                root.join("ui").display()
            );
            crate::backend::select_testkit_backend();
            let server = emcp_testkit::TestServer::start(emcp_ledger::v2::build_app(), emcp_testkit::TestConfig::default().yaml(&yaml)).await;
            let base = server.mcp_url.trim_end_matches("/mcp").to_string();
            let _ = SHAPE.set(Shape::Framework);
            let rest = RestClient::for_url(&base);
            let mcp = McpClient::connect_url(&server.mcp_url, None).await;
            return Env { base, fresh: true, rest, mcp, _tmp: None, _v2: Some(server), _db: None };
        }
        let _ = SHAPE.set(Shape::Legacy);
        use emcp_ledger::build_router_with_ui;
        use emcp_ledger::scorers::ScorerEngine;
        use emcp_ledger::service::LedgerService;
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(crate::backend::ledger(&tmp.path().join("parity.sqlite")));
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let scorers = Arc::new(ScorerEngine::new(&root.join("scorers")));
        let service = Arc::new(LedgerService::new(db.clone(), scorers));
        let router = build_router_with_ui(service, root.join("ui"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        let base = format!("http://{addr}");
        let rest = RestClient::for_url(&base);
        let mcp = McpClient::connect_url(&format!("{base}/mcp"), None).await;
        Env { base, fresh: true, rest, mcp, _tmp: Some(tmp), _v2: None, _db: Some(db) }
    }

    /// Run creation is server-stamped. Historical fixtures can backdate runs on an owned ledger, through the ledger's
    /// own database handle (either backend). None for a server driven by URL.
    pub fn fixture_db(&self) -> Option<emcp::db::Db> {
        if let Some(server) = &self._v2 {
            return Some(server.context().db("ledger").expect("the ledger database is open"));
        }
        Some(self._db.as_ref()?.db().clone())
    }

    pub async fn get(&self, path: &str) -> Resp {
        wrap(self.rest.call("GET", path, None, &[]).await)
    }
    pub async fn post(&self, path: &str, body: Value) -> Resp {
        wrap(self.rest.call("POST", path, Some(&body), &[]).await)
    }
    pub async fn patch(&self, path: &str, body: Value) -> Resp {
        wrap(self.rest.call("PATCH", path, Some(&body), &[]).await)
    }
    pub async fn put(&self, path: &str, body: Value) -> Resp {
        wrap(self.rest.call("PUT", path, Some(&body), &[]).await)
    }
    /// A JSON-RPC notification POSTed to /mcp: accepted with an empty 202 (the Streamable HTTP transport wants the
    /// Accept header a real MCP client sends).
    pub async fn post_mcp_notification(&self, body: Value) -> Resp {
        wrap(self.rest.call("POST", "/mcp", Some(&body), &[("accept", "application/json, text/event-stream"), ("mcp-protocol-version", "2025-11-25")]).await)
    }
    /// Raw body (invalid JSON etc.).
    pub async fn post_raw(&self, path: &str, body: &str) -> Resp {
        wrap(self.rest.post_raw(path, body.as_bytes().to_vec(), &[]).await)
    }

    // ---- MCP ----

    /// One JSON-RPC request; returns the whole response object (`result` or `error`).
    pub async fn rpc(&self, method: &str, params: Value) -> Value {
        let r = self.mcp.rpc(method, params).await;
        assert_eq!(r["jsonrpc"], "2.0", "{r}");
        r
    }
    pub async fn tool(&self, name: &str, args: Value) -> ToolResult {
        let r = self.rpc("tools/call", json!({"name": name, "arguments": args})).await;
        if shape() == Shape::Framework && r["error"]["code"] == json!(-32602) {
            // A tool the server does not have is a protocol fault: JSON-RPC invalid params, not a tool result.
            return ToolResult { is_error: true, text: r["error"]["message"].as_str().unwrap_or("").to_string(), structured: Value::Null };
        }
        let res = &r["result"];
        assert!(res.is_object(), "tools/call must answer with a result object: {r}");
        let is_error = res["isError"].as_bool().expect("isError is a boolean");
        let text = res["content"][0]["text"].as_str().expect("content[0].text").to_string();
        assert_eq!(res["content"][0]["type"], "text");
        ToolResult { is_error, text, structured: res.get("structuredContent").cloned().unwrap_or(Value::Null) }
    }
    /// Asserts a tool call succeeded, returns structuredContent.
    #[track_caller]
    pub fn unwrap_tool(r: ToolResult) -> Value {
        assert!(!r.is_error, "tool failed: {}", r.text);
        r.structured
    }
    pub async fn tool_ok(&self, name: &str, args: Value) -> Value {
        Env::unwrap_tool(self.tool(name, args).await)
    }
    /// The initialize result the kit saw when it connected.
    pub fn server_info(&self) -> &Value {
        &self.mcp.server_info
    }
}

pub struct ToolResult {
    pub is_error: bool,
    pub text: String,
    pub structured: Value,
}

// ---------------------------------------------------------------------------------------------
// Error assertions. The ONLY place that knows how an error is shaped on the wire.
//
// Legacy: REST answers {"error": "<message>"} with 400 for every refusal (404/409 for unknown/clashing ids); an MCP
// tool failure is {isError: true, content[0].text}.
// Framework (the port): a semantic refusal is a normal 200 result {ok:false, applied:false, code, reason, details}
// (MCP isError false, same body as structuredContent); a protocol fault (unknown id 404, id clash 409, input that
// does not match the schema 400, unknown tool) is the envelope {"error": {code, message, kind, details, request_id,
// trace_id}} (MCP isError true carrying the envelope as text). The tests keep asking "400" for a refusal; under the
// Framework shape that means "refused as data".
// ---------------------------------------------------------------------------------------------

/// The human message inside a REST error body (legacy string, or the framework envelope's message).
pub fn error_message(body: &Value) -> Option<&str> {
    match body.get("error")? {
        Value::String(s) => Some(s),
        e => e.get("message").and_then(|m| m.as_str()),
    }
}

fn is_upper_snake(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// A semantic refusal as data: 200 {ok:false, applied:false, code (UPPER_SNAKE), reason, details}.
#[track_caller]
pub fn assert_refusal_body(body: &Value) -> &str {
    assert_eq!(body["ok"], json!(false), "refusal must say ok:false: {body}");
    assert_eq!(body["applied"], json!(false), "refusal must say applied:false: {body}");
    assert!(body["code"].as_str().is_some_and(is_upper_snake), "refusal code must be UPPER_SNAKE: {body}");
    assert!(body["details"].is_object(), "refusal details must be an object: {body}");
    body["reason"].as_str().filter(|r| !r.is_empty()).unwrap_or_else(|| panic!("refusal must carry a reason: {body}"))
}

#[track_caller]
pub fn assert_error(r: &Resp, status: u16) {
    match shape() {
        Shape::Legacy => {
            assert_eq!(r.status, status, "status; body: {}", r.body);
            let m = error_message(&r.body);
            assert!(m.is_some_and(|m| !m.is_empty()), "error body must carry a message: {}", r.body);
        }
        // 400 is a refusal: refused as data. Anything else is a fault in the envelope.
        Shape::Framework if status == 400 => {
            assert_eq!(r.status, 200, "a refusal is a normal result; body: {}", r.body);
            assert_refusal_body(&r.body);
        }
        Shape::Framework => {
            assert_eq!(r.status, status, "status; body: {}", r.body);
            let e = &r.body["error"];
            assert!(e["code"].as_str().is_some_and(is_upper_snake), "envelope code must be UPPER_SNAKE: {}", r.body);
            assert!(e["message"].as_str().is_some_and(|m| !m.is_empty()), "envelope must carry a message: {}", r.body);
        }
    }
}

#[track_caller]
pub fn assert_error_contains(r: &Resp, status: u16, needle: &str) {
    assert_error(r, status);
    let m = match (shape(), status) {
        (Shape::Framework, 400) => assert_refusal_body(&r.body),
        _ => error_message(&r.body).unwrap(),
    };
    assert!(m.contains(needle), "error message {m:?} should contain {needle:?}");
}

/// Request rejected before reaching the handler (malformed JSON, missing field, bad query): the
/// framework layer answers 400 or 422 with a body whose shape is not part of the contract.
#[track_caller]
pub fn assert_rejected(r: &Resp) {
    assert!(r.status == 400 || r.status == 422, "expected 400/422, got {}; body: {}", r.status, r.body);
}

/// How the framework words a protocol fault the legacy server worded differently.
fn framework_needle(needle: &str) -> String {
    if let Some(rest) = needle.strip_prefix("unknown tool: ") {
        format!("unknown tool {rest}")
    } else if needle == "json error" {
        "input does not match".to_string()
    } else if let Some(f) = needle.strip_suffix(" is required") {
        format!("missing field `{f}`")
    } else {
        needle.to_string()
    }
}

/// An MCP tool failure. Legacy: isError true with the message as text. Framework: either a refusal (isError false,
/// structuredContent {ok:false, ..., reason}) or a fault (isError true, the envelope as text; an unknown tool is a
/// JSON-RPC invalid-params error, mapped by `Env::tool`).
#[track_caller]
pub fn assert_tool_error(r: &ToolResult, needle: &str) {
    match shape() {
        Shape::Legacy => {
            assert!(r.is_error, "expected a tool error, got success: {}", r.text);
            assert!(r.text.contains(needle), "tool error {:?} should contain {needle:?}", r.text);
        }
        Shape::Framework if r.is_error => {
            let n = framework_needle(needle);
            assert!(r.text.contains(&n) || r.text.contains(needle), "tool fault {:?} should contain {n:?}", r.text);
        }
        Shape::Framework => {
            let reason = assert_refusal_body(&r.structured);
            assert!(reason.contains(needle), "tool refusal {reason:?} should contain {needle:?}");
        }
    }
}

/// A JSON-RPC protocol error (unknown method / resource). The framework (rmcp) words the message with just the
/// subject (`no/such`), the legacy server as `method not found: no/such`.
#[track_caller]
pub fn assert_rpc_error(resp: &Value, code: i64, needle: &str) {
    // MCP names a missing resource -32002 (resource not found); the legacy server used -32602 (invalid params).
    let want = if shape() == Shape::Framework && needle.starts_with("unknown resource") { -32002 } else { code };
    assert_eq!(resp["error"]["code"], json!(want), "{resp}");
    let tail = needle.rsplit(": ").next().unwrap_or(needle);
    // rmcp words a missing resource "unknown resource <uri>" (the legacy server: "unknown resource uri: <uri>").
    let fw_resource = needle.strip_suffix(" uri").unwrap_or(needle);
    let ok = |m: &str| m.contains(needle) || (shape() == Shape::Framework && (m.contains(tail) || m.contains(fw_resource)));
    assert!(resp["error"]["message"].as_str().is_some_and(ok), "{resp}");
    assert!(resp.get("result").is_none(), "{resp}");
}

// ---------------------------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------------------------

pub struct SseEvent {
    pub event: String,
    pub data: Value,
}

pub struct Sse {
    resp: reqwest::Response,
    buf: String,
}

impl Sse {
    pub async fn open(env: &Env, query: &str) -> Sse {
        let r = reqwest::Client::new().get(format!("{}/api/v1/events{}", env.base, query)).send().await.expect("sse connect");
        assert_eq!(r.status().as_u16(), 200);
        let ct = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        assert!(ct.starts_with("text/event-stream"), "content-type {ct}");
        Sse { resp: r, buf: String::new() }
    }

    /// The next event frame, skipping comment-only (keep-alive) frames; None on timeout.
    pub async fn next(&mut self, timeout: Duration) -> Option<SseEvent> {
        let end = tokio::time::Instant::now() + timeout;
        loop {
            while let Some(pos) = self.buf.find("\n\n") {
                let frame: String = self.buf.drain(..pos + 2).collect();
                let (mut event, mut data) = (None, Vec::new());
                for line in frame.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        event = Some(v.trim().to_string());
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
                    }
                }
                if let Some(event) = event {
                    let data = serde_json::from_str(&data.join("\n")).unwrap_or(Value::Null);
                    return Some(SseEvent { event, data });
                }
            }
            let left = end.checked_duration_since(tokio::time::Instant::now())?;
            match tokio::time::timeout(left, self.resp.chunk()).await {
                Ok(Ok(Some(c))) => self.buf.push_str(&String::from_utf8_lossy(&c)),
                _ => return None,
            }
        }
    }

    /// Consumes events until one matches; panics on timeout. Other events (from parallel tests on a
    /// shared server) are skipped.
    pub async fn until(&mut self, what: &str, pred: impl Fn(&SseEvent) -> bool) -> SseEvent {
        let end = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let left = end.checked_duration_since(tokio::time::Instant::now()).unwrap_or_default();
            match self.next(left).await {
                Some(ev) if pred(&ev) => return ev,
                Some(_) => continue,
                None => panic!("timed out waiting for SSE event: {what}"),
            }
        }
    }

    /// True if no matching event arrives within `wait`.
    pub async fn silent_for(&mut self, wait: Duration, pred: impl Fn(&SseEvent) -> bool) -> bool {
        let end = tokio::time::Instant::now() + wait;
        loop {
            let Some(left) = end.checked_duration_since(tokio::time::Instant::now()) else { return true };
            match self.next(left).await {
                Some(ev) if pred(&ev) => return false,
                Some(_) => continue,
                None => return true,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Seeding. Every id is namespaced with a per-test token so a shared external server never collides.
// ---------------------------------------------------------------------------------------------

pub fn uniq(prefix: &str) -> String {
    format!("{prefix}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

/// A model string whose family (first dash-token) is "gemini" and whose controls are private to the test.
pub fn model_for(tok: &str) -> String {
    format!("gemini-{tok}")
}

pub fn outcome(item: &str, status: &str, err: Option<&str>) -> Value {
    json!({"item_id": item, "split": "eval", "category": "cat", "status": status, "duration_ms": 1.5, "error": err})
}

/// `total` items, the first `passed` of them passed.
pub fn pass_outcomes(passed: usize, total: usize) -> Value {
    Value::Array(
        (0..total)
            .map(|i| if i < passed { outcome(&format!("t{i}"), "passed", None) } else { outcome(&format!("t{i}"), "failed", Some("boom")) })
            .collect(),
    )
}

pub async fn mk_bench(env: &Env, id: &str, extra: Value) {
    let mut body = json!({"benchmark_id": id, "type": "spec_fidelity", "version": "v1",
        "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"});
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    env.post("/api/v1/benchmarks", body).await.expect(201);
    if shape() == Shape::Framework {
        let questions = env.get("/api/v1/questions").await.expect(200);
        if find(&questions["questions"], "question_id", "Q1").is_none() {
            env.post("/api/v1/questions", json!({"question_id":"Q1","title":"Parity fixture"})).await.expect(201);
        }
        // A theory competes on its question's benchmarks: link the fixture benchmark to Q1.
        let questions = env.get("/api/v1/questions").await.expect(200);
        let mut linked = find(&questions["questions"], "question_id", "Q1").map(|q| q["benchmark_ids"].clone()).unwrap_or(json!([]));
        linked.as_array_mut().expect("benchmark_ids").push(json!(id));
        env.put("/api/v1/questions/Q1/links", json!({"benchmark_ids": linked})).await.expect(200);
        env.post("/api/v1/gates", json!({"gate_id": format!("{id}-fixture-smoke"), "benchmark_id": id,
            "wave": "fixture", "kind": "smoke", "passed": true, "run_ids": [],
            "reason": "parity scoring fixture", "evidence_path": "tests/parity/support.rs"})).await.expect(201);
    }
}

pub async fn mk_theory(env: &Env, name: &str) -> String {
    let v = env.post("/api/v1/theories", json!({"owner_question_id":"Q1", "name": name})).await.ok();
    v["theory_id"].as_str().expect("theory_id").to_string()
}

/// Records a finished (ok) run scoring `passed`/`total` on overall_pass_rate.
pub async fn mk_run(env: &Env, run_id: &str, bench: &str, arm: &str, theory: Option<&str>, model: &str, passed: usize, total: usize) {
    env.post(
        "/api/v1/runs",
        json!({"tags":{"question":"Q1"}, "run_id": run_id, "benchmark_id": bench, "arm": arm, "theory_id": theory, "model": model,
            "wave": "fixture", "status": "ok", "tokens": 1000, "agent_time_s": 10.0, "outcomes": pass_outcomes(passed, total)}),
    )
    .await
    .expect(201);
}

/// A (benchmark, model) cell where the theory clearly beats CONTROL: 4 controls near 0.45, 4 treatments near 0.85.
/// Returns (control run ids, treatment run ids).
pub async fn seed_gain_cell(env: &Env, bench: &str, model: &str, theory: &str, tok: &str) -> (Vec<String>, Vec<String>) {
    let (mut c, mut t) = (Vec::new(), Vec::new());
    for (i, p) in [4usize, 5, 4, 5].iter().enumerate() {
        let id = format!("{tok}-c{i}");
        mk_run(env, &id, bench, "CONTROL", None, model, *p, 10).await;
        c.push(id);
    }
    for (i, p) in [8usize, 9, 8, 9].iter().enumerate() {
        let id = format!("{tok}-t{i}");
        mk_run(env, &id, bench, theory, Some(theory), model, *p, 10).await;
        t.push(id);
    }
    (c, t)
}

pub fn find<'a>(arr: &'a Value, key: &str, val: &str) -> Option<&'a Value> {
    arr.as_array()?.iter().find(|x| x[key] == val)
}
