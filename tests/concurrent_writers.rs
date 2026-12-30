//! Two colours writing one ledger (blue-green): two LedgerDb handles on the same database, each with its own
//! connection(s), racing the read-modify-write paths. On SQLite the writers serialise on the file lock (IMMEDIATE); on
//! PostgreSQL the transactions are SERIALIZABLE and the framework retries the loser, so the outcome must be as if they
//! ran one after the other. Runs on either backend (tests/support/backend.rs).
use std::sync::{Arc, Barrier};
use std::thread;

use emcp_ledger::db::LedgerDb;
use emcp_ledger::inbox::Person;
use emcp_ledger::models::{BenchmarkRecord, OutcomeRecord, RunProvenance, RunRecord, ScorerRecord, TheoryRecord};
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use emcp_ledger::stars::Kind;

#[path = "support/backend.rs"]
mod backend;

/// Two handles ("blue" and "green") on one fresh ledger.
fn colours() -> (tempfile::TempDir, Arc<LedgerDb>, Arc<LedgerDb>) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("shared.sqlite");
    let blue = Arc::new(backend::ledger(&path));
    let green = Arc::new(backend::ledger(&path));
    (temp, blue, green)
}

/// Runs `f(colour, i)` for i in 0..n on both colours at once; returns blue's and green's results.
fn race<T: Send + 'static>(blue: &Arc<LedgerDb>, green: &Arc<LedgerDb>, n: usize, f: fn(&LedgerDb, usize) -> T) -> (Vec<T>, Vec<T>) {
    let start = Arc::new(Barrier::new(2));
    let spawn = |db: Arc<LedgerDb>| {
        let start = start.clone();
        thread::spawn(move || {
            start.wait();
            (0..n).map(|i| f(&db, i)).collect::<Vec<T>>()
        })
    };
    let (b, g) = (spawn(blue.clone()), spawn(green.clone()));
    (b.join().unwrap(), g.join().unwrap())
}

fn theory(name: String) -> TheoryRecord {
    TheoryRecord {
        owner_question_id: None,
        tool_mediated: false,
        theory_id: String::new(),
        name,
        hypothesis: String::new(),
        status: "testing".into(),
        reference_url: String::new(),
        reference_citation: String::new(),
        created_at: "2026-12-10T00:00:00Z".into(),
    }
}

fn run(id: &str) -> RunRecord {
    RunRecord {
        run_id: id.into(),
        benchmark_id: "bm".into(),
        benchmark_rev: "v1".into(),
        arm: "CONTROL".into(),
        theory_id: None,
        model: "m".into(),
        wave: None,
        status: "ok".into(),
        failure_reason: None,
        failure_category: None,
        cause: None,
        analysis_ref: None,
        timed_out: false,
        tokens: 0,
        agent_time_s: 0.0,
        paired_control_run_id: None,
        evidence_path: None,
        tags: serde_json::json!({}),
        created_at: "2026-12-10T00:00:00Z".into(),
        completed_at: None,
        submitted_by: None,
        submitted_by_name: None,
        scorer_revision: None,
    }
}

fn outcome(item: String) -> OutcomeRecord {
    OutcomeRecord { item_id: item, split: "eval".into(), category: String::new(), status: "passed".into(),
        numeric_value: None, weight: None, duration_ms: None, error: None, output: None }
}

fn seed_benchmark(db: &LedgerDb) {
    let bench = BenchmarkRecord {
        benchmark_id: "bm".into(), bench_type: "spec_fidelity".into(), current_version: "v1".into(), status: "active".into(),
        status_reason: String::new(), description: String::new(), official_scorer: "overall_pass_rate".into(),
        prior_flawed_version: None, created_at: "2026-12-10T00:00:00Z".into(), updated_at: "2026-12-10T00:00:00Z".into(),
        measurement_class: None,
    };
    let scorer = ScorerRecord {
        benchmark_id: "bm".into(), scorer_id: "overall_pass_rate".into(), direction: "higher".into(), unit: String::new(),
        description: String::new(), plugin_path: None, floor_kind: "none".into(), floor: None, ceiling: None,
    };
    db.upsert_benchmark(&bench, &scorer).unwrap();
}

#[test]
fn auto_ids_allocated_by_two_colours_never_collide() {
    let (_t, blue, green) = colours();
    let (b, g) = race(&blue, &green, 15, |db, i| {
        let mut t = theory(format!("{:p}-{i}", db));
        db.create_or_update_theory_atomic(&mut t, false, None).unwrap();
        t.theory_id
    });
    let mut ids: Vec<String> = b.into_iter().chain(g).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 30, "{ids:?}");
    assert_eq!(blue.list_theories(None).unwrap().len(), 30);
    assert_eq!(ids.first().map(String::as_str), Some("TH-001"));
    assert_eq!(ids.last().map(String::as_str), Some("TH-030"));
}

