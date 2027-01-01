//! The state adapter between the rehearsal sim and the server (tests only).
//!
//! "rehearsal spec" turns emcp-results.sim.js into a spec folder: a fixture per world (the sim's state as JSON) and unit
//! cases per tool whose "setup" and "changes" are JSON Patches against that state. This module moves facts between the
//! two shapes:
//!
//! - [`load`] builds a ledger on a fresh in-memory database that holds what a fixture says: identities, benchmarks
//!   (owner, versions, status, class, control type, scorers, official scorer, code), questions (owner, links, baseline,
//!   scoring), theories, runs with their outcomes, code and certification, and theory logs.
//! - [`snapshot`] reads a ledger back into the sim's state shape, so a case's "changes" can be compared.
//! - [`diff`] lists where two states differ, after [`keyed_for_comparison`].
//!
//! The seed goes through the service's own calls, signed in as the owner or submitter the fixture names, so the server
//! checks it as it would check a real caller (ownership, class fit, the code check against the fixture's "github" map).
//! Where the server has no call that can state a fixture fact, the loader writes the database directly and says so in
//! [`SimWorld::direct_writes`]; today those are:
//!
//! 1. the owner of a benchmark that has no measurement_class (a signed-in create_benchmark requires one, so the
//!    benchmark is created with auth off and `UPDATE benchmarks SET owner` follows);
//! 2. a scorer with no unit or no code_ref (a signed-in register_scorer requires both, so it is registered with auth
//!    off; this is still the service's register_scorer, only the owner guard and code check are skipped);
//! 3. the submitter of a theory that has no question_id (submit_theory needs a question, so create_theory makes it and
//!    `LedgerDb::set_theory_submitted_by` records who);
//! 4. a theory status other than "testing" (the service moves status only with a status log over gated evidence, so
//!    `UPDATE theories SET status` states it).
//!
//! What the snapshot cannot give back (see tests/sim_world_adapter.rs for the allow-list that pins each one):
//!
//! - whole top-level parts with no adapter yet: pluginMeta (not on the server), logSeq, multiUser and now (sim
//!   bookkeeping);
//! - benchmark builds and a run's progress are in sim_builds.rs; [`snapshot`] gives their times as instants and
//!   [`SimWorld::snapshot`] in the sim's minutes;
//! - the paper dump and the experiment plan are in sim_plans.rs, written directly, with what cannot be given back;
//! - `/questions/*/keywords`, `repo_url`: the server's question record has no such fields. Its one statement is read back
//!   both as `question` and as `summary`;
//! - `/runs/*/certified_commit`: the server records who certified, when and a note, not a commit;
//! - `/runs/*/outcomes/*/global_err`, `window_err`: an outcome has no such columns, they are dropped on write;
//! - `/theoryLogs/*/log_id`: the server allocates log ids;
//! - the order of `scorers` (the server lists them by scorer_id) and of `outcomes` (by item_id);
//! - `/identities`: the sim's identity-provider directory. The server keeps no directory, only the display names
//!   of callers it has seen; the loader records each identity as such a name and the snapshot reads those back;
//! - `/certifications`: the sim's log of certify_run calls. The server keeps the certification on the run only, so
//!   the snapshot derives the log from certified runs, and [`SimWorld::snapshot`] leaves out the ones the loader made
//!   for runs the fixture already held as certified without a log entry;
//! - `/github`: not server state. It is the stub code host's map, given back by [`SimWorld::snapshot`] only.
//!
//! The loader refuses (panics on) a field it does not know in a part it covers, so a new sim field cannot be dropped
//! without a decision here.
//!
//! Included by a test crate with `#[path]`; not every crate uses every helper.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{DateTime, TimeZone, Utc};
use emcp_ledger::clock;
use emcp_ledger::db::LedgerDb;
use emcp_ledger::github::CodeHost;
use emcp_ledger::models::LedgerResult;
use emcp_ledger::scorers::{PluginAnswers, ScorerEngine};
use emcp_ledger::service::LedgerService;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

#[path = "sim_builds.rs"]
pub mod sim_builds;
#[path = "sim_plans.rs"]
pub mod sim_plans;

/// The top-level sim state keys [`SimWorld::snapshot`] gives back.
pub const COVERED: &[&str] = &["benchmarks", "builds", "certifications", "challenges", "gates", "github", "holders", "identities", "messages", "plans", "questionRepos", "questions", "runs", "stars", "theories", "theoryLogs"];

/// The top-level sim state keys this adapter neither loads nor snapshots, each with why.
pub const UNCOVERED: &[(&str, &str)] = &[
    ("pluginMeta", "the sim's stand-in for what a scorer plugin in the owner's repo declares; the code host answers with a file that says so"),
    ("logSeq", "the sim's counter for theory log ids; the server allocates its own ids"),
    ("multiUser", "the sim's mode switch; the adapter always seeds as signed-in callers and refuses a fixture without it"),
    ("seen", "what a topic's worker had seen, as the sim's own text; seeded with the holders, and the server keeps a fingerprint of its own"),
    ("left", "the topics an agent leaves as they are, each with the sim's own text of how it stood; seeded, and the server keeps a fingerprint of its own"),
    ("now", "the sim's build clock in minutes since midnight; a case sets the server clock from its own 'now' (clock::fixed)"),
];

fn fixture_files() -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spec");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
    files.sort();
    files
}

/// The starting state of every world of the spec (tests/fixtures/spec), by the number in front of its name, in order.
pub fn fixtures() -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = fixture_files()
        .into_iter()
        .map(|p| {
            let number = p.file_stem().unwrap().to_str().unwrap().split('-').next().unwrap();
            // the world before the numbered ones
            let name = if number == "start" { "0" } else { number }.to_string();
            (name, serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap())
        })
        .collect();
    out.sort_by_key(|(name, _)| name.parse::<u32>().expect("a fixture is named <world number>-<title>.json"));
    out
}

/// The benchmarks, and the questions, in the order the fixture files name them, which is the order the sim created them in.
/// A parsed fixture has lost it: a `Value` keeps an object's keys sorted.
static AS_WRITTEN: LazyLock<[Vec<String>; 2]> = LazyLock::new(|| {
    struct Keys(Vec<String>);
    impl<'de> serde::Deserialize<'de> for Keys {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct Read;
            impl<'de> serde::de::Visitor<'de> for Read {
                type Value = Keys;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Keys, A::Error> {
                    let mut keys = Vec::new();
                    while let Some((key, serde::de::IgnoredAny)) = map.next_entry()? {
                        keys.push(key);
                    }
                    Ok(Keys(keys))
                }
            }
            d.deserialize_map(Read)
        }
    }
    #[derive(serde::Deserialize)]
    struct Fixture {
        benchmarks: Keys,
        questions: Keys,
    }
    let mut out = [Vec::new(), Vec::new()];
    for path in fixture_files() {
        let fixture: Fixture = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for (ids, out) in [fixture.benchmarks.0, fixture.questions.0].into_iter().zip(&mut out) {
            for id in ids {
                if !out.contains(&id) {
                    out.push(id);
                }
            }
        }
    }
    out
});

/// The instant the first seeded row is written at. Each seeded run is written one second after the one before, so the
/// server's own run order (created_at, then run_id) is the fixture's.
pub fn seed_epoch() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

