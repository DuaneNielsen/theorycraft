//! Whether an agent listens for the owner of a benchmark build: two copies of the server on one database, as the live
//! service runs. An open event stream that names the benchmark is the sign of it, and what one copy hears the other tells.
//!
//! emcp-testkit needs one process per test, so run this file with nextest: `cargo nextest run --test v2_waiters`, and with
//! `--profile pg` on PostgreSQL.
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use emcp::db::Db;
use emcp_ledger::builds::Build;
use emcp_ledger::clock;
use emcp_ledger::models::{BenchmarkRecord, ScorerRecord};
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use emcp_testkit::{CallMeta, SseClient, TestConfig, TestDb, TestServer};
use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;

const B: &str = "promql-fix";
const PASTE: &str = "Connect to Theorycraft and look after my work there. You may commit and push to my benchmarks' own repositories.";

/// One database, and as many copies of the server on it as a test starts.
struct Live(Arc<TestDb>);

impl Live {
    fn new() -> Self {
        backend::select_testkit_backend();
        Live(Arc::new(TestDb::new("waiters")))
    }

    fn file(&self) -> std::path::PathBuf {
        self.0.root().join("ledger.sqlite")
    }

    async fn copy(&self) -> TestServer {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let yaml = format!(
            "server: {{mcp: {{session_mode: stateless}}}}\napp: {{db_file: \"{}\", scorers_dir: \"{}\", ui_dir: \"{}\"}}\n",
            self.file().display(),
            root.join("scorers").display(),
            root.join("ui").display()
        );
        TestServer::start_with_db(emcp_ledger::v2::build_app(), self.0.clone(), TestConfig::default().yaml(&yaml)).await
    }

    /// The ledger's own tables.
    fn sql(&self) -> Db {
        let wait = Duration::from_secs(5);
        match self.0.postgres_url() {
            Some(url) => Db::open_postgres(url, "ledger", 1, wait).unwrap(),
            None => Db::open_sqlite(&self.file(), wait).unwrap(),
        }
    }

    fn heard_at(&self) -> Option<String> {
        self.sql().query("SELECT heard_at FROM build_waiters", &[]).unwrap()[0].get(0).unwrap()
    }

    /// Closes a stream, and waits until its server has written down that it was there until now.
    async fn hang_up(&self, stream: SseClient) {
        let long_ago = "2026-01-01T00:00:00Z";
        self.sql().execute("UPDATE build_waiters SET heard_at = ?", &[long_ago.into()]).unwrap();
        drop(stream);
        for _ in 0..250 {
            if self.heard_at().as_deref() != Some(long_ago) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the end of the stream was not written down in 5 s");
    }

    /// Lets `minutes` pass for what the build remembers of its waiter: the servers read the real clock.
    fn later(&self, minutes: i64) {
        let row = self.sql().query_optional("SELECT heard_at, owner_since FROM build_waiters WHERE benchmark_id = ?", &[B.into()]).unwrap().unwrap();
        let back = |column: &str| {
            let at: Option<String> = row.get(column).unwrap();
            at.map(|at| (at.parse::<chrono::DateTime<chrono::Utc>>().unwrap() - chrono::Duration::minutes(minutes)).format("%Y-%m-%dT%H:%M:%SZ").to_string())
        };
        self.sql()
            .execute("UPDATE build_waiters SET heard_at = ?, owner_since = ? WHERE benchmark_id = ?", &[back("heard_at").into(), back("owner_since").into(), B.into()])
            .unwrap();
    }
}

/// An agent's call.
async fn agent(s: &TestServer, tool: &str, args: Value) -> Value {
    let answer = s.mcp(None).await.call(tool, args, CallMeta::default()).await;
    let text = answer["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{tool}: {answer}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{tool}: {e}: {text}"))
}

/// What the build page shows of whose turn it is, read from this copy.
async fn now(s: &TestServer) -> Value {
    let (status, build) = s.rest().get(&format!("/api/v1/benchmarks/{B}/build?detail=full"), None).await;
    assert_eq!(status, 200, "{build}");
    build["now"].clone()
}

