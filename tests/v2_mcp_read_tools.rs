//! every read-only REST route is an MCP tool. An agent holding only the MCP server can find the open
//! research questions, the benchmarks a question uses and how each is scored (jeffreys_net_bits included), the leading
//! theory on a question and the evidence behind it. The writes that stay REST-only are not tools.
//!
//! emcp-testkit needs one process per test, so run this file with nextest: `cargo nextest run --test v2_mcp_read_tools`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

const READ_TOOLS: [&str; 6] =
    ["get_research_question", "health", "list_research_questions", "list_scorers", "get_run", "get_theory"];
/// Writes that stay REST-only by decision (see the doc comment of `v2::handlers::register`).
const REST_ONLY_WRITES: [&str; 7] = [
    "submit_run", "create_theory", "update_run_status", "set_run_evidence", "try_scorer", "set_measurement_class", "set_control_type",
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn start() -> TestServer {
    backend::select_testkit_backend();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display()
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

/// One MCP tool call; asserts it is not an error and returns its structured result.
async fn tool(s: &TestServer, name: &str, args: Value) -> Value {
    let r = s.mcp(None).await.call(name, args, Default::default()).await;
    assert_eq!(r["isError"].as_bool(), Some(false), "{name}: {r}");
    r["structuredContent"].clone()
}

/// The answer to one question, or to every open one, as the web app and the older clients read it (REST only).
async fn question_answer(s: &TestServer, query: &str) -> Value {
    let (st, b) = s.rest().get(&format!("/api/v1/questions/answer{query}"), None).await;
    assert_eq!(st, 200, "{b}");
    b
}

/// Records `n` runs of one arm in one wave over REST: controls pass `ctrl_pass` items, theory runs `pass`.
async fn post_runs(s: &TestServer, prefix: &str, theory: Option<&str>, wave: &str, n: usize, pass: &[&str]) {
    for k in 0..n {
        let outcomes: Vec<Value> = ["a", "b", "c", "d", "e"].iter().enumerate()
            .map(|(i, id)| json!({"item_id": id, "status": if pass.contains(id) && (i + k) % 6 != 5 { "passed" } else { "failed" }}))
            .collect();
        let run = json!({"run_id": format!("{prefix}-{}", k + 1), "benchmark_id": "bm-lit", "arm": theory.unwrap_or("CONTROL"), "theory_id": theory,
            "model": "m-1", "wave": wave, "status": "ok", "tags": {"question": "Q4"}, "outcomes": outcomes});
        let (st, b) = s.rest().post("/api/v1/runs", &run, None).await;
        assert_eq!(st, 201, "{b}");
    }
}

async fn gate(s: &TestServer, wave: &str, theory: &str) {
    let g = json!({"gate_id": format!("g-{wave}"), "wave": wave, "benchmark_id": "bm-lit", "theory_id": theory, "kind": "smoke", "passed": true,
        "run_ids": [], "evidence_path": "evidence/smoke.md", "reason": "smoke passed"});
    let (st, b) = s.rest().post("/api/v1/gates", &g, None).await;
    assert_eq!(st, 201, "{b}");
}

/// Q4 on one jeffreys_net_bits benchmark: the gated theory TH-LIT beats its controls, TH-OTHER (ungated) does not
/// (written over REST: the setup is not the thing under test; every read below goes through MCP).
async fn seed(s: &TestServer) {
    let rest = s.rest();
    let bench = json!({"benchmark_id": "bm-lit", "type": "spec_fidelity", "version": "v1", "official_scorer": "jeffreys_net_bits",
        "official_scorer_direction": "higher", "official_scorer_unit": "bits"});
    assert_eq!(rest.post("/api/v1/benchmarks", &bench, None).await.0, 201);
    let q = json!({"question_id": "Q4", "title": "Literature search", "question": "What is the best way to search the literature?", "benchmark_ids": ["bm-lit"]});
    assert_eq!(rest.post("/api/v1/questions", &q, None).await.0, 201);
    for (id, name) in [("TH-LIT", "citation graph walk"), ("TH-OTHER", "keyword search")] {
        assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": id, "name": name, "question_id": "Q4"}), None).await.0, 201);
    }
    post_runs(s, "ctrl", None, "w1", 6, &["a", "b"]).await;
    post_runs(s, "lit", Some("TH-LIT"), "w1", 6, &["a", "b", "c", "d", "e"]).await;
    gate(s, "w1", "TH-LIT").await;
    post_runs(s, "ctrl-w2", None, "w2", 6, &["a", "b"]).await;
    post_runs(s, "oth", Some("TH-OTHER"), "w2", 6, &["a", "b"]).await;
}

#[tokio::test]
async fn read_routes_are_tools_and_the_rest_only_writes_are_not() {
    let s = start().await;
    let names: Vec<String> = s.mcp(None).await.list_tools().await.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    for t in READ_TOOLS {
        assert!(names.iter().any(|n| n == t), "{t} is not an MCP tool: {names:?}");
    }
    for t in REST_ONLY_WRITES {
        assert!(!names.iter().any(|n| n == t), "{t} must stay REST-only: {names:?}");
    }
    // The route index names the tool of each read route; the SSE stream and the REST-only writes have none.
    let (_, doc) = s.rest().get("/api/v1/openapi", None).await;
    for (p, tool) in [
        ("/api/v1/health", "health"),
        ("/api/v1/questions", "list_research_questions"),
        ("/api/v1/questions/{question_id}", "get_research_question"),
        ("/api/v1/scorers", "list_scorers"),
        ("/api/v1/runs/{run_id}", "get_run"),
        ("/api/v1/theories/{theory_id}", "get_theory"),
    ] {
        assert_eq!(doc["paths"][p]["get"]["x-mcp-tool"].as_str(), Some(tool), "GET {p}");
    }
    assert!(doc["paths"]["/api/v1/events"]["get"].get("x-mcp-tool").is_none());
    assert!(doc["paths"]["/api/v1/theories"]["post"].get("x-mcp-tool").is_none());
    s.stop().await;
}

#[tokio::test]
async fn an_agent_with_only_mcp_answers_the_research_questions() {
    let s = start().await;
    seed(&s).await;

    let h = tool(&s, "health", json!({})).await;
    assert_eq!((h["ok"].as_bool(), h["service"].as_str()), (Some(true), Some("emcp-ledger")), "{h}");

    // What are the open research questions, and which benchmarks does each use?
    let qs = tool(&s, "list_research_questions", json!({})).await;
    let q4 = qs["questions"].as_array().unwrap().iter().find(|q| q["question_id"] == "Q4").unwrap_or_else(|| panic!("{qs}"));
    assert_eq!(q4["benchmark_ids"], json!(["bm-lit"]), "{q4}");
    let status = q4["status"].as_str().unwrap().to_string();
    let filtered = tool(&s, "list_research_questions", json!({"status": status})).await;
    assert!(filtered["questions"].as_array().unwrap().iter().any(|q| q["question_id"] == "Q4"), "{filtered}");
    let none = tool(&s, "list_research_questions", json!({"status": "no-such-status"})).await;
    assert!(none["questions"].as_array().unwrap().is_empty(), "{none}");

    // How is each of its benchmarks scored, and how does jeffreys_net_bits work?
    let scorers = tool(&s, "list_scorers", json!({})).await;
    let j = scorers["scorers"].as_array().unwrap().iter().find(|x| x["scorer_id"] == "jeffreys_net_bits").unwrap_or_else(|| panic!("{scorers}"));
    assert_eq!(j["plugin_found"], true, "{j}");
    assert!(j["explanation"].as_str().is_some_and(|e| e.len() > 40), "an explanation of how the score is calculated: {j}");
    assert_eq!(j["direction"], "higher", "{j}");
    assert!(j["benchmarks"].as_array().unwrap().iter().any(|b| b["benchmark_id"] == "bm-lit" && b["official"] == true), "{j}");

    // What is the best theory on Q4, and what evidence backs it?
    let q = tool(&s, "get_research_question", json!({"question_id": "Q4"})).await;
    assert_eq!(q["theories"][0]["theory_id"], "TH-LIT", "{q}");
    assert_eq!(q["theories"][0]["coverage"], json!({"tested": 1, "of": 1, "untested_on": []}), "{q}");
    let (_, rest_q) = s.rest().get("/api/v1/questions/Q4", None).await;
    assert_eq!(q, rest_q, "MCP and REST answer the same question");
    let theory = tool(&s, "get_theory", json!({"theory_id": "TH-LIT"})).await;
    let (_, rest_theory) = s.rest().get("/api/v1/theories/TH-LIT", None).await;
    assert_eq!(theory, rest_theory, "MCP and REST answer the same theory");
    let (_, advice) = s.rest().get("/api/v1/theories/TH-LIT/rule-advice", None).await;
    assert_eq!((&theory["model"], &theory["implied_status"]), (&json!("m-1"), &advice["implied_status"]), "{theory}");
    let run_id = theory["runs"][0]["run_id"].as_str().unwrap_or_else(|| panic!("{theory}")).to_string();
    assert!(run_id.starts_with("lit-"), "{run_id}");
    let run = tool(&s, "get_run", json!({"run_id": run_id.clone()})).await;
    let (_, rest_run) = s.rest().get(&format!("/api/v1/runs/{run_id}"), None).await;
    assert_eq!(run, rest_run, "MCP and REST answer the same run");
    assert_eq!((run["run_id"].as_str(), run["benchmark_id"].as_str()), (Some(run_id.as_str()), Some("bm-lit")), "{run}");

    // Baseline variance, per model.
    let one = tool(&s, "get_benchmark", json!({"benchmark_id": "bm-lit"})).await;
    let (_, rest_controls) = s.rest().get("/api/v1/controls?benchmark_id=bm-lit&model=m-1", None).await;
    let row = one["baseline"].as_array().unwrap().iter().find(|r| r["model"] == "m-1").unwrap_or_else(|| panic!("{one}"));
    for k in ["n_ok", "mean", "variance_band"] {
        assert_eq!(row[k], rest_controls["controls"][0][k], "{k}");
    }

    // The gates are read over REST only.
    let (_, gates) = s.rest().get("/api/v1/gates", None).await;
    assert!(gates["gates"].is_array(), "{gates}");
    s.stop().await;
}

#[tokio::test]
async fn unknown_ids_are_not_found_over_mcp_like_rest() {
    let s = start().await;
    let r = s.mcp(None).await.call("get_run", json!({"run_id": "nope"}), Default::default()).await;
    assert_eq!(r["isError"].as_bool(), Some(true), "{r}");
    let (st, b) = s.rest().get("/api/v1/runs/nope", None).await;
    assert_eq!((st, b["error"]["code"].as_str()), (404, Some("NOT_FOUND")), "{b}");
    s.stop().await;
}

/// The purpose-built read: the answer to each open question with its lead, evidence and caveats, over REST.
#[tokio::test]
async fn question_answer_gives_the_lead_its_evidence_and_the_caveats() {
    let s = start().await;
    seed(&s).await;
    let r = question_answer(&s, "").await;
    let a = r["answers"].as_array().unwrap().iter().find(|a| a["question_id"] == "Q4").unwrap_or_else(|| panic!("{r}")).clone();
    assert_eq!((a["status"].as_str(), a["title"].as_str()), (Some("open"), Some("Literature search")), "{a}");
    // the lead, with its pooled verdict
    assert_eq!(a["lead"]["theory_id"], "TH-LIT", "{a}");
    assert_eq!(a["lead"]["title"], "citation graph walk", "{a}");
    assert!(a["lead"]["pooled"]["verdict"].is_string() && a["lead"]["pooled"]["studies"].as_u64() >= Some(1), "{a}");
    assert!(a["lead"]["pooled"]["g_ci90"].is_array(), "{a}");
    assert_eq!(a["runners_up"][0]["theory_id"], "TH-OTHER", "{a}");
    // the benchmarks and how each is scored
    assert_eq!(a["benchmarks"][0]["benchmark_id"], "bm-lit", "{a}");
    assert_eq!(a["benchmarks"][0]["scorer_id"], "jeffreys_net_bits", "{a}");
    assert!(a["benchmarks"][0]["scorer_description"].as_str().is_some_and(|d| !d.is_empty()), "{a}");
    // the baseline
    assert_eq!(a["control_baseline"][0]["benchmark_id"], "bm-lit", "{a}");
    assert_eq!(a["control_baseline"][0]["by_model"][0]["n"], 12, "{a}");
    // the evidence behind the lead: cells with n, CI and gating
    let cells = a["evidence_for_lead"]["cells"].as_array().unwrap_or_else(|| panic!("{a}"));
    assert_eq!(cells.len(), 1, "{a}");
    assert_eq!((cells[0]["benchmark_id"].as_str(), cells[0]["n_control"].as_u64(), cells[0]["n_treatment"].as_u64()), (Some("bm-lit"), Some(6), Some(6)), "{a}");
    assert_eq!(cells[0]["gated"], true, "{a}");
    assert!(cells[0]["ci90"].is_array() && cells[0]["model_family"].is_string(), "{a}");
    assert_eq!((a["evidence_for_lead"]["gated_cells"].as_u64(), a["evidence_for_lead"]["ungated_cells"].as_u64()), (Some(1), Some(0)), "{a}");
    // the caveats: one benchmark x model is a single study
    let codes: Vec<&str> = a["caveats"].as_array().unwrap().iter().filter_map(|c| c["code"].as_str()).collect();
    assert!(codes.contains(&"single_study"), "{codes:?} {a}");

    // one question by id; an unknown id is an error
    let one = question_answer(&s, "?question_id=Q4").await;
    assert_eq!(one["answers"].as_array().unwrap().len(), 1, "{one}");
    assert_eq!(s.rest().get("/api/v1/questions/answer?question_id=Q99", None).await.0, 404);
    s.stop().await;
}

/// A lead whose cells have no covering gate is still named, but the answer says its cells are ungated and why.
#[tokio::test]
async fn question_answer_names_ungated_cells_and_the_missing_gate() {
    let s = start().await;
    seed(&s).await;
    // TH-OTHER's wave has no gate: ask about it as the lead of its own question
    let rest = s.rest();
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q5", "title": "Ungated", "benchmark_ids": ["bm-lit"]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-UNG", "name": "ungated idea", "question_id": "Q5"}), None).await.0, 201);
    post_runs(&s, "ctrl-w3", None, "w3", 6, &["a", "b"]).await;
    post_runs(&s, "ung", Some("TH-UNG"), "w3", 6, &["a", "b", "c", "d", "e"]).await;
    let r = question_answer(&s, "?question_id=Q5").await;
    let a = &r["answers"][0];
    assert_eq!(a["lead"]["theory_id"], "TH-UNG", "{a}");
    let ev = &a["evidence_for_lead"];
    assert_eq!((ev["gated_cells"].as_u64(), ev["ungated_cells"].as_u64()), (Some(0), Some(1)), "{a}");
    assert_eq!(ev["cells"][0]["gated"], false, "{a}");
    assert!(ev["cells"][0]["ungated_reason"].as_str().is_some_and(|r| !r.is_empty()), "{a}");
    let codes: Vec<&str> = a["caveats"].as_array().unwrap().iter().filter_map(|c| c["code"].as_str()).collect();
    assert!(codes.contains(&"ungated_cells") && codes.contains(&"needs_runs") && codes.contains(&"not_accepted") == false, "{codes:?} {a}");
    s.stop().await;
}

