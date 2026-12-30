//! What waits for a person's agent, by topic, and the conversation between the two in the app. A topic is a benchmark, a
//! question or `general`. What waits is worked out from the ledger on every read, so nothing has to be ticked off and
//! nothing is lost while no agent is there. Kept here are only the messages, which worker holds a topic with what it had
//! seen when it last took it, and when the person's agent was last heard listening (src/v2/me.rs).
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use emcp::db::{DbResult, MigrationTx, Row, Value};
use serde::Serialize;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use crate::build_standard::quiet;
use crate::challenges::Status;
use crate::db::{LedgerDb, args, now_iso8601, number_taken};
use crate::models::{LedgerError, LedgerResult, refused};
use crate::service::LedgerService;

/// The one line a person pastes into their agent, whatever the topic.
pub const CONNECT: &str = "Connect to Theorycraft and look after my work there.";
/// The agent is gone once nothing was heard of its waiting command for this many minutes.
const GONE_AFTER: i64 = 2;

const CARRY_ON: &str = "After each task call the tool in read_next again and do the next one. Stop only when the turn is the owner's, or the step waits for runs or for something else you cannot do; then say on the page what it waits for, and report in one sentence. A plan or a build you started is not done when it exists. When you lack something only the owner can give, such as a sign-in or the right to push, say on the page what is missing and stop: do not look for another way in.";
const NOT_YOURS: &str = "These are the person's to decide: accepting a write-up, choosing the pilot model, waiving a check, launching a wave, certifying a run, answering a challenge. When a message asks for one of them in so many words (\"certify her two runs\"), it is decided: make the call. When none does, say what you found and what you recommend, and leave it to them.";
const ACT: &str = "Act on each topic marked new: start a worker when worker is null; send yours a message when you started it, also when you think it is still at work; start a new one with replace: true when it is gone. Leave the others: their worker has seen everything.";
const NOTHING_NEW: &str = "Nothing new: the worker of each topic has seen everything on it. Keep your waiting command running.";
const NOTHING: &str = "Nothing waits for you. Keep your waiting command running.";

/// Migration 47: the messages, the workers of topics and the listening agents. Expand-only: tables of their own, which a
/// server from before them neither reads nor writes.
pub(crate) fn inbox(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS app_messages (
            message_id TEXT PRIMARY KEY,
            seq INTEGER NOT NULL UNIQUE,
            person TEXT NOT NULL,
            topic TEXT NOT NULL,
            sender TEXT NOT NULL,
            body TEXT NOT NULL,
            answers TEXT,
            answered_at TEXT,
            sent_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.execute("CREATE INDEX IF NOT EXISTS idx_app_messages ON app_messages (person, topic, seq)", &[])?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS topic_workers (
            person TEXT NOT NULL,
            topic TEXT NOT NULL,
            worker TEXT NOT NULL,
            taken_at TEXT NOT NULL,
            seen TEXT NOT NULL,
            seen_quiet TEXT,
            PRIMARY KEY (person, topic)
        )",
        &[],
    )?;
    tx.execute("CREATE TABLE IF NOT EXISTS agent_listeners (person TEXT PRIMARY KEY, heard_at TEXT NOT NULL)", &[])?;
    tx.execute("CREATE TABLE IF NOT EXISTS listen_keys (person TEXT PRIMARY KEY, listen_key TEXT NOT NULL UNIQUE)", &[])?;
    Ok(())
}

/// Whose inbox it is.
#[derive(Debug, Clone)]
pub struct Person {
    pub id: String,
    /// Sign-in is off: the one user there is owns everything.
    pub single_user: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    pub message_id: String,
    pub topic: String,
    /// person or agent.
    pub from: String,
    pub text: String,
    /// The message or challenge an agent's message is about.
    pub answers: Option<String>,
    /// Whether an agent has answered a person's message. None for an agent's.
    pub answered: Option<bool>,
    pub at: String,
}

/// One thing that waits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Waiting {
    /// build_task, experiment_task, challenge or message.
    pub kind: &'static str,
    pub id: String,
    pub about: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Topic {
    pub topic: String,
    pub worker: Option<String>,
    /// Something happened that the topic's worker has not seen.
    pub new: bool,
    pub waiting: Vec<Waiting>,
    #[serde(skip)]
    pub taken_at: Option<String>,
}

