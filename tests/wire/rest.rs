//! REST endpoints under /api/v1: status codes, response bodies, error cases.

use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn health() {
    let env = Env::start().await;
    let v = env.get("/api/v1/health").await.expect(200);
    assert_eq!(v["ok"], true);
    assert_eq!(v["service"], "emcp-ledger");
    assert_eq!(v["storage"], crate::backend::name());
}

#[tokio::test]
async fn benchmarks_create_list_filter_and_validation() {
    let env = Env::start().await;
    let id = uniq("bm");
    let v = env
        .post("/api/v1/benchmarks", json!({"benchmark_id": id, "type": "continuous_opt", "version": "v1", "reason": "r",
            "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"}))
        .await
        .expect(201);
    assert_eq!(v["benchmark_id"], id.as_str());
    assert_eq!(v["type"], "continuous_opt");
    assert_eq!(v["current_version"], "v1");
    assert_eq!(v["status"], "active");
    assert_eq!(v["official_scorer"], "overall_pass_rate");

    let list = env.get("/api/v1/benchmarks").await.expect(200);
    let b = find(&list["benchmarks"], "benchmark_id", &id).expect("listed");
    for k in ["type", "benchmark_rev", "version", "status", "status_reason", "description", "official_scorer", "delta_min",
        "prior_flawed_version", "ok_runs", "versions", "scorers"] {
        assert!(b.get(k).is_some(), "benchmark missing key {k}: {b}");
    }
    assert_eq!(b["status_reason"], "r");
    assert!(b["delta_min"].is_null());
    assert_eq!(b["ok_runs"], 0);
    assert_eq!(b["versions"].as_array().unwrap().len(), 1);
    let scorer_ids: Vec<&str> = b["scorers"].as_array().unwrap().iter().filter_map(|s| s["scorer_id"].as_str()).collect();
    assert!(scorer_ids.contains(&"overall_pass_rate"), "{b}");
    assert!(scorer_ids.contains(&"log_gap_score"), "{b}");

    // filters
    let by_type = env.get("/api/v1/benchmarks?type=continuous_opt").await.expect(200);
    assert!(find(&by_type["benchmarks"], "benchmark_id", &id).is_some());
    let other = env.get("/api/v1/benchmarks?type=oracle_conformance").await.expect(200);
    assert!(find(&other["benchmarks"], "benchmark_id", &id).is_none());
    let by_status = env.get("/api/v1/benchmarks?status=quarantined").await.expect(200);
    assert!(find(&by_status["benchmarks"], "benchmark_id", &id).is_none());

    // validation
    let r = env.post("/api/v1/benchmarks", json!({"benchmark_id": "  ", "official_scorer": "overall_pass_rate"})).await;
    assert_error_contains(&r, 400, "benchmark_id is required");
    let r = env.post("/api/v1/benchmarks", json!({"benchmark_id": uniq("bm"), "official_scorer": ""})).await;
    assert_error_contains(&r, 400, "official_scorer is required");
    assert_rejected(&env.post("/api/v1/benchmarks", json!({})).await);
    assert_rejected(&env.post_raw("/api/v1/benchmarks", "{not json").await);
}

