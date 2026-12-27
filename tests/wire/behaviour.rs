//! Behaviour: status rule, delta_min, rule-advice, scope, invalidation, evidence_path, id allocation.
//!
//! No tests are parked: everything here runs on main.

use serde_json::{json, Value};

use crate::support::*;

// ---------------------------------------------------------------- status rule

#[tokio::test]
async fn status_rule_transitions_and_refusals() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let post = |b: Value| env.post("/api/v1/theories", b);

    // a new theory starts at testing; anything else is refused; unknown statuses are refused
    assert_error_contains(&post(json!({"owner_question_id":"Q1", "name": uniq("t"), "status": "accepted"})).await, 400, "starts at status 'testing'");
    assert_error_contains(&post(json!({"owner_question_id":"Q1", "name": uniq("t"), "status": "bogus"})).await, 400, "not one of");
    let v = post(json!({"owner_question_id":"Q1", "name": uniq("t")})).await.ok();
    assert_eq!(v["status"], "testing");
    let tid = v["theory_id"].as_str().unwrap().to_string();
    let name = v["name"].as_str().unwrap().to_string();
    let (_, treat) = seed_gain_cell(&env, &bm, &model, &tid, &bm).await;
    let cite = json!(treat);

    // changing status needs a status_log with a body and cited run ids that exist
    assert_error_contains(&post(json!({"theory_id": tid, "name": name, "status": "confirmed"})).await, 400, "requires status_log");
    assert_error_contains(&post(json!({"theory_id": tid, "name": name, "status": "confirmed", "status_log": {"author": "t", "run_ids": cite, "body": "  "}})).await, 400, "requires status_log");
    assert_error_contains(&post(json!({"theory_id": tid, "name": name, "status": "confirmed", "status_log": {"author": "t", "run_ids": [], "body": "x"}})).await, 400, "run_ids");
    assert_error_contains(&post(json!({"theory_id": tid, "name": name, "status": "confirmed", "status_log": {"author": "t", "run_ids": ["no-such-run"], "body": "x"}})).await, 400, "unknown run_id: no-such-run");
    // still testing after every refusal
    let l = env.get("/api/v1/theories?status=testing").await.expect(200);
    assert!(find(&l["theories"], "theory_id", &tid).is_some());

    // confirmed folds to accepted
    let v = post(json!({"theory_id": tid, "name": name, "status": "confirmed",
        "status_log": {"author": "tester", "run_ids": cite, "body": "four cells of gain"}})).await.ok();
    assert_eq!(v["status"], "accepted");
    // omitting status keeps it; same status again needs no log
    assert_eq!(post(json!({"theory_id": tid, "name": name})).await.ok()["status"], "accepted");
    assert_eq!(post(json!({"theory_id": tid, "name": name, "status": "accepted"})).await.ok()["status"], "accepted");
    let res = env.get(&format!("/api/v1/theories/{tid}/results")).await.expect(200);
    let log = &res["logs"][0];
    assert_eq!(log["kind"], "status_change");
    assert_eq!(log["author"], "tester");
    assert_eq!(log["run_ids"].as_array().unwrap().len(), 4);
    assert!(log["body"].as_str().unwrap().contains("status testing -> accepted: four cells of gain"), "{log}");
    assert!(env.get("/api/v1/theories?status=accepted").await.expect(200)["theories"].as_array().unwrap().iter().any(|t| t["theory_id"] == tid.as_str()));
    assert!(env.get("/api/v1/theories?status=confirmed").await.expect(200)["theories"].as_array().unwrap().iter().any(|t| t["theory_id"] == tid.as_str()));

    // rejected and inconclusive on a second theory (each needs the cited runs; rejected also needs a scored cell)
    let t2 = mk_theory(&env, &uniq("t")).await;
    let n2 = env.get("/api/v1/theories").await.expect(200)["theories"].as_array().unwrap().iter().find(|t| t["theory_id"] == t2.as_str()).unwrap()["name"].as_str().unwrap().to_string();
    let (_, treat2) = seed_gain_cell(&env, &bm, &model, &t2, &format!("{bm}2")).await;
    let v = post(json!({"theory_id": t2, "name": n2, "status": "inconclusive", "status_log": {"author": "t", "run_ids": treat2, "body": "mixed"}})).await.ok();
    assert_eq!(v["status"], "inconclusive");
    let v = post(json!({"theory_id": t2, "name": n2, "status": "rejected", "status_log": {"author": "t", "run_ids": treat2, "body": "no"}})).await.ok();
    assert_eq!(v["status"], "rejected");

    // retired needs a reason but no run ids; the rule no longer applies afterwards
    let v = post(json!({"theory_id": t2, "name": n2, "status": "retired", "status_log": {"author": "t", "body": "superseded"}})).await.ok();
    assert_eq!(v["status"], "retired");
    let adv = env.get(&format!("/api/v1/theories/{t2}/rule-advice")).await.expect(200);
    assert_eq!(adv["current_status"], "retired");
    assert!(adv["flags"].as_array().unwrap().iter().any(|f| f.as_str().unwrap().contains("retired")));
}

#[tokio::test]
async fn status_rule_hygiene_refusals() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let t = mk_theory(&env, &uniq("t")).await;
    let other = mk_theory(&env, &uniq("t")).await;
    let name = env.get("/api/v1/theories").await.expect(200)["theories"].as_array().unwrap().iter().find(|x| x["theory_id"] == t.as_str()).unwrap()["name"].as_str().unwrap().to_string();
    let (other_ctrl, other_runs) = seed_gain_cell(&env, &bm, &model, &other, &format!("{bm}o")).await;
    let try_status = |status: &str, runs: Vec<String>| {
        env.post("/api/v1/theories", json!({"theory_id": t, "name": name, "status": status, "status_log": {"author": "t", "run_ids": runs, "body": "x"}}))
    };
    // a run that belongs to another theory
    assert_error_contains(&try_status("accepted", other_runs.clone()).await, 400, "neither a run of this theory nor a control");
    // no scored treatment run of this theory at all
    let ctrl = vec![other_ctrl[0].clone()];
    assert_error_contains(&try_status("rejected", ctrl).await, 400, "scored treatment run and a scored control");
    // a cell that does not beat its control cannot be accepted
    let (bad_c, bad_t, flat) = (format!("{bm}-flat-c"), format!("{bm}-flat-t"), model_for(&uniq("flat")));
    for i in 0..4 {
        mk_run(&env, &format!("{bad_c}{i}"), &bm, "CONTROL", None, &flat, 5, 10).await;
        mk_run(&env, &format!("{bad_t}{i}"), &bm, &t, Some(&t), &flat, 5, 10).await;
    }
    let runs: Vec<String> = (0..4).map(|i| format!("{bad_t}{i}")).collect();
    assert_error_contains(&try_status("accepted", runs).await, 400, "no benchmark cell beats its control");
    // a cited run that is not ok
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": format!("{bm}-bad"), "benchmark_id": bm, "arm": t, "theory_id": t, "model": model, "status": "invalid", "cause": "leak", "failure_reason": "x", "outcomes": []})).await.expect(201);
    assert_error_contains(&try_status("rejected", vec![format!("{bm}-bad")]).await, 400, "not ok");
}

// ---------------------------------------------------------------- delta_min