#[test]
fn a_run_is_certified_once_when_two_owners_race() {
    let (_t, blue, green) = colours();
    seed_benchmark(&blue);
    for i in 0..10 {
        blue.upsert_run_with_outcomes(&run(&format!("r{i}")), &[]).unwrap();
    }
    let (b, g) = race(&blue, &green, 10, |db, i| {
        let by = format!("{:p}", db);
        (by.clone(), db.certify_run(&format!("r{i}"), &by, None).unwrap())
    });
    for i in 0..10 {
        let ((bby, bres), (gby, gres)) = (&b[i], &g[i]);
        let winner = blue.run_provenance(&format!("r{i}")).unwrap().unwrap().certified_by.unwrap();
        match (bres, gres) {
            (None, Some(w)) => assert_eq!((w, &winner), (bby, bby)),
            (Some(w), None) => assert_eq!((w, &winner), (gby, gby)),
            other => panic!("run r{i}: exactly one colour certifies, got {other:?}"),
        }
    }
}

#[test]
fn a_submitted_run_id_is_written_once_when_two_colours_race() {
    let (_t, blue, green) = colours();
    seed_benchmark(&blue);
    let (b, g) = race(&blue, &green, 10, |db, i| {
        let sub = RunProvenance { submitted_by: Some(format!("{:p}", db)), code_repo: None, code_commit: None, code_path: None,
            reproduced_by: None, certified_by: None, certified_at: None, certification_note: None };
        let mut r = run(&format!("sub-{i}"));
        db.insert_submitted_run(&mut r, &[outcome(format!("{:p}", db))], &sub).unwrap()
    });
    for i in 0..10 {
        assert_eq!(b[i].is_some() as u8 + g[i].is_some() as u8, 1, "sub-{i}: {:?} {:?}", b[i], g[i]);
        let outcomes = blue.query_outcomes(&format!("sub-{i}"), None, None, None).unwrap();
        assert_eq!(outcomes.len(), 1, "the loser wrote nothing: {outcomes:?}");
    }
}

#[test]
fn outcomes_appended_by_two_colours_all_land() {
    let (_t, blue, green) = colours();
    seed_benchmark(&blue);
    blue.upsert_run_with_outcomes(&run("shared"), &[]).unwrap();
    let (b, g) = race(&blue, &green, 20, |db, i| db.append_outcomes("shared", &[outcome(format!("{:p}-{i}", db))]).unwrap());
    assert_eq!(b.len() + g.len(), 40);
    assert_eq!(blue.query_outcomes("shared", None, None, None).unwrap().len(), 40);
    assert_eq!(b.into_iter().chain(g).max(), Some(40), "the last append saw every other");
}

#[test]
fn stars_given_on_two_colours_at_once_count_once_per_person() {
    let (_dir, blue, green) = colours();
    seed_benchmark(&blue);
    // both colours give the star of each of the same 25 people
    let (b, g) = race(&blue, &green, 25, |db: &LedgerDb, i: usize| db.set_star(Kind::Benchmark, "bm", &format!("p{i}"), true).unwrap());
    assert_eq!(b.into_iter().chain(g).filter(|changed| *changed == Some(true)).count(), 25, "each star was new on one of them");
    assert_eq!(green.stars(Kind::Benchmark, Some("p3")).unwrap().of("bm"), (25, Some(true)));
}

#[test]
fn challenges_raised_on_two_colours_all_land_under_their_own_ids() {
    let (_dir, blue, green) = colours();
    seed_benchmark(&blue);
    let raise = |db: &LedgerDb, i: usize| {
        let req = serde_json::from_value(serde_json::json!({"benchmark_id": "b", "title": format!("t{i}"), "text": "why", "about": "benchmark"}));
        db.add_challenge("v1", &req.unwrap(), "ana").unwrap().challenge_id
    };
    let (b, g) = race(&blue, &green, 25, raise);
    let ids: std::collections::BTreeSet<String> = b.into_iter().chain(g).collect();
    assert_eq!(ids.len(), 50, "every challenge has an id of its own");
    assert_eq!(green.list_challenges(None, None).unwrap().len(), 50);
}

#[test]
fn a_topic_taken_on_two_colours_at_once_has_one_worker_and_every_message_its_own_id() {
    const N: usize = 10;
    let (_t, blue, green) = colours();
    let person = |i: usize| Person { id: format!("person-{i}"), single_user: false };
    let start = Barrier::new(2);
    let work = |db: &Arc<LedgerDb>, worker: &str| {
        let ledger = LedgerService::new(db.clone(), Arc::new(ScorerEngine::new("scorers")));
        start.wait();
        (0..N).map(|i| {
            ledger.write_to_agent(&person(i), "general", worker).unwrap();
            ledger.take_topic(&person(i), "general", worker, false).unwrap()["ok"] == true
        }).collect::<Vec<bool>>()
    };
    let (b, g) = thread::scope(|s| {
        let (b, g) = (s.spawn(|| work(&blue, "blue")), s.spawn(|| work(&green, "green")));
        (b.join().unwrap(), g.join().unwrap())
    });
    let mut ids = Vec::new();
    for i in 0..N {
        assert!(b[i] ^ g[i], "topic {i}: blue got it: {}, green got it: {}", b[i], g[i]);
        let said = blue.app_messages(&person(i).id, None).unwrap();
        assert_eq!(said.len(), 2, "topic {i}");
        ids.extend(said.into_iter().map(|m| m.message_id));
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 2 * N, "{ids:?}");
}
