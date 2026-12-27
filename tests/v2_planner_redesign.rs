//! Acceptance tests for the Experiment Planner Redesign (#11437, #11438, #11439, #11440, #11444)
//! and the Runs/Planner UI contract (m1894, m1896, m1898).
//! Portable across SQLite and PostgreSQL.
//! Run with: `testq cargo nextest run --test v2_planner_redesign`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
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

async fn open_ledger_allowing_legacy_runs() -> TestServer {
    backend::select_testkit_backend();
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", require_run_question: false}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn auth_ledger_with_code(issuer: &Issuer, code: &code_mock::CodeMock) -> TestServer {
    backend::select_testkit_backend();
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

async fn create_bench(http: &reqwest::Client, base: &str, id: &str) {
    let r = http
        .post(format!("{base}/api/v1/benchmarks"))
        .json(&json!({
            "benchmark_id": id,
            "type": "spec_fidelity",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "measurement_class": "binary_battery"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "create_bench {id}");
}

async fn create_question(http: &reqwest::Client, base: &str, qid: &str, title: &str) {
    let r = http
        .post(format!("{base}/api/v1/questions"))
        .json(&json!({ "question_id": qid, "title": title, "question": title }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "create_question {qid}");
}

async fn create_theory(http: &reqwest::Client, base: &str, tid: &str, qid: &str, name: &str) {
    let r = http
        .post(format!("{base}/api/v1/theories"))
        .json(&json!({
            "theory_id": tid,
            "name": name,
            "hypothesis": format!("Hypothesis for {tid}"),
            "owner_question_id": qid
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "create_theory {tid}");
}

async fn record_run(
    http: &reqwest::Client,
    base: &str,
    run_id: &str,
    bench: &str,
    arm: &str,
    theory_id: Option<&str>,
    model: &str,
    wave: Option<&str>,
    status: &str,
    tags: Value,
) {
    let mut payload = json!({
        "run_id": run_id,
        "benchmark_id": bench,
        "benchmark_rev": "v1",
        "arm": arm,
        "model": model,
        "status": status,
        "tokens": 120,
        "agent_time_s": 1.2,
        "tags": tags
    });
    if let Some(tid) = theory_id {
        payload["theory_id"] = json!(tid);
    }
    if let Some(w) = wave {
        payload["wave"] = json!(w);
    }
    let r = http.post(format!("{base}/api/v1/runs")).json(&payload).send().await.unwrap();
    assert_eq!(r.status(), 201, "record_run {run_id}: {}", r.text().await.unwrap());
}

/// The whole plan of a question: a write answers with the next task only.
async fn plan_of(http: &reqwest::Client, base: &str, q: &str) -> Value {
    http.get(format!("{base}/api/v1/questions/{q}/plan")).send().await.unwrap().json().await.unwrap()
}

async fn step_of(http: &reqwest::Client, base: &str, q: &str, node: &str) -> Value {
    let plan = plan_of(http, base, q).await;
    plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == node).unwrap().clone()
}

#[tokio::test]
async fn q5_q5w4_smoke_credit_dedup_historical_controls_and_th159_remediation() {
    let s = open_ledger_allowing_legacy_runs().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "q5-bench-a").await;
    create_bench(&http, base, "q5-bench-b").await;
    create_question(&http, base, "Q5", "Q5 wave 4 planner reconciliation").await;

    let theories = ["TH-156", "TH-157", "TH-158", "TH-159", "TH-160"];
    for t in theories {
        create_theory(&http, base, t, "Q5", &format!("Theory {t}")).await;
    }
    let r = http
        .put(format!("{base}/api/v1/questions/Q5/links"))
        .json(&json!({ "benchmark_ids": ["q5-bench-a", "q5-bench-b"], "theory_ids": theories }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Create wave-only plan for q5w4: 5 theories x 2 benchmarks x 4 samples = 40 scored runs.
    let r = http
        .post(format!("{base}/api/v1/questions/Q5/plan"))
        .json(&json!({
            "playbook": "wave-only",
            "wave": "q5w4",
            "benchmarks": ["q5-bench-a", "q5-bench-b"],
            "model": "claude-sonnet",
            "arms": theories,
            "n": 4
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    // This wave counts its clean smoke runs toward N; by default a scored step counts scored runs only.
    let r = http
        .patch(format!("{base}/api/v1/questions/Q5/plan/nodes/Q5W4-BATCH"))
        .json(&json!({"spec": {"credit_smoke_to_scored": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let initial = plan_of(&http, base, "Q5").await;

    // Even at 0 runs, planned counts & metadata are populated accurately.
    let batch0 = initial["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-BATCH").unwrap();
    assert_eq!(batch0["declared_status"], "pending");
    assert_eq!(batch0["status"], "pending");
    assert_eq!(batch0["evidence_state"], "not_started");
    assert_eq!(batch0["approval_state"], "not_required");
    assert_eq!(batch0["stage"], "scored_wave");
    assert_eq!(batch0["planned"]["target_count"], 10);
    assert_eq!(batch0["planned"]["total_planned_runs"], 40);
    assert_eq!(batch0["planned"]["theories"].as_array().unwrap().len(), 5);
    assert_eq!(batch0["planned"]["benchmarks"].as_array().unwrap().len(), 2);

    // Record historical controls from q5w1 + an unlinked run missing tags.question.
    record_run(
        &http, base, "RUN-Q5W1-CTRL-1", "q5-bench-a", "CONTROL", None, "claude-sonnet", Some("q5w1"), "ok",
        json!({"question": "Q5", "stage": "scored", "task_subset": "all"}),
    ).await;
    record_run(
        &http, base, "RUN-UNLINKED-1", "q5-bench-a", "TH-156", Some("TH-156"), "claude-sonnet", Some("q5w4"), "ok",
        json!({"stage": "smoke", "task_subset": "all"}),
    ).await;

    let plan_unlinked: Value = http.get(format!("{base}/api/v1/questions/Q5/plan")).send().await.unwrap().json().await.unwrap();
    assert!(
        plan_unlinked["missing_links"].as_array().unwrap().iter().any(|m| m["id"] == "RUN-UNLINKED-1" && m["kind"] == "run"),
        "expected unlinked run in missing_links: {}",
        plan_unlinked["missing_links"]
    );
    let smoke_u = plan_unlinked["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-SMOKE").unwrap();
    assert_eq!(smoke_u["observed"]["ok_runs"], 0, "unlinked run must not be silently counted");
    assert!(smoke_u["run_targets"].as_array().unwrap().iter().any(|t| t["missing_link"] == true));

    // Record 10 S1 smoke runs (5 theories x 2 benchmarks) + passing smoke gates.
    for b in ["q5-bench-a", "q5-bench-b"] {
        for t in theories {
            let rid = format!("RUN-Q5W4-S1-{b}-{t}");
            record_run(
                &http, base, &rid, b, t, Some(t), "claude-sonnet", Some("q5w4"), "ok",
                json!({"question": "Q5", "stage": "smoke", "task_subset": "all"}),
            ).await;
            let gr = http
                .post(format!("{base}/api/v1/gates"))
                .json(&json!({
                    "gate_id": format!("GATE-S1-{b}-{t}"),
                    "benchmark_id": b,
                    "benchmark_rev": "v1",
                    "wave": "q5w4",
                    "kind": "smoke",
                    "passed": true,
                    "run_ids": [rid],
                    "theory_id": t,
                    "model_family": "claude",
                    "evidence_path": "smoke.log",
                    "reason": "clean smoke"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(gr.status(), 201);
        }
    }

    // After S1: SMOKE is satisfied (10 ok), while BATCH is still behind unsatisfied pre-batch gates (PREREG/PREP/SMOKE/PILOT-GATE),
    // so the 10 S1 runs are classified as ahead_of_gate_runs until the pre-batch gates close (#11459).
    let after_s1: Value = http.get(format!("{base}/api/v1/questions/Q5/plan")).send().await.unwrap().json().await.unwrap();
    let smoke_s1 = after_s1["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-SMOKE").unwrap();
    let batch_s1_blocked = after_s1["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-BATCH").unwrap();
    assert_eq!(smoke_s1["evidence_state"], "satisfied");
    assert_eq!(smoke_s1["approval_state"], "not_required");
    assert_eq!(smoke_s1["observed"]["ok_runs"], 10);
    assert_eq!(batch_s1_blocked["observed"]["ok_runs"], 0, "BATCH must not credit runs while pre-batch gates are unsatisfied");
    assert_eq!(batch_s1_blocked["observed"]["ahead_of_gate_runs"], 10);
    assert_eq!(batch_s1_blocked["evidence_state"], "blocked");
    assert_eq!(after_s1["summary"]["by_wave"]["q5w4"]["ok_runs"], 10, "smoke runs must be deduped by run_id at wave level");

    // Close the pre-batch wave steps in order: LIT -> THEORIES -> PREREG -> PREP -> SMOKE -> PILOT-GATE.
    for nid in ["Q5W4-LIT", "Q5W4-THEORIES", "Q5W4-PREREG", "Q5W4-PREP", "Q5W4-SMOKE", "Q5W4-PILOT-GATE"] {
        let cr = http
            .post(format!("{base}/api/v1/questions/Q5/plan/nodes/{nid}/complete"))
            .json(&json!({"outcome_note": format!("{nid} passed"), "outcome": "passed"}))
            .send()
            .await
            .unwrap();
        assert_eq!(cr.status(), 200, "complete {nid}");
        let cb: Value = cr.json().await.unwrap();
        assert_eq!(cb["ok"], true, "complete {nid}: {cb}");
    }

    // Once pre-batch gates pass, BATCH credits the 10 S1 smoke runs -> partial (10/40), wave deduped = 10!
    let after_gates: Value = http.get(format!("{base}/api/v1/questions/Q5/plan")).send().await.unwrap().json().await.unwrap();
    let batch_s1 = after_gates["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-BATCH").unwrap();
    assert_eq!(batch_s1["evidence_state"], "partial");
    assert_eq!(batch_s1["observed"]["ok_runs"], 10);
    assert_eq!(batch_s1["observed"]["ahead_of_gate_runs"], 0);
    assert_eq!(after_gates["summary"]["by_wave"]["q5w4"]["ok_runs"], 10, "smoke runs must be deduped by run_id at wave level");

    // Record a timed-out TH-159 run before S2, then record all 30 S2 scored runs (including TH-159 remediation).
    record_run(
        &http, base, "RUN-Q5W4-TH159-TIMEOUT", "q5-bench-a", "TH-159", Some("TH-159"), "claude-sonnet", Some("q5w4"), "timeout",
        json!({"question": "Q5", "stage": "scored", "task_subset": "all"}),
    ).await;

    for b in ["q5-bench-a", "q5-bench-b"] {
        for t in theories {
            for s_idx in 2..=4 {
                let rid = format!("RUN-Q5W4-S{s_idx}-{b}-{t}");
                record_run(
                    &http, base, &rid, b, t, Some(t), "claude-sonnet", Some("q5w4"), "ok",
                    json!({"question": "Q5", "stage": "scored", "task_subset": "all"}),
                ).await;
            }
        }
    }

    // After S2..S4: 40 unique ok runs (10 S1 smoke credited + 30 S2..S4), 1 remediated failed/timeout run on TH-159.
    let after_s2: Value = http.get(format!("{base}/api/v1/questions/Q5/plan")).send().await.unwrap().json().await.unwrap();
    let batch_s2 = after_s2["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-BATCH").unwrap();
    assert_eq!(batch_s2["declared_status"], "pending");
    assert_eq!(batch_s2["evidence_state"], "satisfied");
    assert_eq!(batch_s2["approval_state"], "not_required", "must never invent human approval");
    assert_eq!(batch_s2["observed"]["ok_runs"], 40);
    assert_eq!(batch_s2["observed"]["failed_runs"], 1);
    assert_eq!(batch_s2["observed"]["remediated_runs"], 1);
    assert!(batch_s2["observed"]["latest_run_at"].is_string());
    assert_eq!(after_s2["summary"]["by_wave"]["q5w4"]["ok_runs"], 40, "wave-level deduped ok_runs must be 40, not 50");

    // Check target-level flat fields and matched_runs timestamps.
    let th159_target = batch_s2["run_targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["benchmark_id"] == "q5-bench-a" && t["arm"] == "TH-159")
        .unwrap();
    assert_eq!(th159_target["observed_ok"], 4);
    assert_eq!(th159_target["observed_failed"], 1);
    assert_eq!(th159_target["matched_run_ids"].as_array().unwrap().len(), 5);
    assert!(th159_target["matched_runs"].as_array().unwrap().iter().all(|mr| mr["created_at"].is_string()));

    // Decision lifecycle updates approval_state honestly.
    let r = http
        .post(format!("{base}/api/v1/questions/Q5/plan/decisions"))
        .json(&json!({
            "decision_id": "Q5-DEC-LAUNCH",
            "node_id": "Q5W4-PILOT-GATE",
            "question_text": "Approve q5w4 launch?",
            "options": [
                {"key": "approve", "label": "Approve", "text": "Go"},
                {"key": "reject", "label": "Reject", "text": "Stop"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let pending_plan: Value = http.get(format!("{base}/api/v1/questions/Q5/plan")).send().await.unwrap().json().await.unwrap();
    let gate_node = pending_plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-PILOT-GATE").unwrap();
    assert_eq!(gate_node["approval_state"], "pending_human");

    let r = http
        .post(format!("{base}/api/v1/questions/Q5/plan/decisions/Q5-DEC-LAUNCH/answer"))
        .json(&json!({"answer_key": "approve", "answer_note": "approved"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let approved_plan: Value = http.get(format!("{base}/api/v1/questions/Q5/plan")).send().await.unwrap().json().await.unwrap();
    let gate_node2 = approved_plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-PILOT-GATE").unwrap();
    assert_eq!(gate_node2["approval_state"], "approved");
}

#[tokio::test]
async fn q6_untested_theories_warnings_subjects_tbd_and_no_retrospective_bypass() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_question(&http, base, "Q6", "Q6 planner integrity").await;
    for i in 1..=9 {
        create_theory(&http, base, &format!("TH-{i:03}"), "Q6", &format!("Q6 Theory {i}")).await;
    }

    // Create calibration-only plan with subjects_tbd=true and 0 benchmarks/runs.
    let r = http
        .post(format!("{base}/api/v1/questions/Q6/plan"))
        .json(&json!({ "playbook": "calibration-only", "subjects_tbd": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let plan = plan_of(&http, base, "Q6").await;

    // All 9 theories appear in untested_theories and plan JSON; warnings non-empty.
    let untested = plan["untested_theories"].as_array().unwrap();
    assert_eq!(untested.len(), 9);
    assert!(untested.iter().all(|t| t["run_count"] == 0 && t["has_plan_target"] == false));
    assert!(!plan["warnings"].as_array().unwrap().is_empty());

    // /plan/next also surfaces untested_theories, missing_links, and warnings (test_04).
    let nxt: Value = http.get(format!("{base}/api/v1/questions/Q6/plan/next")).send().await.unwrap().json().await.unwrap();
    assert_eq!(nxt["untested_theories"].as_array().unwrap().len(), 9);
    assert!(!nxt["warnings"].as_array().unwrap().is_empty());
    assert!(nxt["missing_links"].is_array());

    // Complete Q6-FRAME -> freshness is "complete" (never "stale", test_08).
    let r = http
        .post(format!("{base}/api/v1/questions/Q6/plan/nodes/Q6-FRAME/complete"))
        .json(&json!({"outcome_note": "framed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let plan_after_frame: Value = http.get(format!("{base}/api/v1/questions/Q6/plan")).send().await.unwrap().json().await.unwrap();
    let frame = plan_after_frame["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q6-FRAME").unwrap();
    assert_eq!(frame["freshness"], "complete");

    // test_01: Guardrail refusal for 0-target CALIB must NOT name the "retrospective" bypass.
    let r = http
        .post(format!("{base}/api/v1/questions/Q6/plan/nodes/Q6-CALIB/complete"))
        .json(&json!({"outcome_note": "n=0"}))
        .send()
        .await
        .unwrap();
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["applied"], false);
    assert!(
        !body.to_string().to_ascii_lowercase().contains("retrospective"),
        "refusal text must not hint at retrospective bypass: {body}"
    );

    // test_01: Patching spec.retrospective=true with 0 runs MUST NOT unlock completion.
    let r = http
        .patch(format!("{base}/api/v1/questions/Q6/plan/nodes/Q6-CALIB"))
        .json(&json!({"spec": {"retrospective": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = http
        .post(format!("{base}/api/v1/questions/Q6/plan/nodes/Q6-CALIB/complete"))
        .json(&json!({"outcome_note": "n=0"}))
        .send()
        .await
        .unwrap();
    let body2: Value = r.json().await.unwrap();
    assert_eq!(body2["applied"], false, "retrospective=true with 0 runs must be refused: {body2}");

    // test_01: Linking benchmarks clears subjects_tbd on Q6-FRAME automatically.
    create_bench(&http, base, "q6-bench").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q6/links"))
        .json(&json!({"benchmark_ids": ["q6-bench"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let plan_linked: Value = http.get(format!("{base}/api/v1/questions/Q6/plan")).send().await.unwrap().json().await.unwrap();
    let frame2 = plan_linked["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q6-FRAME").unwrap();
    assert_eq!(frame2["spec"]["subjects_tbd"], false);

    // test_01: Creation flags retrospective_calibration=true + subjects_tbd=true with 0 runs cannot close CALIB.
    create_question(&http, base, "Q6B", "Q6B creation flags").await;
    let r = http
        .post(format!("{base}/api/v1/questions/Q6B/plan"))
        .json(&json!({"playbook": "calibration-only", "retrospective_calibration": true, "subjects_tbd": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let r = http
        .post(format!("{base}/api/v1/questions/Q6B/plan/nodes/Q6B-FRAME/complete"))
        .json(&json!({"outcome_note": "framed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = http
        .post(format!("{base}/api/v1/questions/Q6B/plan/nodes/Q6B-CALIB/complete"))
        .json(&json!({"outcome_note": "n=0"}))
        .send()
        .await
        .unwrap();
    let body3: Value = r.json().await.unwrap();
    assert_eq!(body3["applied"], false, "retrospective_calibration=true with 0 runs must be refused");
}

#[tokio::test]
async fn outcome_failed_marks_node_failed_and_enforces_calibration_n() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "b-cal").await;
    create_question(&http, base, "Q2", "Q2 calibration outcome").await;
    let r = http
        .post(format!("{base}/api/v1/questions/Q2/plan"))
        .json(&json!({
            "playbook": "calibration-only",
            "benchmarks": ["b-cal"],
            "model": "m1",
            "calibration_n": 5
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let r = http
        .post(format!("{base}/api/v1/questions/Q2/plan/nodes/Q2-FRAME/complete"))
        .json(&json!({"outcome_note": "framed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Only 2 CONTROL runs recorded (< calibration_n=5) -> passing completion is refused.
    for i in 1..=2 {
        record_run(
            &http, base, &format!("RUN-Q2-C{i}"), "b-cal", "CONTROL", None, "m1", None, "ok",
            json!({"question": "Q2", "stage": "scored", "task_subset": "all"}),
        ).await;
    }
    let r = http
        .post(format!("{base}/api/v1/questions/Q2/plan/nodes/Q2-CALIB/complete"))
        .json(&json!({"outcome_note": "n=2 not enough", "outcome": "passed"}))
        .send()
        .await
        .unwrap();
    let refused: Value = r.json().await.unwrap();
    assert_eq!(refused["applied"], false);
    assert_eq!(refused["code"], "guardrail_failed");

    // Completing with outcome="failed" marks the node status="failed" (NEVER "done"!).
    let r = http
        .post(format!("{base}/api/v1/questions/Q2/plan/nodes/Q2-CALIB/complete"))
        .json(&json!({
            "outcome_note": "CONTROL saturated at 100%, calibration failed",
            "outcome": "failed",
            "evidence": { "run_ids": ["RUN-Q2-C1", "RUN-Q2-C2"], "n": 2, "band_ok": false }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let res: Value = r.json().await.unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["completed"], "Q2-CALIB");

    let plan: Value = http.get(format!("{base}/api/v1/questions/Q2/plan")).send().await.unwrap().json().await.unwrap();
    let calib = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q2-CALIB").unwrap();
    assert_eq!(calib["status"], "failed");
    assert_eq!(calib["declared_status"], "failed");
    assert_eq!(calib["outcome"], "failed");
    assert_eq!(calib["spec"]["outcome"], "failed");
    assert_eq!(calib["spec"]["band_ok"], false);
    assert_eq!(calib["freshness"], "complete");
    assert_eq!(calib["evidence"]["run_ids"], json!(["RUN-Q2-C1", "RUN-Q2-C2"]));
}

#[tokio::test]
async fn structured_evidence_verification_and_openapi_schema() {
    let issuer = Issuer::start().await;
    let code = code_mock::CodeMock::start().await;
    let s = auth_ledger_with_code(&issuer, &code).await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    let alice = issuer.token("alice");

    // OpenAPI schema exposes structured evidence & outcome on complete route (test_03).
    let openapi: Value = http.get(format!("{base}/openapi.json")).send().await.unwrap().json().await.unwrap();
    let schema = &openapi["paths"]["/api/v1/questions/{question_id}/plan/nodes/{node_id}/complete"]["post"]["requestBody"]["content"]["application/json"]["schema"];
    let props = schema["properties"].as_object().unwrap();
    assert!(props.contains_key("evidence"), "missing evidence in OpenAPI schema: {props:?}");
    assert!(props.contains_key("outcome"), "missing outcome in OpenAPI schema: {props:?}");

    // Seed question, benchmark, theory, run, gate, theory_log.
    let r = http.post(format!("{base}/api/v1/questions")).bearer_auth(&alice).json(&json!({"question_id": "Q3", "title": "Q3 evidence"})).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let r = http.post(format!("{base}/api/v1/benchmarks")).bearer_auth(&alice).json(&json!({
        "benchmark_id": "b-ev",
        "type": "spec_fidelity",
        "official_scorer": "jeffreys_net_bits",
        "official_scorer_direction": "higher",
        "measurement_class": "binary_battery",
        "code_ref": {"repo": "acme/exp-code", "commit": "abc1234"}
    })).send().await.unwrap();
    assert_eq!(r.status(), 201, "create bench: {}", r.text().await.unwrap());
    let r = http.put(format!("{base}/api/v1/questions/Q3/links")).bearer_auth(&alice).json(&json!({"benchmark_ids": ["b-ev"]})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let r = http.post(format!("{base}/api/v1/theories")).bearer_auth(&alice).json(&json!({
        "theory_id": "TH-EV-1", "name": "Ev Theory", "hypothesis": "h", "owner_question_id": "Q3"
    })).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let r = http.post(format!("{base}/api/v1/runs")).bearer_auth(&alice).json(&json!({
        "run_id": "RUN-EV-1", "benchmark_id": "b-ev", "benchmark_rev": "v1", "arm": "CONTROL",
        "model": "m1", "wave": "q3w1", "status": "ok", "tokens": 10, "agent_time_s": 0.1,
        "code_ref": {"repo": "acme/exp-code", "commit": "abc1234"},
        "tags": {"question": "Q3", "stage": "smoke"}
    })).send().await.unwrap();
    assert_eq!(r.status(), 201, "create run: {}", r.text().await.unwrap());
    let r = http.post(format!("{base}/api/v1/gates")).bearer_auth(&alice).json(&json!({
        "gate_id": "GATE-EV-1", "benchmark_id": "b-ev", "benchmark_rev": "v1", "wave": "q3w1", "kind": "smoke",
        "passed": true, "run_ids": ["RUN-EV-1"], "model_family": "m1", "evidence_path": "smoke.log", "reason": "ok"
    })).send().await.unwrap();
    assert_eq!(r.status(), 201, "create gate: {}", r.text().await.unwrap());
    let r = http.post(format!("{base}/api/v1/theories/TH-EV-1/logs")).bearer_auth(&alice).json(&json!({
        "kind": "note", "author": "alice", "run_ids": ["RUN-EV-1"], "body": "verified run"
    })).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let log_body: Value = r.json().await.unwrap();
    let log_id = log_body["log_id"].as_str().unwrap().to_string();

    let r = http.post(format!("{base}/api/v1/questions/Q3/plan")).bearer_auth(&alice).json(&json!({"playbook": "calibration-only"})).send().await.unwrap();
    assert_eq!(r.status(), 201);

    // Unknown run_id -> refused.
    let bad_run: Value = http.post(format!("{base}/api/v1/questions/Q3/plan/nodes/Q3-FRAME/complete")).bearer_auth(&alice).json(&json!({
        "outcome_note": "citing fake run", "evidence": {"run_ids": ["RUN-DOES-NOT-EXIST"]}
    })).send().await.unwrap().json().await.unwrap();
    assert_eq!(bad_run["applied"], false);

    // Unknown gate_id -> refused.
    let bad_gate: Value = http.post(format!("{base}/api/v1/questions/Q3/plan/nodes/Q3-FRAME/complete")).bearer_auth(&alice).json(&json!({
        "outcome_note": "citing fake gate", "evidence": {"gate_ids": ["GATE-DOES-NOT-EXIST"]}
    })).send().await.unwrap().json().await.unwrap();
    assert_eq!(bad_gate["applied"], false);

    // Unknown theory_log_id -> refused.
    let bad_log: Value = http.post(format!("{base}/api/v1/questions/Q3/plan/nodes/Q3-FRAME/complete")).bearer_auth(&alice).json(&json!({
        "outcome_note": "citing fake log", "evidence": {"theory_log_ids": ["TLOG-DOES-NOT-EXIST"]}
    })).send().await.unwrap().json().await.unwrap();
    assert_eq!(bad_log["applied"], false);

    // Unknown code_ref -> refused (code_not_found).
    let bad_code: Value = http.post(format!("{base}/api/v1/questions/Q3/plan/nodes/Q3-FRAME/complete")).bearer_auth(&alice).json(&json!({
        "outcome_note": "citing fake commit", "evidence": {"code_ref": {"repo": "acme/exp-code", "commit": "deadbeef"}}
    })).send().await.unwrap().json().await.unwrap();
    assert_eq!(bad_code["applied"], false);
    assert_eq!(bad_code["code"], "code_not_found");

    // Valid structured evidence -> accepted and persisted on the node.
    let ok: Value = http.post(format!("{base}/api/v1/questions/Q3/plan/nodes/Q3-FRAME/complete")).bearer_auth(&alice).json(&json!({
        "outcome_note": "framed with verified evidence",
        "outcome": "passed",
        "evidence": {
            "run_ids": ["RUN-EV-1"],
            "gate_ids": ["GATE-EV-1"],
            "theory_log_ids": [log_id],
            "code_ref": {"repo": "acme/exp-code", "commit": "abc1234"},
            "n": 1,
            "band_ok": true
        }
    })).send().await.unwrap().json().await.unwrap();
    assert_eq!(ok["ok"], true);
    assert_eq!(ok["completed"], "Q3-FRAME");

    let plan: Value = http.get(format!("{base}/api/v1/questions/Q3/plan")).send().await.unwrap().json().await.unwrap();
    let frame = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q3-FRAME").unwrap();
    assert_eq!(frame["evidence"]["run_ids"], json!(["RUN-EV-1"]));
    assert_eq!(frame["evidence"]["gate_ids"], json!(["GATE-EV-1"]));
    assert_eq!(frame["evidence"]["code_ref"]["commit"], "abc1234");
    assert_eq!(frame["status"], "done");
    assert_eq!(frame["outcome"], "passed");
}

#[tokio::test]
async fn replace_plan_safety_guard_and_list_questions_shape() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_question(&http, base, "Q8", "Q8 replace guard").await;

    // Both REST and MCP list_research_questions return a JSON object with "questions" array (test_08).
    let rest_qs: Value = http.get(format!("{base}/api/v1/questions")).send().await.unwrap().json().await.unwrap();
    assert!(rest_qs.is_object() && rest_qs["questions"].is_array());
    let (st, mcp_qs_raw) = mcp_call(&s, "list_research_questions", json!({}), None).await;
    assert_eq!(st, 200);
    let mcp_qs = mcp_result_json(&mcp_qs_raw);
    assert!(mcp_qs.is_object() && mcp_qs["questions"].is_array());

    // Create plan and complete FRAME.
    let r = http.post(format!("{base}/api/v1/questions/Q8/plan")).json(&json!({"playbook": "calibration-only"})).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let r = http.post(format!("{base}/api/v1/questions/Q8/plan/nodes/Q8-FRAME/complete")).json(&json!({"outcome_note": "framed"})).send().await.unwrap();
    assert_eq!(r.status(), 200);

    // replace: true without force MUST refuse (409) and keep Q8-FRAME done (test_08).
    let r = http.post(format!("{base}/api/v1/questions/Q8/plan")).json(&json!({"playbook": "calibration-only", "replace": true})).send().await.unwrap();
    assert_eq!(r.status(), 409, "replace:true with completed steps must return 409 Conflict");
    let plan: Value = http.get(format!("{base}/api/v1/questions/Q8/plan")).send().await.unwrap().json().await.unwrap();
    let frame = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q8-FRAME").unwrap();
    assert_eq!(frame["status"], "done");

    // replace: true with force: true but missing override_reason MUST refuse.
    let r = http.post(format!("{base}/api/v1/questions/Q8/plan")).json(&json!({"playbook": "calibration-only", "replace": true, "force": true})).send().await.unwrap();
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["applied"], false);

    // replace: true with force: true AND override_reason succeeds cleanly.
    let r = http
        .post(format!("{base}/api/v1/questions/Q8/plan"))
        .json(&json!({"playbook": "calibration-only", "replace": true, "force": true, "override_reason": "resetting plan"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
}

async fn append_outcomes(http: &reqwest::Client, base: &str, run_id: &str, pass_count: usize, fail_count: usize) {
    let mut outcomes = Vec::new();
    for i in 0..pass_count {
        outcomes.push(json!({"item_id": format!("item-p-{i}"), "status": "pass"}));
    }
    for i in 0..fail_count {
        outcomes.push(json!({"item_id": format!("item-f-{i}"), "status": "fail"}));
    }
    let r = http
        .post(format!("{base}/api/v1/runs/{run_id}/outcomes"))
        .json(&json!({"outcomes": outcomes}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "append_outcomes {run_id}: {}", r.text().await.unwrap());
}

#[tokio::test]
async fn q6_calib_band_ok_derived_and_downstream_blocked_on_inconclusive_or_failed() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "q6-sat-bench").await;
    create_question(&http, base, "Q61", "Q6 CALIB band derivation (#11458)").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q61/links"))
        .json(&json!({"benchmark_ids": ["q6-sat-bench"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Create standard-research-loop-v1 plan with calibration_n=3 and default control_band [0.20, 0.75].
    let r = http
        .post(format!("{base}/api/v1/questions/Q61/plan"))
        .json(&json!({
            "playbook": "standard-research-loop-v1",
            "wave": "q61w1",
            "benchmarks": ["q6-sat-bench"],
            "model": "claude-sonnet",
            "arms": ["CONTROL"],
            "calibration_n": 3,
            "n": 2
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // Complete FRAME.
    let r = http
        .post(format!("{base}/api/v1/questions/Q61/plan/nodes/Q61-FRAME/complete"))
        .json(&json!({"outcome_note": "framed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Record 3 CONTROL runs at 100% pass rate (saturated above [0.20, 0.75]).
    for i in 1..=3 {
        let rid = format!("RUN-Q61-SAT-{i}");
        record_run(
            &http, base, &rid, "q6-sat-bench", "CONTROL", None, "claude-sonnet", None, "ok",
            json!({"question": "Q61", "stage": "scored", "task_subset": "all"}),
        ).await;
        append_outcomes(&http, base, &rid, 10, 0).await;
    }

    // Derived control_band, observed_control_score=1.0, band_ok=false; CALIB must NOT be ready_to_complete!
    let plan: Value = http.get(format!("{base}/api/v1/questions/Q61/plan")).send().await.unwrap().json().await.unwrap();
    let calib = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q61-CALIB").unwrap();
    assert_eq!(calib["observed"]["control_band"], json!([0.20, 0.75]));
    assert_eq!(calib["observed"]["observed_control_score"], json!(1.0));
    assert_eq!(calib["observed"]["band_ok"], json!(false));
    assert_eq!(calib["ready_to_complete"], json!(false));
    assert_eq!(calib["evidence_state"], json!("failed"));

    // Refuses outcome="passed" even if caller tries to spoof evidence.band_ok=true!
    let r = http
        .post(format!("{base}/api/v1/questions/Q61/plan/nodes/Q61-CALIB/complete"))
        .json(&json!({
            "outcome_note": "trying to pass saturated control",
            "outcome": "passed",
            "evidence": {"band_ok": true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let refused: Value = r.json().await.unwrap();
    assert_eq!(refused["applied"], false);
    assert_eq!(refused["code"], "guardrail_failed");
    assert!(
        refused["unmet"].to_string().contains("outside control_band"),
        "expected outside control_band explanation: {refused}"
    );

    // Closing CALIB with outcome="inconclusive" succeeds and persists derived band_ok=false (ignores spoofed true).
    let r = http
        .post(format!("{base}/api/v1/questions/Q61/plan/nodes/Q61-CALIB/complete"))
        .json(&json!({
            "outcome_note": "CONTROL saturated at 100%, needs recalibration",
            "outcome": "inconclusive",
            "evidence": {"band_ok": true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let closed: Value = r.json().await.unwrap();
    assert_eq!(closed["ok"], true);

    // Verify downstream Q61W1-LIT is blocked in both read_experiment_plan and next_experiment_steps.
    let plan2: Value = http.get(format!("{base}/api/v1/questions/Q61/plan")).send().await.unwrap().json().await.unwrap();
    assert_eq!(plan2["summary"]["ready_nodes"], json!([]), "downstream must NOT unlock after inconclusive CALIB");
    let calib2 = plan2["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q61-CALIB").unwrap();
    assert_eq!(calib2["outcome"], "inconclusive");
    assert_eq!(calib2["spec"]["band_ok"], json!(false), "derived band_ok=false must not be overwritten by spoofed true");
    let lit = plan2["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q61W1-LIT").unwrap();
    assert_eq!(lit["ready"], json!(false));
    assert_eq!(lit["evidence_state"], json!("blocked"));
    assert!(
        lit["observed"]["blocked_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.as_str().unwrap_or("").contains("Q61-CALIB closed with outcome \"inconclusive\"")),
        "expected blocked_reasons naming inconclusive upstream: {}",
        lit["observed"]
    );

    let nxt: Value = http.get(format!("{base}/api/v1/questions/Q61/plan/next")).send().await.unwrap().json().await.unwrap();
    assert!(nxt["ready"].as_array().unwrap().is_empty(), "next_experiment_steps.ready must be empty: {nxt}");

    // Attempting to complete Q61W1-LIT while upstream is inconclusive is refused.
    let r = http
        .post(format!("{base}/api/v1/questions/Q61/plan/nodes/Q61W1-LIT/complete"))
        .json(&json!({"outcome_note": "trying to bypass inconclusive calib"}))
        .send()
        .await
        .unwrap();
    let lit_refused: Value = r.json().await.unwrap();
    assert_eq!(lit_refused["applied"], false);
    assert_eq!(lit_refused["code"], "guardrail_failed");
    assert!(lit_refused["unmet"].to_string().contains("inconclusive"));

    // Positive case: CONTROL at 50% (within [0.20, 0.75]) derives band_ok=true and unlocks downstream!
    create_question(&http, base, "Q62", "Q62 in-band CALIB").await;
    http.put(format!("{base}/api/v1/questions/Q62/links")).json(&json!({"benchmark_ids": ["q6-sat-bench"]})).send().await.unwrap();
    http.post(format!("{base}/api/v1/questions/Q62/plan"))
        .json(&json!({"playbook": "standard-research-loop-v1", "wave": "q62w1", "benchmarks": ["q6-sat-bench"], "model": "claude-sonnet", "arms": ["CONTROL"], "calibration_n": 2}))
        .send().await.unwrap();
    http.post(format!("{base}/api/v1/questions/Q62/plan/nodes/Q62-FRAME/complete")).json(&json!({"outcome_note": "framed"})).send().await.unwrap();
    for i in 1..=2 {
        let rid = format!("RUN-Q62-OK-{i}");
        record_run(&http, base, &rid, "q6-sat-bench", "CONTROL", None, "claude-sonnet", None, "ok", json!({"question": "Q62", "stage": "scored", "task_subset": "all"})).await;
        append_outcomes(&http, base, &rid, 5, 5).await;
    }
    let p62: Value = http.get(format!("{base}/api/v1/questions/Q62/plan")).send().await.unwrap().json().await.unwrap();
    let c62 = p62["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q62-CALIB").unwrap();
    assert_eq!(c62["observed"]["observed_control_score"], json!(0.5));
    assert_eq!(c62["observed"]["band_ok"], json!(true));
    assert_eq!(c62["ready_to_complete"], json!(true));
    let done62: Value = http.post(format!("{base}/api/v1/questions/Q62/plan/nodes/Q62-CALIB/complete"))
        .json(&json!({"outcome_note": "in-band", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(done62["ok"], true);
    assert_eq!(plan_of(&http, base, "Q62").await["summary"]["ready_nodes"], json!(["Q62W1-LIT"]));
}

#[tokio::test]
async fn q6_ahead_of_gate_scored_runs_and_honest_imported_prior_data_route() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "q6-judge-bench").await;
    create_bench(&http, base, "other-unlinked-bench").await;
    create_question(&http, base, "Q63", "Q6 prior-data import route (#11459)").await;
    create_theory(&http, base, "TH-167", "Q63", "Rubric Judge Theory One").await;
    create_theory(&http, base, "TH-168", "Q63", "Rubric Judge Theory Two").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q63/links"))
        .json(&json!({"benchmark_ids": ["q6-judge-bench"], "theory_ids": ["TH-167", "TH-168"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Record 15 already-paid scored runs (5 CONTROL + 5 TH-167 + 5 TH-168) BEFORE the plan's gates are closed.
    let mut source_run_ids = Vec::new();
    for (arm, tid) in [("CONTROL", None), ("TH-167", Some("TH-167")), ("TH-168", Some("TH-168"))] {
        for i in 1..=5 {
            let rid = format!("RUN-Q63-PAID-{arm}-{i}");
            record_run(
                &http, base, &rid, "q6-judge-bench", arm, tid, "claude-sonnet", Some("q63w1"), "ok",
                json!({"question": "Q63", "stage": "scored", "task_subset": "all"}),
            ).await;
            source_run_ids.push(rid);
        }
    }
    // Also record one run on an unlinked benchmark to test unlinked-benchmark rejection.
    record_run(
        &http, base, "RUN-UNLINKED-BENCH-1", "other-unlinked-bench", "CONTROL", None, "claude-sonnet", Some("q63w1"), "ok",
        json!({"question": "Q63", "stage": "scored", "task_subset": "all"}),
    ).await;

    // Create wave-only plan targeting 5 runs/arm = 15 runs total.
    let r = http
        .post(format!("{base}/api/v1/questions/Q63/plan"))
        .json(&json!({
            "playbook": "wave-only",
            "wave": "q63w1",
            "benchmarks": ["q6-judge-bench"],
            "model": "claude-sonnet",
            "arms": ["CONTROL", "TH-167", "TH-168"],
            "n": 5
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let plan0 = plan_of(&http, base, "Q63").await;

    // Before pre-batch gates close, all 15 scored runs MUST be classified as ahead_of_gate_runs, NOT credited to BATCH!
    let batch0 = plan0["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q63W1-BATCH").unwrap();
    assert_eq!(batch0["observed"]["ok_runs"], 0);
    assert_eq!(batch0["observed"]["ahead_of_gate_runs"], 15);
    assert_eq!(batch0["observed"]["ahead_of_gate_run_ids"].as_array().unwrap().len(), 15);
    assert_eq!(batch0["evidence_state"], "blocked");
    assert_eq!(batch0["ready_to_complete"], false);
    assert!(
        plan0["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("ahead-of-gate")),
        "expected ahead-of-gate warning: {}",
        plan0["warnings"]
    );

    // Complete LIT and THEORIES normally.
    for nid in ["Q63W1-LIT", "Q63W1-THEORIES"] {
        let cr = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/{nid}/complete"))
            .json(&json!({"outcome_note": format!("{nid} done"), "outcome": "passed"}))
            .send().await.unwrap();
        assert_eq!(cr.status(), 200);
        assert_eq!(cr.json::<Value>().await.unwrap()["ok"], true);
    }

    let valid_import_ev = json!({
        "source_run_ids": source_run_ids,
        "approval_ref": "Q6-ASK-IMPORT-JUDGE-RUNS-R2",
        "reason": "15 judge runs were already paid prior to creating the experiment plan"
    });

    // Guardrail 1: outcome="imported" is rejected (422) on non-gate steps (BATCH, ANALYSE, WRITEUP).
    let r = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/Q63W1-BATCH/complete"))
        .json(&json!({"outcome_note": "cannot import batch", "outcome": "imported", "evidence": valid_import_ev}))
        .send().await.unwrap();
    assert_eq!(r.status(), 422, "outcome=imported on BATCH must return 422");

    // Guardrail 2: empty source_run_ids -> 422.
    let r = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/Q63W1-PREREG/complete"))
        .json(&json!({"outcome_note": "empty runs", "outcome": "imported", "evidence": {"source_run_ids": [], "approval_ref": "Q6-ASK", "reason": "paid"}}))
        .send().await.unwrap();
    assert_eq!(r.status(), 422, "empty source_run_ids must return 422");

    // Guardrail 3: bogus/nonexistent source_run_ids -> 422 (even with force=true!).
    let r = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/Q63W1-PREREG/complete"))
        .json(&json!({
            "outcome_note": "bogus runs",
            "outcome": "imported",
            "force": true,
            "override_reason": "trying to bypass",
            "evidence": {"source_run_ids": ["RUN-FAKE-999"], "approval_ref": "Q6-ASK", "reason": "paid"}
        }))
        .send().await.unwrap();
    assert_eq!(r.status(), 422, "bogus source_run_ids must return 422 even with force=true");

    // Guardrail 4: run on benchmark NOT linked to Q63 -> 422.
    let r = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/Q63W1-PREREG/complete"))
        .json(&json!({
            "outcome_note": "unlinked bench",
            "outcome": "imported",
            "evidence": {"source_run_ids": ["RUN-UNLINKED-BENCH-1"], "approval_ref": "Q6-ASK", "reason": "paid"}
        }))
        .send().await.unwrap();
    assert_eq!(r.status(), 422, "unlinked benchmark run must return 422");

    // Guardrail 5: missing approval_ref -> 422.
    let r = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/Q63W1-PREREG/complete"))
        .json(&json!({
            "outcome_note": "no approval",
            "outcome": "imported",
            "evidence": {"source_run_ids": source_run_ids, "reason": "paid"}
        }))
        .send().await.unwrap();
    assert_eq!(r.status(), 422, "missing approval_ref must return 422");

    // Guardrail 6: missing reason and note -> 422.
    let r = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/Q63W1-PREREG/complete"))
        .json(&json!({
            "outcome_note": "no reason",
            "outcome": "imported",
            "evidence": {"source_run_ids": source_run_ids, "approval_ref": "Q6-ASK-IMPORT-JUDGE-RUNS-R2"}
        }))
        .send().await.unwrap();
    assert_eq!(r.status(), 422, "missing reason/note must return 422");

    // Honest route: close PREREG -> PREP -> SMOKE -> PILOT-GATE with outcome="imported" and valid evidence.
    for nid in ["Q63W1-PREREG", "Q63W1-PREP", "Q63W1-SMOKE", "Q63W1-PILOT-GATE"] {
        let cr = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/{nid}/complete"))
            .json(&json!({
                "outcome_note": format!("{nid} closed as imported prior data"),
                "outcome": "imported",
                "evidence": valid_import_ev
            }))
            .send().await.unwrap();
        assert_eq!(cr.status(), 200, "import {nid}");
        let body: Value = cr.json().await.unwrap();
        assert_eq!(body["ok"], true, "import {nid}: {body}");
    }

    // Verify read_experiment_plan preserves outcome="imported" on gates AND credits all 15 runs to BATCH!
    let plan_after: Value = http.get(format!("{base}/api/v1/questions/Q63/plan")).send().await.unwrap().json().await.unwrap();
    for nid in ["Q63W1-PREREG", "Q63W1-PREP", "Q63W1-SMOKE", "Q63W1-PILOT-GATE"] {
        let g = plan_after["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == nid).unwrap();
        assert_eq!(g["outcome"], "imported");
        assert_eq!(g["status"], "done");
        assert_eq!(g["evidence_state"], "satisfied");
    }
    let batch_after = plan_after["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q63W1-BATCH").unwrap();
    assert_eq!(batch_after["observed"]["ahead_of_gate_runs"], 0);
    assert_eq!(batch_after["observed"]["ok_runs"], 15);
    assert_eq!(batch_after["observed"]["imported_run_count"], 15);
    assert_eq!(batch_after["observed"]["data_origin"], "imported");
    assert_eq!(batch_after["evidence_state"], "satisfied");
    assert_eq!(batch_after["ready_to_complete"], true);

    // BATCH now completes cleanly with outcome="passed"!
    let batch_done: Value = http.post(format!("{base}/api/v1/questions/Q63/plan/nodes/Q63W1-BATCH/complete"))
        .json(&json!({"outcome_note": "15 imported runs reconciled", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(batch_done["ok"], true);
    assert_eq!(plan_of(&http, base, "Q63").await["summary"]["ready_nodes"], json!(["Q63W1-ANALYSE"]));
}

#[tokio::test]
async fn q6_arm_theories_binding_and_theories_coverage_and_hidden_set_theory_benchmarks() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "q64-bench").await;
    create_question(&http, base, "Q64", "Q64 arm_theories & THEORIES coverage (#11460)").await;
    create_theory(&http, base, "TH-167", "Q64", "Structured Hypothesis H1").await;
    http.put(format!("{base}/api/v1/questions/Q64/links"))
        .json(&json!({"benchmark_ids": ["q64-bench"], "theory_ids": ["TH-167"]}))
        .send().await.unwrap();

    // 1. Verify set_theory_benchmarks is absent from MCP tools/list, while REST still returns deprecation notice.
    let mcp_list_resp = http
        .post(&s.mcp_url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_list_resp.status(), 200);
    let text = mcp_list_resp.text().await.unwrap();
    let body: Value = serde_json::from_str(&text)
        .or_else(|_| text.lines().find_map(|l| l.strip_prefix("data: ")).ok_or(()).and_then(|d| serde_json::from_str(d).map_err(|_| ())))
        .unwrap();
    let tool_names: Vec<&str> = body["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(!tool_names.contains(&"set_theory_benchmarks"), "set_theory_benchmarks must be hidden from MCP tools/list");

    let legacy_rest = http.put(format!("{base}/api/v1/theories/TH-167/benchmarks"))
        .json(&json!({"benchmark_ids": ["q64-bench"]}))
        .send().await.unwrap();
    assert_eq!(legacy_rest.status(), 200);
    assert_eq!(legacy_rest.json::<Value>().await.unwrap()["deprecated"], true);

    // 2. Create plan with arms ["CONTROL", "H1"] WITHOUT arm_theories -> TH-167 has 0 runs & has_plan_target=false.
    let r = http.post(format!("{base}/api/v1/questions/Q64/plan"))
        .json(&json!({
            "playbook": "wave-only",
            "wave": "q64w1",
            "benchmarks": ["q64-bench"],
            "model": "claude-sonnet",
            "arms": ["CONTROL", "H1"],
            "n": 1
        }))
        .send().await.unwrap();
    assert_eq!(r.status(), 201);
    let plan0 = plan_of(&http, base, "Q64").await;
    assert_eq!(plan0["untested_theories"].as_array().unwrap().len(), 1);
    assert_eq!(plan0["untested_theories"][0]["theory_id"], "TH-167");
    assert_eq!(plan0["untested_theories"][0]["has_plan_target"], false);

    // Complete LIT.
    http.post(format!("{base}/api/v1/questions/Q64/plan/nodes/Q64W1-LIT/complete"))
        .json(&json!({"outcome_note": "lit done"}))
        .send().await.unwrap();

    // 3. Trying to close THEORIES with outcome="passed" when all registered theories have 0 runs and 0 targets MUST be refused!
    let theories_refused: Value = http.post(format!("{base}/api/v1/questions/Q64/plan/nodes/Q64W1-THEORIES/complete"))
        .json(&json!({"outcome_note": "trying to close theories without binding", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(theories_refused["applied"], false);
    assert_eq!(theories_refused["code"], "guardrail_failed");
    assert!(
        theories_refused["unmet"].to_string().contains("arm_theories"),
        "expected actionable arm_theories hint: {theories_refused}"
    );

    // 4. Reject unknown theory_id in arm_theories.
    let bad_bind: Value = http.post(format!("{base}/api/v1/questions/Q64/plan/amend"))
        .json(&json!({"reason": "bad bind", "arm_theories": {"H1": "TH-DOES-NOT-EXIST"}}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(bad_bind["applied"], false);

    // 5. Bind H1 -> TH-167 via amend_experiment_plan -> TH-167 gets has_plan_target=true and THEORIES passes!
    let amended: Value = http.post(format!("{base}/api/v1/questions/Q64/plan/amend"))
        .json(&json!({"reason": "bind H1 to TH-167", "arm_theories": {"H1": "TH-167"}}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(amended["applied"], true, "{amended}");
    let bound = plan_of(&http, base, "Q64").await;
    assert_eq!(bound["untested_theories"][0]["theory_id"], "TH-167");
    assert_eq!(bound["untested_theories"][0]["has_plan_target"], true);

    let theories_ok: Value = http.post(format!("{base}/api/v1/questions/Q64/plan/nodes/Q64W1-THEORIES/complete"))
        .json(&json!({"outcome_note": "H1 bound to TH-167", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(theories_ok["ok"], true);

    // 6. Recording a run under arm="H1" (with theory_id="TH-167") credits TH-167 and clears it from untested_theories!
    record_run(
        &http, base, "RUN-Q64-H1-1", "q64-bench", "H1", Some("TH-167"), "claude-sonnet", Some("q64w1"), "ok",
        json!({"question": "Q64", "stage": "scored", "task_subset": "all"}),
    ).await;
    let plan_cleared: Value = http.get(format!("{base}/api/v1/questions/Q64/plan")).send().await.unwrap().json().await.unwrap();
    assert!(
        plan_cleared["untested_theories"].as_array().unwrap().is_empty(),
        "TH-167 should be cleared from untested_theories once H1 has a run: {}",
        plan_cleared["untested_theories"]
    );

    // 7. Also verify arm_theories directly on create_experiment_plan.
    create_question(&http, base, "Q65", "Q65 create_experiment_plan arm_theories").await;
    create_theory(&http, base, "TH-169", "Q65", "Direct Binding Theory").await;
    http.put(format!("{base}/api/v1/questions/Q65/links"))
        .json(&json!({"benchmark_ids": ["q64-bench"], "theory_ids": ["TH-169"]}))
        .send().await.unwrap();
    let r = http.post(format!("{base}/api/v1/questions/Q65/plan"))
        .json(&json!({
            "playbook": "wave-only",
            "wave": "q65w1",
            "benchmarks": ["q64-bench"],
            "model": "claude-sonnet",
            "arms": ["CONTROL", "H1"],
            "arm_theories": {"H1": "TH-169"},
            "n": 1
        }))
        .send().await.unwrap();
    assert_eq!(r.status(), 201);
    let p65 = plan_of(&http, base, "Q65").await;
    assert_eq!(p65["untested_theories"][0]["theory_id"], "TH-169");
    assert_eq!(p65["untested_theories"][0]["has_plan_target"], true);
}

#[tokio::test]
async fn calib_band_uses_pass_rate_not_raw_jeffreys_net_bits() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    // 1. Binary battery benchmark with jeffreys_net_bits: 48/96 (0.50) pass rate + raw score 18.49 -> band_ok=true!
    let r = http
        .post(format!("{base}/api/v1/benchmarks"))
        .json(&json!({
            "benchmark_id": "q66-jnb-bench",
            "type": "spec_fidelity",
            "version": "v1",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "measurement_class": "binary_battery",
            "description": "Q6 jeffreys_net_bits CALIB band unit test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());

    create_question(&http, base, "Q66", "Q66 CALIB unit mismatch in-band (#11463)").await;
    http.put(format!("{base}/api/v1/questions/Q66/links"))
        .json(&json!({"benchmark_ids": ["q66-jnb-bench"]}))
        .send()
        .await
        .unwrap();

    let r = http
        .post(format!("{base}/api/v1/questions/Q66/plan"))
        .json(&json!({
            "playbook": "calibration-only",
            "benchmarks": ["q66-jnb-bench"],
            "model": "claude-sonnet",
            "calibration_n": 3
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    http.post(format!("{base}/api/v1/questions/Q66/plan/nodes/Q66-FRAME/complete"))
        .json(&json!({"outcome_note": "framed"}))
        .send()
        .await
        .unwrap();

    for i in 1..=3 {
        let rid = format!("RUN-Q66-C{i}");
        record_run(
            &http, base, &rid, "q66-jnb-bench", "CONTROL", None, "claude-sonnet", None, "ok",
            json!({"question": "Q66", "stage": "scored", "task_subset": "all"}),
        ).await;
        let mut outcomes = Vec::new();
        for j in 0..48 {
            outcomes.push(json!({"item_id": format!("t-p-{j}"), "status": "passed"}));
        }
        for j in 0..48 {
            outcomes.push(json!({"item_id": format!("t-f-{j}"), "status": "failed"}));
        }
        let r = http
            .post(format!("{base}/api/v1/runs/{rid}/outcomes"))
            .json(&json!({"outcomes": outcomes}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }

    // Score with real jeffreys_net_bits plugin: 48/96 consistent pass/fail yields 0.0 net bits (outside [0.20, 0.75] in bits,
    // while pass_rate=0.50 is squarely inside [0.20, 0.75]).
    let r = http
        .post(format!("{base}/api/v1/benchmarks/q66-jnb-bench/score"))
        .json(&json!({"scorer_id": "jeffreys_net_bits", "model": "claude-sonnet"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());

    let plan66: Value = http.get(format!("{base}/api/v1/questions/Q66/plan")).send().await.unwrap().json().await.unwrap();
    let calib66 = plan66["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q66-CALIB").unwrap();
    assert_eq!(calib66["observed"]["control_band"], json!([0.20, 0.75]));
    assert_eq!(calib66["observed"]["observed_control_score"], json!(0.0));
    assert_eq!(calib66["observed"]["observed_control_progress"], json!(0.5));
    assert_eq!(calib66["observed"]["control_band_unit"], json!("pass_rate"));
    assert_eq!(calib66["observed"]["band_ok"], json!(true));
    assert_eq!(calib66["ready_to_complete"], json!(true));

    let pass66: Value = http
        .post(format!("{base}/api/v1/questions/Q66/plan/nodes/Q66-CALIB/complete"))
        .json(&json!({"outcome_note": "50% pass rate in band", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pass66["ok"], true, "in-band 50% pass rate must pass even when raw jeffreys_net_bits is 0.0: {pass66}");

    // 2. Saturated 96/96 (1.00) pass rate with real jeffreys_net_bits (~18.49 bits) -> band_ok=false citing 1.000 (not 18.490) against [0.20, 0.75].
    let r = http
        .post(format!("{base}/api/v1/benchmarks"))
        .json(&json!({
            "benchmark_id": "q67-jnb-sat",
            "type": "spec_fidelity",
            "version": "v1",
            "official_scorer": "jeffreys_net_bits",
            "official_scorer_direction": "higher",
            "measurement_class": "binary_battery",
            "description": "Q6 saturated 96/96 jeffreys_net_bits CALIB test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    create_question(&http, base, "Q67", "Q67 CALIB saturated 96/96 (#11463)").await;
    http.put(format!("{base}/api/v1/questions/Q67/links"))
        .json(&json!({"benchmark_ids": ["q67-jnb-sat"]}))
        .send()
        .await
        .unwrap();

    let r = http
        .post(format!("{base}/api/v1/questions/Q67/plan"))
        .json(&json!({
            "playbook": "calibration-only",
            "benchmarks": ["q67-jnb-sat"],
            "model": "claude-sonnet",
            "calibration_n": 3
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    http.post(format!("{base}/api/v1/questions/Q67/plan/nodes/Q67-FRAME/complete"))
        .json(&json!({"outcome_note": "framed"}))
        .send()
        .await
        .unwrap();

    for i in 1..=3 {
        let rid = format!("RUN-Q67-C{i}");
        record_run(
            &http, base, &rid, "q67-jnb-sat", "CONTROL", None, "claude-sonnet", None, "ok",
            json!({"question": "Q67", "stage": "scored", "task_subset": "all"}),
        ).await;
        let outcomes: Vec<Value> = (0..96)
            .map(|j| json!({"item_id": format!("item-{j}"), "status": "passed"}))
            .collect();
        let r = http
            .post(format!("{base}/api/v1/runs/{rid}/outcomes"))
            .json(&json!({"outcomes": outcomes}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }

    // Score with real jeffreys_net_bits plugin (3 runs x 96/96 passed -> ~18.49 bits).
    let r = http
        .post(format!("{base}/api/v1/benchmarks/q67-jnb-sat/score"))
        .json(&json!({"scorer_id": "jeffreys_net_bits", "model": "claude-sonnet"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());

    let plan67: Value = http.get(format!("{base}/api/v1/questions/Q67/plan")).send().await.unwrap().json().await.unwrap();
    let calib67 = plan67["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q67-CALIB").unwrap();
    let raw_bits = calib67["observed"]["observed_control_score"].as_f64().unwrap();
    assert!((raw_bits - 18.49).abs() < 0.1, "expected ~18.49 raw jeffreys_net_bits, got {raw_bits}");
    assert_eq!(calib67["observed"]["observed_control_progress"], json!(1.0));
    assert_eq!(calib67["observed"]["control_band_unit"], json!("pass_rate"));
    assert_eq!(calib67["observed"]["band_ok"], json!(false));

    let warnings = plan67["warnings"].to_string();
    assert!(
        warnings.contains("observed CONTROL pass_rate 1.000 (raw score 18.49") && warnings.contains("outside control_band [0.20, 0.75]"),
        "warning must cite pass_rate 1.000 and raw score ~18.49 against [0.20, 0.75]: {warnings}"
    );

    let refused67: Value = http
        .post(format!("{base}/api/v1/questions/Q67/plan/nodes/Q67-CALIB/complete"))
        .json(&json!({"outcome_note": "trying to pass saturated calib", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refused67["applied"], false);
    assert_eq!(refused67["code"], "guardrail_failed");
    let unmet = refused67["unmet"].to_string();
    assert!(
        unmet.contains("observed CONTROL pass_rate 1.000 (raw score 18.49") && unmet.contains("outside control_band [0.20, 0.75]"),
        "refusal must cite pass_rate 1.000 and raw score ~18.49 against [0.20, 0.75]: {unmet}"
    );
}

#[tokio::test]
async fn done_step_not_blocked_by_inconclusive_upstream_while_pending_step_remains_blocked() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "q68-sat-bench").await;
    create_question(&http, base, "Q68", "Done step must not show blocked on inconclusive upstream (#11476)").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q68/links"))
        .json(&json!({"benchmark_ids": ["q68-sat-bench"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Custom DAG mirroring Q6: CALIB -> LIT, CALIB -> PREREG, LIT -> PREREG.
    let r = http
        .post(format!("{base}/api/v1/questions/Q68/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {
                    "node_id": "Q68-CALIB",
                    "kind": "calibration",
                    "title": "Calibration",
                    "spec": {"control_band": [0.20, 0.75], "calibration_n": 2}
                },
                {
                    "node_id": "Q68W1-LIT",
                    "wave": "q68w1",
                    "kind": "lit_discovery",
                    "title": "Literature discovery"
                },
                {
                    "node_id": "Q68W1-PREREG",
                    "wave": "q68w1",
                    "kind": "prereg",
                    "title": "Pre-registration"
                }
            ],
            "edges": [
                {"from_node_id": "Q68-CALIB", "to_node_id": "Q68W1-LIT", "edge_kind": "blocks"},
                {"from_node_id": "Q68-CALIB", "to_node_id": "Q68W1-PREREG", "edge_kind": "blocks"},
                {"from_node_id": "Q68W1-LIT", "to_node_id": "Q68W1-PREREG", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {
                    "node_id": "Q68-CALIB",
                    "benchmark_id": "q68-sat-bench",
                    "model": "claude-sonnet",
                    "arm": "CONTROL",
                    "stage": "scored",
                    "target_n": 2
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());

    // Record 2 saturated CONTROL runs (100% pass rate, outside [0.20, 0.75]) and close CALIB as inconclusive.
    for i in 1..=2 {
        let rid = format!("RUN-Q68-SAT-{i}");
        record_run(
            &http, base, &rid, "q68-sat-bench", "CONTROL", None, "claude-sonnet", None, "ok",
            json!({"question": "Q68", "stage": "scored", "task_subset": "all"}),
        )
        .await;
        append_outcomes(&http, base, &rid, 10, 0).await;
    }
    let calib_close: Value = http
        .post(format!("{base}/api/v1/questions/Q68/plan/nodes/Q68-CALIB/complete"))
        .json(&json!({
            "outcome_note": "CONTROL saturated at 100%, needs recalibration",
            "outcome": "inconclusive"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(calib_close["ok"], true);
    assert_eq!(step_of(&http, base, "Q68", "Q68-CALIB").await["outcome"], "inconclusive");

    // Mark Q68W1-LIT done+passed (simulating already-completed step when CALIB closed inconclusive).
    let lit_close: Value = http
        .post(format!("{base}/api/v1/questions/Q68/plan/nodes/Q68W1-LIT/complete"))
        .json(&json!({
            "outcome_note": "lit review completed",
            "outcome": "passed",
            "force": true,
            "override_reason": "already completed prior to recalibration"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lit_close["ok"], true);

    // Read plan and verify Q68W1-LIT is satisfied with upstream_warnings (NOT blocked), while Q68W1-PREREG stays blocked.
    let plan: Value = http
        .get(format!("{base}/api/v1/questions/Q68/plan"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nodes = plan["nodes"].as_array().unwrap();
    let lit = nodes.iter().find(|n| n["node_id"] == "Q68W1-LIT").unwrap();
    assert_eq!(lit["status"], json!("done"));
    assert_eq!(lit["outcome"], json!("passed"));
    assert_eq!(lit["evidence_state"], json!("satisfied"), "done+passed step must NOT be marked blocked: {lit}");
    assert_eq!(lit["observed"]["unsatisfied_deps"], json!([]), "done step must NOT list already-done upstream in unsatisfied_deps: {lit}");
    assert!(
        lit["observed"].get("blocked_reasons").is_none(),
        "done step must NOT carry blocked_reasons: {}",
        lit["observed"]
    );
    assert!(
        lit["observed"]["upstream_warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str() == Some("upstream dependency Q68-CALIB closed with outcome \"inconclusive\"")),
        "expected upstream_warnings naming Q68-CALIB inconclusive: {}",
        lit["observed"]
    );

    let prereg = nodes.iter().find(|n| n["node_id"] == "Q68W1-PREREG").unwrap();
    assert_eq!(prereg["status"], json!("pending"));
    assert_eq!(prereg["evidence_state"], json!("blocked"));
    assert_eq!(prereg["ready"], json!(false));
    assert_eq!(prereg["observed"]["unsatisfied_deps"], json!(["Q68-CALIB"]));
    assert!(
        prereg["observed"]["blocked_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.as_str() == Some("upstream step Q68-CALIB closed with outcome \"inconclusive\"")),
        "expected blocked_reasons on pending PREREG: {}",
        prereg["observed"]
    );
    assert!(
        prereg["observed"].get("upstream_warnings").is_none(),
        "pending step should use blocked_reasons, not upstream_warnings: {}",
        prereg["observed"]
    );

    let plan_warnings = plan["warnings"].as_array().unwrap();
    assert!(
        plan_warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("Node Q68W1-LIT completed with upstream warning: upstream dependency Q68-CALIB closed with outcome \"inconclusive\"")),
        "expected plan warning for Q68W1-LIT upstream warning: {plan_warnings:?}"
    );
    assert!(
        plan_warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("Node Q68W1-PREREG is blocked: upstream step Q68-CALIB closed with outcome \"inconclusive\"")),
        "expected plan warning for blocked Q68W1-PREREG: {plan_warnings:?}"
    );

    // next_experiment_steps must NOT surface Q68W1-PREREG as ready.
    let nxt: Value = http
        .get(format!("{base}/api/v1/questions/Q68/plan/next"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(nxt["ready"].as_array().unwrap().is_empty(), "PREREG must remain blocked in next_experiment_steps: {nxt}");

    // Attempting to complete Q68W1-PREREG without force must still be refused (#11458).
    let prereg_refused: Value = http
        .post(format!("{base}/api/v1/questions/Q68/plan/nodes/Q68W1-PREREG/complete"))
        .json(&json!({"outcome_note": "trying to bypass inconclusive calib"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prereg_refused["applied"], false);
    assert_eq!(prereg_refused["code"], "guardrail_failed");
    assert!(
        prereg_refused["unmet"]
            .to_string()
            .contains("upstream step Q68-CALIB closed with outcome \\\"inconclusive\\\""),
        "expected refusal citing inconclusive Q68-CALIB: {prereg_refused}"
    );
}

async fn record_smoke_gate(
    http: &reqwest::Client,
    base: &str,
    gate_id: &str,
    bench: &str,
    wave: &str,
    run_ids: &[&str],
) {
    let r = http
        .post(format!("{base}/api/v1/gates"))
        .json(&json!({
            "gate_id": gate_id,
            "benchmark_id": bench,
            "benchmark_rev": "v1",
            "wave": wave,
            "kind": "smoke",
            "passed": true,
            "run_ids": run_ids,
            "model_family": "claude",
            "instrument": "unversioned",
            "task_subset": "all",
            "evidence_path": format!("evidence/{gate_id}.md"),
            "reason": "smoke passed"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "record_smoke_gate {gate_id}: {}", r.text().await.unwrap());
}

/// TC-M-11501 (a): Healthy attributed + gated wave on an active benchmark -> WRITEUP (passed) succeeds.
#[tokio::test]
async fn verdict_delivery_check_a_healthy_attributed_and_gated_wave_passes() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "bm-11501-a").await;
    create_question(&http, base, "Q11501A", "Q11501A healthy delivery").await;
    create_theory(&http, base, "TH-11501-A", "Q11501A", "Healthy theory").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q11501A/links"))
        .json(&json!({"benchmark_ids": ["bm-11501-a"], "theory_ids": ["TH-11501-A"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = http
        .post(format!("{base}/api/v1/questions/Q11501A/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {"node_id": "Q11501A-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "Wave 1 batch"},
                {"node_id": "Q11501A-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "Wave 1 writeup"}
            ],
            "edges": [
                {"from_node_id": "Q11501A-W1-BATCH", "to_node_id": "Q11501A-W1-WRITEUP", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {"node_id": "Q11501A-W1-BATCH", "benchmark_id": "bm-11501-a", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": true},
                {"node_id": "Q11501A-W1-BATCH", "benchmark_id": "bm-11501-a", "model": "claude-sonnet-5", "arm": "TH-11501-A", "theory_id": "TH-11501-A", "stage": "scored", "target_n": 1, "requires_smoke_gate": true}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());

    record_run(&http, base, "r-11501a-ctrl", "bm-11501-a", "CONTROL", None, "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501A", "stage": "scored"})).await;
    record_run(&http, base, "r-11501a-th", "bm-11501-a", "TH-11501-A", Some("TH-11501-A"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501A", "stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-11501a-w1", "bm-11501-a", "w1", &["r-11501a-ctrl"]).await;

    let batch: Value = http
        .post(format!("{base}/api/v1/questions/Q11501A/plan/nodes/Q11501A-W1-BATCH/complete"))
        .json(&json!({"outcome_note": "w1 batch done", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(batch["applied"], true, "{batch}");

    let writeup: Value = http
        .post(format!("{base}/api/v1/questions/Q11501A/plan/nodes/Q11501A-W1-WRITEUP/complete"))
        .json(&json!({"outcome_note": "w1 verdict verified", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(writeup["ok"], true, "{writeup}");
    assert_eq!(writeup["applied"], true, "{writeup}");
    let closed = step_of(&http, base, "Q11501A", "Q11501A-W1-WRITEUP").await;
    assert_eq!((&closed["status"], &closed["outcome"]), (&json!("done"), &json!("passed")), "{closed}");
}

/// TC-M-11501 (b): Unattributed treatment runs (theory_id IS NULL) in wave W2 -> WRITEUP (passed)
/// is REFUSED even when wave W1 on the same question has healthy attributed + gated runs.
#[tokio::test]
async fn verdict_delivery_check_b_unattributed_w2_refused_despite_healthy_w1() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ledger.sqlite");
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", db_file: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        db_path.display(),
    );
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "bm-11501-b").await;
    create_question(&http, base, "Q11501B", "Q11501B cross-wave unattributed").await;
    create_theory(&http, base, "TH-11501-B", "Q11501B", "Wave 1 theory").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q11501B/links"))
        .json(&json!({"benchmark_ids": ["bm-11501-b"], "theory_ids": ["TH-11501-B"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = http
        .post(format!("{base}/api/v1/questions/Q11501B/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {"node_id": "Q11501B-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "Wave 1 batch"},
                {"node_id": "Q11501B-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "Wave 1 writeup"},
                {"node_id": "Q11501B-W2-BATCH", "wave": "w2", "kind": "scored_wave", "title": "Wave 2 batch"},
                {"node_id": "Q11501B-W2-WRITEUP", "wave": "w2", "kind": "verdict", "title": "Wave 2 writeup"}
            ],
            "edges": [
                {"from_node_id": "Q11501B-W1-BATCH", "to_node_id": "Q11501B-W1-WRITEUP", "edge_kind": "blocks"},
                {"from_node_id": "Q11501B-W1-WRITEUP", "to_node_id": "Q11501B-W2-BATCH", "edge_kind": "blocks"},
                {"from_node_id": "Q11501B-W2-BATCH", "to_node_id": "Q11501B-W2-WRITEUP", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {"node_id": "Q11501B-W1-BATCH", "benchmark_id": "bm-11501-b", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": true},
                {"node_id": "Q11501B-W1-BATCH", "benchmark_id": "bm-11501-b", "model": "claude-sonnet-5", "arm": "TH-11501-B", "theory_id": "TH-11501-B", "stage": "scored", "target_n": 1, "requires_smoke_gate": true},
                {"node_id": "Q11501B-W2-BATCH", "benchmark_id": "bm-11501-b", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": true},
                {"node_id": "Q11501B-W2-BATCH", "benchmark_id": "bm-11501-b", "model": "claude-sonnet-5", "arm": "H2_UNATTR", "stage": "scored", "target_n": 1, "requires_smoke_gate": true}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());

    // Wave 1: completely healthy (attributed + gated).
    record_run(&http, base, "r-11501b-w1-ctrl", "bm-11501-b", "CONTROL", None, "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501B", "stage": "scored"})).await;
    record_run(&http, base, "r-11501b-w1-th", "bm-11501-b", "TH-11501-B", Some("TH-11501-B"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501B", "stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-11501b-w1", "bm-11501-b", "w1", &["r-11501b-w1-ctrl"]).await;

    for nid in ["Q11501B-W1-BATCH", "Q11501B-W1-WRITEUP"] {
        let res: Value = http
            .post(format!("{base}/api/v1/questions/Q11501B/plan/nodes/{nid}/complete"))
            .json(&json!({"outcome_note": "w1 ok", "outcome": "passed"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(res["applied"], true, "{nid}: {res}");
    }

    // Wave 2: CONTROL + smoke gate present, but H2_UNATTR run seeded directly in DB with theory_id = NULL.
    record_run(&http, base, "r-11501b-w2-ctrl", "bm-11501-b", "CONTROL", None, "claude-sonnet-5", Some("w2"), "ok", json!({"question": "Q11501B", "stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-11501b-w2", "bm-11501-b", "w2", &["r-11501b-w2-ctrl"]).await;
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let now = "2026-12-20T00:00:00Z";
        conn.execute(
            "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
             VALUES ('r-11501b-w2-unattr', 'bm-11501-b', 'v1', 'H2_UNATTR', NULL, 'claude-sonnet-5', 'w2', 'ok', 100, 1.0, '{\"question\":\"Q11501B\",\"stage\":\"scored\"}', ?1, ?1, 0)",
            [now],
        )
        .unwrap();
    }

    let w2_batch: Value = http
        .post(format!("{base}/api/v1/questions/Q11501B/plan/nodes/Q11501B-W2-BATCH/complete"))
        .json(&json!({"outcome_note": "w2 batch ok", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w2_batch["applied"], true, "{w2_batch}");

    // Closing W2-WRITEUP with outcome="passed" MUST be refused even though W1 is healthy!
    let w2_writeup: Value = http
        .post(format!("{base}/api/v1/questions/Q11501B/plan/nodes/Q11501B-W2-WRITEUP/complete"))
        .json(&json!({"outcome_note": "claiming w2 passed", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w2_writeup["applied"], false, "expected refusal on unattributed W2: {w2_writeup}");
    assert_eq!(w2_writeup["code"], "guardrail_failed");
    let unmet = w2_writeup["unmet"].to_string();
    assert!(
        unmet.contains("no theory_id") && unmet.contains("H2_UNATTR") && unmet.contains("w2") && unmet.contains("set_run_theory"),
        "expected actionable unattributed refusal naming H2_UNATTR, w2, and set_run_theory: {w2_writeup}"
    );
}

/// TC-M-11501 (c): Attributed treatment runs in wave W2 with NO passing smoke gate (ungated) ->
/// WRITEUP (passed) is REFUSED even when wave W1 has a passing smoke gate!
#[tokio::test]
async fn verdict_delivery_check_c_ungated_w2_refused_despite_gated_w1() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "bm-11501-c").await;
    create_question(&http, base, "Q11501C", "Q11501C cross-wave ungated").await;
    create_theory(&http, base, "TH-11501-C", "Q11501C", "Theory C").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q11501C/links"))
        .json(&json!({"benchmark_ids": ["bm-11501-c"], "theory_ids": ["TH-11501-C"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = http
        .post(format!("{base}/api/v1/questions/Q11501C/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {"node_id": "Q11501C-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "Wave 1 batch"},
                {"node_id": "Q11501C-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "Wave 1 writeup"},
                {"node_id": "Q11501C-W2-BATCH", "wave": "w2", "kind": "scored_wave", "title": "Wave 2 batch"},
                {"node_id": "Q11501C-W2-WRITEUP", "wave": "w2", "kind": "verdict", "title": "Wave 2 writeup"}
            ],
            "edges": [
                {"from_node_id": "Q11501C-W1-BATCH", "to_node_id": "Q11501C-W1-WRITEUP", "edge_kind": "blocks"},
                {"from_node_id": "Q11501C-W1-WRITEUP", "to_node_id": "Q11501C-W2-BATCH", "edge_kind": "blocks"},
                {"from_node_id": "Q11501C-W2-BATCH", "to_node_id": "Q11501C-W2-WRITEUP", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {"node_id": "Q11501C-W1-BATCH", "benchmark_id": "bm-11501-c", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": true},
                {"node_id": "Q11501C-W1-BATCH", "benchmark_id": "bm-11501-c", "model": "claude-sonnet-5", "arm": "TH-11501-C", "theory_id": "TH-11501-C", "stage": "scored", "target_n": 1, "requires_smoke_gate": true},
                {"node_id": "Q11501C-W2-BATCH", "benchmark_id": "bm-11501-c", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": false},
                {"node_id": "Q11501C-W2-BATCH", "benchmark_id": "bm-11501-c", "model": "claude-sonnet-5", "arm": "TH-11501-C", "theory_id": "TH-11501-C", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());

    // Wave 1: attributed + gated.
    record_run(&http, base, "r-11501c-w1-ctrl", "bm-11501-c", "CONTROL", None, "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501C", "stage": "scored"})).await;
    record_run(&http, base, "r-11501c-w1-th", "bm-11501-c", "TH-11501-C", Some("TH-11501-C"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501C", "stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-11501c-w1", "bm-11501-c", "w1", &["r-11501c-w1-ctrl"]).await;

    for nid in ["Q11501C-W1-BATCH", "Q11501C-W1-WRITEUP"] {
        let res: Value = http
            .post(format!("{base}/api/v1/questions/Q11501C/plan/nodes/{nid}/complete"))
            .json(&json!({"outcome_note": "w1 ok", "outcome": "passed"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(res["applied"], true, "{nid}: {res}");
    }

    // Wave 2: attributed runs, but NO smoke gate for w2.
    record_run(&http, base, "r-11501c-w2-ctrl", "bm-11501-c", "CONTROL", None, "claude-sonnet-5", Some("w2"), "ok", json!({"question": "Q11501C", "stage": "scored"})).await;
    record_run(&http, base, "r-11501c-w2-th", "bm-11501-c", "TH-11501-C", Some("TH-11501-C"), "claude-sonnet-5", Some("w2"), "ok", json!({"question": "Q11501C", "stage": "scored"})).await;

    let w2_batch: Value = http
        .post(format!("{base}/api/v1/questions/Q11501C/plan/nodes/Q11501C-W2-BATCH/complete"))
        .json(&json!({"outcome_note": "w2 batch ok", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w2_batch["applied"], true, "{w2_batch}");

    // Closing W2-WRITEUP without a w2 smoke gate MUST be refused!
    let w2_refused: Value = http
        .post(format!("{base}/api/v1/questions/Q11501C/plan/nodes/Q11501C-W2-WRITEUP/complete"))
        .json(&json!({"outcome_note": "claiming w2 passed", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w2_refused["applied"], false, "expected refusal on ungated W2: {w2_refused}");
    assert_eq!(w2_refused["code"], "guardrail_failed");
    let unmet = w2_refused["unmet"].to_string();
    assert!(
        unmet.contains("no passing smoke gate") && unmet.contains("bm-11501-c") && unmet.contains("w2"),
        "expected ungated refusal naming bm-11501-c and w2: {w2_refused}"
    );

    // Recording the passing smoke gate for w2 unblocks W2-WRITEUP.
    record_smoke_gate(&http, base, "g-11501c-w2", "bm-11501-c", "w2", &["r-11501c-w2-ctrl"]).await;
    let w2_ok: Value = http
        .post(format!("{base}/api/v1/questions/Q11501C/plan/nodes/Q11501C-W2-WRITEUP/complete"))
        .json(&json!({"outcome_note": "w2 passed after smoke gate", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w2_ok["applied"], true, "{w2_ok}");
}

/// TC-M-11501 (d): Wave whose benchmark has status == "saturated" -> WRITEUP (passed) passes cleanly.
#[tokio::test]
async fn verdict_delivery_check_d_saturated_benchmark_passes_cleanly() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "bm-11501-d").await;
    let r = http
        .patch(format!("{base}/api/v1/benchmarks/bm-11501-d/status"))
        .json(&json!({"status": "saturated", "reason": "control hit 100% ceiling"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());

    create_question(&http, base, "Q11501D", "Q11501D saturated benchmark").await;
    create_theory(&http, base, "TH-11501-D", "Q11501D", "Theory D").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q11501D/links"))
        .json(&json!({"benchmark_ids": ["bm-11501-d"], "theory_ids": ["TH-11501-D"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = http
        .post(format!("{base}/api/v1/questions/Q11501D/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {"node_id": "Q11501D-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "Wave 1 batch"},
                {"node_id": "Q11501D-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "Wave 1 writeup"}
            ],
            "edges": [
                {"from_node_id": "Q11501D-W1-BATCH", "to_node_id": "Q11501D-W1-WRITEUP", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {"node_id": "Q11501D-W1-BATCH", "benchmark_id": "bm-11501-d", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": false},
                {"node_id": "Q11501D-W1-BATCH", "benchmark_id": "bm-11501-d", "model": "claude-sonnet-5", "arm": "TH-11501-D", "theory_id": "TH-11501-D", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());

    record_run(&http, base, "r-11501d-ctrl", "bm-11501-d", "CONTROL", None, "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501D", "stage": "scored"})).await;
    record_run(&http, base, "r-11501d-th", "bm-11501-d", "TH-11501-D", Some("TH-11501-D"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501D", "stage": "scored"})).await;

    let batch: Value = http
        .post(format!("{base}/api/v1/questions/Q11501D/plan/nodes/Q11501D-W1-BATCH/complete"))
        .json(&json!({"outcome_note": "batch done", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(batch["applied"], true, "{batch}");

    let writeup: Value = http
        .post(format!("{base}/api/v1/questions/Q11501D/plan/nodes/Q11501D-W1-WRITEUP/complete"))
        .json(&json!({"outcome_note": "saturated benchmark closed cleanly", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(writeup["ok"], true, "{writeup}");
    assert_eq!(writeup["applied"], true, "{writeup}");
    assert_eq!(step_of(&http, base, "Q11501D", "Q11501D-W1-WRITEUP").await["outcome"], "passed");
}

/// TC-M-11501 (e): Control-only wave and wave with allow_unattributed_ablations: true -> WRITEUP (passed) passes cleanly.
#[tokio::test]
async fn verdict_delivery_check_e_control_only_and_allow_unattributed_ablations_pass() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ledger.sqlite");
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", db_file: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        db_path.display(),
    );
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "bm-11501-e").await;

    // Subcase 1: Control-only wave (0 non-CONTROL treatment run_targets).
    create_question(&http, base, "Q11501E1", "Q11501E1 control-only").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q11501E1/links"))
        .json(&json!({"benchmark_ids": ["bm-11501-e"], "theory_ids": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = http
        .post(format!("{base}/api/v1/questions/Q11501E1/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {"node_id": "Q11501E1-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "Control-only batch"},
                {"node_id": "Q11501E1-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "Control-only writeup"}
            ],
            "edges": [
                {"from_node_id": "Q11501E1-W1-BATCH", "to_node_id": "Q11501E1-W1-WRITEUP", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {"node_id": "Q11501E1-W1-BATCH", "benchmark_id": "bm-11501-e", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
    record_run(&http, base, "r-11501e1-ctrl", "bm-11501-e", "CONTROL", None, "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501E1", "stage": "scored"})).await;
    let b1: Value = http
        .post(format!("{base}/api/v1/questions/Q11501E1/plan/nodes/Q11501E1-W1-BATCH/complete"))
        .json(&json!({"outcome_note": "control batch done", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(b1["applied"], true, "{b1}");
    let w1: Value = http
        .post(format!("{base}/api/v1/questions/Q11501E1/plan/nodes/Q11501E1-W1-WRITEUP/complete"))
        .json(&json!({"outcome_note": "control-only writeup done", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(w1["applied"], true, "control-only wave should pass cleanly: {w1}");

    // Subcase 2: Wave with allow_unattributed_ablations: true on WRITEUP spec.
    create_question(&http, base, "Q11501E2", "Q11501E2 intentional ablation").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q11501E2/links"))
        .json(&json!({"benchmark_ids": ["bm-11501-e"], "theory_ids": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = http
        .post(format!("{base}/api/v1/questions/Q11501E2/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {"node_id": "Q11501E2-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "Ablation batch"},
                {
                    "node_id": "Q11501E2-W1-WRITEUP",
                    "wave": "w1",
                    "kind": "verdict",
                    "title": "Ablation writeup",
                    "spec": {"allow_unattributed_ablations": true}
                }
            ],
            "edges": [
                {"from_node_id": "Q11501E2-W1-BATCH", "to_node_id": "Q11501E2-W1-WRITEUP", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {"node_id": "Q11501E2-W1-BATCH", "benchmark_id": "bm-11501-e", "model": "claude-sonnet-5", "arm": "ABLATION_ONLY", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let now = "2026-12-20T00:00:00Z";
        conn.execute(
            "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
             VALUES ('r-11501e2-abl', 'bm-11501-e', 'v1', 'ABLATION_ONLY', NULL, 'claude-sonnet-5', 'w1', 'ok', 100, 1.0, '{\"question\":\"Q11501E2\",\"stage\":\"scored\"}', ?1, ?1, 0)",
            [now],
        )
        .unwrap();
    }
    let b2: Value = http
        .post(format!("{base}/api/v1/questions/Q11501E2/plan/nodes/Q11501E2-W1-BATCH/complete"))
        .json(&json!({"outcome_note": "ablation batch done", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(b2["applied"], true, "{b2}");
    let w2: Value = http
        .post(format!("{base}/api/v1/questions/Q11501E2/plan/nodes/Q11501E2-W1-WRITEUP/complete"))
        .json(&json!({"outcome_note": "ablation writeup done", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(w2["applied"], true, "allow_unattributed_ablations wave should pass cleanly: {w2}");
}

/// TC-M-11501 (f): WRITEUP with outcome="inconclusive" passes even without attributable/gated results.
#[tokio::test]
async fn verdict_delivery_check_f_inconclusive_outcome_passes_without_attributable_results() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_bench(&http, base, "bm-11501-f").await;
    create_question(&http, base, "Q11501F", "Q11501F inconclusive writeup").await;
    create_theory(&http, base, "TH-11501-F", "Q11501F", "Theory F").await;
    let r = http
        .put(format!("{base}/api/v1/questions/Q11501F/links"))
        .json(&json!({"benchmark_ids": ["bm-11501-f"], "theory_ids": ["TH-11501-F"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let r = http
        .post(format!("{base}/api/v1/questions/Q11501F/plan"))
        .json(&json!({
            "playbook": "custom",
            "nodes": [
                {"node_id": "Q11501F-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "Wave 1 batch"},
                {"node_id": "Q11501F-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "Wave 1 writeup"}
            ],
            "edges": [
                {"from_node_id": "Q11501F-W1-BATCH", "to_node_id": "Q11501F-W1-WRITEUP", "edge_kind": "blocks"}
            ],
            "run_targets": [
                {"node_id": "Q11501F-W1-BATCH", "benchmark_id": "bm-11501-f", "model": "claude-sonnet-5", "arm": "TH-11501-F", "theory_id": "TH-11501-F", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());

    // Record attributed run with NO smoke gate -> outcome="passed" is refused, outcome="inconclusive" passes!
    record_run(&http, base, "r-11501f-th", "bm-11501-f", "TH-11501-F", Some("TH-11501-F"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501F", "stage": "scored"})).await;
    let batch: Value = http
        .post(format!("{base}/api/v1/questions/Q11501F/plan/nodes/Q11501F-W1-BATCH/complete"))
        .json(&json!({"outcome_note": "batch done", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(batch["applied"], true, "{batch}");

    let refused: Value = http
        .post(format!("{base}/api/v1/questions/Q11501F/plan/nodes/Q11501F-W1-WRITEUP/complete"))
        .json(&json!({"outcome_note": "trying passed without smoke gate", "outcome": "passed"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(refused["applied"], false, "expected passed to be refused: {refused}");

    let inconclusive: Value = http
        .post(format!("{base}/api/v1/questions/Q11501F/plan/nodes/Q11501F-W1-WRITEUP/complete"))
        .json(&json!({"outcome_note": "wave inconclusive due to missing gate/signal", "outcome": "inconclusive"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(inconclusive["ok"], true, "{inconclusive}");
    assert_eq!(inconclusive["applied"], true, "{inconclusive}");
    let closed = step_of(&http, base, "Q11501F", "Q11501F-W1-WRITEUP").await;
    assert_eq!((&closed["status"], &closed["outcome"]), (&json!("done"), &json!("inconclusive")), "{closed}");
}


async fn vd_setup(http: &reqwest::Client, base: &str, q: &str, bench: &str, th: &str, link_bench: bool, plan: Value) {
    create_bench(http, base, bench).await;
    create_question(http, base, q, &format!("{q} verdict delivery")).await;
    create_theory(http, base, th, q, "Theory").await;
    let benches: Vec<&str> = if link_bench { vec![bench] } else { vec![] };
    let r = http
        .put(format!("{base}/api/v1/questions/{q}/links"))
        .json(&json!({"benchmark_ids": benches, "theory_ids": [th]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let r = http.post(format!("{base}/api/v1/questions/{q}/plan")).json(&plan).send().await.unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
}

async fn vd_complete(http: &reqwest::Client, base: &str, q: &str, nid: &str) -> Value {
    http.post(format!("{base}/api/v1/questions/{q}/plan/nodes/{nid}/complete"))
        .json(&json!({"outcome_note": "closing", "outcome": "passed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// TC-M-11501 (g): an UNLABELLED WRITEUP over W1 (healthy, gated) and W2 (attributed but ungated) must not pool
/// the two waves by benchmark: W2's gap is refused and names w2, then passing once W2 is gated.
#[tokio::test]
async fn verdict_delivery_check_g_unlabelled_writeup_does_not_pool_waves() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    let target = |node: &str| json!({"node_id": node, "benchmark_id": "bm-11501-g", "model": "claude-sonnet-5", "arm": "TH-11501-G", "theory_id": "TH-11501-G", "stage": "scored", "target_n": 1, "requires_smoke_gate": false});
    vd_setup(&http, base, "Q11501G", "bm-11501-g", "TH-11501-G", true, json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": "Q11501G-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "w1"},
            {"node_id": "Q11501G-W2-BATCH", "wave": "w2", "kind": "scored_wave", "title": "w2"},
            {"node_id": "Q11501G-WRITEUP", "kind": "verdict", "title": "writeup"}
        ],
        "edges": [
            {"from_node_id": "Q11501G-W1-BATCH", "to_node_id": "Q11501G-WRITEUP", "edge_kind": "blocks"},
            {"from_node_id": "Q11501G-W2-BATCH", "to_node_id": "Q11501G-WRITEUP", "edge_kind": "blocks"}
        ],
        "run_targets": [target("Q11501G-W1-BATCH"), target("Q11501G-W2-BATCH")]
    })).await;
    let tags = json!({"question": "Q11501G", "stage": "scored"});
    record_run(&http, base, "r-g-w1", "bm-11501-g", "TH-11501-G", Some("TH-11501-G"), "claude-sonnet-5", Some("w1"), "ok", tags.clone()).await;
    record_run(&http, base, "r-g-w2", "bm-11501-g", "TH-11501-G", Some("TH-11501-G"), "claude-sonnet-5", Some("w2"), "ok", tags.clone()).await;
    record_smoke_gate(&http, base, "g-g-w1", "bm-11501-g", "w1", &["r-g-w1"]).await;
    for nid in ["Q11501G-W1-BATCH", "Q11501G-W2-BATCH"] {
        assert_eq!(vd_complete(&http, base, "Q11501G", nid).await["applied"], true);
    }
    let refused = vd_complete(&http, base, "Q11501G", "Q11501G-WRITEUP").await;
    assert_eq!(refused["applied"], false, "{refused}");
    let unmet = refused["unmet"].to_string();
    assert!(unmet.contains("wave w2") && unmet.contains("no passing smoke gate") && unmet.contains("r-g-w2"), "{refused}");
    assert!(!unmet.contains("wave w1"), "w1 is healthy and must not be reported: {refused}");
    record_smoke_gate(&http, base, "g-g-w2", "bm-11501-g", "w2", &["r-g-w2"]).await;
    let ok = vd_complete(&http, base, "Q11501G", "Q11501G-WRITEUP").await;
    assert_eq!(ok["applied"], true, "{ok}");
}

/// TC-M-11501 (h): runs of another model, or another instrument, on the same benchmark and wave are not the
/// target's matched runs: the wave delivered nothing the target named, so the closing is refused.
#[tokio::test]
async fn verdict_delivery_check_h_other_model_or_instrument_is_not_delivery() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501H", "bm-11501-h", "TH-11501-H", true, json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": "Q11501H-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "w1"},
            {"node_id": "Q11501H-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "writeup"}
        ],
        "edges": [{"from_node_id": "Q11501H-W1-BATCH", "to_node_id": "Q11501H-W1-WRITEUP", "edge_kind": "blocks"}],
        "run_targets": [
            {"node_id": "Q11501H-W1-BATCH", "benchmark_id": "bm-11501-h", "model": "claude-sonnet-5", "arm": "TH-11501-H", "theory_id": "TH-11501-H", "stage": "scored", "target_n": 1, "requires_smoke_gate": false, "instrument": "inst-a"}
        ]
    })).await;
    // Healthy-looking runs, but on another model and on another instrument than the target names.
    record_run(&http, base, "r-h-opus", "bm-11501-h", "TH-11501-H", Some("TH-11501-H"), "claude-opus-5", Some("w1"), "ok", json!({"question": "Q11501H", "stage": "scored", "instrument": "inst-a"})).await;
    record_run(&http, base, "r-h-instb", "bm-11501-h", "TH-11501-H", Some("TH-11501-H"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501H", "stage": "scored", "instrument": "inst-b"})).await;
    let _ = http.post(format!("{base}/api/v1/questions/Q11501H/plan/nodes/Q11501H-W1-BATCH/complete")).json(&json!({"outcome_note": "x", "outcome": "inconclusive"})).send().await.unwrap();
    let refused = vd_complete(&http, base, "Q11501H", "Q11501H-W1-WRITEUP").await;
    assert_eq!(refused["applied"], false, "{refused}");
    assert!(refused["unmet"].to_string().contains("0 attributed scored treatment runs"), "{refused}");
}

/// TC-M-11501 (i): a benchmark the question does not link never reaches its page, so its delivery is refused.
#[tokio::test]
async fn verdict_delivery_check_i_unlinked_benchmark_is_refused() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501I", "bm-11501-i", "TH-11501-I", false, json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": "Q11501I-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "w1"},
            {"node_id": "Q11501I-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "writeup"}
        ],
        "edges": [{"from_node_id": "Q11501I-W1-BATCH", "to_node_id": "Q11501I-W1-WRITEUP", "edge_kind": "blocks"}],
        "run_targets": [
            {"node_id": "Q11501I-W1-BATCH", "benchmark_id": "bm-11501-i", "model": "claude-sonnet-5", "arm": "TH-11501-I", "theory_id": "TH-11501-I", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
        ]
    })).await;
    record_run(&http, base, "r-i", "bm-11501-i", "TH-11501-I", Some("TH-11501-I"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501I", "stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-i", "bm-11501-i", "w1", &["r-i"]).await;
    let refused = vd_complete(&http, base, "Q11501I", "Q11501I-W1-WRITEUP").await;
    assert_eq!(refused["applied"], false, "{refused}");
    assert!(refused["unmet"].to_string().contains("is not linked to Q11501I"), "{refused}");
}

/// TC-M-11501 (k): a smoke gate for another instrument does not cover the run's cell (the ledger's own
/// ValidityRules scope), so the page would drop it and the closing is refused.
#[tokio::test]
async fn verdict_delivery_check_k_gate_for_another_instrument_does_not_cover() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501K", "bm-11501-k", "TH-11501-K", true, json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": "Q11501K-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "w1"},
            {"node_id": "Q11501K-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "writeup"}
        ],
        "edges": [{"from_node_id": "Q11501K-W1-BATCH", "to_node_id": "Q11501K-W1-WRITEUP", "edge_kind": "blocks"}],
        "run_targets": [
            {"node_id": "Q11501K-W1-BATCH", "benchmark_id": "bm-11501-k", "model": "claude-sonnet-5", "arm": "TH-11501-K", "theory_id": "TH-11501-K", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
        ]
    })).await;
    record_run(&http, base, "r-k", "bm-11501-k", "TH-11501-K", Some("TH-11501-K"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501K", "stage": "scored", "instrument": "inst-a"})).await;
    // A second, untagged run lets a smoke gate exist in wave w1, but only for instrument "unversioned".
    record_run(&http, base, "r-k-plain", "bm-11501-k", "TH-11501-K", Some("TH-11501-K"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501K", "stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-k", "bm-11501-k", "w1", &["r-k-plain"]).await;
    let refused = vd_complete(&http, base, "Q11501K", "Q11501K-W1-WRITEUP").await;
    assert_eq!(refused["applied"], false, "{refused}");
    assert!(refused["unmet"].to_string().contains("no passing smoke gate"), "{refused}");
}

/// TC-M-11501 (l): a saturated benchmark is judged before attribution, so unattributed treatment runs on it
/// do not block the closing.
#[tokio::test]
async fn verdict_delivery_check_l_saturation_precedes_missing_attribution() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ledger.sqlite");
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", db_file: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
        db_path.display(),
    );
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501L", "bm-11501-l", "TH-11501-L", true, json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": "Q11501L-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "w1"},
            {"node_id": "Q11501L-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "writeup"}
        ],
        "edges": [{"from_node_id": "Q11501L-W1-BATCH", "to_node_id": "Q11501L-W1-WRITEUP", "edge_kind": "blocks"}],
        "run_targets": [
            {"node_id": "Q11501L-W1-BATCH", "benchmark_id": "bm-11501-l", "model": "claude-sonnet-5", "arm": "H1", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
        ]
    })).await;
    let r = http
        .patch(format!("{base}/api/v1/benchmarks/bm-11501-l/status"))
        .json(&json!({"status": "saturated", "reason": "ceiling"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            r#"INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
             VALUES ('r-l', 'bm-11501-l', 'v1', 'H1', NULL, 'claude-sonnet-5', 'w1', 'ok', 100, 1.0, '{"question":"Q11501L","stage":"scored"}', '2026-12-20T00:00:00Z', '2026-12-20T00:00:00Z', 0)"#,
            [],
        )
        .unwrap();
    }
    assert_eq!(vd_complete(&http, base, "Q11501L", "Q11501L-W1-BATCH").await["applied"], true);
    let ok = vd_complete(&http, base, "Q11501L", "Q11501L-W1-WRITEUP").await;
    assert_eq!(ok["applied"], true, "{ok}");
}

fn vd_plan(q: &str, bench: &str, th: &str, extra_target: Value) -> Value {
    let mut target = json!({"node_id": format!("{q}-W1-BATCH"), "benchmark_id": bench, "model": "claude-sonnet-5", "arm": th, "theory_id": th, "stage": "scored", "target_n": 1, "requires_smoke_gate": false});
    for (k, v) in extra_target.as_object().cloned().unwrap_or_default() {
        target[k] = v;
    }
    json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": format!("{q}-W1-BATCH"), "wave": "w1", "kind": "scored_wave", "title": "w1"},
            {"node_id": format!("{q}-W1-WRITEUP"), "wave": "w1", "kind": "verdict", "title": "writeup"}
        ],
        "edges": [{"from_node_id": format!("{q}-W1-BATCH"), "to_node_id": format!("{q}-W1-WRITEUP"), "edge_kind": "blocks"}],
        "run_targets": [target]
    })
}

/// The plan with its scored step counting clean smoke runs.
fn crediting_smoke(mut plan: Value) -> Value {
    plan["nodes"][0]["spec"] = json!({"credit_smoke_to_scored": true});
    plan
}

/// TC-M-11501 (m): a credited smoke run alone satisfies the batch (target_n 1) and so must satisfy the WRITEUP.
#[tokio::test]
async fn verdict_delivery_check_m_credited_smoke_run_is_delivery() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501M", "bm-11501-m", "TH-11501-M", true, crediting_smoke(vd_plan("Q11501M", "bm-11501-m", "TH-11501-M", json!({})))).await;
    record_run(&http, base, "r-m", "bm-11501-m", "TH-11501-M", Some("TH-11501-M"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501M", "stage": "smoke"})).await;
    record_smoke_gate(&http, base, "g-m", "bm-11501-m", "w1", &["r-m"]).await;
    assert_eq!(vd_complete(&http, base, "Q11501M", "Q11501M-W1-BATCH").await["applied"], true);
    let ok = vd_complete(&http, base, "Q11501M", "Q11501M-W1-WRITEUP").await;
    assert_eq!(ok["applied"], true, "{ok}");
}

/// TC-M-11501 (n): an untagged run of an unrelated, unlinked theory on the same benchmark, model and wave is not
/// one of the target's observations (the batch ignores it as a missing link), so it cannot block a healthy verdict.
#[tokio::test]
async fn verdict_delivery_check_n_untagged_unrelated_run_does_not_block() {
    let s = open_ledger_allowing_legacy_runs().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501N", "bm-11501-n", "TH-11501-N", true, vd_plan("Q11501N", "bm-11501-n", "TH-11501-N", json!({}))).await;
    create_question(&http, base, "Q11501N2", "other question").await;
    create_theory(&http, base, "TH-11501-N-OTHER", "Q11501N2", "other").await;
    record_run(&http, base, "r-n", "bm-11501-n", "TH-11501-N", Some("TH-11501-N"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501N", "stage": "scored"})).await;
    // Same benchmark/arm/model/wave, no tags.question, a theory this question does not link.
    record_run(&http, base, "r-n-stray", "bm-11501-n", "TH-11501-N", Some("TH-11501-N-OTHER"), "claude-sonnet-5", Some("w1"), "ok", json!({"stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-n", "bm-11501-n", "w1", &["r-n"]).await;
    assert_eq!(vd_complete(&http, base, "Q11501N", "Q11501N-W1-BATCH").await["applied"], true);
    let ok = vd_complete(&http, base, "Q11501N", "Q11501N-W1-WRITEUP").await;
    assert_eq!(ok["applied"], true, "{ok}");
}

/// TC-M-11501 (o): outcome "imported" cannot close a verdict (existing guard), so it is no bypass of the delivery check.
#[tokio::test]
async fn verdict_delivery_check_o_imported_outcome_does_not_bypass() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501O", "bm-11501-o", "TH-11501-O", true, vd_plan("Q11501O", "bm-11501-o", "TH-11501-O", json!({}))).await;
    record_run(&http, base, "r-o", "bm-11501-o", "TH-11501-O", Some("TH-11501-O"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501O", "stage": "scored"})).await;
    assert_eq!(vd_complete(&http, base, "Q11501O", "Q11501O-W1-BATCH").await["applied"], true);
    let res: Value = http
        .post(format!("{base}/api/v1/questions/Q11501O/plan/nodes/Q11501O-W1-WRITEUP/complete"))
        .json(&json!({"outcome_note": "claiming imported", "outcome": "imported"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // The ledger already refuses "imported" off the pre-batch gate steps, so it cannot close a verdict at all.
    assert!(res["error"]["message"].to_string().contains("only allowed on pre-batch gate steps"), "{res}");
    assert!(res["applied"] != true, "{res}");
}

/// TC-M-11501 (p): smoke exists but a tool-mediated theory lacks its canary: the refusal names canary.
#[tokio::test]
async fn verdict_delivery_check_p_missing_canary_is_named() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501P", "bm-11501-p", "TH-11501-P", true, vd_plan("Q11501P", "bm-11501-p", "TH-11501-P", json!({}))).await;
    let r = http
        .post(format!("{base}/api/v1/theories"))
        .json(&json!({"theory_id": "TH-11501-P", "name": "Theory", "hypothesis": "Hypothesis for TH-11501-P", "owner_question_id": "Q11501P", "tool_mediated": true}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    record_run(&http, base, "r-p", "bm-11501-p", "TH-11501-P", Some("TH-11501-P"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501P", "stage": "scored"})).await;
    record_smoke_gate(&http, base, "g-p", "bm-11501-p", "w1", &["r-p"]).await;
    assert_eq!(vd_complete(&http, base, "Q11501P", "Q11501P-W1-BATCH").await["applied"], true);
    let refused = vd_complete(&http, base, "Q11501P", "Q11501P-W1-WRITEUP").await;
    assert_eq!(refused["applied"], false, "{refused}");
    let unmet = refused["unmet"].to_string();
    assert!(unmet.contains("canary") && !unmet.contains("no passing smoke gate"), "{refused}");
}

/// TC-M-11501 (q): a theory whose scope sets smoke_counts=false does not score smoke runs on the page, so a
/// smoke-only wave delivers nothing for it and the WRITEUP is refused (the batch still closes on the credited run).
#[tokio::test]
async fn verdict_delivery_check_q_smoke_counts_false_excludes_smoke_runs() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501Q", "bm-11501-q", "TH-11501-Q", true, crediting_smoke(vd_plan("Q11501Q", "bm-11501-q", "TH-11501-Q", json!({})))).await;
    let r = http
        .post(format!("{base}/api/v1/theories"))
        .json(&json!({"theory_id": "TH-11501-Q", "name": "Theory", "hypothesis": "Hypothesis for TH-11501-Q", "owner_question_id": "Q11501Q", "scope": {"smoke_counts": false}}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    record_run(&http, base, "r-q", "bm-11501-q", "TH-11501-Q", Some("TH-11501-Q"), "claude-sonnet-5", Some("w1"), "ok", json!({"question": "Q11501Q", "stage": "smoke"})).await;
    record_smoke_gate(&http, base, "g-q", "bm-11501-q", "w1", &["r-q"]).await;
    assert_eq!(vd_complete(&http, base, "Q11501Q", "Q11501Q-W1-BATCH").await["applied"], true);
    let refused = vd_complete(&http, base, "Q11501Q", "Q11501Q-W1-WRITEUP").await;
    assert_eq!(refused["applied"], false, "{refused}");
    assert!(refused["unmet"].to_string().contains("0 attributed scored treatment runs"), "{refused}");
}

/// TC-M-11501 (r): a valid W1 prior-data import (imported gate step, covered by a real gate) is kept as W1's own
/// delivery, but it must not cover a fresh, ungated W2 treatment run of the same theory and cell.
#[tokio::test]
async fn verdict_delivery_check_r_valid_import_does_not_conceal_ungated_next_wave() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    vd_setup(&http, base, "Q11501R", "bm-11501-r", "TH-11501-R", true, json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": "Q11501R-W1-GATE", "wave": "w1", "kind": "gate", "title": "w1 import gate"},
            {"node_id": "Q11501R-W2-BATCH", "wave": "w2", "kind": "scored_wave", "title": "w2"},
            {"node_id": "Q11501R-W2-WRITEUP", "wave": "w2", "kind": "verdict", "title": "w2 writeup"}
        ],
        "edges": [
            {"from_node_id": "Q11501R-W1-GATE", "to_node_id": "Q11501R-W2-BATCH", "edge_kind": "blocks"},
            {"from_node_id": "Q11501R-W2-BATCH", "to_node_id": "Q11501R-W2-WRITEUP", "edge_kind": "blocks"}
        ],
        "run_targets": [
            {"node_id": "Q11501R-W2-BATCH", "benchmark_id": "bm-11501-r", "model": "claude-sonnet-5", "arm": "TH-11501-R", "theory_id": "TH-11501-R", "stage": "scored", "target_n": 2, "requires_smoke_gate": false}
        ]
    })).await;
    let tags = json!({"question": "Q11501R", "stage": "scored"});
    record_run(&http, base, "r-r-w1", "bm-11501-r", "TH-11501-R", Some("TH-11501-R"), "claude-sonnet-5", Some("w1"), "ok", tags.clone()).await;
    record_smoke_gate(&http, base, "g-r-w1", "bm-11501-r", "w1", &["r-r-w1"]).await;
    let imp: Value = http
        .post(format!("{base}/api/v1/questions/Q11501R/plan/nodes/Q11501R-W1-GATE/complete"))
        .json(&json!({"outcome_note": "w1 imported", "outcome": "imported", "evidence": {"source_run_ids": ["r-r-w1"], "approval_ref": "ASK-R", "reason": "paid before the plan"}}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(imp["ok"], true, "{imp}");
    record_run(&http, base, "r-r-w2", "bm-11501-r", "TH-11501-R", Some("TH-11501-R"), "claude-sonnet-5", Some("w2"), "ok", tags.clone()).await;
    let batch = vd_complete(&http, base, "Q11501R", "Q11501R-W2-BATCH").await;
    assert_eq!(batch["applied"], true, "{batch}");
    let refused = vd_complete(&http, base, "Q11501R", "Q11501R-W2-WRITEUP").await;
    assert_eq!(refused["applied"], false, "the W1 import must not cover W2: {refused}");
    let unmet = refused["unmet"].to_string();
    assert!(unmet.contains("r-r-w2") && unmet.contains("wave w2") && !unmet.contains("r-r-w1"), "{refused}");
    record_smoke_gate(&http, base, "g-r-w2", "bm-11501-r", "w2", &["r-r-w2"]).await;
    let ok = vd_complete(&http, base, "Q11501R", "Q11501R-W2-WRITEUP").await;
    assert_eq!(ok["applied"], true, "{ok}");
}

/// TC-M-11501 (s): the ordinary negative and positive case against the ledger's own question answer, leaderboard
/// and rule advice on a private fixture: what the check refuses is what those endpoints do not credit, and what
/// it accepts is credited.
#[tokio::test]
async fn verdict_delivery_check_s_agrees_with_answer_leaderboard_and_rule_advice() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;
    let plan = json!({
        "playbook": "custom",
        "nodes": [
            {"node_id": "Q11501S-W1-BATCH", "wave": "w1", "kind": "scored_wave", "title": "w1"},
            {"node_id": "Q11501S-W1-WRITEUP", "wave": "w1", "kind": "verdict", "title": "writeup"}
        ],
        "edges": [{"from_node_id": "Q11501S-W1-BATCH", "to_node_id": "Q11501S-W1-WRITEUP", "edge_kind": "blocks"}],
        "run_targets": [
            {"node_id": "Q11501S-W1-BATCH", "benchmark_id": "bm-11501-s", "model": "claude-sonnet-5", "arm": "CONTROL", "stage": "scored", "target_n": 1, "requires_smoke_gate": false},
            {"node_id": "Q11501S-W1-BATCH", "benchmark_id": "bm-11501-s", "model": "claude-sonnet-5", "arm": "TH-11501-S", "theory_id": "TH-11501-S", "stage": "scored", "target_n": 1, "requires_smoke_gate": false}
        ]
    });
    vd_setup(&http, base, "Q11501S", "bm-11501-s", "TH-11501-S", true, plan).await;
    let tags = json!({"question": "Q11501S", "stage": "scored"});
    record_run(&http, base, "r-s-c", "bm-11501-s", "CONTROL", None, "claude-sonnet-5", Some("w1"), "ok", tags.clone()).await;
    record_run(&http, base, "r-s-t", "bm-11501-s", "TH-11501-S", Some("TH-11501-S"), "claude-sonnet-5", Some("w1"), "ok", tags.clone()).await;
    append_outcomes(&http, base, "r-s-c", 2, 8).await;
    append_outcomes(&http, base, "r-s-t", 8, 2).await;
    assert_eq!(vd_complete(&http, base, "Q11501S", "Q11501S-W1-BATCH").await["applied"], true);
    let get = |p: String| {
        let http = http.clone();
        async move { http.get(p).send().await.unwrap().json::<Value>().await.unwrap() }
    };
    // Negative: no gate. The check refuses; rule advice reports the cell ungated.
    let advice_before = get(format!("{base}/api/v1/theories/TH-11501-S/rule-advice")).await;
    let refused = vd_complete(&http, base, "Q11501S", "Q11501S-W1-WRITEUP").await;
    assert_eq!(refused["applied"], false, "{refused}");
    assert!(advice_before.to_string().contains("ungated"), "rule-advice should call the gateless cell ungated: {advice_before}");
    // Positive: a real gate. The check accepts; rule advice no longer reports ungated.
    record_smoke_gate(&http, base, "g-s", "bm-11501-s", "w1", &["r-s-c"]).await;
    let ok = vd_complete(&http, base, "Q11501S", "Q11501S-W1-WRITEUP").await;
    assert_eq!(ok["applied"], true, "{ok}");
    let advice_after = get(format!("{base}/api/v1/theories/TH-11501-S/rule-advice")).await;
    assert!(!advice_after.to_string().contains("\"verdict\":\"ungated\""), "{advice_after}");
    let answer = get(format!("{base}/api/v1/questions/Q11501S/answer")).await;
    let board = get(format!("{base}/api/v1/questions/Q11501S/leaderboard?benchmark_id=bm-11501-s&model=claude-sonnet-5")).await;
    assert!(answer.to_string().contains("TH-11501-S"), "answer should mention the delivered theory: {answer}");
    assert!(board.to_string().contains("TH-11501-S"), "leaderboard should list the delivered theory: {board}");
}