#[tokio::test]
async fn benchmark_status_versions_and_rerun_candidates() {
    let env = Env::start().await;
    let (bm, th, model) = (uniq("bm"), uniq("th"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &th).await;
    // v1 theory run that is only noise
    mk_run(&env, &format!("{bm}-c1"), &bm, "CONTROL", None, &model, 5, 10).await;
    mk_run(&env, &format!("{bm}-c2"), &bm, "CONTROL", None, &model, 5, 10).await;
    mk_run(&env, &format!("{bm}-c3"), &bm, "CONTROL", None, &model, 5, 10).await;
    for i in 0..3 {
        mk_run(&env, &format!("{bm}-t{i}"), &bm, &tid, Some(&tid), &model, 5, 10).await;
    }

    let r = env.patch(&format!("/api/v1/benchmarks/{bm}/status"), json!({"status": "quarantined", "reason": ""})).await;
    assert_error_contains(&r, 400, "reason is required");
    let q = env.patch(&format!("/api/v1/benchmarks/{bm}/status"), json!({"status": "quarantined", "reason": "spec wall"})).await.expect(200);
    assert_eq!(q["benchmark_id"], bm.as_str());
    assert_eq!(q["version"], "v1");
    assert_eq!(q["status"], "quarantined");
    assert_eq!(q["status_reason"], "spec wall");
    assert_error(&env.patch("/api/v1/benchmarks/nope-bm/status", json!({"status": "quarantined", "reason": "x"})).await, 404);

    let r = env.post(&format!("/api/v1/benchmarks/{bm}/versions"), json!({"version": " ", "reason": "x"})).await;
    assert_error_contains(&r, 400, "version is required");
    let v2 = env.post(&format!("/api/v1/benchmarks/{bm}/versions"), json!({"version": "v2", "reason": "fixed spec"})).await.expect(201);
    assert_eq!(v2["benchmark_id"], bm.as_str());
    assert_eq!(v2["current_version"], "v2");
    assert_eq!(v2["prior_version"], "v1");
    assert_eq!(v2["versions"].as_array().unwrap().len(), 2);
    assert_error(&env.post("/api/v1/benchmarks/nope-bm/versions", json!({"version": "v2"})).await, 404);

    // without a model every model with runs on the benchmark answers under by_model, never a default model
    let rr = env.get(&format!("/api/v1/benchmarks/{bm}/rerun-candidates")).await.expect(200);
    assert_eq!(rr["from_version"], "v1");
    assert_eq!(rr["target_version"], "v2");
    assert_eq!(rr["models"], json!([model.as_str()]), "{rr}");
    let c = find(&rr["by_model"][0]["rerun_candidates"], "theory_id", &tid).expect("noise theory is a candidate");
    assert_eq!(c["old_verdict"], "NOISE");
    let rr = env.get(&format!("/api/v1/benchmarks/{bm}/rerun-candidates?model={model}")).await.expect(200);
    let c = find(&rr["rerun_candidates"], "theory_id", &tid).expect("noise theory is a candidate");
    assert_eq!(c["old_verdict"], "NOISE");
    let rr = env.get(&format!("/api/v1/benchmarks/{bm}/rerun-candidates?from_version=v1&model={model}")).await.expect(200);
    assert_eq!(rr["from_version"], "v1");
    assert_error(&env.get("/api/v1/benchmarks/nope-bm/rerun-candidates").await, 404);

    // runs filter by benchmark_rev
    let v1 = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}&benchmark_rev=v1")).await.expect(200);
    assert_eq!(v1["runs"].as_array().unwrap().len(), 6);
    let v2 = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}&benchmark_rev=v2")).await.expect(200);
    assert_eq!(v2["runs"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn runs_lifecycle_outcomes_filters_and_errors() {
    let env = Env::start().await;
    let (bm, th, model) = (uniq("bm"), uniq("th"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &th).await;
    let rid = format!("{bm}-r1");

    let v = env
        .post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": rid, "benchmark_id": bm, "arm": tid, "theory_id": tid, "model": model,
            "status": "running", "wave": "w1", "tokens": 0, "agent_time_s": 0.0, "outcomes": []}))
        .await
        .expect(201);
    assert_eq!(v["run_id"], rid.as_str());
    assert_eq!(v["benchmark_id"], bm.as_str());
    assert_eq!(v["benchmark_rev"], "v1");
    assert_eq!(v["status"], "running");
    assert_eq!(v["outcome_count"], 0);
    assert_eq!(v["event_emitted"], "run.started");

    let a = env.post(&format!("/api/v1/runs/{rid}/outcomes"), json!({"outcomes": [
        {"item_id": "a", "split": "visible", "category": "x", "status": "passed", "duration_ms": 1.0},
        {"item_id": "b", "split": "hidden", "category": "y", "status": "failed", "error": "trace here"},
    ]})).await.expect(200);
    assert_eq!(a["run_id"], rid.as_str());
    assert_eq!(a["appended"], 2);
    assert_eq!(a["total_outcomes"], 2);
    // outcome defaults: split eval, category ""
    let a = env.post(&format!("/api/v1/runs/{rid}/outcomes"), json!({"outcomes": [{"item_id": "c", "status": "passed", "numeric_value": 1.5, "weight": 2.0}]})).await.expect(200);
    assert_eq!(a["total_outcomes"], 3);

    let all = env.get(&format!("/api/v1/runs/{rid}/outcomes")).await.expect(200);
    assert_eq!(all["run_id"], rid.as_str());
    assert_eq!(all["total_matching"], 3);
    let c = find(&all["outcomes"], "item_id", "c").unwrap();
    assert_eq!(c["split"], "eval");
    assert_eq!(c["numeric_value"], 1.5);
    assert_eq!(c["weight"], 2.0);
    let failed = env.get(&format!("/api/v1/runs/{rid}/outcomes?status=failed")).await.expect(200);
    assert_eq!(failed["total_matching"], 1);
    assert_eq!(failed["outcomes"][0]["error"], "trace here");
    let hidden = env.get(&format!("/api/v1/runs/{rid}/outcomes?split=hidden")).await.expect(200);
    assert_eq!(hidden["total_matching"], 1);
    let cat = env.get(&format!("/api/v1/runs/{rid}/outcomes?category=x")).await.expect(200);
    assert_eq!(cat["total_matching"], 1);

    let done = env.patch(&format!("/api/v1/runs/{rid}/complete"), json!({"status": "ok", "tokens": 500, "agent_time_s": 12.5})).await.expect(200);
    assert_eq!(done["run_id"], rid.as_str());
    assert_eq!(done["status"], "ok");
    assert_eq!(done["total_outcomes"], 3);
    assert_eq!(done["event_emitted"], "run.completed");

    // list + filters
    let runs = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}")).await.expect(200);
    let r = &runs["runs"][0];
    for k in ["run_id", "benchmark_id", "benchmark_rev", "arm", "theory_id", "model", "wave", "status", "failure_reason", "failure_category",
        "tokens", "agent_time_s", "paired_control_run_id", "evidence_path", "tags", "created_at", "completed_at"] {
        assert!(r.get(k).is_some(), "run missing key {k}: {r}");
    }
    assert_eq!(r["tokens"], 500);
    assert_eq!(r["agent_time_s"], 12.5);
    assert_eq!(r["wave"], "w1");
    assert!(r["completed_at"].is_string());
    for (q, n) in [
        (format!("arm={tid}"), 1), ("arm=CONTROL".to_string(), 0), (format!("theory_id={tid}"), 1),
        (format!("model={model}"), 1), ("model=other-model".to_string(), 0), ("status=ok".to_string(), 1),
        ("status=running".to_string(), 0), ("wave=w1".to_string(), 1), ("wave=w2".to_string(), 0),
    ] {
        let l = env.get(&format!("/api/v1/runs?fields=all&benchmark_id={bm}&{q}")).await.expect(200);
        assert_eq!(l["runs"].as_array().unwrap().len(), n, "filter {q}");
    }

    // status patch
    let r = env.patch(&format!("/api/v1/runs/{rid}/status"), json!({"status": "timeout", "reason": "hit the cap", "failure_category": "harness"})).await.expect(200);
    assert_eq!(r["run_id"], rid.as_str());
    assert_eq!(r["status"], "ok");
    assert_eq!(r["failure_reason"], "hit the cap");
    assert_eq!(r["failure_category"], "harness");
    assert_error_contains(&env.patch(&format!("/api/v1/runs/{rid}/status"), json!({"status": "invalid", "reason": "  "})).await, 400, "reason is required");
    assert_error_contains(&env.patch(&format!("/api/v1/runs/{rid}/status"), json!({"status": "bogus", "reason": "x"})).await, 400, "not one of");
}

