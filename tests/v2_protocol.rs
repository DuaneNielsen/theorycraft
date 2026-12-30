//! The server's framework behaviour (src/v2): the event stream's ids, replay and gap marker, draining, the REST routes
//! in the handler registry, the static PWA, and opening an existing ledger file. The wire suite (tests/wire) covers the
//! ledger's REST, MCP and SSE contract.
//!
//! emcp-testkit needs one process per test, so run this file with nextest: `cargo nextest run --test v2_protocol`.
use std::path::{Path, PathBuf};
use std::time::Duration;

use emcp_testkit::{RestClient, SseClient, TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/legacy.rs"]
mod legacy;
use legacy::seed_legacy_ledger;

const WAIT: Duration = Duration::from_secs(5);

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn yaml(extra_app: &str, extra: &str) -> String {
    format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"{extra_app}}}\n{extra}",
        root().join("scorers").display(),
        root().join("ui").display()
    )
}

/// A fresh ledger on the suite's backend (SQLite, or PostgreSQL under the nextest pg profile).
async fn start(extra_app: &str, extra: &str) -> (TestServer, String) {
    backend::select_testkit_backend();
    start_file(extra_app, extra).await
}

/// SQLite only: serves the existing ledger file named by `db_file` in `extra_app` (these tests upgrade a pre-journal file).
async fn start_file(extra_app: &str, extra: &str) -> (TestServer, String) {
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml(extra_app, extra))).await;
    let base = s.mcp_url.trim_end_matches("/mcp").to_string();
    (s, base)
}

async fn mk_bench(rest: &RestClient, id: &str) {
    let body = json!({"benchmark_id": id, "type": "spec_fidelity", "version": "v1", "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"});
    assert_eq!(rest.post("/api/v1/benchmarks", &body, None).await.0, 201);
}

async fn start_run(rest: &RestClient, bench: &str, run: &str) {
    let body = json!({"tags":{"question":"Q1"}, "run_id": run, "benchmark_id": bench, "arm": "CONTROL", "model": "gemini-x", "status": "running", "outcomes": []});
    assert_eq!(rest.post("/api/v1/runs", &body, None).await.0, 201);
}

#[tokio::test]
async fn events_carry_ids_and_last_event_id_replays_the_rest_in_order() {
    let (s, base) = start("", "").await;
    let rest = s.rest();
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id":"Q1","title":"Fixture"}), None).await.0, 201);
    mk_bench(&rest, "bm-replay").await;
    let url = format!("{base}/api/v1/events");
    let mut live = SseClient::connect(&url, None).await;

    start_run(&rest, "bm-replay", "r1").await;
    assert_eq!(rest.post("/api/v1/runs/r1/outcomes", &json!({"outcomes": [{"item_id": "a", "status": "passed"}]}), None).await.0, 200);
    assert_eq!(rest.call("PATCH", "/api/v1/runs/r1/complete", Some(&json!({"status": "ok"})), &[]).await.0, 200);

    let mut seen = Vec::new();
    for want in ["run.started", "run.outcomes", "run.completed"] {
        let ev = live.next(WAIT).await.unwrap_or_else(|| panic!("timed out waiting for {want}"));
        assert_eq!(ev.event, want);
        let id: u64 = ev.id.clone().expect("every ledger event carries an id").parse().expect("numeric id");
        let data: Value = serde_json::from_str(&ev.data).unwrap();
        assert_eq!(data["run_id"], "r1");
        seen.push((id, ev));
    }
    assert!(seen[0].0 < seen[1].0 && seen[1].0 < seen[2].0, "ids increase");

    // A viewer that dropped after the first event resumes with Last-Event-ID and gets exactly the rest, same ids.
    let mut resumed = SseClient::connect(&url, Some(&seen[0].0.to_string())).await;
    for (id, ev) in &seen[1..] {
        let got = resumed.next(WAIT).await.expect("replayed event");
        assert_eq!((got.id.as_deref(), got.event.as_str(), got.data.as_str()), (Some(id.to_string().as_str()), ev.event.as_str(), ev.data.as_str()));
    }
    assert!(resumed.next(Duration::from_millis(400)).await.is_none(), "nothing before or after the replayed events");

    // The benchmark filter applies to a replay too.
    mk_bench(&rest, "bm-other").await;
    start_run(&rest, "bm-other", "r2").await;
    let mut filtered = SseClient::connect(&format!("{url}?benchmark_id=bm-other"), Some("0")).await;
    let ev = filtered.next(WAIT).await.expect("replay for the filtered benchmark");
    assert_eq!(serde_json::from_str::<Value>(&ev.data).unwrap()["benchmark_id"], "bm-other");
    assert!(filtered.next(Duration::from_millis(400)).await.is_none());
    s.stop().await;
}