#[tokio::test]
async fn delta_min_absolute_set_clear_validate_and_drives_advice() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({"delta_min": 0.05})).await;
    let bench = |l: &Value| find(&l["benchmarks"], "benchmark_id", &bm).unwrap().clone();
    assert_eq!(bench(&env.get("/api/v1/benchmarks").await.expect(200))["delta_min"], 0.05);

    let r = env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": 0.2})).await.expect(200);
    assert_eq!(r["benchmark_id"], bm.as_str());
    assert_eq!(r["delta_min"], 0.2);
    assert_eq!(bench(&env.get("/api/v1/benchmarks").await.expect(200))["delta_min"], 0.2);
    // zero is a legal floor; negative and non-numeric are refused
    assert_eq!(env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": 0})).await.expect(200)["delta_min"], 0.0);
    assert_error_contains(&env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": -1})).await, 400, "delta_min must be a finite number >= 0");
    assert_rejected(&env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": "big"})).await);

    // advice: a cell with a real gain (~0.4) clears a small delta_min and fails a huge one
    let tid = mk_theory(&env, &uniq("t")).await;
    seed_gain_cell(&env, &bm, &model, &tid, &bm).await;
    env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": 0.05})).await.expect(200);
    let cell = |a: &Value| find_cell(a, &bm);
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    let c = cell(&a);
    assert_eq!(c["delta_min"], 0.05);
    assert_eq!(c["delta_min_set"], true);
    assert_eq!(c["verdict"], "ACCEPT");
    env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": 0.9})).await.expect(200);
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(cell(&a)["verdict"], "REJECT", "gain ~0.4 is below a 0.9 smallest-effect-of-interest");
    assert_eq!(cell(&a)["saturated"], true);
    assert_eq!(a["pooled"]["k"], 0);
    assert!(a["pooled"]["verdict"].is_null());
    // null clears it: judged against 0 and flagged
    let r = env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": null})).await.expect(200);
    assert!(r["delta_min"].is_null());
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(cell(&a)["delta_min_set"], false);
    assert!(a["flags"].as_array().unwrap().iter().any(|f| f.as_str().unwrap().contains(&format!("{bm} delta_min not pre-registered"))), "{}", a["flags"]);
}

fn find_cell(advice: &Value, bm: &str) -> Value {
    find(&advice["cells"], "benchmark_id", bm).unwrap_or_else(|| panic!("no advice cell for {bm}: {advice}")).clone()
}

#[tokio::test]
async fn delta_min_relative_mode_note_and_resolution() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let url = format!("/api/v1/benchmarks/{bm}/delta-min");
    assert_error_contains(&env.patch(&url, json!({"delta_min": 0.1, "mode": "percent"})).await, 400, "mode must be");
    assert_error_contains(&env.patch(&url, json!({"delta_min": 50.0, "mode": "relative"})).await, 400, "fraction");
    assert_error_contains(&env.patch(&url, json!({"delta_min": 0.0, "mode": "relative"})).await, 400, "fraction");
    let r = env.patch(&url, json!({"delta_min": 0.1, "mode": "relative", "note": "set after the fact; binding for future waves"})).await.expect(200);
    assert_eq!(r["mode"], "relative");
    assert_eq!(r["delta_min"], 0.1);
    assert!(r["note"].as_str().unwrap().contains("binding"));
    let l = env.get("/api/v1/benchmarks").await.expect(200);
    let b = find(&l["benchmarks"], "benchmark_id", &bm).unwrap();
    assert_eq!(b["delta_min_mode"], "relative");
    assert!(b["delta_min_note"].as_str().unwrap().contains("binding"));
    assert!(b["delta_min_set_at"].is_string());

    // advice resolves the fraction against the cell's CONTROL median: controls ~0.45 => delta_min ~0.045
    let tid = mk_theory(&env, &uniq("t")).await;
    seed_gain_cell(&env, &bm, &model, &tid, &bm).await;
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    let c = find_cell(&a, &bm);
    assert_eq!(c["delta_min_mode"], "relative");
    assert_eq!(c["delta_min_spec"], 0.1);
    let resolved = c["delta_min"].as_f64().unwrap();
    assert!((resolved - 0.045).abs() < 0.005, "resolved delta_min {resolved}");
    env.patch(&url, json!({"delta_min":0.6,"mode":"relative"})).await.expect(200);
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    let c = find_cell(&a, &bm);
    let h = c["headroom"].as_f64().unwrap();
    assert!(c["delta_min"].as_f64().unwrap() < h && h < 0.6);
    assert_eq!(c["saturated"], false);
    assert_eq!(a["pooled"]["k"], 1);
    // absolute stays the default and can be set back
    let r = env.patch(&url, json!({"delta_min": 0.2})).await.expect(200);
    assert_eq!(r["mode"], "absolute");
    // mode accepted on create as well
    let b2 = uniq("bm");
    mk_bench(&env, &b2, json!({"delta_min": 0.25, "delta_min_mode": "relative", "delta_min_note": "n"})).await;
    let l = env.get("/api/v1/benchmarks").await.expect(200);
    assert_eq!(find(&l["benchmarks"], "benchmark_id", &b2).unwrap()["delta_min_mode"], "relative");
}

/// update_benchmark over MCP and the PATCH .../delta-min route store the same setting and refuse for the same reasons.
#[tokio::test]
async fn delta_min_over_mcp_answers_as_rest() {
    let env = Env::start().await;
    let bm = uniq("bm");
    mk_bench(&env, &bm, json!({})).await;
    let url = format!("/api/v1/benchmarks/{bm}/delta-min");
    let bench = |l: Value| find(&l["benchmarks"], "benchmark_id", &bm).unwrap().clone();
    let body = json!({"delta_min": 0.2, "mode": "relative", "note": "restated on the new version"});
    let args = json!({"benchmark_id": bm, "delta_min": 0.2, "delta_min_mode": "relative", "reason": "restated on the new version"});
    env.tool_ok("update_benchmark", args).await;
    let stored_mcp = bench(env.get("/api/v1/benchmarks").await.expect(200));
    env.patch(&url, body).await.expect(200);
    assert_eq!((stored_mcp["delta_min"].clone(), stored_mcp["delta_min_mode"].clone()), (json!(0.2), json!("relative")), "{stored_mcp}");
    let stored_rest = bench(env.get("/api/v1/benchmarks").await.expect(200));
    for k in ["delta_min", "delta_min_mode", "delta_min_note"] {
        assert_eq!(stored_mcp[k], stored_rest[k], "{k}");
    }
    // the same refusals, as data on both surfaces
    for (bad, needle) in [(json!({"delta_min": -1}), "delta_min must be a finite number >= 0"), (json!({"delta_min": 0.1, "mode": "percent"}), "mode must be"),
        (json!({"delta_min": 50.0, "mode": "relative"}), "fraction")] {
        let rest = env.patch(&url, bad.clone()).await;
        assert_error_contains(&rest, 400, needle);
        let r = env.tool("update_benchmark", json!({"benchmark_id": bm, "delta_min": bad["delta_min"], "delta_min_mode": bad["mode"]})).await;
        assert_tool_error(&r, needle);
        assert_eq!((&r.structured["code"], &r.structured["reason"]), (&rest.body["code"], &rest.body["reason"]), "MCP and REST refuse alike");
    }
    // null clears it
    env.tool_ok("update_benchmark", json!({"benchmark_id": bm, "delta_min": null})).await;
    assert!(bench(env.get("/api/v1/benchmarks").await.expect(200))["delta_min"].is_null());
}

// ---------------------------------------------------------------- rule advice

#[tokio::test]
async fn rule_advice_shape_for_empty_and_scored_theories() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({"delta_min": 0.05})).await;
    let tid = mk_theory(&env, &uniq("t")).await;

    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(a["advisory"], true);
    assert!(a["note"].as_str().unwrap().contains("advice only"));
    assert_eq!(a["theory_id"], tid.as_str());
    assert_eq!(a["current_status"], "testing");
    assert_eq!(a["implied_status"], "testing");
    assert_eq!(a["matches_current"], true);
    assert_eq!(a["cells"], json!([]));
    assert_eq!(a["scope_declared"], false);
    for k in ["reasons", "flags", "scope", "out_of_scope_cells", "out_of_scope_harm", "pooled"] {
        assert!(a.get(k).is_some(), "advice missing {k}: {a}");
    }

    // one powered gain cell is short of the two-cell rule: still testing, with a reason
    seed_gain_cell(&env, &bm, &model, &tid, &bm).await;
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    let c = find_cell(&a, &bm);
    assert_eq!(c["model_family"], "gemini");
    assert_eq!(c["models"], json!([model]));
    assert_eq!(c["n_control"], 4);
    assert_eq!(c["n_treatment"], 4);
    assert_eq!(c["verdict"], "ACCEPT");
    assert_eq!(c["significant_harm"], false);
    assert!(c["delta_signed"].as_f64().unwrap() > 0.3);
    assert_eq!(c["ci90"].as_array().unwrap().len(), 2);
    for k in ["powered", "mann_whitney_p", "hedges_g", "token_ratio", "vs_bon2_th116", "sd_used"] {
        assert!(c.get(k).is_some(), "cell missing {k}: {c}");
    }
    assert_eq!(a["implied_status"], "testing");
    assert_eq!(a["matches_current"], true);
    assert_eq!(a["pooled"]["k"], 1);
    assert!(a["reasons"][0].as_str().unwrap().contains("short of the rule"));

    // a second (benchmark, model-family) cell with the same gain satisfies ACCEPT in two cells
    let (bm2, model2) = (uniq("bm"), format!("claude-{}", uniq("m")));
    mk_bench(&env, &bm2, json!({"delta_min": 0.05})).await;
    seed_gain_cell(&env, &bm2, &model2, &tid, &bm2).await;
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(find_cell(&a, &bm2)["model_family"], "claude");
    assert_eq!(a["implied_status"], "accepted", "{}", a["reasons"]);
    assert_eq!(a["matches_current"], false);
}

