//! Acceptance tests for the Experiment Planner Redesign (#11437, #11438, #11439, #11440, #11444)
//! and the Runs/Planner UI contract (m1894, m1896, m1898).
//! Portable across SQLite and PostgreSQL.
//! Run with: `testq cargo nextest run --test v2_planner_redesign`.
use std::path::PathBuf;

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/code_mock.rs"]
mod code_mock;
#[path = "support/issuer.rs"]
mod issuer;
use issuer::{Issuer, RESOURCE};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn open_ledger() -> TestServer {
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn open_ledger_allowing_legacy_runs() -> TestServer {
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", require_run_question: false}}\n",
        root().join("scorers").display(),
        root().join("ui").display(),
    );
    TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await
}

async fn auth_ledger_with_code(issuer: &Issuer, code: &code_mock::CodeMock) -> TestServer {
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
    let initial: Value = r.json().await.unwrap();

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

    // After S1: SMOKE is satisfied (10 ok), BATCH credits the 10 S1 smoke runs -> partial (10/40), wave deduped = 10!
    let after_s1: Value = http.get(format!("{base}/api/v1/questions/Q5/plan")).send().await.unwrap().json().await.unwrap();
    let smoke_s1 = after_s1["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-SMOKE").unwrap();
    let batch_s1 = after_s1["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q5W4-BATCH").unwrap();
    assert_eq!(smoke_s1["evidence_state"], "satisfied");
    assert_eq!(smoke_s1["approval_state"], "not_required");
    assert_eq!(smoke_s1["observed"]["ok_runs"], 10);
    assert_eq!(batch_s1["evidence_state"], "partial");
    assert_eq!(batch_s1["observed"]["ok_runs"], 10);
    assert_eq!(after_s1["summary"]["by_wave"]["q5w4"]["ok_runs"], 10, "smoke runs must be deduped by run_id at wave level");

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
    let plan: Value = r.json().await.unwrap();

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
    assert_eq!(res["status"], "failed");
    assert_eq!(res["outcome"], "failed");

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
    assert_eq!(ok["status"], "done");

    let plan: Value = http.get(format!("{base}/api/v1/questions/Q3/plan")).send().await.unwrap().json().await.unwrap();
    let frame = plan["nodes"].as_array().unwrap().iter().find(|n| n["node_id"] == "Q3-FRAME").unwrap();
    assert_eq!(frame["evidence"]["run_ids"], json!(["RUN-EV-1"]));
    assert_eq!(frame["evidence"]["gate_ids"], json!(["GATE-EV-1"]));
    assert_eq!(frame["evidence"]["code_ref"]["commit"], "abc1234");
    assert_eq!(frame["outcome"], "passed");
}

#[tokio::test]
async fn replace_plan_safety_guard_and_list_questions_shape() {
    let s = open_ledger().await;
    let http = reqwest::Client::new();
    let base = &s.base_url;

    create_question(&http, base, "Q8", "Q8 replace guard").await;

    // Both REST and MCP list_questions return a JSON object with "questions" array (test_08).
    let rest_qs: Value = http.get(format!("{base}/api/v1/questions")).send().await.unwrap().json().await.unwrap();
    assert!(rest_qs.is_object() && rest_qs["questions"].is_array());
    let (st, mcp_qs_raw) = mcp_call(&s, "list_questions", json!({}), None).await;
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
