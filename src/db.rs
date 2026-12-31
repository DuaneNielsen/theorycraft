use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use emcp::db::{Db, DbError, DbResult, DbTx, Migration, MigrationTx, Row, Value};
use serde_json::Value as Json;

use crate::challenges::Challenge;
use crate::models::{
    BenchmarkRecord, BenchmarkVersionRecord, CachedScore, DescriptionChange, LedgerError, LedgerResult, OutcomeRecord,
    RunRecord, RunTheoryChange, RunWithOutcomes, ScorerRecord, TheoryLogRecord, TheoryRecord,
};

/// Bind values for one statement, in placeholder order (bare `?`, repeated per use).
macro_rules! args {
    ($($e:expr),* $(,)?) => { &[$(Value::from($e)),*] };
}
pub(crate) use args;

pub fn now_iso8601() -> String {
    let secs = crate::clock::unix_secs();
    // Howard Hinnant civil_from_days algorithm for exact UTC ISO-8601
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// The busy timeout of a ledger a tool or a test opens itself (the framework uses storage.busy_timeout).
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// The ledger's numbered schema migrations, registered with the framework (`AppBuilder::database_migrations`) and run
/// by `LedgerDb::from_db`. Expand-only: blue and green colours may overlap. Step 1 is the schema every ledger had
/// before the journal existed (idempotent on such a file); steps 2-4 are the one-time backfills keyed in
/// `ledger_migrations`, so a ledger that already recorded a key never runs that backfill again. Step 5 gives every
/// ledger the (unread) `theory_benchmarks_retired` table, so a SQLite ledger that has it copies to PostgreSQL. Step 6
/// is the `users` table of display names. Step 7 adds the code paths (a folder or file inside the cited repo).
/// Step 8 adds in-place run rescoring (`run_rescores`). Step 9 backfills `log_gap_score` on all compatible benchmarks.
///
/// Append only: a new step goes last, with a number above the one before it. The journal is compared with this list by
/// position, so a branch that lands second renumbers its step: a step put in front of one a ledger already has stops that
/// ledger from opening.
pub static MIGRATIONS: [Migration; 37] = [
    Migration::new(1, "ledger_schema", ledger_schema),
    Migration::new(2, "legacy_run_stage", backfill_run_stage),
    Migration::new(3, "theory_owners", backfill_theory_owners),
    Migration::new(4, "benchmark_measurement_class", backfill_benchmark_classes),
    Migration::new(5, "theory_benchmarks_retired", retired_theory_benchmarks),
    Migration::new(6, "users", users_table),
    Migration::new(7, "code_paths", code_paths),
    Migration::new(8, "run_rescores", run_rescores_table),
    Migration::new(9, "backfill_log_gap_score", backfill_log_gap_score),
    Migration::new(10, "backfill_log_gap_score_all", backfill_log_gap_score),
    Migration::new(11, "backfill_question_baseline_model", backfill_question_baseline_model),
    Migration::new(12, "backfill_owner_question_links", backfill_owner_question_links),
    Migration::new(13, "experiment_planner_tables", experiment_planner_tables),
    Migration::new(14, "collaboration_tables", collaboration_tables),
    Migration::new(15, "user_identity_links", user_identity_links),
    Migration::new(16, "web_auth_tables", web_auth_tables),
    Migration::new(17, "onboarding_funnel_columns", onboarding_funnel_columns),
    Migration::new(18, "question_reanalyses", question_reanalyses_table),
    Migration::new(19, "planner_node_evidence_and_outcome", planner_node_evidence_and_outcome),
    Migration::new(20, "web_session_picture_url", web_session_picture_url),
    Migration::new(21, "planner_node_completed_via_runner", planner_node_completed_via_runner),
    Migration::new(22, "deleted_questions", deleted_questions_table),
    Migration::new(23, "benchmark_builds", crate::builds::benchmark_builds),
    Migration::new(24, "run_progress", crate::run_progress::run_progress),
    Migration::new(25, "plan_runner_repo", plan_runner_repo),
    Migration::new(29, "plan_positions", crate::planner::plan_positions),
    Migration::new(39, "plan_ids_per_question", plan_ids_per_question),
    Migration::new(40, "outcome_output", crate::builds::outcome_output),
    Migration::new(41, "benchmark_description_changes", benchmark_description_changes_table),
    Migration::new(42, "run_theory_changes", run_theory_changes_table),
    Migration::new(43, "build_questions", crate::builds::build_questions),
    Migration::new(44, "benchmark_challenges", crate::challenges::benchmark_challenges),
    Migration::new(45, "build_waiters", crate::waiters::build_waiters),
    Migration::new(46, "stars", crate::stars::stars),
    Migration::new(47, "inbox", crate::inbox::inbox),
    Migration::new(48, "topics_left", crate::inbox::topics_left),
    Migration::new(49, "pilot_model_choice", crate::builds::pilot_model_choice),
];

/// Migration 42: an append-only history of the changes to a run's theory, each with the theory before it. Expand-only: a
/// table of its own, which a server from before it neither reads nor writes.
fn run_theory_changes_table(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS run_theory_changes (
        run_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        previous_theory_id TEXT,
        theory_id TEXT NOT NULL,
        reason TEXT,
        changed_by TEXT NOT NULL,
        changed_at TEXT NOT NULL,
        PRIMARY KEY (run_id, seq)
    )",
        &[],
    )?;
    Ok(())
}

/// Migration 41: an append-only history of the corrections to a benchmark's description, each with the text it replaced.
/// Expand-only: a table of its own, which a server from before it neither reads nor writes.
fn benchmark_description_changes_table(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS benchmark_description_changes (
        benchmark_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        previous_description TEXT NOT NULL,
        reason TEXT NOT NULL,
        changed_by TEXT NOT NULL,
        changed_at TEXT NOT NULL,
        PRIMARY KEY (benchmark_id, seq)
    )",
        &[],
    )?;
    Ok(())
}

/// Migration 39: a plan's step, target and decision ids belong to its question, so `plan_nodes`, `plan_run_targets` and
/// `plan_decisions` are keyed by question and id. SQLite cannot change a key in place, so each table is made again with
/// its rows copied. A target gets the question of its step; one whose step is gone was left by a deleted question, belongs
/// to no plan and is dropped.
fn plan_ids_per_question(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    if has_column(tx, "plan_run_targets", "question_id")? {
        return Ok(());
    }
    // the targets first: their question is read from the steps while a step id still names one step
    tx.execute(
        "CREATE TABLE plan_run_targets_keyed (
            target_id TEXT NOT NULL,
            question_id TEXT NOT NULL,
            node_id TEXT NOT NULL,
            benchmark_id TEXT NOT NULL,
            benchmark_rev TEXT,
            model TEXT NOT NULL,
            arm TEXT NOT NULL,
            theory_id TEXT,
            stage TEXT NOT NULL,
            instrument TEXT,
            task_subset TEXT,
            target_n INTEGER NOT NULL,
            requires_smoke_gate INTEGER NOT NULL DEFAULT 1,
            requires_canary_gate INTEGER NOT NULL DEFAULT 0,
            position INTEGER,
            PRIMARY KEY (question_id, target_id)
        )",
        &[],
    )?;
    let kept = tx.execute(
        "INSERT INTO plan_run_targets_keyed (target_id, question_id, node_id, benchmark_id, benchmark_rev, model, arm, theory_id, stage,
            instrument, task_subset, target_n, requires_smoke_gate, requires_canary_gate, position)
         SELECT t.target_id, n.question_id, t.node_id, t.benchmark_id, t.benchmark_rev, t.model, t.arm, t.theory_id, t.stage,
            t.instrument, t.task_subset, t.target_n, t.requires_smoke_gate, t.requires_canary_gate, t.position
         FROM plan_run_targets t JOIN plan_nodes n ON n.node_id = t.node_id",
        &[],
    )?;
    let had: i64 = tx.query("SELECT COUNT(*) FROM plan_run_targets", &[])?[0].get(0)?;
    if had != kept as i64 {
        tracing::warn!(dropped = had - kept as i64, "dropped run targets whose step was deleted with its question");
    }
    tx.dialect_sql("DROP TABLE plan_run_targets", "DROP TABLE plan_run_targets")?;
    tx.dialect_sql(
        "ALTER TABLE plan_run_targets_keyed RENAME TO plan_run_targets",
        "ALTER TABLE plan_run_targets_keyed RENAME TO plan_run_targets",
    )?;
    tx.execute("CREATE INDEX IF NOT EXISTS idx_plan_run_targets_node ON plan_run_targets(question_id, node_id)", &[])?;

    tx.execute(
        "CREATE TABLE plan_nodes_keyed (
            node_id TEXT NOT NULL,
            question_id TEXT NOT NULL,
            wave TEXT,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            instructions TEXT,
            status TEXT NOT NULL,
            spec_json TEXT NOT NULL,
            outcome_note TEXT,
            completed_by TEXT,
            completed_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            contributor TEXT,
            last_activity_at TEXT,
            outcome TEXT,
            evidence_json TEXT,
            completed_via_runner INTEGER,
            position INTEGER,
            PRIMARY KEY (question_id, node_id)
        )",
        &[],
    )?;
    tx.execute(
        "INSERT INTO plan_nodes_keyed (node_id, question_id, wave, kind, title, instructions, status, spec_json, outcome_note, completed_by,
            completed_at, created_at, updated_at, contributor, last_activity_at, outcome, evidence_json, completed_via_runner, position)
         SELECT node_id, question_id, wave, kind, title, instructions, status, spec_json, outcome_note, completed_by,
            completed_at, created_at, updated_at, contributor, last_activity_at, outcome, evidence_json, completed_via_runner, position
         FROM plan_nodes",
        &[],
    )?;
    tx.dialect_sql("DROP TABLE plan_nodes", "DROP TABLE plan_nodes")?;
    tx.dialect_sql("ALTER TABLE plan_nodes_keyed RENAME TO plan_nodes", "ALTER TABLE plan_nodes_keyed RENAME TO plan_nodes")?;

    tx.execute(
        "CREATE TABLE plan_decisions_keyed (
            decision_id TEXT NOT NULL,
            question_id TEXT NOT NULL,
            node_id TEXT NOT NULL,
            question_text TEXT NOT NULL,
            options_json TEXT NOT NULL,
            recommended TEXT,
            status TEXT NOT NULL,
            answer_key TEXT,
            answer_note TEXT,
            answered_by TEXT,
            answered_at TEXT,
            created_at TEXT NOT NULL,
            PRIMARY KEY (question_id, decision_id)
        )",
        &[],
    )?;
    tx.execute(
        "INSERT INTO plan_decisions_keyed (decision_id, question_id, node_id, question_text, options_json, recommended, status, answer_key,
            answer_note, answered_by, answered_at, created_at)
         SELECT decision_id, question_id, node_id, question_text, options_json, recommended, status, answer_key,
            answer_note, answered_by, answered_at, created_at
         FROM plan_decisions",
        &[],
    )?;
    tx.dialect_sql("DROP TABLE plan_decisions", "DROP TABLE plan_decisions")?;
    tx.dialect_sql("ALTER TABLE plan_decisions_keyed RENAME TO plan_decisions", "ALTER TABLE plan_decisions_keyed RENAME TO plan_decisions")?;
    Ok(())
}

/// Migration 25: the repo a plan's runners and results are in. Portable SQLite + PostgreSQL DDL.
fn plan_runner_repo(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("experiment_plans", "runner_repo", "TEXT")?;
    Ok(())
}

/// Migration 22: tombstone table for deleted questions (`deleted_questions`).
/// Prevents ID reuse after deletion so historical detached runs (`tags.former_question`) and
/// preserved `question_reanalyses` rows never become ambiguous. Portable SQLite + PostgreSQL DDL.
fn deleted_questions_table(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS deleted_questions (
            question_id TEXT PRIMARY KEY,
            deleted_at TEXT NOT NULL,
            deleted_by TEXT,
            detached_run_count INTEGER NOT NULL,
            preserved_reanalysis_count INTEGER NOT NULL,
            unlinked_theory_count INTEGER NOT NULL,
            unlinked_benchmark_count INTEGER NOT NULL,
            unlinked_repo_count INTEGER NOT NULL
        )",
        &[],
    )?;
    Ok(())
}

/// Migration 21: record whether a `plan_nodes` completion came from a runner token (`1`) or a signed-in
/// non-runner owner session (`0`). Used to verify that runner tokens cannot self-approve PREREG benchmark updates.
fn planner_node_completed_via_runner(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("plan_nodes", "completed_via_runner", "INTEGER")?;
    Ok(())
}

/// Migration 20: optional sanitized HTTPS `picture_url` on `web_sessions`.
/// Portable SQLite + PostgreSQL DDL.
fn web_session_picture_url(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("web_sessions", "picture_url", "TEXT")?;
    Ok(())
}

/// Migration 19: structured `outcome` and verified `evidence_json` columns on `plan_nodes`.
/// Portable SQLite + PostgreSQL DDL.
fn planner_node_evidence_and_outcome(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("plan_nodes", "outcome", "TEXT")?;
    tx.add_column_if_missing("plan_nodes", "evidence_json", "TEXT")?;
    Ok(())
}

/// Migration 18: retrospective re-analyses of existing runs (`question_reanalyses`).
/// Portable SQLite + PostgreSQL DDL. Strictly isolated from `runs`, `run_scores`, and pooled lift.
fn question_reanalyses_table(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS question_reanalyses (
            reanalysis_id TEXT PRIMARY KEY,
            question_id TEXT NOT NULL,
            theory_id TEXT,
            title TEXT NOT NULL,
            method TEXT NOT NULL,
            findings TEXT NOT NULL,
            source_run_ids_json TEXT NOT NULL,
            code_repo TEXT NOT NULL,
            code_commit TEXT NOT NULL,
            code_path TEXT NOT NULL DEFAULT '',
            cost_usd REAL,
            submitted_by TEXT NOT NULL,
            created_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_question_reanalyses_question ON question_reanalyses(question_id, created_at)",
        &[],
    )?;
    Ok(())
}

/// Migration 17: onboarding funnel columns on `users` and `web_sessions`.
/// Portable SQLite + PostgreSQL DDL (`INTEGER NOT NULL DEFAULT 0` for booleans, matching Migration 15/16).
/// Existing users default to `created_via_web = 0` so pre-existing accounts doing their first web sign-in
/// are never counted as `signup_new`.
fn onboarding_funnel_columns(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("users", "created_via_web", "INTEGER NOT NULL DEFAULT 0")?;
    tx.add_column_if_missing("users", "first_web_signin_at", "TEXT")?;
    tx.add_column_if_missing("users", "first_mcp_connected_at", "TEXT")?;
    tx.add_column_if_missing("web_sessions", "is_new_user", "INTEGER NOT NULL DEFAULT 0")?;
    Ok(())
}

/// Migration 16: server-side BFF browser auth state (`web_auth_states`) and session store (`web_sessions`).
/// Portable SQLite + PostgreSQL DDL.
fn web_auth_tables(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS web_auth_states (
            state TEXT PRIMARY KEY,
            pkce_verifier TEXT NOT NULL,
            return_to TEXT NOT NULL,
            expires_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS web_sessions (
            session_id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            oidc_sub TEXT,
            email TEXT,
            email_verified INTEGER,
            display_name TEXT,
            access_token TEXT,
            refresh_token TEXT,
            expires_at TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_web_sessions_expires_at ON web_sessions(expires_at)",
        &[],
    )?;
    Ok(())
}

/// Migration 15: persists OAuth JWT identity links (`oidc_sub`, `email`, `email_verified`) on `users`
/// so API-token callers (`emcp_pat_*`, which carry only `user_id` and no JWT claims) inherit their
/// authoritative Keycloak OIDC link for Forgejo push token provisioning.
fn user_identity_links(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("users", "oidc_sub", "TEXT")?;
    tx.add_column_if_missing("users", "email", "TEXT")?;
    tx.add_column_if_missing("users", "email_verified", "INTEGER")?;
    Ok(())
}

/// Migration 14: multi-user collaboration tables (`question_repos`, `question_papers`),
/// contributor/activity tracking on `plan_nodes`, and immutable `owner` on `theories`.
/// Portable SQLite + PostgreSQL DDL.
fn collaboration_tables(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS question_repos (
            question_id TEXT PRIMARY KEY,
            repo_url TEXT NOT NULL,
            sso_provider TEXT,
            default_branch TEXT NOT NULL DEFAULT 'main',
            last_commit TEXT,
            indexed_at TEXT
        )",
        &[],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS question_papers (
            question_id TEXT NOT NULL,
            paper_id TEXT NOT NULL,
            title TEXT NOT NULL,
            arxiv_url TEXT,
            summary TEXT NOT NULL DEFAULT '',
            methods TEXT NOT NULL DEFAULT '',
            full_text TEXT NOT NULL DEFAULT '',
            cites_json TEXT NOT NULL DEFAULT '[]',
            linked_theory_id TEXT,
            added_by TEXT,
            added_at TEXT NOT NULL,
            commit_sha TEXT,
            PRIMARY KEY (question_id, paper_id)
        )",
        &[],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_question_papers_question ON question_papers(question_id)",
        &[],
    )?;
    tx.add_column_if_missing("plan_nodes", "contributor", "TEXT")?;
    tx.add_column_if_missing("plan_nodes", "last_activity_at", "TEXT")?;
    tx.execute(
        "UPDATE plan_nodes SET last_activity_at = updated_at WHERE last_activity_at IS NULL",
        &[],
    )?;
    tx.execute(
        "UPDATE plan_nodes SET contributor = (
            SELECT created_by FROM experiment_plans WHERE experiment_plans.question_id = plan_nodes.question_id
        ) WHERE contributor IS NULL",
        &[],
    )?;
    tx.add_column_if_missing("theories", "owner", "TEXT")?;
    tx.execute(
        "UPDATE theories SET owner = COALESCE(
            submitted_by,
            (SELECT owner FROM questions WHERE questions.question_id = theories.owner_question_id)
        ) WHERE owner IS NULL",
        &[],
    )?;
    Ok(())
}

/// Migration 13: per-question experiment planner & tracker tables (experiment_plans, plan_nodes,
/// plan_edges, plan_run_targets, plan_decisions). Portable SQLite + PostgreSQL DDL.
fn experiment_planner_tables(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS experiment_plans (
            question_id TEXT PRIMARY KEY,
            playbook TEXT NOT NULL,
            status TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1,
            created_by TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS plan_nodes (
            node_id TEXT PRIMARY KEY,
            question_id TEXT NOT NULL,
            wave TEXT,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            instructions TEXT,
            status TEXT NOT NULL,
            spec_json TEXT NOT NULL,
            outcome_note TEXT,
            completed_by TEXT,
            completed_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_plan_nodes_question ON plan_nodes(question_id)",
        &[],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS plan_edges (
            question_id TEXT NOT NULL,
            from_node_id TEXT NOT NULL,
            to_node_id TEXT NOT NULL,
            edge_kind TEXT NOT NULL,
            PRIMARY KEY (question_id, from_node_id, to_node_id)
        )",
        &[],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS plan_run_targets (
            target_id TEXT PRIMARY KEY,
            node_id TEXT NOT NULL,
            benchmark_id TEXT NOT NULL,
            benchmark_rev TEXT,
            model TEXT NOT NULL,
            arm TEXT NOT NULL,
            theory_id TEXT,
            stage TEXT NOT NULL,
            instrument TEXT,
            task_subset TEXT,
            target_n INTEGER NOT NULL,
            requires_smoke_gate INTEGER NOT NULL DEFAULT 1,
            requires_canary_gate INTEGER NOT NULL DEFAULT 0
        )",
        &[],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_plan_run_targets_node ON plan_run_targets(node_id)",
        &[],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS plan_decisions (
            decision_id TEXT PRIMARY KEY,
            question_id TEXT NOT NULL,
            node_id TEXT NOT NULL,
            question_text TEXT NOT NULL,
            options_json TEXT NOT NULL,
            recommended TEXT,
            status TEXT NOT NULL,
            answer_key TEXT,
            answer_note TEXT,
            answered_by TEXT,
            answered_at TEXT,
            created_at TEXT NOT NULL
        )",
        &[],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_plan_decisions_question ON plan_decisions(question_id)",
        &[],
    )?;
    Ok(())
}

/// Migration 12: ensure every theory with a valid `owner_question_id` has its corresponding
/// `(owner_question_id, theory_id)` link in `question_theories` (fixes theories created via
/// `submit_theory` prior to adding `add_question_theory` in `submit_theory_as`).
fn backfill_owner_question_links(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    let pairs = tx.query(
        "SELECT t.owner_question_id, t.theory_id
         FROM theories t
         JOIN questions q ON q.question_id = t.owner_question_id
         WHERE t.owner_question_id IS NOT NULL AND t.owner_question_id != ''",
        &[],
    )?;
    let mut linked = 0;
    for row in pairs {
        let qid: String = row.get("owner_question_id")?;
        let tid: String = row.get("theory_id")?;
        linked += tx.insert_ignore(
            "question_theories",
            &["question_id", "theory_id"],
            args![qid, tid],
            &["question_id", "theory_id"],
        )?;
    }
    tracing::info!(linked, "backfilled question_theories from theories.owner_question_id");
    Ok(())
}

/// Migration 11: one-time backfill setting `questions.baseline_model` (and `baseline_arm = 'CONTROL'`)
/// for any existing question that has not yet declared a baseline model, picking the model with the most
/// `ok` CONTROL runs across that question's linked benchmarks. Never runs dynamically after this migration.
fn backfill_question_baseline_model(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    let qs = tx.query("SELECT question_id FROM questions WHERE baseline_model IS NULL ORDER BY question_id", &[])?;
    let mut updated = 0;
    for q in qs {
        let qid: String = q.get("question_id")?;
        let top = tx.query_optional(
            "SELECT r.model, COUNT(*) AS n
             FROM runs r
             JOIN question_benchmarks qb ON qb.benchmark_id = r.benchmark_id
             WHERE qb.question_id = ? AND r.arm = 'CONTROL' AND r.status = 'ok'
             GROUP BY r.model
             ORDER BY n DESC, r.model ASC
             LIMIT 1",
            args![qid.clone()],
        )?;
        if let Some(row) = top {
            let model: String = row.get("model")?;
            updated += tx.execute(
                "UPDATE questions SET baseline_arm = 'CONTROL', baseline_model = ? WHERE question_id = ? AND baseline_model IS NULL",
                args![model, qid],
            )?;
        }
    }
    tracing::info!(updated, "backfilled question baseline_model from highest CONTROL run count");
    Ok(())
}

/// Canonical description for the built-in FantasticML `log_gap_score` scorer.
pub const LOG_GAP_DESCRIPTION: &str =
    "Distribution-free Log-Gap / Log-Speedup progress score [0, 1] using benchmark resolution floor (never agent-run SD).";

/// Official scorers that `scorers/log_gap_score.mjs` normalizes onto the 0..1 progress scale.
/// Benchmarks created with one of these official scorers auto-register `log_gap_score` as a secondary scorer.
pub fn supports_log_gap_score(official_scorer: &str) -> bool {
    matches!(
        official_scorer,
        "jeffreys_net_bits"
            | "overall_pass_rate"
            | "hidden_s_test"
            | "oracle_pass_rate"
            | "bpb_weighted_eval"
            | "speedup_eval"
            | "theories_extracted"
            | "lit_discovery_eval"
    )
}

/// Migration 9: backfill `log_gap_score` onto every existing benchmark whose official scorer is supported by
/// `scorers/log_gap_score.mjs`, so every compatible benchmark participates in normalized progress bars,
/// pooled logit lift, and cross-benchmark alignment without manual per-benchmark scorer registration.
/// Expand-only and idempotent: existing `log_gap_score` rows are left untouched.
fn backfill_log_gap_score(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    let rows = tx.query("SELECT benchmark_id, official_scorer FROM benchmarks ORDER BY benchmark_id", &[])?;
    let mut added = 0;
    for row in rows {
        let bid: String = row.get("benchmark_id")?;
        let official: String = row.get("official_scorer")?;
        if !supports_log_gap_score(&official) {
            continue;
        }
        added += tx.insert_ignore(
            "scorers",
            &["benchmark_id", "scorer_id", "direction", "unit", "description", "floor_kind", "floor", "ceiling"],
            args![bid, "log_gap_score", "higher", "log_gap_0_1", LOG_GAP_DESCRIPTION, "fixed", 0.0_f64, 1.0_f64],
            &["benchmark_id", "scorer_id"],
        )?;
    }
    tracing::info!(added, "backfilled log_gap_score onto compatible benchmarks");
    Ok(())
}

/// Migration 8: in-place run rescoring. A run gains `scorer_revision`, and `run_rescores` keeps an append-only history
/// of every prior score, status, benchmark revision and outcome count before outcomes are replaced in place.
/// Expand-only: existing rows keep NULL `scorer_revision` and no history.
fn run_rescores_table(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("runs", "scorer_revision", "TEXT")?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS run_rescores (
        rescore_id TEXT PRIMARY KEY,
        run_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        scorer_revision TEXT NOT NULL,
        reason TEXT NOT NULL,
        rescored_by TEXT,
        rescored_at TEXT NOT NULL,
        previous_scorer_revision TEXT,
        previous_score REAL,
        previous_score_details_json TEXT,
        previous_outcome_count INTEGER NOT NULL,
        previous_status TEXT NOT NULL,
        previous_benchmark_rev TEXT NOT NULL,
        previous_failure_reason TEXT,
        previous_cause TEXT,
        new_outcome_count INTEGER NOT NULL,
        new_status TEXT NOT NULL,
        new_benchmark_rev TEXT NOT NULL
    )",
        &[],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_run_rescores_run ON run_rescores(run_id, seq)",
        &[],
    )?;
    Ok(())
}

