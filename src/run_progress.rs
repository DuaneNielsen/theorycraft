//! Where a run is while it runs: its phase, how many items are done and the outcomes graded so far. Kept apart from the
//! run's own outcomes, because progress counts towards nothing. Storage only: the tools are in src/v2/runs.rs.
use emcp::db::{DbResult, MigrationTx, Value};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::db::{LedgerDb, args};
use crate::models::LedgerResult;

/// A run's last report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunProgress {
    /// Where the run is, in a few words.
    pub phase: String,
    pub items_done: i64,
    /// The outcomes graded so far, as reported: {item_id, split, status}. Emptied when the run ends.
    pub partial: Vec<Json>,
    /// When the run last reported, ISO-8601 UTC.
    pub last_update: String,
    /// Whether the run was recorded on a benchmark whose build was not ready for scored runs; None when not said.
    #[serde(default)]
    pub below_standard: Option<bool>,
}

/// Migration 24: a run's progress. A run that never reported has no row. SQLite and PostgreSQL alike.
pub(crate) fn run_progress(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS run_progress (
            run_id TEXT PRIMARY KEY,
            phase TEXT NOT NULL,
            items_done INTEGER NOT NULL DEFAULT 0,
            partial_json TEXT NOT NULL DEFAULT '[]',
            last_update TEXT NOT NULL,
            below_standard INTEGER
        )",
        &[],
    )?;
    Ok(())
}

impl LedgerDb {
    pub fn run_progress(&self, run_id: &str) -> LedgerResult<Option<RunProgress>> {
        let row = self.db().query_optional(
            "SELECT phase, items_done, partial_json, last_update, below_standard FROM run_progress WHERE run_id = ?",
            args![run_id],
        )?;
        let Some(r) = row else { return Ok(None) };
        Ok(Some(RunProgress {
            phase: r.get(0)?,
            items_done: r.get(1)?,
            partial: serde_json::from_str(&r.get::<String>(2)?)?,
            last_update: r.get(3)?,
            below_standard: r.get::<Option<i64>>(4)?.map(|n| n != 0),
        }))
    }

    /// Stores a run's report over its last one.
    pub fn set_run_progress(&self, run_id: &str, p: &RunProgress) -> LedgerResult<()> {
        self.db().execute(
            "INSERT INTO run_progress (run_id, phase, items_done, partial_json, last_update, below_standard) VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(run_id) DO UPDATE SET phase = excluded.phase, items_done = excluded.items_done,
                partial_json = excluded.partial_json, last_update = excluded.last_update, below_standard = excluded.below_standard",
            args![run_id, &p.phase, p.items_done, serde_json::to_string(&p.partial)?, &p.last_update, p.below_standard.map(i64::from)],
        )?;
        Ok(())
    }
}