/// The repos an agent commits to during a scene (the sim's own list): any commit id in one of them exists.
const WORKING_REPOS: &[&str] = &["rae/promql-fix", "rae/lit-review", "rae/q-spec-runs", "ana/q-spec-runs"];

/// A commit an agent pushed to a repo it works in.
fn pushed(repo: &str, commit: &str) -> bool {
    WORKING_REPOS.contains(&repo) && (7..=40).contains(&commit.len()) && commit.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The code host the ledger's code check asks, answering from a fixture's "github" map (repo -> the commits it has).
/// The map names no paths, so every path exists, as in the sim.
pub struct FixtureCodeHost {
    repos: BTreeMap<String, Vec<String>>,
    /// The commits of the questions' own repos, which the sim takes as run code; for the seed only.
    questions: BTreeMap<String, Vec<String>>,
    /// The scorer plugins in the owners' repos: "repo@commit" -> scorer id -> the bounds its file declares.
    plugins: Value,
    asked: Mutex<Vec<(String, Option<String>)>>,
}

impl FixtureCodeHost {
    pub fn new(github: &Value) -> Arc<Self> {
        let repos = github
            .as_object()
            .expect("fixture /github is an object")
            .iter()
            .map(|(repo, commits)| (repo.clone(), from(commits, &format!("/github/{repo}"))))
            .collect();
        Arc::new(Self { repos, questions: BTreeMap::new(), plugins: Value::Null, asked: Mutex::new(Vec::new()) })
    }

    /// The code host as the ledger finds it: the /github map, and the scorer plugins of /pluginMeta.
    pub fn with_plugins(fixture: &Value) -> Arc<Self> {
        let mut host = Arc::into_inner(Self::new(&fixture["github"])).unwrap();
        host.plugins = fixture["pluginMeta"].clone();
        Arc::new(host)
    }

    /// The code host of a whole fixture while it is loaded: its /github map, and the repos of /questionRepos.
    fn of(fixture: &Value) -> Arc<Self> {
        let mut host = Arc::into_inner(Self::with_plugins(fixture)).unwrap();
        for (q, r) in fixture.get("questionRepos").and_then(Value::as_object).into_iter().flatten() {
            host.questions.insert(format!("questions/{q}"), from(&r["commits"], &format!("/questionRepos/{q}/commits")));
        }
        Arc::new(host)
    }

    pub fn has(&self, repo: &str, commit: Option<&str>) -> bool {
        self.repos.get(repo).or_else(|| self.questions.get(repo)).is_some_and(|c| commit.is_none_or(|x| c.iter().any(|have| have == x) || pushed(repo, x)))
    }

    /// The scorer plugin at `path`, whose file name is its id. One an agent wrote and pushed to a repo it works in is taken
    /// as declaring its bounds, as in the sim.
    pub fn plugin(&self, repo: &str, commit: &str, path: &str) -> Option<String> {
        let id = Path::new(path).file_stem()?.to_str()?;
        let written = json!({"floor_kind": "data_dependent", "floor": null, "ceiling": null});
        let meta = match self.plugins.get(format!("{repo}@{commit}")) {
            Some(listed) => listed.get(id)?,
            None => Some(&written).filter(|_| pushed(repo, commit))?,
        };
        Some(format!("const about = {{ id: '{id}', floor_kind: {}, floor: {}, ceiling: {} }};", meta["floor_kind"], meta["floor"], meta["ceiling"]))
    }

    /// Every (repo, commit) the server asked about, in order.
    pub fn asked(&self) -> Vec<(String, Option<String>)> {
        self.asked.lock().unwrap().clone()
    }

    /// The map as the fixture holds it.
    pub fn to_json(&self) -> Value {
        json!(self.repos)
    }
}

impl CodeHost for FixtureCodeHost {
    fn exists<'a>(&'a self, repo: &'a str, commit: Option<&'a str>) -> BoxFuture<'a, LedgerResult<bool>> {
        self.asked.lock().unwrap().push((repo.to_string(), commit.map(str::to_owned)));
        let found = self.has(repo, commit);
        Box::pin(async move { Ok(found) })
    }

    fn read_file<'a>(&'a self, repo: &'a str, commit: &'a str, path: &'a str) -> BoxFuture<'a, LedgerResult<Option<String>>> {
        Box::pin(async move { Ok(self.plugin(repo, commit, path)) })
    }
}

/// A ledger seeded from a fixture, with what the adapter has to remember to read it back.
pub struct SimWorld {
    pub service: LedgerService,
    pub code_host: Arc<FixtureCodeHost>,
    /// Runs the fixture held as certified with no entry in /certifications: the loader certified them, and
    /// [`SimWorld::snapshot`] keeps them out of the derived certification log.
    pub seeded_certifications: BTreeSet<String>,
    /// Every fact the loader wrote past the service (see the module doc), one line each.
    pub direct_writes: Vec<String>,
}

impl SimWorld {
    /// The ledger in the sim's state shape: [`snapshot`], without the certifications the loader made, plus the
    /// code host's map as /github.
    pub fn snapshot(&self) -> Value {
        let mut state = snapshot(&self.service);
        if let Some(log) = state["certifications"].as_array_mut() {
            log.retain(|c| !c["run_id"].as_str().is_some_and(|id| self.seeded_certifications.contains(id)));
        }
        state["github"] = self.code_host.to_json();
        sim_builds::to_minutes(&mut state, sim_builds::midnight(), None);
        state
    }
}

fn from<T: DeserializeOwned>(v: &Value, what: &str) -> T {
    serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{what}: {e}: {v}"))
}

fn text<'a>(v: &'a Value, key: &str, what: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("{what}: {key} must be a string: {v}"))
}

fn opt_text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn object<'a>(v: &'a Value, what: &str) -> &'a Map<String, Value> {
    v.as_object().unwrap_or_else(|| panic!("{what} must be an object: {v}"))
}

/// Refuses a field the adapter does not know, so nothing in a covered part is dropped without a decision.
fn known_keys(v: &Value, known: &[&str], what: &str) {
    for key in object(v, what).keys() {
        assert!(known.contains(&key.as_str()), "{what}: the sim world adapter does not know the field {key:?}; decide in tests/support/sim_world.rs how it is loaded and read back");
    }
}

/// A service answer that must be an accepted write: not a refusal ({ok: false, code, ...}).
fn accepted(r: LedgerResult<Value>, what: &str) -> Value {
    let v = r.unwrap_or_else(|e| panic!("{what}: the server answered an error: {e:?}"));
    assert!(v.get("ok") != Some(&json!(false)), "{what}: the server refused the seed: {v}");
    v
}

