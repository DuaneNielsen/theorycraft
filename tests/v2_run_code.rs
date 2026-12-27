//! Every signed-in run cites its code, over the wire (docs/submitting-runs.md): record_run and submit_run, on REST and
//! MCP alike, for a signed-in user (JWT) and a runner token (which acts as its minter), refuse a run without code_ref, a
//! commit that is not there and a repo on an unknown host, each with details.how_to; app.run_code_hosts: [github] is
//! the GitHub-only switch; auth off nothing is required. The code hosts are a loopback mock (support/code_mock.rs) and
//! the issuer the framework's mock. emcp-testkit needs one process per test:
//! `cargo nextest run --test v2_run_code` (and `--profile pg`).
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

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The ledger with its code check on the mock; auth on (the issuer) or off; `run_hosts` is app.run_code_hosts.
async fn ledger(code: &CodeMock, issuer: Option<&Issuer>, run_hosts: Option<&str>) -> TestServer {
    let auth = match issuer {
        Some(i) => format!(
            "auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}, api_tokens: {{enabled: true}}}}\n",
            i.url
        ),
        None => String::new(),
    };
    let hosts = run_hosts.map(|h| format!(", run_code_hosts: {h}")).unwrap_or_default();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", {}{hosts}}}\n{auth}",
        root().join("scorers").display(),
        root().join("ui").display(),
        code.app_yaml(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

/// A raw MCP tools/call POST with a bearer (a JWT or a runner token): (HTTP status, the tool result's structuredContent).
async fn mcp_call(s: &TestServer, tool: &str, args: Value, bearer: Option<&str>) -> (u16, Value) {
    let mut rq = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(t) = bearer {
        rq = rq.bearer_auth(t);
    }
    let r = rq
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": tool, "arguments": args}}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).last().unwrap_or(&text);
    let body: Value = serde_json::from_str(data.trim()).unwrap_or(Value::Null);
    assert_ne!(body["result"]["isError"], json!(true), "{tool}: {body}");
    (status, body["result"]["structuredContent"].clone())
}

/// Alice (a JWT) owns question Q1, benchmark bm (code alice/bench-bm on GitHub) and theory TH-1, and mints a runner
/// token. Returns (alice's JWT, the token).
async fn world(s: &TestServer, issuer: &Issuer) -> (String, String) {
    let jwt = issuer.token("alice");
    let h = [("authorization", format!("Bearer {jwt}"))];
    let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let rest = s.rest();
    for (m, p, b) in [
        ("POST", "/api/v1/questions", json!({"question_id": "Q1", "title": "Fixture"})),
        ("POST", "/api/v1/benchmarks", json!({"benchmark_id": "bm", "type": "spec_fidelity", "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
            "github_repo": "alice/bench-bm"})),
        ("PUT", "/api/v1/questions/Q1/links", json!({"benchmark_ids": ["bm"]})),
        ("POST", "/api/v1/theories/submit", json!({"theory_id": "TH-1", "name": "A theory", "question_id": "Q1"})),
    ] {
        let (st, out) = rest.call(m, p, Some(&b), &h).await;
        assert!((st == 200 || st == 201) && out["ok"] != json!(false), "{p}: {st} {out}");
    }
    let m = s.mcp_with_headers(&h).await;
    let minted = m.call("create_api_token", json!({"label": "research runners testhost"}), Default::default()).await;
    let token = minted["structuredContent"]["token"].as_str().unwrap_or_else(|| panic!("{minted}")).to_string();
    (jwt, token)
}

fn record(id: &str, code_ref: Option<Value>) -> Value {
    let mut b = json!({"run_id": id, "benchmark_id": "bm", "arm": "TH-1", "theory_id": "TH-1", "model": "gemini-x",
        "status": "running", "tags": {"question": "Q1"}, "outcomes": []});
    if let Some(c) = code_ref {
        b["code_ref"] = c;
    }
    b
}

fn submit(id: &str, code_ref: Value) -> Value {
    json!({"run_id": id, "benchmark_id": "bm", "theory_id": "TH-1", "model": "gemini-x", "code_ref": code_ref,
        "outcomes": [{"item_id": "a", "split": "visible", "status": "passed"}]})
}

/// One write on both surfaces with the same bearer: the REST answer (status, body) and the MCP tool result, which must
/// be the same object (REST 200 for a refusal). `tool` is empty for the submit route, which has none.
async fn both(s: &TestServer, route: &str, tool: &str, body: Value, bearer: &str) -> (u16, Value) {
    let (st, rest) = rest_only(s, route, body.clone(), bearer).await;
    if tool.is_empty() {
        return (st, rest);
    }
    let (mst, mcp) = mcp_call(s, tool, body, Some(bearer)).await;
    assert_eq!(mst, 200, "{tool}: {mcp}");
    if rest["ok"] == json!(false) {
        assert_eq!(rest, mcp, "{tool}: REST and MCP refuse alike");
    }
    (st, rest)
}

async fn rest_only(s: &TestServer, route: &str, body: Value, bearer: &str) -> (u16, Value) {
    let auth = format!("Bearer {bearer}");
    let (st, rest) = s.rest().call("POST", route, Some(&body), &[("authorization", auth.as_str())]).await;
    if rest["ok"] == json!(false) {
        assert_eq!(st, 200, "a refusal is a 200: {rest}");
    }
    (st, rest)
}

fn assert_refused(r: &Value, want: &str) {
    assert_eq!((r["ok"].as_bool(), r["code"].as_str()), (Some(false), Some(want)), "{r}");
    let h = &r["details"]["how_to"];
    let msg = h["message"].as_str().unwrap_or_else(|| panic!("no how_to: {r}"));
    assert!(msg.contains("code_ref {\"repo\": \"<owner>/<repo>\", \"commit\": \"<sha>\", \"path\": \"theories/TH-1\"}") && msg.contains("get_skill(\"submitting-runs\")")
        && msg.contains("docs/submitting-runs.md"), "{msg}");
    assert_eq!((h["skill"].as_str(), h["docs"].as_str()), (Some("submitting-runs"), Some("docs/submitting-runs.md")), "{r}");
    assert_eq!((h["example"]["code_ref"]["repo"].as_str(), h["example"]["code_ref"]["path"].as_str()), (Some("<owner>/<repo>"), Some("theories/TH-1")), "{r}");
}

#[tokio::test]
async fn record_run_and_submit_run_refuse_runs_without_real_code_on_rest_and_mcp_for_a_jwt_and_a_runner_token() {
    backend::select_testkit_backend();
    let (issuer, code) = (Issuer::start().await, CodeMock::start().await);
    let s = ledger(&code, Some(&issuer), None).await;
    let (jwt, token) = world(&s, &issuer).await;
    for (who, bearer) in [("jwt", jwt.as_str()), ("token", token.as_str())] {
        // no code_ref (record_run: the runner path; submit_run's code_ref is required too)
        let (_, r) = both(&s, "/api/v1/runs", "record_run", record(&format!("{who}-none"), None), bearer).await;
        assert_refused(&r, "FIELD_REQUIRED");
        assert_eq!(r["details"]["field"], "code_ref", "{r}");
        let mut sub = submit(&format!("{who}-none-s"), Value::Null);
        sub.as_object_mut().unwrap().remove("code_ref");
        let (_, r) = rest_only(&s, "/api/v1/runs/submit", sub, bearer).await;
        assert_refused(&r, "FIELD_REQUIRED");
        // a commit that is not there
        for (route, tool, body) in [
            ("/api/v1/runs", "record_run", record(&format!("{who}-bad"), Some(json!({"repo": "kim/th-1", "commit": "deadbee"})))),
            ("/api/v1/runs/submit", "", submit(&format!("{who}-bad-s"), json!({"repo": "kim/th-1", "commit": "deadbee"}))),
        ] {
            let (_, r) = both(&s, route, tool, body, bearer).await;
            assert_refused(&r, "code_not_found");
        }
        // a host that is neither GitHub nor configured
        for (route, tool, body) in [
            ("/api/v1/runs", "record_run", record(&format!("{who}-far"), Some(json!({"repo": "https://codeberg.org/kim/th-1", "commit": SHA})))),
            ("/api/v1/runs/submit", "", submit(&format!("{who}-far-s"), json!({"repo": "git@elsewhere:kim/th-1", "commit": SHA}))),
        ] {
            let (_, r) = both(&s, route, tool, body, bearer).await;
            assert_refused(&r, "code_host_unsupported");
            assert_eq!(r["details"]["supported"].as_array().map(Vec::len), Some(2), "GitHub and the mock GitLab: {r}");
        }
    }
    // nothing refused was recorded
    let (_, runs) = s.rest().call("GET", "/api/v1/runs?benchmark_id=bm&limit=500", None, &[]).await;
    assert_eq!(runs["total"], 0, "{runs}");

    // with its code: applied on both surfaces, the run lists its code and submitter (the token's is its minter)
    let auth = format!("Bearer {token}");
    let h = [("authorization", auth.as_str())];
    let (st, r) = s.rest().call("POST", "/api/v1/runs", Some(&record("tok-ok", Some(json!({"repo": "kim/th-1", "commit": SHA})))), &h).await;
    assert_eq!(st, 201, "{r}");
    assert_eq!(r["code_ref"]["url"], format!("https://github.com/kim/th-1/tree/{SHA}"), "{r}");
    let (_, r) = mcp_call(&s, "record_run", record("tok-ok-mcp", Some(json!({"repo": "https://gitlab.example/kim/th-1", "commit": "abc1234"}))), Some(&token)).await;
    assert_eq!(r["run_id"], "tok-ok-mcp", "{r}");
    let (_, r) = mcp_call(&s, "record_run", submit("jwt-ok-s", json!({"repo": "kim/th-1", "commit": SHA})), Some(&jwt)).await;
    assert_eq!(r["run_id"], "jwt-ok-s", "{r}");
    let (_, run) = s.rest().call("GET", "/api/v1/runs/tok-ok", None, &[]).await;
    assert_eq!((run["submitted_by"].as_str(), run["code_ref"]["commit"].as_str()), (Some("alice"), Some(SHA)), "{run}");
    assert!(code.asked().iter().any(|p| p == &format!("/repos/kim/th-1/commits/{SHA}")), "{:?}", code.asked());
    assert!(code.asked().iter().any(|p| p == "/api/v4/projects/kim%2Fth-1/repository/commits/abc1234"), "{:?}", code.asked());
    s.stop().await;
}

/// Code anywhere (docs/submitting-runs.md): a run whose code is a folder in a monorepo cites the path, which is checked
/// at that commit on its host (GitHub's contents API, a GitLab's repository tree) and returned on every read, REST and
/// MCP alike, with a link to that folder at that commit; a path the repo lacks is refused (code_not_found,
/// details.path) on both surfaces. A benchmark and a scorer cite their code the same way.
#[tokio::test]
async fn code_in_a_monorepo_cites_its_path_which_is_checked_stored_and_returned() {
    backend::select_testkit_backend();
    let (issuer, code) = (Issuer::start().await, CodeMock::start().await);
    let s = ledger(&code, Some(&issuer), None).await;
    let (jwt, token) = world(&s, &issuer).await;
    let mono = json!({"repo": "DuaneNielsen/theorycraft-experiments", "commit": SHA, "path": "theories/TH-1"});
    let auth = format!("Bearer {token}");
    let h = [("authorization", auth.as_str())];
    let (st, r) = s.rest().call("POST", "/api/v1/runs", Some(&record("mono", Some(mono.clone()))), &h).await;
    assert_eq!(st, 201, "{r}");
    let want = json!({"repo": "DuaneNielsen/theorycraft-experiments", "commit": SHA, "path": "theories/TH-1",
        "url": format!("https://github.com/DuaneNielsen/theorycraft-experiments/tree/{SHA}/theories/TH-1")});
    assert_eq!(r["code_ref"], want, "{r}");
    assert!(code.asked().iter().any(|p| p == &format!("/repos/DuaneNielsen/theorycraft-experiments/contents/theories/TH-1?ref={SHA}")), "{:?}", code.asked());
    let (_, run) = s.rest().call("GET", "/api/v1/runs/mono", None, &[]).await;
    assert_eq!(run["code_ref"], want, "REST read: {run}");
    let (_, run) = mcp_call(&s, "get_run", json!({"run_id": "mono"}), Some(&jwt)).await;
    assert_eq!(run["code_ref"], want, "MCP read: {run}");
    let (_, page) = s.rest().call("GET", "/api/v1/runs?benchmark_id=bm&fields=run_id,code_ref", None, &[]).await;
    assert_eq!(page["runs"][0]["code_ref"], want, "list_runs: {page}");
    // on the GitLab, a folder is asked of the repository tree
    let (_, r) = mcp_call(&s, "record_run", submit("mono-lab", json!({"repo": "https://gitlab.example/kim/lab", "commit": "abc1234", "path": "theories/TH-1"})), Some(&jwt)).await;
    assert_eq!(r["ok"], true, "{r}");
    assert!(code.asked().iter().any(|p| p == "/api/v4/projects/kim%2Flab/repository/tree?path=theories%2FTH-1&ref=abc1234&per_page=1"), "{:?}", code.asked());
    // a path the repo lacks at that commit is refused alike on both surfaces, nothing recorded
    for (route, tool, body) in [
        ("/api/v1/runs", "record_run", record("mono-bad", Some(json!({"repo": "kim/lab", "commit": SHA, "path": "theories/nope"})))),
        ("/api/v1/runs/submit", "", submit("mono-bad-s", json!({"repo": "https://gitlab.example/kim/lab", "commit": "abc1234", "path": "nope.py"}))),
    ] {
        let (_, r) = both(&s, route, tool, body, &token).await;
        assert_refused(&r, "code_not_found");
        assert!(r["details"]["path"].is_string(), "{r}");
    }
    // a benchmark and a scorer cite their code the same way, and a read of the benchmark returns both
    let ah = format!("Bearer {jwt}");
    let ah = [("authorization", ah.as_str())];
    let (st, r) = s.rest().call("POST", "/api/v1/benchmarks", Some(&json!({"benchmark_id": "bm2", "type": "spec_fidelity",
        "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher",
        "official_scorer_unit": "bits", "code_ref": {"repo": "DuaneNielsen/theorycraft-experiments", "commit": SHA, "path": "benchmarks/bm2"}})), &ah).await;
    assert!((st == 200 || st == 201) && r["ok"] == json!(true), "{st} {r}");
    let (st, r) = s.rest().call("POST", "/api/v1/benchmarks/bm2/scorers", Some(&json!({"scorer_id": "hidden_s_test", "unit": "fraction",
        "code_ref": {"repo": "DuaneNielsen/theorycraft-experiments", "commit": SHA, "path": "scorers/hidden_s_test.mjs"}})), &ah).await;
    assert!((st == 200 || st == 201) && r["code_ref"]["path"] == json!("scorers/hidden_s_test.mjs"), "{st} {r}");
    let (_, b) = mcp_call(&s, "get_benchmark", json!({"benchmark_id": "bm2"}), Some(&jwt)).await;
    assert_eq!(b["code_ref"]["url"], format!("https://github.com/DuaneNielsen/theorycraft-experiments/tree/{SHA}/benchmarks/bm2"), "{b}");
    let sc = b["scorers"].as_array().unwrap().iter().find(|x| x["scorer_id"] == "hidden_s_test").cloned().unwrap_or_default();
    assert_eq!(sc["code_ref"]["path"], "scorers/hidden_s_test.mjs", "{b}");
    // a benchmark that named only its repo (github_repo) reads back with no commit and no path
    let (_, b) = s.rest().call("GET", "/api/v1/benchmarks/bm", None, &[]).await;
    assert_eq!(b["code_ref"], json!({"repo": "alice/bench-bm", "commit": null, "path": null, "url": "https://github.com/alice/bench-bm"}), "{b}");
    s.stop().await;
}

#[tokio::test]
async fn run_code_hosts_github_switches_runs_to_github_only() {
    backend::select_testkit_backend();
    let (issuer, code) = (Issuer::start().await, CodeMock::start().await);
    let s = ledger(&code, Some(&issuer), Some("[github]")).await;
    let (_, token) = world(&s, &issuer).await;
    let lab = json!({"repo": "https://gitlab.example/kim/th-1", "commit": "abc1234"});
    for (route, tool, body) in [
        ("/api/v1/runs", "record_run", record("lab", Some(lab.clone()))),
        ("/api/v1/runs/submit", "", submit("lab-s", lab.clone())),
    ] {
        let (_, r) = both(&s, route, tool, body, &token).await;
        assert_refused(&r, "code_host_not_allowed");
        assert_eq!(r["details"]["allowed"], json!(["GitHub"]), "{r}");
    }
    let (_, r) = mcp_call(&s, "record_run", record("gh", Some(json!({"repo": "kim/th-1", "commit": SHA}))), Some(&token)).await;
    assert_eq!(r["run_id"], "gh", "{r}");
    s.stop().await;
}

#[tokio::test]
async fn with_auth_off_record_run_needs_no_code() {
    backend::select_testkit_backend();
    let code = CodeMock::start().await;
    let s = ledger(&code, None, Some("[github]")).await;
    let rest = s.rest();
    let (st, b) = rest.post("/api/v1/benchmarks", &json!({"benchmark_id": "bm", "type": "spec_fidelity", "measurement_class": "binary_battery",
        "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher"}), None).await;
    assert!(st == 200 || st == 201, "{b}");
    let (st, b) = rest.post("/api/v1/questions", &json!({"question_id": "Q1", "title": "Fixture", "benchmark_ids": ["bm"]}), None).await;
    assert!(st == 200 || st == 201, "{b}");
    let mut body = record("off", None);
    body["arm"] = json!("CONTROL");
    body.as_object_mut().unwrap().remove("theory_id");
    let (st, r) = rest.post("/api/v1/runs", &body, None).await;
    assert_eq!(st, 201, "{r}");
    assert!(r.get("code_ref").is_none(), "{r}");
    body["run_id"] = json!("off-mcp");
    let (_, r) = mcp_call(&s, "record_run", body, None).await;
    assert_eq!(r["run_id"], "off-mcp", "{r}");
    assert!(code.asked().is_empty(), "nothing checked: {:?}", code.asked());
    s.stop().await;
}

#[tokio::test]
async fn the_submitting_runs_skill_is_served() {
    backend::select_testkit_backend();
    let code = CodeMock::start().await;
    let s = ledger(&code, None, None).await;
    let (_, r) = mcp_call(&s, "get_skill", json!({"name": "submitting-runs"}), None).await;
    assert_eq!(r["uri"], "skill://submitting-runs/SKILL.md", "{r}");
    let body = r["body"].as_str().unwrap();
    for needle in ["Your code can be anywhere", "<owner>/theorycraft-experiments", "theories/<id>", "a repo of its own", "Push first, then cite",
        "full 40-character sha", "code_host_unsupported", "code_host_not_allowed", "code_not_found", "FIELD_REQUIRED", "details.how_to"] {
        assert!(body.contains(needle), "skill lacks {needle}");
    }
    let tools = s.mcp(None).await.list_tools().await;
    let rr = tools.iter().find(|t| t["name"] == "record_run").unwrap();
    assert!(rr["description"].as_str().unwrap().contains("code_ref {repo, commit, path?} is the exact code the run ran"), "{rr}");
    s.stop().await;
}