// ---------------------------------------------------------------- scope

#[tokio::test]
async fn theory_scope_roundtrip_normalization_and_log() {
    let env = Env::start().await;
    let (name, bm) = (uniq("t"), uniq("bm"));
    let post = |b: Value| env.post("/api/v1/theories", b);
    let v = post(json!({"owner_question_id":"Q1", "name": name})).await.ok();
    let tid = v["theory_id"].as_str().unwrap().to_string();
    assert_eq!(v["scope"], json!({"benchmarks": [], "model_families": []}));
    let v = post(json!({"theory_id": tid, "name": name, "scope": {"benchmarks": [bm, bm, "a-bench"], "model_families": ["Gemini", " CLAUDE ", "gemini"]}})).await.ok();
    assert_eq!(v["scope"]["benchmarks"], json!(["a-bench", bm]));
    assert_eq!(v["scope"]["model_families"], json!(["claude", "gemini"]));
    // omitting scope leaves it, {} clears; unchanged scope writes no log
    assert_eq!(post(json!({"theory_id": tid, "name": name})).await.ok()["scope"]["model_families"], json!(["claude", "gemini"]));
    post(json!({"theory_id": tid, "name": name, "scope": {"benchmarks": [bm, "a-bench"], "model_families": ["claude", "gemini"]}})).await.ok();
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(a["scope_declared"], true);
    let v = post(json!({"theory_id": tid, "name": name, "scope": {}})).await.ok();
    assert_eq!(v["scope"], json!({"benchmarks": [], "model_families": []}));
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(a["scope_declared"], false);
    let res = env.get(&format!("/api/v1/theories/{tid}/results")).await.expect(200);
    let logs: Vec<&Value> = res["logs"].as_array().unwrap().iter().filter(|l| l["kind"] == "scope_change").collect();
    assert_eq!(logs.len(), 2, "{}", res["logs"]);
    assert!(logs.iter().any(|l| l["body"].as_str().unwrap().ends_with("-> all")));
    assert!(logs.iter().all(|l| l["author"] == "ledger"));
}

#[tokio::test]
async fn out_of_scope_harm_does_not_block_and_is_flagged() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({"delta_min": 0.05})).await;
    let tid = mk_theory(&env, &uniq("t")).await;
    let name = env.get("/api/v1/theories").await.expect(200)["theories"].as_array().unwrap().iter().find(|x| x["theory_id"] == tid.as_str()).unwrap()["name"].as_str().unwrap().to_string();
    // harm cell: treatment far below control
    for (i, p) in [8usize, 9, 8, 9].iter().enumerate() {
        mk_run(&env, &format!("{bm}-c{i}"), &bm, "CONTROL", None, &model, *p, 10).await;
    }
    for (i, p) in [2usize, 3, 2, 3].iter().enumerate() {
        mk_run(&env, &format!("{bm}-t{i}"), &bm, &tid, Some(&tid), &model, *p, 10).await;
    }
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(find_cell(&a, &bm)["harm-unexplained"], true);
    env.post(&format!("/api/v1/theories/{tid}/logs"), json!({"kind":"mechanism","author":"t",
        "run_ids":[format!("{bm}-t0")],"body":"loss analysis"})).await.ok();
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(find_cell(&a, &bm)["significant_harm"], true);
    // declare a scope that excludes the harmed benchmark
    env.post("/api/v1/theories", json!({"theory_id": tid, "name": name, "scope": {"benchmarks": ["some-other-bench"]}})).await.ok();
    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(a["scope_declared"], true);
    assert_eq!(a["out_of_scope_harm"].as_array().unwrap().len(), 1, "{}", a["out_of_scope_harm"]);
    assert!(a["flags"][0].as_str().unwrap().starts_with("HARM OUTSIDE DECLARED SCOPE"), "{}", a["flags"]);
}

// ---------------------------------------------------------------- invalidate runs

#[tokio::test]
async fn failed_runs_become_invalid_and_bulk_invalidate() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    for (id, arm, wave) in [("1", "CONTROL", "w-bad"), ("2", "TH-X", "w-bad"), ("3", "TH-X", "w-bad"), ("4", "TH-X", "w-good")] {
        env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": format!("{bm}-{id}"), "benchmark_id": bm, "arm": arm, "theory_id": (arm != "CONTROL").then_some(arm), "model": model, "status": "running", "wave": wave, "outcomes": []})).await.expect(201);
    }
    let get_run = |runs: &Value, id: &str| find(&runs["runs"], "run_id", &format!("{bm}-{id}")).unwrap().clone();

    // failed counts as invalid, with a default reason when none is given
    let done = env.patch(&format!("/api/v1/runs/{bm}-1/complete"), json!({"status": "failed"})).await.expect(200);
    assert_eq!(done["cause"], "infra_failure");
    assert_eq!(done["status"], "invalid");
    let runs = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}")).await.expect(200);
    assert_eq!(get_run(&runs, "1")["status"], "invalid");
    assert!(get_run(&runs, "1")["failure_reason"].as_str().unwrap().contains("failed"));
    // a given reason and category are kept
    let done = env.patch(&format!("/api/v1/runs/{bm}-2/status"), json!({"status": "FAILED", "cause": "protocol_violation", "reason": "wrong sample", "failure_category": "protocol"})).await.expect(200);
    assert_eq!(done["status"], "invalid");
    assert_eq!(done["failure_reason"], "wrong sample");
    assert_eq!(done["failure_category"], "protocol");
    assert_eq!(done["cause"], "protocol_violation");
    // recording a failed run straight away is stored invalid too
    let rec = env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": format!("{bm}-5"), "benchmark_id": bm, "arm": "TH-X", "theory_id": "TH-X", "model": model, "status": "failed", "failure_reason": "crash", "outcomes": []})).await.expect(201);
    assert_eq!(rec["status"], "invalid");
    assert_error_contains(&env.patch(&format!("/api/v1/runs/{bm}-3/status"), json!({"status": "bogus", "reason": "x"})).await, 400, "not one of");

    // bulk: reason is mandatory, and a selector is required
    assert_rejected(&env.post("/api/v1/runs/invalidate", json!({"wave": "w-bad"})).await);
    assert_error_contains(&env.post("/api/v1/runs/invalidate", json!({"wave": "w-bad", "reason": "  "})).await, 400, "reason is required");
    assert_error_contains(&env.post("/api/v1/runs/invalidate", json!({"reason": "r"})).await, 400, "refusing to invalidate every run");
    // wave + status filter: only the still-running ones of the bad wave (run 3), run 2 already invalid
    let v = env.post("/api/v1/runs/invalidate", json!({"wave": "w-bad", "benchmark_id": bm, "reason": "harness crashed", "cause": "infra_failure", "status": "running", "failure_category": "harness"})).await.expect(200);
    assert_eq!(v["count"], 1, "{v}");
    assert_eq!(v["invalidated"], json!([format!("{bm}-3")]));
    assert_eq!(v["reason"], "harness crashed");
    // explicit ids: already-invalid ones are reported separately
    let v = env.post("/api/v1/runs/invalidate", json!({"run_ids": [format!("{bm}-1"), format!("{bm}-4")], "reason": "stray", "cause": "protocol_violation"})).await.expect(200);
    assert_eq!(v["already_invalid"], json!([format!("{bm}-1")]));
    assert_eq!(v["invalidated"], json!([format!("{bm}-4")]));
    assert_eq!(v["count"], 1);
    assert_error(&env.post("/api/v1/runs/invalidate", json!({"run_ids": ["no-such-run"], "reason": "r", "cause": "leak"})).await, 404);
    let runs = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}&status=invalid")).await.expect(200);
    assert_eq!(runs["runs"].as_array().unwrap().len(), 5);
    assert_eq!(get_run(&runs, "3")["failure_category"], "harness");
    // outcomes are kept
    env.get(&format!("/api/v1/runs/{bm}-4/outcomes")).await.expect(200);
}