const BENCHMARK_KEYS: &[&str] = &[
    "benchmark_id", "type", "benchmark_rev", "description", "versions", "status", "status_reason", "measurement_class",
    "control_type", "inference_engine", "delta_min", "delta_min_mode", "official_scorer", "scorers", "owner", "github_repo",
    "code_ref", "prior_flawed_rev", "delta_min_note", "description_history",
    // the benchmark build's own, loaded by sim_builds.rs
    "items", "inference_engine_chosen",
];
const VERSION_KEYS: &[&str] = &["version", "status", "reason", "parent_version"];
const SCORER_KEYS: &[&str] = &["scorer_id", "direction", "unit", "description", "code_ref", "floor_kind", "floor", "ceiling"];
const QUESTION_KEYS: &[&str] = &["question_id", "title", "summary", "keywords", "owner", "benchmark_ids", "baseline", "scoring", "repo_url", "status", "question", "theory_ids"];
const THEORY_KEYS: &[&str] = &["theory_id", "name", "status", "submitted_by", "owner", "question_id", "hypothesis"];
const THEORY_LOG_KEYS: &[&str] = &["log_id", "theory_id", "kind", "author", "run_ids", "body", "created_at"];
const RUN_KEYS: &[&str] = &[
    "run_id", "benchmark_id", "benchmark_rev", "arm", "theory_id", "model", "status", "failure_reason", "tokens",
    "agent_time_s", "paired_control_run_id", "outcomes", "submitted_by", "code_ref", "certification", "certified_by",
    "certified_commit", "certification_note", "reproduced_by", "theory_history",
    "wave", "tags", "submitter",
    // the benchmark build's own: stage is loaded as the tag of that name, the rest by sim_builds.rs
    "stage", "partial", "phase", "items_done", "last_update", "below_standard",
];
const OUTCOME_KEYS: &[&str] = &["item_id", "split", "category", "status", "numeric_value", "weight", "duration_ms", "error", "output", "global_err", "window_err"];
const CODE_REF_KEYS: &[&str] = &["repo", "commit", "path"];

/// Builds a ledger that holds what `fixture` (a sim world state, with any case setup already applied) says, on a
/// fresh in-memory database; the code check answers from the fixture's /github map. The calling thread's clock is
/// fixed while seeding (from [`seed_epoch`]) and is what it was again on return.
pub async fn load(fixture: &Value) -> SimWorld {
    load_into(fixture, crate::backend::ledger_in_memory()).await
}

/// Every case seeds nearly the same runs, and most of a seed's time would be starting node for the same scorer on the
/// same input: the loads of a test process share what the plugins printed.
static PLUGIN_ANSWERS: LazyLock<Arc<PluginAnswers>> = LazyLock::new(Arc::default);

/// [`load`] into `ledger`, which must be empty.
pub async fn load_into(fixture: &Value, ledger: LedgerDb) -> SimWorld {
    let top = object(fixture, "the fixture");
    for key in top.keys() {
        assert!(
            COVERED.contains(&key.as_str()) || UNCOVERED.iter().any(|(k, _)| k == key),
            "the sim world adapter does not know the top-level state key {key:?}; add it to COVERED or UNCOVERED in tests/support/sim_world.rs"
        );
    }
    assert_eq!(fixture["multiUser"], json!(true), "the adapter seeds as signed-in callers: the fixture must be a multi-user world");

    let code_host = FixtureCodeHost::of(fixture);
    let scorers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scorers");
    let engine = ScorerEngine::new(scorers).sharing(PLUGIN_ANSWERS.clone());
    let service = LedgerService::new(Arc::new(ledger), Arc::new(engine)).with_code_host(code_host.clone());
    let mut world = SimWorld { service, code_host, seeded_certifications: BTreeSet::new(), direct_writes: Vec::new() };
    let clock = clock::fixed(seed_epoch());

    for (id, who) in object(&fixture["identities"], "/identities") {
        known_keys(who, &["identity"], &format!("/identities/{id}"));
        assert_eq!(who["identity"], json!(id), "/identities/{id}: the identity is its key");
        world.service.remember_user_name(id, id).unwrap();
    }
    let as_written = |part: &str, ids: &[String]| {
        let mut all: Vec<_> = object(&fixture[part], part).iter().collect();
        all.sort_by_key(|(id, _)| ids.iter().position(|x| x == *id).unwrap_or(usize::MAX));
        all
    };
    for (id, b) in as_written("benchmarks", &AS_WRITTEN[0]) {
        clock.advance_secs(1);
        seed_benchmark(&mut world, &clock, id, b).await;
    }
    for (id, q) in as_written("questions", &AS_WRITTEN[1]) {
        clock.advance_secs(1);
        seed_question(&world, id, q);
    }
    for (id, t) in object(&fixture["theories"], "/theories") {
        seed_theory(&mut world, id, t).await;
    }
    // the theories a question links besides those proposed for it, once they exist
    for (id, q) in object(&fixture["questions"], "/questions") {
        if let Some(ids) = q.get("theory_ids") {
            let what = format!("/questions/{id}");
            let ids: Vec<String> = from::<Vec<String>>(ids, &what);
            let change = from(&json!({"theory_ids": ids}), &what);
            accepted(world.service.set_question_links(id, change), &what);
        }
    }
    let logged: BTreeSet<&str> = fixture["certifications"]
        .as_array()
        .expect("/certifications is an array")
        .iter()
        .map(|c| {
            known_keys(c, &["run_id", "by", "note"], "/certifications/*");
            text(c, "run_id", "/certifications/*")
        })
        .collect();
    let runs = fixture["runs"].as_array().expect("/runs is an array");
    for (i, r) in runs.iter().enumerate() {
        clock.advance_secs(1);
        seed_run(&mut world, &format!("/runs/{i}"), r, &logged).await;
    }
    for c in fixture["certifications"].as_array().unwrap() {
        let run_id = text(c, "run_id", "/certifications/*");
        let run = runs.iter().find(|r| r["run_id"] == c["run_id"]).unwrap_or_else(|| panic!("/certifications names the unknown run {run_id}"));
        assert_eq!((&run["certification"], &run["certified_by"]), (&json!("certified"), &c["by"]), "/certifications and /runs disagree about {run_id}");
        assert_eq!(run.get("certification_note").unwrap_or(&Value::Null), c.get("note").unwrap_or(&Value::Null), "/certifications and /runs disagree about the note of {run_id}");
    }
    for (i, log) in fixture["theoryLogs"].as_array().expect("/theoryLogs is an array").iter().enumerate() {
        let what = format!("/theoryLogs/{i}");
        known_keys(log, THEORY_LOG_KEYS, &what);
        let at = DateTime::parse_from_rfc3339(text(log, "created_at", &what)).unwrap_or_else(|e| panic!("{what}/created_at: {e}"));
        clock.set(at.with_timezone(&Utc));
        let req = json!({"kind": log["kind"], "author": log["author"], "run_ids": log["run_ids"], "body": log["body"]});
        accepted(world.service.attach_theory_log_as(text(log, "theory_id", &what), from(&req, &what), None), &what);
    }
    for g in fixture.get("gates").and_then(Value::as_array).into_iter().flatten() {
        let what = format!("/gates/{}", text(g, "gate_id", "/gates/*"));
        world.service.record_gate(from(g, &what)).unwrap_or_else(|e| panic!("{what}: {e:?}"));
    }
    drop(clock);
    sim_plans::load(&world.service.db, fixture, &known_keys);
    sim_builds::load(&world.service.db, fixture);
    sim_builds::answers_stood(&world.service, fixture);
    seed_challenges(&mut world, &fixture["challenges"]);
    seed_stars(&mut world, &fixture["stars"]);
    seed_inbox(&mut world, fixture);
    sim_builds::agents_as_they_were(&world.service.db, fixture);
    world
}