#[tokio::test]
async fn run_errors_and_unknown_ids() {
    let env = Env::start().await;
    let bm = uniq("bm");
    mk_bench(&env, &bm, json!({})).await;
    assert_error_contains(&env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "benchmark_id": "nope-bm", "arm": "CONTROL"})).await, 404, "unknown benchmark");
    assert_error_contains(&env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "benchmark_id": bm, "arm": "CONTROL", "status": "bogus"})).await, 400, "not one of");
    assert_rejected(&env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "arm": "CONTROL"})).await);
    // without an arm or a theory it is a control run
    let run = env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "benchmark_id": bm})).await.expect(201);
    assert_eq!(run["control"], true, "{run}");
    assert_error_contains(&env.get("/api/v1/runs/nope-run/outcomes").await, 404, "unknown run_id");
    assert_error(&env.post("/api/v1/runs/nope-run/outcomes", json!({"outcomes": []})).await, 404);
    assert_error(&env.patch("/api/v1/runs/nope-run/complete", json!({"status": "ok"})).await, 404);
    assert_error(&env.patch("/api/v1/runs/nope-run/status", json!({"status": "invalid", "reason": "x", "cause": "leak"})).await, 404);
    assert_error(&env.patch("/api/v1/runs/nope-run/evidence", json!({"evidence_path": "/x"})).await, 404);
    assert_error(&env.post("/api/v1/benchmarks/nope-bm/scorers", json!({"scorer_id": "overall_pass_rate"})).await, 404);
    assert_error(&env.post("/api/v1/benchmarks/nope-bm/score", json!({"scorer_id": "overall_pass_rate"})).await, 404);
    assert_error(&env.patch("/api/v1/benchmarks/nope-bm/official-scorer", json!({"scorer_id": "overall_pass_rate"})).await, 404);
    assert_error(&env.patch("/api/v1/benchmarks/nope-bm/delta-min", json!({"delta_min": 0.1})).await, 404);
    assert_error(&env.get("/api/v1/theories/nope-th/confidence").await, 404);
    assert_error(&env.get("/api/v1/theories/nope-th/results").await, 404);
    assert_error(&env.get("/api/v1/theories/nope-th/rule-advice").await, 404);
    assert_error(&env.post("/api/v1/theories/nope-th/logs", json!({"body": "x"})).await, 404);
    assert_error(&env.put("/api/v1/theories/nope-th/benchmarks", json!({"benchmark_ids": []})).await, 404);
    assert_error(&env.put("/api/v1/questions/nope-q/links", json!({"benchmark_ids": []})).await, 404);
    assert_error(&env.get("/api/v1/controls?benchmark_id=nope-bm").await, 404);
}