#[tokio::test]
async fn invalid_runs_leave_the_scores() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &uniq("t")).await;
    let (ctrl, _) = seed_gain_cell(&env, &bm, &model, &tid, &bm).await;
    let n = |v: &Value| v["controls"][0]["n_ok"].as_u64().unwrap();
    let url = format!("/api/v1/controls?model={model}&benchmark_id={bm}");
    assert_eq!(n(&env.get(&url).await.expect(200)), 4);
    env.post("/api/v1/runs/invalidate", json!({"run_ids": [ctrl[0]], "reason": "bad control", "cause": "protocol_violation"})).await.expect(200);
    assert_eq!(n(&env.get(&url).await.expect(200)), 3, "an invalidated control no longer counts");
}

// ---------------------------------------------------------------- evidence_path

#[tokio::test]
async fn run_evidence_path_roundtrip() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let run = |id: &str| format!("{bm}-{id}");
    let runs = || async { env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}")).await.expect(200) };
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": run("a"), "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "running", "outcomes": []})).await.expect(201);
    assert!(runs().await["runs"][0]["evidence_path"].is_null());

    let path = "/srv/research-evidence/b/r/";
    let r = env.patch(&format!("/api/v1/runs/{}/evidence", run("a")), json!({"evidence_path": format!("  {path}  ")})).await.expect(200);
    assert_eq!(r["ok"], true);
    assert_eq!(r["run"]["evidence_path"], path, "path is trimmed");
    // completing without a path keeps it
    env.patch(&format!("/api/v1/runs/{}/complete", run("a")), json!({"status": "ok", "tokens": 1, "agent_time_s": 1.0})).await.expect(200);
    assert_eq!(runs().await["runs"][0]["evidence_path"], path);
    // completing with a path replaces it
    env.patch(&format!("/api/v1/runs/{}/complete", run("a")), json!({"status": "ok", "evidence_path": "/x/y/"})).await.expect(200);
    assert_eq!(runs().await["runs"][0]["evidence_path"], "/x/y/");
    // recorded with a path; a blank path is stored as none
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": run("b"), "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok", "evidence_path": "/p/", "outcomes": []})).await.expect(201);
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": run("c"), "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok", "evidence_path": "  ", "outcomes": []})).await.expect(201);
    let l = runs().await;
    assert_eq!(find(&l["runs"], "run_id", &run("b")).unwrap()["evidence_path"], "/p/");
    assert!(find(&l["runs"], "run_id", &run("c")).unwrap()["evidence_path"].is_null());
    // errors
    assert_error_contains(&env.patch(&format!("/api/v1/runs/{}/evidence", run("a")), json!({"evidence_path": "  "})).await, 400, "evidence_path must not be empty");
    assert_error(&env.patch("/api/v1/runs/nope/evidence", json!({"evidence_path": path})).await, 404);
    assert_rejected(&env.patch(&format!("/api/v1/runs/{}/evidence", run("a")), json!({})).await);
}

// ---------------------------------------------------------------- id allocation (emcp-ids)

/// The numeric part of "TH-012" / "run-000007-ab12" / "Q3".
fn seq(id: &str) -> u64 {
    let digits: String = id.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or_else(|_| panic!("no sequence in {id}"))
}

#[tokio::test]
async fn theory_ids_allocate_advance_and_fold_case() {
    let env = Env::start().await;
    let post = |b: Value| env.post("/api/v1/theories", b);
    let a = post(json!({"owner_question_id":"Q1", "name": uniq("a")})).await.ok()["theory_id"].as_str().unwrap().to_string();
    let b = post(json!({"owner_question_id":"Q1", "theory_id": "auto", "name": uniq("b")})).await.ok()["theory_id"].as_str().unwrap().to_string();
    let c = post(json!({"owner_question_id":"Q1", "theory_id": "  ", "name": uniq("c")})).await.ok()["theory_id"].as_str().unwrap().to_string();
    assert!(a.starts_with("TH-") && b.starts_with("TH-") && c.starts_with("TH-"));
    assert!(seq(&a) < seq(&b) && seq(&b) < seq(&c), "{a} {b} {c}");
    if env.fresh {
        assert_eq!((a.as_str(), b.as_str(), c.as_str()), ("TH-001", "TH-002", "TH-003"));
    }

    // an explicit id above the cursor advances it; the next auto never collides
    let jump = seq(&c) + 100;
    let jid = format!("TH-{jump}");
    let jname = uniq("jump");
    assert_eq!(post(json!({"owner_question_id":"Q1", "theory_id": jid, "name": jname})).await.ok()["theory_id"], jid.as_str());
    let next = post(json!({"owner_question_id":"Q1", "name": uniq("n")})).await.ok()["theory_id"].as_str().unwrap().to_string();
    assert!(seq(&next) > jump, "{next}");
    if env.fresh {
        assert_eq!(next, format!("TH-{}", jump + 1));
    }

    // lowercase explicit ids fold to canonical case
    let low = seq(&next) + 300;
    let v = post(json!({"owner_question_id":"Q1", "theory_id": format!("th-{low}"), "name": uniq("low")})).await.ok();
    assert_eq!(v["theory_id"], format!("TH-{low}").as_str());
    // an explicit id below the cursor that does not exist yet is created without moving the cursor

    // collision: same id, different name -> 409; same name (any case/padding) is idempotent; overwrite wins
    assert_error(&post(json!({"theory_id": jid, "name": uniq("other")})).await, 409);
    post(json!({"theory_id": jid, "name": format!(" {} ", jname.to_uppercase())})).await.ok();
    let v = post(json!({"theory_id": jid, "name": "renamed", "overwrite": true})).await.ok();
    assert_eq!(v["name"], "renamed");
}

#[tokio::test]
async fn run_and_question_ids_allocate_and_guard_collisions() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    // questions: auto id, collision 409, explicit id advances the cursor
    let q1 = env.post("/api/v1/questions", json!({"title": uniq("q")})).await.expect(201)["question_id"].as_str().unwrap().to_string();
    let q2 = env.post("/api/v1/questions", json!({"question_id": "auto", "title": uniq("q")})).await.expect(201)["question_id"].as_str().unwrap().to_string();
    assert!(q1.starts_with('Q') && seq(&q1) < seq(&q2), "{q1} {q2}");
    if env.fresh {
        assert_eq!((q1.as_str(), q2.as_str()), ("Q1", "Q2"));
    }
    assert_error(&env.post("/api/v1/questions", json!({"question_id": q1, "title": uniq("clash")})).await, 409);

    mk_bench(&env, &bm, json!({})).await;
    let rec = || env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok"}));
    let r1 = rec().await.expect(201)["run_id"].as_str().unwrap().to_string();
    let r2 = rec().await.expect(201)["run_id"].as_str().unwrap().to_string();
    let r3 = env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": "auto", "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok"})).await.expect(201)["run_id"].as_str().unwrap().to_string();
    for r in [&r1, &r2, &r3] {
        assert!(r.starts_with("run-"), "{r}");
        assert_eq!(r.split('-').nth(1).unwrap().len(), 6, "zero-padded sequence in {r}");
    }
    assert!(seq(&r1) < seq(&r2) && seq(&r2) < seq(&r3));
    if env.fresh {
        assert!(r1.starts_with("run-000001-") && r2.starts_with("run-000002-") && r3.starts_with("run-000003-"), "{r1} {r2} {r3}");
    }
    // explicit id reused by another arm -> 409; the same arm re-posting is allowed (upsert of its own run)
    assert_error(&env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": r1, "benchmark_id": bm, "arm": "TH-OTHER", "theory_id": "TH-OTHER", "model": model, "status": "ok"})).await, 409);
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": r1, "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok", "overwrite": true})).await.expect(201);
}