/// (agent_listening, paste) as the page has them; None for a field that is not there.
async fn listening(s: &TestServer) -> (Option<Value>, Option<Value>) {
    let now = now(s).await;
    (now.get("agent_listening").cloned(), now.get("paste").cloned())
}

/// A build whose write-up is an agent's to draft.
async fn start_build(s: &TestServer) {
    let bench = json!({"benchmark_id": B, "type": "spec_fidelity", "version": "v1", "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"});
    assert_eq!(s.rest().post("/api/v1/benchmarks", &bench, None).await.0, 201);
    agent(s, "create_benchmark_build", json!({"benchmark_id": B})).await;
}

/// The agent files the write-up, so the step is the owner's to read it.
async fn hand_to_owner(s: &TestServer) {
    let markdown = "# promql-fix\n\n## What it measures\n\nRepair a broken PromQL query so it returns the intended series.\n\n\
        ## Two examples\n\n### Wrong label\n\nA query sums over a label the metric does not have.\n\n### An alerting rule\n\nAn alert never fires.\n\n\
        ## How far the claim goes\n\nGenerality: task\n\n## How to read a score\n\nThe share of hidden items repaired.\n\n## Sources\n\n- README.md\n";
    let filed = agent(s, "submit_writeup", json!({"benchmark_id": B, "markdown": markdown})).await;
    assert_eq!(filed["turn"], "owner", "{filed}");
}

/// What the plugin's wait command opens.
async fn wait_on(s: &TestServer) -> SseClient {
    stream(s, &format!("?benchmark_id={B}")).await
}

async fn stream(s: &TestServer, filter: &str) -> SseClient {
    SseClient::connect(&format!("{}/api/v1/events{filter}", s.base_url), None).await
}

const LISTENING: (Option<Value>, Option<Value>) = (Some(Value::Bool(true)), None);
/// The step has just become the owner's: too early to say.
const STARTING: (Option<Value>, Option<Value>) = (Some(Value::Null), None);

fn gone() -> (Option<Value>, Option<Value>) {
    (Some(json!(false)), Some(json!(PASTE)))
}

#[tokio::test]
async fn one_copy_hears_the_waiter_and_the_other_says_so() {
    let live = Live::new();
    let (blue, green) = (live.copy().await, live.copy().await);
    start_build(&blue).await;
    let early = wait_on(&blue).await;
    assert_eq!((now(&green).await["state"].clone(), now(&green).await.get("agent_listening").cloned()), (json!("agent_working"), None), "the agent's step");
    live.hang_up(early).await;
    live.later(3);

    hand_to_owner(&blue).await;
    assert_eq!((listening(&blue).await, listening(&green).await), (STARTING, STARTING));
    let waiter = wait_on(&blue).await;
    assert_eq!((listening(&blue).await, listening(&green).await), (LISTENING, LISTENING));
    let read = agent(&green, "read_benchmark_build", json!({"benchmark_id": B, "detail": "full"})).await;
    assert_eq!((&read["now"]["state"], &read["now"]["agent_listening"]), (&json!("your_turn"), &json!(true)), "{read}");

    live.hang_up(waiter).await;
    assert_eq!(listening(&green).await, LISTENING, "it was heard a moment ago");
    live.later(3);
    assert_eq!((listening(&blue).await, listening(&green).await), (gone(), gone()));
    let read = agent(&green, "read_benchmark_build", json!({"benchmark_id": B, "detail": "full"})).await;
    assert_eq!((&read["now"]["agent_listening"], &read["now"]["paste"]), (&json!(false), &json!(PASTE)), "an agent that reads does not listen yet: {read}");

    let _again = wait_on(&green).await;
    assert_eq!((listening(&blue).await, listening(&green).await), (LISTENING, LISTENING));
}