#[tokio::test]
async fn a_replay_older_than_retention_starts_with_emcp_gap() {
    let (s, base) = start("", "event_stream: {retention: {max_events: 64}}\n").await;
    let rest = s.rest();
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id":"Q1","title":"Fixture"}), None).await.0, 201);
    mk_bench(&rest, "bm-gap").await;
    // The framework trims every 64th append: after 130 events with a 64-event retention, seq 1..=64 are gone.
    // The ledger publishes its events after the response (a forwarder task), so wait on a live stream until the last
    // run's event is in the log before replaying: connecting straight after the last POST raced the forwarder under
    // load (the trim at seq 128 had not happened yet and the replay started at seq 2).
    let mut live = SseClient::connect(&format!("{base}/api/v1/events?benchmark_id=bm-gap"), None).await;
    for i in 0..130 {
        start_run(&rest, "bm-gap", &format!("g{i}")).await;
    }
    loop {
        let ev = live.next(WAIT).await.expect("the runs' events reach the stream");
        if serde_json::from_str::<Value>(&ev.data).unwrap()["run_id"] == "g129" {
            break;
        }
    }
    let mut c = SseClient::connect(&format!("{base}/api/v1/events"), Some("1")).await;
    let gap = c.next(WAIT).await.expect("first frame");
    assert_eq!(gap.event, "emcp.gap");
    let d: Value = serde_json::from_str(&gap.data).unwrap();
    assert_eq!(d["after"], 1);
    let oldest = d["oldest_retained"].as_u64().unwrap();
    assert_eq!(oldest, 65, "{d}");
    let next = c.next(WAIT).await.expect("then the retained events");
    assert_eq!(next.event, "run.started");
    assert_eq!(next.id.as_deref(), Some(oldest.to_string().as_str()));
    s.stop().await;
}

#[tokio::test]
async fn open_streams_end_with_emcp_draining_on_shutdown() {
    let (s, base) = start("", "").await;
    let mut c = SseClient::connect(&format!("{base}/api/v1/events"), None).await;
    let stopper = tokio::spawn(async move { s.stop().await });
    let ev = c.next(WAIT).await.expect("a draining frame");
    assert_eq!(ev.event, "emcp.draining");
    assert!(c.next(WAIT).await.is_none(), "the stream ends after emcp.draining");
    stopper.await.unwrap();
}

#[tokio::test]
async fn legacy_paths_and_verbs_are_the_registered_routes() {
    let (s, _) = start("", "").await;
    let (st, list) = s.rest().get("/_emcp/handlers", None).await;
    assert_eq!(st, 200);
    let routes: Vec<(String, String)> = list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| Some((h["rest"]["method"].as_str()?.to_string(), h["rest"]["path"].as_str()?.to_string())))
        .collect();
    for (m, p) in [
        ("GET", "/api/v1/health"),
        ("GET", "/api/v1/health/status-guard"),
        ("GET", "/api/v1/benchmarks"),
        ("PATCH", "/api/v1/benchmarks/{benchmark_id}/status"),
        ("PATCH", "/api/v1/runs/{run_id}/complete"),
        ("GET", "/api/v1/runs/{run_id}/outcomes"),
        ("POST", "/api/v1/runs/{run_id}/outcomes"),
        ("PUT", "/api/v1/theories/{theory_id}/benchmarks"),
        ("GET", "/api/v1/theories/{theory_id}/rule-advice"),
        ("POST", "/api/v1/forgejo/push-token"),
        ("GET", "/api/v1/profile/pull-requests"),
        ("GET", "/api/v1/forgejo/pulls/{owner}/{repo}/{number}"),
        ("POST", "/api/v1/forgejo/pulls/{owner}/{repo}/{number}/merge"),
        ("GET", "/api/v1/issues"),
        ("POST", "/api/v1/issues"),
        ("GET", "/api/v1/questions/{question_id}/reanalyses"),
        ("POST", "/api/v1/questions/{question_id}/reanalyses"),
        ("PATCH", "/api/v1/runs/{run_id}"),
        ("POST", "/api/v1/runs/attribute-theory"),
    ] {
        assert!(routes.contains(&(m.to_string(), p.to_string())), "{m} {p} not registered: {routes:?}");
    }
    // MCP: exactly the ledger's 77 tools (named in tests/wire/mcp.rs; retired set_theory_benchmarks is REST-only), no framework webhook tools.
    let tools = s.mcp(None).await.list_tools().await;
    assert_eq!(tools.len(), 77, "{:?}", tools.iter().map(|t| t["name"].as_str()).collect::<Vec<_>>());
    assert!(!tools.iter().any(|t| t["name"] == "set_theory_benchmarks"));
    s.stop().await;
}

#[tokio::test]
async fn refusals_are_200_results_with_codes_and_faults_are_envelopes() {
    let (s, _) = start("", "").await;
    let rest = s.rest();
    // refusal on a create route: 200 (not 201), with the code table's shape
    let (st, b) = rest.post("/api/v1/benchmarks", &json!({"benchmark_id": " ", "official_scorer": "overall_pass_rate"}), None).await;
    assert_eq!(st, 200, "{b}");
    assert_eq!(b, json!({"ok": false, "applied": false, "code": "FIELD_REQUIRED", "reason": "benchmark_id is required", "details": {"field": "benchmark_id"}}));
    // refusal over MCP is a normal result too
    let r = s.mcp(None).await.call("create_benchmark", json!({"benchmark_id": " ", "official_scorer": "overall_pass_rate"}), Default::default()).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["code"], "FIELD_REQUIRED");
    // faults: 404 and 409 envelopes, and a body that does not match the input schema
    let (st, b) = rest.call("PATCH", "/api/v1/benchmarks/nope/status", Some(&json!({"status": "quarantined", "reason": "x"})), &[]).await;
    assert_eq!((st, b["error"]["code"].as_str()), (404, Some("NOT_FOUND")), "{b}");
    mk_bench(&rest, "bm-clash").await;
    let (st, b) = rest.post("/api/v1/theories", &json!({"theory_id": "TH-7", "name": "a", "owner_question_id":"Q1"}), None).await;
    assert_eq!(st, 201, "{b}");
    let (st, b) = rest.post("/api/v1/theories", &json!({"theory_id": "TH-7", "name": "b"}), None).await;
    assert_eq!((st, b["error"]["code"].as_str()), (409, Some("CONFLICT")), "{b}");
    let (st, b) = rest.post("/api/v1/runs", &json!({"arm": "CONTROL"}), None).await;
    assert_eq!((st, b["error"]["code"].as_str()), (422, Some("INVALID_INPUT")), "{b}");
    s.stop().await;
}