// ---------------------------------------------------------------- invalid runs in rule-advice

/// Records a failed (stored invalid) run with a reason and category.
async fn mk_invalid(env: &Env, run_id: &str, bench: &str, arm: &str, theory: Option<&str>, model: &str, category: &str, reason: &str) {
    env.post(
        "/api/v1/runs",
        json!({"tags":{"question":"Q1"}, "run_id": run_id, "benchmark_id": bench, "arm": arm, "theory_id": theory, "model": model,
            "status": "failed", "failure_category": category, "failure_reason": reason, "outcomes": []}),
    )
    .await
    .expect(201);
}

#[tokio::test]
async fn rule_advice_counts_invalid_runs_and_voids_cells_with_no_ok_treatment() {
    let env = Env::start().await;
    let (bm, bm_clean, bm_void) = (uniq("bm"), uniq("bm"), uniq("bm"));
    let (model, model2) = (model_for(&uniq("m")), model_for(&uniq("m")));
    for b in [&bm, &bm_clean, &bm_void] {
        mk_bench(&env, b, json!({"delta_min": 0.05})).await;
    }
    let tid = mk_theory(&env, &uniq("t")).await;

    // (a) ok + invalid treatment runs and an invalid control in the same cell
    seed_gain_cell(&env, &bm, &model, &tid, &bm).await;
    mk_invalid(&env, &format!("{bm}-ti0"), &bm, &tid, Some(&tid), &model, "infra", "oom").await;
    mk_invalid(&env, &format!("{bm}-ti1"), &bm, &tid, Some(&tid), &model, "infra", "oom").await;
    mk_invalid(&env, &format!("{bm}-ti2"), &bm, &tid, Some(&tid), &model, "harness", "crash").await;
    mk_invalid(&env, &format!("{bm}-ci0"), &bm, "CONTROL", None, &model, "infra", "oom").await;
    // an invalid run of ANOTHER theory in the same cell must not be counted
    mk_invalid(&env, &format!("{bm}-other"), &bm, "TH-other", Some("TH-other"), &model, "infra", "oom").await;

    // an unaffected cell: no invalid runs at all
    seed_gain_cell(&env, &bm_clean, &model, &tid, &bm_clean).await;

    // (b) a cell whose treatment runs are all invalid (controls are ok)
    for i in 0..3 {
        mk_run(&env, &format!("{bm_void}-c{i}"), &bm_void, "CONTROL", None, &model2, 4, 10).await;
        mk_invalid(&env, &format!("{bm_void}-t{i}"), &bm_void, &tid, Some(&tid), &model2, "harness", "bad wave").await;
    }

    let a = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    let c = find_cell(&a, &bm);
    assert_eq!(c["n_treatment"], 4, "{c}");
    assert_eq!(c["verdict"], "ACCEPT");
    assert_eq!(c["excluded_invalid"]["treatment"], 3, "{c}");
    assert_eq!(c["excluded_invalid"]["control"], 1, "{c}");
    assert_eq!(
        c["excluded_invalid"]["reasons"],
        json!([
            {"cause": "infra_failure", "failure_category": "harness", "failure_reason": "crash", "n": 1},
            {"cause": "infra_failure", "failure_category": "infra", "failure_reason": "oom", "n": 3},
        ])
    );

    // unaffected cell: no excluded_invalid key, exactly as before
    let clean = find_cell(&a, &bm_clean);
    assert!(clean.get("excluded_invalid").is_none(), "{clean}");
    assert_eq!(clean["verdict"], "ACCEPT");

    // the voided cell is present, stat-free, and named in flags and reasons
    let v = find_cell(&a, &bm_void);
    assert_eq!(v["verdict"], "VOIDED", "{v}");
    assert_eq!(v["n_treatment"], 0);
    assert_eq!(v["n_control"], 3);
    assert_eq!(v["model_family"], "gemini");
    assert!(v["ci90"].is_null() && v["delta_signed"].is_null() && v["hedges_g"].is_null());
    assert_eq!(v["powered"], false);
    assert_eq!(v["excluded_invalid"]["treatment"], 3);
    assert_eq!(v["excluded_invalid"]["reasons"], json!([{"cause": "infra_failure", "failure_category": "harness", "failure_reason": "bad wave", "n": 3}]));
    let flags = a["flags"].to_string();
    assert!(flags.contains("VOIDED") && flags.contains(&bm_void) && flags.contains("3 invalid treatment"), "{flags}");
    let reasons = a["reasons"].to_string();
    assert!(reasons.contains("VOIDED") && reasons.contains(&bm_void), "{reasons}");
    // a voided cell does not count as a scored cell in the pooled estimate
    assert_eq!(a["pooled"]["k"], 2, "{}", a["pooled"]);
}

#[tokio::test]
async fn invalidation_causes_are_validated_persisted_and_reported_per_cell() {
    let env = Env::start().await;
    let bm = uniq("causes");
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &uniq("t")).await;
    let url = "/api/v1/runs/invalidate";
    let causes = ["instrument_defect", "infra_failure", "leak", "protocol_violation"];
    for cause in causes {
        let id = format!("{bm}-{cause}");
        mk_run(&env, &id, &bm, &tid, Some(&tid), "gemini-x", 0, 1).await;
        let mut body = json!({"run_ids": [id], "reason": "see review"});
        if cause == "instrument_defect" {
            for (value, code) in [(None, "INVALID_CAUSE"), (Some("agent_misuse"), "INVALID_CAUSE"),
                                   (Some(cause), "ANALYSIS_REF_REQUIRED")] {
                if let Some(v) = value { body["cause"] = json!(v); }
                let response = env.post(url, body.clone()).await;
                assert_error(&response, 400);
                assert_eq!(response.body["code"], code);
                assert_eq!(env.tool_ok("invalidate_runs", body.clone()).await, response.body);
            }
            let runs = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}")).await.expect(200);
            let refused = find(&runs["runs"], "run_id", &id).unwrap();
            assert_eq!(refused["status"], "ok");
            assert!(refused["cause"].is_null());
            body["analysis_ref"] = json!("reviews/scorer.md");
        }
        body["cause"] = json!(cause);
        assert_eq!(env.post(url, body).await.expect(200)["count"], 1);
    }
    let runs = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}&status=invalid")).await.expect(200);
    for cause in causes {
        let id = format!("{bm}-{cause}");
        let run = runs["runs"].as_array().unwrap().iter().find(|r| r["run_id"] == id).unwrap();
        assert_eq!(run["cause"], cause);
        if cause == "instrument_defect" { assert_eq!(run["analysis_ref"], "reviews/scorer.md"); }
    }
    let advice = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    let cell = find_cell(&advice, &bm);
    assert_eq!(cell["verdict"], "VOIDED");
    assert_eq!(cell["excluded_invalid"]["by_cause"], json!({
        "instrument_defect": 1, "infra_failure": 1, "leak": 1, "protocol_violation": 1
    }));
    assert!(advice["flags"].to_string().contains(&format!("{bm}/gemini: leak")));
}

