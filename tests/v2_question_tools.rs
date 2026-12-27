//! What the sim's cases do not run of the question and theory tools: deleting a question, listing theories, pages, and
//! the whole lists the web app reads over REST. (tests/sim_unit_cases.rs runs the sim's own cases.)
//!
//! emcp-testkit needs one process per test, so run this file with nextest: `cargo nextest run --test v2_question_tools`.
use std::path::{Path, PathBuf};

use emcp_testkit::{TestConfig, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

async fn start() -> TestServer {
    start_with(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers")).await
}

async fn start_with(scorers: &Path) -> TestServer {
    backend::select_testkit_backend();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
        scorers.display(),
        root.join("ui").display()
    );
    let s = TestServer::start(emcp_ledger::v2::build_app(), TestConfig::default().yaml(&yaml)).await;
    let bench = json!({"benchmark_id": "bm", "type": "spec_fidelity", "version": "v1", "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"});
    assert_eq!(s.rest().post("/api/v1/benchmarks", &bench, None).await.0, 201);
    s
}

async fn tool(s: &TestServer, name: &str, args: Value) -> Value {
    let r = s.mcp(None).await.call(name, args, Default::default()).await;
    assert_eq!(r["isError"].as_bool(), Some(false), "{name}: {r}");
    r["structuredContent"].clone()
}

async fn question(s: &TestServer, id: &str, title: &str) {
    let q = json!({"question_id": id, "title": title, "question": format!("{title}?"), "benchmark_ids": ["bm"]});
    assert_eq!(s.rest().post("/api/v1/questions", &q, None).await.0, 201);
}

async fn theory(s: &TestServer, id: &str, question_id: &str) {
    let t = json!({"theory_id": id, "name": format!("theory {id}"), "question_id": question_id});
    let (st, b) = s.rest().post("/api/v1/theories/submit", &t, None).await;
    assert_eq!(st, 201, "{b}");
}

fn ids(rows: &Value, key: &str) -> Vec<String> {
    rows.as_array().unwrap().iter().map(|r| r[key].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn theories_come_ten_at_a_time_and_whole_over_rest() {
    let s = start().await;
    question(&s, "Q-A", "Which spec works").await;
    question(&s, "Q-B", "Which search works").await;
    for n in 0..12 {
        theory(&s, &format!("TH-A{n:02}"), "Q-A").await;
    }
    theory(&s, "TH-B", "Q-B").await;

    let first = tool(&s, "list_theories", json!({})).await;
    assert_eq!((&first["total"], &first["offset"], &first["next"]), (&json!(13), &json!(0), &json!(10)), "{first}");
    assert_eq!(first["more"], "Showing 1 to 10 of 13. Call list_theories { offset: 10 } for the next 10.");
    assert!(first["theories"][0]["more"].as_str().unwrap().starts_with("Call get_theory { theory_id: "), "{first}");
    let rest = tool(&s, "list_theories", json!({"offset": 10})).await;
    assert_eq!((rest["theories"].as_array().unwrap().len(), &rest["next"]), (3, &json!(null)), "{rest}");
    assert!(rest.get("more").is_none(), "{rest}");
    let mut all = [ids(&first["theories"], "theory_id"), ids(&rest["theories"], "theory_id")].concat();
    assert_eq!(all[0], "TH-B", "newest first");
    all.sort();
    all.dedup();
    // the web app asks for no page and gets every theory by its id: its reader turns the list round to show the newest first
    let (_, whole) = s.rest().get("/api/v1/theories", None).await;
    assert_eq!(ids(&whole["theories"], "theory_id"), all);
    assert_eq!(all.len(), 13, "every theory is on one page only");
    let (_, page) = s.rest().get("/api/v1/theories?limit=2", None).await;
    assert_eq!((page["theories"].as_array().unwrap().len(), &page["next"]), (2, &json!(2)), "{page}");

    let on_b = tool(&s, "list_theories", json!({"question_id": "Q-B"})).await;
    assert_eq!(ids(&on_b["theories"], "theory_id"), ["TH-B"], "{on_b}");
    assert_eq!(on_b["theories"][0]["question_id"], "Q-B");
    assert_eq!(tool(&s, "list_theories", json!({"status": "accepted"})).await["total"], 0);
    assert_eq!(tool(&s, "list_theories_without_evidence", json!({})).await["violations"], json!([]));
    s.stop().await;
}

#[tokio::test]
async fn questions_come_ten_at_a_time_and_whole_over_rest() {
    let s = start().await;
    for n in 0..12 {
        question(&s, &format!("Q-{n:02}"), "Which spec works").await;
    }
    let first = tool(&s, "list_research_questions", json!({})).await;
    assert_eq!((first["questions"].as_array().unwrap().len(), &first["total"], &first["next"]), (10, &json!(12), &json!(10)), "{first}");
    let (_, whole) = s.rest().get("/api/v1/questions", None).await;
    assert_eq!((whole["questions"].as_array().unwrap().len(), &whole["next"]), (12, &json!(null)));
    // what the web app reads of a question is still there
    let q = &whole["questions"][0];
    for key in ["question_id", "title", "question", "status", "owner_name", "created_at", "benchmark_ids", "theory_ids"] {
        assert!(q.get(key).is_some(), "{key}: {q}");
    }
    // the query is REST only: an agent looks things up with search_research
    let (_, found) = s.rest().get("/api/v1/questions?query=sourdough", None).await;
    assert_eq!(found["total"], 0, "{found}");
    assert_eq!(tool(&s, "list_research_questions", json!({"query": "sourdough"})).await["total"], 12);
    s.stop().await;
}

/// tests/sim_unit_cases.rs holds the search against the sim; here is what the sim's cases do not reach.
#[tokio::test]
async fn the_search_is_the_same_over_rest_and_leaves_archived_questions_out() {
    let s = start().await;
    for n in 0..12 {
        question(&s, &format!("Q-{n:02}"), "Which sourdough starter works").await;
    }
    theory(&s, "TH-1", "Q-03").await;
    let found = tool(&s, "search_research", json!({"query": "sourdough starters"})).await;
    let (_, over_rest) = s.rest().get("/api/v1/search?query=sourdough%20starters", None).await;
    assert_eq!(over_rest, found);
    assert_eq!((found["results"].as_array().unwrap().len(), &found["total"], &found["next"]), (10, &json!(12), &json!(10)), "{found}");
    assert_eq!(found["results"][0]["question_id"], "Q-00", "ties keep the ledger's order");
    assert_eq!(found["results"][0]["found_in"], json!(["title: sourdough, starters"]), "{found}");
    assert_eq!(
        found["more"],
        "Showing 1 to 10 of 12. Call search_research { query: \"sourdough starters\", offset: 10 } for the next 10."
    );

    tool(&s, "update_research_question", json!({"question_id": "Q-03", "status": "archived"})).await;
    let found = tool(&s, "search_research", json!({"query": "sourdough"})).await;
    assert_eq!(found["total"], 11, "{found}");
    let found = tool(&s, "search_research", json!({"query": "TH-1"})).await;
    assert_eq!(ids(&found["results"], "theory_id"), ["TH-1"], "{found}");
    assert_eq!(found["results"][0]["question_ids"], json!([]), "its question is archived: {found}");
    s.stop().await;
}

/// One update changes the lists, the baseline and the metrics together, or nothing.
#[tokio::test]
async fn an_update_applies_whole_or_not_at_all_and_a_dropped_benchmark_loses_its_metric() {
    let s = start().await;
    question(&s, "Q-A", "Which spec works").await;
    let bad = json!({"question_id": "Q-A", "title": "New title", "scoring": {"bm": "oracle_pass_rate"}});
    let r = tool(&s, "update_research_question", bad).await;
    assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("scorer_not_registered")), "{r}");
    assert_eq!(tool(&s, "get_research_question", json!({"question_id": "Q-A"})).await["title"], "Which spec works");

    let good = json!({"question_id": "Q-A", "baseline": {"arm": "CONTROL", "model": "m-1"}, "scoring": {"bm": "overall_pass_rate"}});
    let r = tool(&s, "update_research_question", good).await;
    assert_eq!((&r["applied"], &r["baseline"]["model"], &r["scoring"]), (&json!(true), &json!("m-1"), &json!({"bm": "overall_pass_rate"})), "{r}");
    tool(&s, "update_research_question", json!({"question_id": "Q-A", "benchmark_ids": []})).await;
    let r = tool(&s, "update_research_question", json!({"question_id": "Q-A", "benchmark_ids": ["bm"]})).await;
    assert_eq!((&r["benchmark_ids"], &r["scoring"], &r["baseline"]["model"]), (&json!(["bm"]), &json!({}), &json!("m-1")), "{r}");
    s.stop().await;
}

#[tokio::test]
async fn a_deleted_question_leaves_its_runs() {
    let s = start().await;
    question(&s, "Q-A", "Which spec works").await;
    let run = json!({"run_id": "r1", "benchmark_id": "bm", "model": "m-1", "question": "Q-A", "status": "ok", "outcomes": [{"item_id": "a", "status": "passed"}]});
    tool(&s, "record_run", run).await;
    let r = s.mcp(None).await.call("delete_research_question", json!({"question_id": "Q-A"}), Default::default()).await;
    assert!(r["isError"] == true && r.to_string().contains("DELETE_CONFIRM_REQUIRED"), "{r}");
    let r = tool(&s, "delete_research_question", json!({"question_id": "Q-A", "confirm": "Q-A"})).await;
    assert_eq!((&r["ok"], &r["applied"], &r["deleted"], &r["runs_detached"]), (&json!(true), &json!(true), &json!("Q-A"), &json!(1)), "{r}");
    assert_eq!(s.rest().get("/api/v1/questions/Q-A", None).await.0, 404);
    assert_eq!(s.rest().get("/api/v1/runs/r1", None).await.0, 200);
    s.stop().await;
}

/// Two questions on one benchmark. A question's theories are those linked to it, proposed for it or with an ok run recorded
/// for it; the other question's theories stay out wherever its theories are ranked, counted or answered.
#[tokio::test]
async fn a_question_ranks_only_its_own_theories_on_a_shared_benchmark() {
    let s = start().await;
    for (id, title) in [("Q-A", "Which spec works"), ("Q-B", "Which search works"), ("Q-C", "Which model works")] {
        question(&s, id, title).await;
        tool(&s, "update_research_question", json!({"question_id": id, "baseline": {"arm": "CONTROL", "model": "m-1"}})).await;
    }
    for (id, question_id) in [("TH-A", "Q-A"), ("TH-B", "Q-B"), ("TH-L", "Q-C"), ("TH-R", "Q-B")] {
        theory(&s, id, question_id).await;
    }
    let run = async |run_id: &str, theory_id: Option<&str>, question_id: &str, passed: usize, status: &str| {
        let outcomes: Vec<Value> = (0..4).map(|i| json!({"item_id": format!("i{i}"), "status": if i < passed { "passed" } else { "failed" }})).collect();
        let mut r = json!({"run_id": run_id, "benchmark_id": "bm", "model": "m-1", "question": question_id, "status": status, "outcomes": outcomes});
        if let Some(t) = theory_id {
            r["theory_id"] = json!(t);
        }
        tool(&s, "record_run", r).await;
    };
    for (n, passed) in [1, 2, 1].into_iter().enumerate() {
        run(&format!("c{n}"), None, "Q-B", passed, "ok").await;
        run(&format!("a{n}"), Some("TH-A"), "Q-A", 3, "ok").await;
        run(&format!("b{n}"), Some("TH-B"), "Q-B", 4, "ok").await;
        run(&format!("l{n}"), Some("TH-L"), "Q-C", 2, "ok").await;
        run(&format!("r{n}"), Some("TH-R"), if n == 0 { "Q-A" } else { "Q-B" }, 2, "ok").await;
    }
    // a run that is still going brings no theory in
    run("b-running", Some("TH-B"), "Q-A", 0, "running").await;
    tool(&s, "update_research_question", json!({"question_id": "Q-A", "theory_ids": ["TH-L"]})).await;

    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    for (id, lead, own) in [("Q-A", "TH-A", vec!["TH-A", "TH-L", "TH-R"]), ("Q-B", "TH-B", vec!["TH-B", "TH-R"])] {
        let q = tool(&s, "get_research_question", json!({"question_id": id})).await;
        assert_eq!(sorted(ids(&q["theories"], "theory_id")), own, "{q}");
        assert_eq!((&q["total"], &q["theory_ids"], &q["answer"]["theory_id"]), (&json!(own.len()), &json!(own), &json!(lead)), "{q}");
        // every run on the benchmark is evidence, whichever question it was recorded for
        for t in q["theories"].as_array().unwrap() {
            assert_eq!(t["benchmarks"][0]["n_treatment"], 3, "{t}");
        }
        let on = tool(&s, "list_theories", json!({"question_id": id})).await;
        assert_eq!(sorted(ids(&on["theories"], "theory_id")), own, "{on}");

        let (_, board) = s.rest().get(&format!("/api/v1/questions/{id}/leaderboard?benchmark_id=bm"), None).await;
        assert_eq!(sorted(ids(&board["rankings"], "theory_id")), own, "{board}");

        let (_, answer) = s.rest().get(&format!("/api/v1/questions/{id}/answer"), None).await;
        let one = &answer["answers"][0];
        assert_eq!((&one["lead"]["theory_id"], &one["theories_considered"]), (&json!(lead), &json!(own.len())), "{answer}");
        assert!(ids(&answer["supporting_evidence"], "theory_id").iter().all(|t| own.contains(&t.as_str())), "{answer}");
        let (_, found) = s.rest().get("/api/v1/questions/search?query=works", None).await;
        let hit = found["matches"].as_array().unwrap().iter().find(|r| r["question_id"] == id).unwrap();
        assert_eq!(hit["lead_theory"]["theory_id"], lead, "{hit}");
        let (_, people) = s.rest().get(&format!("/api/v1/contributors/leaderboard?question_id={id}"), None).await;
        assert_eq!(people["contributors"][0]["winning_theories_owned"], 1, "{people}");

        // the question list's text names its lead; its chart draws that theory from the pooled lift
        let (_, list) = s.rest().get("/api/v1/questions", None).await;
        let row = list["questions"].as_array().unwrap().iter().find(|r| r["question_id"] == id).unwrap();
        assert_eq!((&row["lead"]["theory_id"], &row["theory_ids"]), (&json!(lead), &json!(own)), "{row}");
        let (_, lift) = s.rest().get(&format!("/api/v1/questions/{id}/pooled-lift"), None).await;
        assert_eq!(sorted(ids(&lift["theories"], "theory_id")), own, "{lift}");
        assert_eq!(lift["lead"], lead, "{lift}");
        assert!(lift["theories"].as_array().unwrap().iter().any(|t| t["theory_id"] == lead && t["treatment_min"].is_number()), "{lift}");
    }
    // a theory's page names the questions it is ranked in, and keeps all its runs
    for (id, questions, runs) in [("TH-A", vec!["Q-A"], 3), ("TH-B", vec!["Q-B"], 4), ("TH-L", vec!["Q-A", "Q-C"], 3), ("TH-R", vec!["Q-A", "Q-B"], 3)] {
        let t = tool(&s, "get_theory", json!({"theory_id": id})).await;
        assert_eq!((sorted(ids(&t["questions"], "question_id")), &t["runs_total"]), (questions.iter().map(|q| q.to_string()).collect(), &json!(runs)), "{t}");
    }
    s.stop().await;
}

/// A scorer that cannot run takes away where a question's theories stand, not the question.
#[tokio::test]
async fn a_question_whose_benchmark_cannot_be_scored_can_still_be_read() {
    let scorers = tempfile::tempdir().unwrap();
    for f in std::fs::read_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers")).unwrap() {
        let f = f.unwrap();
        std::fs::copy(f.path(), scorers.path().join(f.file_name())).unwrap();
    }
    let s = start_with(scorers.path()).await;
    question(&s, "Q-A", "Which spec works").await;
    theory(&s, "TH-A", "Q-A").await;
    std::fs::write(scorers.path().join("overall_pass_rate.mjs"), "process.exit(1);\n").unwrap();
    for (n, theory_id) in [None, None, None, Some("TH-A"), Some("TH-A"), Some("TH-A")].into_iter().enumerate() {
        let mut r = json!({"run_id": format!("r{n}"), "benchmark_id": "bm", "model": "m-1", "question": "Q-A", "status": "ok", "outcomes": [{"item_id": "a", "status": "passed"}]});
        if let Some(t) = theory_id {
            r["theory_id"] = json!(t);
        }
        tool(&s, "record_run", r).await;
    }

    let (st, q) = s.rest().get("/api/v1/questions/Q-A", None).await;
    assert_eq!(st, 200, "{q}");
    assert_eq!((&q["title"], &q["benchmark_ids"], &q["theory_ids"]), (&json!("Which spec works"), &json!(["bm"]), &json!(["TH-A"])), "{q}");
    // it says why, and gives no answer rather than "no theory has a run"
    let why = "the ledger could not score this question's benchmarks: the server's log has the error";
    assert_eq!(q["lead_error"], why, "{q}");
    let (_, list) = s.rest().get("/api/v1/questions", None).await;
    assert_eq!(list["questions"][0]["lead_error"], why, "{list}");
    for key in ["answer", "baselines", "theories", "total"] {
        assert!(q.get(key).is_none(), "{key}: {q}");
    }
    s.stop().await;
}