/// multi-user step D: the ownership tools are MCP tools as well as REST routes, and a question is configured over both. Auth is
/// off here, so the owner guards pass; a benchmark the question does not link is still refused (unknown_benchmark).
#[tokio::test]
async fn ownership_tools_answer_over_rest_and_mcp() {
    let (s, _) = start("", "").await;
    let rest = s.rest();
    let names: Vec<String> = s.mcp(None).await.list_tools().await.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    for t in ["create_research_question", "create_benchmark", "update_research_question"] {
        assert!(names.iter().any(|n| n == t), "{t} is not an MCP tool: {names:?}");
    }
    mk_bench(&rest, "bm-own").await;
    let (st, b) = rest.post("/api/v1/questions", &json!({"question_id": "Q-OWN", "title": "owned", "benchmark_ids": ["bm-own"]}), None).await;
    assert_eq!(st, 201, "{b}");
    let (st, b) = rest.call("PUT", "/api/v1/questions/Q-OWN/config", Some(&json!({"benchmark_id": "bm-own", "scorer_id": "overall_pass_rate",
        "baseline": {"arm": "CONTROL", "model": "gemini-x"}})), &[]).await;
    assert_eq!((st, b["ok"].as_bool(), b["scoring"]["bm-own"].as_str()), (200, Some(true), Some("overall_pass_rate")), "{b}");
    let r = s.mcp(None).await.call("update_research_question", json!({"question_id": "Q-OWN", "scoring": {"elsewhere": "overall_pass_rate"}}), Default::default()).await;
    assert_eq!((r["isError"].as_bool(), r["structuredContent"]["code"].as_str()), (Some(false), Some("unknown_benchmark")), "{r}");
    let r = s.mcp(None).await.call("update_research_question", json!({"question_id": "Q-OWN", "scoring": {"bm-own": "oracle_pass_rate"}}), Default::default()).await;
    assert_eq!(r["structuredContent"]["code"], "scorer_not_registered", "{r}");
    s.stop().await;
}

/// multi-user step E: the submission tools are MCP tools as well as REST routes. Auth is off here: no code_ref is required, GitHub
/// is never called, the local user certifies, and ids are still never overwritten (already_exists, already_certified).
#[tokio::test]
async fn submission_tools_answer_over_rest_and_mcp() {
    let (s, _) = start("", "").await;
    let rest = s.rest();
    let names: Vec<String> = s.mcp(None).await.list_tools().await.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    for t in ["submit_theory", "record_run", "certify_run"] {
        assert!(names.iter().any(|n| n == t), "{t} is not an MCP tool: {names:?}");
    }
    mk_bench(&rest, "bm-sub").await;
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q-SUB", "title": "sub", "benchmark_ids": ["bm-sub"]}), None).await.0, 201);
    let (st, b) = rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-SUB", "name": "submitted", "question_id": "Q-SUB"}), None).await;
    assert_eq!((st, b["ok"].as_bool(), b["owner_question_id"].as_str()), (201, Some(true), Some("Q-SUB")), "{b}");
    let (st, b) = rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-SUB", "name": "again", "question_id": "Q-SUB"}), None).await;
    assert_eq!((st, b["code"].as_str()), (200, Some("already_exists")), "{b}");
    let run = json!({"run_id": "sub-1", "benchmark_id": "bm-sub", "theory_id": "TH-SUB", "outcomes": [{"item_id": "a", "status": "passed"}]});
    let (st, b) = rest.post("/api/v1/runs/submit", &run, None).await;
    assert_eq!((st, b["certification"].as_str(), b["tags"]["question"].as_str()), (201, Some("uncertified"), Some("Q-SUB")), "{b}");
    let (st, b) = rest.post("/api/v1/runs/submit", &run, None).await;
    assert_eq!((st, b["code"].as_str()), (200, Some("already_exists")), "{b}");
    let r = s.mcp(None).await.call("record_run", json!({"run_id": "sub-ctrl", "benchmark_id": "bm-sub", "question": "Q-SUB"}), Default::default()).await;
    assert_eq!((r["isError"].as_bool(), r["structuredContent"]["control"].as_bool()), (Some(false), Some(true)), "{r}");
    let (st, b) = rest.post("/api/v1/runs/sub-1/certify", &json!({"note": "reran it"}), None).await;
    assert_eq!((st, b["certified_by"].as_str(), b["note"].as_str()), (200, Some("local"), Some("reran it")), "{b}");
    let r = s.mcp(None).await.call("certify_run", json!({"run_id": "sub-1"}), Default::default()).await;
    assert_eq!(r["structuredContent"]["code"], "already_certified", "{r}");
    let (st, b) = rest.post("/api/v1/runs/nope/certify", &json!({}), None).await;
    assert_eq!((st, b["error"]["code"].as_str()), (404, Some("NOT_FOUND")), "{b}");
    s.stop().await;
}