/// Migration 7: every code reference is {repo, commit, path?} (docs/submitting-runs.md), so code may live anywhere in
/// any repo. A run gains `code_path`; a benchmark, which named only its repo (`github_repo`), gains `code_commit` and
/// `code_path`. Scorers already had `code_path`. Expand-only: existing rows keep NULL, read as the repo root (and a
/// benchmark with no commit as its repo alone), so every older row stays valid.
fn code_paths(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    for (table, column) in [("runs", "code_path"), ("benchmarks", "code_commit"), ("benchmarks", "code_path")] {
        tx.add_column_if_missing(table, column, "TEXT")?;
    }
    Ok(())
}

/// Migration 6: readable names for user ids. A signed-in caller's display name (its token's `name` claim, else
/// `email`) is recorded when it writes; reads join it and fall back to the id. Nothing here calls the identity provider.
fn users_table(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS users (
        user_id TEXT PRIMARY KEY,
        display_name TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )",
        &[],
    )?;
    Ok(())
}

/// The ledger's tables as first created. Columns added later are in `ADDED_COLUMNS` (an older file lacks them).
pub const TABLES: [&str; 14] = [
    "CREATE TABLE IF NOT EXISTS benchmarks (
        benchmark_id TEXT PRIMARY KEY,
        type TEXT NOT NULL,
        current_version TEXT NOT NULL,
        status TEXT NOT NULL,
        status_reason TEXT NOT NULL DEFAULT '',
        description TEXT NOT NULL DEFAULT '',
        official_scorer TEXT NOT NULL,
        prior_flawed_version TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS benchmark_versions (
        benchmark_id TEXT NOT NULL,
        version TEXT NOT NULL,
        status TEXT NOT NULL,
        parent_version TEXT,
        reason TEXT NOT NULL DEFAULT '',
        created_at TEXT NOT NULL,
        PRIMARY KEY (benchmark_id, version)
    )",
    "CREATE TABLE IF NOT EXISTS scorers (
        benchmark_id TEXT NOT NULL,
        scorer_id TEXT NOT NULL,
        direction TEXT NOT NULL,
        unit TEXT NOT NULL DEFAULT '',
        description TEXT NOT NULL DEFAULT '',
        plugin_path TEXT,
        floor_kind TEXT NOT NULL DEFAULT 'none',
        floor REAL,
        ceiling REAL,
        PRIMARY KEY (benchmark_id, scorer_id)
    )",
    "CREATE TABLE IF NOT EXISTS theories (
        theory_id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        hypothesis TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL DEFAULT 'testing',
        reference_url TEXT NOT NULL DEFAULT '',
        reference_citation TEXT NOT NULL DEFAULT '',
        created_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS questions (
        question_id TEXT PRIMARY KEY,
        title TEXT NOT NULL,
        question TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL DEFAULT 'open',
        created_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS question_benchmarks (
        question_id TEXT NOT NULL,
        benchmark_id TEXT NOT NULL,
        PRIMARY KEY (question_id, benchmark_id)
    )",
    "CREATE TABLE IF NOT EXISTS question_theories (
        question_id TEXT NOT NULL,
        theory_id TEXT NOT NULL,
        PRIMARY KEY (question_id, theory_id)
    )",
    "CREATE TABLE IF NOT EXISTS validity_gates (
        gate_id TEXT PRIMARY KEY,
        record_json TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS theory_logs (
        log_id TEXT PRIMARY KEY,
        theory_id TEXT NOT NULL,
        kind TEXT NOT NULL,
        author TEXT NOT NULL,
        run_ids_json TEXT NOT NULL DEFAULT '[]',
        body TEXT NOT NULL,
        created_at TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS id_sequences (
        name TEXT PRIMARY KEY,
        next_val INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS runs (
        run_id TEXT PRIMARY KEY,
        benchmark_id TEXT NOT NULL,
        benchmark_rev TEXT NOT NULL,
        arm TEXT NOT NULL,
        theory_id TEXT,
        model TEXT NOT NULL,
        wave TEXT,
        status TEXT NOT NULL,
        failure_reason TEXT,
        failure_category TEXT,
        tokens INTEGER NOT NULL DEFAULT 0,
        agent_time_s REAL NOT NULL DEFAULT 0.0,
        paired_control_run_id TEXT,
        evidence_path TEXT,
        tags_json TEXT NOT NULL DEFAULT '{}',
        created_at TEXT NOT NULL,
        completed_at TEXT
    )",
    "CREATE TABLE IF NOT EXISTS outcomes (
        run_id TEXT NOT NULL,
        item_id TEXT NOT NULL,
        split TEXT NOT NULL DEFAULT 'eval',
        category TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL,
        numeric_value REAL,
        weight REAL,
        duration_ms REAL,
        error TEXT,
        PRIMARY KEY (run_id, item_id)
    )",
    "CREATE TABLE IF NOT EXISTS run_scores (
        run_id TEXT NOT NULL,
        scorer_id TEXT NOT NULL,
        plugin_sha256 TEXT NOT NULL,
        value REAL NOT NULL,
        details_json TEXT NOT NULL DEFAULT '{}',
        computed_at TEXT NOT NULL,
        PRIMARY KEY (run_id, scorer_id, plugin_sha256)
    )",
    // One-time data backfills, keyed by name (the keys predate the migration journal).
    "CREATE TABLE IF NOT EXISTS ledger_migrations (name TEXT PRIMARY KEY)",
];

/// Columns added to the tables after they were first created: (table, column, definition). Booleans are in
/// `ADDED_FLAGS`.
const ADDED_COLUMNS: [(&str, &str, &str); 35] = [
    ("benchmarks", "description", "TEXT NOT NULL DEFAULT ''"),
    ("theories", "reference_url", "TEXT NOT NULL DEFAULT ''"),
    ("theories", "reference_citation", "TEXT NOT NULL DEFAULT ''"),
    ("runs", "cause", "TEXT"),
    ("scorers", "floor_kind", "TEXT NOT NULL DEFAULT 'none'"),
    ("scorers", "floor", "REAL"),
    ("scorers", "ceiling", "REAL"),
    ("runs", "analysis_ref", "TEXT"),
    ("runs", "evidence_path", "TEXT"),
    ("benchmarks", "delta_min", "REAL"),
    ("benchmarks", "measurement_class", "TEXT"),
    ("benchmarks", "inference_engine", "TEXT"),
    ("benchmarks", "control_type", "TEXT"),
    ("theories", "scope_json", "TEXT"),
    ("theories", "owner_question_id", "TEXT"),
    ("benchmarks", "delta_min_mode", "TEXT"),
    ("benchmarks", "delta_min_note", "TEXT"),
    ("benchmarks", "delta_min_set_at", "TEXT"),
    // Multi-user: who owns a question or benchmark; who submitted
    // a theory or run.
    ("questions", "owner", "TEXT"),
    ("benchmarks", "owner", "TEXT"),
    ("theories", "submitted_by", "TEXT"),
    ("runs", "submitted_by", "TEXT"),
    // The question owner's baseline (arm, model) and per-benchmark metric (NULL = the official scorer).
    ("questions", "baseline_arm", "TEXT"),
    ("questions", "baseline_model", "TEXT"),
    ("question_benchmarks", "scorer_id", "TEXT"),
    // Where the code lives: a benchmark's GitHub repo, a run's and a scorer's code ref.
    ("benchmarks", "github_repo", "TEXT"),
    ("runs", "code_repo", "TEXT"),
    ("runs", "code_commit", "TEXT"),
    ("scorers", "code_repo", "TEXT"),
    ("scorers", "code_commit", "TEXT"),
    ("scorers", "code_path", "TEXT"),
    // Certification: a run is certified when certified_by is set (by the benchmark owner); uncertified otherwise.
    ("runs", "certified_by", "TEXT"),
    ("runs", "certified_at", "TEXT"),
    ("runs", "certification_note", "TEXT"),
    // A run of someone else's theory: the submitter who reproduced it.
    ("runs", "reproduced_by", "TEXT"),
];

/// Boolean columns added after creation. A SQLite ledger created before the migration journal declares them INTEGER (0/1); new
/// ledgers declare BOOLEAN. Both read back through `flag`.
const ADDED_FLAGS: [(&str, &str); 2] = [("runs", "timed_out"), ("theories", "tool_mediated")];

const INDEXES: [&str; 5] = [
    "CREATE INDEX IF NOT EXISTS idx_outcomes_run_status ON outcomes(run_id, status)",
    "CREATE INDEX IF NOT EXISTS idx_outcomes_item_status ON outcomes(item_id, status)",
    "CREATE INDEX IF NOT EXISTS idx_runs_bench_rev_model ON runs(benchmark_id, benchmark_rev, model, status)",
    "CREATE INDEX IF NOT EXISTS idx_runs_theory ON runs(theory_id)",
    "CREATE INDEX IF NOT EXISTS idx_theory_logs_theory ON theory_logs(theory_id)",
];

/// Whether `table` exists. PostgreSQL answers from information_schema; SQLite has no information_schema, so the
/// probe fails there (a failed statement does not abort a SQLite transaction) and a zero-row select decides.
fn has_table(tx: &DbTx, table: &str) -> DbResult<bool> {
    match tx.query(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = ?",
        args![table],
    ) {
        Ok(rows) => Ok(!rows.is_empty()),
        // Unquoted on purpose: SQLite reads an unknown double-quoted name as a string literal. The names are constants.
        Err(_) => Ok(tx.query(&format!("SELECT 1 FROM {table} LIMIT 0"), &[]).is_ok()),
    }
}

/// Whether `table`.`column` exists (see `has_table` for how each backend answers).
fn has_column(tx: &DbTx, table: &str, column: &str) -> DbResult<bool> {
    match tx.query(
        "SELECT column_name FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = ? AND column_name = ?",
        args![table, column],
    ) {
        Ok(rows) => Ok(!rows.is_empty()),
        Err(_) => Ok(tx.query(&format!("SELECT {column} FROM {table} LIMIT 0"), &[]).is_ok()),
    }
}

/// Records a one-time backfill's key; false when a ledger already ran it.
fn claim(tx: &DbTx, key: &str) -> DbResult<bool> {
    Ok(tx.insert_ignore("ledger_migrations", &["name"], args![key], &["name"])? == 1)
}

/// Migration 1: the schema. On a ledger written before the journal (every table and column present) nothing changes;
/// an older file gains the columns it lacks, as the per-start ALTERs used to do.
fn ledger_schema(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    for sql in TABLES {
        tx.execute(sql, &[])?;
    }
    for (table, column, definition) in ADDED_COLUMNS {
        tx.add_column_if_missing(table, column, definition)?;
    }
    for (table, column) in ADDED_FLAGS {
        if !has_column(tx, table, column)? {
            tx.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} BOOLEAN NOT NULL DEFAULT FALSE"), &[])?;
            if column == "timed_out" {
                // A ledger from before timed_out recorded a timeout only as its status.
                tx.execute("UPDATE runs SET timed_out = TRUE WHERE status = 'timeout'", &[])?;
            }
        }
    }
    for sql in INDEXES {
        tx.execute(sql, &[])?;
    }
    // a theory's benchmarks are its questions' benchmark_ids. A ledger still holding the per-theory list keeps
    // its rows, unread, as theory_benchmarks_retired.
    if has_table(tx, "theory_benchmarks")? {
        if has_table(tx, "theory_benchmarks_retired")? {
            tx.execute(
                "INSERT INTO theory_benchmarks_retired (theory_id, benchmark_id)
                 SELECT theory_id, benchmark_id FROM theory_benchmarks WHERE TRUE
                 ON CONFLICT (theory_id, benchmark_id) DO NOTHING",
                &[],
            )?;
            tx.dialect_sql("DROP TABLE theory_benchmarks", "DROP TABLE theory_benchmarks")?;
        } else {
            tx.dialect_sql(
                "ALTER TABLE theory_benchmarks RENAME TO theory_benchmarks_retired",
                "ALTER TABLE theory_benchmarks RENAME TO theory_benchmarks_retired",
            )?;
        }
    }
    Ok(())
}

/// Migration 5: the retired per-theory benchmark list, with the columns and key of the SQLite table step 1
/// renames (`theory_benchmarks` as created before questions owned benchmarks). A SQLite ledger from before questions owned benchmarks already has it (step 1
/// renamed it) and is unchanged; every other ledger, PostgreSQL included, gets it empty, so `db copy` finds the table
/// a SQLite source holds in the target schema. Nothing reads it.
fn retired_theory_benchmarks(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.execute(
        "CREATE TABLE IF NOT EXISTS theory_benchmarks_retired (
        theory_id TEXT NOT NULL,
        benchmark_id TEXT NOT NULL,
        PRIMARY KEY (theory_id, benchmark_id)
    )",
        &[],
    )?;
    Ok(())
}

/// Migration 2 (key `legacy_run_stage`): runs of a screener or pilot wave whose tags name no stage are screeners.
/// The tags are JSON text, so the match is in Rust; the wave match is ASCII case-insensitive, as SQLite's LIKE was.
fn backfill_run_stage(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    if !claim(tx, "legacy_run_stage")? {
        return Ok(());
    }
    let mut changed = 0;
    for row in tx.query("SELECT run_id, wave, tags_json FROM runs WHERE wave IS NOT NULL ORDER BY run_id", &[])? {
        let wave = row.get::<String>("wave")?.to_ascii_lowercase();
        if !(wave.contains("screener") || wave.contains("pilot")) {
            continue;
        }
        let Ok(Json::Object(mut tags)) = serde_json::from_str::<Json>(&row.get::<String>("tags_json")?) else {
            continue;
        };
        if tags.contains_key("stage") {
            continue;
        }
        tags.insert("stage".into(), Json::from("screener"));
        let text = serde_json::to_string(&tags).map_err(|e| DbError::Other(e.to_string()))?;
        changed += tx.execute("UPDATE runs SET tags_json = ? WHERE run_id = ?", args![text, row.get::<String>("run_id")?])?;
    }
    tracing::info!(changed, "backfilled screener run stages");
    Ok(())
}

/// Migration 3 (key `theory_owners`): a theory linked from exactly one question is owned by it.
fn backfill_theory_owners(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    if !claim(tx, "theory_owners")? {
        return Ok(());
    }
    // The owner explicitly assigned TH-065 to Q2 despite its two question links.
    tx.execute("UPDATE theories SET owner_question_id = 'Q2' WHERE theory_id = 'TH-065' AND owner_question_id IS NULL", &[])?;
    tx.execute(
        "UPDATE theories SET owner_question_id = links.question_id
         FROM (SELECT theory_id, MIN(question_id) AS question_id
               FROM question_theories GROUP BY theory_id HAVING COUNT(*) = 1) AS links
         WHERE theories.theory_id = links.theory_id AND theories.owner_question_id IS NULL",
        &[],
    )?;
    Ok(())
}

/// Migration 4 (key `benchmark_measurement_class`): the benchmarks whose measurement was settled with their owners
/// (2026-12-08). Everything else stays unclassified until its owner confirms.
fn backfill_benchmark_classes(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    if !claim(tx, "benchmark_measurement_class")? {
        return Ok(());
    }
    let classes = [
        ("binary_battery", &["scb-file_backup", "scb-dag_execution", "ircv3", "smt-uflra", "frontier-spec-ab", "bitemp-policy", "frontier-plan-engine", "mvcc-ssi"][..]),
        ("continuous", &["algotune-burgers", "algotune-vanderpol", "algotune-vertex-cover", "fcs-189", "fcs-207", "lossy-dna"][..]),
    ];
    for (class, ids) in classes {
        for id in ids {
            tx.execute(
                "UPDATE benchmarks SET measurement_class = ? WHERE benchmark_id = ? AND measurement_class IS NULL",
                args![class, *id],
            )?;
        }
    }
    Ok(())
}

/// A boolean column: BOOLEAN on PostgreSQL and on new SQLite ledgers, INTEGER 0/1 on older SQLite files (any non-zero
/// integer is true, as rusqlite read it).
fn flag(r: &Row, column: &str) -> DbResult<bool> {
    match r.value(emcp::db::ColumnIndex::index(column, r)?)? {
        Value::Bool(b) => Ok(*b),
        Value::Integer(n) => Ok(*n != 0),
        Value::Null => Ok(false),
        other => Err(DbError::Other(format!("{column}: expected a boolean, found {other:?}"))),
    }
}

/// A transaction closure's failure: the database's (the framework retries a Retryable one, found through `source`) or
/// the ledger's own refusal, which rolls the transaction back and is returned as is.
#[derive(Debug)]
pub(crate) enum TxError {
    Db(DbError),
    Ledger(LedgerError),
}

impl std::fmt::Display for TxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TxError::Db(e) => write!(f, "{e}"),
            TxError::Ledger(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for TxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TxError::Db(e) => Some(e),
            TxError::Ledger(_) => None,
        }
    }
}

impl From<DbError> for TxError {
    fn from(e: DbError) -> Self {
        TxError::Db(e)
    }
}

/// For an insert under the next free number, read in the same transaction: that the number is taken can only mean another
/// server took it meanwhile, so the transaction runs again.
pub(crate) fn number_taken(e: DbError) -> DbError {
    if matches!(e, DbError::UniqueViolation) { DbError::Retryable } else { e }
}

impl From<LedgerError> for TxError {
    fn from(e: LedgerError) -> Self {
        TxError::Ledger(e)
    }
}

impl From<serde_json::Error> for TxError {
    fn from(e: serde_json::Error) -> Self {
        TxError::Ledger(e.into())
    }
}

impl From<emcp_ids::portable::IdError> for TxError {
    fn from(e: emcp_ids::portable::IdError) -> Self {
        match e {
            emcp_ids::portable::IdError::Database(e) => TxError::Db(e),
            other => TxError::Ledger(other.into()),
        }
    }
}

impl From<TxError> for LedgerError {
    fn from(e: TxError) -> Self {
        match e {
            TxError::Db(e) => e.into(),
            TxError::Ledger(e) => e,
        }
    }
}

pub(crate) type TxResult<T> = Result<T, TxError>;

fn opt<T>(tx: &DbTx, sql: &str, args: &[Value], f: impl FnOnce(&Row) -> DbResult<T>) -> DbResult<Option<T>> {
    tx.query_optional(sql, args)?.map(|r| f(&r)).transpose()
}

fn benchmark_row(r: &Row) -> DbResult<BenchmarkRecord> {
    Ok(BenchmarkRecord {
        benchmark_id: r.get(0)?,
        bench_type: r.get(1)?,
        current_version: r.get(2)?,
        status: r.get(3)?,
        status_reason: r.get(4)?,
        description: r.get(5)?,
        official_scorer: r.get(6)?,
        prior_flawed_version: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
        measurement_class: r.get(10)?,
    })
}

fn scorer_row(r: &Row) -> DbResult<ScorerRecord> {
    Ok(ScorerRecord {
        benchmark_id: r.get(0)?,
        scorer_id: r.get(1)?,
        direction: r.get(2)?,
        unit: r.get(3)?,
        description: r.get(4)?,
        plugin_path: r.get(5)?,
        floor_kind: r.get(6)?,
        floor: r.get(7)?,
        ceiling: r.get(8)?,
    })
}

fn theory_row(r: &Row) -> DbResult<TheoryRecord> {
    Ok(TheoryRecord {
        owner_question_id: r.get(8)?,
        tool_mediated: flag(r, "tool_mediated")?,
        theory_id: r.get(0)?,
        name: r.get(1)?,
        hypothesis: r.get(2)?,
        status: r.get(3)?,
        reference_url: r.get(4)?,
        reference_citation: r.get(5)?,
        created_at: r.get(6)?,
    })
}

/// Replaces a question's benchmarks; one that stays keeps the question's metric for it.
fn write_question_benchmarks(tx: &mut DbTx<'_>, question_id: &str, ids: &[String]) -> DbResult<()> {
    let kept: HashMap<String, Option<String>> = tx
        .query("SELECT benchmark_id, scorer_id FROM question_benchmarks WHERE question_id = ?", args![question_id])?
        .iter()
        .map(|r| Ok((r.get(0)?, r.get(1)?)))
        .collect::<DbResult<_>>()?;
    tx.execute("DELETE FROM question_benchmarks WHERE question_id = ?", args![question_id])?;
    for id in ids {
        let t = id.trim();
        if !t.is_empty() {
            tx.insert_ignore(
                "question_benchmarks",
                &["question_id", "benchmark_id", "scorer_id"],
                args![question_id, t, kept.get(t).cloned().flatten()],
                &["question_id", "benchmark_id"],
            )?;
        }
    }
    Ok(())
}

fn write_question_theories(tx: &mut DbTx<'_>, question_id: &str, ids: &[String]) -> DbResult<()> {
    tx.execute("DELETE FROM question_theories WHERE question_id = ?", args![question_id])?;
    for id in ids {
        let t = id.trim();
        if !t.is_empty() {
            tx.insert_ignore(
                "question_theories",
                &["question_id", "theory_id"],
                args![question_id, t],
                &["question_id", "theory_id"],
            )?;
        }
    }
    Ok(())
}

fn question_row(r: &Row) -> DbResult<crate::models::QuestionRecord> {
    Ok(crate::models::QuestionRecord {
        question_id: r.get(0)?,
        title: r.get(1)?,
        question: r.get(2)?,
        status: r.get(3)?,
        created_at: r.get(4)?,
    })
}

/// An outcome without its output, which can be long: only query_outcomes reads that.
fn outcome_row(r: &Row) -> DbResult<OutcomeRecord> {
    Ok(OutcomeRecord {
        item_id: r.get(0)?,
        split: r.get(1)?,
        category: r.get(2)?,
        status: r.get(3)?,
        numeric_value: r.get(4)?,
        weight: r.get(5)?,
        duration_ms: r.get(6)?,
        error: r.get(7)?,
        output: None,
    })
}