/// The messages between the people and their agents, and the workers that hold topics. A worker that had seen everything on its
/// topic takes it on the ledger as it now stands; for one that had not, what it saw is made to be something else.
fn seed_inbox(world: &mut SimWorld, fixture: &Value) {
    for (i, m) in fixture.get("messages").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let what = format!("/messages/{i}");
        known_keys(m, &["message_id", "for", "topic", "from", "text", "answers", "answered", "at"], &what);
        let answered = (m["answered"] == json!(true)).then(|| text(m, "at", &what).to_string());
        let mut values: Vec<emcp::db::Value> = ["message_id", "for", "topic", "from", "text", "at"].iter().map(|k| text(m, k, &what).into()).collect();
        values.extend([m["answers"].as_str().map(str::to_owned).into(), answered.into(), (i as i64 + 1).into()]);
        let sql = "INSERT INTO app_messages (message_id, person, topic, sender, body, sent_at, answers, answered_at, seq) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";
        world.service.db.db().execute(sql, &values).unwrap_or_else(|e| panic!("{what}: {e}"));
        world.direct_writes.push(format!("{what} (written at its own time: INSERT INTO app_messages)"));
    }
    for (key, worker) in fixture.get("holders").and_then(Value::as_object).into_iter().flatten() {
        let (person, topic) = key.split_once('/').unwrap();
        let who = emcp_ledger::inbox::Person { id: person.into(), single_user: false };
        let taken = world.service.take_topic(&who, topic, worker.as_str().unwrap(), true).unwrap();
        assert_eq!(taken["ok"], json!(true), "/holders/{key}: {taken}");
        let seen: Value = serde_json::from_str(fixture["seen"][key].as_str().unwrap()).unwrap();
        if untimed(seen) != untimed(sim_news(fixture, person, topic)) {
            let sql = "UPDATE topic_workers SET seen = 'something else' WHERE person = ? AND topic = ?";
            world.service.db.db().execute(sql, &[person.into(), topic.into()]).unwrap();
        }
    }
    for (key, left) in fixture.get("left").and_then(Value::as_object).into_iter().flatten() {
        let (person, topic) = key.split_once('/').unwrap();
        let who = emcp_ledger::inbox::Person { id: person.into(), single_user: false };
        let done = world.service.leave_topic(&who, topic, left["reason"].as_str().unwrap()).unwrap();
        if done["code"] == "message_waits" || done["code"] == "nothing_waits" {
            // the person wrote there after it was left, or leaving it gave the step back to them: it is not how it was
            let sql = "INSERT INTO topics_left (person, topic, reason, left_at, seen) VALUES (?, ?, ?, ?, 'something else')";
            let values = [person.into(), topic.into(), left["reason"].as_str().unwrap().into(), left["at"].as_str().unwrap().into()];
            world.service.db.db().execute(sql, &values).unwrap();
        } else {
            assert_eq!(done["ok"], json!(true), "/left/{key}: {done}");
        }
    }
}

/// Without the times of its parts: a test may have moved those of the state.
fn untimed(mut v: Value) -> Value {
    match &mut v {
        Value::Object(o) => {
            o.remove("at");
            o.values_mut().for_each(|x| *x = untimed(x.take()));
        }
        Value::Array(a) => a.iter_mut().for_each(|x| *x = untimed(x.take())),
        _ => {}
    }
    v
}

/// The sim's newsOf: what a worker of the topic is compared with.
fn sim_news(s: &Value, person: &str, topic: &str) -> Value {
    let (kind, id) = topic.split_once(':').unwrap_or((topic, topic));
    let list = |key: &str| s[key].as_array().cloned().unwrap_or_default();
    let said: Vec<Value> = list("messages").iter().filter(|m| m["for"] == person && m["topic"] == topic && m["from"] == "person").map(|m| m["message_id"].clone()).collect();
    if kind != "benchmark" {
        let decided: Vec<Value> = s["plans"][id]["decisions"].as_array().into_iter().flatten().filter(|d| d["status"] != "open").map(|d| d["decision_id"].clone()).collect();
        return json!([said, decided, list("runs").iter().filter(|r| r["tags"]["question"] == id).count()]);
    }
    let of_it = |x: &&Value| x["benchmark_id"] == id;
    let challenges: Vec<Value> =
        list("challenges").iter().filter(of_it).map(|c| json!(format!("{}{}", c["challenge_id"].as_str().unwrap(), c["status"].as_str().unwrap()))).collect();
    let b = &s["builds"][id];
    let build = b.is_object().then(|| {
        let silent = match &b["agent"]["last_seen"] {
            Value::Number(at) => s["now"].as_i64().unwrap() - at.as_i64().unwrap(),
            Value::String(at) => (emcp_ledger::clock::now() - at.parse::<DateTime<Utc>>().unwrap()).num_minutes(),
            _ => 0,
        };
        let gone = !b["signed_out"].is_null() || silent > 10;
        json!([b["writeup"], b["pilot_model"], b["waivers"], b["reviews"], b["handed"], b["questions"].as_array().unwrap().iter().map(|q| q["answer"].clone()).collect::<Vec<_>>(), gone])
    });
    json!([said, challenges, list("runs").iter().filter(of_it).count(), build])
}

/// The challenges to the benchmarks, written as they stand: each has its own time, and one may be answered already.
fn seed_challenges(world: &mut SimWorld, challenges: &Value) {
    const KEYS: &[&str] = &["challenge_id", "benchmark_id", "benchmark_rev", "about", "item_id", "title", "text", "evidence_url", "status", "raised_by", "raised_at",
        "answer", "answered_by", "answered_at", "fixed_in_rev"];
    for c in challenges.as_array().expect("/challenges is an array") {
        let what = format!("/challenges/{}", text(c, "challenge_id", "/challenges/*"));
        known_keys(c, KEYS, &what);
        let seq: i64 = c["challenge_id"].as_str().unwrap().strip_prefix("CH-").and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{what}: ids are CH-<n>"));
        let columns: Vec<&str> = KEYS.iter().map(|k| if *k == "text" { "body" } else { k }).collect();
        let mut values: Vec<emcp::db::Value> = KEYS.iter().map(|k| c[*k].as_str().map(str::to_owned).into()).collect();
        values.push(seq.into());
        let sql = format!("INSERT INTO benchmark_challenges ({}, seq) VALUES ({})", columns.join(", "), vec!["?"; values.len()].join(", "));
        world.service.db.db().execute(&sql, &values).unwrap_or_else(|e| panic!("{what}: {e}"));
        world.direct_writes.push(format!("{what} (raised at its own time: INSERT INTO benchmark_challenges)"));
    }
}

/// The stars on the benchmarks and the questions, each given at its own time.
fn seed_stars(world: &mut SimWorld, stars: &Value) {
    const KEYS: &[&str] = &["kind", "id", "starred_by", "starred_at"];
    for (i, x) in stars.as_array().expect("/stars is an array").iter().enumerate() {
        let what = format!("/stars/{i}");
        known_keys(x, KEYS, &what);
        let values: Vec<emcp::db::Value> = KEYS.iter().map(|k| text(x, k, &what).into()).collect();
        let sql = "INSERT INTO stars (kind, id, starred_by, starred_at) VALUES (?, ?, ?, ?)";
        world.service.db.db().execute(sql, &values).unwrap_or_else(|e| panic!("{what}: {e}"));
        world.direct_writes.push(format!("{what} (given at its own time: INSERT INTO stars)"));
    }
}

