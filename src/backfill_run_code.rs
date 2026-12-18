//! The operator backfill of run code links: `emcp-ledger-v2 backfill-run-code --config <yaml> --csv <file> [--apply]`.
//!
//! Runs written before multi-user cite no code, and no API sets code on an existing run (a run's code is recorded only
//! when it is written). This sets it from a mapping file, run on the ledger's host like a migration
//! (docs/submitting-runs.md, "Backfilling code on existing runs"). The CSV has a header row and the columns
//! `run_id,repo,commit,path,status,reason` (others ignored). For each row with status `clean`:
//!
//! - the run must exist (else it is listed as a missing run);
//! - a run that already has code is left alone and counted (skipped-existing);
//! - the repo, commit and path are checked exactly as a signed-in run write checks its code_ref
//!   ([`LedgerService::check_run_code`]: the configured hosts, `app.run_code_hosts`), each (repo, commit) and
//!   (repo, commit, path) asked once ([`crate::github::CachedCodeHost`]), waiting out GitHub rate limits; a failed
//!   check is listed with its run id and leaves the run untouched;
//! - with `--apply`, the checked code is recorded, `--batch-size` runs per transaction, only on runs that still have none.
//!
//! Every other row is counted by its status and reason and never touched. Without `--apply` nothing is written (a dry
//! run, the default): the ledger is opened as it is, without migrations. Exit 0 when every clean row was set (or would
//! be) or skipped, 1 when a check failed or a run is missing, 2 on a usage, configuration or database error.
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crate::db::LedgerDb;
use crate::github::{CachedCodeHost, CodeHost, NamedCodeHost};
use crate::models::{CodeRef, LedgerError, LedgerResult};
use crate::service::LedgerService;

/// One row of the mapping file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    pub run_id: String,
    pub repo: String,
    pub commit: String,
    /// The folder or file in the repo; empty is the root.
    pub path: String,
    /// `clean` rows are backfilled; any other status (`unmapped`) is counted by reason.
    pub status: String,
    pub reason: String,
}

/// Splits CSV text into records (RFC 4180: quoted fields may hold commas, doubled quotes and newlines).
fn csv_records(text: &str) -> Vec<Vec<String>> {
    let (mut out, mut rec, mut field) = (Vec::new(), Vec::new(), String::new());
    let (mut quoted, mut chars) = (false, text.chars().peekable());
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') if field.is_empty() => quoted = true,
            (false, ',') => rec.push(std::mem::take(&mut field)),
            (false, '\r') => {}
            (false, '\n') => {
                rec.push(std::mem::take(&mut field));
                out.push(std::mem::take(&mut rec));
            }
            (false, c) => field.push(c),
        }
    }
    if !field.is_empty() || !rec.is_empty() {
        rec.push(field);
        out.push(rec);
    }
    out.retain(|r: &Vec<String>| !(r.len() == 1 && r[0].trim().is_empty()));
    out
}

/// Reads the mapping file: a header naming at least run_id, repo, commit, path and status (reason optional).
pub fn parse_csv(text: &str) -> Result<Vec<Row>, String> {
    let mut recs = csv_records(text).into_iter();
    let header: Vec<String> = recs.next().ok_or("the CSV is empty")?.iter().map(|h| h.trim().to_ascii_lowercase()).collect();
    let col = |name: &str| header.iter().position(|h| h == name);
    let need = |name: &str| col(name).ok_or_else(|| format!("the CSV header has no {name} column (it has: {})", header.join(", ")));
    let (id, repo, commit, path, status) = (need("run_id")?, need("repo")?, need("commit")?, need("path")?, need("status")?);
    let reason = col("reason");
    Ok(recs
        .map(|r| {
            let get = |i: usize| r.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
            Row {
                run_id: get(id),
                repo: get(repo),
                commit: get(commit),
                path: get(path),
                status: get(status).to_ascii_lowercase(),
                reason: reason.map(get).unwrap_or_default(),
            }
        })
        .collect())
}