/// Upserts one outcome of `run_id`.
fn write_outcome(tx: &DbTx, run_id: &str, o: &OutcomeRecord) -> DbResult<u64> {
    tx.execute(
        "INSERT INTO outcomes
            (run_id, item_id, split, category, status, numeric_value, weight, duration_ms, error, output)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(run_id, item_id) DO UPDATE SET
            split = excluded.split,
            category = excluded.category,
            status = excluded.status,
            numeric_value = excluded.numeric_value,
            weight = excluded.weight,
            duration_ms = excluded.duration_ms,
            error = excluded.error,
            output = excluded.output",
        args![run_id, &o.item_id, &o.split, &o.category, &o.status, o.numeric_value, o.weight, o.duration_ms, o.error.as_deref(), o.output.as_deref()],
    )
}

/// Drops the cached scores a write to a run invalidates: a CONTROL run's change reaches every run of its
/// (benchmark, rev, model), because prior-dependent scorers (like jeffreys_net_bits) depend on control outcomes.
fn invalidate_cell_scores(tx: &DbTx, benchmark_id: &str, benchmark_rev: &str, model: &str) -> DbResult<u64> {
    tx.execute(
        "DELETE FROM run_scores WHERE run_id IN (
            SELECT run_id FROM runs WHERE benchmark_id = ? AND benchmark_rev = ? AND model = ?
        )",
        args![benchmark_id, benchmark_rev, model],
    )
}

fn count_outcomes(tx: &DbTx, run_id: &str) -> DbResult<i64> {
    tx.query_one("SELECT COUNT(*) FROM outcomes WHERE run_id = ?", args![run_id])?.get(0)
}

/// Upserts a run row (every column the run record carries).
fn write_run_row(tx: &DbTx, run: &RunRecord, tags_json: &str) -> DbResult<u64> {
    tx.execute(
        "INSERT INTO runs
            (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status,
             failure_reason, failure_category, tokens, agent_time_s, paired_control_run_id,
             tags_json, created_at, completed_at, evidence_path, cause, analysis_ref, timed_out)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(run_id) DO UPDATE SET
            benchmark_id = excluded.benchmark_id,
            benchmark_rev = excluded.benchmark_rev,
            arm = excluded.arm,
            theory_id = excluded.theory_id,
            model = excluded.model,
            wave = excluded.wave,
            status = excluded.status,
            failure_reason = excluded.failure_reason,
            failure_category = excluded.failure_category,
            cause = excluded.cause,
            analysis_ref = excluded.analysis_ref,
            timed_out = excluded.timed_out,
            tokens = excluded.tokens,
            agent_time_s = excluded.agent_time_s,
            paired_control_run_id = excluded.paired_control_run_id,
            tags_json = excluded.tags_json,
            completed_at = COALESCE(excluded.completed_at, runs.completed_at),
            evidence_path = COALESCE(excluded.evidence_path, runs.evidence_path)",
        args![
            &run.run_id,
            &run.benchmark_id,
            &run.benchmark_rev,
            &run.arm,
            run.theory_id.as_deref(),
            &run.model,
            run.wave.as_deref(),
            &run.status,
            run.failure_reason.as_deref(),
            run.failure_category.as_deref(),
            run.tokens,
            run.agent_time_s,
            run.paired_control_run_id.as_deref(),
            tags_json,
            &run.created_at,
            run.completed_at.as_deref(),
            run.evidence_path.as_deref(),
            run.cause.as_deref(),
            run.analysis_ref.as_deref(),
            run.timed_out,
        ],
    )
}

/// Before 2026-12-08 (UTC), as SQLite's julianday read the stored text: an ISO-8601 date or date-time with an optional
/// zone (Z or +hh:mm); anything else is no date and never before the cutoff.
pub(crate) fn before_validity_cutoff(created_at: &str) -> bool {
    use chrono::{DateTime, NaiveDate, NaiveDateTime};
    let s = created_at.trim();
    let cutoff = NaiveDate::from_ymd_opt(2026, 12, 8).and_then(|d| d.and_hms_opt(0, 0, 0)).expect("valid cutoff");
    let utc = DateTime::parse_from_rfc3339(s)
        .map(|t| t.naive_utc())
        .ok()
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"]
                .iter()
                .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())
        })
        .or_else(|| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)));
    utc.is_some_and(|t| t < cutoff)
}

/// The ledger's data layer on the framework's portable database (SQLite or PostgreSQL, by storage.backend). Every
/// read-modify-write is one `Db::transaction` (IMMEDIATE on SQLite, SERIALIZABLE and retried on PostgreSQL), so two
/// colours writing one ledger see each other's commits whole.
#[derive(Debug, Clone, Default)]
pub struct UserIdentityRecord {
    pub display_name: Option<String>,
    pub oidc_sub: Option<String>,
    pub email: Option<String>,
    pub email_verified: bool,
}

/// Short-lived OAuth PKCE state row (single-use, deleted on callback).
#[derive(Clone)]
pub struct WebAuthStateRecord {
    pub state: String,
    pub pkce_verifier: String,
    pub return_to: String,
    pub expires_at: String,
}

impl std::fmt::Debug for WebAuthStateRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebAuthStateRecord")
            .field("state", &"<redacted>")
            .field("pkce_verifier", &"<redacted>")
            .field("return_to", &self.return_to)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Server-side BFF browser session row (`web_sessions`).
/// Tokens and session IDs are redacted in `Debug` so they are never logged.
#[derive(Clone)]
pub struct WebSessionRecord {
    pub session_id: String,
    pub user_id: String,
    pub oidc_sub: Option<String>,
    pub email: Option<String>,
    pub email_verified: Option<bool>,
    pub display_name: Option<String>,
    pub picture_url: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_at: String,
    pub created_at: String,
    pub updated_at: String,
    pub is_new_user: bool,
}

impl std::fmt::Debug for WebSessionRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSessionRecord")
            .field("session_id", &"<redacted>")
            .field("user_id", &self.user_id)
            .field("oidc_sub", &self.oidc_sub)
            .field("email", &self.email)
            .field("email_verified", &self.email_verified)
            .field("display_name", &self.display_name)
            .field("picture_url", &self.picture_url)
            .field("access_token", &self.access_token.as_ref().map(|_| "<redacted>"))
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "<redacted>"))
            .field("expires_at", &self.expires_at)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("is_new_user", &self.is_new_user)
            .finish()
    }
}

/// Persisted onboarding funnel state for a single user (`users` table).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserOnboardingRecord {
    pub created_via_web: bool,
    pub first_web_signin_at: Option<String>,
    pub first_mcp_connected_at: Option<String>,
}

/// Atomic result of upserting a user during BFF `/auth/callback`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSigninOutcome {
    pub is_new_user: bool,
    pub created_via_web: bool,
    pub first_web_signin_at: String,
    pub first_mcp_connected_at: Option<String>,
}

/// Atomic result of transitioning `users.first_mcp_connected_at` from `NULL` to a timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpActivationOutcome {
    pub created_via_web: bool,
    pub first_mcp_connected_at: String,
}

/// Tombstone record stored in `deleted_questions` when a question is permanently deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedQuestionTombstone {
    pub question_id: String,
    pub deleted_at: String,
    pub deleted_by: Option<String>,
    pub detached_run_count: i64,
    pub preserved_reanalysis_count: i64,
    pub unlinked_theory_count: i64,
    pub unlinked_benchmark_count: i64,
    pub unlinked_repo_count: i64,
}

/// Outcome of attempting to permanently delete a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteQuestionOutcome {
    Deleted {
        detached_run_count: i64,
        preserved_reanalysis_count: i64,
        unlinked_theory_count: i64,
        unlinked_benchmark_count: i64,
        unlinked_repo_count: i64,
    },
    NotFound,
    ConfirmRequired {
        run_count: i64,
        reanalysis_count: i64,
        theory_count: i64,
        benchmark_count: i64,
    },
    ConfirmMismatch {
        run_count: i64,
        reanalysis_count: i64,
        theory_count: i64,
        benchmark_count: i64,
    },
}

pub struct LedgerDb {
    db: Db,
    backend: &'static str,
}

impl LedgerDb {
    pub(crate) fn raw_db(&self) -> &Db {
        &self.db
    }

    /// Opens (creating it if needed) a SQLite ledger file outside the framework: tests and tools such as parity-check's copies.
    pub fn open<P: AsRef<Path>>(path: P) -> LedgerResult<Self> {
        Self::from_db(Db::open_sqlite(path.as_ref(), BUSY_TIMEOUT)?)
    }

    /// A private in-memory SQLite ledger (tests).
    pub fn open_in_memory() -> LedgerResult<Self> {
        Self::from_db(Db::open_sqlite(Path::new(":memory:"), BUSY_TIMEOUT)?)
    }

    /// The ledger on an open database: applies the migrations not yet in its journal (the framework already has when it
    /// opened the database with them registered) and the per-start normalisation.
    pub fn from_db(db: Db) -> LedgerResult<Self> {
        db.migrate(&MIGRATIONS)?;
        // Theory status rule (research README item 5): "confirmed" and "accepted" are one status.
        db.execute("UPDATE theories SET status = 'accepted' WHERE status = 'confirmed'", &[])?;
        // Db does not name its backend; only PostgreSQL has information_schema.
        let backend = if db.query("SELECT table_name FROM information_schema.tables LIMIT 1", &[]).is_ok() { "postgres" } else { "sqlite" };
        if backend == "postgres" {
            // Lists sort ids and ISO-8601 timestamps with ORDER BY; SQLite compares bytes, so PostgreSQL should too.
            let collation: Option<String> = db
                .query_optional("SELECT datcollate FROM pg_database WHERE datname = current_database()", &[])?
                .map(|r| r.get(0))
                .transpose()?;
            if let Some(c) = collation.filter(|c| !matches!(c.as_str(), "C" | "POSIX" | "C.UTF-8" | "C.utf8")) {
                tracing::warn!(collation = %c, "the ledger's PostgreSQL database does not sort text by byte (C collation): \
                    list order can differ from SQLite; see docs/postgres.md");
            }
        }
        Ok(Self { db, backend })
    }

    /// The ledger on an open database as it is, writing nothing: no migration, no normalisation. For operator tools
    /// (`backfill-run-code`) that must not change a ledger they only read in a dry run. Refuses a ledger whose migration
    /// journal is behind `MIGRATIONS` (start the current server on it once, which migrates it, then run the tool).
    pub fn open_existing(db: Db) -> LedgerResult<Self> {
        let latest = MIGRATIONS.last().map_or(0, |m| m.identity().0);
        let at: Option<i64> = db
            .query_optional("SELECT MAX(version) FROM emcp_migrations", &[])
            .ok()
            .flatten()
            .and_then(|r| r.get::<Option<i64>>(0).ok().flatten());
        match at {
            Some(v) if v >= latest => {}
            v => {
                return Err(LedgerError::BadRequest(format!(
                    "the ledger's schema is at migration {} of {latest}: start the current emcp-ledger-v2 on it once (it migrates at start), then run this again",
                    v.map_or_else(|| "none".to_string(), |v| v.to_string())
                )));
            }
        }
        let backend = if db.query("SELECT table_name FROM information_schema.tables LIMIT 1", &[]).is_ok() { "postgres" } else { "sqlite" };
        Ok(Self { db, backend })
    }

    /// Opens the ledger on the framework's database handle (`StartContext::open_db`). `legacy_owner` is the subject that owns
    /// the rows written before multi-user (see `backfill_multi_user`).
    pub fn open_app(db: Db, legacy_owner: &str) -> LedgerResult<Self> {
        let ledger = Self::from_db(db)?;
        ledger.backfill_multi_user(legacy_owner)?;
        Ok(ledger)
    }