fn code_ref_of(v: &Value, what: &str) -> Option<Value> {
    let c = v.get("code_ref").filter(|c| !c.is_null())?;
    known_keys(c, CODE_REF_KEYS, &format!("{what}/code_ref"));
    Some(c.clone())
}

async fn seed_benchmark(world: &mut SimWorld, clock: &clock::FixedClock, id: &str, b: &Value) {
    let what = format!("/benchmarks/{id}");
    known_keys(b, BENCHMARK_KEYS, &what);
    assert_eq!(b["benchmark_id"], json!(id), "{what}: the benchmark_id is its key");
    let owner = text(b, "owner", &what);
    let final_official = text(b, "official_scorer", &what);
    let scorers = b["scorers"].as_array().unwrap_or_else(|| panic!("{what}/scorers must be an array"));
    for s in scorers {
        known_keys(s, SCORER_KEYS, &format!("{what}/scorers/*"));
    }
    // A scorer whose code is in its owner's repo has no plugin on the server. create_benchmark takes only one that has, so
    // such a scorer is registered after, and made official last.
    let no_plugin = |sid: &str| !Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers").join(format!("{sid}.mjs")).is_file();
    let official = if no_plugin(final_official) {
        scorers.iter().filter_map(|s| s["scorer_id"].as_str()).find(|s| !no_plugin(s)).unwrap_or_else(|| panic!("{what}: none of its scorers has a plugin"))
    } else {
        final_official
    };
    let official_entry = scorers.iter().find(|s| s["scorer_id"] == json!(official)).unwrap_or_else(|| panic!("{what}: the official scorer {official} is not among its scorers"));
    let versions = b["versions"].as_array().filter(|v| !v.is_empty()).unwrap_or_else(|| panic!("{what}/versions must be a non-empty array"));
    for v in versions {
        known_keys(v, VERSION_KEYS, &format!("{what}/versions/*"));
    }
    let first = &versions[0];

    let mut req = json!({
        "benchmark_id": id,
        "type": b["type"],
        "version": first["version"],
        "status": first["status"],
        "reason": first["reason"],
        "official_scorer": official,
        "official_scorer_direction": official_entry.get("direction").cloned().unwrap_or(json!("")),
        "official_scorer_unit": official_entry.get("unit").cloned().unwrap_or(json!("")),
        "official_scorer_description": official_entry.get("description").cloned().unwrap_or(json!("")),
    });
    for key in ["description", "measurement_class", "control_type", "delta_min", "delta_min_mode", "delta_min_note"] {
        if let Some(v) = b.get(key).filter(|v| !v.is_null()) {
            req[key] = v.clone();
        }
    }
    let code = code_ref_of(b, &what);
    let repo = opt_text(b, "github_repo");
    match (&code, repo) {
        (Some(c), _) => {
            assert!(repo.is_none_or(|r| c["repo"] == json!(r)), "{what}: github_repo and code_ref.repo differ");
            req["code_ref"] = c.clone();
        }
        (None, Some(r)) => req["github_repo"] = json!(r),
        (None, None) => {}
    }

    if b.get("measurement_class").is_some_and(|c| !c.is_null()) {
        accepted(world.service.create_benchmark_as(from(&req, &what), Some(owner)).await, &what);
    } else {
        // A signed-in create_benchmark requires a measurement_class. The same call with auth off checks no code, so the
        // adapter holds the seed to the fixture's code map itself, then states the owner.
        if let Some(r) = repo.or(code.as_ref().and_then(|c| c["repo"].as_str())) {
            let commit = code.as_ref().and_then(|c| c["commit"].as_str());
            assert!(world.code_host.has(r, commit), "{what}: its code {r} {commit:?} is not in the fixture's /github map");
        }
        accepted(world.service.create_benchmark_as(from(&req, &what), None).await, &what);
        let n = world.service.db.db().execute("UPDATE benchmarks SET owner = ? WHERE benchmark_id = ?", &[owner.into(), id.into()]).unwrap();
        assert_eq!(n, 1, "{what}: owner");
        world.direct_writes.push(format!("{what}/owner = {owner} (no measurement_class: created with auth off, owner by UPDATE benchmarks)"));
    }

    for s in scorers.iter().filter(|s| s["scorer_id"] != json!(official)) {
        let sid = text(s, "scorer_id", &what);
        let swhat = format!("{what}/scorers/{sid}");
        let mut sreq = json!({"scorer_id": sid});
        for key in ["direction", "unit", "description"] {
            if let Some(v) = s.get(key).filter(|v| !v.is_null()) {
                sreq[key] = v.clone();
            }
        }
        let scode = code_ref_of(s, &swhat);
        if let (Some(c), Some(_)) = (&scode, opt_text(s, "unit")) {
            sreq["code_ref"] = c.clone();
            accepted(world.service.register_scorer_as(id, from(&sreq, &swhat), Some(owner)).await, &swhat);
        } else {
            assert!(scode.is_none(), "{swhat}: a scorer with code but no unit cannot be registered by either path");
            accepted(world.service.register_scorer_as(id, from(&sreq, &swhat), None).await, &swhat);
            world.direct_writes.push(format!("{swhat} (no unit or no code_ref: registered with auth off, owner guard and code check skipped)"));
        }
    }
    if let Some(c) = code_ref_of(official_entry, &format!("{what}/scorers/{official}")) {
        world.service.db.set_scorer_code_ref(id, official, &from(&c, &what)).unwrap();
        world.direct_writes.push(format!("{what}/scorers/{official}/code_ref (create_benchmark takes no code for the official scorer: LedgerDb::set_scorer_code_ref)"));
    }

    for v in &versions[1..] {
        clock.advance_secs(1);
        let vreq = json!({"version": v["version"], "reason": v["reason"]});
        accepted(world.service.create_benchmark_version_as(id, from(&vreq, &what), Some(owner)), &what);
        if v["status"] != json!("active") {
            let sreq = json!({"status": v["status"], "reason": v["reason"]});
            accepted(world.service.set_benchmark_status_as(id, from(&sreq, &what), Some(owner)), &what);
        }
    }
    if official != final_official {
        let n = world.service.db.db().execute("UPDATE benchmarks SET official_scorer = ? WHERE benchmark_id = ?", &[final_official.into(), id.into()]).unwrap();
        assert_eq!(n, 1, "{what}: official_scorer");
        world.direct_writes.push(format!("{what}/official_scorer = {final_official} (its measurement class lists shipped scorers only, and update_benchmark is not a call of the service: UPDATE benchmarks)"));
    }
    for (i, h) in b.get("description_history").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let hwhat = format!("{what}/description_history/{i}");
        known_keys(h, &["previous_description", "reason", "changed_by", "changed_at"], &hwhat);
        let field = |key: &str| text(h, key, &hwhat).into();
        world.service.db.db().execute(
            "INSERT INTO benchmark_description_changes (benchmark_id, seq, previous_description, reason, changed_by, changed_at) VALUES (?, ?, ?, ?, ?, ?)",
            &[id.into(), (i as i64 + 1).into(), field("previous_description"), field("reason"), field("changed_by"), field("changed_at")],
        ).unwrap();
        world.direct_writes.push(format!("{hwhat} (a past correction, with its own time: INSERT INTO benchmark_description_changes)"));
    }
    if let Some(engine) = opt_text(b, "inference_engine") {
        let ereq = json!({"inference_engine": engine});
        accepted(world.service.set_inference_engine_as(id, from(&ereq, &what), Some(owner)), &what);
        // the fixture names the engine of every benchmark, chosen or not
        world.service.db.set_inference_engine_chosen(id, b["inference_engine_chosen"] == json!(true)).unwrap();
    }
}

