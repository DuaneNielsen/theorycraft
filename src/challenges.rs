//! Where the challenges to benchmarks are kept: someone says a benchmark is wrong, its owner answers once, and a new version
//! can say which ones it fixes. Storage only; who may do what is decided in src/v2/challenge.rs. Nothing that scores or
//! ranks reads this table.
use std::collections::{BTreeSet, HashMap};

use emcp::db::{DbResult, DbTx, MigrationTx, Row, Value};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::db::{LedgerDb, TxResult, args, now_iso8601, number_taken};
use crate::models::{LedgerResult, refused};
use crate::service::display_name;

/// What a challenge is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum About {
    Benchmark,
    Item,
    Grader,
}

impl About {
    fn as_str(self) -> &'static str {
        match self {
            Self::Benchmark => "benchmark",
            Self::Item => "item",
            Self::Grader => "grader",
        }
    }
}

/// Where a challenge stands. Only an open one can be answered or withdrawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Open,
    Accepted,
    NotAccepted,
    Withdrawn,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Accepted => "accepted",
            Self::NotAccepted => "not_accepted",
            Self::Withdrawn => "withdrawn",
        }
    }
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct ChallengeBenchmarkReq {
    /// The benchmark.
    pub benchmark_id: String,
    /// What is wrong, in one line.
    pub title: String,
    /// What is wrong and how you know, written for someone who has seen nothing else.
    pub text: String,
    /// What it is about: the whole benchmark, one item (name it in item_id), or the grader.
    pub about: About,
    /// The item it is about. Required when about is item, and not kept otherwise.
    pub item_id: Option<String>,
    /// The version it is about. Default: the current one.
    pub benchmark_rev: Option<String>,
    /// A link that shows it: http or https.
    pub evidence_url: Option<String>,
}

/// One challenge. Every time is ISO-8601 UTC.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Challenge {
    pub challenge_id: String,
    pub benchmark_id: String,
    pub benchmark_rev: String,
    pub about: String,
    pub item_id: Option<String>,
    pub title: String,
    pub text: String,
    pub evidence_url: Option<String>,
    pub status: String,
    pub raised_by: String,
    pub raised_at: String,
    pub answer: Option<String>,
    #[serde(skip)]
    pub answered_by: Option<String>,
    pub answered_at: Option<String>,
    pub fixed_in_rev: Option<String>,
}

impl Challenge {
    /// The challenge as every read shows it, with the people's display names.
    pub fn view(&self, names: &HashMap<String, String>) -> Json {
        let mut out = json!(self);
        out["raised_by_name"] = json!(display_name(names, &self.raised_by));
        out["answered_by_name"] = json!(self.answered_by.as_deref().map(|id| display_name(names, id)));
        out
    }

    pub fn is_open(&self) -> bool {
        self.status == Status::Open.as_str()
    }
}

/// Migration 44: the challenges to benchmarks. Expand-only: a table of its own, which a server from before it neither reads
/// nor writes.
pub(crate) fn benchmark_challenges(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS benchmark_challenges (
            challenge_id TEXT PRIMARY KEY,
            seq INTEGER NOT NULL UNIQUE,
            benchmark_id TEXT NOT NULL,
            benchmark_rev TEXT NOT NULL,
            about TEXT NOT NULL,
            item_id TEXT,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            evidence_url TEXT,
            status TEXT NOT NULL,
            raised_by TEXT NOT NULL,
            raised_at TEXT NOT NULL,
            answer TEXT,
            answered_by TEXT,
            answered_at TEXT,
            withdrawn_at TEXT,
            fixed_in_rev TEXT
        )",
        &[],
    )?;
    tx.execute("CREATE INDEX IF NOT EXISTS idx_benchmark_challenges ON benchmark_challenges (benchmark_id, status)", &[])?;
    Ok(())
}

const COLUMNS: &str = "challenge_id, benchmark_id, benchmark_rev, about, item_id, title, body, evidence_url, status, \
    raised_by, raised_at, answer, answered_by, answered_at, fixed_in_rev";

fn challenge_row(r: &Row) -> DbResult<Challenge> {
    Ok(Challenge {
        challenge_id: r.get(0)?,
        benchmark_id: r.get(1)?,
        benchmark_rev: r.get(2)?,
        about: r.get(3)?,
        item_id: r.get(4)?,
        title: r.get(5)?,
        text: r.get(6)?,
        evidence_url: r.get(7)?,
        status: r.get(8)?,
        raised_by: r.get(9)?,
        raised_at: r.get(10)?,
        answer: r.get(11)?,
        answered_by: r.get(12)?,
        answered_at: r.get(13)?,
        fixed_in_rev: r.get(14)?,
    })
}

fn read(tx: &DbTx, challenge_id: &str) -> DbResult<Option<Challenge>> {
    let row = tx.query_optional(&format!("SELECT {COLUMNS} FROM benchmark_challenges WHERE challenge_id = ?"), args![challenge_id])?;
    row.map(|r| challenge_row(&r)).transpose()
}

/// The challenges a new version of `benchmark_id` says it fixes, or the refusal of a list that cannot be right.
pub(crate) fn read_fixes(tx: &DbTx, benchmark_id: &str, ids: &[String]) -> DbResult<Result<Vec<Challenge>, Json>> {
    let (mut seen, mut fixes) = (BTreeSet::new(), Vec::new());
    for id in ids.iter().filter(|id| seen.insert(id.as_str())) {
        let Some(c) = read(tx, id)?.filter(|c| c.benchmark_id == benchmark_id) else {
            return Ok(Err(refused(
                "unknown_challenge",
                format!("{id} is not a challenge to {benchmark_id}"),
                json!({"challenge_id": id, "benchmark_id": benchmark_id}),
            )));
        };
        if let Some(rev) = &c.fixed_in_rev {
            return Ok(Err(refused("challenge_closed", format!("{id} is already fixed in {rev}"), json!({"challenge_id": id, "fixed_in_rev": rev}))));
        }
        fixes.push(c);
    }
    Ok(Ok(fixes))
}