/// Treatment runs whose control is not interleaved are not counted; the answer says so instead of naming a lead.
#[tokio::test]
async fn question_answer_flags_treatment_runs_without_an_interleaved_control() {
    let s = start().await;
    let rest = s.rest();
    let bench = json!({"benchmark_id": "bm-lit", "type": "spec_fidelity", "version": "v1", "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher"});
    assert_eq!(rest.post("/api/v1/benchmarks", &bench, None).await.0, 201);
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q4", "title": "t", "benchmark_ids": ["bm-lit"]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-LIT", "name": "walk", "question_id": "Q4"}), None).await.0, 201);
    for (id, ctrl) in [("c1", true), ("t1", false)] {
        let mut run = json!({"run_id": id, "benchmark_id": "bm-lit", "model": "m-1", "outcomes": [{"item_id": "a", "status": "passed"}]});
        if ctrl { run["control"] = json!(true); } else { run["theory_id"] = json!("TH-LIT"); }
        assert_eq!(rest.post("/api/v1/runs/submit", &run, None).await.0, 201);
    }
    let r = question_answer(&s, "?question_id=Q4").await;
    let a = &r["answers"][0];
    assert!(a["evidence_for_lead"]["cells"].as_array().unwrap().is_empty(), "{a}");
    assert!(a["lead"].is_null() || a["lead"]["lift"]["verdict"] == "NEEDS_RUNS", "{a}");
    let codes: Vec<&str> = a["caveats"].as_array().unwrap().iter().filter_map(|c| c["code"].as_str()).collect();
    assert!(codes.contains(&"needs_runs") && codes.contains(&"no_interleaved_control"), "{codes:?} {a}");
    s.stop().await;
}

