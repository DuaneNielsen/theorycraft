//! What the sim's unit cases do not reach of the run tools: their texts and parameters, a run that cites its question's
//! own repo, a run's progress to its end, and what recording a run does to the build of its benchmark. The cases
//! themselves are in sim_unit_cases.rs.
use std::collections::BTreeSet;

use emcp_ledger::builds::Build;
use emcp_ledger::db::LedgerDb;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_process.rs"]
mod sim_process;
#[path = "support/sim_server.rs"]
mod sim_server;
#[path = "support/sim_world.rs"]
mod sim_world;

use sim_process::Server;

const TOOLS: [&str; 29] = [
    "record_run", "append_run_outcomes", "complete_run", "report_run_progress", "get_run", "list_runs", "invalidate_runs",
    "rescore_run", "set_run_theory", "certify_run", "list_notable_results", "record_gate", "submit_theory", "attach_theory_log",
    "get_question_repo", "search_question_papers", "fetch_paper", "add_papers_to_dump", "get_repo_push_token", "get_token_usage",
    "record_reanalysis", "list_reanalyses", "whoami", "health", "list_repo_pull_requests",
    "get_pull_request", "merge_pull_request", "list_issues", "report_issue",
];

async fn world(n: u32) -> Server {
    let text = match n {
        2 => include_str!("fixtures/spec/2-creating-a-benchmark-and-its-controls.json"),
        7 => include_str!("fixtures/spec/7-collaborating-on-a-question-forgejo-paper-dump-shared-plan.json"),
        _ => include_str!("fixtures/spec/10-building-a-benchmark-when-the-agent-is-not-there.json"),
    };
    Server::start(&serde_json::from_str(text).unwrap()).await
}

/// A tool's doc (without the route it names at the end) and the names of its parameters, as the sim file has them.
fn in_the_sim(tool: &str) -> (String, BTreeSet<String>) {
    let sim = include_str!("../emcp-results.sim.js");
    let from = sim.find(&format!("\n    {tool}: {{\n      ")).unwrap_or_else(|| panic!("{tool} is not in the sim"));
    let line = |key: &str| {
        let key = format!("      {key}: ");
        let l = sim[from..].lines().find_map(|l| l.strip_prefix(&key)).unwrap();
        l.trim_end().trim_end_matches(',').to_string()
    };
    let doc = line("doc");
    let doc: String = match doc.strip_prefix('\'') {
        Some(d) => d.trim_end_matches('\'').replace("\\'", "'"),
        None => serde_json::from_str(&doc).unwrap(),
    };
    let doc = doc.rfind(" (REST: ").map_or(doc.as_str(), |at| &doc[..at]).to_string();
    let schema: Value = serde_json::from_str(&line("inputSchema")).unwrap_or_else(|e| panic!("{tool}: {e}"));
    (doc, schema["properties"].as_object().map(|p| p.keys().cloned().collect()).unwrap_or_default())
}

