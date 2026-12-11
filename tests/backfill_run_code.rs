//! The operator backfill of run code links (`emcp-ledger-v2 backfill-run-code`, src/backfill_run_code.rs,
//! docs/submitting-runs.md): a dry run writes nothing; --apply sets checked code on runs that have none; a run with code
//! is left alone, a failed check leaves its run untouched, rows that are not clean are counted by reason. The library on a
//! stub code host, and the binary end to end against the loopback code-host mock (never GitHub). Runs on SQLite and on
//! the nextest pg profile: `cargo test --test backfill_run_code`.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use emcp_ledger::backfill_run_code::{Row, Summary, backfill, parse_csv};
use emcp_ledger::db::LedgerDb;
use emcp_ledger::github::{CachedCodeHost, CodeHost};
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/code_mock.rs"]
mod code_mock;

const REPO: &str = "DuaneNielsen/theorycraft-experiments";
const SHA: &str = "1111111111111111111111111111111111111111";
const SHA2: &str = "2222222222222222222222222222222222222222";
const GONE: &str = "9999999999999999999999999999999999999999";

/// GitHub as the stub sees it: REPO has SHA and SHA2; the paths under theories/ that `paths` lists exist at both.
/// Every question asked is recorded.
struct Stub {
    commits: HashSet<&'static str>,
    paths: HashSet<&'static str>,
    asked_commits: Mutex<Vec<String>>,
    asked_paths: Mutex<Vec<String>>,
}

impl CodeHost for Stub {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        self.asked_commits.lock().unwrap().push(format!("{repo}@{}", commit.unwrap_or("")));
        let found = repo == REPO && commit.is_none_or(|c| self.commits.contains(c));
        Box::pin(async move { Ok(found) })
    }

    fn path_exists<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<bool>> {
        self.asked_paths.lock().unwrap().push(format!("{repo}@{commit}:{path}"));
        let found = self.paths.contains(path);
        Box::pin(async move { Ok(found) })
    }
}

fn req<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn scorers() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers")
}

/// A benchmark, a question and runs as the ledger held them before multi-user (auth off, no code), plus one run that
/// already cites code.
async fn seed(s: &LedgerService, runs: &[&str]) {
    s.create_benchmark(req(json!({"benchmark_id": "bm-a", "type": "spec_fidelity", "official_scorer": "overall_pass_rate",
        "official_scorer_direction": "higher", "official_scorer_unit": "pass rate"}))).await.unwrap();
    s.create_question(req(json!({"question_id": "Q1", "title": "Backfill", "question": "Does code backfill?", "benchmark_ids": ["bm-a"]}))).unwrap();
    for id in runs {
        let mut run = json!({"run_id": id, "benchmark_id": "bm-a", "arm": "TH-201", "theory_id": "TH-201", "model": "m", "status": "ok",
            "tags": {"question": "Q1"}, "outcomes": [{"item_id": "t1", "split": "visible", "status": "passed"}]});
        if *id == "r-has-code" {
            run["code_ref"] = json!({"repo": "kim/elsewhere", "commit": "abc1234", "path": "x"});
        }
        s.record_run(req(run)).unwrap();
    }
}

fn row(id: &str, commit: &str, path: &str) -> Row {
    Row { run_id: id.into(), repo: REPO.into(), commit: commit.into(), path: path.into(), status: "clean".into(), reason: String::new() }
}

fn unmapped(id: &str, reason: &str) -> Row {
    Row { run_id: id.into(), status: "unmapped".into(), reason: reason.into(), ..Default::default() }
}

/// (repo, commit, path) the ledger holds for each run.
fn codes(db: &LedgerDb, ids: &[&str]) -> HashMap<String, (Option<String>, Option<String>, Option<String>)> {
    ids.iter()
        .map(|id| {
            let p = db.run_provenance(id).unwrap().unwrap();
            (id.to_string(), (p.code_repo, p.code_commit, p.code_path))
        })
        .collect()
}

const RUNS: [&str; 7] = ["r1", "r2", "r3", "r-has-code", "r-bad-commit", "r-bad-path", "r-unmapped"];