/// A question whose theories have no runs has no answer, and says so rather than naming a lead.
#[tokio::test]
async fn question_answer_without_runs_has_no_lead_and_says_needs_runs() {
    let s = start().await;
    let rest = s.rest();
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q7", "title": "Empty"}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories/submit", &json!({"theory_id": "TH-E", "name": "e", "question_id": "Q7"}), None).await.0, 201);
    let r = question_answer(&s, "?question_id=Q7").await;
    let a = &r["answers"][0];
    assert!(a["lead"].is_null() && a["evidence_for_lead"].is_null(), "{a}");
    assert_eq!(a["caveats"][0]["code"], "needs_runs", "{a}");
    s.stop().await;
}

/// GET /api/v1/token-usage and MCP get_token_usage compute all 5 breakdowns, control noise, and filters.
#[tokio::test]
async fn token_usage_views_filters_and_efficiency() {
    let s = start().await;
    let rest = s.rest();
    assert_eq!(rest.post("/api/v1/benchmarks", &json!({"benchmark_id": "bm-a", "type": "eval", "version": "v1", "official_scorer": "overall_pass_rate"}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/benchmarks", &json!({"benchmark_id": "bm-b", "type": "eval", "version": "v1", "official_scorer": "overall_pass_rate"}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q1", "title": "Question One", "benchmark_ids": ["bm-a", "bm-b"]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/questions", &json!({"question_id": "Q2", "title": "Question Two", "benchmark_ids": ["bm-b"]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories", &json!({"theory_id": "TH-DEC", "name": "Theory One", "owner_question_id": "Q1", "status": "testing"}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/theories", &json!({"theory_id": "TH-INC", "name": "Inconclusive Theory", "owner_question_id": "Q2", "status": "testing"}), None).await.0, 201);

    assert_eq!(rest.post("/api/v1/runs", &json!({"run_id": "ctrl-1", "benchmark_id": "bm-a", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "wave": "w1", "status": "ok", "tokens": 1000, "agent_time_s": 10.0, "tags": {"question": "Q1"}, "outcomes": [{"item_id": "i1", "status": "passed"}, {"item_id": "i2", "status": "failed"}]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/runs", &json!({"run_id": "ctrl-2", "benchmark_id": "bm-a", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "wave": "w1", "status": "ok", "tokens": 2000, "agent_time_s": 20.0, "tags": {"question": "Q1"}, "outcomes": [{"item_id": "i1", "status": "passed"}, {"item_id": "i2", "status": "passed"}]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/runs", &json!({"run_id": "dec-1", "benchmark_id": "bm-a", "arm": "TH-DEC", "theory_id": "TH-DEC", "model": "claude-sonnet-5-5", "wave": "w1", "status": "ok", "tokens": 4000, "agent_time_s": 30.0, "tags": {"question": "Q1"}, "outcomes": [{"item_id": "i1", "status": "passed"}, {"item_id": "i2", "status": "passed"}]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/runs", &json!({"run_id": "inc-1", "benchmark_id": "bm-b", "arm": "TH-INC", "theory_id": "TH-INC", "model": "gpt-6-codex", "wave": "w2", "status": "ok", "tokens": 6000, "agent_time_s": 40.0, "tags": {"question": "Q2"}, "outcomes": [{"item_id": "i1", "status": "failed"}]}), None).await.0, 201);
    assert_eq!(rest.post("/api/v1/runs", &json!({"run_id": "bad-1", "benchmark_id": "bm-b", "arm": "TH-INC", "theory_id": "TH-INC", "model": "gpt-6-codex", "wave": "w2", "status": "ok", "tokens": 99999, "agent_time_s": 1.0, "tags": {"question": "Q2"}, "outcomes": [{"item_id": "i1", "status": "failed"}]}), None).await.0, 201);
    let (ist, ibody) = rest.post("/api/v1/runs/invalidate", &json!({"run_ids": ["bad-1"], "reason": "instrument defect", "cause": "instrument_defect", "analysis_ref": "docs/defect.md"}), None).await;
    assert_eq!(ist, 200, "{ibody}");
    assert_eq!(ibody["count"], 1, "{ibody}");

    let (st, body) = rest.get("/api/v1/token-usage", None).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["summary"]["total_tokens"], 13000);
    assert_eq!(body["summary"]["total_runs"], 4);
    assert_eq!(body["summary"]["invalid_tokens"], 99999);
    assert_eq!(body["summary"]["invalid_runs"], 1);
    assert_eq!(body["summary"]["control_tokens"], 3000);
    assert_eq!(body["summary"]["inconclusive_tokens"], 10000);
    assert_eq!(body["by_question"][0]["question_id"], "Q1");
    assert_eq!(body["by_theory"][0]["theory_id"], "TH-INC");
    let bm_a = body["by_benchmark"].as_array().unwrap().iter().find(|b| b["benchmark_id"] == "bm-a").unwrap();
    assert_eq!(bm_a["control_n"], 2);
    assert!(bm_a["control_sd"].as_f64().unwrap() > 0.0);
    assert_eq!(body["by_pool"][0]["pool"], "Codex");
    assert_eq!(body["over_time"]["by_wave"].as_array().unwrap().len(), 2);

    let (st2, filtered) = rest.get("/api/v1/token-usage?question=Q1&pool=Sonnet", None).await;
    assert_eq!(st2, 200, "{filtered}");
    assert_eq!(filtered["summary"]["total_tokens"], 4000);

    let mcp = tool(&s, "get_token_usage", json!({"question": "Q2"})).await;
    assert_eq!(mcp["summary"]["total_tokens"], 6000);
    s.stop().await;
}

#[tokio::test]
async fn ux_discovery_index_and_input_aliases() {
    let s = start().await;
    let rest = s.rest();

    // Compact route index at GET /api/v1 and OpenAPI alias at GET /openapi.json.
    let (st_idx, idx) = rest.get("/api/v1", None).await;
    assert_eq!(st_idx, 200, "{idx}");
    assert_eq!(idx["openapi"], "/api/v1/openapi");
    assert!(idx["routes"].as_array().unwrap().len() >= 40, "{idx}");

    let (st_alias, alias_doc) = rest.get("/openapi.json", None).await;
    assert_eq!(st_alias, 200, "{alias_doc}");
    assert_eq!(alias_doc["openapi"], "3.1.0");

    // create_research_question accepts `question` without `title`; create_benchmark accepts `bench_type` alias;
    // record_run accepts top-level `question` shorthand for `tags.question`.
    let (st_q, q) = rest.post("/api/v1/questions", &json!({"question_id": "Q-UX", "question": "Does ergonomics help?"}), None).await;
    assert_eq!(st_q, 201, "{q}");
    assert_eq!(q["title"], "Does ergonomics help?");

    let (st_b, b) = rest.post("/api/v1/benchmarks", &json!({"benchmark_id": "bm-ux", "bench_type": "eval", "official_scorer": "overall_pass_rate"}), None).await;
    assert_eq!(st_b, 201, "{b}");
    assert_eq!(b["benchmark_id"], "bm-ux");

    let (st_r, r) = rest.post("/api/v1/runs", &json!({"run_id": "ux-run-1", "benchmark_id": "bm-ux", "arm": "CONTROL", "question": "Q-UX", "outcomes": [{"item_id": "i1", "status": "passed"}]}), None).await;
    assert_eq!(st_r, 201, "{r}");
    assert_eq!(r["tags"]["question"], "Q-UX");
    assert!(r["gate_hint"].as_str().is_some_and(|h| h.contains("record_gate")), "expected gate_hint on ungated benchmark: {r}");

    // MCP initialize emits server-level instructions (materialized as instructions.md by agy).
    let init = s.mcp(None).await.rpc("initialize", json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}})).await;
    let instr = init["result"]["instructions"].as_str().unwrap_or("");
    assert!(instr.contains("shared ledger of research questions") && instr.contains("record_gate"), "missing MCP instructions: {init}");

    // top_theories supports benchmark_id filter and hints available_models when a benchmark_id is mistakenly passed as model.
    let (st_top_b, top_b) = rest.get("/api/v1/leaderboard/top?benchmark_id=bm-ux", None).await;
    assert_eq!(st_top_b, 200, "{top_b}");
    let (st_top_m, top_m) = rest.get("/api/v1/leaderboard/top?model=bm-ux", None).await;
    assert_eq!(st_top_m, 200, "{top_m}");
    assert!(top_m["available_models"].as_array().is_some_and(|a| !a.is_empty()), "expected available_models hint: {top_m}");
    assert!(top_m["model_hint"].as_str().is_some_and(|h| h.contains("benchmark_id='bm-ux'")), "expected benchmark_id hint: {top_m}");
    s.stop().await;
}
