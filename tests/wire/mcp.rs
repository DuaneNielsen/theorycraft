//! MCP at /mcp: protocol methods, resources, and every one of the shared tools.

use serde_json::{json, Value};

use crate::support::*;

const TOOLS: [&str; 10] = [
    "list_benchmarks", "list_theories", "update_benchmark", "record_run",
    "append_run_outcomes", "register_scorer", "create_benchmark_version", "attach_theory_log",
    "get_skill", "complete_run",
];

#[tokio::test]
async fn protocol_initialize_ping_notifications_and_unknown_method() {
    let env = Env::start().await;
    // initialize as the kit performed it on connect
    let info = env.server_info();
    assert_eq!(info["serverInfo"]["name"], "emcp-ledger");
    assert!(info["serverInfo"]["version"].is_string());
    assert!(info["capabilities"]["tools"].is_object());
    assert!(info["capabilities"]["resources"].is_object());
    // the server echoes the client's protocol version. The framework (rmcp) requires it to equal the
    // MCP-Protocol-Version header the kit sends (2025-11-25).
    let init_params = |v: &str| json!({"protocolVersion": v, "capabilities": {}, "clientInfo": {"name": "parity", "version": "1"}});
    let init = env.rpc("initialize", init_params("2025-11-25")).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(env.rpc("ping", json!({})).await["result"], json!({}));
    assert_rpc_error(&env.rpc("no/such", json!({})).await, -32601, "method not found: no/such");
    // a notification (no id) is accepted with an empty 202
    let r = env.post_mcp_notification(json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})).await;
    assert_eq!(r.status, 202);
}