#[tokio::test]
async fn timeout_counts_survive_protocol_invalidation() {
    let env = Env::start().await;
    let bm = uniq("timeouts");
    let tid = mk_theory(&env, &uniq("t")).await;
    mk_bench(&env, &bm, json!({})).await;
    let treatment = format!("{bm}-t");
    let control = format!("{bm}-c");
    let rec = env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "benchmark_id": bm, "run_id": treatment,
        "wave": "fixture", "model": "gemini-x", "arm": tid, "theory_id": tid, "timed_out": true})).await.expect(201);
    assert_eq!(rec["timed_out"], true);
    env.tool_ok("record_run", json!({"tags":{"question":"Q1"}, "benchmark_id": bm, "run_id": control, "arm": "CONTROL",
        "wave": "fixture", "model": "gemini-x", "status": "running"})).await;
    let done = env.tool_ok("complete_run", json!({"run_id": control, "status": "ok", "timed_out": true})).await;
    assert_eq!(done["timed_out"], true);
    let runs = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}")).await.expect(200);
    for id in [&treatment, &control] {
        let detail = env.get(&format!("/api/v1/runs/{id}")).await.expect(200);
        assert_eq!(detail["status"], "ok");
        assert_eq!(detail["timed_out"], true);
        // the detail has every column of the list row, and more
        for (field, value) in find(&runs["runs"], "run_id", id).unwrap().as_object().unwrap() {
            assert_eq!(&detail[field], value, "{field}");
        }
    }
    let advice_url = format!("/api/v1/theories/{tid}/rule-advice");
    let cell = find_cell(&env.get(&advice_url).await.expect(200), &bm);
    assert_eq!(cell["timed_out"], json!({"control": 1, "treatment": 1}));
    assert_eq!(cell["n_treatment"], 1);
    env.post("/api/v1/runs/invalidate", json!({"run_ids": [treatment], "cause": "protocol_violation",
        "reason": "prereg forbids budget timeouts"})).await.expect(200);
    let cell = find_cell(&env.get(&advice_url).await.expect(200), &bm);
    assert_eq!(cell["verdict"], "VOIDED");
    assert_eq!(cell["timed_out"], json!({"control": 1, "treatment": 1}));
    assert_eq!(cell["excluded_invalid"]["by_cause"]["protocol_violation"], 1);
    let detail = env.get(&format!("/api/v1/runs/{treatment}")).await.expect(200);
    assert_eq!(detail["status"], "invalid");
    assert_eq!(detail["timed_out"], true);
}

#[tokio::test]
async fn unpowered_loss_and_needs_runs_cell_do_not_imply_v2_rejection() {
    let env = Env::start().await;
    let tid = mk_theory(&env, &uniq("theory")).await;
    let loss = uniq("frontier-spec-ab");
    let sparse = uniq("minimail");
    for (bm, treatments) in [(&loss, 3), (&sparse, 1)] {
        mk_bench(&env, bm, json!({"delta_min":0.0})).await;
        for i in 0..6 {
            mk_run(&env, &format!("{bm}-c{i}"), bm, "CONTROL", None, "gemini-test", 8+i%2, 10).await;
        }
        for i in 0..treatments {
            mk_run(&env, &format!("{bm}-t{i}"), bm, &tid, Some(&tid), "gemini-test", 2+i%2, 10).await;
        }
    }
    let advice = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(find_cell(&advice, &loss)["verdict"], "REJECT");
    assert_eq!(find_cell(&advice, &loss)["powered"], false);
    assert_eq!(find_cell(&advice, &sparse)["verdict"], "NEEDS_RUNS");
    assert_eq!(advice["pooled"]["k"], 1);
    assert_eq!(advice["pooled"]["verdict"], "REJECT");
    assert_eq!(advice["implied_status"], "testing");
}

#[tokio::test]
async fn validity_gates_and_mechanisms_control_cell_eligibility() {
    let env = Env::start().await;
    let (bm, name) = (uniq("gate"), uniq("theory"));
    mk_bench(&env, &bm, json!({"delta_min":0.1})).await;
    let tid = mk_theory(&env, &name).await;
    let advice = format!("/api/v1/theories/{tid}/rule-advice");
    let mut cited = Vec::new();
    for model in ["claude-test", "gemini-test"] {
        for i in 0..4 {
            for arm in ["CONTROL", tid.as_str()] {
                let id = format!("{bm}-{model}-{arm}-{i}");
                env.post("/api/v1/runs", json!({"benchmark_id": bm, "run_id": id, "wave":"trial", "arm": arm,
                    "theory_id": (arm != "CONTROL").then_some(&tid), "model":model, "tags":{"question":"Q1","instrument":"i1"},
                    "outcomes":pass_outcomes(if arm == "CONTROL" {8+i%2} else {2+i%2}, 10)})).await.expect(201);
                cited.push(id);
            }
        }
    }
    let a = env.get(&advice).await.expect(200);
    assert_eq!(a["pooled"]["k"], 0);
    assert!(a["cells"].as_array().unwrap().iter().all(|c| c["verdict"] == "ungated"));
    let change = json!({"theory_id":tid,"name":name,"status":"rejected","status_log":{"author":"t",
        "run_ids":[cited[1]],"body":"harm"}});
    let refusal = env.post("/api/v1/theories", change.clone()).await.expect(200);
    assert_eq!(refusal["code"], "STATUS_UNGATED");
    assert_eq!(refusal["applied"], false);

    env.post("/api/v1/theories", json!({"theory_id":tid,"name":name,"tool_mediated":true})).await.expect(201);
    let gate = |id: &str, kind: &str, passed: bool| json!({"gate_id":format!("{bm}-{id}"),"wave":"trial",
        "benchmark_id":bm,"kind":kind,"passed":passed,"run_ids":[cited[0]],"evidence_path":"report","reason":"checked"});
    env.tool_ok("record_gate", gate("smoke","smoke",true)).await;
    let mut second_smoke = gate("smoke-gemini","smoke",true);
    second_smoke["run_ids"] = json!([cited[8]]);
    env.tool_ok("record_gate", second_smoke).await;
    env.post("/api/v1/gates", gate("failed","canary",false)).await.expect(201);
    assert_eq!(env.get(&advice).await.expect(200)["cells"][0]["verdict"], "ungated");
    let mut canary = gate("scoped","canary",true);
    canary["wave"] = Value::Null;
    canary["theory_id"] = json!(tid);
    canary["instrument"] = json!("i1");
    canary["run_ids"] = json!(&cited[..8]);
    let saved = env.post("/api/v1/gates", canary.clone()).await.expect(201)["gate"].clone();
    assert_eq!(saved["run_ids"], canary["run_ids"]);
    assert_eq!(saved["model_family"], "claude");
    assert_eq!(saved["task_subset"], "all");
    assert!(env.get("/api/v1/gates").await.expect(200)["gates"].as_array().unwrap().contains(&saved));
    let a = env.get(&advice).await.expect(200);
    assert_eq!(a["cells"][0]["verdict"], "REJECT");
    assert_eq!(a["cells"][0]["harm-unexplained"], true);
    assert_eq!(a["cells"][0]["significant_harm"], false);
    assert_eq!(a["cells"][1]["verdict"], "ungated");
    let mut gemini_canary = gate("gemini","canary",true);
    gemini_canary["run_ids"] = json!([cited[8]]);
    env.tool_ok("record_gate", gemini_canary).await;
    let a = env.get(&advice).await.expect(200);
    assert_eq!(a["implied_status"], "testing");
    assert_eq!(a["pooled"]["k"], 0);
    env.post("/api/v1/theories", change).await.expect(201);
    for (index, expected) in [(1,"testing"), (9,"rejected")] {
        env.post(&format!("/api/v1/theories/{tid}/logs"), json!({"kind":"mechanism","author":"t",
            "run_ids":[cited[index]],"body":"analysis of the loss"})).await.ok();
        let result = env.get(&advice).await.expect(200);
        assert!(result["cells"].as_array().unwrap().iter().all(|c| c["saturated"] == true));
        assert_eq!(result["pooled"]["k"], 0);
        assert_eq!(result["implied_status"], expected);
    }
}