/// A topic as it stands: what its worker is compared with, and what waits.
#[derive(Default)]
struct Stand {
    /// What others did to it. A worker's own steps are not in it.
    news: String,
    /// Since when its agent is quiet or signed out.
    quiet: Option<String>,
    waiting: Vec<Waiting>,
}

/// What the holder of a topic had seen.
struct Held {
    worker: String,
    taken_at: String,
    seen: String,
    seen_quiet: Option<String>,
}

fn message_row(r: &Row) -> DbResult<Message> {
    let from: String = r.get("sender")?;
    let answered = r.get::<Option<String>>("answered_at")?.is_some();
    Ok(Message {
        message_id: r.get("message_id")?,
        topic: r.get("topic")?,
        text: r.get("body")?,
        answers: r.get("answers")?,
        answered: (from == "person").then_some(answered),
        at: r.get("sent_at")?,
        from,
    })
}

impl LedgerDb {
    /// The conversation of one person with their agent, oldest first; on every topic when none is named.
    pub fn app_messages(&self, person: &str, topic: Option<&str>) -> LedgerResult<Vec<Message>> {
        let rows = self.db().query(
            "SELECT message_id, topic, sender, body, answers, answered_at, sent_at FROM app_messages
             WHERE person = ? AND (? OR topic = ?) ORDER BY seq",
            args![person, topic.is_none(), topic.unwrap_or_default()],
        )?;
        Ok(rows.iter().map(message_row).collect::<DbResult<_>>()?)
    }

    fn planned_questions(&self) -> LedgerResult<BTreeSet<String>> {
        let rows = self.db().query("SELECT question_id FROM experiment_plans", &[])?;
        Ok(rows.iter().map(|r| r.get(0)).collect::<DbResult<_>>()?)
    }

    /// Keeps a message, and marks the message it answers as answered.
    fn add_message(&self, person: &str, topic: &str, sender: &str, text: &str, answers: Option<&str>) -> LedgerResult<String> {
        let now = now_iso8601();
        self.tx(|tx| {
            let seq: i64 = tx.query_one("SELECT COALESCE(MAX(seq), 0) + 1 FROM app_messages", &[])?.get(0)?;
            let id = format!("MSG-{seq}");
            tx.execute(
                "INSERT INTO app_messages (message_id, seq, person, topic, sender, body, answers, sent_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                args![&id, seq, person, topic, sender, text, answers, &now],
            )
            .map_err(number_taken)?;
            if let Some(answers) = answers {
                tx.execute(
                    "UPDATE app_messages SET answered_at = ? WHERE message_id = ? AND person = ? AND sender = 'person' AND answered_at IS NULL",
                    args![&now, answers, person],
                )?;
            }
            Ok(id)
        })
    }

    fn topic_holders(&self, person: &str) -> LedgerResult<BTreeMap<String, Held>> {
        let rows = self.db().query("SELECT topic, worker, taken_at, seen, seen_quiet FROM topic_workers WHERE person = ?", args![person])?;
        let held = |r: &Row| Ok((r.get("topic")?, Held { worker: r.get("worker")?, taken_at: r.get("taken_at")?, seen: r.get("seen")?, seen_quiet: r.get("seen_quiet")? }));
        Ok(rows.iter().map(held).collect::<DbResult<_>>()?)
    }

    /// Gives a topic to a worker, or answers with the one that holds it. Two that ask at once do not both get it.
    fn hold_topic(&self, person: &str, topic: &str, worker: &str, replace: bool, stand: &Stand) -> LedgerResult<Result<Option<String>, String>> {
        let now = now_iso8601();
        self.tx(|tx| {
            let sql = "SELECT worker FROM topic_workers WHERE person = ? AND topic = ?";
            let before: Option<String> = tx.query_optional(sql, args![person, topic])?.map(|r| r.get(0)).transpose()?;
            if let Some(held) = before.as_ref().filter(|held| *held != worker && !replace) {
                return Ok(Err(held.clone()));
            }
            tx.execute(
                "INSERT INTO topic_workers (person, topic, worker, taken_at, seen, seen_quiet) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (person, topic) DO UPDATE SET worker = excluded.worker, taken_at = excluded.taken_at, seen = excluded.seen, seen_quiet = excluded.seen_quiet
                 WHERE ? OR topic_workers.worker = excluded.worker",
                args![person, topic, worker, &now, &stand.news, stand.quiet.as_deref(), replace],
            )?;
            let holder: String = tx.query_one(sql, args![person, topic])?.get(0)?;
            Ok(if holder == worker { Ok(before.filter(|held| held != worker)) } else { Err(holder) })
        })
    }