#[tokio::test]
async fn scorers_register_score_promote_and_controls() {
    let env = Env::start().await;
    let (bm, th, model) = (uniq("bm"), uniq("th"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &th).await;
    let (_, _) = seed_gain_cell(&env, &bm, &model, &tid, &bm).await;

    let reg = env.post(&format!("/api/v1/benchmarks/{bm}/scorers"), json!({"scorer_id": "jeffreys_net_bits", "direction": "higher", "description": "bits"})).await.expect(201);
    assert_eq!(reg["benchmark_id"], bm.as_str());
    assert_eq!(reg["official_scorer"], "overall_pass_rate");
    assert!(find(&reg["scorers"], "scorer_id", "jeffreys_net_bits").is_some_and(|s| s["direction"] == "higher"), "{reg}");
    assert_error_contains(&env.post(&format!("/api/v1/benchmarks/{bm}/scorers"), json!({"scorer_id": "no_such_plugin"})).await, 400, "unknown scorer plugin");

    let prev = env.post(&format!("/api/v1/benchmarks/{bm}/score"), json!({"scorer_id": "jeffreys_net_bits", "model": model})).await.expect(200);
    assert_eq!(prev["benchmark_id"], bm.as_str());
    assert_eq!(prev["scorer_id"], "jeffreys_net_bits");
    assert_eq!(prev["is_official_scorer"], false);
    assert_eq!(prev["direction"], "higher");
    assert_eq!(prev["control_n"], 4);
    assert_eq!(prev["control_values"].as_array().unwrap().len(), 4);
    assert_eq!(prev["points"].as_array().unwrap().len(), 8);
    assert_eq!(prev["rankings"][0]["theory_id"], tid.as_str());
    let off = env.post(&format!("/api/v1/benchmarks/{bm}/score"), json!({"scorer_id": "overall_pass_rate", "model": model})).await.expect(200);
    assert_eq!(off["is_official_scorer"], true);
    assert_eq!(off["rankings"][0]["verdict"], "SIGNIFICANT_GAIN");
    assert_error(&env.post(&format!("/api/v1/benchmarks/{bm}/score"), json!({"scorer_id": "unregistered", "model": model})).await, 404);
    assert_rejected(&env.post(&format!("/api/v1/benchmarks/{bm}/score"), json!({})).await);

    assert_error(&env.patch(&format!("/api/v1/benchmarks/{bm}/official-scorer"), json!({"scorer_id": "unregistered"})).await, 404);
    let pro = env.patch(&format!("/api/v1/benchmarks/{bm}/official-scorer"), json!({"scorer_id": "jeffreys_net_bits", "reason": "bits", "model": model})).await.expect(200);
    assert_eq!(pro["previous_official_scorer"], "overall_pass_rate");
    assert_eq!(pro["is_official_scorer"], true);

    // controls
    let c = env.get(&format!("/api/v1/controls?model={model}&benchmark_id={bm}")).await.expect(200);
    let row = &c["controls"][0];
    assert_eq!(row["benchmark_id"], bm.as_str());
    assert_eq!(row["n_ok"], 4);
    assert!(row["variance_band"].is_string());
    assert_eq!(row["values"].as_array().unwrap().len(), 4);
    assert!(row["median"].is_number());
    let none = env.get(&format!("/api/v1/controls?model={}&benchmark_id={bm}", model_for(&uniq("none")))).await.expect(200);
    assert_eq!(none["controls"][0]["variance_band"], "missing");
}

#[tokio::test]
async fn leaderboard_confidence_and_theory_results() {
    let env = Env::start().await;
    let (bm, th, model) = (uniq("bm"), uniq("th"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &th).await;
    let (_, treat) = seed_gain_cell(&env, &bm, &model, &tid, &bm).await;

    let top = env.get(&format!("/api/v1/leaderboard/top?model={model}&limit=5&only_significant=true")).await.expect(200);
    let ours = find(&top["by_benchmark"], "benchmark_id", &bm).expect("benchmark on leaderboard");
    assert_eq!(ours["top"][0]["theory_id"], tid.as_str());
    assert_eq!(ours["top"][0]["verdict"], "SIGNIFICANT_GAIN");
    assert_eq!(ours["top"][0]["method"], "welch_t");
    assert!(ours["top"][0]["delta_signed"].as_f64().unwrap() > 0.3);
    assert!(ours["top"][0]["token_ratio"].is_number());

    let conf = env.get(&format!("/api/v1/theories/{tid}/confidence?model={model}")).await.expect(200);
    assert_eq!(conf["confident_benchmarks"][0]["benchmark_id"], bm.as_str());
    assert!(conf["needs_confidence_benchmarks"].is_array());

    let log = env.post(&format!("/api/v1/theories/{tid}/logs"), json!({"kind": "autopsy", "author": "me", "run_ids": treat, "body": "worked"})).await.expect(201);
    assert!(log.is_object());
    assert_error_contains(&env.post(&format!("/api/v1/theories/{tid}/logs"), json!({"body": "  "})).await, 400, "body is required");
    let res = env.get(&format!("/api/v1/theories/{tid}/results?model={model}")).await.expect(200);
    assert_eq!(res["theory"]["theory_id"], tid.as_str());
    let logs = res["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["kind"], "autopsy");
    assert_eq!(logs[0]["author"], "me");
    assert_eq!(logs[0]["run_ids"].as_array().unwrap().len(), 4);
    assert_eq!(res["runs"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn theories_crud_mapping_and_filters() {
    let env = Env::start().await;
    let (bm, name) = (uniq("bm"), uniq("th"));
    mk_bench(&env, &bm, json!({})).await;
    // A theory's benchmarks are its question's benchmark_ids; relevant_benchmarks on create is ignored.
    let q = env.post("/api/v1/questions", json!({"title": uniq("q"), "benchmark_ids": [bm]})).await.expect(201);
    let qid = q["question_id"].as_str().unwrap().to_string();
    let v = env
        .post("/api/v1/theories", json!({"owner_question_id": qid, "name": name, "hypothesis": "h", "reference_url": "http://x", "reference_citation": "c", "relevant_benchmarks": ["elsewhere"]}))
        .await
        .expect(201);
    let tid = v["theory_id"].as_str().unwrap().to_string();
    assert!(tid.starts_with("TH-"), "{tid}");
    assert_eq!(v["name"], name.as_str());
    assert_eq!(v["hypothesis"], "h");
    assert_eq!(v["status"], "testing");
    assert_eq!(v["reference_url"], "http://x");
    assert_eq!(v["relevant_benchmarks"], json!([bm]));
    assert_eq!(v["scope"], json!({"benchmarks": [], "model_families": []}));

    let l = env.get("/api/v1/theories").await.expect(200);
    let t = find(&l["theories"], "theory_id", &tid).expect("listed");
    for k in ["name", "hypothesis", "status", "reference_url", "reference_citation", "created_at", "relevant_benchmarks", "question_benchmarks", "benchmarks_tested", "log_count"] {
        assert!(t.get(k).is_some(), "theory missing {k}: {t}");
    }
    assert_eq!(t["log_count"], 0);
    let l = env.get("/api/v1/theories?status=testing").await.expect(200);
    assert!(find(&l["theories"], "theory_id", &tid).is_some());
    let l = env.get("/api/v1/theories?status=rejected").await.expect(200);
    assert!(find(&l["theories"], "theory_id", &tid).is_none());
    // confirmed is an alias of accepted for the filter too
    assert_eq!(env.get("/api/v1/theories?status=confirmed").await.expect(200)["theories"].is_array(), true);

    let bm2 = uniq("bm");
    mk_bench(&env, &bm2, json!({})).await;
    let p = env.put(&format!("/api/v1/theories/{tid}/benchmarks"), json!({"benchmark_ids": [bm, bm2]})).await.expect(200);
    assert_eq!(p["theory_id"], tid.as_str());
    assert_eq!(p["applied"], false);
    assert_eq!(p["relevant_benchmarks"], json!([bm]));
    // Relinking the question moves every theory on it at once.
    env.put(&format!("/api/v1/questions/{qid}/links"), json!({"benchmark_ids": [bm2]})).await.expect(200);
    let l = env.get("/api/v1/theories").await.expect(200);
    let t = find(&l["theories"], "theory_id", &tid).expect("listed");
    assert_eq!(t["relevant_benchmarks"], json!([bm2]));

    assert_error_contains(&env.post("/api/v1/theories", json!({"name": "  "})).await, 400, "name is required");
    assert_rejected(&env.post("/api/v1/theories", json!({})).await);
}

#[tokio::test]
async fn questions_create_list_links_and_collision() {
    let env = Env::start().await;
    let (bm, th) = (uniq("bm"), uniq("th"));
    mk_bench(&env, &bm, json!({})).await;
    let tid = mk_theory(&env, &th).await;
    let title = uniq("q");
    let q = env.post("/api/v1/questions", json!({"title": title, "question": "does it?", "benchmark_ids": [bm]})).await.expect(201);
    let qid = q["question_id"].as_str().unwrap().to_string();
    assert!(qid.starts_with('Q'), "{qid}");
    assert_eq!(q["title"], title.as_str());
    assert_eq!(q["question"], "does it?");
    assert_eq!(q["status"], "open");
    assert_eq!(q["benchmark_ids"], json!([bm]));
    assert_eq!(q["theory_ids"], json!([]));

    let l = env.get("/api/v1/questions").await.expect(200);
    let row = find(&l["questions"], "question_id", &qid).expect("listed");
    assert!(row["created_at"].is_string());
    assert_eq!(row["benchmark_ids"], json!([bm]));
    assert!(find(&env.get("/api/v1/questions?status=open").await.expect(200)["questions"], "question_id", &qid).is_some());
    assert!(find(&env.get("/api/v1/questions?status=closed").await.expect(200)["questions"], "question_id", &qid).is_none());

    let links = env.put(&format!("/api/v1/questions/{qid}/links"), json!({"theory_ids": [tid]})).await.expect(200);
    assert_eq!(links["question_id"], qid.as_str());
    assert_eq!(links["theory_ids"], json!([tid]));
    assert_eq!(links["benchmark_ids"], json!([bm]), "omitted links stay unchanged");
    let links = env.put(&format!("/api/v1/questions/{qid}/links"), json!({"benchmark_ids": []})).await.expect(200);
    assert_eq!(links["benchmark_ids"], json!([]));

    assert_error(&env.post("/api/v1/questions", json!({"question_id": qid, "title": "a different title"})).await, 409);
    assert_error_contains(&env.post("/api/v1/questions", json!({"title": " "})).await, 400, "title is required");
    let ow = env.post("/api/v1/questions", json!({"question_id": qid, "title": "renamed", "overwrite": true})).await.ok();
    assert_eq!(ow["title"], "renamed");
}

#[tokio::test]
async fn unknown_routes_and_methods() {
    let env = Env::start().await;
    assert_eq!(env.get("/api/v1/no-such-endpoint").await.status, 404);
    let r = env.post("/api/v1/health", json!({})).await;
    assert_eq!(r.status, 405, "{}", r.body);
}
