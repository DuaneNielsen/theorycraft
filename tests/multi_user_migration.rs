//! The multi-user storage migration (multi-user step B): the new columns are
//! added to fresh and old-schema ledgers, the `multi_user_owners` backfill applies Duane's ruling
//! exactly once, and a log's author defaults to the caller.
use std::path::Path;
use std::sync::Arc;

use emcp_ledger::db::{LedgerDb, MIGRATIONS};
use emcp_ledger::inbox::Person;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use emcp_ledger::stars::Kind;
use rusqlite::Connection;
use serde_json::json;

#[path = "support/backend.rs"]
mod backend;

/// (table, column) for every column the migration adds (and migration 7's code paths: runs.code_path,
/// benchmarks.code_commit, benchmarks.code_path).
const NEW_COLUMNS: [(&str, &str); 22] = [
    ("questions", "owner"), ("questions", "baseline_arm"), ("questions", "baseline_model"),
    ("question_benchmarks", "scorer_id"),
    ("benchmarks", "owner"), ("benchmarks", "github_repo"), ("benchmarks", "code_commit"), ("benchmarks", "code_path"),
    ("theories", "submitted_by"),
    ("scorers", "code_repo"), ("scorers", "code_commit"), ("scorers", "code_path"),
    ("runs", "submitted_by"), ("runs", "code_repo"), ("runs", "code_commit"), ("runs", "certified_by"),
    ("runs", "certified_at"), ("runs", "certification_note"), ("runs", "reproduced_by"), ("runs", "code_path"),
    ("ledger_migrations", "name"), ("theory_logs", "author"),
];

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)", [table, column], |r| r.get(0)).unwrap()
}

fn missing_columns(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    NEW_COLUMNS.iter().filter(|(t, c)| !has_column(&conn, t, c)).map(|(t, c)| format!("{t}.{c}")).collect()
}

type RunRow = (String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);

