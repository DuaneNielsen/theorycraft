//! Multi-user collaboration integration tests (Phase 3):
//!   - Question discovery (`list_research_questions` with a query, `get_research_question`)
//!   - Forgejo paper dump (`get_question_repo`, `add_papers_to_dump`, `search_question_papers` hybrid + genealogy, `fetch_paper`)
//!   - Shared experiment plan (`read_experiment_plan` freshness, `amend_experiment_plan` multi-user, `update_experiment_step` `not_step_owner` agency)
//!   - Notable Results (`benchmark.notable_result` SSE, `list_notable_results`, `get_research_question` badges)
//!   - Contributor attribution (`get_research_question`, `reproduced_by`, immutable theory `owner`)
//!
//! Runs against SQLite by default and PostgreSQL under `--profile pg` (`backend::test_config()`).
//! Run with: `testq cargo nextest run --locked --test v2_collab`.
use std::path::PathBuf;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use emcp_testkit::{TestConfig, TestServer};
use futures::StreamExt;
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
use forgejo_mock::ForgejoMock;
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn start_auth_ledger(issuer: &Issuer, code_mock: &CodeMock) -> TestServer {
    backend::select_testkit_backend();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\n\
         app: {{scorers_dir: \"{}\", ui_dir: \"{}\", {}}}\n\
         auth: {{enabled: true, mode: optional, issuer: {}, audience: {RESOURCE}, resource: {RESOURCE}}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        code_mock.app_yaml(),
        issuer.url,
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn mcp_call(s: &TestServer, tool: &str, args: Value, token: Option<&str>) -> Value {
    let mut req = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": args}
        }));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    assert_eq!(status, 200, "MCP {tool} returned HTTP {status}: {text}");
    let data = text.lines().filter_map(|l| l.strip_prefix("data:")).last().unwrap_or(&text);
    let parsed: Value = serde_json::from_str(data.trim()).unwrap_or_else(|e| panic!("invalid MCP JSON for {tool}: {e}\n{text}"));
    let res = &parsed["result"];
    assert_ne!(res["isError"], json!(true), "MCP {tool} returned isError: {res}");
    if res["structuredContent"].is_object() {
        res["structuredContent"].clone()
    } else {
        let inner = res["content"][0]["text"].as_str().unwrap_or("{}");
        serde_json::from_str(inner).unwrap()
    }
}

fn binary_outcomes(pass_count: usize) -> Value {
    let mut out = Vec::new();
    for i in 0..6 {
        let passed = i < pass_count;
        out.push(json!({
            "item_id": format!("spec-{}", i + 1),
            "status": if passed { "passed" } else { "failed" },
            "split": "public",
            "category": "spec_fidelity",
            "numeric_value": if passed { 1.0 } else { 0.0 },
        }));
    }
    Value::Array(out)
}

async fn seed_q_spec(s: &TestServer, duane_tok: &str) {
    let cb = mcp_call(
        s,
        "create_benchmark",
        json!({
            "benchmark_id": "toy-spec-add",
            "type": "spec_fidelity",
            "measurement_class": "binary_battery",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "official_scorer_unit": "net_bits",
            "github_repo": "duane/toy-spec-add"
        }),
        Some(duane_tok),
    )
    .await;
    assert_ne!(cb["ok"], json!(false), "create_benchmark refused: {cb}");

    mcp_call(
        s,
        "create_research_question",
        json!({
            "question_id": "Q-SPEC",
            "title": "What is the best way to write specs for coding agents?"
        }),
        Some(duane_tok),
    )
    .await;

    mcp_call(
        s,
        "update_research_question",
        json!({
            "question_id": "Q-SPEC",
            "benchmark_ids": ["toy-spec-add"],
            "scoring": {"toy-spec-add": "jeffreys_net_bits"},
            "baseline": {"arm": "CONTROL", "model": "toy-model"}
        }),
        Some(duane_tok),
    )
    .await;

    for (tid, name) in [
        ("TH-093", "Exhaustive Typed Invariants"),
        ("TH-104", "Interactive Simulation & Elicitation"),
    ] {
        mcp_call(
            s,
            "submit_theory",
            json!({
                "question_id": "Q-SPEC",
                "theory_id": tid,
                "name": name,
                "hypothesis": "Structured specs outperform plain prose."
            }),
            Some(duane_tok),
        )
        .await;
    }

    // 3 CONTROL runs (3/6 = 50%), 3 TH-093 runs (6/6 = 100%), 3 TH-104 runs (5/6 = 83.3%)
    for i in 1..=3 {
        let rid = format!("ctrl-{i}");
        mcp_call(
            s,
            "record_run",
            json!({
                "run_id": rid,
                "benchmark_id": "toy-spec-add",
                "question": "Q-SPEC",
                "model": "toy-model",
                "code_ref": {"repo": "duane/toy-spec-add", "commit": "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111"},
                "tokens": 100,
                "agent_time_s": 1.0,
                "outcomes": binary_outcomes(3)
            }),
            Some(duane_tok),
        )
        .await;
        mcp_call(s, "certify_run", json!({"run_id": rid}), Some(duane_tok)).await;
    }
    for (tid, passes) in [("TH-093", 6usize), ("TH-104", 5usize)] {
        for i in 1..=3 {
            let rid = format!("{tid}-r{i}");
            mcp_call(
                s,
                "record_run",
                json!({
                    "run_id": rid,
                    "benchmark_id": "toy-spec-add",
                    "theory_id": tid,
                    "model": "toy-model",
                    "code_ref": {"repo": "duane/toy-spec-add", "commit": "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222"},
                    "tokens": 110,
                    "agent_time_s": 1.1,
                    "outcomes": binary_outcomes(passes)
                }),
                Some(duane_tok),
            )
            .await;
            mcp_call(s, "certify_run", json!({"run_id": rid}), Some(duane_tok)).await;
        }
    }
}