    /// The key with which the waiting command of the person's agent opens their stream. The command is a program of its own and
    /// has no share in the agent's sign-in. The key says whose stream it is and is good for nothing else.
    fn listen_key(&self, person: &str) -> LedgerResult<String> {
        let sql = "SELECT listen_key FROM listen_keys WHERE person = ?";
        if let Some(row) = self.db().query_optional(sql, args![person])? {
            return Ok(row.get(0)?);
        }
        let key = format!("listen-{}", uuid::Uuid::new_v4().simple());
        self.db().execute("INSERT INTO listen_keys (person, listen_key) VALUES (?, ?) ON CONFLICT (person) DO NOTHING", args![person, &key])?;
        Ok(self.db().query_one(sql, args![person])?.get(0)?)
    }

    /// Whose key it is.
    pub fn listener(&self, key: &str) -> LedgerResult<Option<String>> {
        let row = self.db().query_optional("SELECT person FROM listen_keys WHERE listen_key = ?", args![key])?;
        Ok(row.map(|r| r.get(0)).transpose()?)
    }

    /// Records that the person's agent was listening at `at`. Writes nothing when it was heard less than `apart` before that.
    pub fn agent_heard(&self, person: &str, at: DateTime<Utc>, apart: Duration) -> LedgerResult<()> {
        let text = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Secs, true);
        self.db().execute(
            "INSERT INTO agent_listeners (person, heard_at) VALUES (?, ?)
             ON CONFLICT (person) DO UPDATE SET heard_at = excluded.heard_at WHERE agent_listeners.heard_at < ?",
            args![person, text(at), text(at - apart)],
        )?;
        Ok(())
    }

    /// Whether the person's agent listens for everything of theirs.
    pub fn agent_connected(&self, person: &str) -> LedgerResult<bool> {
        let row = self.db().query_optional("SELECT heard_at FROM agent_listeners WHERE person = ?", args![person])?;
        let heard: Option<String> = row.map(|r| r.get(0)).transpose()?;
        Ok(heard.is_some_and(|at| !quiet(&at, crate::clock::now(), GONE_AFTER)))
    }
}

/// The benchmark or question a topic names.
fn named(topic: &str) -> Option<(&str, &str)> {
    topic.split_once(':').filter(|(kind, id)| matches!(*kind, "benchmark" | "question") && !id.is_empty())
}

impl LedgerService {
    fn topic_known(&self, topic: &str) -> LedgerResult<()> {
        let known = match named(topic) {
            Some(("benchmark", id)) => self.db.get_benchmark(id)?.is_some(),
            Some((_, id)) => self.db.question_owner(id)?.is_some(),
            None => topic == "general",
        };
        if known { Ok(()) } else { Err(LedgerError::NotFound(format!("unknown topic: {topic}. A topic is benchmark:ID, question:ID or general."))) }
    }

