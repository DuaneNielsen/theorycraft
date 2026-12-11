//! Readable names for owners and submitters. list_questions and list_benchmarks carry each
//! row's `owner` and `owner_name`; every run carries `submitted_by` and `submitted_by_name`; leaderboard rows carry
//! `submitters` [{id, name}] and score points the submitter. A name is the one recorded in the `users` table (from a
//! signed-in caller's token claims when it writes, migration 6), else the user id. Runs on SQLite and on the pg profile.
use std::path::PathBuf;
use std::sync::Arc;

use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::{LedgerService, claims_display_name, display_name};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

/// The legacy owner of every pre-multi-user row on the live ledger (`app.legacy_owner`).
const LEGACY: &str = "user_01EXAMPLE00000000000000000";
const MODEL: &str = "gemini-4-hydrogen-medium";

fn req<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn svc() -> LedgerService {
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    LedgerService::new(Arc::new(backend::ledger_in_memory()), Arc::new(ScorerEngine::new(scorers)))
}

fn bench(id: &str) -> Value {
    json!({"benchmark_id": id, "type": "spec_fidelity", "measurement_class": "binary_battery",
           "official_scorer": "jeffreys_net_bits", "official_scorer_direction": "higher", "official_scorer_unit": "bits",
           "github_repo": format!("acme/bench-{id}")})
}

fn outcomes(passed: usize) -> Value {
    json!((0..4).map(|i| json!({"item_id": format!("t{i}"), "split": "visible",
        "status": if i < passed { "passed" } else { "failed" }})).collect::<Vec<_>>())
}

fn run(id: &str, arm: &str, passed: usize) -> Value {
    let theory = (arm != "CONTROL").then_some(arm);
    json!({"run_id": id, "benchmark_id": "bm", "arm": arm, "theory_id": theory, "model": MODEL, "status": "ok",
           "tags": {"question": "Q1"}, "outcomes": outcomes(passed)})
}

fn row<'a>(list: &'a Value, key: &str, id: &str) -> &'a Value {
    list.as_array().unwrap().iter().find(|r| r[key] == id).unwrap_or_else(|| panic!("{id} in {list}"))
}

/// A ledger written before multi-user (auth off: no owner, no submitter), then backfilled to the legacy owner.
async fn legacy_ledger() -> LedgerService {
    let s = svc();
    s.create_benchmark(req(bench("bm"))).await.unwrap();
    s.create_question(req(json!({"question_id": "Q1", "title": "Requirement Representation",
        "question": "What is the best way to specify requirements?", "benchmark_ids": ["bm"]}))).unwrap();
    s.create_theory(req(json!({"theory_id": "TH-1", "name": "Schema first", "owner_question_id": "Q1"}))).await.unwrap();
    s.set_question_links("Q1", req(json!({"theory_ids": ["TH-1"]}))).unwrap();
    for (id, arm, passed) in [("c1", "CONTROL", 1), ("c2", "CONTROL", 2), ("t1", "TH-1", 3), ("t2", "TH-1", 4)] {
        s.record_run(req(run(id, arm, passed))).unwrap();
    }
    assert!(s.db.backfill_multi_user(LEGACY).unwrap());
    s
}

