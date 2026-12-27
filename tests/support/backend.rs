//! Which database the ledger suites run on. SQLite by default; `THEORYCRAFT_TEST_BACKEND=postgres` runs them on
//! PostgreSQL. The nextest `pg` profile (.config/nextest.toml) sets it, with `EMCP_TEST_PG_FILE`, from its setup script
//! (ci/postgres-fixture.py), which starts a throwaway postgres:16 container on a random loopback port for the run:
//! `cargo nextest run --profile pg`. Never a shared or live database.
//!
//! Included by each test crate with `#[path]`; not every crate uses every helper.
#![allow(dead_code)]

use std::path::Path;
use std::time::Duration;

use emcp_ledger::db::LedgerDb;

/// The admin URL of the run's PostgreSQL container, when the suites run on PostgreSQL.
pub fn postgres_url() -> Option<String> {
    if std::env::var("THEORYCRAFT_TEST_BACKEND").as_deref() != Ok("postgres") {
        return None;
    }
    let file = std::env::var_os("EMCP_TEST_PG_FILE")
        .expect("THEORYCRAFT_TEST_BACKEND=postgres needs the container: run under the nextest pg profile");
    Some(std::fs::read_to_string(file).expect("read the PostgreSQL fixture URL").trim().to_string())
}

/// "postgres" or "sqlite": the backend these suites run on (what health reports).
pub fn name() -> &'static str {
    if postgres_url().is_some() { "postgres" } else { "sqlite" }
}

/// The ledger a test would keep at `path`: that SQLite file, or on PostgreSQL a private app schema named for the path
/// (a temp dir per test), so opening the same path again reopens the same ledger.
pub fn ledger(path: &Path) -> LedgerDb {
    match postgres_url() {
        Some(url) => LedgerDb::from_db(open_postgres(&url, &format!("theorycraft-test:{}", path.display()))).expect("open ledger"),
        None => LedgerDb::open(path).expect("open sqlite ledger"),
    }
}

/// A private, empty ledger: in-memory SQLite or a fresh PostgreSQL schema.
pub fn ledger_in_memory() -> LedgerDb {
    match postgres_url() {
        Some(url) => LedgerDb::from_db(open_postgres(&url, &format!("theorycraft-test:{}", uuid::Uuid::new_v4()))).expect("open ledger"),
        None => LedgerDb::open_in_memory().expect("open in-memory ledger"),
    }
}

/// A private, empty database with no ledger in it yet, for a test that builds an older one: a SQLite file at `path` or a
/// fresh PostgreSQL schema.
pub fn empty_database(path: &Path) -> emcp::db::Db {
    match postgres_url() {
        Some(url) => open_postgres(&url, &format!("theorycraft-test:{}", path.display())),
        None => emcp::db::Db::open_sqlite(path, Duration::from_secs(10)).expect("open SQLite database"),
    }
}

fn open_postgres(url: &str, name: &str) -> emcp::db::Db {
    emcp::db::Db::open_postgres(url, name, 4, Duration::from_secs(10)).expect("open PostgreSQL ledger schema")
}

/// emcp-testkit servers: on PostgreSQL, each TestDb gets a private database in the container. Call before the first
/// TestServer of the test (nextest runs every test in its own process). A test that serves an existing SQLite ledger
/// file does not call it and stays on SQLite.
pub fn select_testkit_backend() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if postgres_url().is_some() {
        ONCE.call_once(|| emcp_testkit::select_test_backend(true));
    }
}