/// What a backfill did, or would do in a dry run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Summary {
    pub applied: bool,
    pub rows: usize,
    /// Clean rows whose run has no code and whose code passed the check: set with --apply, else would be set.
    pub to_set: Vec<String>,
    /// With --apply, how many runs were set (a run that gained code meanwhile is not).
    pub set: usize,
    /// Clean rows whose run already has code (left alone).
    pub skipped_existing: Vec<String>,
    /// Clean rows whose code failed the check (or could not be checked), with why; left alone.
    pub failed_check: Vec<(String, String)>,
    /// Clean rows naming a run the ledger does not have.
    pub missing_runs: Vec<String>,
    /// Rows that are not clean, counted by status and reason; never touched.
    pub unmapped: BTreeMap<String, usize>,
}

impl Summary {
    pub fn ok(&self) -> bool {
        self.failed_check.is_empty() && self.missing_runs.is_empty()
    }

    /// The report printed at the end of a run.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let mode = if self.applied { "applied" } else { "dry run (nothing written; --apply to write)" };
        let _ = writeln!(s, "backfill-run-code: {mode}, {} rows", self.rows);
        if self.applied {
            let _ = writeln!(s, "  set:              {} (of {} checked)", self.set, self.to_set.len());
        } else {
            let _ = writeln!(s, "  would set:        {}", self.to_set.len());
        }
        let _ = writeln!(s, "  skipped-existing: {}", self.skipped_existing.len());
        let _ = writeln!(s, "  failed-check:     {}", self.failed_check.len());
        for (id, why) in &self.failed_check {
            let _ = writeln!(s, "    {id}: {why}");
        }
        let _ = writeln!(s, "  missing runs:     {}", self.missing_runs.len());
        for id in &self.missing_runs {
            let _ = writeln!(s, "    {id}");
        }
        let _ = writeln!(s, "  unmapped:         {}", self.unmapped.values().sum::<usize>());
        for (why, n) in &self.unmapped {
            let _ = writeln!(s, "    {n:>5}  {why}");
        }
        s
    }
}

/// A refusal's code and reason, for the failed-check list.
fn refusal_text(r: &serde_json::Value) -> String {
    let code = r["code"].as_str().or_else(|| r["error"].as_str()).unwrap_or("refused");
    let reason = r["reason"].as_str().or_else(|| r["message"].as_str()).unwrap_or("");
    // the how-to sentence after the first ". " is for API callers; the operator needs the finding
    let reason = reason.split(". Push").next().unwrap_or(reason);
    format!("{code}: {reason}")
}

/// Backfills `rows` into `db`, checking code with `svc` (whose code hosts the caller set up, cached for a bulk run).
/// With `apply` false nothing is written. `batch_size` runs are set per transaction.
pub async fn backfill(svc: &LedgerService, db: &LedgerDb, rows: &[Row], apply: bool, batch_size: usize) -> LedgerResult<Summary> {
    let mut sum = Summary { applied: apply, rows: rows.len(), ..Default::default() };
    let mut seen = HashSet::new();
    let mut ready: Vec<(String, CodeRef)> = Vec::new();
    for row in rows {
        if row.status != "clean" {
            let why = if row.reason.is_empty() { row.status.clone() } else if row.status == "unmapped" { row.reason.clone() } else { format!("{}: {}", row.status, row.reason) };
            *sum.unmapped.entry(why).or_default() += 1;
            continue;
        }
        if row.run_id.is_empty() {
            sum.failed_check.push(("(empty run_id)".into(), "a clean row names no run".into()));
            continue;
        }
        if !seen.insert(row.run_id.clone()) {
            sum.failed_check.push((row.run_id.clone(), "the run appears in more than one clean row".into()));
            continue;
        }
        let Some(prov) = db.run_provenance(&row.run_id)? else {
            sum.missing_runs.push(row.run_id.clone());
            continue;
        };
        if prov.code_repo.as_deref().is_some_and(|r| !r.trim().is_empty()) {
            sum.skipped_existing.push(row.run_id.clone());
            continue;
        }
        let code = CodeRef { repo: row.repo.clone(), commit: row.commit.clone(), path: Some(row.path.clone()), host: None };
        match svc.check_run_code(&code, None, None).await {
            Ok(None) => ready.push((row.run_id.clone(), code.qualified())),
            Ok(Some(refusal)) => sum.failed_check.push((row.run_id.clone(), refusal_text(&refusal))),
            Err(e) => sum.failed_check.push((row.run_id.clone(), format!("check error: {}", LedgerErrorText(&e)))),
        }
    }
    sum.to_set = ready.iter().map(|(id, _)| id.clone()).collect();
    if apply {
        for chunk in ready.chunks(batch_size.max(1)) {
            sum.set += db.set_missing_run_code(chunk)?;
        }
    }
    Ok(sum)
}