fn rows() -> Vec<Row> {
    vec![
        row("r1", SHA, "theories/TH-201"),
        row("r2", SHA, "theories/TH-201"),
        row("r3", SHA2, "theories/TH-202/"),
        row("r-has-code", SHA, "theories/TH-201"),
        row("r-bad-commit", GONE, "theories/TH-201"),
        row("r-bad-path", SHA, "theories/TH-999"),
        row("r-ghost", SHA, "theories/TH-201"),
        unmapped("r-unmapped", "no research commit: run predates the research repo"),
        unmapped("r-u2", "no research commit: run predates the research repo"),
        unmapped("r-u3", "code stripped: Frontier-derived wave withheld"),
    ]
}

#[tokio::test]
async fn dry_run_writes_nothing_apply_sets_checked_code_and_leaves_the_rest() {
    let db = Arc::new(backend::ledger_in_memory());
    let stub = Arc::new(Stub {
        commits: HashSet::from([SHA, SHA2]),
        paths: HashSet::from(["theories/TH-201", "theories/TH-202"]),
        asked_commits: Mutex::new(vec![]),
        asked_paths: Mutex::new(vec![]),
    });
    let s = LedgerService::new(db.clone(), Arc::new(ScorerEngine::new(scorers()))).with_code_host(Arc::new(CachedCodeHost::new(stub.clone())));
    seed(&s, &RUNS).await;
    let before = codes(&db, &RUNS);

    // Dry run: the summary, and not one row written.
    let dry = backfill(&s, &db, &rows(), false, 100).await.unwrap();
    assert_eq!(dry.to_set, ["r1", "r2", "r3"]);
    assert_eq!(dry.set, 0);
    assert_eq!(dry.skipped_existing, ["r-has-code"]);
    let failed: Vec<&str> = dry.failed_check.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(failed, ["r-bad-commit", "r-bad-path"], "{:?}", dry.failed_check);
    assert!(dry.failed_check.iter().all(|(_, why)| why.starts_with("code_not_found")), "{:?}", dry.failed_check);
    assert!(dry.failed_check[1].1.contains("theories/TH-999"), "{:?}", dry.failed_check);
    assert_eq!(dry.missing_runs, ["r-ghost"]);
    assert_eq!(dry.unmapped.get("no research commit: run predates the research repo"), Some(&2));
    assert_eq!(dry.unmapped.get("code stripped: Frontier-derived wave withheld"), Some(&1));
    assert!(!dry.ok());
    assert_eq!(codes(&db, &RUNS), before, "a dry run wrote");
    let rendered = dry.render();
    for needle in ["dry run", "would set:        3", "skipped-existing: 1", "failed-check:     2", "r-bad-path:", "missing runs:     1", "r-ghost", "unmapped:         3"] {
        assert!(rendered.contains(needle), "{needle} not in\n{rendered}");
    }
    // Asked once per commit and once per (commit, path), however many rows share them.
    let commits = stub.asked_commits.lock().unwrap().clone();
    assert_eq!(commits.len(), 3, "{commits:?}");
    assert_eq!(stub.asked_paths.lock().unwrap().len(), 3, "{:?}", stub.asked_paths.lock().unwrap());

    // Apply, one run per transaction: the checked code is set; everything else is as it was.
    let applied = backfill(&s, &db, &rows(), true, 1).await.unwrap();
    assert_eq!((applied.to_set.len(), applied.set), (3, 3));
    let after = codes(&db, &RUNS);
    let code = |c: &str, p: &str| (Some(REPO.to_string()), Some(c.to_string()), Some(p.to_string()));
    assert_eq!(after["r1"], code(SHA, "theories/TH-201"));
    assert_eq!(after["r2"], code(SHA, "theories/TH-201"));
    assert_eq!(after["r3"], code(SHA2, "theories/TH-202"), "the path is cleaned as a run write cleans it");
    for id in ["r-has-code", "r-bad-commit", "r-bad-path", "r-unmapped"] {
        assert_eq!(after[id], before[id], "{id} changed");
    }
    assert_eq!(after["r-has-code"].0.as_deref(), Some("kim/elsewhere"));
    // The run's code is served like a submitted run's.
    let served = s.get_run("r1").unwrap();
    assert_eq!(served["code_ref"]["repo"], REPO, "{served}");

    // Again: nothing left to set.
    let again = backfill(&s, &db, &rows(), true, 100).await.unwrap();
    assert_eq!((again.to_set.len(), again.set), (0, 0));
    assert_eq!(again.skipped_existing, ["r1", "r2", "r3", "r-has-code"]);
}