#[tokio::test]
async fn collab_discovery_and_paper_dump_hybrid_and_genealogy() {
    let issuer = Issuer::start().await;
    let code_mock = CodeMock::start().await;
    let s = start_auth_ledger(&issuer, &code_mock).await;
    let duane = issuer.token("duane");
    let ana = issuer.token("ana");

    seed_q_spec(&s, &duane).await;

    // 1. Discovery: list_research_questions with a query, then get_research_question
    let found = mcp_call(&s, "list_research_questions", json!({"query": "best way to write specs for coding agents"}), None).await;
    assert_eq!(found["questions"][0]["question_id"], "Q-SPEC");
    assert!(found["questions"][0]["benchmark_ids"].as_array().unwrap().contains(&json!("toy-spec-add")));

    let ans = mcp_call(&s, "get_research_question", json!({"question_id": "Q-SPEC"}), None).await;
    assert_eq!(ans["question_id"], "Q-SPEC");
    assert!(ans["repo_url"].as_str().unwrap().contains("/Q-SPEC"));
    assert!(ans["contributors"].as_array().unwrap().iter().any(|c| c["contributor"] == "duane"));
    let ev_ids: Vec<&str> = ans["theories"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["theory_id"].as_str())
        .collect();
    assert!(ev_ids.contains(&"TH-093"));
    assert!(ev_ids.contains(&"TH-104"));

    // 2. Forgejo paper dump: auto-init, add initial 3 papers, genealogy + hybrid search, fetch_paper, dedup batch
    let repo0 = mcp_call(&s, "get_question_repo", json!({"question_id": "Q-SPEC"}), None).await;
    assert_eq!(repo0["question_id"], "Q-SPEC");
    assert_eq!(repo0["paper_count"], 0);
    assert!(repo0["branches"].as_array().unwrap().contains(&json!("main")));
    // Graceful fallback when Forgejo is unconfigured: empty forks & fork_files
    assert_eq!(repo0["forks"], json!([]));
    assert_eq!(repo0["fork_files"], json!([]));
    assert_eq!(repo0["fork_papers_count"], 0);

    let seed_papers = mcp_call(
        &s,
        "add_papers_to_dump",
        json!({
            "question_id": "Q-SPEC",
            "papers": [
                {
                    "paper_id": "arxiv:2405.01102",
                    "title": "Exhaustive Typed Invariants for Spec-Driven Code Generation",
                    "arxiv_url": "https://arxiv.org/abs/2405.01102",
                    "summary": "Evaluates hand-written Gherkin and typed invariant specifications.",
                    "methods": "Controlled A/B battery comparing typed invariant contracts.",
                    "cites": [],
                    "linked_theory_id": "TH-093"
                },
                {
                    "paper_id": "arxiv:2401.08821",
                    "title": "Interactive Requirements Elicitation for Autonomous Coding Agents",
                    "arxiv_url": "https://arxiv.org/abs/2401.08821",
                    "summary": "Tests structured Q&A and requirements-by-simulation passes.",
                    "methods": "Interactive elicitation interview.",
                    "cites": [],
                    "linked_theory_id": "TH-104"
                },
                {
                    "paper_id": "arxiv:2502.14409",
                    "title": "Property-Based Grammar Fuzzing for Spec-Driven Synthesis",
                    "arxiv_url": "https://arxiv.org/abs/2502.14409",
                    "summary": "Uses property-based grammar fuzzers to discover edge cases.",
                    "methods": "Automated grammar-fuzzed property tests generating counterexample specs.",
                    "cites": ["arxiv:2405.01102"],
                    "linked_theory_id": null
                }
            ]
        }),
        Some(&duane),
    )
    .await;
    assert_eq!(seed_papers["added_count"], 3);
    assert_eq!(seed_papers["total_papers"], 3);

    // Genealogy mode from seed paper
    let genealogy = mcp_call(
        &s,
        "search_question_papers",
        json!({
            "question_id": "Q-SPEC",
            "mode": "genealogy",
            "seed_paper_ids": ["arxiv:2405.01102"]
        }),
        None,
    )
    .await;
    assert_eq!(genealogy["mode"], "genealogy");
    let gp = genealogy["papers"].as_array().unwrap();
    let p0 = gp.iter().find(|p| p["paper_id"] == "arxiv:2405.01102").unwrap();
    let p1 = gp.iter().find(|p| p["paper_id"] == "arxiv:2502.14409").unwrap();
    assert_eq!(p0["citation_hops"], 0);
    assert_eq!(p0["linked_theory_id"], "TH-093");
    assert_eq!(p1["citation_hops"], 1);
    assert!(p1["linked_theory_id"].is_null());

    // Hybrid keyword mode
    let hyb = mcp_call(
        &s,
        "search_question_papers",
        json!({"question_id": "Q-SPEC", "mode": "hybrid", "query": "grammar fuzzing counterexample"}),
        None,
    )
    .await;
    assert_eq!(hyb["mode"], "hybrid");
    assert_eq!(hyb["papers"][0]["paper_id"], "arxiv:2502.14409");

    // Fetch single paper
    let fetched = mcp_call(&s, "fetch_paper", json!({"question_id": "Q-SPEC", "paper_id": "arxiv:2502.14409"}), None).await;
    assert!(fetched["cites"].as_array().unwrap().contains(&json!("arxiv:2405.01102")));
    assert!(!fetched["methods"].as_str().unwrap().is_empty());

    // Ana adds 3 papers (1 duplicate + 2 new)
    let added = mcp_call(
        &s,
        "add_papers_to_dump",
        json!({
            "question_id": "Q-SPEC",
            "papers": [
                {"paper_id": "arxiv:2502.14409", "title": "Dup"},
                {"paper_id": "arxiv:2503.09910", "title": "CEGIS Spec Refinement", "cites": ["arxiv:2502.14409"]},
                {"paper_id": "arxiv:2504.11204", "title": "Differential Oracle Testing", "cites": ["arxiv:2401.08821"]}
            ]
        }),
        Some(&ana),
    )
    .await;
    assert_eq!(added["added_count"], 2);
    assert_eq!(added["skipped_duplicates"], json!(["arxiv:2502.14409"]));
    assert_eq!(added["total_papers"], 5);
    assert!(added["commit_sha"].as_str().is_some_and(|c| !c.is_empty()));
}