struct LedgerErrorText<'a>(&'a LedgerError);

impl std::fmt::Display for LedgerErrorText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            LedgerError::NotFound(m)
            | LedgerError::BadRequest(m)
            | LedgerError::Unprocessable(m)
            | LedgerError::Conflict(m)
            | LedgerError::Internal(m) => f.write_str(m),
        }
    }
}

const USAGE: &str = "usage: emcp-ledger-v2 backfill-run-code [--config <yaml>] --csv <file> [--apply] [--batch-size N]
  Sets the code of existing runs from a mapping CSV (run_id,repo,commit,path,status,reason). A dry run unless --apply.
  The ledger is the one the configuration names (app.db_file, or storage.backend postgres with EMCP_LEDGER__STORAGE__URL).";

struct Args {
    config: Option<PathBuf>,
    csv: PathBuf,
    apply: bool,
    batch_size: usize,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let (mut config, mut csv, mut apply, mut batch_size) = (None, None, false, 100usize);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--config" => config = Some(PathBuf::from(value("--config")?)),
            "--csv" => csv = Some(PathBuf::from(value("--csv")?)),
            "--apply" => apply = true,
            "--batch-size" => batch_size = value("--batch-size")?.parse().map_err(|_| "--batch-size takes a positive number".to_string())?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(Args { config, csv: csv.ok_or("--csv is required")?, apply, batch_size: batch_size.max(1) })
}

/// Opens the ledger the configuration names, as it is (`LedgerDb::open_existing`).
fn open_ledger(cfg: &emcp::EffectiveConfig, app: &crate::v2::LedgerConfig, env: &BTreeMap<String, String>) -> Result<(LedgerDb, String), String> {
    let storage = &cfg.framework.storage;
    let timeout = Duration::from_millis(if storage.busy_timeout == 0 { 5000 } else { storage.busy_timeout });
    let backend = serde_json::to_value(storage.backend).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    let (db, label) = if backend == "postgres" {
        let url = env
            .get("EMCP_LEDGER__STORAGE__URL")
            .filter(|u| !u.trim().is_empty())
            .ok_or("storage.backend is postgres: set EMCP_LEDGER__STORAGE__URL (storage.url comes from the environment)")?;
        let db = emcp::db::Db::open_postgres(url, "ledger", storage.readers.max(1) as usize, timeout).map_err(|e| format!("open the PostgreSQL ledger: {e}"))?;
        (db, format!("PostgreSQL ({})", crate::parity::Ledger::Postgres(url.clone()).label()))
    } else {
        let path = cfg.data_dir.join(&app.db_file);
        if !path.is_file() {
            return Err(format!("no ledger at {} (app.db_file under the data directory)", path.display()));
        }
        (emcp::db::Db::open_sqlite(&path, timeout).map_err(|e| format!("open {}: {e}", path.display()))?, format!("SQLite {}", path.display()))
    };
    Ok((LedgerDb::open_existing(db).map_err(|e| LedgerErrorText(&e).to_string())?, label))
}

