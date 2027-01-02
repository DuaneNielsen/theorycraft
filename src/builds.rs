//! Where a benchmark build is kept, and the parts of a benchmark only a build reads (its items, whether the
//! owner chose the inference engine). Storage only: the steps, the criteria and whose turn it is
//! belong to the build tools (src/v2/build.rs, src/v2/review.rs).
//!
//! One row per benchmark. The parts that change together are JSON in that row, and [`LedgerDb::update_build`] reads and
//! writes the row in one transaction, so two callers working on one build do not lose each other's change.
use std::collections::{BTreeMap, BTreeSet, HashSet};

use emcp::JsonSchema;
use emcp::db::{DbResult, DbTx, MigrationTx, Row, Value};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::db::{LedgerDb, TxResult, args};
use crate::models::{LedgerError, LedgerResult, refused};

/// A benchmark's build. Every time is ISO-8601 UTC.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Build {
    /// The build standard, e.g. mvb-v1.
    pub standard: String,
    /// The owner's one line on what the benchmark should measure.
    #[serde(default)]
    pub measures: Option<String>,
    /// The model the pilot CONTROL runs use.
    #[serde(default)]
    pub pilot_model: Option<String>,
    /// The owner's choice of that model, when it was made on a page that said what the runs send. None for any other choice,
    /// also for every one made before the page said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pilot_model_choice: Option<PilotChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<Purpose>,
    /// Criterion id -> its evidence: the fields that criterion asks for, with benchmark_rev, recorded_by and revision.
    #[serde(default)]
    pub evidence: BTreeMap<String, Json>,
    /// Criterion id -> evidence recorded so far for a criterion filled in a part at a time, with its benchmark_rev.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub partial: BTreeMap<String, Json>,
    /// Each time evidence was recorded, oldest first.
    #[serde(default)]
    pub history: Vec<EvidenceRevision>,
    /// Criterion id -> the owner's waiver.
    #[serde(default)]
    pub waivers: BTreeMap<String, Waiver>,
    /// Review queue -> entry id -> the verdict on it.
    #[serde(default)]
    pub reviews: BTreeMap<String, BTreeMap<String, Review>>,
    /// Review queue -> whether the owner handed it to the agent.
    #[serde(default)]
    pub handed: BTreeMap<String, bool>,
    /// What agents asked the owner, oldest first. Only the last can be waiting for an answer.
    #[serde(default)]
    pub questions: Vec<BuildQuestion>,
    #[serde(default)]
    pub writeup: Writeup,
    /// The agent at work on the build, from its last call.
    #[serde(default)]
    pub agent: Option<BuildAgent>,
    /// Set while the agent's calls are refused because its sign-in ended.
    #[serde(default)]
    pub signed_out: Option<SignedOut>,
}

/// The pilot model as its owner chose it, knowing what the runs send and to whom.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PilotChoice {
    /// A server from before this was kept changes only the build's pilot_model, so the choice names its own.
    pub model: String,
    pub by: String,
    pub at: String,
    /// The text the page showed.
    pub notice: String,
}

/// What the build was started for.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Purpose {
    pub question_id: Option<String>,
    pub theory_id: Option<String>,
    /// Whether starting the build put the benchmark in the question; None when no question was named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceRevision {
    pub criterion_id: String,
    pub revision: i64,
    pub by: String,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Waiver {
    pub by: String,
    pub reason: String,
}

/// One problem of an item: the criterion it fails and how bad that is, both named in src/item_criteria.json.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Finding {
    /// The criterion it fails: task_says_enough, accepts_right_answers, rejects_wrong_answers, measures_what_it_says.
    pub criterion: String,
    /// How bad it is: severe, major, minor, nit. Severe and major make the item unfair.
    pub severity: String,
    /// What you saw. For severe and major, which realistic answer goes wrong.
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub verdict: String,
    pub note: Option<String>,
    /// What is wrong with an item, of the check that every item is fair. A verdict from before findings has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Finding>,
    pub by: String,
    /// human or agent.
    pub by_kind: String,
    pub benchmark_rev: String,
    pub at: String,
}