#[tokio::test]
async fn a_duplicate_clean_row_and_a_run_given_code_meanwhile_are_not_overwritten() {
    let db = Arc::new(backend::ledger_in_memory());
    let stub = Arc::new(Stub { commits: HashSet::from([SHA]), paths: HashSet::from(["a"]), asked_commits: Mutex::new(vec![]), asked_paths: Mutex::new(vec![]) });
    let s = LedgerService::new(db.clone(), Arc::new(ScorerEngine::new(scorers()))).with_code_host(stub);
    seed(&s, &["r1", "r2"]).await;
    let sum: Summary = backfill(&s, &db, &[row("r1", SHA, "a"), row("r1", SHA, "a")], false, 100).await.unwrap();
    assert_eq!(sum.to_set, ["r1"]);
    assert_eq!(sum.failed_check.len(), 1, "{:?}", sum.failed_check);
    // set_missing_run_code never replaces code: a run given code between the check and the write keeps it.
    let other = emcp_ledger::models::CodeRef { repo: "kim/x".into(), commit: "abc".into(), path: None, host: None };
    assert_eq!(db.set_missing_run_code(&[("r2".into(), other.clone())]).unwrap(), 1);
    let mine = emcp_ledger::models::CodeRef { repo: REPO.into(), commit: SHA.into(), path: None, host: None };
    assert_eq!(db.set_missing_run_code(&[("r2".into(), mine), ("nope".into(), other)]).unwrap(), 0);
    assert_eq!(db.run_provenance("r2").unwrap().unwrap().code_repo.as_deref(), Some("kim/x"));
}