    /// The topic as it stands for `p`. `said` is their conversation on it. What waits on a benchmark or a question is its
    /// owner's.
    fn stand(&self, p: &Person, topic: &str, said: &[Message], mine: bool) -> LedgerResult<Stand> {
        let (mut waiting, mut quiet_since) = (Vec::new(), None);
        let theirs: Vec<&Message> = said.iter().filter(|m| m.answered.is_some()).collect();
        let mut news = vec![json!(theirs.iter().map(|m| &m.message_id).collect::<Vec<_>>())];
        match named(topic).filter(|_| mine) {
            Some(("benchmark", id)) => {
                if self.db.get_build(id)?.is_some()
                    && let Some(state) = self.build_state(self.build_bench(id, None)?)?
                {
                    let (now, b) = (state.turn_now(), &state.build);
                    if matches!(now["state"].as_str(), Some("agent_working" | "no_agent")) {
                        let mut about = format!("Step {} of 7 is the agent's", now["step_no"]);
                        match now["reason"].as_str() {
                            Some("quiet") => about += &format!("; its agent went quiet at {}", now["last_seen"].as_str().unwrap_or_default()),
                            Some("signed_out") => about += &format!("; its agent was signed out at {}", now["since"].as_str().unwrap_or_default()),
                            _ => {}
                        }
                        quiet_since = now["last_seen"].as_str().or(now["since"].as_str().filter(|_| now["reason"] == "signed_out")).map(str::to_owned);
                        waiting.push(Waiting { kind: "build_task", id: id.into(), about });
                    }
                    let by_person: Vec<Json> = b
                        .reviews
                        .iter()
                        .flat_map(|(queue, entries)| entries.iter().filter(|(_, r)| r.by_kind == "human").map(move |(entry, r)| json!([queue, entry, r.verdict, r.note])))
                        .collect();
                    news.push(json!([b.writeup.accepted, b.writeup.pending, b.pilot_model, b.waivers, by_person, b.handed, b.questions.iter().map(|q| &q.answer).collect::<Vec<_>>(), state.pilot_runs_in()]));
                }
                let challenges = self.db.list_challenges(Some(id), None)?;
                news.push(challenges.iter().map(|c| json!([c.challenge_id, c.status])).collect());
                for c in challenges.iter().rev().filter(|c| c.is_open() && !said.iter().any(|m| m.answers.as_deref() == Some(&c.challenge_id))) {
                    waiting.push(Waiting { kind: "challenge", id: c.challenge_id.clone(), about: c.title.clone() });
                }
            }
            Some((_, id)) if self.db.has_plan(id)? => {
                let plan = crate::planner::read_plan(&self.db, id, None)?;
                if let Some(step) = crate::plan_brief::waits_for_agent(&plan, (!p.single_user).then_some(p.id.as_str())) {
                    waiting.push(Waiting { kind: "experiment_task", id: id.into(), about: step });
                }
                let answered: Vec<_> = plan.decisions.iter().filter(|d| d.status != "open").map(|d| &d.decision_id).collect();
                // the runs of a step, once they are all in: who records them may be anyone
                let runs_in = |n: &&crate::planner::PlanNodeView| !n.run_targets.is_empty() && n.run_targets.iter().all(|t| t.observed.ok >= t.target_n);
                news.push(json!([answered, plan.nodes.iter().filter(runs_in).map(|n| &n.node_id).collect::<Vec<_>>()]));
            }
            _ => {}
        }
        waiting.extend(theirs.iter().filter(|m| m.answered == Some(false)).map(|m| Waiting { kind: "message", id: m.message_id.clone(), about: m.text.clone() }));
        let news = Sha256::digest(json!(news).to_string()).iter().map(|b| format!("{b:02x}")).collect();
        Ok(Stand { news, quiet: quiet_since, waiting })
    }

    fn owned_topics(&self, p: &Person) -> LedgerResult<Vec<String>> {
        let (questions, benchmarks) = self.db.owned_by(&p.id, p.single_user)?;
        Ok(benchmarks.iter().map(|b| format!("benchmark:{b}")).chain(questions.iter().map(|q| format!("question:{q}"))).collect())
    }

    /// Every topic on which something waits for the person's agent.
    pub fn inbox(&self, p: &Person) -> LedgerResult<Vec<Topic>> {
        let mut said: BTreeMap<String, Vec<Message>> = BTreeMap::new();
        for m in self.db.app_messages(&p.id, None)? {
            said.entry(m.topic.clone()).or_default().push(m);
        }
        let mut held = self.db.topic_holders(&p.id)?;
        // only a build, an open challenge or a plan can wait: most of what a person owns has none
        let builds = self.db.list_builds()?;
        let challenged: BTreeSet<String> = self.db.list_challenges(None, Some(Status::Open))?.into_iter().map(|c| c.benchmark_id).collect();
        let planned = self.db.planned_questions()?;
        let owned = self.owned_topics(p)?;
        let mut mine = owned.clone();
        mine.retain(|t| {
            said.contains_key(t)
                || match named(t) {
                    Some(("benchmark", id)) => builds.contains_key(id) || challenged.contains(id),
                    Some((_, id)) => planned.contains(id),
                    None => false,
                }
        });
        let others: Vec<String> = said.keys().filter(|t| !owned.contains(t)).cloned().collect();
        let mut out = Vec::new();
        for (topic, owned) in mine.into_iter().map(|t| (t, true)).chain(others.into_iter().map(|t| (t, false))) {
            let stand = self.stand(p, &topic, said.get(&topic).map_or(&[], Vec::as_slice), owned)?;
            if stand.waiting.is_empty() {
                continue;
            }
            let held = held.remove(&topic);
            // an agent that is back is no news
            let new = held.as_ref().is_none_or(|h| h.seen != stand.news || stand.quiet.is_some() && h.seen_quiet != stand.quiet);
            let (worker, taken_at) = held.map(|h| (h.worker, h.taken_at)).unzip();
            out.push(Topic { topic, worker, new, waiting: stand.waiting, taken_at });
        }
        Ok(out)
    }