#[tokio::test]
async fn owners_and_submitters_show_the_user_id_until_a_name_is_recorded() {
    let s = legacy_ledger().await;
    let qs = s.list_questions(None).unwrap();
    let q = row(&qs["questions"], "question_id", "Q1");
    assert_eq!((q["owner"].as_str(), q["owner_name"].as_str()), (Some(LEGACY), Some(LEGACY)), "{q}");
    // the fields that were there stay as they were (additive only)
    assert_eq!(q["question"], "What is the best way to specify requirements?");
    assert_eq!(q["benchmark_ids"], json!(["bm"]));
    let bs = s.list_benchmarks(None, None).unwrap();
    let b = row(&bs["benchmarks"], "benchmark_id", "bm");
    assert_eq!((b["owner"].as_str(), b["owner_name"].as_str()), (Some(LEGACY), Some(LEGACY)), "{b}");
    let r = s.get_run("t1").unwrap();
    assert_eq!((r["submitted_by"].as_str(), r["submitted_by_name"].as_str()), (Some(LEGACY), Some(LEGACY)), "{r}");

    // The legacy owner signs in and writes: the name from their token claims is recorded, and every read shows it.
    s.remember_user_name(LEGACY, "Duane").unwrap();
    let qs = s.list_questions(None).unwrap();
    assert_eq!(row(&qs["questions"], "question_id", "Q1")["owner_name"], "Duane");
    assert_eq!(row(&qs["questions"], "question_id", "Q1")["owner"], LEGACY, "the id stays alongside (the viewer's hover)");
    let bs = s.list_benchmarks(None, None).unwrap();
    assert_eq!(row(&bs["benchmarks"], "benchmark_id", "bm")["owner_name"], "Duane");
    let runs = s.list_runs(&req(json!({"benchmark_id": "bm", "fields": "all"}))).unwrap();
    for r in runs["runs"].as_array().unwrap() {
        assert_eq!((r["submitted_by"].as_str(), r["submitted_by_name"].as_str()), (Some(LEGACY), Some("Duane")), "{r}");
    }
    let lb = s.question_leaderboard("Q1", "bm", false).await.unwrap();
    assert_eq!((lb["owner_name"].as_str(), lb["benchmark_owner_name"].as_str()), (Some("Duane"), Some("Duane")), "{lb}");
    // Q1 configures no baseline, so every model with runs answers under by_model.
    assert_eq!(lb["models"], json!([MODEL]), "{lb}");
    let th = row(&lb["by_model"][0]["rankings"], "theory_id", "TH-1");
    assert_eq!(th["submitters"], json!([{"id": LEGACY, "name": "Duane"}]), "{th}");
}

#[tokio::test]
async fn a_changed_name_replaces_the_old_one_and_names_never_mix_users() {
    let s = legacy_ledger().await;
    s.remember_user_name(LEGACY, "Duane").unwrap();
    s.remember_user_name(LEGACY, "Duane").unwrap();
    s.remember_user_name("user_kim", "kim@example.com").unwrap();
    s.remember_user_name(LEGACY, "Duane N").unwrap();
    let names = s.db.user_names().unwrap();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(display_name(&names, LEGACY), "Duane N");
    assert_eq!(display_name(&names, "user_kim"), "kim@example.com");
    assert_eq!(display_name(&names, "user_nobody"), "user_nobody", "falls back to the id");
}

#[tokio::test]
async fn leaderboards_and_score_points_name_each_runs_submitter() {
    let s = legacy_ledger().await;
    // kim reproduces TH-1 with two runs of her own; ana submits a control
    s.remember_user_name("user_kim", "Kim").unwrap();
    for (id, passed) in [("k1", 4), ("k2", 3)] {
        let mut r = run(id, "TH-1", passed);
        r["code_ref"] = json!({"repo": "kim/th-1", "commit": "abc1234"});
        let out = s.submit_run_as(req(r), Some("user_kim")).await.unwrap();
        assert_eq!(out["ok"], true, "{out}");
    }
    let ranked = s.rank_benchmark_filtered("bm", None, MODEL, None, false).await.unwrap();
    let v = serde_json::to_value(&ranked).unwrap();
    let th = row(&v["rankings"], "theory_id", "TH-1");
    assert_eq!(th["submitters"], json!([{"id": LEGACY, "name": LEGACY}, {"id": "user_kim", "name": "Kim"}]), "{th}");
    assert_eq!(th["reproduced_by"], json!(["user_kim"]), "{th}");
    let p = row(&v["points"], "run_id", "k1");
    assert_eq!((p["submitted_by"].as_str(), p["submitted_by_name"].as_str()), (Some("user_kim"), Some("Kim")), "{p}");
    let p = row(&v["points"], "run_id", "c1");
    assert_eq!((p["submitted_by"].as_str(), p["submitted_by_name"].as_str()), (Some(LEGACY), Some(LEGACY)), "{p}");
}

