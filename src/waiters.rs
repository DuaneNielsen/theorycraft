//! Whether an agent listens for the owner of a benchmark build. The plugin's wait command keeps an event stream open that
//! names the benchmark (src/v2/events.rs): the open stream is its heartbeat. It is kept in the database, because the build
//! may be read from another copy of the server than the one that holds the stream. Listening is not working on the build:
//! nothing here touches the build itself.
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use emcp::db::{DbResult, MigrationTx, Value};
use serde_json::{Value as Json, json};

use crate::build_standard::{BuildState, quiet};
use crate::db::{LedgerDb, args};
use crate::inbox::CONNECT;
use crate::models::LedgerResult;
use crate::service::{LOCAL_USER, LedgerService};

/// A waiter is gone once nothing was heard of it for this many minutes. A step that became the owner's gets as long before
/// it is said that nobody listens, because the agent is still starting its waiter.
const GONE_AFTER: i64 = 2;

/// Migration 45: when a waiter was last heard on a build, and since when the step is the owner's. Expand-only: a table of
/// its own, which a server from before it neither reads nor writes.
pub(crate) fn build_waiters(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute("CREATE TABLE IF NOT EXISTS build_waiters (benchmark_id TEXT PRIMARY KEY, heard_at TEXT, owner_since TEXT)", &[])?;
    Ok(())
}

impl LedgerDb {
    /// Records that a waiter on the build was there at `at`. Writes nothing when one was already heard less than `apart`
    /// before that, and nothing for a benchmark without a build.
    pub fn waiter_heard(&self, benchmark_id: &str, at: DateTime<Utc>, apart: Duration) -> LedgerResult<()> {
        let text = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Secs, true);
        self.db().execute(
            "INSERT INTO build_waiters (benchmark_id, heard_at) SELECT benchmark_id, ? FROM benchmark_builds WHERE benchmark_id = ?
             ON CONFLICT(benchmark_id) DO UPDATE SET heard_at = excluded.heard_at
             WHERE build_waiters.heard_at IS NULL OR build_waiters.heard_at < ?",
            args![text(at), benchmark_id, text(at - apart)],
        )?;
        Ok(())
    }

    /// When a waiter was last heard on the build, and since when its step is the owner's.
    fn waiter(&self, benchmark_id: &str) -> LedgerResult<(Option<String>, Option<String>)> {
        let row = self.db().query_optional("SELECT heard_at, owner_since FROM build_waiters WHERE benchmark_id = ?", args![benchmark_id])?;
        Ok(row.map(|r| DbResult::Ok((r.get("heard_at")?, r.get("owner_since")?))).transpose()?.unwrap_or_default())
    }
}

impl LedgerService {
    /// Keeps since when the build's step is the owner's: from the last change of the build when it has just become so.
    /// Called with the state after a change, and at a read: a step becomes the owner's with time alone as well.
    pub fn note_turn(&self, state: &BuildState) -> LedgerResult<()> {
        let (id, owners) = (state.bench.id.as_str(), state.waits_for_owner());
        if owners == self.db.waiter(id)?.1.is_some() {
            return Ok(());
        }
        if owners {
            self.db.db().execute(
                "INSERT INTO build_waiters (benchmark_id, owner_since) SELECT benchmark_id, updated_at FROM benchmark_builds WHERE benchmark_id = ?
                 ON CONFLICT(benchmark_id) DO UPDATE SET owner_since = excluded.owner_since WHERE build_waiters.owner_since IS NULL",
                args![id],
            )?;
        } else {
            self.db.db().execute("UPDATE build_waiters SET owner_since = NULL WHERE benchmark_id = ?", args![id])?;
        }
        Ok(())
    }

    /// What `now` says of a waiter while the step is the owner's: agent_listening is true, false with the line to paste, or
    /// null while it is too early to say. The owner's own agent, connected for everything of theirs, listens too; it also
    /// picks up a step nobody works on. None on any other step, and when the owner answers in the agent's own app.
    pub fn listening(&self, state: &BuildState, single_user: bool) -> LedgerResult<Option<Json>> {
        let turn = state.turn_now();
        if turn["state"] != "your_turn" && turn["state"] != "no_agent" {
            return Ok(None);
        }
        let owner = if single_user { Some(LOCAL_USER) } else { state.bench.owner.as_deref() };
        if owner.map(|o| self.db.agent_connected(o)).transpose()? == Some(true) {
            return Ok(Some(json!({"agent_listening": true})));
        }
        // what the agent's app wants approved is answered there, and a line to paste here would not help
        if turn["state"] == "no_agent" || turn["waits_in_app"].is_string() {
            return Ok(None);
        }
        let id = &state.bench.id;
        let (heard_at, owner_since) = self.db.waiter(id)?;
        let lately = |at: Option<String>| at.is_some_and(|at| !quiet(&at, state.now, GONE_AFTER));
        Ok(Some(if lately(heard_at) {
            json!({"agent_listening": true})
        } else if lately(owner_since) {
            json!({"agent_listening": null})
        } else {
            json!({"agent_listening": false, "paste": CONNECT})
        }))
    }
}