fn seed_question(world: &SimWorld, id: &str, q: &Value) {
    let what = format!("/questions/{id}");
    known_keys(q, QUESTION_KEYS, &what);
    assert_eq!(q["question_id"], json!(id), "{what}: the question_id is its key");
    let owner = Some(text(q, "owner", &what));
    let mut req = json!({"question_id": id, "title": q["title"], "benchmark_ids": q["benchmark_ids"]});
    if let Some(v) = q.get("status").filter(|v| !v.is_null()) {
        req["status"] = v.clone();
    }
    // the sim's seeded questions say what they ask in their summary; a created one in its question
    if let Some(v) = q.get("question").filter(|v| !v.is_null()).or(q.get("summary")).filter(|v| !v.is_null()) {
        req["question"] = v.clone();
    }
    accepted(world.service.create_question_as(from(&req, &what), owner), &what);
    let baseline = q.get("baseline").filter(|b| !b.is_null());
    let scoring: BTreeMap<String, String> = q.get("scoring").filter(|s| !s.is_null()).map(|s| from(s, &what)).unwrap_or_default();
    for (benchmark_id, scorer_id) in &scoring {
        let mut creq = json!({"benchmark_id": benchmark_id, "scorer_id": scorer_id});
        if let Some(b) = baseline {
            creq["baseline"] = b.clone();
        }
        accepted(world.service.configure_question(id, from(&creq, &what), owner), &what);
    }
    if let (true, Some(b)) = (scoring.is_empty(), baseline) {
        accepted(world.service.configure_question(id, from(&json!({"baseline": b}), &what), owner), &what);
    }
}

async fn seed_theory(world: &mut SimWorld, id: &str, t: &Value) {
    let what = format!("/theories/{id}");
    known_keys(t, THEORY_KEYS, &what);
    assert_eq!(t["theory_id"], json!(id), "{what}: the theory_id is its key");
    let who = text(t, "submitted_by", &what);
    assert_eq!(t["owner"], json!(who), "{what}: the server makes the submitter the owner; a theory owned by someone else has no seed path");
    let mut req = json!({"theory_id": id, "name": t["name"]});
    if let Some(h) = opt_text(t, "hypothesis") {
        req["hypothesis"] = json!(h);
    }
    match opt_text(t, "question_id") {
        Some(q) => {
            req["question_id"] = json!(q);
            accepted(world.service.submit_theory_as(from(&req, &what), Some(who)).await, &what);
        }
        None => {
            accepted(world.service.create_theory_as(from(&req, &what), Some(who)).await, &what);
            world.service.db.set_theory_submitted_by(id, who).unwrap();
            world.direct_writes.push(format!("{what}/submitted_by, owner = {who} (no question_id: create_theory, then LedgerDb::set_theory_submitted_by)"));
        }
    }
    let status = text(t, "status", &what);
    if status != "testing" {
        let n = world.service.db.db().execute("UPDATE theories SET status = ? WHERE theory_id = ?", &[status.into(), id.into()]).unwrap();
        assert_eq!(n, 1, "{what}: status");
        world.direct_writes.push(format!("{what}/status = {status} (the service moves status only with a status log over gated evidence: UPDATE theories)"));
    }
}

async fn seed_run(world: &mut SimWorld, what: &str, r: &Value, logged: &BTreeSet<&str>) {
    known_keys(r, RUN_KEYS, what);
    let run_id = text(r, "run_id", what);
    let benchmark_id = text(r, "benchmark_id", what);
    let who = text(r, "submitted_by", what);
    let arm = text(r, "arm", what);
    let theory = opt_text(r, "theory_id");
    for o in r["outcomes"].as_array().unwrap_or_else(|| panic!("{what}/outcomes must be an array")) {
        known_keys(o, OUTCOME_KEYS, &format!("{what}/outcomes/*"));
    }
    let code = code_ref_of(r, what).unwrap_or_else(|| panic!("{what}: a signed-in run cites its code_ref"));
    let current = world.service.db.get_benchmark(benchmark_id).unwrap().unwrap_or_else(|| panic!("{what}: unknown benchmark {benchmark_id}")).current_version;
    let plain = r["status"] == json!("ok")
        && r.get("failure_reason").is_none_or(Value::is_null)
        && r.get("paired_control_run_id").is_none_or(Value::is_null)
        && r.get("wave").is_none_or(Value::is_null)
        && r["benchmark_rev"] == json!(current)
        && arm == theory.unwrap_or("CONTROL");
    let mut tags = r.get("tags").cloned().unwrap_or_else(|| json!({}));
    if let Some(stage) = r.get("stage").filter(|_| tags.get("stage").is_none()) {
        tags["stage"] = stage.clone();
    }
    if let Some(by) = r.get("submitter") {
        assert_eq!(by, &json!(who), "{what}: submitter is submitted_by again");
    }
    if plain {
        // What submit_run can say: a finished run of a theory, or a control, on the benchmark's current version.
        let mut req = json!({"run_id": run_id, "benchmark_id": benchmark_id, "model": r["model"], "code_ref": code,
            "tokens": r["tokens"], "agent_time_s": r["agent_time_s"], "outcomes": r["outcomes"], "tags": tags});
        match theory {
            Some(t) => req["theory_id"] = json!(t),
            None => req["control"] = json!(true),
        }
        accepted(world.service.submit_run_as(from(&req, what), Some(who)).await, what);
    } else {
        assert!(r.get("reproduced_by").is_none_or(Value::is_null), "{what}: only submit_run records a reproduction");
        // The rest (a paired control, a failed run, an older version) is record_run's, signed in as the submitter.
        let req = json!({"run_id": run_id, "benchmark_id": benchmark_id, "benchmark_rev": r["benchmark_rev"], "arm": arm,
            "theory_id": theory, "model": r["model"], "status": r["status"], "failure_reason": r.get("failure_reason"),
            "tokens": r["tokens"], "agent_time_s": r["agent_time_s"], "paired_control_run_id": r.get("paired_control_run_id"),
            "outcomes": r["outcomes"], "code_ref": code, "wave": r.get("wave"), "tags": tags});
        accepted(world.service.record_run_as(from(&req, what), Some(who)).await, what);
    }
    for (i, h) in r.get("theory_history").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let hwhat = format!("{what}/theory_history/{i}");
        known_keys(h, &["previous_theory_id", "theory_id", "reason", "changed_by", "changed_at"], &hwhat);
        let field = |key: &str| opt_text(h, key).into();
        world.service.db.db().execute(
            "INSERT INTO run_theory_changes (run_id, seq, previous_theory_id, theory_id, reason, changed_by, changed_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            &[run_id.into(), (i as i64 + 1).into(), field("previous_theory_id"), field("theory_id"), field("reason"), field("changed_by"), field("changed_at")],
        ).unwrap();
        world.direct_writes.push(format!("{hwhat} (a past change, with its own time: INSERT INTO run_theory_changes)"));
    }
    match text(r, "certification", what) {
        "uncertified" => assert!(r.get("certified_by").is_none_or(Value::is_null), "{what}: uncertified yet certified_by is set"),
        "certified" => {
            let by = text(r, "certified_by", what);
            let creq = json!({"note": r.get("certification_note")});
            accepted(world.service.certify_run(run_id, from(&creq, what), Some(by)), what);
            if !logged.contains(run_id) {
                world.seeded_certifications.insert(run_id.to_string());
            }
        }
        other => panic!("{what}: unknown certification {other:?}"),
    }
}