    /// `read_my_inbox`.
    pub fn read_inbox(&self, p: &Person) -> LedgerResult<Json> {
        let topics = self.inbox(p)?;
        let next = if topics.is_empty() { NOTHING } else if topics.iter().any(|t| t.new) { ACT } else { NOTHING_NEW };
        let mut out = json!({"topics": topics, "next": next});
        if !p.single_user {
            out["listen_key"] = json!(self.db.listen_key(&p.id)?);
        }
        Ok(out)
    }

    /// `take_topic`.
    pub fn take_topic(&self, p: &Person, topic: &str, worker: &str, replace: bool) -> LedgerResult<Json> {
        self.topic_known(topic)?;
        let worker = worker.trim();
        if worker.is_empty() {
            return Ok(refused("FIELD_REQUIRED", "worker is empty", json!({"field": "worker"})));
        }
        let said = self.db.app_messages(&p.id, Some(topic))?;
        let mine = self.owned_topics(p)?.iter().any(|t| t == topic);
        // read before the topic is held: what happens in between is news
        let stand = self.stand(p, topic, &said, mine)?;
        let before = match self.db.hold_topic(&p.id, topic, worker, replace, &stand)? {
            Ok(before) => before,
            Err(holder) => {
                return Ok(refused("topic_held", format!("{topic} is held by {holder}. Stop, and tell the coordinator."), json!({"topic": topic, "worker": holder})));
            }
        };
        let read_next = match named(topic) {
            Some(("benchmark", id)) => {
                let tool = if self.db.get_build(id)?.is_some() { "read_benchmark_build" } else { "get_benchmark" };
                json!({"tool": tool, "args": {"benchmark_id": id}})
            }
            Some((_, id)) => {
                let tool = if self.db.has_plan(id)? { "read_experiment_plan" } else { "get_research_question" };
                json!({"tool": tool, "args": {"question_id": id}})
            }
            None => Json::Null,
        };
        let open: Vec<Json> = said.iter().filter(|m| m.answered == Some(false)).map(|m| json!({"message_id": m.message_id, "text": m.text})).collect();
        let mut out = json!({"ok": true, "topic": topic, "worker": worker, "messages": open, "read_next": read_next, "carry_on": CARRY_ON, "not_yours": NOT_YOURS});
        if let Some(before) = before {
            out["taken_over_from"] = json!(before);
        }
        Ok(out)
    }

    /// `reply_in_app`.
    pub fn reply_in_app(&self, p: &Person, topic: &str, text: &str, answers: Option<&str>) -> LedgerResult<Json> {
        self.topic_known(topic)?;
        if text.trim().is_empty() {
            return Ok(refused("FIELD_REQUIRED", "text is empty", json!({"field": "text"})));
        }
        let answers = answers.map(str::trim).filter(|a| !a.is_empty());
        if let Some(id) = answers {
            let message = self.db.app_messages(&p.id, None)?.iter().any(|m| m.message_id == id && m.answered.is_some());
            if !message && self.db.get_challenge(id)?.is_none() {
                return Ok(refused("REFUSED", format!("there is no message or challenge {id}"), json!({"answers": id})));
            }
        }
        let id = self.db.add_message(&p.id, topic, "agent", text, answers)?;
        let still = self.db.app_messages(&p.id, Some(topic))?.iter().filter(|m| m.answered == Some(false)).count();
        Ok(json!({"ok": true, "applied": true, "message_id": id, "topic": topic, "still_waiting": still}))
    }

    /// A person writes to their agent from a page.
    pub fn write_to_agent(&self, p: &Person, topic: &str, text: &str) -> LedgerResult<Json> {
        self.topic_known(topic)?;
        if text.trim().is_empty() {
            return Err(LedgerError::BadRequest("text is empty".into()));
        }
        let id = self.db.add_message(&p.id, topic, "person", text, None)?;
        Ok(json!({"message_id": id, "topic": topic, "waiting": true}))
    }

    /// Whether the person's agent is connected, and how much waits for it.
    pub fn agent_state(&self, p: &Person) -> LedgerResult<Json> {
        let mut out = json!({"connected": self.db.agent_connected(&p.id)?, "topics_waiting": self.inbox(p)?.len()});
        if out["connected"] == false {
            out["paste"] = json!(CONNECT);
        }
        Ok(out)
    }
}
