//! SSE at /api/v1/events: event names, payloads, benchmark filter.

use std::time::Duration;

use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn run_lifecycle_events_and_payloads() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let mut sse = Sse::open(&env, &format!("?benchmark_id={bm}")).await;
    let rid = format!("{bm}-r1");

    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": rid, "benchmark_id": bm, "arm": "TH-X", "theory_id": "TH-X", "model": model,
        "status": "running", "tokens": 0, "agent_time_s": 0.0, "outcomes": []})).await.expect(201);
    let ev = sse.until("run.started", |e| e.event == "run.started").await;
    assert_eq!(ev.data["run_id"], rid.as_str());
    assert_eq!(ev.data["benchmark_id"], bm.as_str());
    assert_eq!(ev.data["benchmark_rev"], "v1");
    assert_eq!(ev.data["arm"], "TH-X");
    assert_eq!(ev.data["theory_id"], "TH-X");
    assert_eq!(ev.data["model"], model.as_str());
    assert_eq!(ev.data["status"], "running");
    assert_eq!(ev.data["total_outcomes"], 0);

    env.post(&format!("/api/v1/runs/{rid}/outcomes"), json!({"outcomes": [{"item_id": "a", "status": "passed"}, {"item_id": "b", "status": "failed"}]})).await.expect(200);
    let ev = sse.until("run.outcomes", |e| e.event == "run.outcomes").await;
    assert_eq!(ev.data["run_id"], rid.as_str());
    assert_eq!(ev.data["benchmark_id"], bm.as_str());
    assert_eq!(ev.data["appended"], 2);
    assert_eq!(ev.data["total_outcomes"], 2);

    env.patch(&format!("/api/v1/runs/{rid}/complete"), json!({"status": "ok", "tokens": 7, "agent_time_s": 2.5})).await.expect(200);
    let ev = sse.until("run.completed", |e| e.event == "run.completed").await;
    assert_eq!(ev.data["run_id"], rid.as_str());
    assert_eq!(ev.data["status"], "ok");
    assert_eq!(ev.data["tokens"], 7);
    assert_eq!(ev.data["agent_time_s"], 2.5);
    assert_eq!(ev.data["total_outcomes"], 2);

    // a run recorded already finished emits run.completed straight away
    let rid2 = format!("{bm}-r2");
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": rid2, "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok", "outcomes": []})).await.expect(201);
    let ev = sse.until("run.completed (record ok)", |e| e.event == "run.completed" && e.data["run_id"] == rid2.as_str()).await;
    assert_eq!(ev.data["arm"], "CONTROL");
}

#[tokio::test]
async fn run_updated_events_for_status_evidence_and_invalidate() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    for i in 1..=3 {
        env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": format!("{bm}-r{i}"), "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "running", "wave": "w", "outcomes": []})).await.expect(201);
    }
    let mut sse = Sse::open(&env, &format!("?benchmark_id={bm}")).await;

    env.patch(&format!("/api/v1/runs/{bm}-r1/status"), json!({"status": "invalid", "reason": "bad", "cause": "leak"})).await.expect(200);
    let ev = sse.until("run.updated status", |e| e.event == "run.updated" && e.data["run_id"] == format!("{bm}-r1").as_str()).await;
    assert_eq!(ev.data["benchmark_id"], bm.as_str());
    assert_eq!(ev.data["status"], "invalid");

    env.patch(&format!("/api/v1/runs/{bm}-r2/evidence"), json!({"evidence_path": "/mnt/ev/r2/"})).await.expect(200);
    let ev = sse.until("run.updated evidence", |e| e.event == "run.updated" && e.data["run_id"] == format!("{bm}-r2").as_str()).await;
    assert_eq!(ev.data["evidence_path"], "/mnt/ev/r2/");

    env.post("/api/v1/runs/invalidate", json!({"run_ids": [format!("{bm}-r3")], "reason": "stray", "cause": "protocol_violation"})).await.expect(200);
    let ev = sse.until("run.updated invalidate", |e| e.event == "run.updated" && e.data["run_id"] == format!("{bm}-r3").as_str()).await;
    assert_eq!(ev.data["status"], "invalid");
}

#[tokio::test]
async fn ledger_updated_events() {
    let env = Env::start().await;
    let bm = uniq("bm");
    mk_bench(&env, &bm, json!({})).await;
    let mut sse = Sse::open(&env, "").await;

    let tid = mk_theory(&env, &uniq("th")).await;
    let ev = sse.until("theory", |e| e.event == "ledger.updated" && e.data["entity"] == "theory" && e.data["id"] == tid.as_str()).await;
    assert_eq!(ev.data, json!({"entity": "theory", "id": tid, "question_id": "Q1"}));

    let q = env.post("/api/v1/questions", json!({"title": uniq("q")})).await.expect(201);
    let qid = q["question_id"].as_str().unwrap().to_string();
    sse.until("question", |e| e.event == "ledger.updated" && e.data["entity"] == "question" && e.data["id"] == qid.as_str()).await;
    env.put(&format!("/api/v1/questions/{qid}/links"), json!({"theory_ids": [tid]})).await.expect(200);
    sse.until("question_links", |e| e.event == "ledger.updated" && e.data["entity"] == "question_links" && e.data["id"] == qid.as_str()).await;

    env.patch(&format!("/api/v1/benchmarks/{bm}/delta-min"), json!({"delta_min": 0.05})).await.expect(200);
    sse.until("benchmark delta_min", |e| e.event == "ledger.updated" && e.data["entity"] == "benchmark" && e.data["id"] == bm.as_str()).await;
}

