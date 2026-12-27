//! Native per-question experiment planner over REST, MCP, SSE, and multi-user auth.
//! Run with: `cargo nextest run --test v2_planner`.
use std::path::PathBuf;
use std::time::Duration;

use emcp_testkit::{TestConfig, TestServer};
use futures::StreamExt;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/code_mock.rs"]
mod code_mock;
#[path = "support/issuer.rs"]
mod issuer;
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn open_ledger() -> TestServer {
    backend::select_testkit_backend();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn auth_ledger(issuer: &Issuer) -> TestServer {
    backend::select_testkit_backend();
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

async fn mcp_call(s: &TestServer, tool: &str, args: Value, token: Option<&str>) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let r = req
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let body = serde_json::from_str(&text)
        .or_else(|_| {
            text.lines()
                .find_map(|l| l.strip_prefix("data: "))
                .ok_or(())
                .and_then(|d| serde_json::from_str(d).map_err(|_| ()))
        })
        .unwrap_or(json!({"raw": text}));
    (status, body)
}

fn mcp_result_json(body: &Value) -> Value {
    let text = body["result"]["content"][0]["text"].as_str().expect("mcp text content");
    serde_json::from_str(text).expect("json tool output")
}

async fn mint_token(s: &TestServer, jwt: &str, label: &str) -> String {
    let (status, body) = mcp_call(s, "create_api_token", json!({"label": label}), Some(jwt)).await;
    assert_eq!(status, 200, "create_api_token: {body}");
    mcp_result_json(&body)["token"].as_str().expect("api token").to_string()
}

async fn whole_plan(s: &TestServer, q: &str) -> Value {
    let (st, body) = mcp_call(s, "read_experiment_plan", json!({"question_id": q, "detail": "full"}), None).await;
    assert_eq!(st, 200);
    mcp_result_json(&body)
}

#[tokio::test]
async fn planner_full_lifecycle_rest_mcp_and_sse() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();

    // Seed benchmark, question, and theory over REST.
    let r = http
        .post(format!("{}/api/v1/benchmarks", s.base_url))
        .json(&json!({
            "benchmark_id": "toy-add",
            "type": "spec_fidelity",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "measurement_class": "binary_battery"
        }))
        .send()
        .await
        .unwrap();
    let st = r.status();
    let body = r.text().await.unwrap();
    assert_eq!(st, 201, "create_benchmark: {body}");

    let r = http
        .post(format!("{}/api/v1/questions", s.base_url))
        .json(&json!({
            "question_id": "Q1",
            "title": "Does 1+1=2?",
            "question": "Toy arithmetic benchmark test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .put(format!("{}/api/v1/questions/Q1/links", s.base_url))
        .json(&json!({"benchmark_ids": ["toy-add"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Subscribe to SSE filtered by ?question_id=Q1 before mutating plan.
    let sse_resp = http
        .get(format!("{}/api/v1/events?question_id=Q1", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), 200);
    let mut stream = sse_resp.bytes_stream();

    // 1. Create plan over REST.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan", s.base_url))
        .json(&json!({
            "playbook": "standard-research-loop-v1",
            "wave": "q1w1",
            "benchmarks": ["toy-add"],
            "model": "toy-model",
            "arms": ["CONTROL", "TH-001"],
            "n": 1,
            "calibration_n": 1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let created: Value = r.json().await.unwrap();
    assert_eq!(created["question_id"], "Q1");
    assert_eq!(created["steps"].as_array().unwrap().len(), 11);
    assert_eq!(created["steps"][0], "1. Frame the question (now)");
    assert_eq!(created["task"]["step"], "Step 1 of 11: Frame the question");

    // 2. The web app's GET has the whole plan and the task; the tool has the task, or the whole plan on request.
    let get = |path: &str| http.get(format!("{}/api/v1/questions/Q1/{path}", s.base_url)).send();
    let rest: Value = get("plan").await.unwrap().json().await.unwrap();
    assert_eq!(rest["nodes"].as_array().unwrap().len(), 11);
    assert_eq!(rest["summary"]["ready_nodes"], json!(["Q1-FRAME"]));
    assert_eq!((&rest["task"], &rest["turn"]), (&created["task"], &json!("agent")));
    let (_, body) = mcp_call(&s, "read_experiment_plan", json!({"question_id": "Q1"}), None).await;
    let brief = mcp_result_json(&body);
    assert_eq!(brief["task"], created["task"]);
    assert!(brief.get("nodes").is_none(), "{brief}");
    let (_, body) = mcp_call(&s, "read_experiment_plan", json!({"question_id": "Q1", "detail": "full"}), None).await;
    let full = mcp_result_json(&body);
    assert_eq!(full["nodes"], rest["nodes"]);
    assert_eq!(full["task"], brief["task"], "the whole plan carries the task in hand too");
    let (_, body) = mcp_call(&s, "read_experiment_plan", json!({"question_id": "Q1", "detail": "full", "wave": "q1w1"}), None).await;
    let of_wave = mcp_result_json(&body);
    assert!(of_wave["nodes"].as_array().unwrap().iter().all(|n| n["wave"] == "q1w1"), "{of_wave}");
    assert_eq!(of_wave["task"], brief["task"], "the task is the plan's, whichever wave is read");
    let next: Value = get("plan/next").await.unwrap().json().await.unwrap();
    assert_eq!(next["ready"][0]["node_id"], "Q1-FRAME");

    // 3. Update & complete FRAME over MCP.
    let (st, _) = mcp_call(
        &s,
        "update_experiment_step",
        json!({"question_id": "Q1", "node_id": "Q1-FRAME", "status": "in_progress"}),
        None,
    )
    .await;
    assert_eq!(st, 200);

    let (st, body) = mcp_call(
        &s,
        "complete_experiment_step",
        json!({"question_id": "Q1", "node_id": "Q1-FRAME", "outcome_note": "baseline set"}),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let receipt = mcp_result_json(&body);
    assert_eq!(receipt["completed"], "Q1-FRAME");
    assert_eq!(receipt["now_at"], "Step 2 of 11: Calibrate the baseline");
    assert_eq!(receipt["next_task"]["step"], "Step 2 of 11: Calibrate the baseline, task 1 of 3");

    // 4. Record a running CONTROL run, then complete it -> triggers plan.target_reached on Q1-CALIB.
    let r = http
        .post(format!("{}/api/v1/runs", s.base_url))
        .json(&json!({
            "run_id": "RUN-TOY-CTRL-1",
            "benchmark_id": "toy-add",
            "benchmark_rev": "v1",
            "arm": "CONTROL",
            "model": "toy-model",
            "status": "running",
            "tags": {"question": "Q1", "stage": "scored", "task_subset": "all"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .patch(format!("{}/api/v1/runs/RUN-TOY-CTRL-1/complete", s.base_url))
        .json(&json!({"status": "ok", "tokens": 100, "agent_time_s": 0.5}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // 5. Raise & answer a decision checkpoint.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions", s.base_url))
        .json(&json!({
            "decision_id": "Q1-DEC-1",
            "node_id": "Q1W1-PILOT-GATE",
            "question_text": "Approve wave 1?",
            "options": [
                {"key": "approve", "label": "Approve", "text": "Launch scored wave"},
                {"key": "hold", "label": "Hold", "text": "Wait"}
            ],
            "recommended": "approve"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions/Q1-DEC-1/answer", s.base_url))
        .json(&json!({"answer_key": "approve", "answer_note": "ship it"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let ans: Value = r.json().await.unwrap();
    assert_eq!(ans["answer_key"], "approve");

    // 6. Amend plan to append a wave for a registered theory.
    let r = http
        .post(format!("{}/api/v1/theories/submit", s.base_url))
        .json(&json!({"theory_id": "TH-001", "name": "Carry", "hypothesis": "Writing the carry raises the pass rate", "question_id": "Q1"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/amend", s.base_url))
        .json(&json!({
            "reason": "Launch follow-up wave 2",
            "add_wave": "q1w2",
            "theory_id": "TH-001",
            "benchmark_id": "toy-add",
            "model": "toy-model",
            "n": 2
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let amended: Value = r.json().await.unwrap();
    assert_eq!(amended["revision"], 4, "started, completed and amended since it was made");
    let added: Vec<&Value> = amended["added_nodes"].as_array().unwrap().iter().map(|n| &n["node_id"]).collect();
    assert_eq!(added, ["Q1W2-PREP", "Q1W2-SMOKE", "Q1W2-BATCH", "Q1W2-ANALYSE"]);

    // 7. Collect SSE chunks and confirm plan.updated, plan.target_reached, and plan.decision_answered arrived.
    let mut buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                if buf.contains("plan.updated")
                    && buf.contains("plan.target_reached")
                    && buf.contains("plan.decision_answered")
                {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(buf.contains("plan.updated"), "missing plan.updated in SSE: {buf}");
    assert!(buf.contains("plan.target_reached"), "missing plan.target_reached in SSE: {buf}");
    assert!(buf.contains("plan.decision_answered"), "missing plan.decision_answered in SSE: {buf}");
}

#[tokio::test]
async fn planner_auth_runner_token_and_jwt_only_decision_answer() {
    let issuer = Issuer::start().await;
    let s = auth_ledger(&issuer).await;
    let http = reqwest::Client::new();

    let alice_jwt = issuer.token("alice");
    let bob_jwt = issuer.token("bob");

    // Alice creates Q1.
    let r = http
        .post(format!("{}/api/v1/questions", s.base_url))
        .bearer_auth(&alice_jwt)
        .json(&json!({"question_id": "Q1", "title": "Alice Q1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // Mint runner tokens for Alice and Bob.
    let alice_pat = mint_token(&s, &alice_jwt, "alice-runner").await;
    let bob_pat = mint_token(&s, &bob_jwt, "bob-runner").await;

    // Bob's runner token is refused 403 RUNNER_TOKEN_FORBIDDEN on Alice's Q1.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan", s.base_url))
        .bearer_auth(&bob_pat)
        .json(&json!({"playbook": "calibration-only", "benchmarks": ["toy-add"], "model": "m1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["code"], "RUNNER_TOKEN_FORBIDDEN");

    // Alice's runner token CAN create the plan and raise a decision on Alice's Q1.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan", s.base_url))
        .bearer_auth(&alice_pat)
        .json(&json!({"playbook": "calibration-only", "benchmarks": ["toy-add"], "model": "m1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions", s.base_url))
        .bearer_auth(&alice_pat)
        .json(&json!({
            "decision_id": "Q1-DEC-1",
            "node_id": "Q1-CALIB",
            "question_text": "Approve?",
            "options": [{"key": "yes", "label": "Yes", "text": "Proceed"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // Alice's runner token CANNOT answer a human decision (JWT-only!).
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions/Q1-DEC-1/answer", s.base_url))
        .bearer_auth(&alice_pat)
        .json(&json!({"answer_key": "yes"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["code"], "RUNNER_TOKEN_FORBIDDEN");

    // Alice's JWT CAN answer the decision.
    let r = http
        .post(format!("{}/api/v1/questions/Q1/plan/decisions/Q1-DEC-1/answer", s.base_url))
        .bearer_auth(&alice_jwt)
        .json(&json!({"answer_key": "yes", "answer_note": "approved by human"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["answer_key"], "yes");
    assert_eq!(body["answered_by"], "alice");
}

#[tokio::test]
async fn planner_retrospective_calibration_and_subjects_tbd_framing() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();

    // Create Q6 with NO linked benchmarks and NO configure_question.
    let r = http
        .post(format!("{}/api/v1/questions", s.base_url))
        .json(&json!({
            "question_id": "Q6",
            "title": "Q6 Retrospective Calibration",
            "question": "Can we frame with subjects_tbd and calibrate retrospectively?"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // 1. Create plan with subjects_tbd=true, no benchmarks, no model (non-retrospective CALIB initially).
    let (st, body) = mcp_call(
        &s,
        "create_experiment_plan",
        json!({
            "question_id": "Q6",
            "playbook": "standard-research-loop-v1",
            "wave": "q6w1",
            "calibration_n": 1,
            "subjects_tbd": true
        }),
        None,
    )
    .await;
    assert_eq!(st, 200, "create_experiment_plan: {body}");
    let plan = whole_plan(&s, "Q6").await;
    let nodes = plan["nodes"].as_array().unwrap();
    let frame = nodes.iter().find(|n| n["node_id"] == "Q6-FRAME").unwrap();
    let calib = nodes.iter().find(|n| n["node_id"] == "Q6-CALIB").unwrap();
    assert_eq!(frame["kind"], "frame");
    assert_eq!(frame["spec"]["subjects_tbd"], true);
    assert!(frame["spec"]["baseline_model"].is_null());
    assert_eq!(frame["ready"], true);
    assert_eq!(frame["ready_to_complete"], true);

    // Vacuous truth fix: Q6-CALIB has 0 run_targets and pending upstream -> ready=false, ready_to_complete=false.
    assert_eq!(calib["run_targets"].as_array().unwrap().len(), 0);
    assert_eq!(calib["ready"], false);
    assert_eq!(calib["ready_to_complete"], false);

    // 2. Complete Q6-FRAME with subjects_tbd=true and baseline_model: null without configure_question/links.
    let (st, body) = mcp_call(
        &s,
        "complete_experiment_step",
        json!({
            "question_id": "Q6",
            "node_id": "Q6-FRAME",
            "outcome_note": "Framed Q6 with subjects_tbd=true; subjects will be selected after retrospective calibration"
        }),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let res = mcp_result_json(&body);
    assert_eq!(res["ok"], true);
    assert_eq!(res["now_at"], "Step 2 of 11: Calibrate the baseline");

    // 3. After FRAME is done, non-retrospective Q6-CALIB with 0 targets still has ready_to_complete=false and refuses completion.
    let plan = whole_plan(&s, "Q6").await;
    let calib = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q6-CALIB").unwrap();
    assert_eq!(calib["ready"], true);
    assert_eq!(calib["ready_to_complete"], false);

    let (st, body) = mcp_call(
        &s,
        "complete_experiment_step",
        json!({
            "question_id": "Q6",
            "node_id": "Q6-CALIB",
            "outcome_note": "premature completion without targets or retrospective=true"
        }),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let refused = mcp_result_json(&body);
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["code"], "guardrail_failed");

    // Seed a real benchmark and CONTROL run in the ledger so retrospective calibration cites real evidence.
    let r = http
        .post(format!("{}/api/v1/benchmarks", s.base_url))
        .json(&json!({
            "benchmark_id": "fcs-207",
            "type": "spec_fidelity",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "measurement_class": "binary_battery"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let r = http
        .post(format!("{}/api/v1/runs", s.base_url))
        .json(&json!({
            "run_id": "RUN-FCS-207-CTRL-1",
            "benchmark_id": "fcs-207",
            "benchmark_rev": "v1",
            "arm": "CONTROL",
            "model": "claude-sonnet",
            "status": "ok",
            "tokens": 100,
            "agent_time_s": 1.0,
            "tags": {"question": "Q6", "stage": "scored"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // 4. Mark Q6-CALIB retrospective with source_benchmarks & verified source_run_ids via update_experiment_step.
    let (st, body) = mcp_call(
        &s,
        "update_experiment_step",
        json!({
            "question_id": "Q6",
            "node_id": "Q6-CALIB",
            "spec": {
                "retrospective": true,
                "source_benchmarks": ["fcs-207"],
                "source_run_ids": ["RUN-FCS-207-CTRL-1"]
            }
        }),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(mcp_result_json(&body)["ok"], true);
    let plan = whole_plan(&s, "Q6").await;
    let updated = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q6-CALIB").unwrap();
    assert_eq!(updated["spec"]["retrospective"], true);
    assert_eq!(updated["spec"]["source_benchmarks"], json!(["fcs-207"]));
    assert_eq!(updated["spec"]["source_run_ids"], json!(["RUN-FCS-207-CTRL-1"]));
    assert_eq!(updated["ready"], true);
    assert_eq!(updated["ready_to_complete"], true);

    // 5. Complete Q6-CALIB cleanly with retrospective calibration evidence.
    let (st, body) = mcp_call(
        &s,
        "complete_experiment_step",
        json!({
            "question_id": "Q6",
            "node_id": "Q6-CALIB",
            "outcome_note": "Retrospective calibration from fcs-207 (median 48%, cluster_bootstrap)"
        }),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let done = mcp_result_json(&body);
    assert_eq!(done["ok"], true);
    assert_eq!(done["now_at"], "Step 3 of 11: Literature search");

    // 6. Also verify create_experiment_plan with retrospective_calibration=true & source_benchmarks over REST.
    // Replacing a plan with completed steps requires force=true + override_reason.
    let r = http
        .post(format!("{}/api/v1/questions/Q6/plan", s.base_url))
        .json(&json!({
            "playbook": "calibration-only",
            "replace": true,
            "force": true,
            "override_reason": "switching to retrospective calibration-only playbook",
            "subjects_tbd": true,
            "retrospective_calibration": true,
            "source_benchmarks": ["fcs-207"],
            "source_run_ids": ["RUN-FCS-207-CTRL-1"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let replaced = whole_plan(&s, "Q6").await;
    let calib = replaced["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q6-CALIB").unwrap();
    assert_eq!(calib["spec"]["retrospective"], true);
    assert_eq!(calib["spec"]["source_benchmarks"], json!(["fcs-207"]));
    // Upstream Q6-FRAME is still pending -> ready_to_complete must be false until FRAME completes.
    assert_eq!(calib["ready"], false);
    assert_eq!(calib["ready_to_complete"], false);
}

/// The refusals, in the rehearsal sim's words.
/// Migration 39 on a ledger that has plans: every plan, step, target, decision and edge is as it was, and the ids they use
/// are free for another question.
#[test]
fn migration_39_keeps_the_plans_of_an_existing_ledger() {
    use emcp_ledger::{db::{LedgerDb, MIGRATIONS}, planner};
    let dir = tempfile::tempdir().unwrap();
    let db = backend::empty_database(&dir.path().join("ledger.sqlite"));
    let before_39 = MIGRATIONS.iter().position(|m| m.identity().0 == 39).unwrap();
    db.migrate(&MIGRATIONS[..before_39]).unwrap();
    for q in ["Q1", "Q2", "Q3"] {
        db.execute("INSERT INTO questions (question_id, title, question, status, created_at) VALUES (?, 'T', 'Does it?', 'open', '2026-12-01')", &[q.into()]).unwrap();
    }
    for (q, w) in [("Q1", "W1"), ("Q2", "W2")] {
        db.execute("INSERT INTO experiment_plans (question_id, playbook, status, revision, created_by, created_at, updated_at) VALUES (?, 'custom', 'active', 4, 'rae', '2026-12-01', '2026-12-02')", &[q.into()]).unwrap();
        for (i, (step, kind)) in [("SMOKE", "smoke"), ("LIT", "lit_discovery")].into_iter().enumerate() {
            db.execute(
                "INSERT INTO plan_nodes (node_id, question_id, wave, kind, title, instructions, status, spec_json, outcome_note, completed_by, completed_at,
                    created_at, updated_at, contributor, last_activity_at, outcome, evidence_json, completed_via_runner, position)
                 VALUES (?, ?, ?, ?, 'title', 'instructions', 'done', '{\"n\":1}', 'note', 'ana', '2026-12-03', '2026-12-04', '2026-12-05', 'kim', '2026-12-06', 'passed', '{\"note\":\"e\"}', 1, ?)",
                &[format!("{w}-{step}").into(), q.into(), w.to_lowercase().into(), kind.into(), (1 - i as i64).into()],
            ).unwrap();
        }
        db.execute("INSERT INTO plan_edges (question_id, from_node_id, to_node_id, edge_kind) VALUES (?, ?, ?, 'blocks')", &[q.into(), format!("{w}-LIT").into(), format!("{w}-SMOKE").into()]).unwrap();
        db.execute(
            "INSERT INTO plan_decisions (decision_id, question_id, node_id, question_text, options_json, recommended, status, answer_key, answer_note, answered_by, answered_at, created_at)
             VALUES (?, ?, ?, 'Go?', '[{\"key\":\"go\",\"label\":\"Go\",\"text\":\"\"}]', 'go', 'answered', 'go', 'fine', 'rae', '2026-12-07', '2026-12-08')",
            &[format!("D-{q}").into(), q.into(), format!("{w}-SMOKE").into()],
        ).unwrap();
    }
    // the last one is what a deleted question left behind
    for (step, i) in [("W1-SMOKE", 0i64), ("W1-SMOKE", 1), ("W2-SMOKE", 0), ("W9-SMOKE", 0)] {
        db.execute(
            "INSERT INTO plan_run_targets (target_id, node_id, benchmark_id, benchmark_rev, model, arm, theory_id, stage, instrument, task_subset, target_n, requires_smoke_gate, requires_canary_gate, position)
             VALUES (?, ?, 'bm', 'v2', 'm-1', 'H1', 'TH-1', 'smoke', 'ins', 'sub', 7, 0, 1, ?)",
            &[format!("{step}-T{}", i + 1).into(), step.into(), i.into()],
        ).unwrap();
    }
    let rows = |db: &emcp::db::Db, table: &str, columns: &str| -> Vec<Vec<String>> {
        let columns: Vec<String> = columns.split(' ').map(|c| format!("CAST({c} AS TEXT) AS {c}")).collect();
        let found = db.query(&format!("SELECT {} FROM {table} ORDER BY 1", columns.join(", ")), &[]).unwrap();
        found.iter().map(|r| (0..columns.len()).map(|i| r.get::<String>(i).unwrap()).collect()).collect()
    };
    let steps = "node_id question_id wave kind title instructions status spec_json outcome_note completed_by completed_at created_at updated_at contributor last_activity_at outcome evidence_json completed_via_runner position";
    let targets = "target_id node_id benchmark_id benchmark_rev model arm theory_id stage instrument task_subset target_n requires_smoke_gate requires_canary_gate position";
    let decisions = "decision_id question_id node_id question_text options_json recommended status answer_key answer_note answered_by answered_at created_at";
    let edges = "from_node_id to_node_id question_id edge_kind";
    let all = |db: &emcp::db::Db| [rows(db, "plan_nodes", steps), rows(db, "plan_run_targets", targets), rows(db, "plan_decisions", decisions), rows(db, "plan_edges", edges)];
    let mut old = all(&db);
    assert_eq!(old[1].pop().unwrap()[0], "W9-SMOKE-T1");

    let ledger = LedgerDb::from_db(db).unwrap();
    assert_eq!(all(ledger.db()), old);
    assert_eq!(rows(ledger.db(), "plan_run_targets", "target_id question_id"), [["W1-SMOKE-T1", "Q1"], ["W1-SMOKE-T2", "Q1"], ["W2-SMOKE-T1", "Q2"]]);
    let plan = serde_json::to_value(planner::read_plan(&ledger, "Q1", None).unwrap()).unwrap();
    assert_eq!((&plan["revision"], &plan["nodes"][0]["node_id"], &plan["nodes"][1]["node_id"]), (&json!(4), &json!("W1-LIT"), &json!("W1-SMOKE")), "{plan}");
    assert_eq!(plan["nodes"][1]["run_targets"].as_array().unwrap().len(), 2, "{plan}");

    let twin = json!({"playbook": "custom", "nodes": [{"node_id": "W1-LIT"}, {"node_id": "W1-SMOKE", "kind": "smoke"}],
        "run_targets": [{"node_id": "W1-SMOKE", "benchmark_id": "bm", "model": "m-1", "arm": "H1", "target_n": 1}]});
    let made = planner::create_plan(&ledger, "Q3", &serde_json::from_value(twin).unwrap(), Some("ben")).unwrap().unwrap();
    assert_eq!((made.nodes.len(), made.nodes[1].run_targets.len()), (2, 1));
    assert_eq!(serde_json::to_value(planner::read_plan(&ledger, "Q1", None).unwrap()).unwrap(), plan);
}

/// A plan's step, target and decision ids belong to its question: two plans with the same ids, each worked without the
/// other noticing.
#[tokio::test]
async fn two_questions_each_run_their_own_wave_w1() {
    let issuer = Issuer::start().await;
    let s = auth_ledger(&issuer).await;
    let rae = issuer.token("rae");
    let call = async |tool: &str, args: Value| {
        let (_, body) = mcp_call(&s, tool, args.clone(), Some(&rae)).await;
        assert_ne!(body["result"]["isError"], true, "{tool} {args}: {body}");
        let r = mcp_result_json(&body);
        assert_ne!(r["ok"], false, "{tool} {args}: {r}");
        r
    };
    call("create_benchmark", json!({"benchmark_id": "bm", "type": "eval", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits"})).await;
    let questions = [("Q1", "TH-1"), ("Q2", "TH-2")];
    for (q, th) in questions {
        call("create_research_question", json!({"question_id": q, "title": q, "question": "Does it?"})).await;
        call("update_research_question", json!({"question_id": q, "benchmark_ids": ["bm"], "theory_ids": []})).await;
        call("submit_theory", json!({"theory_id": th, "name": th, "hypothesis": "It raises the pass rate", "question_id": q})).await;
        call("create_experiment_plan", json!({"question_id": q, "wave": "w1", "benchmarks": ["bm"], "model": "m-1", "arms": ["CONTROL", "H1"]})).await;
    }
    let step = |plan: &Value, id: &str| plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == id).unwrap_or_else(|| panic!("no {id}: {plan}")).clone();
    let targets = |plan: &Value| -> Vec<Value> {
        plan["nodes"].as_array().unwrap().iter().flat_map(|n| n["run_targets"].as_array().unwrap().clone()).collect()
    };
    let ids = |plan: &Value| -> Vec<Value> { targets(plan).iter().map(|t| t["target_id"].clone()).filter(|t| t.as_str().unwrap().starts_with("W1-")).collect() };
    let (one, two) = (whole_plan(&s, "Q1").await, whole_plan(&s, "Q2").await);
    assert_eq!((one["nodes"].as_array().unwrap().len(), two["nodes"].as_array().unwrap().len()), (11, 11));
    assert!(!ids(&one).is_empty());
    assert_eq!(ids(&one), ids(&two));

    for ((q, th), (other, _)) in [(questions[0], questions[1]), (questions[1], questions[0])] {
        let before = whole_plan(&s, other).await;

        // A run counts towards the step of the question it is tagged with.
        call("record_run", json!({"run_id": format!("{q}-smoke"), "benchmark_id": "bm", "arm": "CONTROL", "model": "m-1", "wave": "w1", "status": "ok",
            "tags": {"question": q, "stage": "smoke"}, "code_ref": {"repo": "rae/runs", "commit": "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111"},
            "outcomes": [{"item_id": "a", "status": "passed"}]})).await;
        let smoke = step(&whole_plan(&s, q).await, "W1-SMOKE");
        assert_eq!(smoke["observed"]["ok_runs"], 1, "{smoke}");

        call("update_experiment_step", json!({"question_id": q, "node_id": "W1-PREP", "title": format!("Prepare for {q}"),
            "add_run_targets": [{"node_id": "W1-PREP", "benchmark_id": "bm", "model": "m-1", "arm": "CONTROL", "stage": "pilot", "target_n": 1}]})).await;
        let prep = step(&whole_plan(&s, q).await, "W1-PREP");
        assert_eq!((&prep["title"], &prep["run_targets"][0]["target_id"]), (&json!(format!("Prepare for {q}")), &json!("W1-PREP-T1")), "{prep}");

        call("complete_experiment_step", json!({"question_id": q, "node_id": "W1-LIT", "outcome": "passed", "outcome_note": format!("Read for {q}"),
            "force": true, "override_reason": "the papers are read already"})).await;

        call("amend_experiment_plan", json!({"question_id": q, "nodes": [{"node_id": "W1-NOTE", "kind": "custom", "title": q}], "arm_theories": {"H1": th}})).await;
        call("amend_experiment_plan", json!({"question_id": q, "add_wave": "w2", "theory_id": th, "model": "m-1"})).await;

        call("raise_plan_decision", json!({"question_id": q, "decision_id": "D-1", "node_id": "W1-PILOT-GATE", "question_text": format!("Launch {q}?"),
            "options": [{"key": "go", "label": "Go", "text": ""}]})).await;
        assert_eq!(step(&whole_plan(&s, q).await, "W1-PILOT-GATE")["open_decisions"], json!(["D-1"]));
        call("answer_plan_decision", json!({"question_id": q, "decision_id": "D-1", "answer_key": "go", "answer_note": q})).await;

        assert_eq!(whole_plan(&s, other).await, before, "work on {q} changed the plan of {other}");
        let mine = whole_plan(&s, q).await;
        assert_eq!(mine["nodes"].as_array().unwrap().len(), 16, "{mine}");
        assert_eq!((&step(&mine, "W1-LIT")["status"], &step(&mine, "W1-NOTE")["title"]), (&json!("done"), &json!(q)));
        assert_eq!((&mine["decisions"][0]["status"], &mine["decisions"][0]["answer_note"]), (&json!("answered"), &json!(q)));
        assert!(targets(&mine).iter().filter(|t| t["arm"] == "H1").all(|t| t["theory_id"] == th), "{mine}");
    }

    // Replacing or deleting one leaves the other.
    let before = whole_plan(&s, "Q2").await;
    call("create_experiment_plan", json!({"question_id": "Q1", "wave": "w1", "benchmarks": ["bm"], "model": "m-1", "arms": ["CONTROL"],
        "replace": true, "force": true, "override_reason": "start again"})).await;
    assert_eq!(whole_plan(&s, "Q2").await, before);
    call("delete_research_question", json!({"question_id": "Q1", "confirm": "Q1"})).await;
    // (Q1's run has no question now, so Q2's plan lists it under missing_links and does not count it.)
    let after = whole_plan(&s, "Q2").await;
    let counted = |plan: &Value| -> Vec<Value> {
        plan["nodes"].as_array().unwrap().iter().map(|n| json!([n["node_id"], n["status"], n["observed"]["ok_runs"], n["run_targets"].as_array().unwrap().len()])).collect()
    };
    assert_eq!((counted(&after), &after["edges"], &after["decisions"]), (counted(&before), &before["edges"], &before["decisions"]));
}

/// CONTROL is always an arm of the standard plan: added first when the arms leave it out, and left where it is when they
/// list it. wave-only leans on control runs already in the ledger, so it takes the arms as sent.
#[tokio::test]
async fn a_plan_always_has_the_baseline_arm() {
    let s = open_ledger().await;
    let call = async |tool: &str, args: Value| mcp_result_json(&mcp_call(&s, tool, args, None).await.1);
    call("create_benchmark", json!({"benchmark_id": "bm", "type": "eval", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits"})).await;
    for (q, playbook, sent, planned) in [
        ("Q1", "standard-research-loop-v1", json!(["TH-1"]), json!(["CONTROL", "TH-1"])),
        ("Q2", "wave-only", json!(["TH-1", "TH-2"]), json!(["TH-1", "TH-2"])),
        ("Q5", "wave-only", json!([]), json!(["CONTROL"])),
        ("Q3", "standard-research-loop-v1", json!(["TH-1", "CONTROL"]), json!(["TH-1", "CONTROL"])),
        ("Q4", "standard-research-loop-v1", json!([]), json!(["CONTROL"])),
    ] {
        call("create_research_question", json!({"question_id": q, "title": q, "question": "Does it?"})).await;
        let made = call("create_experiment_plan", json!({"question_id": q, "playbook": playbook, "wave": "w1", "benchmarks": ["bm"], "model": "m-1", "arms": sent, "n": 3})).await;
        assert_eq!(made["ok"], true, "{made}");
        let plan = whole_plan(&s, q).await;
        let node = |id: &str| plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == id).unwrap().clone();
        for id in ["W1-SMOKE", "W1-BATCH"] {
            let mut arms: Vec<Value> = node(id)["run_targets"].as_array().unwrap().iter().map(|t| t["arm"].clone()).collect();
            let mut want = planned.as_array().unwrap().clone();
            arms.sort_by_key(|a| a.to_string());
            want.sort_by_key(|a| a.to_string());
            assert_eq!(arms, want, "{q} {id}: {sent}");
        }
        assert_eq!(node("W1-PREREG")["spec"]["arms"], planned, "{q}");
    }
}

/// The answer to a new plan says how many runs it asks for, so a number the caller left out is seen at once.
#[tokio::test]
async fn a_new_plan_says_how_many_runs_each_arm_gets() {
    let s = open_ledger().await;
    let call = async |tool: &str, args: Value| mcp_result_json(&mcp_call(&s, tool, args, None).await.1);
    call("create_benchmark", json!({"benchmark_id": "bm", "type": "eval", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits"})).await;
    let wave = |n: i64| format!("in the wave 1 smoke run and {n} scored runs for each arm (CONTROL, TH-1)");
    for (q, extra, says) in [
        ("Q1", json!({"n": 3, "calibration_n": 4}), format!("Runs planned on bm: 4 baseline runs in calibration; {}.", wave(3))),
        ("Q2", json!({}), format!("Runs planned on bm: 10 baseline runs in calibration; {}.", wave(6))),
        ("Q3", json!({"playbook": "wave-only", "arms": ["CONTROL", "TH-1"]}), format!("Runs planned on bm: {}.", wave(6))),
        ("Q4", json!({"playbook": "calibration-only"}), "Runs planned on bm: 10 baseline runs in calibration.".into()),
    ] {
        call("create_research_question", json!({"question_id": q, "title": q, "question": "Does it?"})).await;
        let mut args = json!({"question_id": q, "wave": "w1", "benchmarks": ["bm"], "model": "m-1", "arms": ["TH-1"]});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let made = call("create_experiment_plan", args).await;
        assert!(made["ahead"].as_str().unwrap().ends_with(&says), "{q}: {}", made["ahead"]);
    }
    call("create_research_question", json!({"question_id": "Q5", "title": "Q5", "question": "Does it?"})).await;
    let custom = call("create_experiment_plan", json!({"question_id": "Q5", "playbook": "custom", "nodes": [{"node_id": "A", "kind": "custom", "title": "A"}]})).await;
    assert!(custom["ahead"].as_str().unwrap().ends_with("for the next one."), "no runs planned, none named: {custom}");
}

/// `detail: "full"` never holds less than the default answer.
#[tokio::test]
async fn the_whole_plan_holds_everything_the_default_answer_has() {
    let s = open_ledger().await;
    let call = async |tool: &str, args: Value| mcp_result_json(&mcp_call(&s, tool, args, None).await.1);
    call("create_benchmark", json!({"benchmark_id": "bm", "type": "eval", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits"})).await;
    call("create_research_question", json!({"question_id": "Q1", "title": "Q1", "question": "Does it?"})).await;
    call("create_experiment_plan", json!({"question_id": "Q1", "wave": "w1", "benchmarks": ["bm"], "model": "m-1", "arms": ["TH-1"]})).await;
    let brief = call("read_experiment_plan", json!({"question_id": "Q1"})).await;
    assert!(brief["steps"].as_array().is_some_and(|x| x.len() == 11), "{brief}");
    for args in [json!({"question_id": "Q1", "detail": "full"}), json!({"question_id": "Q1", "detail": "full", "wave": "w1"})] {
        let full = call("read_experiment_plan", args).await;
        for (key, value) in brief.as_object().unwrap() {
            assert_eq!(&full[key], value, "{key}");
        }
        assert!(full["nodes"].is_array() && full["decisions"].is_array());
    }
}

/// The launch gate's task says the decision goes on the plan before the agent replies, also when it is talking to the owner.
#[test]
fn the_launch_gate_asks_on_the_plan_and_not_only_in_chat() {
    let texts: Value = serde_json::from_str(include_str!("../src/plan_tasks.json")).unwrap();
    let know = texts["plan"]["pilot_gate"]["tasks"][0]["know"].as_str().unwrap();
    assert!(know.contains("Do this before you reply, even when the person you are talking to is the owner"), "{know}");
}

#[tokio::test]
async fn planner_refusals_say_what_the_sim_says() {
    let issuer = Issuer::start().await;
    let s = auth_ledger(&issuer).await;
    let (rae, ana) = (issuer.token("rae"), issuer.token("ana"));
    let call = async |tool: &str, args: Value, who: &str| mcp_result_json(&mcp_call(&s, tool, args, Some(who)).await.1);
    let bench = json!({"benchmark_id": "bm", "type": "eval", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits"});
    assert_eq!(call("create_benchmark", bench, &rae).await["ok"], true);
    for q in ["Q1", "Q2"] {
        assert_eq!(call("create_research_question", json!({"question_id": q, "title": q, "question": "Does it?"}), &rae).await["ok"], true);
    }
    assert_eq!(call("update_research_question", json!({"question_id": "Q1", "benchmark_ids": ["bm"], "theory_ids": []}), &rae).await["ok"], true);
    let submitted = call("submit_theory", json!({"theory_id": "TH-1", "name": "T", "hypothesis": "It raises the pass rate", "question_id": "Q1"}), &rae).await;
    assert_eq!(submitted["ok"], true, "{submitted}");

    let refused = async |tool: &str, args: Value, who: &str, code: &str, reason: &str| {
        let r = call(tool, args, who).await;
        assert_eq!((&r["ok"], &r["code"], &r["reason"]), (&json!(false), &json!(code), &json!(reason)), "{tool}: {r}");
        r["details"].clone()
    };
    let not_found = async |tool: &str, args: Value, message: &str| {
        let (_, body) = mcp_call(&s, tool, args, Some(&rae)).await;
        assert_eq!(body["result"]["isError"], true, "{tool}: {body}");
        assert!(body.to_string().contains(message), "{tool}: {body}");
    };

    // No question, no plan.
    not_found("create_experiment_plan", json!({"question_id": "Q9"}), "unknown question: Q9").await;
    not_found("read_experiment_plan", json!({"question_id": "Q1"}), "no experiment plan for Q1").await;
    not_found("amend_experiment_plan", json!({"question_id": "Q1", "add_wave": "w2"}), "no experiment plan for Q1").await;
    not_found("update_experiment_step", json!({"question_id": "Q1", "node_id": "X"}), "no experiment plan for Q1").await;
    not_found("complete_experiment_step", json!({"question_id": "Q1", "node_id": "X", "outcome_note": "x"}), "no experiment plan for Q1").await;
    not_found("answer_plan_decision", json!({"question_id": "Q1", "decision_id": "D", "answer_key": "go"}), "no experiment plan for Q1").await;

    // Creating.
    let books = "unknown playbook 'x'; expected one of: standard-research-loop-v1, calibration-only, wave-only, custom";
    refused("create_experiment_plan", json!({"question_id": "Q1", "playbook": "x"}), &rae, "REFUSED", books).await;
    refused("create_experiment_plan", json!({"question_id": "Q1", "playbook": "custom"}), &rae, "REFUSED", "plan must contain at least one node").await;
    let made = call("create_experiment_plan", json!({"question_id": "Q1", "wave": "w1", "model": "m-1", "arms": ["CONTROL", "TH-1"]}), &rae).await;
    assert_eq!(made["ok"], true, "{made}");
    let again = "Q1 already has an experiment plan; amend it, or pass replace";
    refused("create_experiment_plan", json!({"question_id": "Q1"}), &rae, "already_exists", again).await;
    // A replacement that is refused leaves the plan as it was.
    let bad = json!({"question_id": "Q1", "replace": true, "playbook": "custom"});
    refused("create_experiment_plan", bad, &rae, "REFUSED", "plan must contain at least one node").await;
    assert_eq!(whole_plan(&s, "Q1").await["nodes"].as_array().unwrap().len(), 11);

    // Steps.
    not_found("update_experiment_step", json!({"question_id": "Q1", "node_id": "X"}), "unknown node_id: X").await;
    not_found("complete_experiment_step", json!({"question_id": "Q1", "node_id": "X", "outcome_note": "x"}), "unknown plan node X on Q1").await;
    let outcomes = "outcome must be one of: passed, failed, inconclusive, skipped, imported";
    let step = json!({"question_id": "Q1", "node_id": "Q1-FRAME", "outcome_note": "x", "outcome": "won"});
    refused("complete_experiment_step", step, &rae, "REFUSED", outcomes).await;

    // Adding a wave for one theory.
    let details = refused(
        "amend_experiment_plan",
        json!({"question_id": "Q1"}),
        &ana,
        "FIELD_REQUIRED",
        "nothing to amend: send add_wave with theory_id (your own steps for testing a theory) or nodes (steps to add)",
    )
    .await;
    assert_eq!(details, json!({"field": "add_wave"}));
    let unregistered = "add_wave needs theory_id: a theory registered on the question. Register it with submit_theory first.";
    let details = refused("amend_experiment_plan", json!({"question_id": "Q1", "add_wave": "w2", "theory_id": "TH-9"}), &ana, "unknown_theory", unregistered).await;
    assert_eq!(details, json!({"theory_id": "TH-9"}));
    let taken = "wave w1 already exists in the plan for Q1";
    refused("amend_experiment_plan", json!({"question_id": "Q1", "add_wave": "w1", "theory_id": "TH-1", "model": "m-1"}), &ana, "already_exists", taken).await;
    let wave = json!({"question_id": "Q1", "add_wave": "w2", "theory_id": "TH-1", "model": "m-1"});
    let added = call("amend_experiment_plan", wave, &ana).await;
    assert_eq!(added["now_at"], "Step 1 of 4: Write the theory as an arm", "{added}");
    let twice = json!({"question_id": "Q1", "nodes": [{"node_id": "W2-PREP"}]});
    refused("amend_experiment_plan", twice, &ana, "already_exists", "node W2-PREP already exists in plan for Q1").await;
    let twins = json!({"question_id": "Q2", "playbook": "custom", "nodes": [{"node_id": "W1-A"}, {"node_id": "W1-A"}]});
    refused("create_experiment_plan", twins, &rae, "REFUSED", "duplicate node_id 'W1-A'").await;

    // Decisions.
    let ask = |id: &str| json!({"question_id": "Q1", "decision_id": id, "node_id": "Q1-FRAME", "question_text": "Go?", "options": [{"key": "go", "label": "Go", "text": ""}]});
    let raised = call("raise_plan_decision", ask("D-1"), &rae).await;
    assert_eq!((&raised["turn"], &raised["status"]), (&json!("owner"), &json!("open")), "{raised}");
    refused("raise_plan_decision", ask("D-1"), &rae, "already_exists", "decision D-1 already exists").await;
    let answer = |id: &str, key: &str| json!({"question_id": "Q1", "decision_id": id, "answer_key": key});
    refused("answer_plan_decision", answer("D-1", "go"), &ana, "not_owner", "Q1 is owned by rae; only the owner answers its plan decisions").await;
    not_found("answer_plan_decision", answer("D-9", "go"), "unknown decision D-9 on Q1").await;
    refused("answer_plan_decision", answer("D-1", "no"), &rae, "REFUSED", "invalid answer_key 'no'").await;
    assert_eq!(call("answer_plan_decision", answer("D-1", "go"), &rae).await["turn"], "agent");
    refused("answer_plan_decision", answer("D-1", "go"), &rae, "REFUSED", "decision D-1 is already answered").await;
}

/// A plan from before migration 39 numbered its targets across all its steps, so a step's next number can be taken.
#[tokio::test]
async fn a_new_target_never_takes_the_id_of_one_the_plan_has() {
    let s = open_ledger().await;
    let call = async |tool: &str, args: Value| {
        let (_, body) = mcp_call(&s, tool, args.clone(), None).await;
        assert_ne!(body["result"]["isError"], true, "{tool} {args}: {body}");
        mcp_result_json(&body)
    };
    call("create_research_question", json!({"question_id": "Q1", "title": "Q1", "question": "Does it?"})).await;
    let target = |id: Option<&str>, node: &str, arm: &str| {
        let mut t = json!({"node_id": node, "benchmark_id": "bm", "model": "m-1", "arm": arm, "target_n": 1});
        if let Some(id) = id {
            t["target_id"] = json!(id);
        }
        t
    };
    let steps = json!([{"node_id": "A", "kind": "smoke"}, {"node_id": "B", "kind": "smoke"}]);
    let made = json!({"question_id": "Q1", "playbook": "custom", "nodes": steps, "run_targets": [target(Some("A-T1"), "A", "CONTROL"), target(Some("B-T2"), "B", "CONTROL")]});
    assert_eq!(call("create_experiment_plan", made).await["ok"], true);

    assert_eq!(call("update_experiment_step", json!({"question_id": "Q1", "node_id": "B", "add_run_targets": [target(None, "B", "H1")]})).await["ok"], true);
    assert_eq!(call("amend_experiment_plan", json!({"question_id": "Q1", "reason": "one more arm", "add_run_targets": [target(None, "B", "H2")]})).await["ok"], true);
    let targets = |plan: &Value| -> Vec<(String, String)> {
        let of = |t: &Value| (t["target_id"].as_str().unwrap().to_string(), t["arm"].as_str().unwrap().to_string());
        plan["nodes"][1]["run_targets"].as_array().unwrap().iter().map(of).collect()
    };
    let expected = [("B-T2", "CONTROL"), ("B-T3", "H1"), ("B-T4", "H2")].map(|(id, arm)| (id.to_string(), arm.to_string()));
    assert_eq!(targets(&whole_plan(&s, "Q1").await), expected);

    // an id that is sent and taken is refused, and nothing of that call is kept
    let taken = json!({"question_id": "Q1", "reason": "again", "nodes": [{"node_id": "C", "kind": "smoke"}], "add_run_targets": [target(Some("A-T1"), "C", "H1")]});
    let r = call("amend_experiment_plan", taken).await;
    assert_eq!((&r["ok"], &r["reason"]), (&json!(false), &json!("duplicate target_id 'A-T1'")), "{r}");
    assert_eq!(whole_plan(&s, "Q1").await["nodes"].as_array().unwrap().len(), 2);
}

/// The smoke gate task on a benchmark past v1: its call, made as written with the caller's own ids filled in, is taken and
/// the gate counts for the scored runs.
#[tokio::test]
async fn a_gate_recorded_as_the_task_says_counts_on_a_later_version() {
    let s = open_ledger().await;
    let call = async |tool: &str, args: Value| {
        let (_, body) = mcp_call(&s, tool, args.clone(), None).await;
        assert_ne!(body["result"]["isError"], true, "{tool} {args}: {body}");
        let answer = mcp_result_json(&body);
        assert_ne!(answer["ok"], false, "{tool} {args}: {answer}");
        answer
    };
    let bench = json!({"benchmark_id": "bm", "type": "spec_fidelity", "measurement_class": "binary_battery", "official_scorer": "jeffreys_net_bits"});
    call("create_benchmark", bench).await;
    call("create_benchmark_version", json!({"benchmark_id": "bm", "version": "v2", "reason": "two clearer prompts"})).await;
    call("create_research_question", json!({"question_id": "Q1", "title": "Q1", "question": "Does it?", "benchmark_ids": ["bm"]})).await;
    call("submit_theory", json!({"theory_id": "TH-1", "name": "Counterexamples", "hypothesis": "Counterexamples raise the pass rate on hidden items.", "question_id": "Q1"})).await;
    let model = "Gemini-4-hydrogen-medium";
    call("create_experiment_plan", json!({"question_id": "Q1", "benchmarks": ["bm"], "model": model, "arms": ["CONTROL"], "n": 1})).await;
    call("amend_experiment_plan", json!({"question_id": "Q1", "add_wave": "w9", "theory_id": "TH-1", "model": model, "n": 1})).await;
    let run = |id: &str, arm: &str, stage: &str| {
        let mut run = json!({"run_id": id, "benchmark_id": "bm", "arm": arm, "model": model, "wave": "w9", "status": "ok",
            "tags": {"question": "Q1", "stage": stage}, "code_ref": {"repo": "rae/q1-runs", "commit": "c0ffee1"},
            "outcomes": [{"item_id": "hid_01", "split": "hidden", "status": "passed"}, {"item_id": "hid_02", "split": "hidden", "status": "failed"}]});
        if arm != "CONTROL" {
            run["theory_id"] = json!(arm);
        }
        run
    };
    call("record_run", run("w9-smoke", "TH-1", "smoke")).await;

    // the task as the plan words it, once the steps before it are out of the way
    let steps: Vec<String> = whole_plan(&s, "Q1").await["nodes"].as_array().unwrap().iter().map(|n| n["node_id"].as_str().unwrap().to_string()).collect();
    for step in steps.iter().take_while(|id| *id != "W9-SMOKE") {
        call("update_experiment_step", json!({"question_id": "Q1", "node_id": step, "status": "skipped"})).await;
    }
    let task = call("read_experiment_plan", json!({"question_id": "Q1"})).await["task"].clone();
    let mut gate = task["calls_to_make"][0].clone();
    assert_eq!((&task["title"], &gate["tool"]), (&json!("Record the smoke gate"), &json!("record_gate")), "{task}");
    assert_eq!((&gate["args"]["benchmark_rev"], &gate["args"]["model_family"]), (&json!("v2"), &json!("gemini")), "{gate}");
    gate["args"]["gate_id"] = json!("g-w9-smoke");
    gate["args"]["run_ids"] = json!(["w9-smoke"]);
    gate["args"]["evidence_path"] = json!("waves/w9/smoke.md");
    call("record_gate", gate["args"].clone()).await;

    call("record_run", run("w9-control", "CONTROL", "scored")).await;
    call("record_run", run("w9-1", "TH-1", "scored")).await;
    let plan = whole_plan(&s, "Q1").await;
    let scored = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "W9-BATCH").unwrap();
    assert_eq!(scored["run_targets"][0]["gates"]["smoke"], "passed", "{scored}");
    let ungated: Vec<&Value> = plan["warnings"].as_array().unwrap().iter().filter(|w| w.as_str().unwrap().contains("ungated scored cell")).collect();
    assert!(ungated.is_empty(), "{ungated:?}");
}