/// The binary end to end: the configuration names the ledger and the code hosts (the loopback mock as GitHub).
#[tokio::test(flavor = "multi_thread")]
async fn the_cli_dry_runs_by_default_and_applies_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let mock = code_mock::CodeMock::start().await;
    let (db, storage) = match backend::postgres_url() {
        // The tool opens the logical database "ledger": its schema in the run's throwaway container (only this test uses it).
        Some(url) => {
            let db = emcp::db::Db::open_postgres(&url, "ledger", 4, std::time::Duration::from_secs(10)).unwrap();
            db.execute("DROP SCHEMA IF EXISTS ledger CASCADE", &[]).ok();
            let db = emcp::db::Db::open_postgres(&url, "ledger", 4, std::time::Duration::from_secs(10)).unwrap();
            (LedgerDb::from_db(db).unwrap(), Some(url))
        }
        None => (LedgerDb::open(dir.path().join("ledger.sqlite")).unwrap(), None),
    };
    let db = Arc::new(db);
    let s = LedgerService::new(db.clone(), Arc::new(ScorerEngine::new(scorers())));
    seed(&s, &["r1", "r2", "r-has-code"]).await;
    let config = dir.path().join("emcp-ledger.yaml");
    let backend_yaml = if storage.is_some() { "storage: {backend: postgres}\n" } else { "" };
    std::fs::write(&config, format!("{backend_yaml}app: {{db_file: \"{}\", {}}}\n", dir.path().join("ledger.sqlite").display(), mock.app_yaml())).unwrap();
    let csv = dir.path().join("map.csv");
    std::fs::write(&csv, format!("run_id,repo,commit,path,status,reason,note\nr1,{REPO},{SHA},theories/TH-201,clean,,\nr-has-code,{REPO},{SHA},theories/TH-201,clean,,\nfs-x,,,,unmapped,\"no research commit, recorded\",\n")).unwrap();

    let run = |args: Vec<String>| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_emcp-ledger-v2"));
        cmd.arg("backfill-run-code").args(args).current_dir(dir.path()).env_remove("EMCP_LEDGER__STORAGE__URL");
        if let Some(url) = &storage {
            cmd.env("EMCP_LEDGER__STORAGE__URL", url);
        }
        cmd
    };
    let exec = |mut cmd: std::process::Command| async move {
        let out = tokio::task::spawn_blocking(move || cmd.output().unwrap()).await.unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let args = |extra: &[&str]| {
        let mut v = vec!["--config".to_string(), config.display().to_string(), "--csv".into(), csv.display().to_string()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };

    let (code, out, err) = exec(run(args(&[]))).await;
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("dry run") && out.contains("would set:        1") && out.contains("skipped-existing: 1"), "{out}");
    assert!(out.contains("1  no research commit, recorded"), "{out}");
    assert_eq!(db.run_provenance("r1").unwrap().unwrap().code_repo, None, "a dry run wrote");
    let asked = mock.asked();
    assert!(asked.iter().any(|a| a.contains(&format!("/repos/{REPO}/commits/{SHA}"))), "{asked:?}");
    assert!(asked.iter().any(|a| a.contains(&format!("/repos/{REPO}/contents/theories/TH-201?ref={SHA}"))), "{asked:?}");

    let (code, out, err) = exec(run(args(&["--apply"]))).await;
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("applied") && out.contains("set:              1 (of 1 checked)"), "{out}");
    let p = db.run_provenance("r1").unwrap().unwrap();
    assert_eq!((p.code_repo.as_deref(), p.code_commit.as_deref(), p.code_path.as_deref()), (Some(REPO), Some(SHA), Some("theories/TH-201")));
    assert_eq!(db.run_provenance("r-has-code").unwrap().unwrap().code_repo.as_deref(), Some("kim/elsewhere"));

    // A path the host does not have: listed, the run untouched, exit 1.
    std::fs::write(&csv, format!("run_id,repo,commit,path,status,reason\nr2,{REPO},{SHA},theories/nope,clean,\n")).unwrap();
    let (code, out, err) = exec(run(args(&["--apply"]))).await;
    assert_eq!(code, Some(1), "{out}\n{err}");
    assert!(out.contains("failed-check:     1") && out.contains("r2: code_not_found"), "{out}");
    assert_eq!(db.run_provenance("r2").unwrap().unwrap().code_repo, None);

    // No --csv: a usage error, exit 2.
    let (code, _, err) = exec(run(vec!["--config".into(), config.display().to_string()])).await;
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--csv is required"), "{err}");
}

#[test]
fn a_sqlite_file_that_is_not_there_or_not_migrated_is_refused_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("none.sqlite");
    let config = dir.path().join("c.yaml");
    std::fs::write(&config, format!("app: {{db_file: \"{}\"}}\n", missing.display())).unwrap();
    let csv = dir.path().join("m.csv");
    std::fs::write(&csv, "run_id,repo,commit,path,status\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_emcp-ledger-v2"))
        .args(["backfill-run-code", "--config"]).arg(&config).arg("--csv").arg(&csv)
        .current_dir(dir.path()).env_remove("EMCP_LEDGER__STORAGE__URL").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no ledger at"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!missing.exists(), "the tool created a ledger");

    // An empty SQLite file has no migration journal: refused, and still no tables.
    let empty = emcp::db::Db::open_sqlite(&missing, std::time::Duration::from_secs(5)).unwrap();
    let err = LedgerDb::open_existing(empty.clone()).err().expect("refused");
    assert!(format!("{err:?}").contains("migration none of"), "{err:?}");
    assert!(empty.query("SELECT 1 FROM runs", &[]).is_err(), "open_existing created tables");
}

#[test]
fn the_mapping_file_parses() {
    let rows = parse_csv("run_id,repo,commit,path,status,reason,note\nr1,o/n,abc,p,clean,,\nr2,,,,unmapped,\"a, b\",\n").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].reason, "a, b");
}
