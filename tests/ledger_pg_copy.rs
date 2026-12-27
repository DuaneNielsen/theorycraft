//! `emcp-ledger-v2 db copy` (the framework's SQLite-to-PostgreSQL copy, docs/postgres.md) on a ledger file from before
//! the migration journal that still held the per-theory benchmark list: opened once with today's code, the copy into a
//! throwaway PostgreSQL database carries every table, `theory_benchmarks_retired` included, with matching row counts and
//! checksums. PostgreSQL only (it needs a target): run it under the nextest `pg` profile, whose setup script
//! (ci/postgres-fixture.py) starts the postgres:16 container; emcp-testkit gives the test a private database in it.
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use emcp::db::{Executor, pg::PgPool};
use emcp_ledger::db::{LedgerDb, MIGRATIONS};
use emcp_testkit::TestDb;
use serde_json::Value;

#[path = "support/legacy.rs"]
mod legacy;

/// The per-theory list as a pre-question-owned-benchmarks ledger held it.
const RETIRED: [(&str, &str); 3] = [("TH-001", "bm-live"), ("TH-001", "old-bench"), ("TH-404", "gone-bench")];

fn db_copy(file: &Path, url: &str, extra: &[&str]) -> (Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_emcp-ledger-v2"))
        .current_dir(file.parent().unwrap())
        .env_remove("EMCP_LEDGER__STORAGE__URL")
        .args(["db", "copy", "--from"])
        .arg(file)
        .args(["--to", url, "--databases", "ledger", "--framework-store", "skip", "--json"])
        .args(extra)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let text = format!("exit {:?}\n{stdout}{}", out.status.code(), String::from_utf8_lossy(&out.stderr));
    let report = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("db copy report is not JSON ({e}): {text}"));
    assert!(out.status.success(), "{text}");
    (report, text)
}

/// Row count of every table in the SQLite ledger.
fn sqlite_counts(conn: &rusqlite::Connection) -> BTreeMap<String, u64> {
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name").unwrap()
        .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    names.into_iter().map(|t| {
        let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap();
        (t, n as u64)
    }).collect()
}

/// The copy report's tables, each checked: verified, same rows and checksum on both sides.
fn copied_counts(report: &Value, text: &str) -> BTreeMap<String, u64> {
    assert!(report["error"].is_null(), "{text}");
    let tables = report["tables"].as_array().unwrap_or_else(|| panic!("{text}"));
    tables.iter().map(|t| {
        let name = t["table"].as_str().unwrap().to_string();
        assert_eq!(t["database"], "ledger", "{text}");
        assert_eq!(t["matched"], true, "{name}: {text}");
        assert_eq!(t["source_rows"], t["target_rows"], "{name}: {text}");
        assert_eq!(t["source_checksum"], t["target_checksum"], "{name}: {text}");
        (name, t["source_rows"].as_u64().unwrap())
    }).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pre_port_ledger_with_retired_theory_benchmarks_copies_to_postgres_and_verifies() {
    let (source, target) = TestDb::copy_pair("ledger");
    let url = target.postgres_url().expect("a PostgreSQL target: run under the nextest pg profile").to_string();
    let file = source.root().join("ledger.sqlite");

    // A ledger file from before the migration journal and before questions owned benchmarks: no journal, no backfill keys, the per-theory list.
    legacy::seed_legacy_ledger(&file).await;
    let conn = rusqlite::Connection::open(&file).unwrap();
    conn.execute_batch("DROP TABLE IF EXISTS theory_benchmarks_retired;
        CREATE TABLE theory_benchmarks (theory_id TEXT NOT NULL, benchmark_id TEXT NOT NULL, PRIMARY KEY (theory_id, benchmark_id));").unwrap();
    for (t, b) in RETIRED {
        conn.execute("INSERT INTO theory_benchmarks VALUES (?1, ?2)", [t, b]).unwrap();
    }
    drop(conn);

    // Today's code opens it (as a colour would before the move): the list is kept, unread, as theory_benchmarks_retired.
    let db = LedgerDb::open(&file).unwrap();
    db.db().close();
    drop(db);
    let conn = rusqlite::Connection::open(&file).unwrap();
    let journal: Vec<i64> = conn.prepare("SELECT version FROM emcp_migrations ORDER BY version").unwrap()
        .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(journal, MIGRATIONS.iter().map(|m| m.identity().0).collect::<Vec<_>>());
    let source_counts = sqlite_counts(&conn);
    drop(conn);
    assert!(!source_counts.contains_key("theory_benchmarks"), "{source_counts:?}");
    assert_eq!(source_counts.get("theory_benchmarks_retired"), Some(&3), "{source_counts:?}");
    assert_eq!(source_counts.get("runs"), Some(&2), "{source_counts:?}");

    // Copy into the throwaway PostgreSQL database: every table, each verified by count and checksum.
    let (report, text) = tokio::task::spawn_blocking({
        let (file, url) = (file.clone(), url.clone());
        move || db_copy(&file, &url, &[])
    }).await.unwrap();
    assert_eq!(report["mode"], "copy", "{text}");
    assert_eq!(copied_counts(&report, &text), source_counts, "{text}");

    // Read back independently: the retired rows are in the ledger schema.
    let pg = PgPool::from_url(&url, &emcp::Db::postgres_schema("ledger"), 1, Duration::from_secs(10)).unwrap();
    let rows: Vec<(String, String)> = pg.checkout().unwrap()
        .query("SELECT theory_id, benchmark_id FROM theory_benchmarks_retired ORDER BY theory_id, benchmark_id", &[]).unwrap()
        .iter().map(|r| (r.get::<String>(0).unwrap(), r.get::<String>(1).unwrap())).collect();
    assert_eq!(rows, RETIRED.map(|(t, b)| (t.to_string(), b.to_string())));

    // And a verify-only pass over the copied target agrees.
    let (verify, text) = tokio::task::spawn_blocking({
        let (file, url) = (file.clone(), url.clone());
        move || db_copy(&file, &url, &["--verify-only"])
    }).await.unwrap();
    assert_eq!(verify["mode"], "verify-only", "{text}");
    assert_eq!(copied_counts(&verify, &text), source_counts, "{text}");
}