/// multi-user step F: the leaderboard (REST) and the one-benchmark controls summary (REST and MCP); certified_only narrows
/// both. Auth is off here, so runs recorded by the runner are uncertified until the local user certifies them, and
/// GET /api/v1/controls keeps its per-model shape.
#[tokio::test]
async fn certified_leaderboards_and_controls_answer_over_rest_and_mcp() {
    let (s, _) = start("", "").await;
    let rest = s.rest();
    mk_bench(&rest, "bm-cert").await;
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q-CERT", "title": "cert", "benchmark_ids": ["bm-cert"]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-CERT", "name": "cert", "question_id": "Q-CERT"}), None).await.0, 201);
    let outcomes = |pass: bool| json!([{"item_id": "a", "status": "passed"}, {"item_id": "b", "status": if pass { "passed" } else { "failed" }}]);
    for (id, control, pass) in [("c1", true, false), ("c2", true, true), ("c3", true, false), ("t1", false, true), ("t2", false, true)] {
        let mut run = json!({"run_id": id, "benchmark_id": "bm-cert", "model": "gemini-x", "outcomes": outcomes(pass)});
        if control { run["control"] = json!(true) } else { run["theory_id"] = json!("TH-CERT") }
        assert_eq!(rest.post("/api/v1/runs/submit", &run, None).await.0, 201);
    }
    let cfg = json!({"benchmark_id": "bm-cert", "scorer_id": "overall_pass_rate", "baseline": {"arm": "CONTROL", "model": "gemini-x"}});
    assert_eq!(rest.call("PUT", "/api/v1/questions/Q-CERT/config", Some(&cfg), &[]).await.0, 200);
    assert_eq!(rest.post("/api/v1/runs/c1/certify", &json!({}), None).await.0, 200);
    assert_eq!(rest.post("/api/v1/runs/t1/certify", &json!({}), None).await.0, 200);

    let (st, lb) = rest.get("/api/v1/questions/Q-CERT/leaderboard?benchmark_id=bm-cert", None).await;
    assert_eq!((st, lb["control_n"].as_u64(), lb["uncertified_controls"].clone()), (200, Some(3), json!(["c2", "c3"])), "{lb}");
    assert_eq!((lb["rankings"][0]["n_treatment"].as_u64(), lb["rankings"][0]["certified_runs"].as_u64()), (Some(2), Some(1)), "{lb}");
    let (st, lb) = rest.get("/api/v1/questions/Q-CERT/leaderboard?benchmark_id=bm-cert&certified_only=true", None).await;
    assert_eq!((st, lb["certified_only"].as_bool(), lb["control_n"].as_u64()), (200, Some(true), Some(1)), "{lb}");
    assert_eq!(lb["rankings"][0]["n_treatment"], 1, "{lb}");
    // The viewer ranks through POST /benchmarks/:id/score: certified_only narrows it and uncertified controls are named.
    let (st, sc) = rest.post("/api/v1/benchmarks/bm-cert/score", &json!({"scorer_id": "overall_pass_rate", "model": "gemini-x"}), None).await;
    assert_eq!((st, sc["control_n"].as_u64(), sc["uncertified_controls"].clone()), (200, Some(3), json!(["c2", "c3"])), "{sc}");
    assert_eq!(sc["rankings"][0]["certified_runs"], 1, "{sc}");
    let (st, sc) = rest.post("/api/v1/benchmarks/bm-cert/score", &json!({"scorer_id": "overall_pass_rate", "model": "gemini-x", "certified_only": true}), None).await;
    assert_eq!((st, sc["control_n"].as_u64(), sc.get("uncertified_controls").is_none()), (200, Some(1), true), "{sc}");
    // get_research_question counts the same certified runs.
    let r = s.mcp(None).await.call("get_research_question", json!({"question_id": "Q-CERT", "certified_only": true}), Default::default()).await;
    let q = &r["structuredContent"];
    assert_eq!((q["certified_only"].as_bool(), q["baselines"][0]["control_n"].as_u64()), (Some(true), Some(1)), "{r}");
    assert_eq!(q["theories"][0]["benchmarks"][0]["n_treatment"], 1, "{r}");
    let (st, b) = rest.get("/api/v1/questions/Q-CERT/leaderboard?benchmark_id=elsewhere", None).await;
    assert_eq!((st, b["error"]["code"].as_str()), (404, Some("NOT_FOUND")), "{b}");

    let (st, c) = rest.get("/api/v1/benchmarks/bm-cert/controls?scorer_id=overall_pass_rate&certified_only=true", None).await;
    assert_eq!((st, c["models"][0]["model"].as_str(), c["models"][0]["n_ok"].as_u64()), (200, Some("gemini-x"), Some(1)), "{c}");
    let (_, c) = rest.get("/api/v1/benchmarks/bm-cert/controls?scorer_id=overall_pass_rate", None).await;
    assert_eq!(c["models"][0]["n_ok"], 3, "{c}");
    let r = s.mcp(None).await.call("get_benchmark", json!({"benchmark_id": "bm-cert"}), Default::default()).await;
    assert_eq!(r["structuredContent"]["baseline"][0]["n_ok"], 3, "{r}");
    let (st, old) = rest.get("/api/v1/controls?model=gemini-x&benchmark_id=bm-cert", None).await;
    assert_eq!((st, old["model"].as_str(), old["controls"][0]["n_ok"].as_u64()), (200, Some("gemini-x"), Some(3)), "{old}");
    let (_, top) = rest.get("/api/v1/leaderboard/top?model=gemini-x&only_significant=false&certified_only=true", None).await;
    assert_eq!(top["certified_only"], true, "{top}");
    s.stop().await;
}