#[tokio::test]
async fn benchmark_filter_excludes_other_benchmarks() {
    let env = Env::start().await;
    let (a, b, model) = (uniq("bma"), uniq("bmb"), model_for(&uniq("m")));
    mk_bench(&env, &a, json!({})).await;
    mk_bench(&env, &b, json!({})).await;
    let mut only_a = Sse::open(&env, &format!("?benchmark_id={a}")).await;
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": format!("{b}-r"), "benchmark_id": b, "arm": "CONTROL", "model": model, "status": "running", "outcomes": []})).await.expect(201);
    assert!(
        only_a.silent_for(Duration::from_millis(500), |e| e.data["benchmark_id"] == b.as_str()).await,
        "events of another benchmark leaked through the filter"
    );
    env.post("/api/v1/runs", json!({"tags":{"question":"Q1"}, "run_id": format!("{a}-r"), "benchmark_id": a, "arm": "CONTROL", "model": model, "status": "running", "outcomes": []})).await.expect(201);
    let ev = only_a.until("own event", |e| e.event == "run.started").await;
    assert_eq!(ev.data["benchmark_id"], a.as_str());
}

/// Several listeners at once, each hearing only what it asked for, and one that asked for everything.
#[tokio::test]
async fn each_listener_hears_what_it_asked_for() {
    let env = Env::start().await;
    let (a, b, model) = (uniq("bm-a"), uniq("bm-b"), model_for(&uniq("m")));
    for bm in [&a, &b] {
        mk_bench(&env, bm, json!({})).await;
    }
    let mut all = Sse::open(&env, "").await;
    let mut both = Sse::open(&env, &format!("?benchmark_id={a},{b}&event=run.*")).await;
    let mut question = Sse::open(&env, "?question_id=Q1,Q-NONE&event=run.completed").await;
    let mut only_b = Sse::open(&env, &format!("?benchmark_id={b}&event=run.*")).await;
    let mut wave = Sse::open(&env, &format!("?experiment={a}-w2&event=run.completed")).await;

    let ids = [format!("{a}-r1"), format!("{a}-r2"), format!("{b}-r3")];
    for (id, bm, wave) in [(&ids[0], &a, "w1"), (&ids[1], &a, "w2"), (&ids[2], &b, "w1")] {
        let run = json!({"tags": {"question": "Q1"}, "run_id": id, "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok", "wave": format!("{bm}-{wave}"), "outcomes": []});
        env.post("/api/v1/runs", run).await.expect(201);
    }
    for sse in [&mut all, &mut both, &mut question] {
        for id in &ids {
            let ev = sse.until(id, |e| e.event == "run.completed" && e.data["run_id"] == id.as_str()).await;
            assert_eq!(ev.data["question_id"], "Q1");
        }
    }
    let first = only_b.next(Duration::from_secs(5)).await.expect("b's run");
    assert_eq!(first.data["run_id"], ids[2].as_str());
    let first = wave.next(Duration::from_secs(5)).await.expect("the wave's run");
    assert_eq!((&first.data["run_id"], &first.data["wave"]), (&json!(ids[1]), &json!(format!("{a}-w2"))));
}

/// `limit` ends the stream, so a plain HTTP call can wait for the next event.
#[tokio::test]
async fn a_plain_call_waits_for_the_next_event_and_ends() {
    let env = Env::start().await;
    let (bm, model) = (uniq("bm"), model_for(&uniq("m")));
    mk_bench(&env, &bm, json!({})).await;
    let url = format!("{}/api/v1/events?benchmark_id={bm}&event=run.completed&limit=1", env.base);
    let answer = reqwest::get(url).await.unwrap();
    let run = json!({"tags": {"question": "Q1"}, "run_id": format!("{bm}-r1"), "benchmark_id": bm, "arm": "CONTROL", "model": model, "status": "ok", "outcomes": []});
    env.post("/api/v1/runs", run).await.expect(201);
    let text = tokio::time::timeout(Duration::from_secs(10), answer.text()).await.expect("the call ends by itself").unwrap();
    assert_eq!(text.matches("event: run.completed").count(), 1, "{text}");
    assert!(text.contains("id: "), "{text}");
}