pub(crate) fn mark_fixed(tx: &mut DbTx, fixes: &[Challenge], version: &str) -> DbResult<()> {
    for c in fixes {
        tx.execute("UPDATE benchmark_challenges SET fixed_in_rev = ? WHERE challenge_id = ?", args![version, &c.challenge_id])?;
    }
    Ok(())
}

impl LedgerDb {
    /// Stores a challenge to `rev` of the benchmark `c` names. Ids count up: CH-1, CH-2, ...
    pub fn add_challenge(&self, rev: &str, c: &ChallengeBenchmarkReq, raised_by: &str) -> LedgerResult<Challenge> {
        let now = now_iso8601();
        self.tx(|tx| {
            let seq: i64 = tx.query_one("SELECT COALESCE(MAX(seq), 0) + 1 FROM benchmark_challenges", &[])?.get(0)?;
            let id = format!("CH-{seq}");
            tx.execute(
                "INSERT INTO benchmark_challenges
                    (challenge_id, seq, benchmark_id, benchmark_rev, about, item_id, title, body, evidence_url, status, raised_by, raised_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'open', ?, ?)",
                args![&id, seq, &c.benchmark_id, rev, c.about.as_str(), c.item_id.as_deref(), &c.title, &c.text, c.evidence_url.as_deref(), raised_by, &now],
            )
            .map_err(number_taken)?;
            Ok(read(tx, &id)?.expect("just written"))
        })
    }

    pub fn get_challenge(&self, challenge_id: &str) -> LedgerResult<Option<Challenge>> {
        let row = self.db().query_optional(&format!("SELECT {COLUMNS} FROM benchmark_challenges WHERE challenge_id = ?"), args![challenge_id])?;
        Ok(row.map(|r| challenge_row(&r)).transpose()?)
    }

    /// Challenges, newest first.
    pub fn list_challenges(&self, benchmark_id: Option<&str>, status: Option<Status>) -> LedgerResult<Vec<Challenge>> {
        let status = status.map(Status::as_str);
        let rows = self.db().query(
            &format!("SELECT {COLUMNS} FROM benchmark_challenges WHERE (? OR benchmark_id = ?) AND (? OR status = ?) ORDER BY seq DESC"),
            args![benchmark_id.is_none(), benchmark_id.unwrap_or_default(), status.is_none(), status.unwrap_or_default()],
        )?;
        Ok(rows.iter().map(challenge_row).collect::<DbResult<_>>()?)
    }

    /// How many challenges are open on each benchmark that has any.
    pub fn open_challenges(&self) -> LedgerResult<HashMap<String, i64>> {
        let rows = self.db().query("SELECT benchmark_id, COUNT(*) FROM benchmark_challenges WHERE status = 'open' GROUP BY benchmark_id", &[])?;
        Ok(rows.iter().map(|r| Ok((r.get(0)?, r.get(1)?))).collect::<DbResult<_>>()?)
    }

    /// Gives an open challenge its owner's answer. None when it was not open any more.
    pub fn answer_challenge(&self, challenge_id: &str, accepted: bool, answer: &str, by: &str) -> LedgerResult<Option<Challenge>> {
        let status = if accepted { Status::Accepted } else { Status::NotAccepted };
        let now = now_iso8601();
        self.close(challenge_id, |tx| {
            tx.execute(
                "UPDATE benchmark_challenges SET status = ?, answer = ?, answered_by = ?, answered_at = ? WHERE challenge_id = ? AND status = 'open'",
                args![status.as_str(), answer, by, &now, challenge_id],
            )
        })
    }

    /// Withdraws an open challenge. None when it was not open any more.
    pub fn withdraw_challenge(&self, challenge_id: &str) -> LedgerResult<Option<Challenge>> {
        let now = now_iso8601();
        self.close(challenge_id, |tx| {
            tx.execute(
                "UPDATE benchmark_challenges SET status = 'withdrawn', withdrawn_at = ? WHERE challenge_id = ? AND status = 'open'",
                args![&now, challenge_id],
            )
        })
    }

    fn close(&self, challenge_id: &str, mut update: impl FnMut(&mut DbTx) -> DbResult<u64>) -> LedgerResult<Option<Challenge>> {
        self.tx(|tx| -> TxResult<_> { Ok(if update(tx)? == 0 { None } else { read(tx, challenge_id)? }) })
    }

    /// Whether `rev` of the benchmark is known to have the item: it is on the benchmark's list, or a run of that version
    /// answered it.
    pub fn has_item(&self, benchmark_id: &str, rev: &str, item_id: &str) -> LedgerResult<bool> {
        if self.benchmark_items(benchmark_id)?.iter().any(|i| i.item_id == item_id) {
            return Ok(true);
        }
        let row = self.db().query_optional(
            "SELECT 1 FROM outcomes o JOIN runs r ON r.run_id = o.run_id
             WHERE r.benchmark_id = ? AND r.benchmark_rev = ? AND o.item_id = ? LIMIT 1",
            args![benchmark_id, rev, item_id],
        )?;
        Ok(row.is_some())
    }
}