#[tokio::test]
async fn a_signed_in_record_run_records_its_submitter_and_auth_off_records_none() {
    let s = legacy_ledger().await;
    s.record_run_as(req(run("r-anon", "CONTROL", 2)), None).await.unwrap();
    let r = s.get_run("r-anon").unwrap();
    assert_eq!((r["submitted_by"].clone(), r["submitted_by_name"].clone()), (Value::Null, Value::Null), "{r}");
    s.remember_user_name("user_ana", "Ana").unwrap();
    let mut signed = run("r-ana", "CONTROL", 2);
    signed["code_ref"] = json!({"repo": "ana/bench-bm", "commit": "abc1234"});
    let out = s.record_run_as(req(signed), Some("user_ana")).await.unwrap();
    assert_ne!(out["ok"], false, "{out}");
    let r = s.get_run("r-ana").unwrap();
    assert_eq!((r["submitted_by"].as_str(), r["submitted_by_name"].as_str()), (Some("user_ana"), Some("Ana")), "{r}");
    // re-recording the run as someone else keeps the first submitter
    s.record_run_as(req(json!({"run_id": "r-ana", "benchmark_id": "bm", "arm": "CONTROL", "model": MODEL, "status": "ok",
        "tags": {"question": "Q1"}, "overwrite": true, "outcomes": outcomes(3), "code_ref": {"repo": "kim/bench-bm", "commit": "abc1234"}})),
        Some("user_kim")).await.unwrap();
    assert_eq!(s.get_run("r-ana").unwrap()["submitted_by"], "user_ana");
}

#[tokio::test]
async fn signed_in_owners_are_named_on_questions_benchmarks_and_question_leaderboards() {
    let s = svc();
    s.remember_user_name("user_ana", "Ana").unwrap();
    s.create_benchmark_as(req(bench("bm")), Some("user_kim")).await.unwrap();
    s.create_question_as(req(json!({"question_id": "Q1", "title": "T", "benchmark_ids": ["bm"]})), Some("user_ana")).unwrap();
    let q = s.list_questions(None).unwrap();
    assert_eq!((q["questions"][0]["owner"].as_str(), q["questions"][0]["owner_name"].as_str()), (Some("user_ana"), Some("Ana")));
    let b = s.list_benchmarks(None, None).unwrap();
    assert_eq!((b["benchmarks"][0]["owner"].as_str(), b["benchmarks"][0]["owner_name"].as_str()), (Some("user_kim"), Some("user_kim")));
    let lb = s.question_leaderboard("Q1", "bm", false).await.unwrap();
    assert_eq!((lb["owner_name"].as_str(), lb["benchmark_owner"].as_str(), lb["benchmark_owner_name"].as_str()),
        (Some("Ana"), Some("user_kim"), Some("user_kim")), "{lb}");
}

#[tokio::test]
async fn auth_off_rows_have_no_owner_and_a_null_name() {
    let s = svc();
    s.create_benchmark(req(bench("bm"))).await.unwrap();
    s.create_question(req(json!({"question_id": "Q1", "title": "T"}))).unwrap();
    let q = s.list_questions(None).unwrap();
    assert_eq!((q["questions"][0]["owner"].clone(), q["questions"][0]["owner_name"].clone()), (Value::Null, Value::Null));
    let b = s.list_benchmarks(None, None).unwrap();
    assert_eq!((b["benchmarks"][0]["owner"].clone(), b["benchmarks"][0]["owner_name"].clone()), (Value::Null, Value::Null));
}

#[test]
fn the_display_name_is_the_name_claim_else_the_email() {
    assert_eq!(claims_display_name(&json!({"name": "Kim Lee", "email": "kim@example.com"})).as_deref(), Some("Kim Lee"));
    assert_eq!(claims_display_name(&json!({"name": "  ", "email": "kim@example.com"})).as_deref(), Some("kim@example.com"));
    assert_eq!(claims_display_name(&json!({"email": " kim@example.com "})).as_deref(), Some("kim@example.com"));
    assert_eq!(claims_display_name(&json!({"sub": "user_x"})), None);
    assert_eq!(claims_display_name(&json!({"name": 7})), None);
}

#[test]
fn the_users_table_is_migration_6_and_journaled() {
    let s = svc();
    let rows = s.db.db().query("SELECT version, name FROM emcp_migrations WHERE version = 6", &[]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<String>("name").unwrap(), "users");
    assert!(s.db.user_names().unwrap().is_empty());
}

#[test]
fn the_viewer_names_owners_and_submitters_and_a_folded_question_keeps_its_text() {
    let output = std::process::Command::new("node")
        .arg("tests/owners_view.cjs")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run the viewer fixture");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}