#[tokio::test]
async fn the_pwa_is_served_with_the_legacy_content_types() {
    let (s, base) = start("", "").await;
    let http = reqwest::Client::new();
    for (path, ct) in [
        ("/", "text/html; charset=utf-8"),
        ("/app.js", "application/javascript; charset=utf-8"),
        ("/styles.css", "text/css; charset=utf-8"),
        ("/manifest.webmanifest", "application/manifest+json; charset=utf-8"),
        ("/sw.js", "application/javascript; charset=utf-8"),
        ("/icon.svg", "image/svg+xml"),
        ("/icon-192.png", "image/png"),
        ("/icon-512.png", "image/png"),
    ] {
        let r = http.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 200, "{path}");
        assert_eq!(r.headers()["content-type"], ct, "{path}");
        assert_eq!(r.headers()["cache-control"], "no-cache", "{path}");
    }
    s.stop().await;
}

#[tokio::test]
async fn an_existing_ledger_file_is_served_as_is_and_ids_continue() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("live.sqlite");
    seed_legacy_ledger(&file).await;
    rusqlite::Connection::open(&file).unwrap()
        .execute("UPDATE theories SET status = 'rejected' WHERE theory_id = 'TH-001'", []).unwrap();
    let (s, _) = start_file(&format!(", db_file: \"{}\"", file.display()), "").await;
    let rest = s.rest();
    let (st, guard) = rest.get("/api/v1/health/status-guard", None).await;
    assert_eq!(st, 200);
    assert_eq!(guard["unbacked"][0]["theory_id"], "TH-001");
    assert_eq!(guard["unbacked"][0]["current_status"], "rejected");
    let (st, runs) = rest.get("/api/v1/runs?benchmark_id=bm-live", None).await;
    assert_eq!(st, 200);
    assert_eq!(runs["runs"].as_array().unwrap().len(), 2, "{runs}");
    let (st, out) = rest.get("/api/v1/runs/live-0/outcomes", None).await;
    assert_eq!((st, out["total_matching"].clone()), (200, json!(2)), "{out}");
    // the theory id sequence continues from the legacy file's counter
    let (st, t) = rest.post("/api/v1/theories", &json!({"name": "second","owner_question_id":"Q1"}), None).await;
    assert_eq!((st, t["theory_id"].as_str()), (201, Some("TH-002")), "{t}");
    s.stop().await;
    // and the file is still a plain ledger the library opens (expand-only, nothing imported or rewritten)
    let db = emcp_ledger::db::LedgerDb::open(&file).unwrap();
    assert_eq!(db.get_theory("TH-001").unwrap().unwrap().status, "rejected");
}

#[tokio::test]
async fn owner_backfill_uses_unique_links_and_q2_ruling_once() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("owners.sqlite");
    seed_legacy_ledger(&file).await;
    {
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch("ALTER TABLE theories DROP COLUMN owner_question_id;
            INSERT INTO theories (theory_id,name,created_at) VALUES
                ('TH-002','ambiguous',''),('TH-003','orphan',''),('TH-065','MapCoder','');
            INSERT INTO question_theories VALUES ('Q1','TH-001'),('Q1','TH-002'),('Q2','TH-002'),
                ('Q2','TH-065'),('Q3','TH-065');").unwrap();
    }
    let cfg = format!(", db_file: \"{}\"", file.display());
    for open in 0..2 {
        let (s, _) = start_file(&cfg, "").await;
        let rest = s.rest();
        let (_, list) = rest.get("/api/v1/theories", None).await;
        let owners: Vec<_> = list["theories"].as_array().unwrap().iter()
            .map(|t| (t["theory_id"].as_str().unwrap(), t["owner_question_id"].as_str())).collect();
        assert_eq!(owners, [("TH-001",Some("Q1")),("TH-002",None),("TH-003",None),("TH-065",Some("Q2"))]);
        let (_, report) = rest.get("/api/v1/health/status-guard", None).await;
        assert_eq!(report["unassigned"], json!(["TH-002","TH-003"]));
        let (status, updated) = rest.post("/api/v1/theories", &json!({"theory_id":"TH-003","name":"orphan"}), None).await;
        assert_eq!(status, 201);
        assert!(updated["owner_question_id"].is_null());
        s.stop().await;
        if open == 0 {
            rusqlite::Connection::open(&file).unwrap().execute(
                "INSERT INTO question_theories VALUES ('Q3','TH-003')", []).unwrap();
        }
    }
}

#[tokio::test]
async fn a_run_needs_a_question_and_a_run_of_a_theory_takes_the_theorys() {
    let (server, _) = start("", "").await;
    let rest = server.rest();
    mk_bench(&rest, "strict").await;
    let (status, r) = rest.post("/api/v1/runs", &json!({"benchmark_id": "strict"}), None).await;
    assert_eq!((status, r["code"].as_str(), r["details"]["field"].as_str()), (200, Some("question_required"), Some("tags.question")), "{r}");
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q-STRICT", "title": "strict", "benchmark_ids": ["strict"]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-STRICT", "name": "t", "question_id": "Q-STRICT"}), None).await.0, 201);
    let (status, r) = rest.post("/api/v1/runs", &json!({"run_id": "strict-1", "benchmark_id": "strict", "theory_id": "TH-STRICT"}), None).await;
    assert_eq!(status, 201, "{r}");
    let (_, r) = rest.get("/api/v1/runs/strict-1", None).await;
    assert_eq!(r["tags"]["question"], "Q-STRICT", "{r}");
    server.stop().await;
}