    /// "sqlite" or "postgres" (health reports it).
    pub fn backend(&self) -> &'static str {
        self.backend
    }

    /// The underlying database (tests and tools that seed or inspect rows through the portable API).
    pub fn db(&self) -> &Db {
        &self.db
    }

    pub(crate) fn tx<T>(&self, f: impl FnMut(&mut DbTx<'_>) -> TxResult<T>) -> LedgerResult<T> {
        Ok(self.db.transaction_with(f)?)
    }

    fn one<T>(&self, sql: &str, args: &[Value], f: impl FnOnce(&Row) -> DbResult<T>) -> LedgerResult<Option<T>> {
        Ok(self.db.query_optional(sql, args)?.map(|r| f(&r)).transpose()?)
    }

    fn all<T>(&self, sql: &str, args: &[Value], f: impl FnMut(&Row) -> DbResult<T>) -> LedgerResult<Vec<T>> {
        Ok(self.db.query(sql, args)?.iter().map(f).collect::<DbResult<Vec<T>>>()?)
    }

    /// One-time (key `multi_user_owners`): the rows that predate multi-user belong to `owner` (the owner's ruling at
    /// the multi-user migration). Every question and benchmark is owned by `owner`, every theory and run was submitted
    /// by `owner`, and every run that is not invalid is certified by `owner`; invalid runs stay uncertified. Existing
    /// benchmarks keep no `github_repo` and existing runs and scorers no code ref (grandfathered). Returns whether the
    /// backfill ran (false once the key is recorded). Not a numbered migration: the owner comes from configuration.
    pub fn backfill_multi_user(&self, owner: &str) -> LedgerResult<bool> {
        let now = now_iso8601();
        let done = self.tx(|tx| {
            if !claim(tx, "multi_user_owners")? {
                return Ok(None);
            }
            let questions = tx.execute("UPDATE questions SET owner = ? WHERE owner IS NULL", args![owner])?;
            let benchmarks = tx.execute("UPDATE benchmarks SET owner = ? WHERE owner IS NULL", args![owner])?;
            let theories = tx.execute("UPDATE theories SET submitted_by = ? WHERE submitted_by IS NULL", args![owner])?;
            tx.execute("UPDATE runs SET submitted_by = ? WHERE submitted_by IS NULL", args![owner])?;
            let certified = tx.execute(
                "UPDATE runs SET certified_by = ?, certified_at = ?,
                        certification_note = 'certified at the multi-user migration'
                 WHERE status != 'invalid' AND certified_by IS NULL",
                args![owner, &now],
            )?;
            Ok(Some((questions, benchmarks, theories, certified)))
        })?;
        let Some((questions, benchmarks, theories, certified)) = done else {
            return Ok(false);
        };
        tracing::info!(owner, questions, benchmarks, theories, certified, "backfilled multi-user owners");
        Ok(true)
    }

    // --- Benchmarks ---

    pub fn upsert_benchmark(
        &self,
        bench: &BenchmarkRecord,
        initial_scorer: &ScorerRecord,
    ) -> LedgerResult<()> {
        self.tx(|tx| Ok(Self::write_benchmark(tx, bench, initial_scorer)?))
    }

    /// Records `who` as the run's submitter when it has none (a signed-in record_run).
    pub fn set_run_submitter(&self, run_id: &str, who: &str) -> LedgerResult<()> {
        self.tx(|tx| {
            tx.execute("UPDATE runs SET submitted_by = ? WHERE run_id = ? AND submitted_by IS NULL", args![who, run_id])?;
            Ok(())
        })
    }

    /// What recording a run says about people: whose reproduction it is (None: its own theory's owner, or a control), and
    /// that nobody has certified it, which a run recorded again must earn afresh.
    pub fn set_run_recorded(&self, run_id: &str, reproduced_by: Option<&str>) -> LedgerResult<()> {
        self.tx(|tx| {
            tx.execute(
                "UPDATE runs SET reproduced_by = ?, certified_by = NULL, certified_at = NULL, certification_note = NULL WHERE run_id = ?",
                args![reproduced_by, run_id],
            )?;
            Ok(())
        })
    }

    /// The questions a benchmark is in, (question_id, title), in the ledger's order.
    pub fn questions_of_benchmark(&self, benchmark_id: &str) -> LedgerResult<Vec<(String, String)>> {
        self.all(
            "SELECT q.question_id, q.title FROM questions q JOIN question_benchmarks qb ON qb.question_id = q.question_id
             WHERE qb.benchmark_id = ? ORDER BY q.created_at, q.question_id",
            args![benchmark_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    /// How many benchmarks and runs the ledger holds.
    pub fn ledger_counts(&self) -> LedgerResult<(i64, i64)> {
        let count = |table: &str| -> LedgerResult<i64> {
            Ok(self.all(&format!("SELECT COUNT(*) FROM {table}"), &[], |r| r.get(0))?.into_iter().next().unwrap_or(0))
        };
        Ok((count("benchmarks")?, count("runs")?))
    }

    /// Whether a question has an experiment plan.
    pub fn has_plan(&self, question_id: &str) -> LedgerResult<bool> {
        Ok(!self.all("SELECT question_id FROM experiment_plans WHERE question_id = ?", args![question_id], |r| r.get::<String>(0))?.is_empty())
    }

    /// The Forgejo repo on record for a question; None when it has none yet.
    pub fn question_repo_url(&self, question_id: &str) -> LedgerResult<Option<String>> {
        Ok(self.all("SELECT repo_url FROM question_repos WHERE question_id = ?", args![question_id], |r| r.get(0))?.into_iter().next())
    }

    /// Whether the ledger recorded this commit in the question's Forgejo repo.
    pub fn question_repo_has_commit(&self, question_id: &str, commit: &str) -> LedgerResult<bool> {
        let hits: Vec<String> = self.all(
            "SELECT question_id FROM question_repos WHERE question_id = ? AND last_commit = ?
             UNION SELECT question_id FROM question_papers WHERE question_id = ? AND commit_sha = ?",
            args![question_id, commit, question_id, commit],
            |r| r.get(0),
        )?;
        Ok(!hits.is_empty())
    }

    /// How many outcomes each of these runs has.
    pub fn outcome_counts(&self, run_ids: &[&str]) -> LedgerResult<HashMap<String, i64>> {
        let mut counts: HashMap<String, i64> = run_ids.iter().map(|id| (id.to_string(), 0)).collect();
        counts.extend(self.for_run_ids("SELECT run_id, COUNT(*) FROM outcomes WHERE run_id IN (?) GROUP BY run_id", run_ids,
            |r| Ok((r.get(0)?, r.get(1)?)))?);
        Ok(counts)
    }

    /// The rows of `sql` for these runs, its one `(?)` standing for their ids: one query per 500 runs, not one per run.
    fn for_run_ids<T>(&self, sql: &str, run_ids: &[&str], mut f: impl FnMut(&Row) -> DbResult<T>) -> LedgerResult<Vec<T>> {
        let mut out = Vec::new();
        for ids in run_ids.chunks(500) {
            let args: Vec<Value> = ids.iter().map(|id| Value::from(*id)).collect();
            out.extend(self.all(&sql.replace("(?)", &format!("({})", vec!["?"; ids.len()].join(", "))), &args, &mut f)?);
        }
        Ok(out)
    }

    /// Records the code a run ran (a record_run that cites code_ref), replacing what it recorded before.
    pub fn set_run_code(&self, run_id: &str, code: &crate::models::CodeRef) -> LedgerResult<()> {
        self.tx(|tx| {
            tx.execute(
                "UPDATE runs SET code_repo = ?, code_commit = ?, code_path = ? WHERE run_id = ?",
                args![code.repo.trim(), code.commit.trim(), code.path.as_deref(), run_id],
            )?;
            Ok(())
        })
    }

    /// Records code on runs that have none (the operator backfill, `backfill-run-code`), all in one transaction: each
    /// (run_id, code) sets the run's code only while its code_repo is NULL, so code recorded meanwhile is never
    /// replaced. Returns how many runs were set.
    pub fn set_missing_run_code(&self, codes: &[(String, crate::models::CodeRef)]) -> LedgerResult<usize> {
        self.tx(|tx| {
            let mut n = 0usize;
            for (run_id, code) in codes {
                n += tx.execute(
                    "UPDATE runs SET code_repo = ?, code_commit = ?, code_path = ? WHERE run_id = ? AND code_repo IS NULL",
                    args![code.repo.trim(), code.commit.trim(), code.path.as_deref(), run_id.as_str()],
                )? as usize;
            }
            Ok(n)
        })
    }

    // --- Users (display names) ---

    /// Records `user_id`'s display name (from a signed-in caller's token claims), replacing an older one.
    pub fn record_user_name(&self, user_id: &str, display_name: &str) -> LedgerResult<()> {
        let now = now_iso8601();
        self.tx(|tx| {
            tx.upsert(
                "users",
                &["user_id", "display_name", "updated_at"],
                args![user_id, display_name, &now],
                &["user_id"],
                &["display_name", "updated_at"],
            )?;
            Ok(())
        })
    }

    /// Every recorded display name, by user id.
    pub fn user_names(&self) -> LedgerResult<std::collections::HashMap<String, String>> {
        Ok(self
            .all("SELECT user_id, display_name FROM users ORDER BY user_id", &[], |r| Ok((r.get(0)?, r.get(1)?)))?
            .into_iter()
            .collect())
    }

    /// The recorded display name for one user id, if any.
    pub fn user_display_name(&self, user_id: &str) -> LedgerResult<Option<String>> {
        self.one("SELECT display_name FROM users WHERE user_id = ?", args![user_id], |r| r.get(0))
    }

    /// Persists a signed-in caller's OAuth identity link (`oidc_sub`, `email`, `email_verified`) alongside
    /// `display_name`, preserving any previously recorded fields when a field is `None`.
    pub fn record_user_identity(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        oidc_sub: Option<&str>,
        email: Option<&str>,
        email_verified: Option<bool>,
    ) -> LedgerResult<()> {
        let now = now_iso8601();
        self.tx(|tx| {
            let existing = tx.query_optional(
                "SELECT display_name, oidc_sub, email, email_verified FROM users WHERE user_id = ?",
                args![user_id],
            )?;
            let (prev_display, prev_sub, prev_email, prev_verified): (Option<String>, Option<String>, Option<String>, Option<i64>) = match existing {
                Some(r) => (Some(r.get(0)?), r.get(1)?, r.get(2)?, r.get(3)?),
                None => (None, None, None, None),
            };
            let final_display = display_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or(prev_display)
                .unwrap_or_else(|| user_id.to_string());
            let final_sub = oidc_sub
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or(prev_sub);
            let final_email = email
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or(prev_email);
            let final_verified = email_verified
                .map(|b| if b { 1i64 } else { 0i64 })
                .or(prev_verified);
            tx.upsert(
                "users",
                &["user_id", "display_name", "updated_at", "oidc_sub", "email", "email_verified"],
                args![user_id, &final_display, &now, final_sub, final_email, final_verified],
                &["user_id"],
                &["display_name", "updated_at", "oidc_sub", "email", "email_verified"],
            )?;
            Ok(())
        })
    }

    /// Reads the persisted identity link for `user_id`, if any.
    pub fn user_identity(&self, user_id: &str) -> LedgerResult<Option<UserIdentityRecord>> {
        self.one(
            "SELECT display_name, oidc_sub, email, email_verified FROM users WHERE user_id = ?",
            args![user_id],
            |r| {
                let display_name: Option<String> = r.get(0)?;
                let oidc_sub: Option<String> = r.get(1)?;
                let email: Option<String> = r.get(2)?;
                let email_verified: Option<i64> = r.get(3)?;
                Ok(UserIdentityRecord {
                    display_name,
                    oidc_sub,
                    email,
                    email_verified: email_verified == Some(1),
                })
            },
        )
    }

    /// Atomically upserts a user during BFF `/auth/callback`, distinguishing a newly inserted
    /// account (`is_new_user = true`, `created_via_web = true`) from an existing account
    /// (`is_new_user = false`, preserving `created_via_web` and setting `first_web_signin_at`
    /// only if previously NULL).
    pub fn record_web_signin(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        oidc_sub: Option<&str>,
        email: Option<&str>,
        email_verified: Option<bool>,
        now_iso: &str,
    ) -> LedgerResult<WebSigninOutcome> {
        let clean_display = display_name.map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let clean_sub = oidc_sub.map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let clean_email = email.map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let clean_verified = email_verified.map(|b| if b { 1i64 } else { 0i64 });
        let initial_display = clean_display.clone().unwrap_or_else(|| user_id.to_string());

        self.tx(|tx| {
            let inserted = tx.execute(
                "INSERT INTO users (
                    user_id, display_name, updated_at, oidc_sub, email, email_verified,
                    created_via_web, first_web_signin_at
                 ) VALUES (?, ?, ?, ?, ?, ?, 1, ?)
                 ON CONFLICT (user_id) DO NOTHING",
                args![
                    user_id,
                    &initial_display,
                    now_iso,
                    clean_sub.as_deref(),
                    clean_email.as_deref(),
                    clean_verified,
                    now_iso
                ],
            )?;
            if inserted == 1 {
                return Ok(WebSigninOutcome {
                    is_new_user: true,
                    created_via_web: true,
                    first_web_signin_at: now_iso.to_string(),
                    first_mcp_connected_at: None,
                });
            }

            let existing = tx.query_optional(
                "SELECT display_name, oidc_sub, email, email_verified,
                        created_via_web, first_web_signin_at, first_mcp_connected_at
                 FROM users WHERE user_id = ?",
                args![user_id],
            )?;
            let (
                prev_display,
                prev_sub,
                prev_email,
                prev_verified,
                prev_created_via_web,
                prev_first_web,
                prev_first_mcp,
            ): (
                Option<String>,
                Option<String>,
                Option<String>,
                Option<i64>,
                i64,
                Option<String>,
                Option<String>,
            ) = match existing {
                Some(r) => (
                    Some(r.get(0)?),
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<Option<i64>>(4)?.unwrap_or(0),
                    r.get(5)?,
                    r.get(6)?,
                ),
                None => (None, None, None, None, 0, None, None),
            };
            let final_display = clean_display
                .clone()
                .or(prev_display)
                .unwrap_or_else(|| user_id.to_string());
            let final_sub = clean_sub.clone().or(prev_sub);
            let final_email = clean_email.clone().or(prev_email);
            let final_verified = clean_verified.or(prev_verified);
            let final_first_web = prev_first_web.unwrap_or_else(|| now_iso.to_string());

            tx.execute(
                "UPDATE users
                 SET display_name = ?, updated_at = ?, oidc_sub = ?, email = ?, email_verified = ?,
                     first_web_signin_at = COALESCE(first_web_signin_at, ?)
                 WHERE user_id = ?",
                args![
                    &final_display,
                    now_iso,
                    final_sub.as_deref(),
                    final_email.as_deref(),
                    final_verified,
                    now_iso,
                    user_id
                ],
            )?;

            Ok(WebSigninOutcome {
                is_new_user: false,
                created_via_web: prev_created_via_web != 0,
                first_web_signin_at: final_first_web,
                first_mcp_connected_at: prev_first_mcp,
            })
        })
    }

    /// Atomically records the first successful authenticated MCP connection (`tools/list` or
    /// `tools/call`) for `user_id`. Returns `Some(outcome)` ONLY on the `NULL -> timestamp`
    /// transition (deduplicated once per account), and `None` on all subsequent calls.
    pub fn record_first_mcp_connected(&self, user_id: &str) -> LedgerResult<Option<McpActivationOutcome>> {
        let now = now_iso8601();
        self.tx(|tx| {
            tx.execute(
                "INSERT INTO users (user_id, display_name, updated_at, created_via_web)
                 VALUES (?, ?, ?, 0)
                 ON CONFLICT (user_id) DO NOTHING",
                args![user_id, user_id, &now],
            )?;
            let updated = tx.execute(
                "UPDATE users
                 SET first_mcp_connected_at = ?
                 WHERE user_id = ? AND first_mcp_connected_at IS NULL",
                args![&now, user_id],
            )?;
            if updated == 0 {
                return Ok(None);
            }
            let created_via_web: i64 = tx
                .query_optional("SELECT created_via_web FROM users WHERE user_id = ?", args![user_id])?
                .map(|r| r.get::<Option<i64>>(0))
                .transpose()?
                .flatten()
                .unwrap_or(0);
            Ok(Some(McpActivationOutcome {
                created_via_web: created_via_web != 0,
                first_mcp_connected_at: now.clone(),
            }))
        })
    }

    /// Reads the onboarding funnel state for `user_id` (defaults to false/None if absent).
    pub fn user_onboarding(&self, user_id: &str) -> LedgerResult<UserOnboardingRecord> {
        Ok(self
            .one(
                "SELECT created_via_web, first_web_signin_at, first_mcp_connected_at
                 FROM users WHERE user_id = ?",
                args![user_id],
                |r| {
                    let created_via_web: Option<i64> = r.get(0)?;
                    let first_web_signin_at: Option<String> = r.get(1)?;
                    let first_mcp_connected_at: Option<String> = r.get(2)?;
                    Ok(UserOnboardingRecord {
                        created_via_web: created_via_web.unwrap_or(0) != 0,
                        first_web_signin_at,
                        first_mcp_connected_at,
                    })
                },
            )?
            .unwrap_or_default())
    }

    // ---- BFF browser auth state & sessions ----

    /// Stores a short-lived PKCE auth state and opportunistically prunes expired rows.
    pub fn insert_web_auth_state(&self, rec: &WebAuthStateRecord, now_iso: &str) -> LedgerResult<()> {
        self.tx(|tx| {
            tx.execute("DELETE FROM web_auth_states WHERE expires_at <= ?", args![now_iso])?;
            tx.execute(
                "INSERT INTO web_auth_states (state, pkce_verifier, return_to, expires_at) VALUES (?, ?, ?, ?)",
                args![&rec.state, &rec.pkce_verifier, &rec.return_to, &rec.expires_at],
            )?;
            Ok(())
        })
    }

    /// Atomically consumes a single-use PKCE auth state. Returns `None` if absent, already consumed, or expired.
    pub fn consume_web_auth_state(&self, state: &str, now_iso: &str) -> LedgerResult<Option<WebAuthStateRecord>> {
        self.tx(|tx| {
            let row = tx.query_optional(
                "SELECT state, pkce_verifier, return_to, expires_at FROM web_auth_states WHERE state = ?",
                args![state],
            )?;
            if row.is_none() {
                return Ok(None);
            }
            tx.execute("DELETE FROM web_auth_states WHERE state = ?", args![state])?;
            let r = row.unwrap();
            let rec = WebAuthStateRecord {
                state: r.get(0)?,
                pkce_verifier: r.get(1)?,
                return_to: r.get(2)?,
                expires_at: r.get(3)?,
            };
            if rec.expires_at.as_str() <= now_iso {
                return Ok(None);
            }
            Ok(Some(rec))
        })
    }

    /// Replace just this browser's profile snapshot and session in one transaction.
    pub fn replace_web_session(&self, previous: Option<&str>, rec: &WebSessionRecord, now_iso: &str) -> LedgerResult<()> {
        let verified = rec.email_verified.map(|b| if b { 1i64 } else { 0i64 });
        let is_new_user = if rec.is_new_user { 1i64 } else { 0i64 };
        self.tx(|tx| {
            if let Some(sid) = previous {
                tx.execute("DELETE FROM web_sessions WHERE session_id = ?", args![sid])?;
            }
            tx.execute("DELETE FROM web_sessions WHERE expires_at <= ?", args![now_iso])?;
            tx.execute(
                "INSERT INTO web_sessions (
                    session_id, user_id, oidc_sub, email, email_verified, display_name,
                    access_token, refresh_token, expires_at, created_at, updated_at, is_new_user,
                    picture_url
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                args![
                    &rec.session_id,
                    &rec.user_id,
                    rec.oidc_sub.as_deref(),
                    rec.email.as_deref(),
                    verified,
                    rec.display_name.as_deref(),
                    rec.access_token.as_deref(),
                    rec.refresh_token.as_deref(),
                    &rec.expires_at,
                    &rec.created_at,
                    &rec.updated_at,
                    is_new_user,
                    rec.picture_url.as_deref()
                ],
            )?;
            Ok(())
        })
    }

    /// Looks up a server-side browser session by its opaque `session_id`.
    pub fn get_web_session(&self, session_id: &str) -> LedgerResult<Option<WebSessionRecord>> {
        self.one(
            "SELECT session_id, user_id, oidc_sub, email, email_verified, display_name,
                    access_token, refresh_token, expires_at, created_at, updated_at, is_new_user,
                    picture_url
             FROM web_sessions WHERE session_id = ?",
            args![session_id],
            |r| {
                let verified: Option<i64> = r.get(4)?;
                let is_new_user: Option<i64> = r.get(11)?;
                Ok(WebSessionRecord {
                    session_id: r.get(0)?,
                    user_id: r.get(1)?,
                    oidc_sub: r.get(2)?,
                    email: r.get(3)?,
                    email_verified: verified.map(|v| v == 1),
                    display_name: r.get(5)?,
                    picture_url: r.get(12)?,
                    access_token: r.get(6)?,
                    refresh_token: r.get(7)?,
                    expires_at: r.get(8)?,
                    created_at: r.get(9)?,
                    updated_at: r.get(10)?,
                    is_new_user: is_new_user.unwrap_or(0) != 0,
                })
            },
        )
    }

    /// Updates tokens and expiry on an existing browser session after a server-side refresh.
    pub fn update_web_session_tokens(
        &self,
        session_id: &str,
        access_token: Option<&str>,
        refresh_token: Option<&str>,
        expires_at: &str,
        updated_at: &str,
    ) -> LedgerResult<()> {
        self.tx(|tx| {
            tx.execute(
                "UPDATE web_sessions
                 SET access_token = ?, refresh_token = COALESCE(?, refresh_token), expires_at = ?, updated_at = ?
                 WHERE session_id = ?",
                args![access_token, refresh_token, expires_at, updated_at, session_id],
            )?;
            Ok(())
        })
    }

    /// Deletes a browser session row (logout / expiry cleanup). Returns true if a row existed.
    pub fn delete_web_session(&self, session_id: &str) -> LedgerResult<bool> {
        self.tx(|tx| {
            let n = tx.execute("DELETE FROM web_sessions WHERE session_id = ?", args![session_id])?;
            Ok(n > 0)
        })
    }

    /// The owner of a benchmark: None when there is no such benchmark, Some(None) for one with no owner on record.
    pub fn benchmark_owner(&self, benchmark_id: &str) -> LedgerResult<Option<Option<String>>> {
        self.one("SELECT owner FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))
    }

    /// Creates a benchmark owned by `owner`, never overwriting: an existing id is left untouched and its owner
    /// returned (`Some(owner)`, the caller refuses with already_owned). The check and the write are one transaction.
    pub fn create_benchmark_owned(
        &self,
        bench: &BenchmarkRecord,
        initial_scorer: &ScorerRecord,
        owner: &str,
        code: Option<&crate::models::CodeRef>,
    ) -> LedgerResult<Option<Option<String>>> {
        self.tx(|tx| {
            let have: Option<Option<String>> =
                opt(tx, "SELECT owner FROM benchmarks WHERE benchmark_id = ?", args![&bench.benchmark_id], |r| r.get(0))?;
            if have.is_some() {
                return Ok(have);
            }
            Self::write_benchmark(tx, bench, initial_scorer)?;
            tx.execute("UPDATE benchmarks SET owner = ? WHERE benchmark_id = ?", args![owner, &bench.benchmark_id])?;
            if let Some(c) = code {
                Self::write_benchmark_code(tx, &bench.benchmark_id, c)?;
            }
            Ok(None)
        })
    }

    /// The GitHub repo recorded for a benchmark (None for an unknown benchmark or one with no repo on record).
    pub fn benchmark_github_repo(&self, benchmark_id: &str) -> LedgerResult<Option<String>> {
        Ok(self
            .one("SELECT github_repo FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get::<Option<String>>(0))?
            .flatten())
    }

    /// Records a benchmark's code {repo, commit?, path?}: the repo in `github_repo` (its name predates other hosts), an
    /// empty commit as NULL (a benchmark that named only its repo).
    pub fn set_benchmark_code(&self, benchmark_id: &str, code: &crate::models::CodeRef) -> LedgerResult<()> {
        self.tx(|tx| Ok(Self::write_benchmark_code(tx, benchmark_id, code)?))
    }

    fn write_benchmark_code(tx: &DbTx, benchmark_id: &str, code: &crate::models::CodeRef) -> DbResult<()> {
        let commit = Some(code.commit.trim()).filter(|c| !c.is_empty());
        tx.execute(
            "UPDATE benchmarks SET github_repo = ?, code_commit = ?, code_path = ? WHERE benchmark_id = ?",
            args![code.repo.trim(), commit, code.path.as_deref(), benchmark_id],
        )?;
        Ok(())
    }

    /// A benchmark's code {repo, commit, path} when it has a repo on record; `commit` is empty for one that named only
    /// its repo (github_repo, or a benchmark from before migration 7).
    pub fn benchmark_code_ref(&self, benchmark_id: &str) -> LedgerResult<Option<crate::models::CodeRef>> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self.one(
            "SELECT github_repo, code_commit, code_path FROM benchmarks WHERE benchmark_id = ?",
            args![benchmark_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(row.and_then(|(repo, commit, path)| {
            let repo = repo.filter(|r| !r.trim().is_empty())?;
            Some(crate::models::CodeRef { repo, commit: commit.unwrap_or_default(), path, host: None })
        }))
    }

    /// Every scorer's code on one benchmark, by scorer id (scorers with no code on record are left out).
    pub fn scorer_code_refs(&self, benchmark_id: &str) -> LedgerResult<HashMap<String, crate::models::CodeRef>> {
        type Row = (String, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Row> = self.all(
            "SELECT scorer_id, code_repo, code_commit, code_path FROM scorers WHERE benchmark_id = ?",
            args![benchmark_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, repo, commit, path)| Some((id, crate::models::CodeRef { repo: repo?, commit: commit?, path, host: None })))
            .collect())
    }

    /// Records a scorer plugin's code {repo, commit, path?}.
    pub fn set_scorer_code_ref(&self, benchmark_id: &str, scorer_id: &str, code: &crate::models::CodeRef) -> LedgerResult<()> {
        self.db.execute(
            "UPDATE scorers SET code_repo = ?, code_commit = ?, code_path = ? WHERE benchmark_id = ? AND scorer_id = ?",
            args![code.repo.trim(), code.commit.trim(), crate::github::clean_code_path(code.path.as_deref()), benchmark_id, scorer_id],
        )?;
        Ok(())
    }

    /// A scorer's code {repo, commit, path}, when one is on record.
    pub fn scorer_code_ref(&self, benchmark_id: &str, scorer_id: &str) -> LedgerResult<Option<crate::models::CodeRef>> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self.one(
            "SELECT code_repo, code_commit, code_path FROM scorers WHERE benchmark_id = ? AND scorer_id = ?",
            args![benchmark_id, scorer_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(row.and_then(|(repo, commit, path)| Some(crate::models::CodeRef { repo: repo?, commit: commit?, path, host: None })))
    }

    fn write_benchmark(tx: &DbTx, bench: &BenchmarkRecord, initial_scorer: &ScorerRecord) -> DbResult<()> {
        tx.execute(
            "INSERT INTO benchmarks
                (benchmark_id, type, current_version, status, status_reason, description, official_scorer, prior_flawed_version, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(benchmark_id) DO UPDATE SET
                type = excluded.type,
                current_version = excluded.current_version,
                status = excluded.status,
                status_reason = CASE WHEN excluded.status_reason != '' THEN excluded.status_reason ELSE benchmarks.status_reason END,
                description = CASE WHEN excluded.description != '' THEN excluded.description ELSE benchmarks.description END,
                official_scorer = excluded.official_scorer,
                prior_flawed_version = COALESCE(excluded.prior_flawed_version, benchmarks.prior_flawed_version),
                updated_at = excluded.updated_at",
            args![
                &bench.benchmark_id,
                &bench.bench_type,
                &bench.current_version,
                &bench.status,
                &bench.status_reason,
                &bench.description,
                &bench.official_scorer,
                bench.prior_flawed_version.as_deref(),
                &bench.created_at,
                &bench.updated_at,
            ],
        )?;
        tx.execute(
            "INSERT INTO benchmark_versions
                (benchmark_id, version, status, parent_version, reason, created_at)
             VALUES (?, ?, ?, NULL, ?, ?)
             ON CONFLICT(benchmark_id, version) DO NOTHING",
            args![
                &bench.benchmark_id,
                &bench.current_version,
                &bench.status,
                &bench.status_reason,
                &bench.created_at,
            ],
        )?;
        Self::write_scorer(tx, initial_scorer)?;
        Ok(())
    }

    fn write_scorer(tx: &DbTx, scorer: &ScorerRecord) -> DbResult<u64> {
        tx.execute(
            "INSERT INTO scorers (benchmark_id, scorer_id, direction, unit, description, plugin_path, floor_kind, floor, ceiling)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(benchmark_id, scorer_id) DO UPDATE SET
                direction = excluded.direction,
                unit = excluded.unit,
                description = excluded.description,
                plugin_path = COALESCE(excluded.plugin_path, scorers.plugin_path),
                floor_kind = excluded.floor_kind,
                floor = excluded.floor,
                ceiling = excluded.ceiling",
            args![
                &scorer.benchmark_id,
                &scorer.scorer_id,
                &scorer.direction,
                &scorer.unit,
                &scorer.description,
                scorer.plugin_path.as_deref(),
                &scorer.floor_kind,
                scorer.floor,
                scorer.ceiling,
            ],
        )
    }

    pub fn get_theory_scope(&self, theory_id: &str) -> LedgerResult<Option<crate::models::TheoryScope>> {
        let raw: Option<Option<String>> =
            self.one("SELECT scope_json FROM theories WHERE theory_id = ?", args![theory_id], |r| r.get(0))?;
        Ok(raw.flatten().and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn set_theory_scope(&self, theory_id: &str, scope: &crate::models::TheoryScope) -> LedgerResult<()> {
        let json = if scope == &crate::models::TheoryScope::default() {
            None
        } else {
            Some(serde_json::to_string(scope)?)
        };
        self.db.execute("UPDATE theories SET scope_json = ? WHERE theory_id = ?", args![json, theory_id])?;
        Ok(())
    }

    /// stochastic unless the benchmark says its control is a fixed reference program.
    pub fn get_control_type(&self, benchmark_id: &str) -> LedgerResult<String> {
        let v: Option<Option<String>> =
            self.one("SELECT control_type FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
        Ok(v.flatten().unwrap_or_else(|| "stochastic".to_string()))
    }

    /// Sets one benchmark column; NotFound for an unknown benchmark.
    fn set_benchmark_field(&self, sql: &str, value: Value, benchmark_id: &str) -> LedgerResult<()> {
        let n = self.db.execute(sql, &[value, benchmark_id.into()])?;
        if n == 0 {
            return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")));
        }
        Ok(())
    }

    pub fn set_control_type(&self, benchmark_id: &str, control_type: &str) -> LedgerResult<()> {
        self.set_benchmark_field("UPDATE benchmarks SET control_type = ? WHERE benchmark_id = ?", control_type.into(), benchmark_id)
    }

    /// The cell inference engine; benchmarks that never chose one use welch_t.
    pub fn get_inference_engine(&self, benchmark_id: &str) -> LedgerResult<String> {
        let v: Option<Option<String>> =
            self.one("SELECT inference_engine FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
        Ok(v.flatten().unwrap_or_else(|| "welch_t".to_string()))
    }

    pub fn set_inference_engine(&self, benchmark_id: &str, engine: &str) -> LedgerResult<()> {
        self.set_benchmark_field("UPDATE benchmarks SET inference_engine = ? WHERE benchmark_id = ?", engine.into(), benchmark_id)
    }

    pub fn get_measurement_class(&self, benchmark_id: &str) -> LedgerResult<Option<String>> {
        let v: Option<Option<String>> =
            self.one("SELECT measurement_class FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
        Ok(v.flatten())
    }

    pub fn set_measurement_class(&self, benchmark_id: &str, class: Option<&str>) -> LedgerResult<()> {
        self.set_benchmark_field("UPDATE benchmarks SET measurement_class = ? WHERE benchmark_id = ?", class.into(), benchmark_id)
    }

    pub fn get_delta_min(&self, benchmark_id: &str) -> LedgerResult<Option<f64>> {
        let v: Option<Option<f64>> =
            self.one("SELECT delta_min FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
        Ok(v.flatten())
    }

    /// (mode, note, set_at) alongside delta_min; mode defaults to "absolute".
    pub fn get_delta_min_meta(&self, benchmark_id: &str) -> LedgerResult<(String, Option<String>, Option<String>)> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self.one(
            "SELECT delta_min_mode, delta_min_note, delta_min_set_at FROM benchmarks WHERE benchmark_id = ?",
            args![benchmark_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (mode, note, at) = row.unwrap_or((None, None, None));
        Ok((mode.unwrap_or_else(|| "absolute".to_string()), note, at))
    }

    pub fn set_delta_min(
        &self,
        benchmark_id: &str,
        delta_min: Option<f64>,
        mode: &str,
        note: Option<&str>,
    ) -> LedgerResult<()> {
        let n = self.db.execute(
            "UPDATE benchmarks SET delta_min = ?, delta_min_mode = ?, delta_min_note = ?, delta_min_set_at = ?
             WHERE benchmark_id = ?",
            args![delta_min, mode, note, now_iso8601(), benchmark_id],
        )?;
        if n == 0 {
            return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")));
        }
        Ok(())
    }

    pub fn get_benchmark(&self, benchmark_id: &str) -> LedgerResult<Option<BenchmarkRecord>> {
        self.one(
            "SELECT benchmark_id, type, current_version, status, status_reason, description, official_scorer,
                    prior_flawed_version, created_at, updated_at, measurement_class
             FROM benchmarks WHERE benchmark_id = ?",
            args![benchmark_id],
            benchmark_row,
        )
    }

    pub fn list_benchmarks(
        &self,
        status: Option<&str>,
        bench_type: Option<&str>,
    ) -> LedgerResult<Vec<BenchmarkRecord>> {
        self.all(
            "SELECT benchmark_id, type, current_version, status, status_reason, description, official_scorer,
                    prior_flawed_version, created_at, updated_at, measurement_class
             FROM benchmarks
             WHERE (CAST(? AS TEXT) IS NULL OR status = ?)
               AND (CAST(? AS TEXT) IS NULL OR type = ?)
             ORDER BY created_at ASC, benchmark_id ASC",
            args![status, status, bench_type, bench_type],
            benchmark_row,
        )
    }

    pub fn list_benchmark_versions(
        &self,
        benchmark_id: &str,
    ) -> LedgerResult<Vec<BenchmarkVersionRecord>> {
        self.all(
            "SELECT benchmark_id, version, status, parent_version, reason, created_at
             FROM benchmark_versions
             WHERE benchmark_id = ?
             ORDER BY created_at ASC, version ASC",
            args![benchmark_id],
            |r| {
                Ok(BenchmarkVersionRecord {
                    benchmark_id: r.get(0)?,
                    version: r.get(1)?,
                    status: r.get(2)?,
                    parent_version: r.get(3)?,
                    reason: r.get(4)?,
                    created_at: r.get(5)?,
                })
            },
        )
    }

    pub fn set_benchmark_status(
        &self,
        benchmark_id: &str,
        status: &str,
        reason: &str,
    ) -> LedgerResult<BenchmarkRecord> {
        let now = now_iso8601();
        self.tx(|tx| {
            let cur_ver: Option<String> =
                opt(tx, "SELECT current_version FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
            let Some(cur_ver) = cur_ver else {
                return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")).into());
            };
            tx.execute(
                "UPDATE benchmarks SET status = ?, status_reason = ?, updated_at = ? WHERE benchmark_id = ?",
                args![status, reason, &now, benchmark_id],
            )?;
            tx.execute(
                "UPDATE benchmark_versions SET status = ?, reason = ? WHERE benchmark_id = ? AND version = ?",
                args![status, reason, benchmark_id, cur_ver],
            )?;
            Ok(())
        })?;
        self.get_benchmark(benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))
    }

    /// Replaces a benchmark's description and keeps the old text with who changed it, when and why. Answers with the old
    /// text; None when the benchmark says this already, and then nothing is stored.
    pub fn set_benchmark_description(&self, benchmark_id: &str, description: &str, reason: &str, changed_by: &str) -> LedgerResult<Option<String>> {
        let now = now_iso8601();
        self.tx(|tx| {
            let previous: Option<String> =
                opt(tx, "SELECT description FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
            let Some(previous) = previous else {
                return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")).into());
            };
            if previous == description {
                return Ok(None);
            }
            tx.execute(
                "INSERT INTO benchmark_description_changes (benchmark_id, seq, previous_description, reason, changed_by, changed_at)
                 SELECT ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ? FROM benchmark_description_changes WHERE benchmark_id = ?",
                args![benchmark_id, &previous, reason, changed_by, &now, benchmark_id],
            )?;
            tx.execute(
                "UPDATE benchmarks SET description = ?, updated_at = ? WHERE benchmark_id = ?",
                args![description, &now, benchmark_id],
            )?;
            Ok(Some(previous))
        })
    }

    /// The corrections to a benchmark's description, oldest first.
    pub fn list_description_changes(&self, benchmark_id: &str) -> LedgerResult<Vec<DescriptionChange>> {
        self.all(
            "SELECT previous_description, reason, changed_by, changed_at
             FROM benchmark_description_changes WHERE benchmark_id = ? ORDER BY seq ASC",
            args![benchmark_id],
            |r| Ok(DescriptionChange { previous_description: r.get(0)?, reason: r.get(1)?, changed_by: r.get(2)?, changed_at: r.get(3)? }),
        )
    }

    /// Publishes a version, which fixes the challenges `fixes` names. Answers the benchmark, the version before it and those
    /// challenges; or the refusal, with nothing written, when one of them cannot be fixed by it.
    pub fn create_benchmark_version(
        &self,
        benchmark_id: &str,
        version: &str,
        reason: &str,
        fixes: &[String],
    ) -> LedgerResult<Result<(BenchmarkRecord, String, Vec<Challenge>), Json>> {
        let now = now_iso8601();
        let published = self.tx(|tx| {
            let prev_ver: Option<String> =
                opt(tx, "SELECT current_version FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
            let Some(prev_ver) = prev_ver else {
                return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")).into());
            };
            let fixes = match crate::challenges::read_fixes(tx, benchmark_id, fixes)? {
                Ok(fixes) => fixes,
                Err(refusal) => return Ok(Err(refusal)),
            };
            tx.execute(
                "UPDATE benchmarks
                 SET prior_flawed_version = ?,
                     current_version = ?,
                     status = 'active',
                     status_reason = ?,
                     updated_at = ?
                 WHERE benchmark_id = ?",
                args![&prev_ver, version, reason, &now, benchmark_id],
            )?;
            tx.execute(
                "INSERT INTO benchmark_versions (benchmark_id, version, status, parent_version, reason, created_at)
                 VALUES (?, ?, 'active', ?, ?, ?)
                 ON CONFLICT(benchmark_id, version) DO UPDATE SET
                    status = 'active',
                    parent_version = excluded.parent_version,
                    reason = excluded.reason",
                args![benchmark_id, version, &prev_ver, reason, &now],
            )?;
            crate::challenges::mark_fixed(tx, &fixes, version)?;
            Ok(Ok((prev_ver, fixes)))
        })?;
        let (prev_ver, fixes) = match published {
            Ok(published) => published,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let bench = self
            .get_benchmark(benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))?;
        Ok(Ok((bench, prev_ver, fixes)))
    }

    // --- Scorers ---

    pub fn register_scorer(&self, scorer: &ScorerRecord) -> LedgerResult<()> {
        self.tx(|tx| Ok(Self::write_scorer(tx, scorer)?))?;
        Ok(())
    }

    /// Every registered scorer (all benchmarks), for refreshing what each plugin now declares.
    pub fn all_scorers(&self) -> LedgerResult<Vec<ScorerRecord>> {
        self.all(
            "SELECT benchmark_id, scorer_id, direction, unit, description, plugin_path, floor_kind, floor, ceiling FROM scorers
             ORDER BY benchmark_id ASC, scorer_id ASC",
            &[],
            scorer_row,
        )
    }

    pub fn list_scorers(&self, benchmark_id: &str) -> LedgerResult<Vec<ScorerRecord>> {
        self.all(
            "SELECT benchmark_id, scorer_id, direction, unit, description, plugin_path, floor_kind, floor, ceiling
             FROM scorers WHERE benchmark_id = ? ORDER BY scorer_id ASC",
            args![benchmark_id],
            scorer_row,
        )
    }

    pub fn get_scorer(
        &self,
        benchmark_id: &str,
        scorer_id: &str,
    ) -> LedgerResult<Option<ScorerRecord>> {
        self.one(
            "SELECT benchmark_id, scorer_id, direction, unit, description, plugin_path, floor_kind, floor, ceiling
             FROM scorers WHERE benchmark_id = ? AND scorer_id = ?",
            args![benchmark_id, scorer_id],
            scorer_row,
        )
    }

    pub fn set_official_scorer(&self, benchmark_id: &str, scorer_id: &str) -> LedgerResult<String> {
        let now = now_iso8601();
        self.tx(|tx| {
            let prev: Option<String> =
                opt(tx, "SELECT official_scorer FROM benchmarks WHERE benchmark_id = ?", args![benchmark_id], |r| r.get(0))?;
            let Some(prev) = prev else {
                return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")).into());
            };
            tx.execute(
                "UPDATE benchmarks SET official_scorer = ?, updated_at = ? WHERE benchmark_id = ?",
                args![scorer_id, &now, benchmark_id],
            )?;
            Ok(prev)
        })
    }

    /// Runs that establish the pre-cutoff exemption for their wave and cell: created before 2026-12-08 (the date is
    /// compared in Rust, see `before_validity_cutoff`).
    pub fn legacy_wave_runs(&self) -> LedgerResult<Vec<RunRecord>> {
        let runs = self.all(
            "SELECT run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status,
                    failure_reason, failure_category, tokens, agent_time_s, paired_control_run_id, tags_json, created_at,
                    completed_at, evidence_path, cause, analysis_ref, timed_out, runs.submitted_by,
                    users.display_name AS submitted_by_name, runs.scorer_revision
             FROM runs LEFT JOIN users ON users.user_id = runs.submitted_by
             WHERE wave IS NOT NULL ORDER BY created_at ASC, run_id ASC",
            &[],
            map_run_row,
        )?;
        Ok(runs.into_iter().filter(|r| before_validity_cutoff(&r.created_at)).collect())
    }

    pub fn record_gate(&self, gate: &crate::models::GateRecord) -> LedgerResult<()> {
        let inserted = self.db.execute(
            "INSERT INTO validity_gates (gate_id, record_json) VALUES (?, ?) ON CONFLICT(gate_id) DO NOTHING",
            args![&gate.gate_id, serde_json::to_string(gate)?],
        )?;
        if inserted == 0 {
            return Err(LedgerError::Conflict(format!("gate already exists: {}", gate.gate_id)));
        }
        Ok(())
    }

    pub fn list_gates(&self) -> LedgerResult<Vec<crate::models::GateRecord>> {
        let rows = self.all("SELECT record_json FROM validity_gates ORDER BY gate_id", &[], |r| r.get::<String>(0))?;
        let mut gates = Vec::with_capacity(rows.len());
        for row in rows {
            gates.push(serde_json::from_str(&row)?);
        }
        Ok(gates)
    }

    // --- Theories & Logs ---

    pub fn create_or_update_theory_atomic(
        &self,
        theory: &mut TheoryRecord,
        overwrite: bool,
        tool_mediated: Option<bool>,
    ) -> LedgerResult<()> {
        let req_id = normalize_id_case(theory.theory_id.trim(), "TH-");
        let name = theory.name.clone();
        let same = move |r: &Row| {
            r.get::<String>(0)
                .map(|prev| prev.trim().eq_ignore_ascii_case(name.trim()))
                .unwrap_or(false)
        };
        let guard = if overwrite {
            emcp_ids::portable::Collision::Overwrite
        } else {
            emcp_ids::portable::Collision::SameIdentity(&same)
        };
        let t = &*theory;
        let id = self.tx(|tx| {
            let id = emcp_ids::portable::resolve_id(
                tx,
                &emcp_ids::portable::SequenceTable::default(),
                &emcp_ids::portable::Entity {
                    sequence: "theory",
                    format: emcp_ids::IdFormat::new("TH-").width(3),
                    collection: "theory",
                    lookup_sql: "SELECT name FROM theories WHERE theory_id = ?",
                    ids_sql: "SELECT theory_id FROM theories",
                },
                &emcp_ids::IdRequest::from_wire(Some(&req_id)),
                "",
                &guard,
            )?;
            tx.execute(
                "INSERT INTO theories (theory_id, name, hypothesis, status, reference_url, reference_citation, created_at, tool_mediated, owner_question_id)
                 VALUES (?, ?, ?, ?, ?, ?, ?, COALESCE(?, FALSE), ?)
                 ON CONFLICT(theory_id) DO UPDATE SET
                    owner_question_id = COALESCE(excluded.owner_question_id, theories.owner_question_id),
                    name = excluded.name,
                    hypothesis = CASE WHEN excluded.hypothesis != '' THEN excluded.hypothesis ELSE theories.hypothesis END,
                    status = excluded.status,
                    tool_mediated = COALESCE(?, theories.tool_mediated),
                    reference_url = CASE WHEN excluded.reference_url != '' THEN excluded.reference_url ELSE theories.reference_url END,
                    reference_citation = CASE WHEN excluded.reference_citation != '' THEN excluded.reference_citation ELSE theories.reference_citation END",
                args![
                    &id,
                    &t.name,
                    &t.hypothesis,
                    &t.status,
                    &t.reference_url,
                    &t.reference_citation,
                    &t.created_at,
                    tool_mediated,
                    t.owner_question_id.as_deref(),
                    tool_mediated,
                ],
            )?;
            if let Some(qid) = t.owner_question_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && tx.query_optional("SELECT 1 FROM questions WHERE question_id = ?", args![qid])?.is_some()
            {
                tx.insert_ignore(
                    "question_theories",
                    &["question_id", "theory_id"],
                    args![qid, &id],
                    &["question_id", "theory_id"],
                )?;
            }
            Ok(id)
        })?;
        theory.theory_id = id;
        Ok(())
    }

    pub fn upsert_theory(&self, theory: &TheoryRecord) -> LedgerResult<()> {
        self.tx(|tx| {
            tx.execute(
                "INSERT INTO theories (theory_id, name, hypothesis, status, reference_url, reference_citation, created_at, tool_mediated, owner_question_id)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(theory_id) DO UPDATE SET
                    owner_question_id = COALESCE(excluded.owner_question_id, theories.owner_question_id),
                    name = excluded.name,
                    hypothesis = CASE WHEN excluded.hypothesis != '' THEN excluded.hypothesis ELSE theories.hypothesis END,
                    status = excluded.status,
                    tool_mediated = excluded.tool_mediated,
                    reference_url = CASE WHEN excluded.reference_url != '' THEN excluded.reference_url ELSE theories.reference_url END,
                    reference_citation = CASE WHEN excluded.reference_citation != '' THEN excluded.reference_citation ELSE theories.reference_citation END",
                args![
                    &theory.theory_id,
                    &theory.name,
                    &theory.hypothesis,
                    &theory.status,
                    &theory.reference_url,
                    &theory.reference_citation,
                    &theory.created_at,
                    theory.tool_mediated,
                    theory.owner_question_id.as_deref(),
                ],
            )?;
            if let Some(qid) = theory.owner_question_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && tx.query_optional("SELECT 1 FROM questions WHERE question_id = ?", args![qid])?.is_some()
            {
                tx.insert_ignore(
                    "question_theories",
                    &["question_id", "theory_id"],
                    args![qid, &theory.theory_id],
                    &["question_id", "theory_id"],
                )?;
            }
            Ok(())
        })
    }

    /// Who submitted a theory (None for an unknown theory or one with no submitter on record).
    pub fn theory_submitted_by(&self, theory_id: &str) -> LedgerResult<Option<String>> {
        Ok(self
            .one("SELECT submitted_by FROM theories WHERE theory_id = ?", args![theory_id], |r| r.get::<Option<String>>(0))?
            .flatten())
    }

    /// Immutable owner of a theory (falls back to `submitted_by` if `owner` is unset).
    pub fn theory_owner(&self, theory_id: &str) -> LedgerResult<Option<String>> {
        Ok(self
            .one("SELECT COALESCE(owner, submitted_by) FROM theories WHERE theory_id = ?", args![theory_id], |r| {
                r.get::<Option<String>>(0)
            })?
            .flatten())
    }

    /// Records the submitter (and immutable owner) of a theory that has none on record.
    pub fn set_theory_submitted_by(&self, theory_id: &str, who: &str) -> LedgerResult<()> {
        self.db.execute(
            "UPDATE theories SET submitted_by = COALESCE(submitted_by, ?), owner = COALESCE(owner, ?) WHERE theory_id = ?",
            args![who, who, theory_id],
        )?;
        Ok(())
    }

    /// Records the immutable owner of a theory if not yet set.
    pub fn set_theory_owner(&self, theory_id: &str, who: &str) -> LedgerResult<()> {
        self.db.execute(
            "UPDATE theories SET owner = ? WHERE theory_id = ? AND owner IS NULL",
            args![who, theory_id],
        )?;
        Ok(())
    }

    pub fn get_theory(&self, theory_id: &str) -> LedgerResult<Option<TheoryRecord>> {
        self.one(
            "SELECT theory_id, name, hypothesis, status, reference_url, reference_citation, created_at, tool_mediated, owner_question_id
             FROM theories WHERE theory_id = ?",
            args![theory_id],
            theory_row,
        )
    }

    pub fn list_theories(&self, status: Option<&str>) -> LedgerResult<Vec<TheoryRecord>> {
        self.all(
            "SELECT theory_id, name, hypothesis, status, reference_url, reference_citation, created_at, tool_mediated, owner_question_id
             FROM theories
             WHERE (CAST(? AS TEXT) IS NULL OR status = ?)
             ORDER BY theory_id ASC",
            args![status, status],
            theory_row,
        )
    }

    /// The theories run on a benchmark: name, owner, and whether those runs count, which they do when the theory competes
    /// on no question or on one that links the benchmark. One read for a whole ranking.
    pub fn theories_run_on(&self, benchmark_id: &str) -> LedgerResult<HashMap<String, (String, Option<String>, bool)>> {
        let rows = self.all(
            "SELECT t.theory_id, t.name, COALESCE(t.owner, t.submitted_by),
                    CASE WHEN NOT EXISTS
                           (SELECT 1 FROM questions q WHERE q.question_id = t.owner_question_id OR EXISTS
                              (SELECT 1 FROM question_theories qt WHERE qt.question_id = q.question_id AND qt.theory_id = t.theory_id))
                         OR EXISTS
                           (SELECT 1 FROM questions q JOIN question_benchmarks qb ON qb.question_id = q.question_id
                            WHERE qb.benchmark_id = ? AND (q.question_id = t.owner_question_id OR EXISTS
                              (SELECT 1 FROM question_theories qt WHERE qt.question_id = q.question_id AND qt.theory_id = t.theory_id)))
                         THEN 1 ELSE 0 END
             FROM theories t WHERE t.theory_id IN (SELECT theory_id FROM runs WHERE benchmark_id = ?)",
            args![benchmark_id, benchmark_id],
            |r| Ok((r.get::<String>(0)?, (r.get(1)?, r.get(2)?, r.get::<i64>(3)? == 1))),
        )?;
        Ok(rows.into_iter().collect())
    }

    /// The questions on record a theory competes on: its owner question and every question listing it in theory_ids.
    pub fn questions_of_theory(&self, theory_id: &str, owner_question_id: Option<&str>) -> LedgerResult<Vec<String>> {
        self.all(
            "SELECT question_id FROM questions
             WHERE question_id = ? OR question_id IN (SELECT question_id FROM question_theories WHERE theory_id = ?)
             ORDER BY question_id ASC",
            args![owner_question_id, theory_id],
            |r| r.get(0),
        )
    }

    /// The theories competing on a question: those it lists in theory_ids and those it owns.
    pub fn theories_of_question(&self, question_id: &str) -> LedgerResult<Vec<String>> {
        self.all(
            "SELECT theory_id FROM question_theories WHERE question_id = ?
             UNION SELECT theory_id FROM theories WHERE owner_question_id = ?
             ORDER BY 1 ASC",
            args![question_id, question_id],
            |r| r.get(0),
        )
    }

    /// The theories a question ranks, counts and is answered by: those linked to it, those proposed for it (its
    /// theories_of_question) and those with an ok run recorded for it (tags.question). Another question's theory on a shared
    /// benchmark is not one of them.
    pub fn ranked_theories(&self, question_id: &str) -> LedgerResult<Vec<String>> {
        let mut ids: BTreeSet<String> = self.theories_of_question(question_id)?.into_iter().collect();
        // the tag is read here, not in SQL: SQLite and PostgreSQL share no JSON operator
        let tagged = self.all(
            "SELECT DISTINCT r.theory_id, r.tags_json FROM runs r JOIN theories t ON t.theory_id = r.theory_id
             WHERE r.status = 'ok' AND LOWER(r.tags_json) LIKE ?",
            args![format!("%{}%", question_id.to_lowercase())],
            |r| Ok((r.get::<String>(0)?, r.get::<String>(1)?)),
        )?;
        for (theory_id, tags) in tagged {
            let tags: Json = serde_json::from_str(&tags).unwrap_or_default();
            if tags["question"].as_str().is_some_and(|q| q.eq_ignore_ascii_case(question_id)) {
                ids.insert(theory_id);
            }
        }
        Ok(ids.into_iter().collect())
    }

    // --- Research Questions ---

    /// Looks up a tombstone in `deleted_questions` by `question_id` (case-insensitive).
    pub fn get_deleted_question_tombstone(&self, question_id: &str) -> LedgerResult<Option<DeletedQuestionTombstone>> {
        let qid = question_id.trim();
        if qid.is_empty() {
            return Ok(None);
        }
        self.one(
            "SELECT question_id, deleted_at, deleted_by, detached_run_count, preserved_reanalysis_count,
                    unlinked_theory_count, unlinked_benchmark_count, unlinked_repo_count
             FROM deleted_questions
             WHERE LOWER(question_id) = LOWER(?)",
            args![qid],
            |r| {
                Ok(DeletedQuestionTombstone {
                    question_id: r.get(0)?,
                    deleted_at: r.get(1)?,
                    deleted_by: r.get(2)?,
                    detached_run_count: r.get(3)?,
                    preserved_reanalysis_count: r.get(4)?,
                    unlinked_theory_count: r.get(5)?,
                    unlinked_benchmark_count: r.get(6)?,
                    unlinked_repo_count: r.get(7)?,
                })
            },
        )
    }

    pub fn create_or_update_question_atomic(
        &self,
        q: &mut crate::models::QuestionRecord,
        overwrite: bool,
    ) -> LedgerResult<()> {
        let req_id = normalize_id_case(q.question_id.trim(), "Q");
        let title = q.title.clone();
        let same = move |r: &Row| {
            r.get::<String>(0)
                .map(|prev| prev.trim().eq_ignore_ascii_case(title.trim()))
                .unwrap_or(false)
        };
        let guard = if overwrite {
            emcp_ids::portable::Collision::Overwrite
        } else {
            emcp_ids::portable::Collision::SameIdentity(&same)
        };
        let rec = &*q;
        let id = self.tx(|tx| {
            if !req_id.is_empty()
                && let Some(prev_id) = opt(
                    tx,
                    "SELECT question_id FROM deleted_questions WHERE LOWER(question_id) = LOWER(?)",
                    args![&req_id],
                    |r| r.get::<String>(0),
                )?
            {
                return Err(TxError::Ledger(LedgerError::Conflict(format!(
                    "question_id '{prev_id}' was previously deleted and cannot be reused; choose a new question_id"
                ))));
            }
            let id = emcp_ids::portable::resolve_id(
                tx,
                &emcp_ids::portable::SequenceTable::default(),
                &question_entity(),
                &emcp_ids::IdRequest::from_wire(Some(&req_id)),
                "",
                &guard,
            )?;
            tx.execute(
                "INSERT INTO questions (question_id, title, question, status, created_at)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(question_id) DO UPDATE SET
                    title = excluded.title,
                    question = CASE WHEN excluded.question != '' THEN excluded.question ELSE questions.question END,
                    status = excluded.status",
                args![&id, &rec.title, &rec.question, &rec.status, &rec.created_at],
            )?;
            Ok(id)
        })?;
        q.question_id = id;
        Ok(())
    }

    /// Creates a question owned by `owner`, never overwriting: an existing id is left untouched and its owner returned
    /// (`Some(owner)`, the caller refuses with already_owned). A blank id is allocated. One transaction.
    pub fn create_question_owned(
        &self,
        q: &mut crate::models::QuestionRecord,
        owner: &str,
    ) -> LedgerResult<Option<Option<String>>> {
        let req_id = normalize_id_case(q.question_id.trim(), "Q");
        let rec = &*q;
        let (id, have) = self.tx(|tx| {
            if !req_id.is_empty() {
                if let Some(prev_id) = opt(
                    tx,
                    "SELECT question_id FROM deleted_questions WHERE LOWER(question_id) = LOWER(?)",
                    args![&req_id],
                    |r| r.get::<String>(0),
                )? {
                    return Err(TxError::Ledger(LedgerError::Conflict(format!(
                        "question_id '{prev_id}' was previously deleted and cannot be reused; choose a new question_id"
                    ))));
                }
                let have: Option<Option<String>> =
                    opt(tx, "SELECT owner FROM questions WHERE question_id = ?", args![&req_id], |r| r.get(0))?;
                if have.is_some() {
                    return Ok((req_id.clone(), have));
                }
            }
            let id = emcp_ids::portable::resolve_id(
                tx,
                &emcp_ids::portable::SequenceTable::default(),
                &question_entity(),
                &emcp_ids::IdRequest::from_wire(Some(&req_id)),
                "",
                &emcp_ids::portable::Collision::Overwrite,
            )?;
            tx.execute(
                "INSERT INTO questions (question_id, title, question, status, created_at, owner) VALUES (?, ?, ?, ?, ?, ?)",
                args![&id, &rec.title, &rec.question, &rec.status, &rec.created_at, owner],
            )?;
            Ok((id, None))
        })?;
        q.question_id = id;
        Ok(have)
    }

    /// The question and benchmark ids `subject` owns, each sorted (whoami). `with_unowned` also counts the rows with no
    /// owner on record: single-user (auth off) writes record none, and the one user owns everything.
    pub fn owned_by(&self, subject: &str, with_unowned: bool) -> LedgerResult<(Vec<String>, Vec<String>)> {
        Ok((
            self.all(
                "SELECT question_id FROM questions WHERE owner = ? OR (? AND owner IS NULL) ORDER BY question_id",
                args![subject, with_unowned],
                |r| r.get(0),
            )?,
            self.all(
                "SELECT benchmark_id FROM benchmarks WHERE owner = ? OR (? AND owner IS NULL) ORDER BY benchmark_id",
                args![subject, with_unowned],
                |r| r.get(0),
            )?,
        ))
    }

    /// The owner of a question: None when there is no such question, Some(None) for one with no owner on record.
    /// Whether `subject` owns the benchmark, or owns a question that links it (a runner token's gate scope).
    /// Unowned (legacy) rows grant nothing.
    pub fn owns_benchmark_or_linking_question(&self, subject: &str, benchmark_id: &str) -> LedgerResult<bool> {
        let hits: Vec<String> = self.all(
            "SELECT benchmark_id FROM benchmarks WHERE benchmark_id = ? AND owner = ?
             UNION
             SELECT qb.benchmark_id FROM question_benchmarks qb JOIN questions q ON q.question_id = qb.question_id
             WHERE qb.benchmark_id = ? AND q.owner = ?",
            args![benchmark_id, subject, benchmark_id, subject],
            |r| r.get(0),
        )?;
        Ok(!hits.is_empty())
    }

    /// Whether `subject` submitted the theory, owns its `owner_question_id`, or owns any question that links it
    /// (a runner token's `attach_theory_log` scope). Unowned (legacy) rows grant nothing.
    pub fn owns_theory_or_linking_question(&self, subject: &str, theory_id: &str) -> LedgerResult<bool> {
        let hits: Vec<String> = self.all(
            "SELECT theory_id FROM theories WHERE theory_id = ? AND submitted_by = ?
             UNION
             SELECT t.theory_id FROM theories t JOIN questions q ON q.question_id = t.owner_question_id
             WHERE t.theory_id = ? AND q.owner = ?
             UNION
             SELECT qt.theory_id FROM question_theories qt JOIN questions q ON q.question_id = qt.question_id
             WHERE qt.theory_id = ? AND q.owner = ?",
            args![theory_id, subject, theory_id, subject, theory_id, subject],
            |r| r.get(0),
        )?;
        Ok(!hits.is_empty())
    }

    pub fn question_owner(&self, question_id: &str) -> LedgerResult<Option<Option<String>>> {
        self.one("SELECT owner FROM questions WHERE question_id = ?", args![question_id], |r| r.get(0))
    }

    /// Returns `(question_id, owner, repo_url)` for every question (LEFT JOIN `question_repos`), sorted by `question_id`.
    pub fn question_repos_with_owners(&self) -> LedgerResult<Vec<(String, Option<String>, Option<String>)>> {
        self.all(
            "SELECT q.question_id, q.owner, qr.repo_url
             FROM questions q
             LEFT JOIN question_repos qr ON qr.question_id = q.question_id
             ORDER BY q.question_id",
            args![],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    /// Returns `(benchmark_id, owner, github_repo)` for every benchmark with a non-empty `github_repo`, sorted by `benchmark_id`.
    pub fn benchmark_repos_with_owners(&self) -> LedgerResult<Vec<(String, Option<String>, String)>> {
        self.all(
            "SELECT benchmark_id, owner, github_repo
             FROM benchmarks
             WHERE github_repo IS NOT NULL AND github_repo != ''
             ORDER BY benchmark_id",
            args![],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    /// The ids in `ids` that name no benchmark (blank ids are ignored, as `set_question_benchmarks` ignores them).
    pub fn missing_benchmarks(&self, ids: &[String]) -> LedgerResult<Vec<String>> {
        let mut missing = Vec::new();
        for id in ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let found = self.db.query_optional("SELECT benchmark_id FROM benchmarks WHERE benchmark_id = ?", args![id])?.is_some();
            if !found && !missing.iter().any(|m: &String| m == id) {
                missing.push(id.to_string());
            }
        }
        Ok(missing)
    }

    /// Outcome of attempting to permanently delete a question.
    /// Sets the question owner's metric for one linked benchmark, baseline, and/or lifecycle status.
    pub fn configure_question(
        &self,
        question_id: &str,
        benchmark_scorer: Option<(&str, &str)>,
        baseline: Option<(&str, &str)>,
        status: Option<&str>,
    ) -> LedgerResult<()> {
        self.tx(|tx| {
            if let Some((benchmark_id, scorer_id)) = benchmark_scorer {
                tx.execute(
                    "UPDATE question_benchmarks SET scorer_id = ? WHERE question_id = ? AND benchmark_id = ?",
                    args![scorer_id, question_id, benchmark_id],
                )?;
            }
            if let Some((arm, model)) = baseline {
                tx.execute(
                    "UPDATE questions SET baseline_arm = ?, baseline_model = ? WHERE question_id = ?",
                    args![arm, model, question_id],
                )?;
            }
            if let Some(st) = status {
                tx.execute(
                    "UPDATE questions SET status = ? WHERE question_id = ?",
                    args![st, question_id],
                )?;
            }
            Ok(())
        })
    }

    /// Changes what `c` gives and leaves the rest, in one transaction. The caller has checked the ids.
    pub fn change_question(&self, question_id: &str, c: &crate::models::QuestionChange) -> LedgerResult<()> {
        self.tx(|tx| {
            let baseline = c.baseline.as_ref();
            for (column, value) in [
                ("title", c.title.as_deref()),
                ("question", c.question.as_deref()),
                ("status", c.status.as_deref()),
                ("baseline_arm", baseline.map(|b| b.arm.as_str())),
                ("baseline_model", baseline.map(|b| b.model.as_str())),
            ] {
                if value.is_some() {
                    tx.execute(&format!("UPDATE questions SET {column} = ? WHERE question_id = ?"), args![value, question_id])?;
                }
            }
            if let Some(ids) = &c.benchmark_ids {
                write_question_benchmarks(tx, question_id, ids)?;
            }
            if let Some(ids) = &c.theory_ids {
                write_question_theories(tx, question_id, ids)?;
            }
            for (benchmark_id, scorer_id) in &c.scoring {
                tx.execute(
                    "UPDATE question_benchmarks SET scorer_id = ? WHERE question_id = ? AND benchmark_id = ?",
                    args![scorer_id, question_id, benchmark_id],
                )?;
            }
            Ok(())
        })
    }

    /// Permanently deletes a question and its plan, papers, and link rows in one transaction,
    /// while preserving all `runs` (detaching them by removing `tags.question` and recording
    /// `tags.former_question`), `question_reanalyses`, `theories` (clearing `owner_question_id`),
    /// `benchmarks`, and any remote Forgejo/GitHub repos. Records a tombstone in `deleted_questions`
    /// so the `question_id` cannot be reused.
    ///
    /// When `run_count > 0 || reanalysis_count > 0`, `confirm` must match `question_id`
    /// (case-insensitive, trimmed). When both counts are 0, `confirm` is optional (backwards-compatible),
    /// but if provided it must still match `question_id`.
    pub fn delete_question(
        &self,
        question_id: &str,
        confirm: Option<&str>,
        deleted_by: Option<&str>,
    ) -> LedgerResult<DeleteQuestionOutcome> {
        let q_norm = question_id.trim().to_ascii_uppercase();
        let deleted_at = now_iso8601();
        self.tx(|tx| {
            let exists = tx
                .query_optional("SELECT 1 FROM questions WHERE question_id = ?", args![question_id])?
                .is_some();
            if !exists {
                return Ok(DeleteQuestionOutcome::NotFound);
            }
            let tag_rows = tx.query("SELECT run_id, tags_json FROM runs", &[])?;
            let mut matching_runs: Vec<(String, serde_json::Map<String, Json>)> = Vec::new();
            for r in &tag_rows {
                let run_id: String = r.get("run_id")?;
                let raw: String = r.get("tags_json")?;
                if let Ok(Json::Object(map)) = serde_json::from_str::<Json>(&raw)
                    && map
                        .get("question")
                        .and_then(Json::as_str)
                        .is_some_and(|q| q.trim().eq_ignore_ascii_case(&q_norm))
                {
                    matching_runs.push((run_id, map));
                }
            }
            let run_count = matching_runs.len() as i64;
            let reanalysis_count: i64 = opt(
                tx,
                "SELECT COUNT(*) FROM question_reanalyses WHERE LOWER(question_id) = LOWER(?)",
                args![question_id],
                |r| r.get(0),
            )?
            .unwrap_or(0);
            let theory_count: i64 = opt(
                tx,
                "SELECT COUNT(*) FROM (
                     SELECT theory_id FROM question_theories WHERE question_id = ?
                     UNION
                     SELECT theory_id FROM theories WHERE owner_question_id = ?
                 ) AS linked_theories",
                args![question_id, question_id],
                |r| r.get(0),
            )?
            .unwrap_or(0);
            let benchmark_count: i64 = opt(
                tx,
                "SELECT COUNT(*) FROM question_benchmarks WHERE question_id = ?",
                args![question_id],
                |r| r.get(0),
            )?
            .unwrap_or(0);
            let repo_count: i64 = opt(
                tx,
                "SELECT COUNT(*) FROM question_repos WHERE question_id = ?",
                args![question_id],
                |r| r.get(0),
            )?
            .unwrap_or(0);

            let confirm_matches = confirm
                .map(|c| c.trim().eq_ignore_ascii_case(&q_norm))
                .unwrap_or(false);
            if run_count > 0 || reanalysis_count > 0 {
                if !confirm_matches {
                    return Ok(if confirm.is_some() {
                        DeleteQuestionOutcome::ConfirmMismatch {
                            run_count,
                            reanalysis_count,
                            theory_count,
                            benchmark_count,
                        }
                    } else {
                        DeleteQuestionOutcome::ConfirmRequired {
                            run_count,
                            reanalysis_count,
                            theory_count,
                            benchmark_count,
                        }
                    });
                }
            } else if let Some(c) = confirm
                && !c.trim().eq_ignore_ascii_case(&q_norm)
            {
                return Ok(DeleteQuestionOutcome::ConfirmMismatch {
                    run_count,
                    reanalysis_count,
                    theory_count,
                    benchmark_count,
                });
            }

            // Detach runs cleanly in place: remove `tags.question` and preserve provenance in `tags.former_question`.
            for (run_id, mut map) in matching_runs {
                map.remove("question");
                map.insert("former_question".to_string(), Json::String(question_id.to_string()));
                let updated_json = serde_json::to_string(&Json::Object(map))?;
                tx.execute(
                    "UPDATE runs SET tags_json = ? WHERE run_id = ?",
                    args![&updated_json, &run_id],
                )?;
            }

            // Delete only question, plan, papers, and DB link rows (never remote repos, runs, theories, benchmarks, or reanalyses).
            tx.execute("DELETE FROM plan_decisions WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM plan_edges WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM plan_run_targets WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM plan_nodes WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM experiment_plans WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM question_papers WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM question_repos WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM question_benchmarks WHERE question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM question_theories WHERE question_id = ?", args![question_id])?;
            tx.execute("UPDATE theories SET owner_question_id = NULL WHERE owner_question_id = ?", args![question_id])?;
            tx.execute("DELETE FROM stars WHERE kind = 'question' AND id = ?", args![question_id])?;
            tx.execute("DELETE FROM questions WHERE question_id = ?", args![question_id])?;

            tx.execute(
                "INSERT INTO deleted_questions (
                     question_id, deleted_at, deleted_by,
                     detached_run_count, preserved_reanalysis_count,
                     unlinked_theory_count, unlinked_benchmark_count, unlinked_repo_count
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(question_id) DO UPDATE SET
                     deleted_at = excluded.deleted_at,
                     deleted_by = excluded.deleted_by,
                     detached_run_count = excluded.detached_run_count,
                     preserved_reanalysis_count = excluded.preserved_reanalysis_count,
                     unlinked_theory_count = excluded.unlinked_theory_count,
                     unlinked_benchmark_count = excluded.unlinked_benchmark_count,
                     unlinked_repo_count = excluded.unlinked_repo_count",
                args![
                    question_id,
                    &deleted_at,
                    deleted_by,
                    run_count,
                    reanalysis_count,
                    theory_count,
                    benchmark_count,
                    repo_count,
                ],
            )?;

            Ok(DeleteQuestionOutcome::Deleted {
                detached_run_count: run_count,
                preserved_reanalysis_count: reanalysis_count,
                unlinked_theory_count: theory_count,
                unlinked_benchmark_count: benchmark_count,
                unlinked_repo_count: repo_count,
            })
        })
    }

    /// A question's baseline (arm, model) and its per-benchmark metric choices (benchmark_id -> scorer_id; a linked
    /// benchmark with no choice is ranked by its official scorer and is absent here).
    pub fn question_config(
        &self,
        question_id: &str,
    ) -> LedgerResult<(Option<crate::models::QuestionBaseline>, std::collections::BTreeMap<String, String>)> {
        let baseline = self
            .one(
                "SELECT baseline_arm, baseline_model FROM questions WHERE question_id = ?",
                args![question_id],
                |r| Ok((r.get::<Option<String>>(0)?, r.get::<Option<String>>(1)?)),
            )?
            .and_then(|(arm, model)| Some(crate::models::QuestionBaseline { arm: arm?, model: model? }));
        let scoring = self
            .all(
                "SELECT benchmark_id, scorer_id FROM question_benchmarks WHERE question_id = ? AND scorer_id IS NOT NULL",
                args![question_id],
                |r| Ok((r.get::<String>(0)?, r.get::<String>(1)?)),
            )?
            .into_iter()
            .collect();
        Ok((baseline, scoring))
    }

    pub fn upsert_question(&self, q: &crate::models::QuestionRecord) -> LedgerResult<()> {
        self.db.execute(
            "INSERT INTO questions (question_id, title, question, status, created_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(question_id) DO UPDATE SET
                title = excluded.title,
                question = CASE WHEN excluded.question != '' THEN excluded.question ELSE questions.question END,
                status = excluded.status",
            args![&q.question_id, &q.title, &q.question, &q.status, &q.created_at],
        )?;
        Ok(())
    }

    pub fn get_question(&self, question_id: &str) -> LedgerResult<Option<crate::models::QuestionRecord>> {
        self.one(
            "SELECT question_id, title, question, status, created_at FROM questions WHERE question_id = ?",
            args![question_id],
            question_row,
        )
    }

    pub fn list_questions(&self, status: Option<&str>) -> LedgerResult<Vec<crate::models::QuestionRecord>> {
        self.all(
            "SELECT question_id, title, question, status, created_at
             FROM questions
             WHERE (CAST(? AS TEXT) IS NULL OR status = ?)
             ORDER BY created_at ASC, question_id ASC",
            args![status, status],
            question_row,
        )
    }

    /// Replaces a question's benchmarks. A benchmark that stays linked keeps the question's metric for it; one that
    /// is dropped loses it.
    pub fn set_question_benchmarks(&self, question_id: &str, ids: &[String]) -> LedgerResult<()> {
        self.tx(|tx| Ok(write_question_benchmarks(tx, question_id, ids)?))
    }

    pub fn add_question_theory(&self, question_id: &str, theory_id: &str) -> LedgerResult<()> {
        let q = question_id.trim();
        let t = theory_id.trim();
        if q.is_empty() || t.is_empty() {
            return Ok(());
        }
        self.tx(|tx| {
            tx.insert_ignore(
                "question_theories",
                &["question_id", "theory_id"],
                args![q, t],
                &["question_id", "theory_id"],
            )?;
            Ok(())
        })
    }

    pub fn set_question_theories(&self, question_id: &str, ids: &[String]) -> LedgerResult<()> {
        self.tx(|tx| Ok(write_question_theories(tx, question_id, ids)?))
    }

    pub fn list_question_benchmarks(&self, question_id: &str) -> LedgerResult<Vec<String>> {
        self.all(
            "SELECT benchmark_id FROM question_benchmarks WHERE question_id = ? ORDER BY benchmark_id ASC",
            args![question_id],
            |r| r.get(0),
        )
    }

    pub fn insert_theory_log(&self, log: &TheoryLogRecord) -> LedgerResult<()> {
        let run_ids_json = serde_json::to_string(&log.run_ids)?;
        self.db.execute(
            "INSERT INTO theory_logs (log_id, theory_id, kind, author, run_ids_json, body, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            args![&log.log_id, &log.theory_id, &log.kind, &log.author, run_ids_json, &log.body, &log.created_at],
        )?;
        Ok(())
    }

    pub fn list_theory_logs(&self, theory_id: &str) -> LedgerResult<Vec<TheoryLogRecord>> {
        self.all(
            "SELECT log_id, theory_id, kind, author, run_ids_json, body, created_at
             FROM theory_logs WHERE theory_id = ? ORDER BY created_at ASC, log_id ASC",
            args![theory_id],
            |r| {
                let run_ids_str: String = r.get(4)?;
                let run_ids: Vec<String> = serde_json::from_str(&run_ids_str).unwrap_or_default();
                Ok(TheoryLogRecord {
                    log_id: r.get(0)?,
                    theory_id: r.get(1)?,
                    kind: r.get(2)?,
                    author: r.get(3)?,
                    run_ids,
                    body: r.get(5)?,
                    created_at: r.get(6)?,
                })
            },
        )
    }

    pub fn count_theory_logs(&self, theory_id: &str) -> LedgerResult<usize> {
        let cnt: i64 = self.db.query_one("SELECT COUNT(*) FROM theory_logs WHERE theory_id = ?", args![theory_id])?.get(0)?;
        Ok(cnt as usize)
    }

    pub fn benchmarks_tested_by_theory(&self, theory_id: &str) -> LedgerResult<Vec<String>> {
        self.all(
            "SELECT DISTINCT benchmark_id FROM runs WHERE theory_id = ? ORDER BY benchmark_id ASC",
            args![theory_id],
            |r| r.get(0),
        )
    }

    // --- Runs & Outcomes ---

    pub fn allocate_and_upsert_run_with_outcomes(
        &self,
        run: &mut RunRecord,
        outcomes: &[OutcomeRecord],
        overwrite: bool,
    ) -> LedgerResult<usize> {
        Ok(self.write_run(run, outcomes, overwrite, None)?.unwrap_or_default())
    }

    /// Writes a submitted run (submit_run) with its provenance, in one transaction: an existing run id is left
    /// untouched and None returned (the caller refuses with already_exists). Otherwise as
    /// `allocate_and_upsert_run_with_outcomes` (a blank or "auto" id is allocated); returns the outcome count.
    pub fn insert_submitted_run(
        &self,
        run: &mut RunRecord,
        outcomes: &[OutcomeRecord],
        sub: &crate::models::RunProvenance,
    ) -> LedgerResult<Option<usize>> {
        self.write_run(run, outcomes, false, Some(sub))
    }

    fn write_run(
        &self,
        run: &mut RunRecord,
        outcomes: &[OutcomeRecord],
        overwrite: bool,
        submission: Option<&crate::models::RunProvenance>,
    ) -> LedgerResult<Option<usize>> {
        let slug = |s: &str| -> String {
            s.chars()
                .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
                .collect::<String>()
                .trim_matches('-')
                .to_string()
        };
        let suffix = format!("-{}-{}", slug(&run.benchmark_id), slug(&run.arm));
        let (rb, ra, rm) = (run.benchmark_id.clone(), run.arm.clone(), run.model.clone());
        let same = move |r: &Row| {
            match (r.get::<String>(0), r.get::<String>(1), r.get::<String>(2)) {
                (Ok(b), Ok(a), Ok(m)) => b == rb && a == ra && m == rm,
                _ => false,
            }
        };
        let guard = if overwrite {
            emcp_ids::portable::Collision::Overwrite
        } else {
            emcp_ids::portable::Collision::SameIdentity(&same)
        };
        let tags_json = serde_json::to_string(&run.tags)?;
        let requested = run.run_id.trim().to_string();
        let mut record = run.clone();
        let written = self.tx(|tx| {
            if submission.is_some()
                && !requested.is_empty()
                && !requested.eq_ignore_ascii_case("auto")
                && tx.query_optional("SELECT run_id FROM runs WHERE run_id = ?", args![&requested])?.is_some()
            {
                return Ok(None);
            }
            record.run_id = emcp_ids::portable::resolve_id(
                tx,
                &emcp_ids::portable::SequenceTable::default(),
                &emcp_ids::portable::Entity {
                    sequence: "run",
                    format: emcp_ids::IdFormat::new("run-").width(6),
                    collection: "run",
                    lookup_sql: "SELECT benchmark_id, arm, model FROM runs WHERE run_id = ?",
                    ids_sql: "SELECT run_id FROM runs",
                },
                &emcp_ids::IdRequest::from_wire(Some(&requested)),
                &suffix,
                &guard,
            )?;
            write_run_row(tx, &record, &tags_json)?;
            for o in outcomes {
                write_outcome(tx, &record.run_id, o)?;
            }
            if record.arm == "CONTROL" {
                invalidate_cell_scores(tx, &record.benchmark_id, &record.benchmark_rev, &record.model)?;
            } else {
                tx.execute("DELETE FROM run_scores WHERE run_id = ?", args![&record.run_id])?;
            }
            let count = count_outcomes(tx, &record.run_id)?;
            if let Some(sub) = submission {
                tx.execute(
                    "UPDATE runs SET submitted_by = ?, code_repo = ?, code_commit = ?, code_path = ?, reproduced_by = ? WHERE run_id = ?",
                    args![
                        sub.submitted_by.as_deref(),
                        sub.code_repo.as_deref(),
                        sub.code_commit.as_deref(),
                        sub.code_path.as_deref(),
                        sub.reproduced_by.as_deref(),
                        &record.run_id,
                    ],
                )?;
            }
            Ok(Some((record.run_id.clone(), count as usize)))
        })?;
        Ok(written.map(|(id, count)| {
            run.run_id = id;
            count
        }))
    }

    /// Certifies a run as `by`, once: Ok(None) when it is now certified, Ok(Some(certifier)) when it already was (left
    /// untouched). The check and the write are one statement; the read of an existing certifier shares its transaction.
    pub fn certify_run(&self, run_id: &str, by: &str, note: Option<&str>) -> LedgerResult<Option<String>> {
        let now = now_iso8601();
        self.tx(|tx| {
            let n = tx.execute(
                "UPDATE runs SET certified_by = ?, certified_at = ?, certification_note = ? WHERE run_id = ? AND certified_by IS NULL",
                args![by, &now, note, run_id],
            )?;
            if n == 1 {
                return Ok(None);
            }
            Ok(opt(tx, "SELECT certified_by FROM runs WHERE run_id = ?", args![run_id], |r| r.get::<Option<String>>(0))?.flatten())
        })
    }

    /// Certification metadata for one run: `(certified_by, certified_at, certification_note)` when certified.
    pub fn run_certification(&self, run_id: &str) -> LedgerResult<Option<(String, Option<String>, Option<String>)>> {
        let row = self.all(
            "SELECT certified_by, certified_at, certification_note FROM runs WHERE run_id = ?",
            args![run_id],
            |r| Ok((r.get::<Option<String>>(0)?, r.get::<Option<String>>(1)?, r.get::<Option<String>>(2)?)),
        )?.into_iter().next();
        Ok(row.and_then(|(by, at, note)| by.map(|b| (b, at, note))))
    }

    /// Each run's certification on one benchmark: run_id -> (certified, reproduced_by). A certification belongs to the
    /// benchmark, so it is the same in every question that includes it.
    pub fn run_certifications(&self, benchmark_id: &str) -> LedgerResult<HashMap<String, (bool, Option<String>)>> {
        Ok(self
            .all(
                "SELECT run_id, certified_by, reproduced_by FROM runs WHERE benchmark_id = ?",
                args![benchmark_id],
                |r| Ok((r.get::<String>(0)?, (r.get::<Option<String>>(1)?.is_some(), r.get::<Option<String>>(2)?))),
            )?
            .into_iter()
            .collect())
    }

    /// Every (benchmark_id, model) pair the ledger holds runs for.
    pub fn run_models_by_benchmark(&self) -> LedgerResult<Vec<(String, String)>> {
        self.all("SELECT DISTINCT benchmark_id, model FROM runs ORDER BY model, benchmark_id", &[], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Every model the ledger holds runs for, sorted.
    pub fn run_models(&self) -> LedgerResult<Vec<String>> {
        self.all("SELECT DISTINCT model FROM runs ORDER BY model", &[], |r| r.get(0))
    }

    /// A run's submitter, code, reproduction label and certification (None for an unknown run).
    pub fn run_provenance(&self, run_id: &str) -> LedgerResult<Option<crate::models::RunProvenance>> {
        Ok(self.run_provenances(&[run_id])?.remove(run_id))
    }

    /// `run_provenance` of several runs, by run id (an unknown run has no entry).
    pub fn run_provenances(&self, run_ids: &[&str]) -> LedgerResult<HashMap<String, crate::models::RunProvenance>> {
        Ok(self
            .for_run_ids(
                "SELECT submitted_by, code_repo, code_commit, reproduced_by, certified_by, certified_at, certification_note, code_path, run_id
                 FROM runs WHERE run_id IN (?)",
                run_ids,
                |r| {
                    Ok((r.get::<String>(8)?, crate::models::RunProvenance {
                        submitted_by: r.get(0)?,
                        code_repo: r.get(1)?,
                        code_commit: r.get(2)?,
                        reproduced_by: r.get(3)?,
                        certified_by: r.get(4)?,
                        certified_at: r.get(5)?,
                        certification_note: r.get(6)?,
                        code_path: r.get(7)?,
                    }))
                },
            )?
            .into_iter()
            .collect())
    }

    pub fn upsert_run_with_outcomes(
        &self,
        run: &RunRecord,
        outcomes: &[OutcomeRecord],
    ) -> LedgerResult<usize> {
        let tags_json = serde_json::to_string(&run.tags)?;
        let total = self.tx(|tx| {
            write_run_row(tx, run, &tags_json)?;
            for o in outcomes {
                write_outcome(tx, &run.run_id, o)?;
            }
            // Invalidate cached scores for this run; if CONTROL, invalidate all runs on this (benchmark, rev, model)
            // because prior-dependent scorers (like jeffreys_net_bits) depend on control outcomes.
            if run.arm == "CONTROL" {
                invalidate_cell_scores(tx, &run.benchmark_id, &run.benchmark_rev, &run.model)?;
            } else {
                tx.execute("DELETE FROM run_scores WHERE run_id = ?", args![&run.run_id])?;
            }
            Ok(count_outcomes(tx, &run.run_id)?)
        })?;
        Ok(total as usize)
    }

    /// (benchmark_id, benchmark_rev, model, arm) of a run, or NotFound.
    fn run_cell(tx: &DbTx, run_id: &str) -> TxResult<(String, String, String, String)> {
        opt(
            tx,
            "SELECT benchmark_id, benchmark_rev, model, arm FROM runs WHERE run_id = ?",
            args![run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")).into())
    }

    pub fn append_outcomes(&self, run_id: &str, outcomes: &[OutcomeRecord]) -> LedgerResult<usize> {
        let total = self.tx(|tx| {
            let (bench_id, bench_rev, model, arm) = Self::run_cell(tx, run_id)?;
            for o in outcomes {
                write_outcome(tx, run_id, o)?;
            }
            if arm == "CONTROL" {
                invalidate_cell_scores(tx, &bench_id, &bench_rev, &model)?;
            } else {
                tx.execute("DELETE FROM run_scores WHERE run_id = ?", args![run_id])?;
            }
            Ok(count_outcomes(tx, run_id)?)
        })?;
        Ok(total as usize)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_run(
        &self,
        run_id: &str,
        status: &str,
        tokens: Option<i64>,
        agent_time_s: Option<f64>,
        failure_reason: Option<&str>,
        failure_category: Option<&str>,
        cause: Option<&str>,
        analysis_ref: Option<&str>,
        evidence_path: Option<&str>,
        timed_out: Option<bool>,
    ) -> LedgerResult<(RunRecord, usize)> {
        let now = now_iso8601();
        let total = self.tx(|tx| {
            let (bench_id, bench_rev, model, arm) = Self::run_cell(tx, run_id)?;
            tx.execute(
                "UPDATE runs
                 SET status = ?,
                     tokens = COALESCE(?, tokens),
                     agent_time_s = COALESCE(?, agent_time_s),
                     failure_reason = ?,
                     failure_category = COALESCE(?, failure_category),
                     completed_at = ?,
                     evidence_path = COALESCE(?, evidence_path), cause = ?, analysis_ref = ?,
                     timed_out = COALESCE(?, timed_out)
                 WHERE run_id = ?",
                args![
                    status,
                    tokens,
                    agent_time_s,
                    failure_reason,
                    failure_category,
                    &now,
                    evidence_path,
                    cause,
                    analysis_ref,
                    timed_out,
                    run_id,
                ],
            )?;
            if arm == "CONTROL" {
                invalidate_cell_scores(tx, &bench_id, &bench_rev, &model)?;
            }
            Ok(count_outcomes(tx, run_id)?)
        })?;
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))?;
        Ok((run, total as usize))
    }

    pub fn set_run_evidence(&self, run_id: &str, evidence_path: &str) -> LedgerResult<RunRecord> {
        let n = self.db.execute("UPDATE runs SET evidence_path = ? WHERE run_id = ?", args![evidence_path, run_id])?;
        if n == 0 {
            return Err(LedgerError::NotFound(format!("unknown run_id: {run_id}")));
        }
        self.get_run(run_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))
    }

    /// Updates `runs.theory_id` in place without mutating outcomes, cached scores, status, or gates, and keeps the theory
    /// before it with who changed it, when and why. The theory the run has already changes and stores nothing.
    pub fn set_run_theory(&self, run_id: &str, theory_id: &str, reason: Option<&str>, changed_by: &str) -> LedgerResult<RunRecord> {
        let now = now_iso8601();
        self.tx(|tx| {
            let previous: Option<Option<String>> = opt(tx, "SELECT theory_id FROM runs WHERE run_id = ?", args![run_id], |r| r.get(0))?;
            let Some(previous) = previous else {
                return Err(LedgerError::NotFound(format!("unknown run_id: {run_id}")).into());
            };
            if previous.as_deref() == Some(theory_id) {
                return Ok(());
            }
            tx.execute(
                "INSERT INTO run_theory_changes (run_id, seq, previous_theory_id, theory_id, reason, changed_by, changed_at)
                 SELECT ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ?, ? FROM run_theory_changes WHERE run_id = ?",
                args![run_id, previous.as_deref(), theory_id, reason, changed_by, &now, run_id],
            )?;
            tx.execute("UPDATE runs SET theory_id = ? WHERE run_id = ?", args![theory_id, run_id])?;
            Ok(())
        })?;
        self.get_run(run_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))
    }

    /// The changes to a run's theory since it was recorded, oldest first.
    pub fn list_run_theory_changes(&self, run_id: &str) -> LedgerResult<Vec<RunTheoryChange>> {
        self.all(
            "SELECT previous_theory_id, theory_id, reason, changed_by, changed_at
             FROM run_theory_changes WHERE run_id = ? ORDER BY seq ASC",
            args![run_id],
            |r| {
                Ok(RunTheoryChange {
                    previous_theory_id: r.get(0)?,
                    theory_id: r.get(1)?,
                    reason: r.get(2)?,
                    changed_by: r.get(3)?,
                    changed_at: r.get(4)?,
                })
            },
        )
    }

    /// Marks the given runs invalid (skipping ones already invalid) and drops cached control scores of
    /// every (benchmark, rev, model) whose CONTROL runs changed. Returns (invalidated, already_invalid).
    pub fn invalidate_runs(
        &self,
        run_ids: &[String],
        reason: &str,
        failure_category: Option<&str>,
        cause: &str,
        analysis_ref: Option<&str>,
    ) -> LedgerResult<(Vec<RunRecord>, Vec<String>)> {
        let now = now_iso8601();
        let (changed, already) = self.tx(|tx| {
            let mut changed: Vec<String> = Vec::new();
            let mut already: Vec<String> = Vec::new();
            for id in run_ids {
                let row: Option<(String, String, String, String, String)> = opt(
                    tx,
                    "SELECT benchmark_id, benchmark_rev, model, arm, status FROM runs WHERE run_id = ?",
                    args![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?;
                let Some((bench_id, bench_rev, model, arm, status)) = row else {
                    return Err(LedgerError::NotFound(format!("unknown run_id: {id}")).into());
                };
                if status == "invalid" {
                    already.push(id.clone());
                    continue;
                }
                tx.execute(
                    "UPDATE runs SET status = 'invalid', failure_reason = ?,
                        failure_category = COALESCE(?, failure_category),
                        completed_at = COALESCE(completed_at, ?), cause = ?, analysis_ref = ?
                     WHERE run_id = ?",
                    args![reason, failure_category, &now, cause, analysis_ref, id],
                )?;
                if arm == "CONTROL" {
                    invalidate_cell_scores(tx, &bench_id, &bench_rev, &model)?;
                }
                changed.push(id.clone());
            }
            Ok((changed, already))
        })?;
        let mut out = Vec::new();
        for id in changed {
            if let Some(r) = self.get_run(&id)? {
                out.push(r);
            }
        }
        Ok((out, already))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_run_status(
        &self,
        run_id: &str,
        status: &str,
        reason: &str,
        failure_category: Option<&str>,
        cause: Option<&str>,
        analysis_ref: Option<&str>,
        timed_out: bool,
    ) -> LedgerResult<RunRecord> {
        self.tx(|tx| {
            let (bench_id, bench_rev, model, arm) = Self::run_cell(tx, run_id)?;
            tx.execute(
                "UPDATE runs SET status = ?, failure_reason = ?, failure_category = COALESCE(?, failure_category), cause = ?, analysis_ref = ?, timed_out = timed_out OR ?
                 WHERE run_id = ?",
                args![status, reason, failure_category, cause, analysis_ref, timed_out, run_id],
            )?;
            if arm == "CONTROL" {
                invalidate_cell_scores(tx, &bench_id, &bench_rev, &model)?;
            }
            Ok(())
        })?;
        self.get_run(run_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))
    }

    pub fn get_run(&self, run_id: &str) -> LedgerResult<Option<RunRecord>> {
        self.one(
            "SELECT run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status,
                    failure_reason, failure_category, tokens, agent_time_s,
                    paired_control_run_id, tags_json, created_at, completed_at, evidence_path, cause, analysis_ref, timed_out,
             runs.submitted_by, users.display_name AS submitted_by_name, runs.scorer_revision
             FROM runs LEFT JOIN users ON users.user_id = runs.submitted_by WHERE run_id = ?",
            args![run_id],
            map_run_row,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_runs(
        &self,
        benchmark_id: Option<&str>,
        benchmark_rev: Option<&str>,
        model: Option<&str>,
        arm: Option<&str>,
        theory_id: Option<&str>,
        status: Option<&str>,
        wave: Option<&str>,
    ) -> LedgerResult<Vec<RunRecord>> {
        self.all(
            "SELECT run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status,
                    failure_reason, failure_category, tokens, agent_time_s,
                    paired_control_run_id, tags_json, created_at, completed_at, evidence_path, cause, analysis_ref, timed_out,
             runs.submitted_by, users.display_name AS submitted_by_name, runs.scorer_revision
             FROM runs LEFT JOIN users ON users.user_id = runs.submitted_by
             WHERE (CAST(? AS TEXT) IS NULL OR benchmark_id = ?)
               AND (CAST(? AS TEXT) IS NULL OR benchmark_rev = ?)
               AND (CAST(? AS TEXT) IS NULL OR model = ?)
               AND (CAST(? AS TEXT) IS NULL OR arm = ?)
               AND (CAST(? AS TEXT) IS NULL OR theory_id = ?)
               AND (CAST(? AS TEXT) IS NULL OR status = ?)
               AND (CAST(? AS TEXT) IS NULL OR wave = ?)
             ORDER BY created_at ASC, run_id ASC",
            args![
                benchmark_id, benchmark_id,
                benchmark_rev, benchmark_rev,
                model, model,
                arm, arm,
                theory_id, theory_id,
                status, status,
                wave, wave,
            ],
            map_run_row,
        )
    }

    /// One page of runs for GET /api/v1/runs and `list_runs`, each with its official scorer's last cached
    /// score (null until scored), and the count of every run matching the same filters.
    pub fn list_runs_page(
        &self,
        f: &crate::models::ListRunsReq,
        limit: u64,
        offset: u64,
        desc: bool,
    ) -> LedgerResult<(Vec<(RunRecord, Option<f64>)>, u64)> {
        let question = f.resolved_question().map_err(LedgerError::BadRequest)?;
        let filters: Vec<Value> = [&f.benchmark_id, &f.benchmark_rev, &f.model, &f.arm, &f.theory_id, &f.status, &f.wave]
            .into_iter()
            .flat_map(|v| [Value::from(v.as_deref()), Value::from(v.as_deref())])
            .collect();
        let order = if desc {
            "runs.created_at DESC, runs.run_id DESC"
        } else {
            "runs.created_at ASC, runs.run_id ASC"
        };
        const BASE_SQL: &str = "SELECT run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status,
                    failure_reason, failure_category, tokens, agent_time_s,
                    paired_control_run_id, tags_json, created_at, completed_at, evidence_path, cause, analysis_ref, timed_out,
             runs.submitted_by, users.display_name AS submitted_by_name, runs.scorer_revision,
             (SELECT rs.value FROM run_scores rs JOIN benchmarks b ON b.benchmark_id = runs.benchmark_id
               WHERE rs.run_id = runs.run_id AND rs.scorer_id = b.official_scorer
               ORDER BY rs.computed_at DESC LIMIT 1) AS score
             FROM runs LEFT JOIN users ON users.user_id = runs.submitted_by
             WHERE (CAST(? AS TEXT) IS NULL OR runs.benchmark_id = ?)
               AND (CAST(? AS TEXT) IS NULL OR runs.benchmark_rev = ?)
               AND (CAST(? AS TEXT) IS NULL OR runs.model = ?)
               AND (CAST(? AS TEXT) IS NULL OR runs.arm = ?)
               AND (CAST(? AS TEXT) IS NULL OR runs.theory_id = ?)
               AND (CAST(? AS TEXT) IS NULL OR runs.status = ?)
               AND (CAST(? AS TEXT) IS NULL OR runs.wave = ?)";
        if let Some(q_norm) = question {
            // Portable strict filter by tags.question (SQLite + PostgreSQL without dialect JSON ops).
            let sql = if desc {
                "SELECT run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status,
                        failure_reason, failure_category, tokens, agent_time_s,
                        paired_control_run_id, tags_json, created_at, completed_at, evidence_path, cause, analysis_ref, timed_out,
                 runs.submitted_by, users.display_name AS submitted_by_name, runs.scorer_revision,
                 (SELECT rs.value FROM run_scores rs JOIN benchmarks b ON b.benchmark_id = runs.benchmark_id
                   WHERE rs.run_id = runs.run_id AND rs.scorer_id = b.official_scorer
                   ORDER BY rs.computed_at DESC LIMIT 1) AS score
                 FROM runs LEFT JOIN users ON users.user_id = runs.submitted_by
                 WHERE (CAST(? AS TEXT) IS NULL OR runs.benchmark_id = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.benchmark_rev = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.model = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.arm = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.theory_id = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.status = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.wave = ?)
                 ORDER BY runs.created_at DESC, runs.run_id DESC"
            } else {
                "SELECT run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status,
                        failure_reason, failure_category, tokens, agent_time_s,
                        paired_control_run_id, tags_json, created_at, completed_at, evidence_path, cause, analysis_ref, timed_out,
                 runs.submitted_by, users.display_name AS submitted_by_name, runs.scorer_revision,
                 (SELECT rs.value FROM run_scores rs JOIN benchmarks b ON b.benchmark_id = runs.benchmark_id
                   WHERE rs.run_id = runs.run_id AND rs.scorer_id = b.official_scorer
                   ORDER BY rs.computed_at DESC LIMIT 1) AS score
                 FROM runs LEFT JOIN users ON users.user_id = runs.submitted_by
                 WHERE (CAST(? AS TEXT) IS NULL OR runs.benchmark_id = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.benchmark_rev = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.model = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.arm = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.theory_id = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.status = ?)
                   AND (CAST(? AS TEXT) IS NULL OR runs.wave = ?)
                 ORDER BY runs.created_at ASC, runs.run_id ASC"
            };
            let rows = self.db.query(sql, &filters)?;
            let matched: Vec<(RunRecord, Option<f64>)> = rows
                .iter()
                .map(|r| Ok((map_run_row(r)?, r.get::<Option<f64>>("score")?)))
                .collect::<DbResult<Vec<_>>>()?
                .into_iter()
                .filter(|(run, _)| {
                    run.tags
                        .get("question")
                        .and_then(Json::as_str)
                        .is_some_and(|q| q.trim().eq_ignore_ascii_case(&q_norm))
                })
                .collect();
            let total = matched.len() as u64;
            let page = matched
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .collect();
            return Ok((page, total));
        }
        let (rows, total) = self.db.query_page(
            BASE_SQL,
            order,
            &filters,
            limit,
            offset,
        )?;
        let runs = rows.iter()
            .map(|r| Ok((map_run_row(r)?, r.get::<Option<f64>>("score")?)))
            .collect::<DbResult<Vec<_>>>()?;
        Ok((runs, total))
    }

    /// The official scorer's last cached score of one run (null until scored): the `score` a run list row carries.
    pub fn cached_official_score(&self, run_id: &str) -> LedgerResult<Option<f64>> {
        Ok(self.cached_official_score_entry(run_id)?.map(|(v, _)| v))
    }

    /// The official scorer's last cached `(value, details_json)` for one run, or None if not cached.
    pub fn cached_official_score_entry(&self, run_id: &str) -> LedgerResult<Option<(f64, String)>> {
        Ok(self.one(
            "SELECT rs.value, rs.details_json FROM run_scores rs JOIN runs ON runs.run_id = rs.run_id
             JOIN benchmarks b ON b.benchmark_id = runs.benchmark_id
             WHERE rs.run_id = ? AND rs.scorer_id = b.official_scorer
             ORDER BY rs.computed_at DESC LIMIT 1",
            args![run_id],
            |r| Ok((r.get::<f64>(0)?, r.get::<String>(1)?)),
        )?)
    }

    /// Replace a run's outcomes in place, snapshot its prior score/status/rev into `run_rescores`, update
    /// `scorer_revision` (and optionally restore `invalid -> ok` or align `benchmark_rev` to `current_version`),
    /// and invalidate affected `run_scores` cache rows.
    #[allow(clippy::too_many_arguments)]
    pub fn rescore_run(
        &self,
        rescore_id: &str,
        run_id: &str,
        outcomes: &[OutcomeRecord],
        scorer_revision: &str,
        reason: &str,
        rescored_by: Option<&str>,
        previous_score: Option<(f64, String)>,
        restore_valid: bool,
        align_benchmark_rev: bool,
    ) -> LedgerResult<crate::models::RunRescoreRecord> {
        let now = now_iso8601();
        self.tx(|tx| {
            let row: Option<(String, String, String, String, String, Option<String>, Option<String>, Option<String>, Option<String>)> = opt(
                tx,
                "SELECT benchmark_id, benchmark_rev, model, arm, status, failure_reason, cause, analysis_ref, scorer_revision
                 FROM runs WHERE run_id = ?",
                args![run_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )?;
            let Some((bench_id, prev_rev, model, arm, prev_status, prev_failure_reason, prev_cause, prev_analysis_ref, prev_scorer_rev)) = row else {
                return Err(LedgerError::NotFound(format!("unknown run_id: {run_id}")).into());
            };
            let current_version: String = opt(
                tx,
                "SELECT current_version FROM benchmarks WHERE benchmark_id = ?",
                args![&bench_id],
                |r| r.get(0),
            )?
            .unwrap_or_else(|| prev_rev.clone());
            let prev_outcome_count = count_outcomes(tx, run_id)? as usize;
            let restoring = restore_valid && prev_status == "invalid";
            let new_status = if restoring { "ok".to_string() } else { prev_status.clone() };
            let new_rev = if align_benchmark_rev { current_version } else { prev_rev.clone() };
            let new_failure_reason = if restoring { None } else { prev_failure_reason.clone() };
            let new_cause = if restoring { None } else { prev_cause.clone() };
            let new_analysis_ref = if restoring { None } else { prev_analysis_ref };
            let (prev_score_val, prev_details_json) = match &previous_score {
                Some((v, d)) => (Some(*v), Some(d.as_str())),
                None => (None, None),
            };
            let prev_details_val = prev_details_json
                .and_then(|s| serde_json::from_str::<Json>(s).ok());
            let seq: i64 = tx
                .query_one(
                    "SELECT COALESCE(MAX(seq), 0) + 1 FROM run_rescores WHERE run_id = ?",
                    args![run_id],
                )?
                .get(0)?;

            tx.execute(
                "INSERT INTO run_rescores (
                    rescore_id, run_id, seq, scorer_revision, reason, rescored_by, rescored_at,
                    previous_scorer_revision, previous_score, previous_score_details_json,
                    previous_outcome_count, previous_status, previous_benchmark_rev,
                    previous_failure_reason, previous_cause,
                    new_outcome_count, new_status, new_benchmark_rev
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                args![
                    rescore_id,
                    run_id,
                    seq,
                    scorer_revision,
                    reason,
                    rescored_by,
                    &now,
                    prev_scorer_rev.as_deref(),
                    prev_score_val,
                    prev_details_json,
                    prev_outcome_count as i64,
                    &prev_status,
                    &prev_rev,
                    prev_failure_reason.as_deref(),
                    prev_cause.as_deref(),
                    outcomes.len() as i64,
                    &new_status,
                    &new_rev,
                ],
            )?;

            tx.execute("DELETE FROM outcomes WHERE run_id = ?", args![run_id])?;
            for o in outcomes {
                write_outcome(tx, run_id, o)?;
            }
            let new_outcome_count = count_outcomes(tx, run_id)? as usize;

            tx.execute(
                "UPDATE runs
                 SET scorer_revision = ?, benchmark_rev = ?, status = ?,
                     failure_reason = ?, cause = ?, analysis_ref = ?
                 WHERE run_id = ?",
                args![
                    scorer_revision,
                    &new_rev,
                    &new_status,
                    new_failure_reason.as_deref(),
                    new_cause.as_deref(),
                    new_analysis_ref.as_deref(),
                    run_id,
                ],
            )?;

            tx.execute("DELETE FROM run_scores WHERE run_id = ?", args![run_id])?;
            if arm == "CONTROL" {
                invalidate_cell_scores(tx, &bench_id, &prev_rev, &model)?;
                if new_rev != prev_rev {
                    invalidate_cell_scores(tx, &bench_id, &new_rev, &model)?;
                }
            }

            Ok(crate::models::RunRescoreRecord {
                rescore_id: rescore_id.to_string(),
                run_id: run_id.to_string(),
                seq,
                scorer_revision: scorer_revision.to_string(),
                reason: reason.to_string(),
                rescored_by: rescored_by.map(str::to_string),
                rescored_at: now.clone(),
                previous_scorer_revision: prev_scorer_rev,
                previous_score: prev_score_val,
                previous_score_details: prev_details_val,
                previous_outcome_count: prev_outcome_count,
                previous_status: prev_status,
                previous_benchmark_rev: prev_rev,
                previous_failure_reason: prev_failure_reason,
                previous_cause: prev_cause,
                new_outcome_count,
                new_status,
                new_benchmark_rev: new_rev,
            })
        })
    }

    pub fn list_run_rescores(&self, run_id: &str) -> LedgerResult<Vec<crate::models::RunRescoreRecord>> {
        self.run_rescores(&[run_id])
    }

    /// Every rescore of these runs, each run's in order.
    pub fn run_rescores(&self, run_ids: &[&str]) -> LedgerResult<Vec<crate::models::RunRescoreRecord>> {
        self.for_run_ids(
            "SELECT rescore_id, run_id, seq, scorer_revision, reason, rescored_by, rescored_at,
                    previous_scorer_revision, previous_score, previous_score_details_json,
                    previous_outcome_count, previous_status, previous_benchmark_rev,
                    previous_failure_reason, previous_cause,
                    new_outcome_count, new_status, new_benchmark_rev
             FROM run_rescores WHERE run_id IN (?) ORDER BY run_id ASC, seq ASC",
            run_ids,
            |r| {
                let details_str: Option<String> = r.get(9)?;
                let previous_score_details = details_str
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Json>(s).ok());
                Ok(crate::models::RunRescoreRecord {
                    rescore_id: r.get(0)?,
                    run_id: r.get(1)?,
                    seq: r.get(2)?,
                    scorer_revision: r.get(3)?,
                    reason: r.get(4)?,
                    rescored_by: r.get(5)?,
                    rescored_at: r.get(6)?,
                    previous_scorer_revision: r.get(7)?,
                    previous_score: r.get(8)?,
                    previous_score_details,
                    previous_outcome_count: r.get::<i64>(10)? as usize,
                    previous_status: r.get(11)?,
                    previous_benchmark_rev: r.get(12)?,
                    previous_failure_reason: r.get(13)?,
                    previous_cause: r.get(14)?,
                    new_outcome_count: r.get::<i64>(15)? as usize,
                    new_status: r.get(16)?,
                    new_benchmark_rev: r.get(17)?,
                })
            },
        )
    }

    pub fn count_ok_runs(&self, benchmark_id: &str, benchmark_rev: &str) -> LedgerResult<usize> {
        let cnt: i64 = self
            .db
            .query_one(
                "SELECT COUNT(*) FROM runs WHERE benchmark_id = ? AND benchmark_rev = ? AND status = 'ok'",
                args![benchmark_id, benchmark_rev],
            )?
            .get(0)?;
        Ok(cnt as usize)
    }

    pub fn query_outcomes(
        &self,
        run_id: &str,
        status: Option<&str>,
        split: Option<&str>,
        category: Option<&str>,
    ) -> LedgerResult<Vec<OutcomeRecord>> {
        self.all(
            "SELECT item_id, split, category, status, numeric_value, weight, duration_ms, error, output
             FROM outcomes
             WHERE run_id = ?
               AND (CAST(? AS TEXT) IS NULL OR status = ?)
               AND (CAST(? AS TEXT) IS NULL OR split = ?)
               AND (CAST(? AS TEXT) IS NULL OR category = ?)
             ORDER BY item_id ASC",
            args![run_id, status, status, split, split, category, category],
            |r| Ok(OutcomeRecord { output: r.get(8)?, ..outcome_row(r)? }),
        )
    }

    pub fn load_runs_with_outcomes(
        &self,
        benchmark_id: &str,
        benchmark_rev: &str,
        model: &str,
        status: &str,
    ) -> LedgerResult<Vec<RunWithOutcomes>> {
        self.with_outcomes(self.list_runs(Some(benchmark_id), Some(benchmark_rev), Some(model), None, None, Some(status), None)?)
    }

    /// Each of these runs with its outcomes.
    pub fn with_outcomes(&self, runs: Vec<RunRecord>) -> LedgerResult<Vec<RunWithOutcomes>> {
        let mut result = Vec::with_capacity(runs.len());
        for run in runs {
            let outcomes = self.all(
                "SELECT item_id, split, category, status, numeric_value, weight, duration_ms, error
                 FROM outcomes WHERE run_id = ? ORDER BY item_id ASC",
                args![&run.run_id],
                outcome_row,
            )?;
            result.push(RunWithOutcomes { run, outcomes });
        }
        Ok(result)
    }

    // --- Score Cache ---

    pub fn get_cached_scores(
        &self,
        scorer_id: &str,
        plugin_sha256: &str,
        run_ids: &[String],
    ) -> LedgerResult<HashMap<String, CachedScore>> {
        let mut out = HashMap::new();
        for ids in run_ids.chunks(500) {
            let mut args: Vec<Value> = args![scorer_id, plugin_sha256].to_vec();
            args.extend(ids.iter().map(|id| Value::from(id.as_str())));
            let scores = self.all(
                &"SELECT run_id, scorer_id, plugin_sha256, value, details_json, computed_at
                  FROM run_scores
                  WHERE scorer_id = ? AND plugin_sha256 = ? AND run_id IN (?)"
                    .replace("(?)", &format!("({})", vec!["?"; ids.len()].join(", "))),
                &args,
                |r| {
                    let details_str: String = r.get(4)?;
                    let details: Json =
                        serde_json::from_str(&details_str).unwrap_or_else(|_| serde_json::json!({}));
                    Ok(CachedScore {
                        run_id: r.get(0)?,
                        scorer_id: r.get(1)?,
                        plugin_sha256: r.get(2)?,
                        value: r.get(3)?,
                        details,
                        computed_at: r.get(5)?,
                    })
                },
            )?;
            out.extend(scores.into_iter().map(|s| (s.run_id.clone(), s)));
        }
        Ok(out)
    }

    pub fn put_cached_scores(&self, scores: &[CachedScore]) -> LedgerResult<()> {
        if scores.is_empty() {
            return Ok(());
        }
        let rows = scores
            .iter()
            .map(|s| Ok((s, serde_json::to_string(&s.details)?)))
            .collect::<LedgerResult<Vec<_>>>()?;
        self.tx(|tx| {
            for (s, details_json) in &rows {
                tx.upsert(
                    "run_scores",
                    &["run_id", "scorer_id", "plugin_sha256", "value", "details_json", "computed_at"],
                    args![&s.run_id, &s.scorer_id, &s.plugin_sha256, s.value, details_json, &s.computed_at],
                    &["run_id", "scorer_id", "plugin_sha256"],
                    &["value", "details_json", "computed_at"],
                )?;
            }
            Ok(())
        })
    }

    // --- Retrospective Re-analyses ---

    /// Atomically allocates the next `RA-001`, `RA-002`, ... ID via `id_sequences` and inserts a
    /// retrospective re-analysis record into `question_reanalyses`.
    pub fn insert_reanalysis(&self, rec: &mut crate::models::ReanalysisRecord) -> LedgerResult<String> {
        let source_run_ids_json = serde_json::to_string(&rec.source_run_ids)?;
        let r = &*rec;
        let id = self.tx(|tx| {
            let id = emcp_ids::portable::resolve_id(
                tx,
                &emcp_ids::portable::SequenceTable::default(),
                &reanalysis_entity(),
                &emcp_ids::IdRequest::from_wire(None),
                "",
                &emcp_ids::portable::Collision::Overwrite,
            )?;
            tx.execute(
                "INSERT INTO question_reanalyses (
                    reanalysis_id, question_id, theory_id, title, method, findings,
                    source_run_ids_json, code_repo, code_commit, code_path,
                    cost_usd, submitted_by, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                args![
                    &id,
                    &r.question_id,
                    r.theory_id.as_deref(),
                    &r.title,
                    &r.method,
                    &r.findings,
                    &source_run_ids_json,
                    &r.code_repo,
                    &r.code_commit,
                    &r.code_path,
                    r.cost_usd,
                    &r.submitted_by,
                    &r.created_at,
                ],
            )?;
            Ok(id)
        })?;
        rec.reanalysis_id = id.clone();
        Ok(id)
    }

    /// Lists retrospective re-analyses for a question, ordered newest-first.
    pub fn list_reanalyses(&self, question_id: &str) -> LedgerResult<Vec<crate::models::ReanalysisRecord>> {
        self.all(
            "SELECT reanalysis_id, question_id, theory_id, title, method, findings,
                    source_run_ids_json, code_repo, code_commit, code_path,
                    cost_usd, submitted_by, created_at
             FROM question_reanalyses
             WHERE question_id = ?
             ORDER BY created_at DESC, reanalysis_id DESC",
            args![question_id],
            |r| {
                let ids_json: String = r.get(6)?;
                let source_run_ids: Vec<String> = serde_json::from_str(&ids_json).unwrap_or_default();
                Ok(crate::models::ReanalysisRecord {
                    reanalysis_id: r.get(0)?,
                    question_id: r.get(1)?,
                    theory_id: r.get(2)?,
                    title: r.get(3)?,
                    method: r.get(4)?,
                    findings: r.get(5)?,
                    source_run_ids,
                    code_repo: r.get(7)?,
                    code_commit: r.get(8)?,
                    code_path: r.get(9)?,
                    cost_usd: r.get(10)?,
                    submitted_by: r.get(11)?,
                    created_at: r.get(12)?,
                })
            },
        )
    }
}

fn reanalysis_entity() -> emcp_ids::portable::Entity<'static> {
    emcp_ids::portable::Entity {
        sequence: "reanalysis",
        format: emcp_ids::IdFormat::new("RA-").width(3),
        collection: "reanalysis",
        lookup_sql: "SELECT reanalysis_id FROM question_reanalyses WHERE reanalysis_id = ?",
        ids_sql: "SELECT reanalysis_id FROM question_reanalyses",
    }
}

fn question_entity() -> emcp_ids::portable::Entity<'static> {
    emcp_ids::portable::Entity {
        sequence: "question",
        format: emcp_ids::IdFormat::new("Q"),
        collection: "question",
        lookup_sql: "SELECT title FROM questions WHERE question_id = ?",
        ids_sql: "SELECT question_id FROM questions UNION SELECT question_id FROM deleted_questions",
    }
}

fn map_run_row(r: &Row) -> DbResult<RunRecord> {
    let status: String = r.get(7)?;
    let cause: Option<String> = r.get(17)?;
    let cause = cause.or_else(|| (status == "invalid").then(|| "unspecified".into()));
    let tags_str: String = r.get(13)?;
    let tags: Json = serde_json::from_str(&tags_str).unwrap_or_else(|_| serde_json::json!({}));
    let submitted_by: Option<String> = r.get("submitted_by")?;
    Ok(RunRecord {
        run_id: r.get(0)?,
        benchmark_id: r.get(1)?,
        benchmark_rev: r.get(2)?,
        arm: r.get(3)?,
        theory_id: r.get(4)?,
        model: r.get(5)?,
        wave: r.get(6)?,
        status,
        failure_reason: r.get(8)?,
        failure_category: r.get(9)?,
        tokens: r.get(10)?,
        agent_time_s: r.get(11)?,
        paired_control_run_id: r.get(12)?,
        tags,
        created_at: r.get(14)?,
        completed_at: r.get(15)?,
        evidence_path: r.get(16)?,
        cause,
        analysis_ref: r.get(18)?,
        timed_out: flag(r, "timed_out")?,
        submitted_by_name: r.get::<Option<String>>("submitted_by_name")?.or_else(|| submitted_by.clone()),
        submitted_by,
        scorer_revision: r.get("scorer_revision")?,
    })
}

/// Canonical prefix case for ids the ledger has always accepted in either case ("th-007", "q3");
/// emcp-ids parses the prefix case-sensitively, so fold it before resolving.
pub fn normalize_id_case(id: &str, prefix: &str) -> String {
    if id.len() > prefix.len()
        && id.is_char_boundary(prefix.len())
        && id[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        format!("{prefix}{}", &id[prefix.len()..])
    } else {
        id.to_string()
    }
}

impl From<emcp_ids::portable::IdError> for LedgerError {
    fn from(e: emcp_ids::portable::IdError) -> Self {
        match e {
            emcp_ids::portable::IdError::Database(e) => LedgerError::from(e),
            emcp_ids::portable::IdError::Conflict { .. } => LedgerError::Conflict(e.to_string()),
            emcp_ids::portable::IdError::BadId { .. } => LedgerError::BadRequest(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every SQL statement in this file, as written: the string literals that start with a statement keyword. `{table}` and
    /// `{column}` in the format strings are filled with a sample; the dialect_sql RENAME/DROP variants are exempt
    /// (the framework checks those itself).
    fn statements() -> Vec<String> {
        let source = include_str!("db.rs");
        let source = &source[..source.find("#[cfg(test)]").expect("test module")];
        let mut out = Vec::new();
        let mut rest = source;
        while let Some(start) = rest.find('"') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('"') else { break };
            let literal = &after[..end];
            rest = &after[end + 1..];
            let head = literal.trim_start().split_whitespace().next().unwrap_or("");
            if ["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER"].contains(&head) && !literal.contains(" RENAME TO ") {
                out.push(literal.replace("{table}", "runs").replace("{column}", "timed_out"));
            }
        }
        out
    }

    #[test]
    fn every_statement_is_portable_sql() {
        let all = statements();
        assert!(all.len() > 90, "found only {} statements", all.len());
        let bad: Vec<String> = all
            .iter()
            .filter_map(|sql| emcp::db::lint(sql).err().map(|e| format!("{e}: {sql}")))
            .collect();
        assert!(bad.is_empty(), "{bad:#?}");
    }

    #[test]
    fn the_validity_cutoff_reads_dates_as_julianday_did() {
        for before in ["2026-12-07T23:59:59Z", "2026-12-01", "2026-12-07 10:00:00", "2026-12-08T01:00:00+02:00", "2026-12-07T23:59:59.900Z"] {
            assert!(before_validity_cutoff(before), "{before}");
        }
        for after in ["2026-12-08T00:00:00Z", "2026-12-08", "2026-12-09T00:00:00Z", "2026-12-07T23:00:00-02:00", "", "not a date"] {
            assert!(!before_validity_cutoff(after), "{after}");
        }
    }

    #[test]
    fn migrations_are_journaled_and_rerun_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l.sqlite");
        drop(LedgerDb::open(&path).unwrap());
        let db = LedgerDb::open(&path).unwrap();
        let journal: Vec<(i64, String)> = db
            .all("SELECT version, name FROM emcp_migrations ORDER BY version", &[], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(
            journal,
            MIGRATIONS.iter().map(|m| (m.identity().0, m.identity().1.to_string())).collect::<Vec<_>>()
        );
        let keys: Vec<String> = db.all("SELECT name FROM ledger_migrations ORDER BY name", &[], |r| r.get(0)).unwrap();
        assert_eq!(keys, ["benchmark_measurement_class", "legacy_run_stage", "theory_owners"]);
    }

    #[test]
    fn migration_9_backfills_log_gap_score_on_compatible_benchmarks_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m9.sqlite");
        // Open and migrate up through step 8 by dropping step 9 from the journal after seeding.
        let db = LedgerDb::open(&path).unwrap();
        let make_bench = |id: &str, official: &str| {
            let b = BenchmarkRecord {
                benchmark_id: id.into(),
                bench_type: "spec_fidelity".into(),
                current_version: "v1".into(),
                status: "active".into(),
                status_reason: String::new(),
                description: String::new(),
                official_scorer: official.into(),
                prior_flawed_version: None,
                created_at: "2026-12-13T00:00:00Z".into(),
                updated_at: "2026-12-13T00:00:00Z".into(),
                measurement_class: None,
            };
            let s = ScorerRecord {
                benchmark_id: id.into(),
                scorer_id: official.into(),
                direction: "higher".into(),
                unit: String::new(),
                description: String::new(),
                plugin_path: None,
                floor_kind: "none".into(),
                floor: None,
                ceiling: None,
            };
            db.upsert_benchmark(&b, &s).unwrap();
        };
        make_bench("bitemp-policy", "jeffreys_net_bits");
        make_bench("theory-yield-q4", "theories_extracted");
        make_bench("custom-unbounded", "custom_unbounded_scorer");
        assert!(db.get_scorer("bitemp-policy", "log_gap_score").unwrap().is_none());
        drop(db);

        // Simulate an existing pre-step-9 ledger by removing migrations 9 and 10 from emcp_migrations and reopening.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DELETE FROM emcp_migrations WHERE version >= 9", []).unwrap();
        drop(conn);

        let db = LedgerDb::open(&path).unwrap();
        let lg = db.get_scorer("bitemp-policy", "log_gap_score").unwrap().expect("bitemp-policy should get log_gap_score");
        assert_eq!(lg.unit, "log_gap_0_1");
        assert_eq!(lg.floor_kind, "fixed");
        assert_eq!(lg.floor, Some(0.0));
        assert_eq!(lg.ceiling, Some(1.0));
        assert!(db.get_scorer("theory-yield-q4", "log_gap_score").unwrap().is_some(), "theory-yield-q4 gets log_gap_score");
        assert!(db.get_scorer("custom-unbounded", "log_gap_score").unwrap().is_none(), "unknown custom scorer stays unbackfilled");
    }

    #[test]
    fn delete_question_detaches_runs_preserves_reanalyses_and_tombstones_id() {
        let db = LedgerDb::open_in_memory().unwrap();
        let mut q = crate::models::QuestionRecord {
            question_id: "Q1".into(),
            title: "Original Q1".into(),
            question: "Does X help?".into(),
            status: "open".into(),
            created_at: now_iso8601(),
        };
        assert_eq!(db.create_question_owned(&mut q, "alice").unwrap(), None);

        let b = BenchmarkRecord {
            benchmark_id: "bm-1".into(),
            bench_type: "spec_fidelity".into(),
            current_version: "v1".into(),
            status: "active".into(),
            status_reason: String::new(),
            description: String::new(),
            official_scorer: "overall_pass_rate".into(),
            prior_flawed_version: None,
            created_at: now_iso8601(),
            updated_at: now_iso8601(),
            measurement_class: None,
        };
        let s = ScorerRecord {
            benchmark_id: "bm-1".into(),
            scorer_id: "overall_pass_rate".into(),
            direction: "higher".into(),
            unit: String::new(),
            description: String::new(),
            plugin_path: None,
            floor_kind: "none".into(),
            floor: None,
            ceiling: None,
        };
        db.upsert_benchmark(&b, &s).unwrap();
        db.set_question_benchmarks("Q1", &["bm-1".into()]).unwrap();

        db.db
            .execute(
                "INSERT INTO theories (theory_id, name, hypothesis, status, created_at, owner_question_id)
                 VALUES ('TH-1', 'T1', 'H1', 'testing', '2026-01-01T00:00:00Z', 'Q1')",
                &[],
            )
            .unwrap();
        db.set_question_theories("Q1", &["TH-1".into()]).unwrap();
        db.db
            .execute(
                "INSERT INTO question_repos (question_id, repo_url, default_branch) VALUES ('Q1', 'https://example.invalid/q1', 'main')",
                &[],
            )
            .unwrap();
        db.db
            .execute(
                "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, model, status, created_at, tags_json)
                 VALUES ('r-1', 'bm-1', 'v1', 'CONTROL', 'm1', 'ok', '2026-01-01T00:00:00Z', '{\"question\":\"Q1\",\"wave\":\"w1\"}')",
                &[],
            )
            .unwrap();
        db.db
            .execute(
                "INSERT INTO question_reanalyses
                 (reanalysis_id, question_id, theory_id, title, method, findings, source_run_ids_json, code_repo, code_commit, code_path, submitted_by, created_at)
                 VALUES ('RA-1', 'Q1', 'TH-1', 'Reanalysis', 'bootstrap', 'looks good', '[\"r-1\"]', 'alice/lab', 'abc1234', '', 'alice', '2026-01-01T00:00:00Z')",
                &[],
            )
            .unwrap();

        // Missing confirm -> ConfirmRequired
        assert_eq!(
            db.delete_question("Q1", None, Some("alice")).unwrap(),
            DeleteQuestionOutcome::ConfirmRequired {
                run_count: 1,
                reanalysis_count: 1,
                theory_count: 1,
                benchmark_count: 1,
            }
        );
        // Wrong confirm -> ConfirmMismatch
        assert_eq!(
            db.delete_question("Q1", Some("Q2"), Some("alice")).unwrap(),
            DeleteQuestionOutcome::ConfirmMismatch {
                run_count: 1,
                reanalysis_count: 1,
                theory_count: 1,
                benchmark_count: 1,
            }
        );
        // Matching confirm (case-insensitive) -> Deleted
        assert_eq!(
            db.delete_question("Q1", Some(" q1 "), Some("alice")).unwrap(),
            DeleteQuestionOutcome::Deleted {
                detached_run_count: 1,
                preserved_reanalysis_count: 1,
                unlinked_theory_count: 1,
                unlinked_benchmark_count: 1,
                unlinked_repo_count: 1,
            }
        );

        // Question & links gone
        assert!(db.get_question("Q1").unwrap().is_none());
        assert_eq!(db.list_question_benchmarks("Q1").unwrap().len(), 0);
        assert_eq!(db.theories_of_question("Q1").unwrap().len(), 0);
        assert_eq!(
            db.one("SELECT COUNT(*) FROM question_repos WHERE question_id = 'Q1'", &[], |r| r.get::<i64>(0)).unwrap(),
            Some(0)
        );

        // Run preserved & detached
        let run = db.get_run("r-1").unwrap().expect("run must remain");
        assert!(run.tags.get("question").is_none(), "tags.question must be removed: {:?}", run.tags);
        assert_eq!(run.tags.get("former_question"), Some(&Json::String("Q1".into())));
        assert_eq!(run.tags.get("wave"), Some(&Json::String("w1".into())));

        // Reanalysis preserved
        let reanalyses = db.list_reanalyses("Q1").unwrap();
        assert_eq!(reanalyses.len(), 1);
        assert_eq!(reanalyses[0].reanalysis_id, "RA-1");

        // Theory preserved with owner_question_id = NULL; benchmark preserved
        let owner_q: Option<String> = db
            .one("SELECT owner_question_id FROM theories WHERE theory_id = 'TH-1'", &[], |r| r.get(0))
            .unwrap()
            .flatten();
        assert!(owner_q.is_none(), "owner_question_id must be NULL");
        assert!(db.get_benchmark("bm-1").unwrap().is_some());

        // Tombstone recorded
        let tomb = db.get_deleted_question_tombstone("q1").unwrap().expect("tombstone must exist");
        assert_eq!(tomb.question_id, "Q1");
        assert_eq!(tomb.deleted_by.as_deref(), Some("alice"));
        assert_eq!(tomb.detached_run_count, 1);
        assert_eq!(tomb.preserved_reanalysis_count, 1);
        assert_eq!(tomb.unlinked_theory_count, 1);
        assert_eq!(tomb.unlinked_benchmark_count, 1);
        assert_eq!(tomb.unlinked_repo_count, 1);

        // Direct creation with tombstoned ID refused
        let mut q_reuse = crate::models::QuestionRecord {
            question_id: "Q1".into(),
            title: "Reuse".into(),
            question: "".into(),
            status: "open".into(),
            created_at: now_iso8601(),
        };
        assert!(matches!(db.create_question_owned(&mut q_reuse, "alice"), Err(LedgerError::Conflict(_))));
        assert!(matches!(db.create_or_update_question_atomic(&mut q_reuse, true), Err(LedgerError::Conflict(_))));

        // Auto-allocated ID does not reuse Q1
        let mut q_auto = crate::models::QuestionRecord {
            question_id: "".into(),
            title: "Next".into(),
            question: "".into(),
            status: "open".into(),
            created_at: now_iso8601(),
        };
        assert_eq!(db.create_question_owned(&mut q_auto, "alice").unwrap(), None);
        assert_ne!(q_auto.question_id, "Q1", "auto-allocated ID must not reuse tombstoned Q1");
    }
}