fn runs(path: &Path) -> Vec<RunRow> {
    let conn = Connection::open(path).unwrap();
    let mut st = conn.prepare("SELECT run_id, submitted_by, certified_by, certified_at, code_repo, code_commit, reproduced_by
                               FROM runs ORDER BY run_id").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
        .unwrap().collect::<Result<_, _>>().unwrap()
}

fn owners(path: &Path) -> Vec<(String, Option<String>)> {
    let conn = Connection::open(path).unwrap();
    let mut st = conn.prepare("SELECT 'question:' || question_id, owner FROM questions
                               UNION ALL SELECT 'benchmark:' || benchmark_id, owner FROM benchmarks
                               UNION ALL SELECT 'benchmark-repo:' || benchmark_id, github_repo FROM benchmarks
                               UNION ALL SELECT 'theory:' || theory_id, submitted_by FROM theories ORDER BY 1").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

/// The columns of NEW_COLUMNS a ledger lacks, through the portable API on either backend (a select of a missing column
/// fails; outside a transaction that aborts nothing).
fn missing_columns_db(db: &LedgerDb) -> Vec<String> {
    NEW_COLUMNS.iter()
        .filter(|(t, c)| db.db().query(&format!("SELECT {c} FROM {t} LIMIT 0"), &[]).is_err())
        .map(|(t, c)| format!("{t}.{c}")).collect()
}

#[test]
fn a_fresh_ledger_gets_every_column_and_the_backfill_runs_once() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("fresh.sqlite");
    let db = backend::ledger(&path);
    assert!(db.backfill_multi_user("duane").unwrap(), "first open runs the backfill");
    assert!(missing_columns_db(&db).is_empty(), "{:?}", missing_columns_db(&db));
    assert!(!db.backfill_multi_user("duane").unwrap(), "keyed in ledger_migrations: never again");
    drop(db);
    let db = backend::ledger(&path);
    assert!(!db.backfill_multi_user("someone-else").unwrap());
    let key: i64 = db.db()
        .query_one("SELECT COUNT(*) FROM ledger_migrations WHERE name = 'multi_user_owners'", &[]).unwrap().get(0).unwrap();
    assert_eq!(key, 1);
}

/// The newest migrations only add tables. A ledger with data takes them and reads as before, and the server from before
/// them still opens, reads and writes the ledger they made: two servers are updated one at a time.
#[test]
fn the_server_before_the_correction_histories_runs_on_a_ledger_that_has_them() {
    let before = MIGRATIONS.iter().position(|m| m.identity().1 == "benchmark_description_changes").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rolling.sqlite");
    let old = backend::empty_database(&path);
    old.migrate(&MIGRATIONS[..before]).unwrap();
    old.execute("INSERT INTO benchmarks (benchmark_id, type, current_version, status, description, official_scorer, created_at, updated_at)
        VALUES ('bm', 'spec_fidelity', 'v1', 'active', 'As created', 'overall_pass_rate', '2026-12-01', '2026-12-01')", &[]).unwrap();
    old.execute("INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status, created_at)
        VALUES ('r', 'bm', 'v1', 'TH-1', 'TH-1', 'm', 'ok', '2026-12-01')", &[]).unwrap();

    let new = LedgerDb::from_db(backend::empty_database(&path)).unwrap();
    assert_eq!(new.get_benchmark("bm").unwrap().unwrap().description, "As created");
    assert!(new.list_description_changes("bm").unwrap().is_empty());
    assert!(new.list_run_theory_changes("r").unwrap().is_empty());
    new.set_run_theory("r", "TH-2", None, "rae").unwrap();
    assert_eq!(new.set_benchmark_description("bm", "Corrected", "It was wrong", "rae").unwrap().as_deref(), Some("As created"));

    old.migrate(&MIGRATIONS[..before]).unwrap();
    let read: String = old.query_one("SELECT description FROM benchmarks WHERE benchmark_id = 'bm'", &[]).unwrap().get(0).unwrap();
    assert_eq!(read, "Corrected");
    old.execute("UPDATE benchmarks SET status = 'quarantined' WHERE benchmark_id = 'bm'", &[]).unwrap();
    assert_eq!(new.get_benchmark("bm").unwrap().unwrap().status, "quarantined");
    assert_eq!(new.list_description_changes("bm").unwrap().len(), 1);

    let read: String = old.query_one("SELECT theory_id FROM runs WHERE run_id = 'r'", &[]).unwrap().get(0).unwrap();
    assert_eq!(read, "TH-2");
    old.execute("UPDATE runs SET theory_id = 'TH-1' WHERE run_id = 'r'", &[]).unwrap();
    assert_eq!(new.get_run("r").unwrap().unwrap().theory_id.as_deref(), Some("TH-1"));
    assert_eq!(new.list_run_theory_changes("r").unwrap().len(), 1);
}

/// The same for the challenges to a benchmark, a table of its own: the server from before it goes on publishing versions.
#[test]
fn the_server_before_challenges_runs_on_a_ledger_that_has_them() {
    let before = MIGRATIONS.iter().position(|m| m.identity().1 == "benchmark_challenges").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rolling.sqlite");
    let old = backend::empty_database(&path);
    old.migrate(&MIGRATIONS[..before]).unwrap();
    old.execute("INSERT INTO benchmarks (benchmark_id, type, current_version, status, official_scorer, created_at, updated_at)
        VALUES ('bm', 'spec_fidelity', 'v1', 'active', 'overall_pass_rate', '2026-12-01', '2026-12-01')", &[]).unwrap();

    let new = LedgerDb::from_db(backend::empty_database(&path)).unwrap();
    assert!(new.list_challenges(Some("bm"), None).unwrap().is_empty());
    let raise = json!({"benchmark_id": "bm", "title": "Wrong", "text": "It is wrong.", "about": "benchmark"});
    let raised = new.add_challenge("v1", &serde_json::from_value(raise).unwrap(), "kim").unwrap();

    old.migrate(&MIGRATIONS[..before]).unwrap();
    old.execute("UPDATE benchmarks SET current_version = 'v2' WHERE benchmark_id = 'bm'", &[]).unwrap();
    assert_eq!(new.get_benchmark("bm").unwrap().unwrap().current_version, "v2");
    assert_eq!(new.list_challenges(Some("bm"), None).unwrap(), [raised]);
}

/// The same for stars, a table of its own: the server from before it goes on deleting questions, and the stars of one it
/// deleted are nobody's.
#[test]
fn the_server_before_stars_runs_on_a_ledger_that_has_them() {
    let before = MIGRATIONS.iter().position(|m| m.identity().1 == "stars").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rolling.sqlite");
    let old = backend::empty_database(&path);
    old.migrate(&MIGRATIONS[..before]).unwrap();
    for id in ["Q1", "Q2"] {
        old.execute("INSERT INTO questions (question_id, title, question, status, created_at) VALUES (?, 'T', 'Q?', 'open', '2026-12-01')", &[id.into()]).unwrap();
    }

    let new = LedgerDb::from_db(backend::empty_database(&path)).unwrap();
    for id in ["Q1", "Q2"] {
        assert_eq!(new.set_star(Kind::Question, id, "kim", true).unwrap(), Some(true));
    }

    old.migrate(&MIGRATIONS[..before]).unwrap();
    old.execute("DELETE FROM questions WHERE question_id = 'Q2'", &[]).unwrap();
    assert_eq!(new.stars(Kind::Question, None).unwrap().of("Q1"), (1, None));
    assert_eq!(new.set_star(Kind::Question, "Q2", "ana", true).unwrap(), None, "no such question any more");
}

/// The same for the inbox: the server from before it goes on changing what its topics are about.
#[test]
fn the_server_before_the_inbox_runs_on_a_ledger_that_has_one() {
    let before = MIGRATIONS.iter().position(|m| m.identity().1 == "inbox").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rolling.sqlite");
    let old = backend::empty_database(&path);
    old.migrate(&MIGRATIONS[..before]).unwrap();
    old.execute("INSERT INTO questions (question_id, title, question, status, created_at, owner) VALUES ('Q1', 'T', 'Q?', 'open', '2026-12-01', 'rae')", &[]).unwrap();

    let new = Arc::new(LedgerDb::from_db(backend::empty_database(&path)).unwrap());
    let ledger = LedgerService::new(new, Arc::new(ScorerEngine::new("scorers")));
    let rae = Person { id: "rae".into(), single_user: false };
    ledger.write_to_agent(&rae, "question:Q1", "What next?").unwrap();
    assert_eq!(ledger.take_topic(&rae, "question:Q1", "w1", false).unwrap()["ok"], true);

    old.migrate(&MIGRATIONS[..before]).unwrap();
    old.execute("DELETE FROM questions WHERE question_id = 'Q1'", &[]).unwrap();
    // her words are kept, and reading them does not fail on the question that is gone
    let inbox = ledger.read_inbox(&rae).unwrap();
    assert_eq!((&inbox["topics"][0]["worker"], &inbox["topics"][0]["waiting"][0]["about"]), (&json!("w1"), &json!("What next?")));
}

/// Builds a ledger in the schema before multi-user: today's tables with the new columns dropped, holding a question,
/// a benchmark with a scorer, a theory and three runs (ok, timeout, invalid). SQLite only: such a ledger is a file
/// from before the migration journal, so the journal is dropped too.
fn seed_old_schema(path: &Path) {
    drop(LedgerDb::open(path).unwrap());
    let conn = Connection::open(path).unwrap();
    conn.execute("DROP TABLE emcp_migrations", []).unwrap();
    for (table, column) in &NEW_COLUMNS[..17] {
        conn.execute(&format!("ALTER TABLE {table} DROP COLUMN {column}"), []).unwrap();
    }
    conn.execute_batch("
        INSERT INTO questions (question_id, title, created_at) VALUES ('Q1', 'spec', '2026-12-01');
        INSERT INTO benchmarks (benchmark_id, type, current_version, status, official_scorer, created_at, updated_at)
            VALUES ('bm', 'spec_fidelity', 'v1', 'active', 'overall_pass_rate', '2026-12-01', '2026-12-01');
        INSERT INTO scorers (benchmark_id, scorer_id, direction) VALUES ('bm', 'overall_pass_rate', 'higher');
        INSERT INTO question_benchmarks VALUES ('Q1', 'bm');
        INSERT INTO theories (theory_id, name, created_at, owner_question_id) VALUES ('TH-001', 'one', '2026-12-01', 'Q1');
        INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status, created_at) VALUES
            ('r-ok', 'bm', 'v1', 'TH-001', 'TH-001', 'm', 'ok', '2026-12-01'),
            ('r-timeout', 'bm', 'v1', 'CONTROL', NULL, 'm', 'timeout', '2026-12-01'),
            ('r-void', 'bm', 'v1', 'TH-001', 'TH-001', 'm', 'invalid', '2026-12-01');").unwrap();
    assert!(NEW_COLUMNS[..17].iter().all(|(t, c)| !has_column(&conn, t, c)), "the seed is in the old schema");
}

#[test]
fn an_old_schema_ledger_migrates_and_is_backfilled_per_the_ruling_once() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("old.sqlite");
    seed_old_schema(&path);

    let db = LedgerDb::open(&path).unwrap();
    assert!(db.backfill_multi_user("user_duane").unwrap());
    assert!(missing_columns(&path).is_empty(), "{:?}", missing_columns(&path));
    let d = || Some("user_duane".to_string());
    assert_eq!(owners(&path), [
        ("benchmark-repo:bm".to_string(), None), // grandfathered: no github_repo
        ("benchmark:bm".to_string(), d()),
        ("question:Q1".to_string(), d()),
        ("theory:TH-001".to_string(), d()),
    ]);
    let rows = runs(&path);
    let row = |id: &str| rows.iter().find(|r| r.0 == id).unwrap().clone();
    // valid runs are certified by Duane, at the migration; the invalidated run stays uncertified
    for id in ["r-ok", "r-timeout"] {
        let (_, by, cert, at, repo, commit, repro) = row(id);
        assert_eq!((by, cert, repo, commit, repro), (d(), d(), None, None, None), "{id}");
        assert!(at.is_some(), "{id}");
    }
    assert_eq!(row("r-void"), ("r-void".to_string(), d(), None, None, None, None, None));
    let conn = Connection::open(&path).unwrap();
    let scorer: (Option<String>, Option<String>, Option<String>) = conn.query_row(
        "SELECT code_repo, code_commit, code_path FROM scorers WHERE scorer_id = 'overall_pass_rate'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!(scorer, (None, None, None));
    let link: Option<String> = conn.query_row("SELECT scorer_id FROM question_benchmarks", [], |r| r.get(0)).unwrap();
    assert_eq!(link, None, "NULL: the official scorer");

    // Rows written after the migration (auth off) stay unowned, and a rerun with another owner changes nothing.
    conn.execute("INSERT INTO questions (question_id, title, created_at) VALUES ('Q2', 'later', '2026-12-10')", []).unwrap();
    conn.execute("UPDATE runs SET status = 'ok' WHERE run_id = 'r-void'", []).unwrap();
    let (before_owners, before_runs) = (owners(&path), runs(&path));
    drop(db);
    let db = LedgerDb::open(&path).unwrap();
    assert!(!db.backfill_multi_user("someone-else").unwrap());
    assert_eq!((owners(&path), runs(&path)), (before_owners.clone(), before_runs));
    assert!(before_owners.contains(&("question:Q2".to_string(), None)));
}

#[tokio::test]
async fn a_log_author_defaults_to_the_caller_and_to_analyst_without_one() {
    let temp = tempfile::tempdir().unwrap();
    let scorers = Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let svc = LedgerService::new(Arc::new(backend::ledger(&temp.path().join("l.sqlite"))), Arc::new(ScorerEngine::new(scorers)));
    let t = svc.create_theory(serde_json::from_value(json!({"name": "t", "owner_question_id": "Q1"})).unwrap()).await;
    let tid = match t {
        Ok(t) => t["theory_id"].as_str().unwrap().to_string(),
        // a ledger that requires a registered question: register one first
        Err(_) => {
            svc.create_question(serde_json::from_value(json!({"question_id": "Q1", "title": "q"})).unwrap()).unwrap();
            let t = svc.create_theory(serde_json::from_value(json!({"name": "t", "owner_question_id": "Q1"})).unwrap()).await.unwrap();
            t["theory_id"].as_str().unwrap().to_string()
        }
    };
    let log = |author: Option<&str>| serde_json::from_value(match author {
        Some(a) => json!({"body": "b", "author": a}),
        None => json!({"body": "b"}),
    }).unwrap();
    assert_eq!(svc.attach_theory_log(&tid, log(None)).unwrap()["author"], "analyst");
    assert_eq!(svc.attach_theory_log_as(&tid, log(None), None).unwrap()["author"], "analyst");
    assert_eq!(svc.attach_theory_log_as(&tid, log(None), Some("kim")).unwrap()["author"], "kim");
    assert_eq!(svc.attach_theory_log_as(&tid, log(Some("ana")), Some("kim")).unwrap()["author"], "ana");
}