/// The person's agent listens for everything of theirs, so it listens for this build as well, and picks up a step nobody has.
#[tokio::test]
async fn the_connected_agent_counts_on_every_build_and_every_copy() {
    let live = Live::new();
    let (blue, green) = (live.copy().await, live.copy().await);
    let bench = json!({"benchmark_id": B, "type": "spec_fidelity", "version": "v1", "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"});
    assert_eq!(blue.rest().post("/api/v1/benchmarks", &bench, None).await.0, 201);
    assert_eq!(blue.rest().post(&format!("/api/v1/benchmarks/{B}/build"), &json!({}), None).await.0, 201);
    let first = now(&green).await;
    assert_eq!((&first["state"], &first["paste"], first.get("agent_listening")), (&json!("no_agent"), &json!(PASTE), None), "{first}");
    let mine = SseClient::connect(&format!("{}/api/v1/me/events", blue.base_url), None).await;
    let first = now(&green).await;
    assert_eq!((&first["state"], first.get("paste"), &first["agent_listening"]), (&json!("no_agent"), None, &json!(true)), "{first}");
    hand_to_owner(&blue).await;
    live.sql().execute("UPDATE build_waiters SET owner_since = '2026-01-01T00:00:00Z'", &[]).unwrap();
    assert_eq!((listening(&blue).await, listening(&green).await), (LISTENING, LISTENING));
    drop(mine);
    tokio::time::sleep(Duration::from_secs(1)).await;
    live.sql().execute("UPDATE agent_listeners SET heard_at = '2026-01-01T00:00:00Z'", &[]).unwrap();
    assert_eq!((listening(&blue).await, listening(&green).await), (gone(), gone()));
}