#[tokio::test]
async fn collab_shared_plan_freshness_and_step_owner_agency() {
    let issuer = Issuer::start().await;
    let code_mock = CodeMock::start().await;
    let s = start_auth_ledger(&issuer, &code_mock).await;
    let duane = issuer.token("duane");
    let ana = issuer.token("ana");

    seed_q_spec(&s, &duane).await;

    let two_hours_ago = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
    let fifty_two_hours_ago = (Utc::now() - ChronoDuration::hours(52)).to_rfc3339();

    mcp_call(
        &s,
        "create_experiment_plan",
        json!({
            "question_id": "Q-SPEC",
            "playbook": "custom",
            "nodes": [
                {
                    "node_id": "duane-wave-1",
                    "kind": "scored_wave",
                    "title": "Owner baseline wave",
                    "contributor": "duane",
                    "status": "running",
                    "last_activity_at": two_hours_ago
                },
                {
                    "node_id": "ben-wave-1",
                    "kind": "scored_wave",
                    "title": "Prior collaborator wave",
                    "contributor": "ben",
                    "status": "running",
                    "last_activity_at": fifty_two_hours_ago
                }
            ]
        }),
        Some(&duane),
    )
    .await;

    let plan = mcp_call(&s, "read_experiment_plan", json!({"question_id": "Q-SPEC", "detail": "full"}), None).await;
    let nodes = plan["nodes"].as_array().unwrap();
    let d = nodes.iter().find(|n| n["node_id"] == "duane-wave-1").unwrap();
    let b = nodes.iter().find(|n| n["node_id"] == "ben-wave-1").unwrap();
    assert_eq!(d["freshness"], "active");
    assert_eq!(d["contributor"], "duane");
    assert_eq!(b["freshness"], "abandoned");
    assert_eq!(b["contributor"], "ben");

    // Agency: Ana cannot cancel Ben's step
    let refusal = mcp_call(
        &s,
        "update_experiment_step",
        json!({"question_id": "Q-SPEC", "node_id": "ben-wave-1", "status": "cancelled"}),
        Some(&ana),
    )
    .await;
    assert_eq!(refusal["ok"], false);
    assert_eq!(refusal["code"], "not_step_owner");
    assert_eq!(refusal["details"]["contributor"], "ben");

    // Ana CAN append her own wave to the shared plan
    let amended = mcp_call(
        &s,
        "amend_experiment_plan",
        json!({
            "question_id": "Q-SPEC",
            "nodes": [{"node_id": "ana-wave-1", "title": "Grammar-fuzzed invariant counterexamples (TH-305)", "remaining": 3}]
        }),
        Some(&ana),
    )
    .await;
    assert_eq!(amended["ok"], true);
    assert_eq!(amended["added_nodes"][0]["node_id"], "ana-wave-1");
    assert_eq!(amended["added_nodes"][0]["contributor"], "ana");
    assert_eq!(amended["now_at"], "Step 1 of 1: Grammar-fuzzed invariant counterexamples (TH-305)", "her own steps only: {amended}");

    // Ana CAN update her own step
    let own = mcp_call(
        &s,
        "update_experiment_step",
        json!({"question_id": "Q-SPEC", "node_id": "ana-wave-1", "status": "running"}),
        Some(&ana),
    )
    .await;
    assert_eq!(own["status"], "running");

    // She reads her own step with the others' beside it, and closes it, though the question is not hers.
    let hers = mcp_call(&s, "read_experiment_plan", json!({"question_id": "Q-SPEC"}), Some(&ana)).await;
    assert_eq!(hers["steps"], json!(["1. Grammar-fuzzed invariant counterexamples (TH-305) (now)"]));
    let others: Vec<&Value> = hers["others_at_work"].as_array().unwrap().iter().map(|o| &o["contributor"]).collect();
    assert_eq!(others, ["duane", "ben"]);
    let done = mcp_call(
        &s,
        "complete_experiment_step",
        json!({"question_id": "Q-SPEC", "node_id": "ana-wave-1", "outcome_note": "done", "force": true, "override_reason": "no targets"}),
        Some(&ana),
    )
    .await;
    assert_eq!((&done["completed"], &done["turn"]), (&json!("ana-wave-1"), &json!("nobody")), "{done}");
    // Not another's step, nor a benchmark change, which gives the owner's runner tokens a right.
    let refused = mcp_call(&s, "complete_experiment_step", json!({"question_id": "Q-SPEC", "node_id": "ben-wave-1", "outcome_note": "x"}), Some(&ana)).await;
    assert_eq!(refused["code"], "not_owner", "{refused}");
    let updates = json!({"benchmark_updates": [{"benchmark_id": "frontier-spec-ab", "operation": "set_delta_min", "delta_min": 0.1}]});
    let refused = mcp_call(
        &s,
        "complete_experiment_step",
        json!({"question_id": "Q-SPEC", "node_id": "ana-wave-1", "outcome_note": "x", "evidence": updates}),
        Some(&ana),
    )
    .await;
    assert_eq!(refused["code"], "not_owner", "{refused}");
}