#[tokio::test]
async fn ungated_cell_reports_pre_gate_counts_and_the_gate_that_counts_it() {
    // Over REST + MCP: the needed gate in the advice, recorded as given through record_gate, counts the cell.
    let env = Env::start().await;
    let bm = uniq("ungated");
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &uniq("theory")).await;
    let wave = format!("{bm}-w");
    for i in 0..2 {
        for arm in ["CONTROL", tid.as_str()] {
            env.post("/api/v1/runs", json!({"benchmark_id":bm,"run_id":format!("{bm}-{arm}-{i}"),"wave":wave,"arm":arm,
                "theory_id":(arm != "CONTROL").then_some(&tid),"model":"gemini-test","tags":{"question":"Q1"},
                "outcomes":pass_outcomes(if arm == "CONTROL" {2} else {8}, 10)})).await.expect(201);
        }
    }
    let url = format!("/api/v1/theories/{tid}/rule-advice");
    let advice = env.get(&url).await.expect(200);
    let cell = find_cell(&advice, &bm);
    assert_eq!(cell["verdict"], "ungated", "{advice}");
    assert_eq!((cell["n_control"].as_u64(), cell["n_treatment"].as_u64()), (Some(0), Some(0)));
    assert_eq!((cell["n_control_ungated"].as_u64(), cell["n_treatment_ungated"].as_u64()), (Some(2), Some(2)), "{cell}");
    assert_eq!(cell["ungated_reason"], format!("no passed smoke gate for wave {wave} (benchmark {bm}, rev v1, family gemini, \
        instrument unversioned, subset all)"));
    let mut gate = cell["needed_gates"][0].clone();
    assert_eq!(cell["needed_gates"].as_array().unwrap().len(), 1, "{cell}");
    assert_eq!(gate["wave"], wave);
    for (k, v) in [("gate_id", json!(format!("{bm}-smoke"))), ("passed", json!(true)), ("run_ids", json!([])),
                   ("evidence_path", json!("report")), ("reason", json!("smoke passed"))] {
        gate[k] = v;
    }
    env.tool_ok("record_gate", gate).await;
    let advice = env.get(&url).await.expect(200);
    let cell = find_cell(&advice, &bm);
    assert_ne!(cell["verdict"], "ungated", "{advice}");
    assert_eq!((cell["n_control"].as_u64(), cell["n_treatment"].as_u64()), (Some(2), Some(2)));
    assert!(cell.get("needed_gates").is_none(), "{cell}");
}

#[tokio::test]
async fn cutoff_preserves_the_full_historical_control_baseline() {
    let env = Env::start().await;
    let bm = uniq("cutoff");
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &uniq("theory")).await;
    let treatment = format!("{bm}-treatment");
    for (id, arm, wave) in [(format!("{bm}-same"), "CONTROL", "launch"),
                            (format!("{bm}-other"), "CONTROL", "prior"),
                            (treatment.clone(), tid.as_str(), "launch")] {
        env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id":id,"arm":arm,"wave":wave,"benchmark_id":bm,
            "model":"gemini-test","theory_id":(arm != "CONTROL").then_some(&tid),
            "outcomes":pass_outcomes(2,10)})).await.expect(201);
    }
    for wave in ["prior", "launch"] {
        env.post("/api/v1/gates", json!({"gate_id":format!("{bm}-{wave}"),"benchmark_id":bm,
            "wave":wave,"kind":"smoke","passed":true,"reason":"fixture","run_ids":[],
            "evidence_path":"test"})).await.expect(201);
    }
    let url = format!("/api/v1/theories/{tid}/rule-advice");
    let db = env.fixture_db();
    if let Some(db) = &db {
        db.execute("UPDATE runs SET created_at = '2026-12-08T00:00:00Z' WHERE run_id = ?", &[treatment.as_str().into()]).unwrap();
    }
    let advice = env.get(&url).await.expect(200);
    let cell = find_cell(&advice, &bm);
    assert_eq!(cell["n_treatment"], 1);
    assert_eq!(cell["n_control"], 1);
    assert_eq!(cell["interleaved"], true);
    if let Some(db) = db {
        db.execute("UPDATE runs SET created_at = '2026-12-07T23:59:59Z' WHERE run_id = ?", &[treatment.as_str().into()]).unwrap();
        let advice = env.get(&url).await.expect(200);
        let cell = find_cell(&advice, &bm);
        assert_eq!(cell["n_treatment"], 1);
        assert_eq!(cell["n_control"], 2);
        assert_eq!(cell["interleaved"], "legacy-reused");
        assert!(advice["flags"].as_array().unwrap().contains(&json!(format!("{bm}/gemini: reused-control"))));
        assert_eq!(advice["no_interleaved_control"], json!([]));
    }
}

#[tokio::test]
async fn different_wave_requires_an_explicit_launch_pair_on_v2() {
    let env = Env::start().await;
    let bm = uniq("interleave");
    mk_bench(&env, &bm, json!({})).await;
    let name = uniq("theory");
    let tid = mk_theory(&env, &name).await;
    let control = format!("{bm}-control");
    mk_run(&env, &control, &bm, "CONTROL", None, "claude-test", 2, 10).await;
    let post = |id: &str, pair: Option<&str>| json!({"tags":{"question":"Q1"},"benchmark_id":bm, "run_id":id, "wave":"later",
        "arm":tid, "theory_id":tid, "model":"claude-test", "paired_control_run_id":pair, "outcomes":pass_outcomes(8,10)});
    let excluded = format!("{bm}-unpaired");
    env.post("/api/v1/runs", post(&excluded, None)).await.expect(201);
    let url = format!("/api/v1/theories/{tid}/rule-advice");
    let a = env.get(&url).await.expect(200);
    assert_eq!(a["cells"], json!([]));
    assert_eq!(a["pooled"]["k"], 0);
    let note = &a["no_interleaved_control"][0];
    assert_eq!(note["interleaved"], false);
    assert_eq!(note["n_control"], 1);
    assert_eq!(note["n_treatment"], 1);
    env.post("/api/v1/gates", json!({"gate_id":format!("{bm}-later"),"benchmark_id":bm,"wave":"later",
        "kind":"smoke","passed":true,"run_ids":[],"reason":"parity","evidence_path":"test"})).await.expect(201);
    let change = json!({"theory_id":tid,"name":name,"status":"accepted","status_log":{"author":"t",
        "run_ids":[excluded],"body":"gain"}});
    assert_eq!(env.post("/api/v1/theories", change.clone()).await.expect(200)["code"], "STATUS_NEEDS_SCORED_CELL");
    env.post("/api/v1/runs", post(&format!("{bm}-paired"), Some(&control))).await.expect(201);
    let a = env.get(&url).await.expect(200);
    assert_eq!(a["cells"][0]["interleaved"], true);
    assert_eq!(a["cells"][0]["n_treatment"], 1);
    assert_eq!(env.post("/api/v1/theories", change).await.expect(200)["applied"], false);
}

#[tokio::test]
async fn instrument_and_subset_split_cells_before_scope_and_pooling() {
    let env = Env::start().await;
    let bm = uniq("instrument");
    let name = uniq("scope");
    mk_bench(&env, &bm, json!({"delta_min":0.05})).await;
    let tid = mk_theory(&env, &name).await;
    let advice = format!("/api/v1/theories/{tid}/rule-advice");
    for (index, (instrument, subset)) in [("v1+tm:a", "all"), ("v2+tm:a", "all"), ("v2+tm:a", "short")].iter().enumerate() {
        let tags = json!({"question":"Q1","instrument":instrument, "task_subset":subset, "runner":"fixture"});
        for i in 0..4 {
            for arm in ["CONTROL", tid.as_str()] {
                let run = env.post("/api/v1/runs", json!({"benchmark_id":bm,"run_id":format!("{bm}-{index}-{arm}-{i}"),
                    "wave":"trial","arm":arm,"theory_id":(arm != "CONTROL").then_some(&tid),"model":"gemini-test","tags":tags,
                    "outcomes":pass_outcomes(if arm == "CONTROL" {2+i%2} else {8+i%2}, 10)})).await.expect(201);
                assert_eq!(run["tags"], tags);
            }
        }
    }
    for index in 0..3 {
        env.tool_ok("record_gate", json!({"gate_id":format!("{bm}-{index}"),"benchmark_id":bm,"wave":"trial",
            "kind":"smoke","passed":true,"run_ids":[format!("{bm}-{index}-CONTROL-0")],"evidence_path":"report","reason":"smoke"})).await;
        let a = env.get(&advice).await.expect(200);
        assert_eq!(a["cells"].as_array().unwrap().len(), 3);
        assert_eq!(a["pooled"]["k"], index + 1, "{a}");
        assert_eq!(a["cells"].as_array().unwrap().iter().filter(|c| c["verdict"] == "ungated").count(), 2-index);
    }
    for (scope, count) in [(json!({"instrument":"v2+tm:a"}), 2), (json!({"task_subset":"short"}), 1),
                           (json!({"instrument":"v1+tm:a","task_subset":"short"}), 0)] {
        env.post("/api/v1/theories", json!({"theory_id":tid,"name":name,"scope":scope})).await.expect(201);
        let a = env.get(&advice).await.expect(200);
        assert_eq!(a["scope_declared"], true);
        assert_eq!(a["pooled"]["k"], count);
        assert_eq!(a["out_of_scope_cells"].as_array().unwrap().len(), 3-count);
        for c in a["cells"].as_array().unwrap() {
            assert_eq!(c["verdict"], "ACCEPT");
            assert_eq!(c["n_control"], 4);
            assert_eq!(c["n_treatment"], 4);
            for key in ["instrument", "task_subset"] {
                if !scope[key].is_null() { assert_eq!(c[key], scope[key]); }
            }
        }
    }
}