#[tokio::test]
async fn rollout_configuration_allows_missing_questions_but_checks_supplied_values() {
    let (server, _) = start(", require_run_question: false", "").await;
    let rest = server.rest();
    mk_bench(&rest, "rollout").await;
    let mut body = json!({"benchmark_id":"rollout","arm":"CONTROL"});
    assert_eq!(rest.post("/api/v1/runs", &body, None).await.0, 201);
    for bad in [json!("Q1"), json!(null), json!(1)] {
        body["tags"] = json!({"question":bad});
        let (status, result) = rest.post("/api/v1/runs", &body, None).await;
        assert_eq!(status, 200);
        assert_eq!(result["code"], "unknown_question");
    }
    server.stop().await;
}

#[tokio::test]
async fn benchmark_class_route_refuses_a_misfit_with_a_stable_code() {
    let (s, _) = start("", "").await;
    let rest = s.rest();
    mk_bench(&rest, "bm-class").await;
    // overall_pass_rate is no binary_battery scorer: a semantic refusal, HTTP 200, with actionable allowed + hint
    let (st, r) = rest.call("PATCH", "/api/v1/benchmarks/bm-class/class", Some(&json!({"measurement_class": "binary_battery"})), &[]).await;
    assert_eq!((st, r["code"].as_str(), r["applied"].clone()), (200, Some("class_scorer_mismatch"), json!(false)), "{r}");
    assert_eq!(r["reason"], "overall_pass_rate cannot be the official scorer of a binary_battery benchmark", "{r}");
    assert_eq!(r["details"]["measurement_class"], "binary_battery", "{r}");
    assert_eq!(r["details"]["official_scorer"], "overall_pass_rate", "{r}");
    assert_eq!(r["details"]["allowed"], json!(["jeffreys_net_bits"]), "{r}");
    assert!(r["details"]["hint"].as_str().unwrap_or("").contains("jeffreys_net_bits"), "{r}");
    // POST /api/v1/benchmarks with invalid (measurement_class, official_scorer) also returns the actionable hint on first refusal
    let (st, r) = rest.post("/api/v1/benchmarks", &json!({
        "benchmark_id": "bm-bad-pair",
        "type": "eval",
        "measurement_class": "binary_battery",
        "official_scorer": "overall_pass_rate"
    }), None).await;
    assert_eq!((st, r["code"].as_str(), r["applied"].clone()), (200, Some("class_scorer_mismatch"), json!(false)), "{r}");
    assert_eq!(r["details"]["allowed"], json!(["jeffreys_net_bits"]), "{r}");
    assert!(r["details"]["hint"].as_str().unwrap_or("").contains("jeffreys_net_bits"), "{r}");
    let (_, r) = rest.call("PATCH", "/api/v1/benchmarks/bm-class/class", Some(&json!({"measurement_class": "nope"})), &[]).await;
    assert_eq!(r["code"], "class_invalid", "{r}");
    assert!(r["details"]["allowed_classes"]["binary_battery"].is_array(), "{r}");
    let (st, _) = rest.call("PATCH", "/api/v1/benchmarks/missing/class", Some(&json!({"measurement_class": "continuous"})), &[]).await;
    assert_eq!(st, 404);
    let (_, list) = rest.get("/api/v1/benchmarks", None).await;
    assert_eq!(list["benchmarks"][0]["measurement_class"], serde_json::Value::Null);
    // Every (measurement_class, official_scorer) pair in MEASUREMENT_CLASSES is accepted by POST /api/v1/benchmarks.
    for (idx, (class, allowed)) in emcp_ledger::service::MEASUREMENT_CLASSES.iter().enumerate() {
        for (j, scorer) in allowed.iter().enumerate() {
            let (st, r) = rest.post("/api/v1/benchmarks", &json!({
                "benchmark_id": format!("bm-valid-{idx}-{j}"),
                "type": "eval",
                "measurement_class": class,
                "official_scorer": scorer
            }), None).await;
            assert_eq!(st, 201, "expected ({class}, {scorer}) to be accepted: {r}");
        }
    }
    s.stop().await;
}

/// Multi-user storage (multi-user step B): opening a ledger through the framework runs the `multi_user_owners` backfill once, as
/// `app.legacy_owner`, else as `auth.default_user`; with auth off a log with no author is still by "analyst".
#[tokio::test]
async fn legacy_rows_are_owned_by_the_configured_legacy_owner_once() {
    let dir = tempfile::tempdir().unwrap();
    let owned = |file: &Path| -> Vec<(String, Option<String>, Option<String>)> {
        let c = rusqlite::Connection::open(file).unwrap();
        let mut st = c.prepare("SELECT 'benchmark:' || benchmark_id, owner, NULL FROM benchmarks
            UNION ALL SELECT 'theory:' || theory_id, submitted_by, NULL FROM theories
            UNION ALL SELECT 'run:' || run_id, submitted_by, certified_by FROM runs ORDER BY 1").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap()
    };
    let s = |v: &str| Some(v.to_string());

    let file = dir.path().join("configured.sqlite");
    seed_legacy_ledger(&file).await;
    rusqlite::Connection::open(&file).unwrap().execute("UPDATE runs SET status = 'invalid' WHERE run_id = 'live-1'", []).unwrap();
    let (srv, _) = start_file(&format!(", db_file: \"{}\", legacy_owner: \"user_duane\"", file.display()), "").await;
    let rest = srv.rest();
    let (st, log) = rest.post("/api/v1/theories/TH-001/logs", &json!({"body": "note"}), None).await;
    assert_eq!((st, log["author"].as_str()), (201, Some("analyst")), "{log}");
    srv.stop().await;
    let want = vec![
        ("benchmark:bm-live".to_string(), s("user_duane"), None),
        ("run:live-0".to_string(), s("user_duane"), s("user_duane")),
        ("run:live-1".to_string(), s("user_duane"), None),
        ("theory:TH-001".to_string(), s("user_duane"), None),
    ];
    assert_eq!(owned(&file), want);
    // once: a restart under another owner leaves the rows alone
    let (srv, _) = start_file(&format!(", db_file: \"{}\", legacy_owner: \"someone_else\"", file.display()), "").await;
    srv.stop().await;
    assert_eq!(owned(&file), want);

    let file = dir.path().join("default-user.sqlite");
    seed_legacy_ledger(&file).await;
    let (srv, _) = start_file(&format!(", db_file: \"{}\"", file.display()), "auth: {default_user: local-duane}").await;
    srv.stop().await;
    assert_eq!(owned(&file)[0], ("benchmark:bm-live".to_string(), s("local-duane"), None));
}

/// The answer a running server gives `method path`: the status, and true when it is the framework's unmatched-route
/// 404 ("no such route"). The SSE stream is only opened, never read.
async fn probe(base: &str, method: &str, path: &str) -> (u16, bool) {
    let http = reqwest::Client::new();
    let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut req = http.request(m, format!("{base}{path}"));
    if method != "GET" && method != "DELETE" {
        req = req.header("content-type", "application/json").body("{}");
    }
    let r = req.send().await.unwrap();
    let st = r.status().as_u16();
    // a stream has no end to read to
    if ["/api/v1/events", "/api/v1/me/events"].contains(&path) {
        return (st, false);
    }
    let body = r.text().await.unwrap_or_default();
    (st, st == 404 && body.contains("no such route"))
}

/// A concrete path for a route pattern: each {param} becomes "probe-param".
fn concrete(pattern: &str) -> String {
    pattern.split('/').map(|s| match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        Some(p) => format!("probe-{p}"),
        None => s.to_string(),
    }).collect::<Vec<_>>().join("/")
}