fn code_json(repo: &str, commit: &str, path: Option<&str>) -> Value {
    json!({"repo": repo, "commit": commit, "path": path})
}

/// The ledger in the sim's state shape, for the parts in [`COVERED`] except /github (see [`SimWorld::snapshot`]).
/// Everything is read from the database as the server holds it: lists come in the server's order (benchmarks,
/// questions and theories by id as the sim's maps are; scorers by scorer_id; outcomes by item_id; runs by created_at
/// then run_id; theory logs by created_at then log_id; certifications by certified_at then run_id), an empty
/// description or hypothesis is null, and /certifications is every certified run (the server has no separate log).
pub fn snapshot(service: &LedgerService) -> Value {
    let db = &service.db;
    let mut benchmarks = Map::new();
    for b in db.list_benchmarks(None, None).unwrap() {
        let id = b.benchmark_id.as_str();
        let codes = db.scorer_code_refs(id).unwrap();
        let scorers: Vec<Value> = db
            .list_scorers(id)
            .unwrap()
            .into_iter()
            .map(|s| {
                let mut out = json!({"scorer_id": s.scorer_id, "direction": s.direction, "unit": s.unit, "description": s.description,
                    "floor_kind": s.floor_kind, "floor": s.floor, "ceiling": s.ceiling});
                if let Some(c) = codes.get(&s.scorer_id) {
                    out["code_ref"] = code_json(&c.repo, &c.commit, c.path.as_deref());
                }
                out
            })
            .collect();
        let versions: Vec<Value> = db
            .list_benchmark_versions(id)
            .unwrap()
            .into_iter()
            .map(|v| json!({"version": v.version, "status": v.status, "reason": v.reason, "parent_version": v.parent_version}))
            .collect();
        let code = db.benchmark_code_ref(id).unwrap();
        let (delta_min_mode, delta_min_note, _) = db.get_delta_min_meta(id).unwrap();
        benchmarks.insert(
            id.to_string(),
            json!({
                "benchmark_id": id,
                "type": b.bench_type,
                "benchmark_rev": b.current_version,
                "description": Some(b.description.as_str()).filter(|d| !d.is_empty()),
                "description_history": Some(db.list_description_changes(id).unwrap()).filter(|h| !h.is_empty()),
                "versions": versions,
                "status": b.status,
                "status_reason": b.status_reason,
                "prior_flawed_rev": b.prior_flawed_version,
                "measurement_class": b.measurement_class,
                "control_type": db.get_control_type(id).unwrap(),
                "inference_engine": db.get_inference_engine(id).unwrap(),
                "delta_min": db.get_delta_min(id).unwrap(),
                "delta_min_mode": delta_min_mode,
                "delta_min_note": delta_min_note,
                "official_scorer": b.official_scorer,
                "scorers": scorers,
                "owner": db.benchmark_owner(id).unwrap().flatten(),
                "github_repo": code.as_ref().map(|c| c.repo.clone()),
                // a benchmark that named only its repo has no code_ref in the sim
                "code_ref": code.as_ref().filter(|c| !c.commit.is_empty()).map(|c| code_json(&c.repo, &c.commit, c.path.as_deref())),
            }),
        );
    }

    let mut questions = Map::new();
    for q in db.list_questions(None).unwrap() {
        let id = q.question_id.as_str();
        let (baseline, scoring) = db.question_config(id).unwrap();
        // the sim keeps a theory proposed for the question on the theory, not in the question's list
        let proposed = |t: &String| db.get_theory(t).unwrap().is_some_and(|t| t.owner_question_id.as_deref() == Some(id));
        let linked: Vec<String> = db.theories_of_question(id).unwrap().into_iter().filter(|t| !proposed(t)).collect();
        questions.insert(
            id.to_string(),
            json!({
                "question_id": id,
                "title": q.title,
                "question": Some(q.question.as_str()).filter(|s| !s.is_empty()),
                "summary": Some(q.question.as_str()).filter(|s| !s.is_empty()),
                "status": q.status,
                "owner": db.question_owner(id).unwrap().flatten(),
                "benchmark_ids": db.list_question_benchmarks(id).unwrap(),
                "theory_ids": Some(linked).filter(|l: &Vec<String>| !l.is_empty()),
                "baseline": baseline,
                "scoring": scoring,
            }),
        );
    }

    let mut theories = Map::new();
    let mut theory_logs = Vec::new();
    for t in db.list_theories(None).unwrap() {
        let id = t.theory_id.as_str();
        theory_logs.extend(db.list_theory_logs(id).unwrap());
        theories.insert(
            id.to_string(),
            json!({
                "theory_id": id,
                "name": t.name,
                "hypothesis": Some(t.hypothesis.as_str()).filter(|s| !s.is_empty()),
                "status": t.status,
                "submitted_by": db.theory_submitted_by(id).unwrap(),
                "owner": db.theory_owner(id).unwrap(),
                "question_id": t.owner_question_id,
            }),
        );
    }
    theory_logs.sort_by(|a, b| (&a.created_at, &a.log_id).cmp(&(&b.created_at, &b.log_id)));

    let mut runs = Vec::new();
    let mut certified: Vec<(String, String, Value)> = Vec::new();
    for r in db.list_runs(None, None, None, None, None, None, None).unwrap() {
        let p = db.run_provenance(&r.run_id).unwrap().expect("a listed run has provenance");
        let outcomes = db.query_outcomes(&r.run_id, None, None, None).unwrap();
        let mut out = json!({
            "run_id": r.run_id,
            "benchmark_id": r.benchmark_id,
            "benchmark_rev": r.benchmark_rev,
            "arm": r.arm,
            "theory_id": r.theory_id,
            "theory_history": Some(db.list_run_theory_changes(&r.run_id).unwrap()).filter(|h| !h.is_empty()),
            "model": r.model,
            "status": r.status,
            "failure_reason": r.failure_reason,
            "tokens": r.tokens,
            "agent_time_s": r.agent_time_s,
            "paired_control_run_id": r.paired_control_run_id,
            "wave": r.wave,
            "tags": r.tags,
            "outcomes": outcomes,
            "submitted_by": p.submitted_by,
            "reproduced_by": p.reproduced_by,
            "code_ref": match (&p.code_repo, &p.code_commit) {
                (Some(repo), Some(commit)) => code_json(repo, commit, p.code_path.as_deref()),
                _ => Value::Null,
            },
            "certification": if p.certified_by.is_some() { "certified" } else { "uncertified" },
        });
        if let Some(by) = &p.certified_by {
            out["certified_by"] = json!(by);
            out["certification_note"] = json!(p.certification_note);
            certified.push((
                p.certified_at.clone().unwrap_or_default(),
                r.run_id.clone(),
                json!({"run_id": r.run_id, "by": by, "note": p.certification_note}),
            ));
        }
        runs.push(out);
    }
    certified.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));

    let identities: Map<String, Value> = db
        .user_names()
        .unwrap()
        .into_keys()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .map(|id| (id.clone(), json!({"identity": id})))
        .collect();

    let mut state = json!({
        "benchmarks": benchmarks,
        "questions": questions,
        "theories": theories,
        "theoryLogs": theory_logs,
        "runs": runs,
        "challenges": db.list_challenges(None, None).unwrap().iter().rev().map(|c| {
            let mut out = json!(c);
            out["answered_by"] = json!(c.answered_by);
            out
        }).collect::<Vec<Value>>(),
        "stars": db.db().query("SELECT kind, id, starred_by, starred_at FROM stars ORDER BY starred_at, kind, id, starred_by", &[]).unwrap().iter().map(|r| {
            let text = |i: usize| r.get::<String>(i).unwrap();
            json!({"kind": text(0), "id": text(1), "starred_by": text(2), "starred_at": text(3)})
        }).collect::<Vec<Value>>(),
        "messages": db.db().query("SELECT message_id, person, topic, sender, body, answers, answered_at IS NOT NULL, sent_at FROM app_messages ORDER BY seq", &[]).unwrap().iter().map(|r| {
            let text = |i: usize| r.get::<String>(i).unwrap();
            let mut m = json!({"message_id": text(0), "for": text(1), "topic": text(2), "from": text(3), "text": text(4), "at": text(7)});
            if m["from"] == "person" {
                m["answered"] = json!(r.get::<bool>(6).unwrap());
            } else {
                m["answers"] = json!(r.get::<Option<String>>(5).unwrap());
            }
            m
        }).collect::<Vec<Value>>(),
        "holders": db.db().query("SELECT person, topic, worker FROM topic_workers", &[]).unwrap().iter().map(|r| {
            let text = |i: usize| r.get::<String>(i).unwrap();
            (format!("{}/{}", text(0), text(1)), json!(text(2)))
        }).collect::<Map<String, Value>>(),
        "certifications": certified.into_iter().map(|(_, _, c)| c).collect::<Vec<Value>>(),
        "identities": identities,
    });
    sim_plans::snapshot(db, &mut state);
    sim_builds::snapshot(db, &mut state);
    state
}

