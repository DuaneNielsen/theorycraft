//! Read-back parity between two ledgers: `emcp-ledger-v2 parity-check --a <ledger> --b <ledger>`.
//!
//! The check for the SQLite -> PostgreSQL move (docs/postgres.md, "Moving a ledger to PostgreSQL"): after the
//! framework's `db copy` has copied the rows and verified them by count and checksum, this starts this binary
//! once on each ledger and compares what the ledger *serves*, as canonical JSON, over REST:
//!
//! - list_benchmarks, list_theories, list_questions, top_theories;
//! - question_leaderboard for every question and each of its linked benchmarks (the union of both sides' lists).
//!
//! A ledger is a SQLite file or a `postgresql://` URL (the `ledger` app schema, what `StartContext::open_db("ledger")`
//! opens). A SQLite file is never served in place: it is copied with `VACUUM INTO` through a read-only connection and
//! the copy is served (a server applies migrations at start). A PostgreSQL ledger is served as is: a colour starting on it
//! does the same. Exit 0 when every read matches, 1 with a readable diff when one does not, 2 on a usage or start error.
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value as Json;

/// The most differences listed per read.
const MAX_DIFFS: usize = 20;

/// One side of the comparison.
#[derive(Debug, Clone, PartialEq)]
pub enum Ledger {
    Sqlite(PathBuf),
    Postgres(String),
}

impl Ledger {
    pub fn parse(s: &str) -> Ledger {
        if s.starts_with("postgres://") || s.starts_with("postgresql://") {
            Ledger::Postgres(s.to_string())
        } else {
            Ledger::Sqlite(PathBuf::from(s.strip_prefix("sqlite:").unwrap_or(s)))
        }
    }

    /// For output: the file, or the URL with its password masked.
    pub fn label(&self) -> String {
        match self {
            Ledger::Sqlite(p) => p.display().to_string(),
            Ledger::Postgres(u) => redact(u),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub a: Ledger,
    pub b: Ledger,
    pub legacy_owner: Option<String>,
    pub scorers_dir: PathBuf,
    pub ui_dir: PathBuf,
    pub work_dir: Option<PathBuf>,
    pub report: Option<PathBuf>,
}

/// One read compared.
#[derive(Debug, Clone, Serialize)]
pub struct ReadCheck {
    pub read: String,
    pub path: String,
    pub matches: bool,
    /// Where the two answers differ (JSON pointers), at most `MAX_DIFFS`.
    pub differences: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub a: String,
    pub b: String,
    pub reads: Vec<ReadCheck>,
    pub ok: bool,
    /// Kept when a read differed: the canonical JSON of each answer, a.json / b.json per read.
    pub work_dir: String,
}

fn err<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// The URL with its password masked.
pub fn redact(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) if u.password().is_some() => {
            let _ = u.set_password(Some("***"));
            u.to_string()
        }
        Ok(u) => u.to_string(),
        Err(_) => "<unparseable url>".into(),
    }
}

/// Copies a SQLite ledger through a read-only connection (its file, journal mode and -wal untouched).
fn snapshot(from: &Path, to: &Path) -> Result<(), String> {
    use rusqlite::{Connection, OpenFlags};
    if !from.is_file() {
        return Err(format!("no such SQLite ledger file: {}", from.display()));
    }
    let conn = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(err("open read-only"))?;
    let target = to.to_str().ok_or("the working directory path is not UTF-8")?;
    conn.execute("VACUUM INTO ?1", [target]).map_err(err("copy (VACUUM INTO)"))?;
    Ok(())
}

// ---------------------------------------------------------------- canonical JSON and diffs