#[tokio::test]
async fn collab_notable_result_sse_certification_and_contributor_leaderboard() {
    let issuer = Issuer::start().await;
    let code_mock = CodeMock::start().await;
    let s = start_auth_ledger(&issuer, &code_mock).await;
    let duane = issuer.token("duane");
    let ana = issuer.token("ana");

    seed_q_spec(&s, &duane).await;

    // Subscribe to SSE before Ana posts her winning theory runs
    let http = reqwest::Client::new();
    let sse_resp = http
        .get(format!("{}/api/v1/events?benchmark_id=toy-spec-add", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), 200);
    let mut stream = sse_resp.bytes_stream();

    // Ana submits TH-300 (immutable owner = ana)
    let sub_th = mcp_call(
        &s,
        "submit_theory",
        json!({
            "question_id": "Q-SPEC",
            "theory_id": "TH-300",
            "name": "Chain-of-Verification Spec Pass",
            "hypothesis": "Verification pass catches missing edge cases."
        }),
        Some(&ana),
    )
    .await;
    assert_eq!(sub_th["owner"], "ana");

    // Ana submits 3 winning runs (6/6 = 100%)
    let mut last_run = Value::Null;
    for i in 1..=3 {
        last_run = mcp_call(
            &s,
            "record_run",
            json!({
                "run_id": format!("ana-300-s{i}"),
                "benchmark_id": "toy-spec-add",
                "theory_id": "TH-300",
                "model": "toy-model",
                "code_ref": {"repo": "ana/th-300", "commit": "cccc3333cccc3333cccc3333cccc3333cccc3333"},
                "tokens": 115,
                "agent_time_s": 1.2,
                "outcomes": binary_outcomes(6)
            }),
            Some(&ana),
        )
        .await;
    }
    assert_eq!(last_run["notable_result"], true);
    assert_eq!(last_run["badge"], "Notable Result");
    assert_eq!(last_run["notable_event"]["benchmark_owner"], "duane");

    // Verify benchmark.notable_result arrived on SSE
    let mut buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                if buf.contains("benchmark.notable_result") {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(buf.contains("benchmark.notable_result"), "missing benchmark.notable_result in SSE: {buf}");

    // Duane (benchmark owner) sees TH-300 in list_notable_results(owned_only=true); Ana sees none
    let duane_notable = mcp_call(&s, "list_notable_results", json!({"owned_only": true}), Some(&duane)).await;
    assert_eq!(duane_notable["owned_only"], true);
    assert!(duane_notable["notable_results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["theory_id"] == "TH-300" && n["badge"] == "Notable Result" && n["theory_owner"] == "ana"));

    let ana_notable = mcp_call(&s, "list_notable_results", json!({"owned_only": true}), Some(&ana)).await;
    assert!(ana_notable["notable_results"].as_array().unwrap().is_empty());

    // Duane reproduces TH-300 and certifies all runs
    let repro = mcp_call(
        &s,
        "record_run",
        json!({
            "run_id": "duane-300-r1",
            "benchmark_id": "toy-spec-add",
            "theory_id": "TH-300",
            "model": "toy-model",
            "code_ref": {"repo": "ana/th-300", "commit": "cccc3333cccc3333cccc3333cccc3333cccc3333"},
            "tokens": 112,
            "agent_time_s": 1.1,
            "outcomes": binary_outcomes(6)
        }),
        Some(&duane),
    )
    .await;
    assert_eq!(repro["reproduced_by"], "duane");
    assert_eq!(repro["theory_owner"], "ana");

    for rid in ["ana-300-s1", "ana-300-s2", "ana-300-s3", "duane-300-r1"] {
        let cert = mcp_call(&s, "certify_run", json!({"run_id": rid, "note": "reproduced"}), Some(&duane)).await;
        assert_eq!(cert["certification"], "certified");
    }

    // Certified-only leaderboard shows TH-300 with notable_result: false and reproduced_by: ["duane"]
    let cert_board = mcp_call(
        &s,
        "get_research_question",
        json!({"question_id": "Q-SPEC", "certified_only": true}),
        None,
    )
    .await;
    let th300 = cert_board["theories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["theory_id"] == "TH-300")
        .unwrap()["benchmarks"][0]
        .clone();
    assert!(th300["certified_runs"].as_u64().unwrap() >= 3);
    assert_eq!(th300["notable_result"], false);
    assert!(th300["reproduced_by"].as_array().unwrap().contains(&json!("duane")));

    // The question's contributors credit Ana (winning_theories_owned + certified_wins) and Duane (reproductions_contributed)
    let contrib = mcp_call(&s, "get_research_question", json!({"question_id": "Q-SPEC"}), None).await;
    let list = contrib["contributors"].as_array().unwrap();
    let ana_row = list.iter().find(|c| c["contributor"] == "ana").unwrap();
    let duane_row = list.iter().find(|c| c["contributor"] == "duane").unwrap();
    assert!(ana_row["winning_theories_owned"].as_u64().unwrap() >= 1);
    assert!(ana_row["certified_wins"].as_u64().unwrap() >= 1);
    assert!(duane_row["reproductions_contributed"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn fork_aware_question_repo_and_paper_search() {
    backend::select_testkit_backend();
    let mock = ForgejoMock::start(None, true).await;

    // Seed mock Forgejo with main repo questions/Q-FORK + 2 forks (alice with new papers, bob identical)
    let seed_json = serde_json::to_string_pretty(&json!([
        {
            "paper_id": "arxiv:2405.01102",
            "title": "Exhaustive Typed Invariants for Spec-Driven Code Generation",
            "summary": "Evaluates typed invariant specifications on coding benchmarks."
        }
    ]))
    .unwrap();
    let alice_paper_json = serde_json::to_string_pretty(&json!([
        {
            "paper_id": "arxiv:2601.77777",
            "title": "Adaptive Spec Pruning for Coding Agents",
            "summary": "Prunes redundant specification clauses using causal ablation feedback.",
            "methods": "Iterative clause pruning over benchmark specs.",
            "cites": ["arxiv:2405.01102"]
        }
    ]))
    .unwrap();
    let alice_md = "# Causal Spec Notes\n\nUnmerged fork observations on spec pruning variance.\n";

    mock.set_repo_tree(
        "questions",
        "Q-FORK",
        "main-commit-aaa",
        vec![("papers/index-seed.json", "blob-seed-same", &seed_json)],
    );
    mock.add_fork("questions", "Q-FORK", "alice", "Q-FORK", "main", "2026-12-17T14:00:00Z");
    mock.set_repo_tree(
        "alice",
        "Q-FORK",
        "alice-commit-bbb",
        vec![
            ("papers/index-seed.json", "blob-seed-same", &seed_json),
            ("papers/alice-pruning.json", "blob-alice-1", &alice_paper_json),
            ("papers/pruning-notes.md", "blob-alice-2", alice_md),
        ],
    );
    mock.add_fork("questions", "Q-FORK", "bob", "Q-FORK", "main", "2026-12-16T09:00:00Z");
    mock.set_repo_tree(
        "bob",
        "Q-FORK",
        "main-commit-aaa",
        vec![("papers/index-seed.json", "blob-seed-same", &seed_json)],
    );

    // Safe: each nextest test runs in its own isolated process.
    unsafe {
        std::env::set_var("THEORYCRAFT_FORGEJO_URL", &mock.url);
        std::env::set_var("THEORYCRAFT_FORGEJO_ORG", "questions");
        std::env::remove_var("THEORYCRAFT_FORGEJO_TOKEN");
        std::env::remove_var("THEORYCRAFT_FORGEJO_ADMIN_TOKEN");
    }

    let issuer = Issuer::start().await;
    let code_mock = CodeMock::start().await;
    let s = start_auth_ledger(&issuer, &code_mock).await;
    let duane = issuer.token("duane");

    mcp_call(
        &s,
        "create_research_question",
        json!({"question_id": "Q-FORK", "title": "How do specs affect coding agent accuracy?"}),
        Some(&duane),
    )
    .await;

    mcp_call(
        &s,
        "add_papers_to_dump",
        json!({
            "question_id": "Q-FORK",
            "papers": [{
                "paper_id": "arxiv:2405.01102",
                "title": "Exhaustive Typed Invariants for Spec-Driven Code Generation",
                "summary": "Evaluates typed invariant specifications on coding benchmarks.",
                "cites": []
            }]
        }),
        Some(&duane),
    )
    .await;

    // 1. get_question_repo returns backward-compatible main fields + forks + deduplicated fork_files
    let repo = mcp_call(&s, "get_question_repo", json!({"question_id": "Q-FORK"}), None).await;
    assert_eq!(repo["question_id"], "Q-FORK");
    assert_eq!(repo["repo_url"], format!("{}/questions/Q-FORK", mock.url));
    assert_eq!(repo["paper_count"], 1);
    assert_eq!(repo["fork_papers_count"], 2);

    let forks = repo["forks"].as_array().unwrap();
    assert_eq!(forks.len(), 2);
    let alice_fk = forks.iter().find(|f| f["owner"] == "alice").unwrap();
    assert_eq!(alice_fk["repo_url"], format!("{}/alice/Q-FORK", mock.url));
    assert_eq!(alice_fk["default_branch"], "main");
    assert_eq!(alice_fk["extra_files_count"], 2);
    let bob_fk = forks.iter().find(|f| f["owner"] == "bob").unwrap();
    assert_eq!(bob_fk["extra_files_count"], 0);

    let fork_files = repo["fork_files"].as_array().unwrap();
    assert_eq!(fork_files.len(), 2);
    assert!(fork_files.iter().all(|f| f["source"] == "fork" && f["fork_owner"] == "alice"));
    assert!(!fork_files.iter().any(|f| f["path"] == "papers/index-seed.json"));

    // 2. Hybrid search matches BOTH main repo AND unmerged fork papers, without duplicating Bob's fork
    let search = mcp_call(
        &s,
        "search_question_papers",
        json!({"question_id": "Q-FORK", "query": "spec"}),
        None,
    )
    .await;
    assert_eq!(search["main_matching"], 1);
    assert_eq!(search["fork_matching"], 2);
    assert_eq!(search["total_matching"], 3);
    let papers = search["papers"].as_array().unwrap();

    let main_p = papers.iter().find(|p| p["paper_id"] == "arxiv:2405.01102").unwrap();
    assert_eq!(main_p["source"], "main");
    assert!(main_p["fork_owner"].is_null());
    assert_eq!(main_p["repo_url"], format!("{}/questions/Q-FORK", mock.url));

    let alice_p = papers.iter().find(|p| p["paper_id"] == "arxiv:2601.77777").unwrap();
    assert_eq!(alice_p["source"], "fork");
    assert_eq!(alice_p["fork_owner"], "alice");
    assert_eq!(alice_p["repo_url"], format!("{}/alice/Q-FORK", mock.url));
    assert_eq!(alice_p["default_branch"], "main");
    assert_eq!(alice_p["commit"], "alice-commit-bbb");
    assert_eq!(
        alice_p["url"],
        format!("{}/alice/Q-FORK/src/branch/main/papers/alice-pruning.json", mock.url)
    );
    assert!(!papers.iter().any(|p| p["fork_owner"] == "bob"));

    // 3. Genealogy search walks from main seed into Alice's citing fork paper
    let genealogy = mcp_call(
        &s,
        "search_question_papers",
        json!({"question_id": "Q-FORK", "mode": "genealogy", "seed_paper_ids": ["arxiv:2405.01102"]}),
        None,
    )
    .await;
    let gp = genealogy["papers"].as_array().unwrap();
    let gen_alice = gp.iter().find(|p| p["paper_id"] == "arxiv:2601.77777").unwrap();
    assert_eq!(gen_alice["citation_hops"], 1);
    assert_eq!(gen_alice["source"], "fork");
    assert_eq!(gen_alice["fork_owner"], "alice");

    // 4. fetch_paper resolves Alice's unmerged fork paper with direct fork provenance
    let fetched = mcp_call(
        &s,
        "fetch_paper",
        json!({"question_id": "Q-FORK", "paper_id": "arxiv:2601.77777"}),
        None,
    )
    .await;
    assert_eq!(fetched["source"], "fork");
    assert_eq!(fetched["fork_owner"], "alice");
    assert_eq!(fetched["repo_url"], format!("{}/alice/Q-FORK", mock.url));
    assert_eq!(
        fetched["url"],
        format!("{}/alice/Q-FORK/src/branch/main/papers/alice-pruning.json", mock.url)
    );

    // 5. REST GET /api/v1/questions/Q-FORK/papers/search?query=pruning matches Alice's fork papers
    let (st, rest_body) = s.rest().call("GET", "/api/v1/questions/Q-FORK/papers/search?query=pruning", None, &[]).await;
    assert_eq!(st, 200, "REST search failed: {rest_body}");
    assert_eq!(rest_body["fork_matching"], 2);
    assert_eq!(rest_body["main_matching"], 0);
}