/// Where the write-up stands with the owner. The text itself is the evidence for CONSTRUCT.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Writeup {
    pub accepted: bool,
    /// The change the owner asked for and has not got yet.
    pub pending: Option<WriteupChange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteupChange {
    pub text: String,
    pub by: String,
    pub at: String,
}

/// A decision an agent asked the owner for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildQuestion {
    /// The check that was in hand when it was asked. Once another one is, the question no longer counts.
    pub criterion_id: String,
    pub text: String,
    pub options: Vec<String>,
    /// What picking each option sets, one for one with `options`; empty when picking one sets nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets: Vec<OptionSets>,
    pub by: String,
    pub at: String,
    pub answer: Option<BuildAnswer>,
    /// How the check stood when the owner answered. While it stands so, the answer is not applied yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stood: Option<serde_json::Value>,
    /// The agent left the answered check to the owner (leave_topic).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
}

impl BuildQuestion {
    /// The question as the page and the agent see it.
    pub fn shown(&self) -> serde_json::Value {
        serde_json::json!(Self { stood: None, left: false, ..self.clone() })
    }
}

/// A decision of the owner's that an option of a question stands for. The ledger carries it out when the owner picks the option.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OptionSets {
    /// Scoring setup: the model of the pilot runs. The question then ends with the notice on what those runs send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pilot_model: Option<String>,
    /// Step 7: how results are compared, as in update_benchmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_engine: Option<String>,
    /// Step 7: the smallest effect worth reporting, as in update_benchmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_min: Option<f64>,
    /// With delta_min: absolute (default) or relative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_min_mode: Option<String>,
    /// The write-up: true accepts the draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_writeup: Option<bool>,
    /// Kept for older plugins: the reviews (pilot_audit, dead_items) are the agent's own work already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hand_review: Option<bool>,
}