/// JSON with every object's keys sorted, pretty-printed: the form compared and written out.
pub fn canonical(v: &Json) -> String {
    fn sort(v: &Json) -> Json {
        match v {
            Json::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                Json::Object(keys.into_iter().map(|k| (k.clone(), sort(&m[k]))).collect())
            }
            Json::Array(a) => Json::Array(a.iter().map(sort).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string_pretty(&sort(v)).unwrap_or_default()
}

/// Where two JSON values differ, as "pointer: a vs b" lines (at most `max`).
pub fn differences(a: &Json, b: &Json, max: usize) -> Vec<String> {
    fn walk(a: &Json, b: &Json, path: &str, out: &mut Vec<String>, max: usize) {
        if out.len() >= max {
            return;
        }
        match (a, b) {
            (Json::Object(x), Json::Object(y)) => {
                let keys: BTreeSet<&String> = x.keys().chain(y.keys()).collect();
                for k in keys {
                    let p = format!("{path}/{}", k.replace('~', "~0").replace('/', "~1"));
                    match (x.get(k), y.get(k)) {
                        (Some(v), Some(w)) => walk(v, w, &p, out, max),
                        (v, w) => out.push(format!("{p}: {} vs {}", short(v), short(w))),
                    }
                    if out.len() >= max {
                        return;
                    }
                }
            }
            (Json::Array(x), Json::Array(y)) => {
                if x.len() != y.len() {
                    out.push(format!("{}: {} items vs {} items", or_root(path), x.len(), y.len()));
                }
                for (i, (v, w)) in x.iter().zip(y).enumerate() {
                    walk(v, w, &format!("{path}/{i}"), out, max);
                    if out.len() >= max {
                        return;
                    }
                }
            }
            _ if a == b => {}
            _ => out.push(format!("{}: {} vs {}", or_root(path), short(Some(a)), short(Some(b)))),
        }
    }
    let mut out = Vec::new();
    walk(a, b, "", &mut out, max);
    out
}

fn or_root(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

fn short(v: Option<&Json>) -> String {
    let s = v.map(|v| v.to_string()).unwrap_or_else(|| "(absent)".into());
    match s.char_indices().nth(100) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s,
    }
}

/// (question_id, benchmark_id) for every question and each of its linked benchmarks, sorted.
pub fn leaderboards(questions: &Json) -> Vec<(String, String)> {
    let mut pairs = BTreeSet::new();
    if let Some(list) = questions.get("questions").and_then(Json::as_array) {
        for q in list {
            let Some(id) = q.get("question_id").and_then(Json::as_str) else { continue };
            for b in q.get("benchmark_ids").and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_str) {
                pairs.insert((id.to_string(), b.to_string()));
            }
        }
    }
    pairs.into_iter().collect()
}

// ---------------------------------------------------------------- servers

/// A child `emcp-ledger-v2` serving one ledger on a loopback port; killed on drop.
struct Server {
    child: Child,
    base: String,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_server(exe: &Path, dir: &Path, env: &[(&str, String)]) -> Result<Server, String> {
    std::fs::create_dir_all(dir).map_err(err("create the server directory"))?;
    let log = dir.join("server.log");
    let file = std::fs::File::create(&log).map_err(err("create the server log"))?;
    let file2 = file.try_clone().map_err(err("create the server log"))?;
    let mut cmd = Command::new(exe);
    cmd.current_dir(dir).stdin(Stdio::null()).stdout(file).stderr(file2);
    for (k, _) in std::env::vars() {
        if k.starts_with("EMCP_LEDGER__") {
            cmd.env_remove(k);
        }
    }
    // The server picks the port and logs it when ready: a port found free here could be taken before the server binds it.
    cmd.env("EMCP_LEDGER__SERVER__REST__BIND", "127.0.0.1:0").env_remove("RUST_LOG");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().map_err(err("start a server"))?;
    Ok(Server { child, base: String::new(), log })
}

/// The address in the server's "ready" log line, once it has written one.
fn ready_address(log: &str) -> Option<String> {
    let line = log.lines().filter_map(|l| serde_json::from_str::<Json>(l).ok()).find(|l| l["fields"]["event"] == "ready")?;
    Some(format!("http://{}", line["fields"]["addr"].as_str()?))
}

async fn wait_ready(client: &reqwest::Client, s: &mut Server, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = s.child.try_wait() {
            let log = std::fs::read_to_string(&s.log).unwrap_or_default();
            let lines: Vec<&str> = log.lines().collect();
            return Err(format!("a server exited ({status}) before it was ready:
{}", lines[lines.len().saturating_sub(20)..].join("
")));
        }
        if s.base.is_empty() {
            s.base = ready_address(&std::fs::read_to_string(&s.log).unwrap_or_default()).unwrap_or_default();
        }
        if !s.base.is_empty() {
            if let Ok(r) = client.get(format!("{}/api/v1/health", s.base)).send().await {
                if r.status().is_success() {
                    return Ok(());
                }
            }
        }
        if Instant::now() > deadline {
            return Err(format!("a server was not ready in {timeout:?} (log: {})", s.log.display()));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn url(base: &str, segs: &[&str], query: &[(&str, &str)]) -> Result<reqwest::Url, String> {
    let mut u = reqwest::Url::parse(base).map_err(err("server URL"))?;
    u.path_segments_mut().map_err(|_| "server URL".to_string())?.extend(segs);
    if !query.is_empty() {
        u.query_pairs_mut().extend_pairs(query);
    }
    Ok(u)
}

async fn get_json(client: &reqwest::Client, u: &reqwest::Url) -> Result<(u16, Json), String> {
    let r = client.get(u.clone()).send().await.map_err(err(&format!("GET {u}")))?;
    let status = r.status().as_u16();
    let text = r.text().await.map_err(err(&format!("GET {u}")))?;
    let body = serde_json::from_str(&text).unwrap_or(Json::String(text));
    Ok((status, body))
}

fn server_env(o: &Options, ledger: &Ledger, dir: &Path, side: &str) -> Result<Vec<(&'static str, String)>, String> {
    let abs = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).display().to_string();
    let mut env = vec![("EMCP_LEDGER__APP__SCORERS_DIR", abs(&o.scorers_dir)), ("EMCP_LEDGER__APP__UI_DIR", abs(&o.ui_dir))];
    if let Some(owner) = &o.legacy_owner {
        env.push(("EMCP_LEDGER__APP__LEGACY_OWNER", owner.clone()));
    }
    match ledger {
        Ledger::Sqlite(file) => {
            let copy = dir.join(format!("{side}.sqlite"));
            snapshot(file, &copy).map_err(|e| format!("--{side}: {e}"))?;
            env.push(("EMCP_LEDGER__STORAGE__BACKEND", "sqlite".into()));
            env.push(("EMCP_LEDGER__APP__DB_FILE", abs(&copy)));
        }
        Ledger::Postgres(u) => {
            env.push(("EMCP_LEDGER__STORAGE__BACKEND", "postgres".into()));
            env.push(("EMCP_LEDGER__STORAGE__URL", u.clone()));
        }
    }
    Ok(env)
}

fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

async fn compare(o: &Options, dir: &Path) -> Result<Vec<ReadCheck>, String> {
    let exe = std::env::current_exe().map_err(err("find this binary"))?;
    let env_a = server_env(o, &o.a, dir, "a")?;
    let env_b = server_env(o, &o.b, dir, "b")?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(600)).build().map_err(err("HTTP client"))?;
    let mut a = spawn_server(&exe, &dir.join("server-a"), &env_a)?;
    let mut b = spawn_server(&exe, &dir.join("server-b"), &env_b)?;
    wait_ready(&client, &mut a, Duration::from_secs(300)).await?;
    wait_ready(&client, &mut b, Duration::from_secs(300)).await?;

    let (_, qa) = get_json(&client, &url(&a.base, &["api", "v1", "questions"], &[])?).await?;
    let (_, qb) = get_json(&client, &url(&b.base, &["api", "v1", "questions"], &[])?).await?;
    let pairs: BTreeSet<(String, String)> = leaderboards(&qa).into_iter().chain(leaderboards(&qb)).collect();

    let mut reads: Vec<(String, Vec<String>, Vec<(String, String)>)> = vec![
        ("list_benchmarks".into(), vec!["benchmarks".into()], vec![]),
        ("list_theories".into(), vec!["theories".into()], vec![]),
        ("list_questions".into(), vec!["questions".into()], vec![]),
        ("top_theories".into(), vec!["leaderboard".into(), "top".into()], vec![]),
    ];
    for (q, bm) in pairs {
        reads.push((
            format!("question_leaderboard {q} {bm}"),
            vec!["questions".into(), q.clone(), "leaderboard".into()],
            vec![("benchmark_id".into(), bm.clone())],
        ));
    }
    let out_dir = dir.join("reads");
    std::fs::create_dir_all(&out_dir).map_err(err("create the reads directory"))?;
    let mut out = Vec::new();
    for (name, segs, query) in reads {
        let segs: Vec<&str> = ["api", "v1"].into_iter().chain(segs.iter().map(String::as_str)).collect();
        let query: Vec<(&str, &str)> = query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let ua = url(&a.base, &segs, &query)?;
        let (sa, ja) = get_json(&client, &ua).await?;
        let (sb, jb) = get_json(&client, &url(&b.base, &segs, &query)?).await?;
        let _ = std::fs::write(out_dir.join(format!("{}.a.json", slug(&name))), canonical(&ja));
        let _ = std::fs::write(out_dir.join(format!("{}.b.json", slug(&name))), canonical(&jb));
        let mut diffs = Vec::new();
        if sa != sb {
            diffs.push(format!("HTTP status: {sa} vs {sb}"));
        } else if sa != 200 {
            diffs.push(format!("HTTP status {sa} on both: {}", short(Some(&ja))));
        }
        diffs.extend(differences(&ja, &jb, MAX_DIFFS));
        diffs.truncate(MAX_DIFFS);
        let path = format!("{}{}", ua.path(), ua.query().map(|q| format!("?{q}")).unwrap_or_default());
        out.push(ReadCheck { read: name, path, matches: diffs.is_empty(), differences: diffs });
    }
    Ok(out)
}

/// Runs the check. The working directory (SQLite copies, server logs, the canonical JSON of every read) is removed when
/// everything matched and it was not given explicitly.
pub fn run(o: &Options) -> Result<Report, String> {
    let (dir, keep) = match &o.work_dir {
        Some(d) => (d.clone(), true),
        None => (std::env::temp_dir().join(format!("emcp-ledger-parity-{}", uuid::Uuid::new_v4().simple())), false),
    };
    std::fs::create_dir_all(&dir).map_err(err("create the working directory"))?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(err("tokio runtime"))?;
    let reads = rt.block_on(compare(o, &dir))?;
    let ok = reads.iter().all(|r| r.matches);
    if ok && !keep {
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(Report { a: o.a.label(), b: o.b.label(), reads, ok, work_dir: dir.display().to_string() })
}

/// The report as GitHub-flavoured markdown: a table of reads, then each difference.
pub fn render(r: &Report) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "a: {}
b: {}
", r.a, r.b);
    let _ = writeln!(s, "| read | match |
|---|---|");
    for c in &r.reads {
        let _ = writeln!(s, "| {} | {} |", c.read, if c.matches { "yes" } else { "NO" });
    }
    for c in r.reads.iter().filter(|c| !c.matches) {
        let _ = writeln!(s, "
{} ({}) differs:", c.read, c.path);
        for d in &c.differences {
            let _ = writeln!(s, "- {d}");
        }
    }
    let matched = r.reads.iter().filter(|c| c.matches).count();
    if r.ok {
        let _ = writeln!(s, "
OK: {matched}/{} reads match", r.reads.len());
    } else {
        let _ = writeln!(s, "
MISMATCH: {matched}/{} reads match; canonical JSON of each answer under {}/reads", r.reads.len(), r.work_dir);
    }
    s
}

const USAGE: &str = "usage: emcp-ledger-v2 parity-check --a <ledger> --b <ledger> [--legacy-owner <subject>]
       [--scorers-dir <dir>] [--ui-dir <dir>] [--work-dir <dir>] [--report <file.json>]
A ledger is a SQLite file (served from a read-only copy) or a postgresql:// URL (served as is). Prefer the env vars
PARITY_A / PARITY_B for a URL with a password: the command line shows in ps.";

pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut a = std::env::var("PARITY_A").ok();
    let mut b = std::env::var("PARITY_B").ok();
    let mut o = Options {
        a: Ledger::Sqlite(PathBuf::new()),
        b: Ledger::Sqlite(PathBuf::new()),
        legacy_owner: None,
        scorers_dir: PathBuf::from("./scorers"),
        ui_dir: PathBuf::from("./ui"),
        work_dir: None,
        report: None,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut val = || it.next().cloned().ok_or_else(|| format!("{arg} needs a value
{USAGE}"));
        match arg.as_str() {
            "--a" => a = Some(val()?),
            "--b" => b = Some(val()?),
            "--legacy-owner" => o.legacy_owner = Some(val()?),
            "--scorers-dir" => o.scorers_dir = PathBuf::from(val()?),
            "--ui-dir" => o.ui_dir = PathBuf::from(val()?),
            "--work-dir" => o.work_dir = Some(PathBuf::from(val()?)),
            "--report" => o.report = Some(PathBuf::from(val()?)),
            "--help" | "-h" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument {other}
{USAGE}")),
        }
    }
    o.a = Ledger::parse(&a.filter(|s| !s.is_empty()).ok_or_else(|| format!("--a is required
{USAGE}"))?);
    o.b = Ledger::parse(&b.filter(|s| !s.is_empty()).ok_or_else(|| format!("--b is required
{USAGE}"))?);
    Ok(o)
}

/// `emcp-ledger-v2 parity-check ...`: 0 every read matches, 1 a read differs, 2 usage or start error.
pub fn cli(args: &[String]) -> ExitCode {
    let o = match parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match run(&o) {
        Ok(report) => {
            print!("{}", render(&report));
            if let Some(path) = &o.report {
                if let Err(e) = std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap_or_default()) {
                    eprintln!("writing the report to {}: {e}", path.display());
                    return ExitCode::from(2);
                }
            }
            if report.ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
        }
        Err(e) => {
            eprintln!("parity-check: {e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_json_sorts_keys() {
        assert_eq!(canonical(&json!({"b": 1, "a": {"d": 2, "c": 3}})), canonical(&json!({"a": {"c": 3, "d": 2}, "b": 1})));
    }

    #[test]
    fn differences_are_listed_by_pointer() {
        let a = json!({"x": [1, {"y": 2.5}], "k": "v"});
        let b = json!({"x": [1, {"y": 2.0}, 3]});
        assert!(differences(&a, &a, 10).is_empty());
        assert_eq!(differences(&a, &b, 10), vec![r#"/k: "v" vs (absent)"#, "/x: 2 items vs 3 items", "/x/1/y: 2.5 vs 2.0"]);
        assert_eq!(differences(&a, &b, 1).len(), 1);
    }

    #[test]
    fn every_question_benchmark_pair_gets_a_leaderboard() {
        let q = json!({"questions": [
            {"question_id": "Q2", "benchmark_ids": ["b2", "b1"]},
            {"question_id": "Q1", "benchmark_ids": []},
            {"question_id": "Q0", "benchmark_ids": ["b1"]}]});
        assert_eq!(leaderboards(&q), vec![("Q0".into(), "b1".into()), ("Q2".into(), "b1".into()), ("Q2".into(), "b2".into())]);
    }

    #[test]
    fn a_ledger_is_a_file_or_a_postgresql_url() {
        assert_eq!(Ledger::parse("x/ledger.sqlite"), Ledger::Sqlite("x/ledger.sqlite".into()));
        assert_eq!(Ledger::parse("sqlite:x.db"), Ledger::Sqlite("x.db".into()));
        assert_eq!(Ledger::parse("postgresql://u:p@h/db"), Ledger::Postgres("postgresql://u:p@h/db".into()));
        assert_eq!(Ledger::parse("postgresql://u:secret@h:5432/db").label(), "postgresql://u:***@h:5432/db");
    }
}