/// every route a shipped skill names resolves on the real router (no "no such route", no 405), with the
/// method the skill gives (a route named without a method: the method the route index gives it). Every route in the
/// route index resolves too, so the index cannot list a path the router does not serve.
#[tokio::test]
async fn every_route_a_skill_names_resolves_on_the_router() {
    let (s, base) = start("", "").await;
    let (st, doc) = s.rest().get("/api/v1/openapi", None).await;
    assert_eq!(st, 200, "{doc}");
    assert_eq!(doc["openapi"], "3.1.0");
    let paths = doc["paths"].as_object().expect("paths").clone();
    // The index is the router's: the ones that were missing, the hand-mounted SSE route, and the MCP tool of each.
    for (p, m, tool) in [
        ("/api/v1/controls", "get", None),
        ("/api/v1/health/status-guard", "get", Some("list_theories_without_evidence")),
        ("/api/v1/benchmarks/{benchmark_id}", "get", Some("get_benchmark")),
        ("/api/v1/whoami", "get", Some("whoami")),
        ("/api/v1/openapi", "get", Some("openapi")),
        ("/api/v1/events", "get", None),
    ] {
        let op = &paths[p][m];
        assert!(op.is_object(), "{m} {p} missing from the route index");
        assert_eq!(op.get("x-mcp-tool").and_then(Value::as_str), tool, "{m} {p}");
    }
    assert!(paths["/api/v1/benchmarks"]["post"]["security"].is_array(), "a write is marked as needing a token");

    let mut probes: Vec<(String, String, String)> = Vec::new();
    for name in emcp_ledger::skills::SKILL_NAMES {
        let (_, body) = emcp_ledger::skills::get_skill_body(name).unwrap();
        for (method, path) in emcp_ledger::skills::skill_routes(body) {
            let (pattern, ops) = paths
                .iter()
                .find(|(pat, ops)| emcp_ledger::v2::routes::route_matches(pat, &path)
                    && method.as_ref().is_none_or(|m| ops.get(m.to_ascii_lowercase()).is_some()))
                .unwrap_or_else(|| panic!("skill {name}: {method:?} {path} is not in the route index"));
            let m = method.unwrap_or_else(|| ops.as_object().unwrap().keys().next().unwrap().to_ascii_uppercase());
            probes.push((format!("skill {name}"), m, concrete(pattern)));
        }
    }
    assert!(probes.len() >= 30, "found only {} skill routes", probes.len());
    for (pattern, ops) in &paths {
        for m in ops.as_object().unwrap().keys() {
            probes.push(("route index".into(), m.to_ascii_uppercase(), concrete(pattern)));
        }
    }
    for (from, m, p) in &probes {
        let (st, unmatched) = probe(&base, m, p).await;
        assert!(!unmatched && st != 405, "{from}: {m} {p} does not resolve ({st})");
    }
    // The old paths really are unmatched, so the probe can tell.
    for p in ["/controls?benchmark_id=x", "/health/status-guard"] {
        assert_eq!(probe(&base, "GET", p).await, (404, true), "{p}");
    }
    s.stop().await;
}