impl OptionSets {
    /// Nothing is set: an option such as "I will decide later".
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildAnswer {
    pub text: String,
    pub by: String,
    /// human, or agent for one who passed on what the owner said.
    pub by_kind: String,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildAgent {
    pub by: String,
    pub since: String,
    pub last_seen: String,
    pub note: String,
    /// What the agent's own app refused until the person approves it in the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_in_app: Option<AppApproval>,
}

/// An approval the agent's own app wants. It takes the person's word in the app and nothing from the page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppApproval {
    /// The check that was in hand. Once another one is, the approval no longer counts.
    pub criterion_id: String,
    /// The app's name; empty when the agent did not know it.
    pub app: String,
    /// What to approve, in the agent's words.
    pub what: String,
    /// Whose agent it is.
    pub by: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignedOut {
    pub at: String,
    /// Calls refused since then.
    pub refused: i64,
}

/// One item of a benchmark, known before any run of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct BenchmarkItem {
    /// The item's id, the one every run's outcomes use.
    pub item_id: String,
    /// hidden (held back; the score is computed on these) or visible.
    #[schemars(extend("enum" = ["hidden", "visible"]))]
    pub split: String,
    /// What the agent is asked. For a judge-scored benchmark: whoever checks the judge reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// What the judge grades by. For a judge-scored benchmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rubric: Option<String>,
}

/// The items a call sent, tidied; Err is the refusal of a list that cannot be a version's items.
pub(crate) fn read_items(sent: Vec<BenchmarkItem>) -> Result<Vec<BenchmarkItem>, Json> {
    let bad = |reason: String, id: Option<&str>| {
        let mut details = json!({"field": "items"});
        if let Some(id) = id {
            details["item_id"] = json!(id);
        }
        Err(refused("items_invalid", reason, details))
    };
    if sent.is_empty() {
        return bad("items is empty: list every item of this version as {item_id, split}".into(), None);
    }
    let (mut items, mut seen) = (Vec::with_capacity(sent.len()), HashSet::new());
    for x in sent {
        let id = x.item_id.trim();
        if id.is_empty() {
            return bad("every item needs an item_id".into(), None);
        }
        if !seen.insert(id.to_string()) {
            return bad(format!("item {id} is listed twice"), Some(id));
        }
        if !["hidden", "visible"].contains(&x.split.as_str()) {
            return bad(format!("item {id} needs a split: hidden or visible"), Some(id));
        }
        let text = |t: Option<String>| t.filter(|t| !t.trim().is_empty());
        items.push(BenchmarkItem { item_id: id.to_string(), task: text(x.task), rubric: text(x.rubric), split: x.split });
    }
    Ok(items)
}

/// What an answer says of a list of items.
pub(crate) fn item_count(items: &[BenchmarkItem]) -> Json {
    json!({"total": items.len(), "hidden": items.iter().filter(|i| i.split == "hidden").count()})
}

/// Migration 23: benchmark builds, and the build's own columns on benchmarks. SQLite and PostgreSQL alike.
pub(crate) fn benchmark_builds(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS benchmark_builds (
            benchmark_id TEXT PRIMARY KEY,
            standard TEXT NOT NULL,
            measures TEXT,
            pilot_model TEXT,
            purpose_json TEXT,
            evidence_json TEXT NOT NULL,
            partial_json TEXT NOT NULL,
            history_json TEXT NOT NULL,
            waivers_json TEXT NOT NULL,
            reviews_json TEXT NOT NULL,
            handed_json TEXT NOT NULL,
            writeup_json TEXT NOT NULL,
            agent_json TEXT,
            signed_out_json TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.add_column_if_missing("benchmarks", "items_json", "TEXT")?;
    tx.add_column_if_missing("benchmarks", "inference_engine_chosen", "INTEGER NOT NULL DEFAULT 0")?;
    Ok(())
}

/// Migration 40: the output of an outcome, which the judge check samples.
pub(crate) fn outcome_output(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("outcomes", "output", "TEXT")?;
    Ok(())
}

/// Migration 43: what agents asked the owner of a build. Expand-only: a server from before it leaves the column alone.
pub(crate) fn build_questions(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("benchmark_builds", "questions_json", "TEXT NOT NULL DEFAULT '[]'")?;
    Ok(())
}

/// Migration 49: the owner's choice of the pilot model. Expand-only: a server from before it leaves the column alone.
pub(crate) fn pilot_model_choice(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("benchmark_builds", "pilot_model_choice_json", "TEXT")?;
    Ok(())
}

const COLUMNS: &str = "benchmark_id, standard, measures, pilot_model, purpose_json, evidence_json, partial_json, history_json, \
    waivers_json, reviews_json, handed_json, writeup_json, agent_json, signed_out_json, questions_json, pilot_model_choice_json";

fn json_of<T: Serialize>(v: &T) -> TxResult<String> {
    Ok(serde_json::to_string(v)?)
}

fn opt_json_of<T: Serialize>(v: &Option<T>) -> TxResult<Option<String>> {
    v.as_ref().map(json_of).transpose()
}

fn part<T: DeserializeOwned>(r: &Row, column: &str) -> TxResult<T> {
    Ok(serde_json::from_str(&r.get::<String>(column)?)?)
}

fn opt_part<T: DeserializeOwned>(r: &Row, column: &str) -> TxResult<Option<T>> {
    Ok(r.get::<Option<String>>(column)?.map(|t| serde_json::from_str(&t)).transpose()?)
}

fn build_of(r: &Row) -> TxResult<Build> {
    Ok(Build {
        standard: r.get("standard")?,
        measures: r.get("measures")?,
        pilot_model: r.get("pilot_model")?,
        purpose: opt_part(r, "purpose_json")?,
        evidence: part(r, "evidence_json")?,
        partial: part(r, "partial_json")?,
        history: part(r, "history_json")?,
        waivers: part(r, "waivers_json")?,
        reviews: part(r, "reviews_json")?,
        handed: part(r, "handed_json")?,
        writeup: part(r, "writeup_json")?,
        agent: opt_part(r, "agent_json")?,
        signed_out: opt_part(r, "signed_out_json")?,
        questions: part(r, "questions_json")?,
        pilot_model_choice: opt_part(r, "pilot_model_choice_json")?,
    })
}

fn read(tx: &DbTx, benchmark_id: &str) -> TxResult<Option<Build>> {
    let row = tx.query_optional(&format!("SELECT {COLUMNS} FROM benchmark_builds WHERE benchmark_id = ?"), args![benchmark_id])?;
    row.as_ref().map(build_of).transpose()
}

impl LedgerDb {
    pub fn get_build(&self, benchmark_id: &str) -> LedgerResult<Option<Build>> {
        let row = self.db().query_optional(&format!("SELECT {COLUMNS} FROM benchmark_builds WHERE benchmark_id = ?"), args![benchmark_id])?;
        Ok(row.as_ref().map(build_of).transpose()?)
    }

    /// Every build by its benchmark's id.
    pub fn list_builds(&self) -> LedgerResult<BTreeMap<String, Build>> {
        let rows = self.db().query(&format!("SELECT {COLUMNS} FROM benchmark_builds"), &[])?;
        Ok(rows.iter().map(|r| Ok((r.get("benchmark_id")?, build_of(r)?))).collect::<TxResult<_>>()?)
    }

    /// The ids of the benchmarks that have a build.
    pub fn benchmarks_with_build(&self) -> LedgerResult<BTreeSet<String>> {
        let rows = self.db().query("SELECT benchmark_id FROM benchmark_builds", &[])?;
        Ok(rows.iter().map(|r| r.get("benchmark_id")).collect::<DbResult<_>>()?)
    }

    /// Stores a new build. False, and nothing written, when the benchmark already has one.
    pub fn create_build(&self, benchmark_id: &str, build: &Build) -> LedgerResult<bool> {
        let now = crate::db::now_iso8601();
        self.tx(|tx| {
            let marks = ["?"; 18].join(", ");
            let n = tx.execute(
                &format!("INSERT INTO benchmark_builds ({COLUMNS}, created_at, updated_at) VALUES ({marks}) ON CONFLICT(benchmark_id) DO NOTHING"),
                args![
                    benchmark_id,
                    &build.standard,
                    build.measures.as_deref(),
                    build.pilot_model.as_deref(),
                    opt_json_of(&build.purpose)?,
                    json_of(&build.evidence)?,
                    json_of(&build.partial)?,
                    json_of(&build.history)?,
                    json_of(&build.waivers)?,
                    json_of(&build.reviews)?,
                    json_of(&build.handed)?,
                    json_of(&build.writeup)?,
                    opt_json_of(&build.agent)?,
                    opt_json_of(&build.signed_out)?,
                    json_of(&build.questions)?,
                    opt_json_of(&build.pilot_model_choice)?,
                    &now,
                    &now,
                ],
            )?;
            Ok(n == 1)
        })
    }

    /// Changes a build: `change` gets it as it is now, and what it leaves is stored in the same transaction. An error from
    /// `change` stores nothing. NotFound when the benchmark has no build. `change` may run again if another writer got in
    /// first, so it must only touch the build it is given.
    pub fn update_build<T>(&self, benchmark_id: &str, mut change: impl FnMut(&mut Build) -> LedgerResult<T>) -> LedgerResult<T> {
        let now = crate::db::now_iso8601();
        self.tx(|tx| {
            let mut build = read(tx, benchmark_id)?.ok_or_else(|| LedgerError::NotFound(format!("no build for {benchmark_id}")))?;
            let out = change(&mut build)?;
            tx.execute(
                "UPDATE benchmark_builds SET standard = ?, measures = ?, pilot_model = ?, purpose_json = ?, evidence_json = ?,
                    partial_json = ?, history_json = ?, waivers_json = ?, reviews_json = ?, handed_json = ?, writeup_json = ?,
                    agent_json = ?, signed_out_json = ?, questions_json = ?, pilot_model_choice_json = ?,
                    updated_at = ?
                 WHERE benchmark_id = ?",
                args![
                    &build.standard,
                    build.measures.as_deref(),
                    build.pilot_model.as_deref(),
                    opt_json_of(&build.purpose)?,
                    json_of(&build.evidence)?,
                    json_of(&build.partial)?,
                    json_of(&build.history)?,
                    json_of(&build.waivers)?,
                    json_of(&build.reviews)?,
                    json_of(&build.handed)?,
                    json_of(&build.writeup)?,
                    opt_json_of(&build.agent)?,
                    opt_json_of(&build.signed_out)?,
                    json_of(&build.questions)?,
                    opt_json_of(&build.pilot_model_choice)?,
                    &now,
                    benchmark_id,
                ],
            )?;
            Ok(out)
        })
    }

    /// The items a benchmark was given before any run of it, in their order; empty when it has none.
    pub fn benchmark_items(&self, benchmark_id: &str) -> LedgerResult<Vec<BenchmarkItem>> {
        let row = self.db().query_optional("SELECT items_json FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id])?;
        Ok(row.map(|r| opt_part(&r, "items_json")).transpose()?.flatten().unwrap_or_default())
    }

    pub fn set_benchmark_items(&self, benchmark_id: &str, items: &[BenchmarkItem]) -> LedgerResult<()> {
        let json = serde_json::to_string(items)?;
        self.db().execute("UPDATE benchmarks SET items_json = ? WHERE benchmark_id = ?", args![json, benchmark_id])?;
        Ok(())
    }

    /// Whether the owner chose the inference engine, so that it is not just the default.
    pub fn inference_engine_chosen(&self, benchmark_id: &str) -> LedgerResult<bool> {
        let row = self.db().query_optional("SELECT inference_engine_chosen FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id])?;
        Ok(row.map(|r| r.get::<i64>(0)).transpose()?.is_some_and(|n| n != 0))
    }

    pub fn set_inference_engine_chosen(&self, benchmark_id: &str, chosen: bool) -> LedgerResult<()> {
        self.db().execute("UPDATE benchmarks SET inference_engine_chosen = ? WHERE benchmark_id = ?", args![i64::from(chosen), benchmark_id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ledger from before builds (journal at 22) gains the new tables and columns at open and keeps what it had.
    #[test]
    fn an_existing_ledger_gains_the_build_storage_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite");
        {
            let old = emcp::db::Db::open_sqlite(&path, std::time::Duration::from_secs(5)).unwrap();
            old.migrate(&crate::db::MIGRATIONS[..22]).unwrap();
            assert!(old.query("SELECT items_json FROM benchmarks", &[]).is_err(), "the old schema has no items");
            old.execute(
                "INSERT INTO benchmarks (benchmark_id, type, current_version, status, official_scorer, created_at, updated_at)
                 VALUES ('promql', 'custom', 'v1', 'active', 'jeffreys_net_bits', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                &[],
            )
            .unwrap();
        }
        let ledger = LedgerDb::open(&path).unwrap();
        assert_eq!(ledger.get_benchmark("promql").unwrap().unwrap().current_version, "v1");
        assert_eq!(ledger.benchmark_items("promql").unwrap(), []);
        assert!(!ledger.inference_engine_chosen("promql").unwrap());
        assert_eq!(ledger.get_build("promql").unwrap(), None);
        assert_eq!(ledger.run_progress("run-1").unwrap(), None);
        assert!(ledger.create_build("promql", &Build { standard: "mvb-v1".into(), ..Build::default() }).unwrap());
    }
}