#[tokio::test]
async fn run_stage_round_trips_and_smoke_obeys_theory_preregistration() {
    let env = Env::start().await;
    let bm = uniq("stage");
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &bm).await;
    let advice = format!("/api/v1/theories/{tid}/rule-advice");
    let run = |id: &str, arm: &str, tags: Value| json!({
        "benchmark_id":bm,"run_id":format!("{bm}-{id}"),"wave":"fixture","arm":arm,
        "theory_id":(arm != "CONTROL").then_some(&tid),"model":"claude-test",
        "tags":tags,"outcomes":pass_outcomes(5,10)
    });
    for (id, arm, tags) in [
        ("control","CONTROL",json!({"question":"Q1"})), ("screen","CONTROL",json!({"question":"Q1","stage":"screener"})),
        ("smoke",&tid,json!({"question":"Q1","stage":"smoke"})), ("pilot",&tid,json!({"question":"Q1","stage":"pilot"})),
    ] {
        let saved = env.post("/api/v1/runs",run(id,arm,tags.clone())).await.expect(201);
        assert_eq!(saved["tags"],tags);
    }
    let a = env.get(&advice).await.expect(200);
    for stage in [json!("other"),json!(null),json!(123)] {
        let refusal = env.post("/api/v1/runs",run("bad",&tid,json!({"stage":stage}))).await.expect(200);
        assert_eq!(refusal["ok"],false);
        assert_eq!(refusal["code"],"invalid_stage");
    }
    assert_eq!(a["cells"][0]["n_treatment"],1);
    assert_eq!(a["cells"][0]["n_control"],1);
    assert_eq!(a["excluded_stage"]["cells"][0]["run_ids"]["screener"],json!([format!("{bm}-screen")]));
    env.post("/api/v1/theories",json!({"theory_id":tid,"name":bm,"scope":{"smoke_counts":false}})).await.expect(201);
    let a = env.get(&advice).await.expect(200);
    assert_eq!(a["cells"],json!([]));
    assert_eq!(a["no_interleaved_control"],json!([]));
    for stage in ["screener","pilot","smoke"] {
        assert_eq!(a["excluded_stage"][stage],1);
    }
}

#[tokio::test]
async fn status_guard_reports_loss_of_the_last_backing_cell() {
    let env = Env::start().await;
    let path = "/api/v1/health/status-guard";
    let bm = uniq("guard");
    mk_bench(&env, &bm, json!({})).await;
    let name = uniq("theory");
    let tid = mk_theory(&env, &name).await;
    let (_, runs) = seed_gain_cell(&env, &bm, "gemini-fixture", &tid, &bm).await;
    env.post("/api/v1/theories", json!({"name":name,"theory_id":tid,"status":"accepted",
        "status_log":{"run_ids":runs,"body":"positive comparison"}})).await.expect(201);
    assert!(find(&env.get(path).await.expect(200)["unbacked"], "theory_id", &tid).is_none());

    env.post("/api/v1/runs/invalidate", json!({"run_ids":runs,"cause":"infra_failure","reason":"bad host"})).await.expect(200);
    let report = env.get(path).await.expect(200);
    let entry = find(&report["unbacked"], "theory_id", &tid).unwrap();
    assert_eq!(entry["current_status"], "accepted");
    assert!(find(&report["violations"], "theory_id", &tid).is_some_and(|v| v["problem"] == "no backing evidence cell"), "{report}");
    assert_eq!(entry["owner_question_id"], "Q1");
    assert!(entry["flags"].to_string().contains("VOIDED"));
    assert_eq!(env.tool("list_theories_without_evidence", json!({})).await.structured, report);
    let results = env.get(&format!("/api/v1/theories/{tid}/results")).await.expect(200);
    assert_eq!(results["theory"]["status"], "accepted");
    assert_eq!(results["logs"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn owner_on_creation_and_reassignment() {
    let env = Env::start().await;
    let name = uniq("owner");
    let path = "/api/v1/theories";
    let missing = env.post(path, json!({"name":name})).await;
    assert_eq!(missing.expect(200), json!({"ok":false,"applied":false,"code":"owner_required",
        "reason":"owner_question_id is required","details":{"field":"owner_question_id"}}));
    let new = env.post(path, json!({"name":name,"owner_question_id":"Q1"})).await.expect(201);
    assert_eq!(new["owner_question_id"], "Q1");
    let tid = new["theory_id"].as_str().unwrap();
    env.post(path, json!({"theory_id":tid,"name":name,"owner_question_id":"Q3"})).await.expect(201);
    let saved = env.post(path, json!({"theory_id":tid,"name":name})).await.expect(201);
    assert_eq!(saved["owner_question_id"], "Q3");
    let advice = env.get(&format!("{path}/{tid}/rule-advice")).await.expect(200);
    assert_eq!(advice["owner_question_id"], "Q3");
}

#[tokio::test]
async fn run_question_is_checked_on_both_transports_and_only_accounts_for_ok_runs() {
    let env = Env::start().await;
    let bm = uniq("run-question");
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &bm).await;
    let base = json!({"benchmark_id":bm,"arm":"CONTROL","model":"gemini-test","wave":"fixture",
        "outcomes":pass_outcomes(5, 10)});
    let mut body = base.clone();
    body["tags"] = json!({"question":"Q99999999"});
    let unknown = env.tool("record_run", body.clone()).await;
    assert!(!unknown.is_error);
    for result in [env.post("/api/v1/runs", body.clone()).await.expect(200), unknown.structured] {
        assert_eq!(result["ok"], false);
        assert_eq!(result["applied"], false);
        assert_eq!(result["code"], "unknown_question");
        assert_eq!(result["details"]["field"], "tags.question");
    }
    let q = env.post("/api/v1/questions", json!({"title":uniq("second")})).await.expect(201)["question_id"].clone();
    body["tags"] = json!({"question":q});
    let control = env.tool_ok("record_run", body.clone()).await;
    body["arm"] = json!(tid);
    body["theory_id"] = json!(tid);
    body["tags"] = json!({"question":"Q1", "stage":"scored"});
    let treatment = env.post("/api/v1/runs", body.clone()).await.expect(201);
    body["tags"]["stage"] = json!("pilot");
    env.post("/api/v1/runs", body).await.expect(201);
    let runs = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}")).await.expect(200);
    assert_eq!(runs["runs"].as_array().unwrap().len(), 3);
    assert_eq!(find(&runs["runs"], "run_id", control["run_id"].as_str().unwrap()).unwrap()["tags"]["question"], q);
    let advice = env.get(&format!("/api/v1/theories/{tid}/rule-advice")).await.expect(200);
    assert_eq!(advice["owner_question_id"], "Q1");
    assert_eq!(advice["cells"].as_array().unwrap().len(), 1);
    let cell = &advice["cells"][0];
    assert_eq!(cell["question_tags"]["Q1"], 1);
    assert_eq!(cell["question_tags"][q.as_str().unwrap()], 1);
    assert_eq!(cell["question_tags"]["untagged"], 0);
    let ids = cell["run_ids"].as_array().unwrap();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&control["run_id"]) && ids.contains(&treatment["run_id"]));
    assert_eq!((&cell["n_control"], &cell["n_treatment"]), (&json!(1), &json!(1)));
}