#[tokio::test]
async fn the_run_tools_say_what_the_sim_says_and_take_its_parameters() {
    let s = world(2).await;
    let answer = reqwest::Client::new()
        .post(s.url("/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .send().await.unwrap().text().await.unwrap();
    let answer: Value = serde_json::from_str(answer.lines().rev().find_map(|l| l.strip_prefix("data:")).unwrap_or(&answer)).unwrap();
    let listed = answer["result"]["tools"].as_array().unwrap();
    let mut wrong = Vec::new();
    for name in TOOLS {
        let Some(tool) = listed.iter().find(|t| t["name"] == name) else { wrong.push(format!("{name}: no such tool")); continue };
        let (doc, params) = in_the_sim(name);
        // the sim's own tools/list, and ours, end the text with the REST route (tests/sim_tool_list.rs compares that too)
        let says = tool["description"].as_str().unwrap().split(" (REST: ").next().unwrap();
        if says != doc {
            wrong.push(format!("{name}: says {says}\n  the sim: {doc}"));
        }
        let has: BTreeSet<String> = tool["inputSchema"]["properties"].as_object().map(|p| p.keys().cloned().collect()).unwrap_or_default();
        let missing: Vec<_> = params.difference(&has).collect();
        if !missing.is_empty() {
            wrong.push(format!("{name}: does not take {missing:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn outcomes() -> Value {
    json!([
        {"item_id": "a", "split": "visible", "category": "parser", "status": "passed"},
        {"item_id": "b", "split": "visible", "category": "parser", "status": "failed", "error": "expected 3, got 2"},
        {"item_id": "c", "split": "hidden", "category": "lint", "status": "failed", "error": "no output"},
    ])
}

#[tokio::test]
async fn a_run_may_cite_its_questions_own_repo_at_a_commit_the_ledger_recorded() {
    let s = world(7).await;
    let repo = s.call("kim", "get_question_repo", json!({"question_id": "Q-SPEC"})).await;
    let paper = json!({"question_id": "Q-SPEC", "papers": [{"paper_id": "arxiv:2609.00001", "title": "Runs in the open"}]});
    let added = s.call("kim", "add_papers_to_dump", paper).await;
    let commit = added["commit_sha"].as_str().or(added["last_commit"].as_str()).unwrap_or_else(|| panic!("{added}")).to_string();
    let run = |id: &str, repo: &Value, commit: &str, path: Option<&str>| {
        let mut b = json!({"run_id": id, "benchmark_id": "frontier-spec-ab", "model": "gemini-4-hydrogen-medium", "question": "Q-SPEC",
            "code_ref": {"repo": repo, "commit": commit}, "outcomes": outcomes()});
        if let Some(p) = path {
            b["code_ref"]["path"] = json!(p);
        }
        b
    };
    let r = s.call("kim", "record_run", run("own-repo-1", &repo["repo_url"], &commit, None)).await;
    assert_eq!((&r["applied"], &r["as"]), (&json!(true), &json!("kim")), "{r}");
    let r = s.call("kim", "record_run", run("own-repo-2", &json!("questions/Q-SPEC"), &commit, None)).await;
    assert_eq!(r["applied"], true, "{r}");
    // a path that leaves the repo is no path in it
    let r = s.call("kim", "record_run", run("own-repo-3", &repo["repo_url"], &commit, Some("../elsewhere"))).await;
    assert_eq!(r["code"], "code_not_found", "{r}");
    let r = s.call("kim", "record_run", run("own-repo-4", &repo["repo_url"], "0000000", None)).await;
    assert_eq!(r["code"], "code_not_found", "{r}");
}

#[tokio::test]
async fn a_running_run_reports_where_it_is_until_it_is_completed() {
    let s = world(2).await;
    let start = json!({"run_id": "live-1", "benchmark_id": "frontier-spec-ab", "model": "gemini-4-hydrogen-medium", "status": "running",
        "code_ref": {"repo": "kim/ctrl", "commit": "7d3a91e"}});
    let r = s.call("kim", "record_run", start).await;
    assert_eq!((&r["status"], &r["control"]), (&json!("running"), &json!(true)), "{r}");
    let r = s.call("kim", "report_run_progress", json!({"run_id": "live-1", "phase": "agent working", "items_done": 1, "outcomes": [{"item_id": "a", "status": "passed"}]})).await;
    assert_eq!((&r["phase"], &r["items_done"]), (&json!("agent working"), &json!(1)), "{r}");
    // what a report says is graded counts towards nothing
    assert_eq!(s.call("kim", "get_run", json!({"run_id": "live-1"})).await["outcome_count"], 0);
    // a report without a phase keeps the last one
    let r = s.call("kim", "report_run_progress", json!({"run_id": "live-1", "items_done": 2})).await;
    assert_eq!((&r["phase"], &r["items_done"]), (&json!("agent working"), &json!(2)), "{r}");

    s.call("kim", "append_run_outcomes", json!({"run_id": "live-1", "outcomes": outcomes()})).await;
    let done = s.call("kim", "complete_run", json!({"run_id": "live-1", "status": "ok"})).await;
    assert_eq!((&done["status"], &done["outcome_count"]), (&json!("ok"), &json!(3)), "{done}");
    let late = s.call("kim", "report_run_progress", json!({"run_id": "live-1", "items_done": 3})).await;
    assert_eq!((&late["code"], &late["details"]["status"]), (&json!("run_not_running"), &json!("ok")), "{late}");
    let unknown = s.ask(Some("kim"), "report_run_progress", json!({"run_id": "nope"})).await.unwrap_err();
    assert!(unknown.contains("unknown run_id: nope"), "{unknown}");
}

/// Moving a finished run to another theory leaves a record on the run: who, when, the theory before and why.
#[tokio::test]
async fn a_run_keeps_who_changed_its_theory_when_and_from_what() {
    let s = world(2).await;
    let run = async |id: &str| s.call("rae", "get_run", json!({"run_id": id})).await;
    let history = async |id: &str| -> Vec<Value> {
        let r = run(id).await;
        for h in r["theory_history"].as_array().into_iter().flatten() {
            assert!(h["changed_at"].as_str().unwrap().ends_with('Z'), "{h}");
        }
        r["theory_history"].as_array().into_iter().flatten().map(|h| json!([h["previous_theory_id"], h["theory_id"], h["changed_by"], h["reason"]])).collect()
    };
    let set = async |args: Value| s.ask(Some("rae"), "set_run_theory", args).await;

    let before = run("fs-th104-s3").await;
    assert_eq!((&before["theory_id"], before.get("theory_history")), (&json!("TH-104"), None), "{before}");
    let same = set(json!({"run_id": "fs-th104-s3", "theory_id": "TH-104", "reason": "no change"})).await.unwrap();
    assert_eq!(same["unchanged"], true, "{same}");
    assert!(set(json!({"run_id": "fs-th104-s3", "theory_id": "TH-094"})).await.is_err(), "another theory needs force");
    assert_eq!(run("fs-th104-s3").await, before, "neither call stores anything");

    set(json!({"run_id": "fs-th104-s3", "theory_id": "TH-094", "force": true, "reason": " It ran the prompt of TH-094 "})).await.unwrap();
    set(json!({"run_id": "fs-th104-s3", "theory_id": "TH-104", "force": true})).await.unwrap();
    assert_eq!(history("fs-th104-s3").await, [
        json!(["TH-104", "TH-094", "rae", "It ran the prompt of TH-094"]),
        json!(["TH-094", "TH-104", "rae", null]),
    ], "oldest first");
    let mut after = run("fs-th104-s3").await;
    after.as_object_mut().unwrap().remove("theory_history");
    assert_eq!(after, before, "nothing else about the run changed");

    // many runs at once: each run that changed keeps its own record, the others none
    for (id, theory) in [("loose-1", "TH-093"), ("loose-2", "TH-093"), ("settled", "TH-094")] {
        let made = s.call("rae", "record_run", json!({"run_id": id, "benchmark_id": "frontier-spec-ab", "arm": "LOOSE", "theory_id": theory, "model": "m-1",
            "status": "ok", "tags": {"question": "Q-SPEC"}, "code_ref": {"repo": "kim/ctrl", "commit": "7d3a91e"}, "outcomes": outcomes()})).await;
        assert_ne!(made["ok"], false, "{made}");
    }
    // as older runs are: recorded before a theory was required
    let db = LedgerDb::open(s.db_file()).unwrap();
    assert_eq!(db.db().execute("UPDATE runs SET theory_id = NULL WHERE run_id LIKE 'loose-%'", &[]).unwrap(), 2);
    let many = set(json!({"question_id": "Q-SPEC", "arm": "LOOSE", "theory_id": "TH-094", "reason": "They ran TH-094"})).await.unwrap();
    assert_eq!((&many["updated_count"], &many["unchanged_run_ids"]), (&json!(2), &json!(["settled"])), "{many}");
    for id in ["loose-1", "loose-2"] {
        assert_eq!(history(id).await, [json!([null, "TH-094", "rae", "They ran TH-094"])], "{id}");
    }
    assert!(run("settled").await.get("theory_history").is_none());

    // the older REST route for one run keeps the same record
    let patched: Value = reqwest::Client::new().patch(s.url("/api/v1/runs/loose-1")).bearer_auth(s.token("rae"))
        .json(&json!({"theory_id": "TH-104", "force": true, "reason": "It was TH-104 after all"})).send().await.unwrap().json().await.unwrap();
    assert_eq!(patched["applied"], true, "{patched}");
    assert_eq!(history("loose-1").await[1], json!(["TH-094", "TH-104", "rae", "It was TH-104 after all"]));
}

#[tokio::test]
async fn a_run_opens_with_its_failed_tests_and_other_outcomes_on_request() {
    let s = world(2).await;
    let run = json!({"run_id": "open-1", "benchmark_id": "frontier-spec-ab", "model": "gemini-4-hydrogen-medium",
        "code_ref": {"repo": "kim/ctrl", "commit": "7d3a91e"}, "outcomes": outcomes()});
    s.call("kim", "record_run", run.clone()).await;
    let listed = |r: &Value| -> Vec<String> { r["outcomes"].as_array().unwrap().iter().map(|o| o["item_id"].as_str().unwrap().to_string()).collect() };
    let r = s.call("kim", "get_run", json!({"run_id": "open-1"})).await;
    assert_eq!((&r["passed"], &r["failed"], listed(&r)), (&json!(1), &json!(2), vec!["b".to_string(), "c".to_string()]), "{r}");
    assert!(r.to_string().contains("expected 3, got 2"), "{r}");
    assert_eq!(listed(&s.call("kim", "get_run", json!({"run_id": "open-1", "status": "passed"})).await), ["a"]);
    assert_eq!(listed(&s.call("kim", "get_run", json!({"run_id": "open-1", "status": "all", "split": "visible"})).await), ["a", "b"]);
    assert_eq!(listed(&s.call("kim", "get_run", json!({"run_id": "open-1", "category": "lint"})).await), ["c"]);

    // the owner certified those outcomes: recorded again, the run is a new one to look at
    let certified = s.call("rae", "certify_run", json!({"run_id": "open-1"})).await;
    assert_eq!(certified["certification"], "certified", "{certified}");
    s.call("kim", "record_run", run).await;
    assert_eq!(s.run("open-1").await["certification"], "uncertified");
}

#[tokio::test]
async fn a_run_on_a_benchmark_with_a_build_is_labelled_and_is_a_sign_of_life() {
    let s = world(10).await;
    let build = |s: &Server| -> Build { LedgerDb::open(s.db_file()).unwrap().get_build("promql-fix").unwrap().unwrap() };
    let code = LedgerDb::open(s.db_file()).unwrap().benchmark_code_ref("promql-fix").unwrap().expect("promql-fix has code");
    let since = |b: &Build| b.agent.as_ref().map(|a| (a.by.clone(), a.last_seen.clone()));
    let before = since(&build(&s));
    let run = |id: &str, stage: &str| json!({"run_id": id, "benchmark_id": "promql-fix", "model": "gemini-4-hydrogen-medium", "status": "running",
        "tags": {"stage": stage}, "code_ref": {"repo": code.repo, "commit": code.commit}});

    // no question is asked of a build's runs
    let r = s.call("kim", "record_run", run("scored-1", "scored")).await;
    assert_eq!((&r["applied"], &r["below_standard"]), (&json!(true), &json!(true)), "{r}");
    assert!(["draft", "pilot_ready"].contains(&r["build_readiness"].as_str().unwrap()), "{r}");
    let after = since(&build(&s));
    assert_ne!(after, before);
    assert_eq!(after.as_ref().map(|(by, _)| by.as_str()), Some("kim"));

    let mut pilot = run("pilot-9", "pilot");
    pilot["model"] = json!(build(&s).pilot_model);
    let r = s.call("kim", "record_run", pilot).await;
    assert_eq!(r["below_standard"], false, "{r}");
    for (who, tool, args) in [
        ("ana", "report_run_progress", json!({"run_id": "pilot-9", "phase": "grading"})),
        ("ben", "complete_run", json!({"run_id": "pilot-9"})),
    ] {
        s.call(who, tool, args).await;
        assert_eq!(since(&build(&s)).unwrap().0, who, "{tool} is a sign of life");
    }
    // a benchmark without a build says nothing about one
    let s = world(2).await;
    let r = s.call("kim", "record_run", json!({"run_id": "plain-1", "benchmark_id": "frontier-spec-ab", "tags": {"stage": "scored"},
        "model": "gemini-4-hydrogen-medium", "code_ref": {"repo": "kim/ctrl", "commit": "7d3a91e"}})).await;
    assert!(r.get("build_readiness").is_none() && r.get("below_standard").is_none(), "{r}");
}