/// A state with the two lists whose order the server does not keep turned into maps by their id, so they compare by
/// member and not by position: every benchmark's `scorers` (by scorer_id) and every run's `outcomes` (by item_id).
/// Apply it to both sides before [`diff`].
pub fn keyed_for_comparison(state: &Value) -> Value {
    fn keyed(list: &Value, key: &str) -> Value {
        let mut map = Map::new();
        for item in list.as_array().into_iter().flatten() {
            let id = item[key].as_str().unwrap_or_else(|| panic!("no {key} in {item}")).to_string();
            assert!(map.insert(id.clone(), item.clone()).is_none(), "{key} {id} appears twice");
        }
        Value::Object(map)
    }
    let mut out = state.clone();
    if let Some(benchmarks) = out.get_mut("benchmarks").and_then(Value::as_object_mut) {
        for b in benchmarks.values_mut() {
            b["scorers"] = keyed(&b["scorers"], "scorer_id");
        }
    }
    if let Some(runs) = out.get_mut("runs").and_then(Value::as_array_mut) {
        for r in runs {
            r["outcomes"] = keyed(&r["outcomes"], "item_id");
        }
    }
    if let Some(builds) = out.get_mut("builds").and_then(Value::as_object_mut) {
        builds.values_mut().for_each(sim_builds::without_empty_partial);
    }
    sim_plans::keyed(&mut out);
    out
}

/// One place two states differ.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    /// A JSON Pointer into the state.
    pub path: String,
    pub kind: DifferenceKind,
    pub expected: Value,
    pub actual: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DifferenceKind {
    /// Only the expected state (the fixture) has it.
    OnlyExpected,
    /// Only the actual state (the server) has it.
    OnlyActual,
    /// Both have it, with different values.
    Differs,
}

impl std::fmt::Display for Difference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            DifferenceKind::OnlyExpected => write!(f, "{}: only the fixture has it: {}", self.path, self.expected),
            DifferenceKind::OnlyActual => write!(f, "{}: only the server has it: {}", self.path, self.actual),
            DifferenceKind::Differs => write!(f, "{}: fixture {} but server {}", self.path, self.expected, self.actual),
        }
    }
}

/// Every place `expected` and `actual` differ. Two rules make the sim's and the server's JSON comparable: a null and an
/// absent member are the same (the sim leaves out what the server stores as NULL), and numbers compare by value (152
/// and 152.0 are equal).
pub fn diff(expected: &Value, actual: &Value) -> Vec<Difference> {
    let mut out = Vec::new();
    walk("", expected, actual, &mut out);
    out
}

fn walk(path: &str, expected: &Value, actual: &Value, out: &mut Vec<Difference>) {
    let escape = |k: &str| k.replace('~', "~0").replace('/', "~1");
    match (expected, actual) {
        (Value::Null, Value::Null) => {}
        (Value::Null, _) => out.push(Difference { path: path.into(), kind: DifferenceKind::OnlyActual, expected: Value::Null, actual: actual.clone() }),
        (_, Value::Null) => out.push(Difference { path: path.into(), kind: DifferenceKind::OnlyExpected, expected: expected.clone(), actual: Value::Null }),
        (Value::Object(e), Value::Object(a)) => {
            let keys: BTreeSet<&String> = e.keys().chain(a.keys()).collect();
            for k in keys {
                walk(&format!("{path}/{}", escape(k)), e.get(k).unwrap_or(&Value::Null), a.get(k).unwrap_or(&Value::Null), out);
            }
        }
        (Value::Array(e), Value::Array(a)) => {
            for i in 0..e.len().max(a.len()) {
                walk(&format!("{path}/{i}"), e.get(i).unwrap_or(&Value::Null), a.get(i).unwrap_or(&Value::Null), out);
            }
        }
        (Value::Number(e), Value::Number(a)) if e.as_f64() == a.as_f64() => {}
        _ if expected == actual => {}
        _ => out.push(Difference { path: path.into(), kind: DifferenceKind::Differs, expected: expected.clone(), actual: actual.clone() }),
    }
}

/// Whether `path` (a JSON Pointer) matches `pattern`, where a `*` segment stands for any one segment.
pub fn path_matches(pattern: &str, path: &str) -> bool {
    let (p, q): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), path.split('/').collect());
    p.len() == q.len() && p.iter().zip(&q).all(|(a, b)| *a == "*" || a == b)
}