#[tokio::test]
async fn a_restart_of_the_copy_that_holds_the_waiter_does_not_show() {
    let live = Live::new();
    let (blue, green) = (live.copy().await, live.copy().await);
    start_build(&blue).await;
    hand_to_owner(&blue).await;
    live.sql().execute("UPDATE benchmark_builds SET updated_at = '2026-01-01T00:00:00Z'", &[]).unwrap();
    let waiter = wait_on(&blue).await;
    // the step has long been the owner's, and the waiter was last written down a minute and a half ago
    live.sql().execute("UPDATE build_waiters SET owner_since = '2026-01-01T00:00:00Z'", &[]).unwrap();
    let ago = (chrono::Utc::now() - chrono::Duration::seconds(90)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    live.sql().execute("UPDATE build_waiters SET heard_at = ?", &[ago.into()]).unwrap();

    blue.stop().await;
    drop(waiter);
    assert_eq!(listening(&green).await, LISTENING, "while the copy is away");
    let blue = live.copy().await;
    assert_eq!((listening(&blue).await, listening(&green).await), (LISTENING, LISTENING), "between the restart and the reconnect");
    let _again = wait_on(&blue).await;
    assert_eq!((listening(&blue).await, listening(&green).await), (LISTENING, LISTENING));
}

#[tokio::test]
async fn a_stream_that_would_not_bring_the_owners_answer_is_no_waiter() {
    let live = Live::new();
    let s = live.copy().await;
    start_build(&s).await;
    hand_to_owner(&s).await;
    assert_eq!(listening(&s).await, STARTING);
    live.later(3);
    let mut open = Vec::new();
    for filter in ["", "?event=build.owner_acted", "?benchmark_id=other", "?question_id=promql-fix", "?benchmark_id=promql-fix&event=run.*"] {
        open.push(stream(&s, filter).await);
        assert_eq!(listening(&s).await, gone(), "{filter}");
    }
    for filter in ["?benchmark_id=other,promql-fix&event=run.completed,build.*", "?benchmark_id=promql-fix&event=build.owner_acted&limit=1"] {
        open.push(stream(&s, filter).await);
        assert_eq!(listening(&s).await, LISTENING, "{filter}");
        live.later(3);
    }
}

/// The same on a clock the test holds: two copies of the service on one ledger, to the second.
#[test]
fn two_minutes_without_a_sign_is_gone_and_a_new_turn_has_two_minutes() {
    let clock = clock::fixed(Utc.with_ymd_and_hms(2026, 12, 28, 10, 0, 0).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let copy = || {
        let scorers = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers");
        LedgerService::new(Arc::new(backend::ledger(&dir.path().join("ledger.sqlite"))), Arc::new(ScorerEngine::new(scorers)))
    };
    let (blue, green) = (copy(), copy());
    let at = clock::now_rfc3339_millis();
    let bench = BenchmarkRecord {
        benchmark_id: B.into(), bench_type: "spec_fidelity".into(), current_version: "v1".into(), status: "active".into(),
        status_reason: String::new(), description: String::new(), official_scorer: "overall_pass_rate".into(),
        prior_flawed_version: None, created_at: at.clone(), updated_at: at, measurement_class: None,
    };
    let scorer = ScorerRecord {
        benchmark_id: B.into(), scorer_id: "overall_pass_rate".into(), direction: "higher".into(), unit: String::new(),
        description: String::new(), plugin_path: None, floor_kind: "none".into(), floor: None, ceiling: None,
    };
    blue.db.upsert_benchmark(&bench, &scorer).unwrap();
    assert!(blue.db.create_build(B, &Build { standard: "mvb-v1".into(), ..Build::default() }).unwrap());
    // a change of the build on one copy, and what the other then says
    let draft = |there: bool| {
        blue.db
            .update_build(B, |b| {
                if there { b.evidence.insert("CONSTRUCT".into(), json!({"benchmark_rev": "v1", "revision": 1})); } else { b.evidence.clear(); }
                Ok(())
            })
            .unwrap();
        blue.note_turn(&blue.build_state(blue.build_bench(B, None).unwrap()).unwrap().unwrap()).unwrap();
    };
    let said = || green.listening(&green.build_state(green.build_bench(B, None).unwrap()).unwrap().unwrap(), true).unwrap();
    let heard = |apart: i64| blue.db.waiter_heard(B, clock::now(), chrono::Duration::seconds(apart)).unwrap();
    let (yes, soon, no) = (Some(json!({"agent_listening": true})), Some(json!({"agent_listening": null})), Some(json!({"agent_listening": false, "paste": PASTE})));

    assert_eq!(said(), None, "the agent's step");
    draft(true);
    clock.advance_secs(120);
    assert_eq!(said(), soon);
    clock.advance_secs(1);
    assert_eq!(said(), no);
    draft(true);
    assert_eq!(said(), no, "a change on a step that was the owner's already is no new turn");

    heard(0);
    assert_eq!(said(), yes);
    clock.advance_secs(10);
    heard(15); // too soon to write again
    clock.advance_secs(110);
    assert_eq!(said(), yes);
    clock.advance_secs(1);
    assert_eq!(said(), no, "two minutes after the sign that was written down");
    heard(15);
    assert_eq!(said(), yes);

    clock.advance_secs(300);
    draft(false);
    assert_eq!(said(), None);
    draft(true);
    assert_eq!(said(), soon, "a new turn");
    blue.db.waiter_heard("no-such-build", clock::now(), chrono::Duration::zero()).unwrap();
}

/// An older copy keeps running beside the new one: its shorter list of steps still opens the ledger the new one made.
#[test]
fn a_ledger_with_waiters_still_opens_for_an_older_copy() {
    use emcp_ledger::db::MIGRATIONS;
    let dir = tempfile::tempdir().unwrap();
    let before = MIGRATIONS.iter().position(|m| m.identity().1 == "build_waiters").unwrap();
    let db = backend::empty_database(&dir.path().join("ledger.sqlite"));
    db.migrate(&MIGRATIONS[..before]).unwrap();
    db.migrate(&MIGRATIONS).unwrap();
    db.migrate(&MIGRATIONS[..before]).unwrap();
    assert!(db.query("SELECT benchmark_id, heard_at, owner_since FROM build_waiters", &[]).unwrap().is_empty());
}

/// An open stream is written down again while it lasts, and its waiter is never the agent at work.
#[tokio::test]
async fn an_open_stream_keeps_being_heard_and_is_no_sign_of_work() {
    let live = Live::new();
    let s = live.copy().await;
    start_build(&s).await;
    hand_to_owner(&s).await;
    let agent = || live.sql().query("SELECT agent_json, updated_at FROM benchmark_builds", &[]).unwrap()[0].get::<String>(0).unwrap();
    let before = agent();
    assert_eq!(listening(&s).await, STARTING);
    let _waiter = wait_on(&s).await;
    live.later(3);
    assert_eq!(listening(&s).await, gone(), "nothing was written down for three minutes");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    for _ in 0..100 {
        if listening(&s).await == LISTENING {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(listening(&s).await, LISTENING);
    assert_eq!(agent(), before, "last_seen is the agent's last call, whoever listens");
}