/// one benchmark by id over REST and MCP, every field of its list row in it; an unknown id is NOT_FOUND.
#[tokio::test]
async fn get_benchmark_reads_one_benchmark_by_id() {
    let (s, _) = start("", "").await;
    let rest = s.rest();
    mk_bench(&rest, "bm-one").await;
    mk_bench(&rest, "bm-two").await;
    let (st, b) = rest.get("/api/v1/benchmarks/bm-one", None).await;
    assert_eq!((st, b["benchmark_id"].as_str()), (200, Some("bm-one")), "{b}");
    let (_, list) = rest.get("/api/v1/benchmarks", None).await;
    let row = list["benchmarks"].as_array().unwrap().iter().find(|r| r["benchmark_id"] == "bm-one").unwrap().clone();
    for (k, v) in row.as_object().unwrap().iter().filter(|(k, _)| *k != "more") {
        assert_eq!(&b[k], v, "GET by id answers the list row's {k}");
    }
    let (st, b) = rest.get("/api/v1/benchmarks/nope", None).await;
    assert_eq!((st, b["error"]["code"].as_str()), (404, Some("NOT_FOUND")), "{b}");
    assert!(!b.to_string().contains("no such route"), "{b}");
    let r = s.mcp(None).await.call("get_benchmark", json!({"benchmark_id": "bm-two"}), Default::default()).await;
    assert_eq!(r["structuredContent"]["benchmark_id"], "bm-two", "{r}");
    let r = s.mcp(None).await.call("openapi", json!({}), Default::default()).await;
    assert!(r["structuredContent"]["paths"]["/api/v1/benchmarks/{benchmark_id}"]["get"].is_object(), "{r}");
    s.stop().await;
}


/// GET /api/v1/runs and the MCP tool list_runs answer the same page: {runs, total, limit, offset, next,
/// fields}, compact by default, fields=all opting in; the route index documents the paging params; a bad field name is
/// a RUNS_QUERY_INVALID refusal.
#[tokio::test]
async fn list_runs_pages_over_rest_and_mcp_and_the_index_shows_its_params() {
    let (s, _) = start("", "").await;
    let rest = s.rest();
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id":"Q1","title":"Fixture"}), None).await.0, 201);
    mk_bench(&rest, "bm-page").await;
    for i in 0..5 {
        start_run(&rest, "bm-page", &format!("pg-{i}")).await;
    }
    let (st, p) = rest.get("/api/v1/runs?benchmark_id=bm-page&limit=2", None).await;
    assert_eq!(st, 200, "{p}");
    assert_eq!((p["total"].as_u64(), p["limit"].as_u64(), p["offset"].as_u64(), p["next"].as_u64()), (Some(5), Some(2), Some(0), Some(2)), "{p}");
    let ids: Vec<&str> = p["runs"].as_array().unwrap().iter().map(|r| r["run_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["pg-0", "pg-1"]);
    assert!(p["runs"][0].get("tokens").is_none() && p["runs"][0].get("score").is_some(), "compact by default: {p}");
    let (_, last) = rest.get("/api/v1/runs?benchmark_id=bm-page&limit=2&offset=4&fields=all", None).await;
    assert_eq!((last["runs"].as_array().unwrap().len(), last["next"].clone()), (1, Value::Null), "{last}");
    assert!(last["runs"][0]["tokens"].is_number() && last["runs"][0]["tags"].is_object(), "{last}");

    let r = s.mcp(None).await.call("list_runs", json!({"benchmark_id": "bm-page", "limit": 2, "offset": 2, "fields": "status"}), Default::default()).await;
    let page = &r["structuredContent"];
    assert_eq!((page["total"].as_u64(), page["next"].as_u64()), (Some(5), Some(4)), "{r}");
    assert_eq!(page["runs"][0], json!({"run_id": "pg-2", "status": "running"}), "{r}");
    let r = s.mcp(None).await.call("list_runs", json!({"fields": "bogus"}), Default::default()).await;
    assert_eq!(r["structuredContent"]["code"], "RUNS_QUERY_INVALID", "{r}");
    let (st, bad) = rest.get("/api/v1/runs?order=sideways", None).await;
    assert_eq!((st, bad["code"].as_str()), (200, Some("RUNS_QUERY_INVALID")), "{bad}");

    let (_, doc) = rest.get("/api/v1/openapi", None).await;
    let op = &doc["paths"]["/api/v1/runs"]["get"];
    assert_eq!(op["x-mcp-tool"], "list_runs", "{op}");
    let params: Vec<&str> = op["parameters"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    for want in ["limit", "offset", "fields", "order", "benchmark_id", "theory_id", "model", "arm", "status", "wave", "benchmark_rev"] {
        assert!(params.contains(&want), "{want} missing from the route index: {params:?}");
    }

    let tools = s.mcp(None).await.list_tools().await;
    let tool = tools.iter().find(|t| t["name"] == "list_runs").unwrap();
    let inputs = &tool["inputSchema"]["properties"];
    for key in ["limit", "offset", "fields", "order"] {
        let param = op["parameters"].as_array().unwrap().iter().find(|p| p["name"] == key).unwrap();
        assert_eq!(param["schema"], inputs[key], "{key}");
        assert_eq!(param["required"], false, "{key} is optional");
    }
    assert_eq!(inputs["limit"]["default"], 50);
    assert_eq!(inputs["fields"]["default"], "compact");
    assert_eq!(inputs["fields"]["x-field-sets"]["compact"], json!(emcp_ledger::service::RUN_FIELDS_COMPACT));
    assert_eq!(inputs["fields"]["x-field-sets"]["all"], json!(emcp_ledger::service::RUN_FIELDS_ALL));
    let output = &tool["outputSchema"];
    assert_eq!(&op["responses"]["200"]["content"]["application/json"]["schema"], output);
    let alternatives = output["anyOf"].as_array().unwrap();
    let page = alternatives.iter().find(|s| s["properties"]["runs"].is_object()).unwrap();
    for key in ["runs", "total", "limit", "offset", "next", "fields"] {
        assert!(page["required"].as_array().unwrap().iter().any(|k| k == key), "{key} missing from {page}");
    }
    assert!(alternatives.iter().any(|s| s["properties"]["reason"].is_object()), "{output}");
    s.stop().await;
}