#[tokio::test]
async fn tools_list_names_and_schemas() {
    let env = Env::start().await;
    let r = env.rpc("tools/list", json!({})).await;
    let tools = r["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    let mut want = TOOLS.to_vec();
    want.extend(["invalidate_runs", "record_gate"]);
    want.push("create_benchmark");
    want.extend(["submit_theory", "certify_run"]);
    // a running run says where it is
    want.push("report_run_progress");
    // multi-user step C: the caller's identity and what it owns
    want.push("whoami");
    // one benchmark by id, and the route index
    want.extend(["get_benchmark", "openapi"]);
    // the paged run list
    want.push("list_runs");
    // the read routes that were REST-only
    want.extend(["health", "list_scorers", "get_run"]);
    // which benchmark is hardest / most sensitive
    want.push("compare_benchmarks");
    // in-place run rescoring with preserved history
    want.push("rescore_run");
    // read-only token usage analytics
    want.push("get_token_usage");
    // native per-question experiment planner
    want.extend([
        "create_experiment_plan",
        "read_experiment_plan",
        "update_experiment_step",
        "complete_experiment_step",
        "amend_experiment_plan",
        "raise_plan_decision",
        "answer_plan_decision",
    ]);
    // multi-user collaboration: Forgejo paper dump and notable results
    want.extend([
        "get_question_repo",
        "search_question_papers",
        "fetch_paper",
        "add_papers_to_dump",
        "list_notable_results",
    ]);
    // per-user Forgejo push token provisioning, owner-gated PR review/merge & Forgejo issue reporting
    want.extend([
        "get_repo_push_token",
        "list_repo_pull_requests",
        "get_pull_request",
        "merge_pull_request",
        "list_issues",
        "report_issue",
    ]);
    // retrospective re-analyses of existing runs (strictly separate from controlled-wave verdicts)
    want.extend([
        "list_reanalyses",
        "record_reanalysis",
    ]);
    // research questions, and theories read across questions
    want.extend([
        "create_research_question",
        "search_research",
        "list_research_questions",
        "get_research_question",
        "update_research_question",
        "delete_research_question",
        "get_theory",
        "list_theories_without_evidence",
    ]);
    // lightweight in-place theory_id attribution on existing unattributed treatment runs
    want.push("set_run_theory");
    // benchmark builds
    want.push("read_benchmark_build");
    want.extend([
        "create_benchmark_build",
        "configure_benchmark_build",
        "set_build_activity",
        "submit_writeup",
        "record_build_evidence",
        "request_writeup_change",
        "accept_writeup",
        "ask_build_question",
        "answer_build_question",
        "waive_build_criterion",
    ]);
    // challenges to a benchmark
    want.extend(["challenge_benchmark", "answer_challenge", "withdraw_challenge", "list_challenges"]);
    want.push("star");
    // the inbox of a person's agent
    want.extend(["read_my_inbox", "take_topic", "leave_topic", "reply_in_app"]);
    // the review queues of a build
    want.extend(["read_review_queue", "submit_review", "hand_review_to_agent"]);
    want.sort();
    assert_eq!(names, want);
    for t in tools {
        assert!(t["description"].as_str().is_some_and(|d| !d.is_empty()), "{t}");
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
    }
    let rec = tools.iter().find(|t| t["name"] == "record_run").unwrap();
    assert_eq!(rec["inputSchema"]["required"], json!(["benchmark_id"]));
    // create_experiment_plan schema must expose replace, force, and override_reason matching the handler & refusal message
    let plan = tools.iter().find(|t| t["name"] == "create_experiment_plan").unwrap();
    let plan_props = &plan["inputSchema"]["properties"];
    assert_eq!(plan_props["replace"]["type"], "boolean", "{plan}");
    assert_eq!(plan_props["force"]["type"], "boolean", "{plan}");
    assert!(
        plan_props["override_reason"]["type"] == "string"
            || plan_props["override_reason"]["type"].as_array().is_some_and(|a| a.iter().any(|v| v == "string")),
        "override_reason must allow string: {plan}"
    );
    for field in ["replace", "force", "override_reason", "arm_theories"] {
        assert!(
            plan_props[field]["description"].as_str().is_some_and(|d| !d.is_empty()),
            "create_experiment_plan.{field} must have a non-empty description: {plan}"
        );
    }
    // Both create_experiment_plan and amend_experiment_plan must expose arm_theories in tools/list schemas & descriptions (#11464)
    for tool_name in ["create_experiment_plan", "amend_experiment_plan"] {
        let tool = tools.iter().find(|t| t["name"] == tool_name).unwrap();
        let desc = tool["description"].as_str().unwrap_or("");
        assert!(desc.contains("arm_theories"), "{tool_name} description must mention arm_theories: {desc}");
        let arm_theories = &tool["inputSchema"]["properties"]["arm_theories"];
        assert_eq!(arm_theories["type"], "object", "{tool_name}.arm_theories must be an object: {tool}");
        assert_eq!(
            arm_theories["additionalProperties"]["type"], "string",
            "{tool_name}.arm_theories must map arm name -> theory_id string: {tool}"
        );
        assert!(
            arm_theories["description"].as_str().is_some_and(|d| !d.is_empty()),
            "{tool_name}.arm_theories must have a non-empty description: {tool}"
        );
    }
    // create_benchmark points to list_scorers for the scorers a class allows (the sim's text); the configure-benchmark skill and docs/errors.md name them (skills.rs tests)
    let bench = tools.iter().find(|t| t["name"] == "create_benchmark").unwrap();
    for field in ["official_scorer", "measurement_class"] {
        let desc = bench["inputSchema"]["properties"][field]["description"].as_str().unwrap_or("");
        assert!(desc.contains("list_scorers"), "create_benchmark.{field} description lacks valid scorer hint: {desc}");
    }
}

#[tokio::test]
async fn create_experiment_plan_mcp_force_override_round_trip() {
    let env = Env::start().await;
    let qid = format!("Q{}", &uniq("")[..6].to_uppercase());
    env.tool_ok("create_research_question", json!({
        "question_id": qid,
        "title": "Plan force override MCP test",
        "question": "Does create_experiment_plan accept force and override_reason over MCP?"
    })).await;
    env.tool_ok("create_experiment_plan", json!({
        "question_id": qid,
        "playbook": "calibration-only",
        "subjects_tbd": true
    })).await;
    let frame_node = format!("{qid}-FRAME");
    env.tool_ok("complete_experiment_step", json!({
        "question_id": qid,
        "node_id": frame_node,
        "outcome_note": "framed",
        "outcome": "passed"
    })).await;
    // Replacing a plan with completed steps without force=true is refused with a message naming force and override_reason
    let blocked = env.tool("create_experiment_plan", json!({
        "question_id": qid,
        "playbook": "calibration-only",
        "subjects_tbd": true,
        "replace": true
    })).await;
    assert!(blocked.is_error, "expected conflict replacing plan with completed steps: {}", blocked.text);
    assert!(blocked.text.contains("force=true") && blocked.text.contains("override_reason"), "{}", blocked.text);
    // Passing force=true and override_reason succeeds over MCP
    let replaced = env.tool_ok("create_experiment_plan", json!({
        "question_id": qid,
        "playbook": "calibration-only",
        "subjects_tbd": true,
        "replace": true,
        "force": true,
        "override_reason": "resetting plan after framing revision"
    })).await;
    assert_eq!(replaced["question_id"], qid);
}

#[tokio::test]
async fn experiment_plan_arm_theories_mcp_round_trip() {
    let env = Env::start().await;
    let suffix = &uniq("")[..6].to_uppercase();
    let qid = format!("Q{suffix}");
    let bm = format!("bm-arm-{suffix}").to_lowercase();
    let th1 = format!("TH-{suffix}1");
    let th2 = format!("TH-{suffix}2");

    env.tool_ok("create_benchmark", json!({
        "benchmark_id": bm,
        "type": "spec_fidelity",
        "version": "v1",
        "official_scorer": "overall_pass_rate",
        "official_scorer_direction": "higher",
        "measurement_class": "binary_battery",
        "description": "MCP arm_theories round-trip benchmark"
    })).await;
    env.tool_ok("create_research_question", json!({
        "question_id": qid,
        "title": "MCP arm_theories round-trip",
        "question": "Do create_experiment_plan and amend_experiment_plan accept arm_theories over MCP?"
    })).await;
    env.tool_ok("submit_theory", json!({
        "theory_id": th1,
        "name": "Theory H1",
        "hypothesis": "H1 improves pass rate on the benchmark",
        "question_id": qid
    })).await;
    env.tool_ok("submit_theory", json!({
        "theory_id": th2,
        "name": "Theory H2",
        "hypothesis": "H2 improves pass rate on the benchmark",
        "question_id": qid
    })).await;
    env.tool_ok("update_research_question", json!({
        "question_id": qid,
        "benchmark_ids": [bm],
        "theory_ids": [th1, th2]
    })).await;

    // 1. Pass arm_theories directly on create_experiment_plan over MCP
    let created = env.tool_ok("create_experiment_plan", json!({
        "question_id": qid,
        "playbook": "wave-only",
        "wave": "w1",
        "benchmarks": [bm],
        "model": "claude-sonnet",
        "arms": ["CONTROL", "H1", "H2"],
        "arm_theories": { "H1": th1 },
        "n": 2
    })).await;
    assert_eq!(created["ok"], true);
    let created = env.tool_ok("read_experiment_plan", json!({"question_id": qid, "detail": "full"})).await;
    let u1 = created["untested_theories"].as_array().unwrap();
    let t1 = u1.iter().find(|x| x["theory_id"] == th1).unwrap();
    let t2 = u1.iter().find(|x| x["theory_id"] == th2).unwrap();
    assert_eq!(t1["has_plan_target"], true, "H1->th1 must be bound via create_experiment_plan: {created}");
    assert_eq!(t2["has_plan_target"], false, "th2 not yet bound: {created}");

    // 2. Bind H2 -> th2 via amend_experiment_plan over MCP
    let amended = env.tool_ok("amend_experiment_plan", json!({
        "question_id": qid,
        "reason": "bind H2 to registered theory via MCP",
        "arm_theories": { "H2": th2 }
    })).await;
    assert_eq!(amended["ok"], true);
    let amended = env.tool_ok("read_experiment_plan", json!({"question_id": qid, "detail": "full"})).await;
    let u2 = amended["untested_theories"].as_array().unwrap();
    let t1_after = u2.iter().find(|x| x["theory_id"] == th1).unwrap();
    let t2_after = u2.iter().find(|x| x["theory_id"] == th2).unwrap();
    assert_eq!(t1_after["has_plan_target"], true, "th1 stays bound: {amended}");
    assert_eq!(t2_after["has_plan_target"], true, "H2->th2 must be bound via amend_experiment_plan: {amended}");
}

/// Whoever goes for the runs or for a scorer is told that another scorer's ranking is one call, not a job to do by hand.
#[tokio::test]
async fn the_ranking_by_another_scorer_is_named_where_one_would_look() {
    let env = Env::start().await;
    let l = env.rpc("tools/list", json!({})).await;
    let tools = l["result"]["tools"].as_array().unwrap();
    let mut texts: Vec<(&str, String)> = ["get_benchmark", "list_scorers", "list_runs"]
        .map(|name| (name, tools.iter().find(|t| t["name"] == name).unwrap()["description"].as_str().unwrap().to_string()))
        .to_vec();
    let r = env.rpc("resources/read", json!({"uri": "skill://build-scorer/SKILL.md"})).await;
    let skill = r["result"]["contents"][0]["text"].as_str().unwrap();
    texts.push(("build-scorer", skill.lines().find(|l| l.starts_with("description:")).unwrap().to_string()));
    for (name, text) in texts {
        assert!(text.contains("get_benchmark") || name == "get_benchmark", "{name}: {text}");
        assert!(text.contains("scorer_id") && text.contains("saved") || name == "list_scorers" && text.contains("scorer_id"), "{name}: {text}");
    }
}

#[tokio::test]
async fn resources_list_and_read_skills() {
    let env = Env::start().await;
    let l = env.rpc("resources/list", json!({})).await;
    let res = l["result"]["resources"].as_array().unwrap();
    let uris: Vec<&str> = res.iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(uris[..11], [
        "skill://benchmark-calibration/SKILL.md",
        "skill://build-benchmark/SKILL.md",
        "skill://build-scorer/SKILL.md",
        "skill://collaborate/SKILL.md",
        "skill://configure-benchmark/SKILL.md",
        "skill://coordinator/SKILL.md",
        "skill://integrate-runner/SKILL.md",
        "skill://issue/SKILL.md",
        "skill://question/SKILL.md",
        "skill://submitting-runs/SKILL.md",
        "skill://watch-events/SKILL.md",
    ]);
    assert_eq!(res[0]["mimeType"], "text/markdown");

    let r = env.rpc("resources/read", json!({"uri": "skill://integrate-runner/SKILL.md"})).await;
    let c = &r["result"]["contents"][0];
    assert_eq!(c["uri"], "skill://integrate-runner/SKILL.md");
    assert_eq!(c["mimeType"], "text/markdown");
    assert!(c["text"].as_str().unwrap().contains("POST /api/v1/runs"));
    let r = env.rpc("resources/read", json!({"uri": "skill://build-scorer/SKILL.md"})).await;
    assert!(r["result"]["contents"][0]["text"].as_str().unwrap().contains("--describe"));
    let r = env.rpc("resources/read", json!({"uri": "skill://configure-benchmark/SKILL.md"})).await;
    assert!(r["result"]["contents"][0]["text"].as_str().unwrap().contains("N_req"));

    assert_rpc_error(&env.rpc("resources/read", json!({"uri": "skill://nope/SKILL.md"})).await, -32602, "unknown resource uri");
}

/// The endpoint catalog is the third MCP resource, `emcp://openapi` (application/json).
#[tokio::test]
async fn resources_openapi_catalog() {
    let env = Env::start().await;
    {
        let l = env.rpc("resources/list", json!({})).await;
        let res = l["result"]["resources"].as_array().unwrap();
        let uris: Vec<&str> = res.iter().map(|r| r["uri"].as_str().unwrap()).collect();
        assert_eq!(
            uris,
            [
                "skill://benchmark-calibration/SKILL.md",
                "skill://build-benchmark/SKILL.md",
                "skill://build-scorer/SKILL.md",
                "skill://collaborate/SKILL.md",
                "skill://configure-benchmark/SKILL.md",
                "skill://coordinator/SKILL.md",
                "skill://integrate-runner/SKILL.md",
                "skill://issue/SKILL.md",
                "skill://question/SKILL.md",
                "skill://submitting-runs/SKILL.md",
                "skill://watch-events/SKILL.md",
                "emcp://openapi"
            ]
        );
        assert_eq!(res[11]["mimeType"], "application/json");

        // the openapi catalog lists every REST endpoint
        let r = env.rpc("resources/read", json!({"uri": "emcp://openapi"})).await;
        let spec: Value = serde_json::from_str(r["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        let want = [
            ("GET", "/api/v1/health"), ("GET", "/api/v1/events"), ("GET", "/api/v1/benchmarks"), ("POST", "/api/v1/benchmarks"),
            ("PATCH", "/api/v1/benchmarks/:id/status"), ("POST", "/api/v1/benchmarks/:id/versions"),
            ("GET", "/api/v1/benchmarks/:id/rerun-candidates"), ("GET", "/api/v1/controls"), ("POST", "/api/v1/runs"),
            ("GET", "/api/v1/runs"), ("POST", "/api/v1/runs/:run_id/outcomes"), ("GET", "/api/v1/runs/:run_id/outcomes"),
            ("PATCH", "/api/v1/runs/:run_id/complete"), ("PATCH", "/api/v1/benchmarks/:id/delta-min"),
            ("GET", "/api/v1/theories/:id/rule-advice"), ("POST", "/api/v1/theories"), ("POST", "/api/v1/runs/invalidate"),
            ("PATCH", "/api/v1/runs/:run_id/evidence"), ("PATCH", "/api/v1/runs/:run_id/status"),
            ("POST", "/api/v1/benchmarks/:id/scorers"), ("POST", "/api/v1/benchmarks/:id/score"),
            ("PATCH", "/api/v1/benchmarks/:id/official-scorer"), ("GET", "/api/v1/leaderboard/top"), ("GET", "/api/v1/theories"),
            ("GET", "/api/v1/theories/:id/confidence"), ("POST", "/api/v1/theories/:id/logs"), ("GET", "/api/v1/theories/:id/results"),
        ];
        // the framework serves the route index generated from its router (OpenAPI paths, {param} patterns)
        let paths = spec["paths"].as_object().unwrap();
        for (m, p) in want.into_iter().chain([("GET", "/api/v1/benchmarks/:id"), ("GET", "/api/v1/whoami"), ("GET", "/api/v1/openapi")]) {
            let p = p.replace("/benchmarks/:id", "/benchmarks/{benchmark_id}").replace("/theories/:id", "/theories/{theory_id}").replace(":run_id", "{run_id}");
            assert!(paths.get(&p).and_then(|o| o.get(m.to_ascii_lowercase())).is_some(), "route index lacks {m} {p}");
        }
    }
}

#[tokio::test]
async fn tool_result_envelope_and_errors() {
    let env = Env::start().await;
    let r = env.tool("list_benchmarks", json!({})).await;
    assert!(!r.is_error);
    // text content is the pretty-printed structuredContent
    let parsed: Value = serde_json::from_str(&r.text).unwrap();
    assert_eq!(parsed, r.structured);
    assert!(r.structured["benchmarks"].is_array());

    assert_tool_error(&env.tool("no_such_tool", json!({})).await, "unknown tool: no_such_tool");
    assert_tool_error(&env.tool("get_theory", json!({})).await, "theory_id");
    assert_tool_error(&env.tool("get_skill", json!({"name": "nope"})).await, "unknown skill: nope");
    assert_tool_error(&env.tool("record_run", json!({"arm": "CONTROL"})).await, "json error");
    assert_tool_error(&env.tool("get_theory", json!({"theory_id": "nope-th"})).await, "unknown theory");
    // arguments omitted entirely
    let r = env.rpc("tools/call", json!({"name": "list_theories"})).await;
    assert_eq!(r["result"]["isError"], false);
}

#[tokio::test]
async fn every_tool_round_trip() {
    let env = Env::start().await;
    let (bm, th, model) = (uniq("bm"), uniq("th"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &th).await;
    let (_, treat) = seed_gain_cell(&env, &bm, &model, &tid, &bm).await;

    // list_benchmarks / list_theories match REST
    let l = env.tool_ok("list_benchmarks", json!({"limit": 1000})).await;
    assert!(find(&l["benchmarks"], "benchmark_id", &bm).is_some());
    let rest = env.get("/api/v1/benchmarks?type=spec_fidelity").await.expect(200);
    // the tool's row is the REST row without the fields only the web app reads
    let (row, whole) = (find(&l["benchmarks"], "benchmark_id", &bm).unwrap(), find(&rest["benchmarks"], "benchmark_id", &bm).unwrap());
    for (k, v) in row.as_object().unwrap() {
        assert_eq!(v, &whole[k], "{k}");
    }
    let l = env.tool_ok("list_theories", json!({"status": "testing"})).await;
    assert!(find(&l["theories"], "theory_id", &tid).is_some());

    // reads
    let th = env.tool_ok("get_theory", json!({"theory_id": tid, "model": model})).await;
    assert_eq!(th["settled_on"][0]["benchmark_id"], bm.as_str(), "{th}");
    let one = env.tool_ok("get_benchmark", json!({"benchmark_id": bm, "model": model})).await;
    assert_eq!((one["baseline"][0]["model"].as_str(), one["baseline"][0]["n_ok"].as_u64()), (Some(model.as_str()), Some(4)), "{one}");
    // GET /api/v1/controls keeps the per-model shape for the viewer.
    let ctl = env.get(&format!("/api/v1/benchmarks/{bm}/controls?model={model}")).await.expect(200);
    assert_eq!((ctl["models"][0]["model"].as_str(), ctl["models"][0]["n_ok"].as_u64()), (Some(model.as_str()), Some(4)), "{ctl}");
    let old = env.get(&format!("/api/v1/controls?model={model}&benchmark_id={bm}")).await.expect(200);
    assert_eq!(old["controls"][0]["n_ok"], 4);
    let q = env.tool_ok("get_run", json!({"run_id": treat[0]})).await;
    assert_eq!(q["total_matching"], 2);

    // writes: record_run (auto id), append, query
    let rid = uniq("mcp-run");
    let rec = env.tool_ok("record_run", json!({"tags":{"question":"Q1"}, "run_id": rid, "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "running"})).await;
    assert_eq!(rec["run_id"], rid.as_str());
    assert_eq!(rec["event_emitted"], "run.started");
    let auto = env.tool_ok("record_run", json!({"tags":{"question":"Q1"}, "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok"})).await;
    assert!(auto["run_id"].as_str().unwrap().starts_with("run-"), "{auto}");
    let app = env.tool_ok("append_run_outcomes", json!({"run_id": rid, "outcomes": [{"item_id": "a", "status": "passed"}]})).await;
    assert_eq!(app["appended"], 1);
    assert_eq!(app["total_outcomes"], 1);

    // scorers
    let reg = env.tool_ok("register_scorer", json!({"benchmark_id": bm, "scorer_id": "jeffreys_net_bits"})).await;
    assert!(find(&reg["scorers"], "scorer_id", "jeffreys_net_bits").is_some(), "{reg}");
    let no = env.tool("register_scorer", json!({"benchmark_id": bm, "scorer_id": "nope_plugin"})).await;
    assert_eq!(no.structured["code"], "SCORER_PLUGIN_UNKNOWN", "{}", no.text);
    let before = env.get(&format!("/api/v1/benchmarks/{bm}")).await.expect(200)["official_scorer"].clone();
    env.tool_ok("get_benchmark", json!({"benchmark_id": bm, "scorer_id": "jeffreys_net_bits", "model": model})).await;
    assert_eq!(env.get(&format!("/api/v1/benchmarks/{bm}")).await.expect(200)["official_scorer"], before, "a preview changes nothing");
    env.tool_ok("update_benchmark", json!({"benchmark_id": bm, "official_scorer": "jeffreys_net_bits", "reason": "bits"})).await;
    assert_eq!(env.get(&format!("/api/v1/benchmarks/{bm}")).await.expect(200)["official_scorer"], "jeffreys_net_bits");

    // benchmark lifecycle
    assert_tool_error(&env.tool("update_benchmark", json!({"benchmark_id": bm, "status": "quarantined", "reason": ""})).await, "reason is required");
    let st = env.tool_ok("update_benchmark", json!({"benchmark_id": bm, "status": "quarantined", "reason": "wall"})).await;
    assert_eq!(st["status"], "quarantined");
    let v2 = env.tool_ok("create_benchmark_version", json!({"benchmark_id": bm, "version": "v2", "reason": "fix"})).await;
    assert_eq!(v2["current_version"], "v2");
    let rr = env.get(&format!("/api/v1/benchmarks/{bm}/rerun-candidates?from_version=v1&model={model}")).await.expect(200);
    assert_eq!(rr["from_version"], "v1");
    assert_eq!(rr["target_version"], "v2");

    // theory tools
    let log = env.tool_ok("attach_theory_log", json!({"theory_id": tid, "kind": "note", "author": "me", "run_ids": treat, "body": "hello"})).await;
    assert!(log.is_object());
    let res = env.tool_ok("get_theory", json!({"theory_id": tid, "model": model})).await;
    assert_eq!(res["theory_id"], tid.as_str());
    assert_eq!(res["logs"].as_array().unwrap().len(), 1);
    // Retired set_theory_benchmarks is hidden from MCP tools/list (#11460), while the legacy REST route still returns its deprecation notice.
    let tools_list = env.rpc("tools/list", json!({})).await;
    let tool_names: Vec<&str> = tools_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!tool_names.contains(&"set_theory_benchmarks"), "retired set_theory_benchmarks must be absent from MCP tools/list");
    let map = env.put(&format!("/api/v1/theories/{tid}/benchmarks"), json!({"benchmark_ids": [bm]})).await;
    assert_eq!(map.status, 200);
    assert_eq!(map.body["applied"], json!(false));
    assert_eq!(map.body["deprecated"], json!(true));

    // skills
    for (name, needle) in [("integrate-runner", "POST /api/v1/runs"), ("build-scorer", "--describe"), ("build-benchmark", "read_benchmark_build"), ("configure-benchmark", "PATCH /api/v1/benchmarks/{benchmark_id}")] {
        let s = env.tool_ok("get_skill", json!({"name": name})).await;
        assert_eq!(s["name"], name);
        assert_eq!(s["uri"], format!("skill://{name}/SKILL.md"));
        assert!(s["summary"].as_str().unwrap().len() > 10);
        assert!(s["body"].as_str().unwrap().contains(needle));
    }
}