/// The code check a server on this configuration makes, each host behind a cache and GitHub waiting out rate limits.
fn code_checker(db: Arc<LedgerDb>, app: &crate::v2::LedgerConfig) -> Result<LedgerService, String> {
    let github = crate::github::GitHub::new(&app.github_api, app.github_token.clone())
        .map_err(|e| LedgerErrorText(&e).to_string())?
        .wait_on_rate_limit(Duration::from_secs(3700));
    let cached = |h: Arc<dyn CodeHost>| -> Arc<dyn CodeHost> { Arc::new(CachedCodeHost::new(h)) };
    let mut svc = LedgerService::new(db, Arc::new(crate::scorers::ScorerEngine::new(&app.scorers_dir))).with_code_host(cached(Arc::new(github)));
    for h in &app.code_hosts {
        if let Some(named) = h.build().map_err(|e| format!("app.code_hosts: {}", e.message))? {
            svc = svc.with_named_code_host(NamedCodeHost { host: cached(named.host.clone()), ..named });
        }
    }
    Ok(svc.with_run_code_hosts(app.run_code_hosts.clone()))
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("backfill-run-code: {msg}");
    ExitCode::from(2)
}

/// `emcp-ledger-v2 backfill-run-code ...` (the arguments after the subcommand).
pub fn cli(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let a = match parse_args(args) {
        Ok(a) => a,
        Err(e) => return fail(format!("{e}\n{USAGE}")),
    };
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let src = emcp::ConfigSource { explicit_file: a.config.clone(), env: env.clone(), cwd: std::env::current_dir().unwrap_or_default(), base_yaml: None };
    let cfg = match emcp::resolve_config(&crate::v2::build_app(), &src) {
        Ok(c) => c,
        Err(errs) => return fail(format!("configuration: {}", errs.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("; "))),
    };
    let app: crate::v2::LedgerConfig = match serde_json::from_value(cfg.app_raw.clone()) {
        Ok(c) => c,
        Err(e) => return fail(format!("app configuration: {e}")),
    };
    let rows = match std::fs::read_to_string(&a.csv).map_err(|e| format!("read {}: {e}", a.csv.display())).and_then(|t| parse_csv(&t)) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    run(&cfg, &app, &env, &rows, &a)
}

fn run(cfg: &emcp::EffectiveConfig, app: &crate::v2::LedgerConfig, env: &BTreeMap<String, String>, rows: &[Row], a: &Args) -> ExitCode {
    let (db, label) = match open_ledger(cfg, app, env) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let db = Arc::new(db);
    let svc = match code_checker(db.clone(), app) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    eprintln!("backfill-run-code: ledger {label}, {} rows from {}", rows.len(), display(&a.csv));
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => return fail(format!("runtime: {e}")),
    };
    match rt.block_on(backfill(&svc, &db, rows, a.apply, a.batch_size)) {
        Ok(sum) => {
            print!("{}", sum.render());
            if sum.ok() { ExitCode::SUCCESS } else { ExitCode::from(1) }
        }
        Err(e) => fail(LedgerErrorText(&e)),
    }
}

fn display(p: &Path) -> String {
    p.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_reads_quoted_fields_and_any_column_order() {
        let rows = parse_csv("status,run_id,repo,commit,path,reason,note\r\nclean,r1,o/n,abc,theories/TH-1,,\nunmapped,r2,,,,\"no commit, recorded\",\"say \"\"hi\"\"\"\n\n").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], Row { run_id: "r1".into(), repo: "o/n".into(), commit: "abc".into(), path: "theories/TH-1".into(), status: "clean".into(), reason: "".into() });
        assert_eq!(rows[1].reason, "no commit, recorded");
        assert!(parse_csv("run_id,repo\n").unwrap_err().contains("no commit column"));
    }

    #[test]
    fn args() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = parse_args(&s(&["--config", "c.yaml", "--csv", "m.csv", "--apply", "--batch-size", "7"])).unwrap();
        assert_eq!((a.config.unwrap(), a.csv, a.apply, a.batch_size), (PathBuf::from("c.yaml"), PathBuf::from("m.csv"), true, 7));
        assert!(!parse_args(&s(&["--csv", "m.csv"])).unwrap().apply);
        assert!(parse_args(&s(&["--apply"])).is_err());
        assert!(parse_args(&s(&["--csv", "m.csv", "--bogus"])).is_err());
    }
}
