//! Where the stars on benchmarks and questions are kept: one row per person per benchmark or question. Storage only; the
//! handlers are in src/v2/star.rs. Nothing that scores, ranks or answers reads this table.
use std::collections::HashMap;

use emcp::db::{DbResult, MigrationTx, Value};
use serde_json::{Value as Json, json};

use crate::db::{LedgerDb, args, now_iso8601};
use crate::models::LedgerResult;

/// What a star is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Benchmark,
    Question,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Benchmark => "benchmark",
            Self::Question => "question",
        }
    }
}

/// The stars on the benchmarks or on the questions, as one person sees them.
#[derive(Debug, Default)]
pub struct Stars {
    /// Of each one that has any: how many, and whether one is the viewer's.
    on: HashMap<String, (i64, bool)>,
    signed_in: bool,
}

impl Stars {
    /// How many stars `id` has, and whether one is the viewer's: None for a viewer who is not signed in.
    pub fn of(&self, id: &str) -> (i64, Option<bool>) {
        let (n, mine) = self.on.get(id).copied().unwrap_or_default();
        (n, self.signed_in.then_some(mine))
    }

    /// Writes `stars`, and `starred_by_me` for a viewer who is signed in, into what is said of `id`.
    pub fn show(&self, id: &str, out: &mut Json) {
        let (n, mine) = self.of(id);
        out["stars"] = json!(n);
        if let Some(mine) = mine {
            out["starred_by_me"] = json!(mine);
        }
    }

    /// Puts the most starred first. Rows with as many stars keep the order they had.
    pub fn most_first<T>(&self, rows: &mut [T], id: impl Fn(&T) -> &str) {
        rows.sort_by_key(|row| std::cmp::Reverse(self.of(id(row)).0));
    }
}

/// Migration 46: the stars. Expand-only: a table of its own, which a server from before it neither reads nor writes.
pub(crate) fn stars(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS stars (
            kind TEXT NOT NULL,
            id TEXT NOT NULL,
            starred_by TEXT NOT NULL,
            starred_at TEXT NOT NULL,
            PRIMARY KEY (kind, id, starred_by)
        )",
        &[],
    )?;
    Ok(())
}

impl LedgerDb {
    /// Gives `who`'s star to a benchmark or a question, or takes it back. Answers whether that changed anything; None when
    /// there is no such benchmark or question.
    pub fn set_star(&self, kind: Kind, id: &str, who: &str, starred: bool) -> LedgerResult<Option<bool>> {
        let now = now_iso8601();
        let exists = match kind {
            Kind::Benchmark => "SELECT 1 FROM benchmarks WHERE benchmark_id = ?",
            Kind::Question => "SELECT 1 FROM questions WHERE question_id = ?",
        };
        self.tx(|tx| {
            if tx.query_optional(exists, args![id])?.is_none() {
                return Ok(None);
            }
            let changed = if starred {
                tx.execute(
                    "INSERT INTO stars (kind, id, starred_by, starred_at) VALUES (?, ?, ?, ?) ON CONFLICT (kind, id, starred_by) DO NOTHING",
                    args![kind.as_str(), id, who, &now],
                )?
            } else {
                tx.execute("DELETE FROM stars WHERE kind = ? AND id = ? AND starred_by = ?", args![kind.as_str(), id, who])?
            };
            Ok(Some(changed > 0))
        })
    }

    /// The stars on every benchmark or every question, as `viewer` sees them (None: not signed in).
    pub fn stars(&self, kind: Kind, viewer: Option<&str>) -> LedgerResult<Stars> {
        let rows = self.db().query(
            "SELECT id, COUNT(*), COUNT(CASE WHEN starred_by = ? THEN 1 END) FROM stars WHERE kind = ? GROUP BY id",
            args![viewer.unwrap_or_default(), kind.as_str()],
        )?;
        let on = rows.iter().map(|r| Ok((r.get(0)?, (r.get(1)?, r.get::<i64>(2)? > 0)))).collect::<DbResult<_>>()?;
        Ok(Stars { on, signed_in: viewer.is_some() })
    }
}
