//! Native per-question experiment planner & tracker (docs/experiment-planner.md).
//!
//! Stores a compact typed DAG per question (`experiment_plans`, `plan_nodes`, `plan_edges`,
//! `plan_run_targets`, `plan_decisions`) and joins run targets live against Theorycraft's
//! `runs` and `gates` tables on every read. The agent owns step completion (`complete_step`).
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use chrono::Utc;
use emcp::db::{Db, DbResult, MigrationTx, Value as DbValue};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

macro_rules! args {
    ($($e:expr),* $(,)?) => { &[$(DbValue::from($e)),*] };
}

use crate::db::LedgerDb;
use crate::models::{GateRecord, LedgerError, LedgerResult, refused};

pub const VALID_PLAYBOOKS: &[&str] = &["standard-research-loop-v1", "calibration-only", "wave-only", "custom"];
pub const VALID_NODE_KINDS: &[&str] = &[
    "frame",
    "lit_discovery",
    "theory_gen",
    "calibration",
    "prereg",
    "prep",
    "review",
    "smoke",
    "pilot_gate",
    "gate",
    "scored_wave",
    "analysis",
    "verdict",
    "decision",
    "custom",
];
pub const VALID_NODE_STATUSES: &[&str] = &[
    "pending",
    "planned",
    "in_progress",
    "running",
    "blocked",
    "done",
    "skipped",
    "failed",
    "cancelled",
];

/// Migration 29: the place of a step in its plan and of a run target in its step, so both are listed as they were added.
/// The steps of a plan made before are placed by what they wait on, then by age. Portable SQLite + PostgreSQL DDL.
pub fn plan_positions(tx: &mut MigrationTx<'_>) -> DbResult<()> {
    tx.add_column_if_missing("plan_nodes", "position", "INTEGER")?;
    tx.add_column_if_missing("plan_run_targets", "position", "INTEGER")?;
    let mut plans: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in tx.query("SELECT question_id, node_id FROM plan_nodes ORDER BY question_id, created_at, node_id", &[])? {
        plans.entry(r.get("question_id")?).or_default().push(r.get("node_id")?);
    }
    for (qid, mut waiting) in plans {
        let mut edges: Vec<(String, String)> = Vec::new();
        for r in tx.query("SELECT from_node_id, to_node_id FROM plan_edges WHERE question_id = ?", args![qid])? {
            edges.push((r.get("from_node_id")?, r.get("to_node_id")?));
        }
        let mut position = 0i64;
        while !waiting.is_empty() {
            // the oldest step that waits on none still to be placed; a plan has no cycle, but one must not hang the start
            let free = waiting.iter().position(|n| !edges.iter().any(|(from, to)| to == n && from != n && waiting.contains(from)));
            let node = waiting.remove(free.unwrap_or(0));
            tx.execute("UPDATE plan_nodes SET position = ? WHERE node_id = ?", args![position, node])?;
            position += 1;
        }
    }
    let mut places: BTreeMap<String, i64> = BTreeMap::new();
    for r in tx.query("SELECT target_id, node_id FROM plan_run_targets ORDER BY node_id, target_id", &[])? {
        let (target, node): (String, String) = (r.get("target_id")?, r.get("node_id")?);
        let place = places.entry(node).or_insert(0);
        tx.execute("UPDATE plan_run_targets SET position = ? WHERE target_id = ?", args![*place, target])?;
        *place += 1;
    }
    Ok(())
}

fn is_run_bearing_kind(kind: &str) -> bool {
    matches!(kind, "calibration" | "scored_wave" | "smoke")
}

fn is_pre_batch_gate_kind(kind: &str) -> bool {
    matches!(kind, "prereg" | "prep" | "smoke" | "pilot_gate" | "gate")
}

fn is_theories_step(node_id: &str, kind: &str) -> bool {
    matches!(kind, "theory_gen" | "theories") || node_id.to_ascii_uppercase().ends_with("-THEORIES")
}

fn dep_is_satisfied(status: Option<&str>, outcome: Option<&str>) -> bool {
    match status {
        Some("skipped") => true,
        Some("done") => !matches!(outcome, Some("failed") | Some("inconclusive")),
        _ => false,
    }
}

fn dep_block_reason(dep_id: &str, status: Option<&str>, outcome: Option<&str>) -> Option<String> {
    if status == Some("failed") || outcome == Some("failed") {
        Some(format!("upstream step {dep_id} closed with outcome \"failed\""))
    } else if outcome == Some("inconclusive") {
        Some(format!("upstream step {dep_id} closed with outcome \"inconclusive\""))
    } else {
        None
    }
}

fn dep_upstream_warning(dep_id: &str, status: Option<&str>, outcome: Option<&str>) -> Option<String> {
    if status == Some("failed") || outcome == Some("failed") {
        Some(format!("upstream dependency {dep_id} closed with outcome \"failed\""))
    } else if outcome == Some("inconclusive") {
        Some(format!("upstream dependency {dep_id} closed with outcome \"inconclusive\""))
    } else {
        None
    }
}

fn parse_control_band(spec: &Value) -> [f64; 2] {
    if let Some(arr) = spec.get("control_band").and_then(Value::as_array) {
        if arr.len() == 2 {
            if let (Some(lo), Some(hi)) = (arr[0].as_f64(), arr[1].as_f64()) {
                if lo.is_finite() && hi.is_finite() && lo <= hi {
                    return [lo, hi];
                }
            }
        }
    }
    [0.20, 0.75]
}

fn spec_arm_theories(spec: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = spec.get("arm_theories").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                let arm = k.trim();
                let tid = s.trim();
                if !arm.is_empty() && !tid.is_empty() {
                    out.insert(arm.to_string(), tid.to_string());
                }
            }
        }
    }
    out
}

fn validate_arm_theories(
    ledger_db: &LedgerDb,
    qid: &str,
    arm_theories: &BTreeMap<String, String>,
) -> LedgerResult<()> {
    if arm_theories.is_empty() {
        return Ok(());
    }
    let q_theories: HashSet<String> = ledger_db.theories_of_question(qid)?.into_iter().collect();
    for (arm, tid) in arm_theories {
        let arm = arm.trim();
        let tid = tid.trim();
        if arm.is_empty() || tid.is_empty() {
            return Err(LedgerError::BadRequest(
                "arm_theories keys and values must be non-empty strings".into(),
            ));
        }
        if !q_theories.contains(tid) {
            return Err(LedgerError::BadRequest(format!(
                "arm_theories maps arm '{arm}' to theory '{tid}', which is not registered on question {qid}"
            )));
        }
    }
    Ok(())
}

fn upstream_ancestors(start: &str, deps_by_node: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut out = Vec::new();
    if let Some(direct) = deps_by_node.get(start) {
        for d in direct {
            if visited.insert(d.clone()) {
                queue.push_back(d.clone());
            }
        }
    }
    while let Some(cur) = queue.pop_front() {
        out.push(cur.clone());
        if let Some(parents) = deps_by_node.get(&cur) {
            for p in parents {
                if visited.insert(p.clone()) {
                    queue.push_back(p.clone());
                }
            }
        }
    }
    out
}

struct RunBandSample {
    raw_score: Option<f64>,
    progress: Option<f64>,
    unit: Option<&'static str>,
}

struct ControlBandEval {
    raw_score: Option<f64>,
    progress: Option<f64>,
    unit: Option<String>,
    band_ok: Option<bool>,
}

fn format_control_band_mismatch(
    prefix: &str,
    node_id: &str,
    progress: f64,
    unit: Option<&str>,
    raw_score: Option<f64>,
    band: [f64; 2],
) -> String {
    let unit_label = unit.unwrap_or("progress");
    match raw_score {
        Some(raw) if raw.is_finite() => format!(
            "{prefix} {node_id} observed CONTROL {unit_label} {progress:.3} (raw score {raw:.3}) is outside control_band [{:.2}, {:.2}] (band_ok=false)",
            band[0], band[1]
        ),
        _ => format!(
            "{prefix} {node_id} observed CONTROL {unit_label} {progress:.3} is outside control_band [{:.2}, {:.2}] (band_ok=false)",
            band[0], band[1]
        ),
    }
}

fn run_band_sample(ledger_db: &LedgerDb, run_id: &str) -> LedgerResult<RunBandSample> {
    let db = ledger_db.raw_db();
    let official_meta = db
        .query(
            "SELECT b.official_scorer,
                    (SELECT rs.value FROM run_scores rs
                     WHERE rs.run_id = r.run_id AND rs.scorer_id = b.official_scorer
                     ORDER BY rs.computed_at DESC LIMIT 1) AS cached_val,
                    (SELECT rs.details_json FROM run_scores rs
                     WHERE rs.run_id = r.run_id AND rs.scorer_id = b.official_scorer
                     ORDER BY rs.computed_at DESC LIMIT 1) AS cached_details,
                    s.floor_kind,
                    s.floor,
                    s.ceiling
             FROM runs r
             JOIN benchmarks b ON b.benchmark_id = r.benchmark_id
             LEFT JOIN scorers s ON s.benchmark_id = r.benchmark_id AND s.scorer_id = b.official_scorer
             WHERE r.run_id = ?",
            args![run_id.to_string()],
        )?
        .into_iter()
        .next()
        .map(|row| {
            (
                row.get::<String>("official_scorer").unwrap_or_default(),
                row.get::<Option<f64>>("cached_val").ok().flatten().filter(|v| v.is_finite()),
                row.get::<Option<String>>("cached_details").ok().flatten(),
                row.get::<Option<String>>("floor_kind").ok().flatten(),
                row.get::<Option<f64>>("floor").ok().flatten().filter(|v| v.is_finite()),
                row.get::<Option<f64>>("ceiling").ok().flatten().filter(|v| v.is_finite()),
            )
        });
    let (official_scorer, cached_val, cached_details, floor_kind, fixed_floor, fixed_ceiling) =
        official_meta.unwrap_or_else(|| (String::new(), None, None, None, None, None));

    // Reuse the same bounds convention as `scorers::score_bounds` / `get_controls_summary`:
    // prefer the run's own `details["bounds"]` (data_dependent), else the scorer's fixed `(floor, ceiling)`.
    let scorer_bounds: Option<(f64, f64)> = cached_details
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| {
            let own = &v["bounds"];
            match (own["floor"].as_f64(), own["ceiling"].as_f64()) {
                (Some(f), Some(c)) if f.is_finite() && c.is_finite() && (c - f).abs() > f64::EPSILON => Some((f, c)),
                _ => None,
            }
        })
        .or_else(|| match (floor_kind.as_deref(), fixed_floor, fixed_ceiling) {
            (Some("fixed"), Some(f), Some(c)) if f.is_finite() && c.is_finite() && (c - f).abs() > f64::EPSILON => {
                Some((f, c))
            }
            _ => None,
        });

    let rows = db.query(
        "SELECT status, numeric_value, split FROM outcomes WHERE run_id = ?",
        args![run_id.to_string()],
    )?;
    let eval_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.get::<String>("split").map(|s| s != "canary").unwrap_or(true))
        .collect();
    let non_canary: Vec<_> = if eval_rows.is_empty() { rows.iter().collect() } else { eval_rows };
    let use_rows: Vec<_> = if matches!(official_scorer.as_str(), "jeffreys_net_bits" | "hidden_s_test") {
        let hidden: Vec<_> = non_canary
            .iter()
            .copied()
            .filter(|r| r.get::<String>("split").map(|s| s == "hidden").unwrap_or(false))
            .collect();
        if hidden.is_empty() { non_canary } else { hidden }
    } else {
        non_canary
    };

    let mut numeric_vals = Vec::new();
    let mut pass_count = 0usize;
    let mut has_binary_status = false;
    for r in &use_rows {
        if let Ok(Some(v)) = r.get::<Option<f64>>("numeric_value") {
            if v.is_finite() {
                numeric_vals.push(v);
            }
        }
        if let Ok(st) = r.get::<String>("status") {
            if st.eq_ignore_ascii_case("passed") || st.eq_ignore_ascii_case("pass") {
                pass_count += 1;
                has_binary_status = true;
            } else if st.eq_ignore_ascii_case("failed")
                || st.eq_ignore_ascii_case("fail")
                || st.eq_ignore_ascii_case("error")
            {
                has_binary_status = true;
            }
        }
    }
    let pass_rate = if !use_rows.is_empty() && numeric_vals.is_empty() && has_binary_status {
        Some((pass_count as f64) / (use_rows.len() as f64))
    } else {
        None
    };
    let numeric_mean = if !numeric_vals.is_empty() {
        Some(numeric_vals.iter().sum::<f64>() / (numeric_vals.len() as f64))
    } else {
        None
    };

    let raw_score = cached_val.or(numeric_mean).or(pass_rate);

    let (progress, unit) = if let Some(pr) = pass_rate {
        (Some(pr), Some("pass_rate"))
    } else if let (Some(val), Some(bd)) = (cached_val, scorer_bounds) {
        let p = crate::scorers::progress_of(val, bd);
        if p.is_finite() {
            (Some(p), Some("progress_0_to_1"))
        } else {
            (raw_score, raw_score.map(|_| "raw_score"))
        }
    } else if let Some(raw) = raw_score {
        (Some(raw), Some("raw_score"))
    } else {
        (None, None)
    };

    Ok(RunBandSample {
        raw_score,
        progress,
        unit,
    })
}

fn compute_control_band_eval(
    ledger_db: &LedgerDb,
    run_ids: &[String],
    band: [f64; 2],
) -> LedgerResult<ControlBandEval> {
    let mut seen = HashSet::new();
    let mut raw_scores = Vec::new();
    let mut progresses = Vec::new();
    let mut unit: Option<String> = None;
    for rid in run_ids {
        if !seen.insert(rid.as_str()) {
            continue;
        }
        let sample = run_band_sample(ledger_db, rid)?;
        if let Some(raw) = sample.raw_score {
            raw_scores.push(raw);
        }
        if let Some(prog) = sample.progress {
            progresses.push(prog);
            if unit.is_none() {
                unit = sample.unit.map(String::from);
            }
        }
    }
    let raw_score = (!raw_scores.is_empty()).then(|| crate::stats::median(&raw_scores));
    if progresses.is_empty() {
        return Ok(ControlBandEval {
            raw_score,
            progress: None,
            unit: None,
            band_ok: None,
        });
    }
    let progress = crate::stats::median(&progresses);
    let ok = progress >= band[0] && progress <= band[1];
    Ok(ControlBandEval {
        raw_score,
        progress: Some(progress),
        unit,
        band_ok: Some(ok),
    })
}

fn is_retrospective_calibration(kind: &str, spec: &Value) -> bool {
    kind == "calibration" && spec.get("retrospective").and_then(Value::as_bool) == Some(true)
}

fn spec_source_run_ids(spec: &Value) -> Vec<String> {
    spec.get("source_run_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn derive_stage(kind: &str) -> String {
    match kind {
        "frame" => "frame",
        "prereg" => "prereg",
        "calibration" => "calibration",
        "smoke" => "smoke",
        "scored_wave" => "scored_wave",
        "analysis" => "analysis",
        "verdict" => "verdict",
        other => other,
    }
    .to_string()
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "done" | "failed" | "skipped" | "cancelled")
}

fn newer_timestamp<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    match (a.filter(|s| !s.trim().is_empty()), b.filter(|s| !s.trim().is_empty())) {
        (Some(sa), Some(sb)) => match (chrono::DateTime::parse_from_rfc3339(sa), chrono::DateTime::parse_from_rfc3339(sb)) {
            (Ok(da), Ok(db)) => if db > da { Some(sb) } else { Some(sa) },
            (Ok(_), Err(_)) => Some(sa),
            (Err(_), Ok(_)) => Some(sb),
            (Err(_), Err(_)) => if sb > sa { Some(sb) } else { Some(sa) },
        },
        (Some(sa), None) => Some(sa),
        (None, Some(sb)) => Some(sb),
        (None, None) => None,
    }
}

pub fn compute_freshness_for_status(
    status: &str,
    last_activity_at: Option<&str>,
    latest_run_at: Option<&str>,
) -> (String, Option<f64>) {
    if is_terminal_status(status) {
        return ("complete".into(), None);
    }
    let effective = newer_timestamp(last_activity_at, latest_run_at);
    compute_freshness(effective)
}

fn default_outcome() -> String {
    "passed".into()
}

pub const VALID_OUTCOMES: &[&str] = &["passed", "failed", "inconclusive", "skipped", "imported"];

fn validate_node_spec(spec: &Value) -> LedgerResult<()> {
    let Some(obj) = spec.as_object() else {
        return Ok(());
    };
    if let Some(v) = obj.get("retrospective") {
        if !v.is_null() && !v.is_boolean() {
            return Err(LedgerError::BadRequest("spec.retrospective must be a boolean".into()));
        }
    }
    if let Some(v) = obj.get("subjects_tbd") {
        if !v.is_null() && !v.is_boolean() {
            return Err(LedgerError::BadRequest("spec.subjects_tbd must be a boolean".into()));
        }
    }
    for field in ["source_benchmarks", "source_run_ids"] {
        if let Some(v) = obj.get(field) {
            if !v.is_null() {
                let ok = v.as_array().is_some_and(|arr| arr.iter().all(Value::is_string));
                if !ok {
                    return Err(LedgerError::BadRequest(format!("spec.{field} must be an array of strings")));
                }
            }
        }
    }
    Ok(())
}

fn now_iso() -> String {
    crate::clock::now_rfc3339_millis()
}

fn default_node_kind() -> String {
    "custom".into()
}

pub fn compute_freshness(last_activity_at: Option<&str>) -> (String, Option<f64>) {
    let Some(ts) = last_activity_at.filter(|s| !s.trim().is_empty()) else {
        return ("active".into(), None);
    };
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) else {
        return ("active".into(), None);
    };
    let secs = (crate::clock::now() - dt.with_timezone(&Utc)).num_seconds().max(0);
    let hours = ((secs as f64) / 3600.0 * 100.0).round() / 100.0;
    let label = if hours < 12.0 {
        "active"
    } else if hours <= 48.0 {
        "stale"
    } else {
        "abandoned"
    };
    (label.into(), Some(hours))
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanNodeInput {
    pub node_id: String,
    #[serde(default)]
    pub wave: Option<String>,
    #[serde(default = "default_node_kind")]
    pub kind: String,
    /// Default: the node_id.
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub spec: Option<Value>,
    #[serde(default)]
    pub contributor: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub last_activity_at: Option<String>,
    #[serde(default)]
    pub remaining: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanEdgeInput {
    pub from_node_id: String,
    pub to_node_id: String,
    #[serde(default = "default_edge_kind")]
    pub edge_kind: String,
}

fn default_edge_kind() -> String {
    "blocks".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunTargetInput {
    #[serde(default)]
    pub target_id: Option<String>,
    pub node_id: String,
    pub benchmark_id: String,
    #[serde(default)]
    pub benchmark_rev: Option<String>,
    pub model: String,
    pub arm: String,
    #[serde(default)]
    pub theory_id: Option<String>,
    #[serde(default = "default_stage")]
    pub stage: String,
    #[serde(default)]
    pub instrument: Option<String>,
    #[serde(default = "default_subset")]
    pub task_subset: Option<String>,
    pub target_n: i64,
    #[serde(default = "default_true")]
    pub requires_smoke_gate: bool,
    #[serde(default)]
    pub requires_canary_gate: bool,
}

fn default_stage() -> String {
    "scored".into()
}
fn default_subset() -> Option<String> {
    Some("all".into())
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DecisionOption {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreatePlanReq {
    /// Leave this out unless the person asked for something narrower. The default, `standard-research-loop-v1`, is the whole experiment: frame the question, measure a fresh baseline, then run the wave. `wave-only` skips the baseline and leans on control runs already in the ledger: choose it only when the person says to reuse the existing baseline. `calibration-only` measures the baseline and stops. `custom` takes your own nodes.
    #[serde(default = "default_playbook")]
    pub playbook: String,
    /// The wave's id. When the person named the wave, pass the name as they gave it: for "wave w2", `w2`. Left out, it is `<question_id_lower>w1`, e.g. `q6w1`.
    #[serde(default)]
    pub wave: Option<String>,
    /// Benchmarks to schedule run targets on (optional; defaults to the question's linked benchmarks).
    #[serde(default)]
    pub benchmarks: Vec<String>,
    /// Target model (optional; defaults to `question.baseline_model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Arms to schedule (e.g. `["CONTROL", "TH-001"]`). In the standard playbook `CONTROL`, the baseline, is always an arm: when the list leaves it out, it is added first. `wave-only` takes the list as sent. Defaults to `["CONTROL"]`.
    #[serde(default)]
    pub arms: Vec<String>,
    /// Optional mapping from arm name to registered theory_id (e.g. `{"H1": "TH-167"}`).
    #[serde(default)]
    pub arm_theories: BTreeMap<String, String>,
    /// Scored runs of each arm in the wave. Pass the number the person gave: for "three runs each", 3. Left out, it is 6.
    #[serde(default = "default_wave_n")]
    pub n: i64,
    /// Runs of the fresh baseline in the calibration step. When the person gave a number of runs, pass that number here too: for "three runs each", 3. Left out, it is 10.
    #[serde(default = "default_calib_n")]
    pub calibration_n: i64,
    /// Optional instrument tag to pin on run targets.
    #[serde(default)]
    pub instrument: Option<String>,
    /// Optional task subset (default `all`).
    #[serde(default)]
    pub task_subset: Option<String>,
    /// Mark the built-in calibration node as retrospective (uses prior runs/benchmarks instead of scheduling new CONTROL run targets).
    #[serde(default)]
    pub retrospective_calibration: bool,
    /// Optional source benchmark IDs for retrospective calibration (stored on the calibration node's `spec.source_benchmarks`).
    #[serde(default)]
    pub source_benchmarks: Vec<String>,
    /// Optional source run IDs for retrospective calibration (stored on the calibration node's `spec.source_run_ids`).
    #[serde(default)]
    pub source_run_ids: Vec<String>,
    /// Mark the built-in framing node with `subjects_tbd: true` (allows `baseline_model: null` and no linked benchmarks yet).
    #[serde(default)]
    pub subjects_tbd: bool,
    /// Custom nodes (used when `playbook == "custom"` or to append extra nodes).
    #[serde(default)]
    pub nodes: Vec<PlanNodeInput>,
    /// Custom edges (used when `playbook == "custom"` or to append extra edges).
    #[serde(default)]
    pub edges: Vec<PlanEdgeInput>,
    /// Custom run targets (used when `playbook == "custom"` or to append extra targets).
    #[serde(default)]
    pub run_targets: Vec<RunTargetInput>,
    /// Replace an existing plan for this question if true; otherwise refuse `already_exists`.
    #[serde(default)]
    pub replace: bool,
    /// Required with `replace: true` when the existing plan has completed (`done`/`failed`) steps.
    #[serde(default)]
    pub force: bool,
    /// Required when `force: true`.
    #[serde(default)]
    pub override_reason: Option<String>,
}

fn default_playbook() -> String {
    "standard-research-loop-v1".into()
}
fn default_wave_n() -> i64 {
    6
}
fn default_calib_n() -> i64 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UpdateStepReq {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    #[schemars(with = "Option<serde_json::Map<String, Value>>")]
    pub spec: Option<Value>,
    #[serde(default)]
    pub outcome_note: Option<String>,
    /// Optional run targets to add to this step.
    #[serde(default)]
    pub add_run_targets: Vec<RunTargetInput>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceCodeRef {
    pub repo: String,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// A pre-registered benchmark update declared in a wave's `PREREG` step evidence.
/// Once the `PREREG` step is closed (`status="done"`, `outcome="passed"`) and approved
/// (closed by a signed-in non-runner owner session, or approved via an owner-answered
/// `plan_decision` on the `PREREG` step or wave), a runner token owned by the same user
/// may apply the exact declared update on that linked benchmark.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PreregBenchmarkUpdate {
    /// Target benchmark ID (must be owned by the token minter and linked to the question).
    pub benchmark_id: String,
    /// Operation to authorize: `"create_benchmark_version"`, `"set_delta_min"`, or `"set_inference_engine"`.
    pub operation: String,
    /// Required for `operation = "create_benchmark_version"`: the exact version string to publish (e.g. `"v2"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// For `operation = "set_delta_min"`: the exact `delta_min` value (`None` / `null` to authorize clearing it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_min: Option<f64>,
    /// For `operation = "set_delta_min"`: `"absolute"` (default) or `"relative"`.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "mode")]
    pub delta_min_mode: Option<String>,
    /// Required for `operation = "set_inference_engine"`: the exact engine name (e.g. `"hodges_lehmann"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_engine: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct StepEvidence {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_run_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_ref: Option<EvidenceCodeRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub theory_log_ids: Vec<String>,
    /// Files the step produced, as `owner/repo@commit: path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band_ok: Option<bool>,
    /// Pre-registered benchmark updates (`create_benchmark_version`, `set_delta_min`, `set_inference_engine`)
    /// declared on a `PREREG` step to authorize exact runner-token writes once the wave is approved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub benchmark_updates: Vec<PreregBenchmarkUpdate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CompleteStepReq {
    /// Summary of what was done and evidence (commit SHA, PREREG/RESULTS paths, theory log IDs).
    pub outcome_note: String,
    /// Structured step outcome: `"passed"` (default), `"failed"`, `"inconclusive"`, or `"imported"` (pre-batch gate steps only, with verified `source_run_ids`, `approval_ref`, and `reason`/`note`).
    #[serde(default = "default_outcome")]
    pub outcome: String,
    /// Optional verified structured evidence (run_ids, source_run_ids, approval_ref, reason, code_ref, gate_ids, theory_log_ids, n, band_ok).
    #[serde(default)]
    pub evidence: Option<StepEvidence>,
    /// Optional override when run targets or gates are intentionally incomplete (e.g. stop-rule triggered).
    #[serde(default)]
    pub force: bool,
    /// Required when `force: true`.
    #[serde(default)]
    pub override_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AmendPlanReq {
    /// Why the plan is being amended (recorded in history/events). Optional when appending contributor `nodes`.
    #[serde(default)]
    pub reason: String,
    /// Optional: append a fresh wave sub-playbook (`wave-only`) with this wave id (e.g. `q6w2`).
    #[serde(default)]
    pub add_wave: Option<String>,
    // With `add_wave`, required: the theory the wave tests, registered on the question. The sim takes theory_id and
    // benchmark_id too but does not list them as parameters, so the tool's schema leaves them out.
    #[serde(default)]
    #[schemars(skip)]
    pub theory_id: Option<String>,
    // With `add_wave`: the benchmark to run on (default: the question's first).
    #[serde(default)]
    #[schemars(skip)]
    pub benchmark_id: Option<String>,
    /// Optional prerequisite node id(s) the new wave depends on (defaults to the current terminal nodes).
    #[serde(default)]
    pub after_nodes: Vec<String>,
    #[serde(default)]
    pub benchmarks: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub arms: Vec<String>,
    /// Optional mapping from arm name to registered theory_id (e.g. `{"H1": "TH-167"}`).
    /// Applied to newly added waves and also updates matching arms on existing plan targets.
    #[serde(default)]
    pub arm_theories: BTreeMap<String, String>,
    // With `add_wave`: scored runs of the theory (default: 3).
    #[serde(default)]
    pub n: Option<i64>,
    #[serde(default)]
    pub instrument: Option<String>,
    #[serde(default)]
    pub task_subset: Option<String>,
    /// Arbitrary additional nodes, edges, or run targets to insert (`nodes` is accepted as an alias for `add_nodes`). (alias: nodes)
    #[serde(default, alias = "nodes")]
    pub add_nodes: Vec<PlanNodeInput>,
    #[serde(default)]
    pub add_edges: Vec<PlanEdgeInput>,
    #[serde(default)]
    pub add_run_targets: Vec<RunTargetInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RaiseDecisionReq {
    pub decision_id: String,
    pub node_id: String,
    pub question_text: String,
    pub options: Vec<DecisionOption>,
    #[serde(default)]
    pub recommended: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AnswerDecisionReq {
    pub answer_key: String,
    #[serde(default)]
    pub answer_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservedRuns {
    pub ok: i64,
    pub running: i64,
    pub failed: i64,
    pub timed_out: i64,
    pub invalidated: i64,
    pub remaining: i64,
    pub run_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateProgress {
    pub smoke: String,
    pub canary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchedRunSummary {
    pub run_id: String,
    pub status: String,
    pub created_at: String,
    pub completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissingLink {
    pub kind: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntestedTheory {
    pub theory_id: String,
    pub name: String,
    pub run_count: i64,
    pub has_plan_target: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodePlanned {
    pub target_count: usize,
    pub total_planned_runs: i64,
    pub theories: Vec<String>,
    pub benchmarks: Vec<String>,
    pub stages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeObserved {
    pub ok_runs: i64,
    pub running_runs: i64,
    pub failed_runs: i64,
    pub invalid_runs: i64,
    pub remediated_runs: i64,
    pub gates_passed: usize,
    pub gates_failed: usize,
    pub gates_missing: usize,
    pub unsatisfied_deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_band: Option<[f64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_control_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_control_progress: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_band_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band_ok: Option<bool>,
    #[serde(default)]
    pub ahead_of_gate_runs: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ahead_of_gate_run_ids: Vec<String>,
    #[serde(default)]
    pub imported_run_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_origin: Option<String>,
    pub missing_links: Vec<MissingLink>,
    pub latest_run_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTargetView {
    pub target_id: String,
    pub node_id: String,
    pub benchmark_id: String,
    pub benchmark_rev: Option<String>,
    pub model: String,
    pub arm: String,
    pub theory_id: Option<String>,
    pub stage: String,
    pub instrument: Option<String>,
    pub task_subset: Option<String>,
    pub target_n: i64,
    pub requires_smoke_gate: bool,
    pub requires_canary_gate: bool,
    pub observed: ObservedRuns,
    pub observed_ok: i64,
    pub observed_running: i64,
    pub observed_failed: i64,
    pub observed_invalid: i64,
    #[serde(default)]
    pub ahead_of_gate_runs: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ahead_of_gate_run_ids: Vec<String>,
    pub matched_run_ids: Vec<String>,
    pub matched_runs: Vec<MatchedRunSummary>,
    pub gates: GateProgress,
    pub missing_link: bool,
    pub ready_to_complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanDecisionView {
    pub decision_id: String,
    pub question_id: String,
    pub node_id: String,
    pub question_text: String,
    pub options: Vec<DecisionOption>,
    pub recommended: Option<String>,
    pub status: String,
    pub answer_key: Option<String>,
    pub answer_note: Option<String>,
    pub answered_by: Option<String>,
    pub answered_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanNodeView {
    pub node_id: String,
    pub question_id: String,
    pub wave: Option<String>,
    pub kind: String,
    pub stage: String,
    pub title: String,
    pub instructions: Option<String>,
    pub status: String,
    pub declared_status: String,
    pub evidence_state: String,
    pub approval_state: String,
    pub spec: Value,
    pub planned: NodePlanned,
    pub observed: NodeObserved,
    pub outcome: Option<String>,
    pub evidence: Option<StepEvidence>,
    pub outcome_note: Option<String>,
    pub completed_by: Option<String>,
    pub completed_at: Option<String>,
    pub contributor: Option<String>,
    pub last_activity_at: Option<String>,
    pub freshness: String,
    pub age_hours: Option<f64>,
    /// `age_hours` to a tenth of an hour.
    pub hours_since_activity: Option<f64>,
    pub depends_on: Vec<String>,
    pub run_targets: Vec<RunTargetView>,
    pub open_decisions: Vec<String>,
    pub ready_to_complete: bool,
    pub ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanView {
    pub question_id: String,
    pub playbook: String,
    pub status: String,
    pub revision: i64,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub nodes: Vec<PlanNodeView>,
    pub edges: Vec<PlanEdgeInput>,
    pub decisions: Vec<PlanDecisionView>,
    pub untested_theories: Vec<UntestedTheory>,
    pub missing_links: Vec<MissingLink>,
    pub warnings: Vec<String>,
    pub summary: Value,
    /// The repo the question's runner is in, for the texts of a theory's steps.
    #[serde(skip)]
    pub runner_repo: Option<String>,
    /// The version each benchmark of the plan is at now, for the texts of a gate.
    #[serde(skip)]
    pub benchmark_versions: BTreeMap<String, String>,
}

/// Checks whether a directed graph contains a cycle using Kahn's algorithm.
pub fn has_cycle(nodes: &[String], edges: &[(String, String)]) -> bool {
    let mut indeg: HashMap<&str, usize> = nodes.iter().map(|n| (n.as_str(), 0)).collect();
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for (u, v) in edges {
        if !indeg.contains_key(u.as_str()) || !indeg.contains_key(v.as_str()) {
            continue;
        }
        adj.entry(u.as_str()).or_default().push(v.as_str());
        *indeg.entry(v.as_str()).or_insert(0) += 1;
    }
    let mut q: VecDeque<&str> = indeg.iter().filter(|&(_, &d)| d == 0).map(|(&k, _)| k).collect();
    let mut visited = 0usize;
    while let Some(u) = q.pop_front() {
        visited += 1;
        if let Some(nbrs) = adj.get(u) {
            for &v in nbrs {
                let d = indeg.get_mut(v).unwrap();
                *d -= 1;
                if *d == 0 {
                    q.push_back(v);
                }
            }
        }
    }
    visited != nodes.len()
}

fn build_wave_nodes(
    qid: &str,
    wave: &str,
    benchmarks: &[String],
    model: Option<&str>,
    arms: &[String],
    arm_theories: &BTreeMap<String, String>,
    n: i64,
    instrument: Option<&str>,
    task_subset: Option<&str>,
) -> (Vec<PlanNodeInput>, Vec<PlanEdgeInput>, Vec<RunTargetInput>) {
    let p = wave.to_uppercase();
    let mut theories_spec = serde_json::Map::new();
    let mut prereg_spec = serde_json::Map::new();
    prereg_spec.insert("n".into(), json!(n));
    prereg_spec.insert("arms".into(), json!(arms));
    prereg_spec.insert("benchmarks".into(), json!(benchmarks));
    let mut batch_spec = serde_json::Map::new();
    batch_spec.insert("n".into(), json!(n));
    batch_spec.insert("arms".into(), json!(arms));
    batch_spec.insert("benchmarks".into(), json!(benchmarks));
    if !arm_theories.is_empty() {
        theories_spec.insert("arm_theories".into(), json!(arm_theories));
        prereg_spec.insert("arm_theories".into(), json!(arm_theories));
        batch_spec.insert("arm_theories".into(), json!(arm_theories));
    }
    let nodes = vec![
        PlanNodeInput {
            node_id: format!("{p}-LIT"),
            wave: Some(wave.into()),
            kind: "lit_discovery".into(),
            title: format!("{wave}: Literature discovery & prior art"),
            instructions: Some("Harvest primary papers with verified IDs/citations and identify candidate mechanisms and failure modes.".into()),
            spec: Some(json!({})),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-THEORIES"),
            wave: Some(wave.into()),
            kind: "theory_gen".into(),
            title: format!("{wave}: Register competing theories & scope"),
            instructions: Some("Submit competing theories via submit_theory(question_id=...) with falsifiable hypotheses, scope, and a compute-matched BoN-k baseline when spending >= 1.5x CONTROL.".into()),
            spec: Some(Value::Object(theories_spec)),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-PREREG"),
            wave: Some(wave.into()),
            kind: "prereg".into(),
            title: format!("{wave}: Pre-register arms, N, delta_min, gates & stop rules"),
            instructions: Some("Freeze PREREG.md before any scored run: arms, benchmarks, benchmark_rev, model, N from n_req, delta_min, inference engine, hard smoke/canary gates, and explicit stop rules.".into()),
            spec: Some(Value::Object(prereg_spec)),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-PREP"),
            wave: Some(wave.into()),
            kind: "prep".into(),
            title: format!("{wave}: Prep harness, sandbox & parity review"),
            instructions: Some("Prepare runner, arms, sandbox isolation, and confirm arm parity and zero ground-truth leakage before smoke.".into()),
            spec: Some(json!({})),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-SMOKE"),
            wave: Some(wave.into()),
            kind: "smoke".into(),
            title: format!("{wave}: Smoke & canary runs (N=1/arm) + record gates"),
            instructions: Some("Run N=1 interleaved per arm (stage=smoke) and canary for any tool_mediated theory. Record passing gates via record_gate before advancing.".into()),
            spec: Some(json!({"n": 1})),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-PILOT-GATE"),
            wave: Some(wave.into()),
            kind: "pilot_gate".into(),
            title: format!("{wave}: Pilot / launch gate & CONTROL band check"),
            instructions: Some("Verify clean smoke/canary gates, measured per-run tokens/cost, and CONTROL operating band (20-75%). Raise a plan_decision for launch approval or amend to recalibrate.".into()),
            spec: Some(json!({"control_band": [0.20, 0.75]})),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-BATCH"),
            wave: Some(wave.into()),
            kind: "scored_wave".into(),
            title: format!("{wave}: Scored interleaved wave (N={n}/arm)"),
            instructions: Some("Run interleaved CONTROL and treatment arms to target N with code_ref, tags.question, tags.instrument, tags.task_subset, and tags.stage=scored.".into()),
            spec: Some(Value::Object(batch_spec)),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-ANALYSE"),
            wave: Some(wave.into()),
            kind: "analysis".into(),
            title: format!("{wave}: Analysis, pooled lift & cost multiple"),
            instructions: Some("Inspect get_research_question, get_theory, confidence, and median cost multiple vs CONTROL (plus BoN-k when >= 1.5x spend).".into()),
            spec: Some(json!({})),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
        PlanNodeInput {
            node_id: format!("{p}-WRITEUP"),
            wave: Some(wave.into()),
            kind: "verdict".into(),
            title: format!("{wave}: Write-up & theory logs"),
            instructions: Some("Write RESULTS.md, update question doc & theory cards, and attach theory_logs citing exact run_ids.".into()),
            spec: Some(json!({})),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        },
    ];
    let mut edges = Vec::new();
    for pair in nodes.windows(2) {
        edges.push(PlanEdgeInput {
            from_node_id: pair[0].node_id.clone(),
            to_node_id: pair[1].node_id.clone(),
            edge_kind: "blocks".into(),
        });
    }
    let mut targets = Vec::new();
    if let Some(m) = model.filter(|s| !s.is_empty()) {
        for bench in benchmarks {
            for arm in arms {
                let tid = if arm.eq_ignore_ascii_case("CONTROL") {
                    None
                } else if let Some(mapped) = arm_theories.get(arm) {
                    Some(mapped.clone())
                } else {
                    Some(arm.clone())
                };
                let slug = format!("{}-{}-{}", bench, arm, m).replace(['/', ' ', ':'], "_");
                targets.push(RunTargetInput {
                    target_id: Some(format!("{p}-SMOKE-{slug}")),
                    node_id: format!("{p}-SMOKE"),
                    benchmark_id: bench.clone(),
                    benchmark_rev: None,
                    model: m.into(),
                    arm: arm.clone(),
                    theory_id: tid.clone(),
                    stage: "smoke".into(),
                    instrument: instrument.map(String::from),
                    task_subset: task_subset.map(String::from).or_else(|| Some("all".into())),
                    target_n: 1,
                    requires_smoke_gate: true,
                    requires_canary_gate: false,
                });
                targets.push(RunTargetInput {
                    target_id: Some(format!("{p}-BATCH-{slug}")),
                    node_id: format!("{p}-BATCH"),
                    benchmark_id: bench.clone(),
                    benchmark_rev: None,
                    model: m.into(),
                    arm: arm.clone(),
                    theory_id: tid,
                    stage: "scored".into(),
                    instrument: instrument.map(String::from),
                    task_subset: task_subset.map(String::from).or_else(|| Some("all".into())),
                    target_n: n.max(1),
                    requires_smoke_gate: true,
                    requires_canary_gate: false,
                });
            }
        }
    }
    let _ = qid;
    (nodes, edges, targets)
}

fn check_playbook(playbook: &str) -> LedgerResult<()> {
    if VALID_PLAYBOOKS.contains(&playbook) {
        return Ok(());
    }
    Err(LedgerError::BadRequest(format!("unknown playbook '{playbook}'; expected one of: {}", VALID_PLAYBOOKS.join(", "))))
}

fn build_playbook_graph(
    qid: &str,
    req: &CreatePlanReq,
    default_benchmarks: &[String],
    default_model: Option<&str>,
) -> LedgerResult<(Vec<PlanNodeInput>, Vec<PlanEdgeInput>, Vec<RunTargetInput>)> {
    let mut arms = req.arms.clone();
    // wave-only leans on control runs already in the ledger, so there a list without CONTROL stands as sent.
    if arms.is_empty() || req.playbook != "wave-only" && !arms.iter().any(|a| a.trim().eq_ignore_ascii_case("CONTROL")) {
        arms.insert(0, "CONTROL".into());
    }
    let benches: Vec<String> = if req.benchmarks.is_empty() { default_benchmarks.to_vec() } else { req.benchmarks.clone() };
    let model = req.model.as_deref().or(default_model);
    let wave = req.wave.clone().unwrap_or_else(|| format!("{}w1", qid.to_ascii_lowercase()));

    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut targets = Vec::new();

    if req.playbook == "standard-research-loop-v1" || req.playbook == "calibration-only" {
        let frame_id = format!("{qid}-FRAME");
        let calib_id = format!("{qid}-CALIB");
        let mut frame_spec = serde_json::Map::new();
        frame_spec.insert("baseline_model".into(), json!(model));
        if req.subjects_tbd {
            frame_spec.insert("subjects_tbd".into(), json!(true));
        }
        let frame_instructions = if req.subjects_tbd {
            "Document framing scope with subjects_tbd=true (baseline_model and linked benchmarks may remain null/empty until calibration selects subjects)."
        } else {
            "Confirm one explicit baseline_model on the question and link target benchmarks. Model changes are competing theories, never mixed into CONTROL."
        };
        nodes.push(PlanNodeInput {
            node_id: frame_id.clone(),
            wave: None,
            kind: "frame".into(),
            title: format!("{qid}: Question framing & baseline model"),
            instructions: Some(frame_instructions.into()),
            spec: Some(Value::Object(frame_spec)),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        });
        let mut calib_spec = serde_json::Map::new();
        calib_spec.insert("control_band".into(), json!([0.20, 0.75]));
        calib_spec.insert("calibration_n".into(), json!(req.calibration_n));
        if req.retrospective_calibration {
            calib_spec.insert("retrospective".into(), json!(true));
            if !req.source_benchmarks.is_empty() {
                calib_spec.insert("source_benchmarks".into(), json!(req.source_benchmarks));
            }
            if !req.source_run_ids.is_empty() {
                calib_spec.insert("source_run_ids".into(), json!(req.source_run_ids));
            }
        }
        let calib_instructions = if req.retrospective_calibration {
            "Perform retrospective calibration using existing CONTROL runs from spec.source_benchmarks / spec.source_run_ids, verify operating band and engine, and record calibration evidence."
        } else {
            "Run 10-20 CONTROL runs on baseline_model (or 1 deterministic) using the agent out of the box in its native harness (full default toolset + simple naive prompt). Verify the 20-75% operating band, calibrate the inference engine and delta_min, and record calibration evidence."
        };
        nodes.push(PlanNodeInput {
            node_id: calib_id.clone(),
            wave: None,
            kind: "calibration".into(),
            title: format!("{qid}: Benchmark calibration (CONTROL 20-75% band)"),
            instructions: Some(calib_instructions.into()),
            spec: Some(Value::Object(calib_spec)),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        });
        edges.push(PlanEdgeInput { from_node_id: frame_id, to_node_id: calib_id.clone(), edge_kind: "blocks".into() });
        if !req.retrospective_calibration {
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                for b in &benches {
                    let slug = format!("{}-CONTROL-{}", b, m).replace(['/', ' ', ':'], "_");
                    targets.push(RunTargetInput {
                        target_id: Some(format!("{calib_id}-{slug}")),
                        node_id: calib_id.clone(),
                        benchmark_id: b.clone(),
                        benchmark_rev: None,
                        model: m.into(),
                        arm: "CONTROL".into(),
                        theory_id: None,
                        stage: "scored".into(),
                        instrument: req.instrument.clone(),
                        task_subset: req.task_subset.clone().or_else(|| Some("all".into())),
                        target_n: req.calibration_n.max(1),
                        requires_smoke_gate: false,
                        requires_canary_gate: false,
                    });
                }
            }
        }
        if req.playbook == "standard-research-loop-v1" {
            let (wn, we, wt) = build_wave_nodes(qid, &wave, &benches, model, &arms, &req.arm_theories, req.n, req.instrument.as_deref(), req.task_subset.as_deref());
            if let Some(first) = wn.first() {
                edges.push(PlanEdgeInput { from_node_id: calib_id, to_node_id: first.node_id.clone(), edge_kind: "blocks".into() });
            }
            nodes.extend(wn);
            edges.extend(we);
            targets.extend(wt);
        }
    } else if req.playbook == "wave-only" {
        let (wn, we, wt) = build_wave_nodes(qid, &wave, &benches, model, &arms, &req.arm_theories, req.n, req.instrument.as_deref(), req.task_subset.as_deref());
        nodes.extend(wn);
        edges.extend(we);
        targets.extend(wt);
    }

    // Append any custom nodes, edges, and run targets.
    nodes.extend(req.nodes.clone());
    edges.extend(req.edges.clone());
    targets.extend(req.run_targets.clone());

    if nodes.is_empty() {
        return Err(LedgerError::BadRequest("plan must contain at least one node".into()));
    }
    validate_graph(&nodes, &edges)?;
    Ok((nodes, edges, targets))
}

fn validate_graph(nodes: &[PlanNodeInput], edges: &[PlanEdgeInput]) -> LedgerResult<()> {
    let mut ids = HashSet::new();
    for n in nodes {
        if n.node_id.trim().is_empty() {
            return Err(LedgerError::BadRequest("node_id must be non-empty".into()));
        }
        if !VALID_NODE_KINDS.contains(&n.kind.as_str()) {
            return Err(LedgerError::BadRequest(format!("invalid node kind '{}'", n.kind)));
        }
        if let Some(ref s) = n.spec {
            validate_node_spec(s)?;
        }
        if !ids.insert(n.node_id.clone()) {
            return Err(LedgerError::BadRequest(format!("duplicate node_id '{}'", n.node_id)));
        }
    }
    let mut edge_pairs = Vec::with_capacity(edges.len());
    for e in edges {
        if !ids.contains(&e.from_node_id) || !ids.contains(&e.to_node_id) {
            return Err(LedgerError::BadRequest(format!(
                "edge {} -> {} references unknown node",
                e.from_node_id, e.to_node_id
            )));
        }
        if e.from_node_id == e.to_node_id {
            return Err(LedgerError::BadRequest(format!("self-edge on '{}'", e.from_node_id)));
        }
        edge_pairs.push((e.from_node_id.clone(), e.to_node_id.clone()));
    }
    let all_ids: Vec<String> = ids.into_iter().collect();
    if has_cycle(&all_ids, &edge_pairs) {
        return Err(LedgerError::BadRequest("plan graph contains a cycle".into()));
    }
    Ok(())
}

/// The four steps a contributor gets for testing one theory on a question that already has its baseline: write the arm,
/// smoke it, run it, read it. The baseline runs are the question's own; only the theory's arm is run.
#[allow(clippy::too_many_arguments)]
fn build_theory_wave(
    wave: &str,
    theory: &str,
    benchmark: &str,
    model: &str,
    n: i64,
    instrument: Option<&str>,
    task_subset: Option<&str>,
) -> (Vec<PlanNodeInput>, Vec<PlanEdgeInput>, Vec<RunTargetInput>) {
    let p = wave.to_uppercase();
    let steps = [
        ("PREP", "prep", "Write the theory as an arm of the runner".to_string()),
        ("SMOKE", "smoke", "Smoke run".to_string()),
        ("BATCH", "scored_wave", format!("Scored runs (N={n})")),
        ("ANALYSE", "analysis", "Read the result".to_string()),
    ];
    let nodes: Vec<PlanNodeInput> = steps
        .into_iter()
        .map(|(id, kind, title)| PlanNodeInput {
            node_id: format!("{p}-{id}"),
            wave: Some(wave.into()),
            kind: kind.into(),
            title: format!("{wave}: {title}"),
            instructions: None,
            spec: Some(json!({"theory_wave": true, "theory_id": theory, "n": n, "benchmark_id": benchmark, "model": model})),
            contributor: None,
            status: None,
            last_activity_at: None,
            remaining: None,
        })
        .collect();
    let edges = nodes
        .windows(2)
        .map(|pair| PlanEdgeInput { from_node_id: pair[0].node_id.clone(), to_node_id: pair[1].node_id.clone(), edge_kind: "blocks".into() })
        .collect();
    let slug = format!("{benchmark}-{theory}-{model}").replace(['/', ' ', ':'], "_");
    let target = |step: &str, stage: &str, target_n: i64, gate: bool| RunTargetInput {
        target_id: Some(format!("{p}-{step}-{slug}")),
        node_id: format!("{p}-{step}"),
        benchmark_id: benchmark.into(),
        benchmark_rev: None,
        model: model.into(),
        arm: theory.into(),
        theory_id: Some(theory.into()),
        stage: stage.into(),
        instrument: instrument.map(String::from),
        task_subset: Some(task_subset.unwrap_or("all").into()),
        target_n,
        requires_smoke_gate: gate,
        requires_canary_gate: false,
    };
    (nodes, edges, vec![target("SMOKE", "smoke", 1, false), target("BATCH", "scored", n, true)])
}

/// A refused write, or what the write made.
pub type Written<T> = Result<T, Value>;

/// The first of `nodes` that the question's plan already has, refused.
fn taken_node(existing: &PlanView, nodes: &[PlanNodeInput]) -> Option<Value> {
    let id = nodes.iter().map(|n| &n.node_id).find(|id| existing.nodes.iter().any(|n| n.node_id == **id))?;
    Some(refused("already_exists", format!("node {id} already exists in plan for {}", existing.question_id), json!({"node_id": id})))
}

/// The next free place in a plan's order, or in the order of a step's targets.
fn next_position(db: &Db, qid: &str, targets_of: Option<&str>) -> LedgerResult<i64> {
    let row = match targets_of {
        None => db.query_optional("SELECT MAX(position) AS last, COUNT(*) AS n FROM plan_nodes WHERE question_id = ?", args![qid.to_string()])?,
        Some(node) => db.query_optional(
            "SELECT MAX(position) AS last, COUNT(*) AS n FROM plan_run_targets WHERE question_id = ? AND node_id = ?",
            args![qid.to_string(), node.to_string()],
        )?,
    };
    let Some(row) = row else { return Ok(0) };
    let last: Option<i64> = row.get("last")?;
    Ok(last.map_or(0, |p| p + 1).max(row.get("n")?))
}

/// The ids of a plan's run targets with those `targets` ask for. An id asked for twice, or that the plan has, is refused:
/// call it before anything is written.
fn target_ids(mut taken: HashSet<String>, targets: &[RunTargetInput]) -> LedgerResult<HashSet<String>> {
    for id in targets.iter().filter_map(|t| t.target_id.as_ref()) {
        if !taken.insert(id.clone()) {
            return Err(LedgerError::BadRequest(format!("duplicate target_id '{id}'")));
        }
    }
    Ok(taken)
}

fn stored_target_ids(db: &Db, qid: &str) -> LedgerResult<HashSet<String>> {
    let rows = db.query("SELECT target_id FROM plan_run_targets WHERE question_id = ?", args![qid.to_string()])?;
    Ok(rows.iter().map(|r| r.get("target_id")).collect::<Result<_, _>>()?)
}

fn insert_nodes_edges_targets(
    db: &Db,
    qid: &str,
    nodes: &[PlanNodeInput],
    edges: &[PlanEdgeInput],
    targets: &[RunTargetInput],
    now: &str,
    actor: Option<&str>,
) -> LedgerResult<()> {
    let mut taken = target_ids(stored_target_ids(db, qid)?, targets)?;
    let first = next_position(db, qid, None)?;
    for (i, n) in nodes.iter().enumerate() {
        let mut spec_val = n.spec.clone().unwrap_or_else(|| json!({}));
        if let Some(rem) = n.remaining {
            if let Some(obj) = spec_val.as_object_mut() {
                obj.entry("remaining").or_insert_with(|| json!(rem));
            }
        }
        let spec_json = serde_json::to_string(&spec_val).unwrap_or_else(|_| "{}".into());
        let status = match n.status.as_deref() {
            Some(s) if VALID_NODE_STATUSES.contains(&s) => s.to_string(),
            _ => "pending".to_string(),
        };
        let contributor = n.contributor.clone().or_else(|| actor.map(String::from));
        let last_activity_at = n.last_activity_at.clone().unwrap_or_else(|| now.to_string());
        db.execute(
            "INSERT INTO plan_nodes (node_id, question_id, wave, kind, title, instructions, status, spec_json, outcome_note, completed_by, completed_at, created_at, updated_at, contributor, last_activity_at, position)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?, ?, ?)",
            args![
                n.node_id.clone(),
                qid.to_string(),
                n.wave.clone(),
                n.kind.clone(),
                if n.title.trim().is_empty() { n.node_id.clone() } else { n.title.clone() },
                n.instructions.clone(),
                status,
                spec_json,
                now.to_string(),
                now.to_string(),
                contributor,
                last_activity_at,
                first + i as i64
            ],
        )?;
    }
    for e in edges {
        db.execute(
            "INSERT INTO plan_edges (question_id, from_node_id, to_node_id, edge_kind) VALUES (?, ?, ?, ?)",
            args![qid.to_string(), e.from_node_id.clone(), e.to_node_id.clone(), e.edge_kind.clone()],
        )?;
    }
    for t in targets {
        let position = next_position(db, qid, Some(&t.node_id))?;
        // a plan from before migration 39 numbered its targets across all its steps, so the step's next number can be taken
        let tid = t.target_id.clone().unwrap_or_else(|| {
            (position + 1..).map(|n| format!("{}-T{n}", t.node_id)).find(|id| !taken.contains(id)).expect("a free number")
        });
        taken.insert(tid.clone());
        db.execute(
            "INSERT INTO plan_run_targets (target_id, question_id, node_id, benchmark_id, benchmark_rev, model, arm, theory_id, stage, instrument, task_subset, target_n, requires_smoke_gate, requires_canary_gate, position)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            args![
                tid,
                qid.to_string(),
                t.node_id.clone(),
                t.benchmark_id.clone(),
                t.benchmark_rev.clone(),
                t.model.clone(),
                t.arm.clone(),
                t.theory_id.clone(),
                t.stage.clone(),
                t.instrument.clone(),
                t.task_subset.clone(),
                t.target_n.max(1),
                if t.requires_smoke_gate { 1i64 } else { 0i64 },
                if t.requires_canary_gate { 1i64 } else { 0i64 },
                position
            ],
        )?;
    }
    Ok(())
}

pub fn create_plan(ledger_db: &LedgerDb, qid: &str, req: &CreatePlanReq, actor: Option<&str>) -> LedgerResult<Written<PlanView>> {
    let _q = ledger_db
        .get_question(qid)?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {qid}")))?;
    check_playbook(&req.playbook)?;
    let db = ledger_db.raw_db();
    let existing = db.query_optional("SELECT question_id FROM experiment_plans WHERE question_id = ?", args![qid.to_string()])?;
    if existing.is_some() {
        if !req.replace {
            return Ok(Err(refused("already_exists", format!("{qid} already has an experiment plan; amend it, or pass replace"), json!({}))));
        }
        let completed_rows = db.query(
            "SELECT node_id FROM plan_nodes WHERE question_id = ? AND status IN ('done', 'failed') ORDER BY node_id ASC",
            args![qid.to_string()],
        )?;
        let completed: Vec<String> = completed_rows
            .into_iter()
            .filter_map(|r| r.get::<String>("node_id").ok())
            .collect();
        if !completed.is_empty() {
            if !req.force {
                return Err(LedgerError::Conflict(format!(
                    "cannot replace plan for {qid}: {} completed step(s) exist ({}); pass force=true with override_reason to replace",
                    completed.len(),
                    completed.join(", ")
                )));
            }
            let reason = req.override_reason.as_deref().map(str::trim).unwrap_or("");
            if reason.is_empty() {
                return Err(LedgerError::BadRequest("force=true requires a non-empty override_reason".into()));
            }
        }
    }
    validate_arm_theories(ledger_db, qid, &req.arm_theories)?;
    let linked_benches = ledger_db.list_question_benchmarks(qid)?;
    let (baseline, _) = ledger_db.question_config(qid)?;
    let baseline_model = baseline.map(|b| b.model);
    let (nodes, edges, targets) = build_playbook_graph(qid, req, &linked_benches, baseline_model.as_deref())?;
    target_ids(HashSet::new(), &targets)?;

    if existing.is_some() {
        // Cleanly replace prior plan rows for this question.
        db.execute("DELETE FROM plan_run_targets WHERE question_id = ?", args![qid.to_string()])?;
        db.execute("DELETE FROM plan_decisions WHERE question_id = ?", args![qid.to_string()])?;
        db.execute("DELETE FROM plan_edges WHERE question_id = ?", args![qid.to_string()])?;
        db.execute("DELETE FROM plan_nodes WHERE question_id = ?", args![qid.to_string()])?;
        db.execute("DELETE FROM experiment_plans WHERE question_id = ?", args![qid.to_string()])?;
    }

    let now = now_iso();
    db.execute(
        "INSERT INTO experiment_plans (question_id, playbook, status, revision, created_by, created_at, updated_at)
         VALUES (?, ?, 'active', 1, ?, ?, ?)",
        args![qid.to_string(), req.playbook.clone(), actor.map(String::from), now.clone(), now.clone()],
    )?;
    insert_nodes_edges_targets(db, qid, &nodes, &edges, &targets, &now, actor)?;
    read_plan(ledger_db, qid, None).map(Ok)
}

fn verified_run_ids(db: &Db, ids: &[String]) -> LedgerResult<(Vec<String>, Vec<String>)> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let exists = db.query_optional("SELECT run_id FROM runs WHERE run_id = ?", args![id.to_string()])?;
        if exists.is_some() {
            found.push(id.to_string());
        } else {
            missing.push(id.to_string());
        }
    }
    Ok((found, missing))
}

fn verified_gate_ids(db: &Db, ids: &[String]) -> LedgerResult<(Vec<String>, Vec<String>)> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let exists = db.query_optional("SELECT gate_id FROM validity_gates WHERE gate_id = ?", args![id.to_string()])?;
        if exists.is_some() {
            found.push(id.to_string());
        } else {
            missing.push(id.to_string());
        }
    }
    Ok((found, missing))
}

fn verified_theory_log_ids(db: &Db, ids: &[String]) -> LedgerResult<(Vec<String>, Vec<String>)> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let exists = db.query_optional("SELECT log_id FROM theory_logs WHERE log_id = ?", args![id.to_string()])?;
        if exists.is_some() {
            found.push(id.to_string());
        } else {
            missing.push(id.to_string());
        }
    }
    Ok((found, missing))
}

/// Whether an owner's answer says no. A key such as `reject_wave` is a no by its first word: a runner token's permission
/// hangs on this, so a doubtful key refuses. A label is a sentence ("No fourth seed needed"), so it is a no only when it is
/// one of the words alone or opens with a verb that cannot mean yes.
fn is_refusal(answer_key: &str, options: &[DecisionOption]) -> bool {
    const VERBS: [&str; 7] = ["reject", "rejected", "decline", "declined", "deny", "denied", "abort"];
    const WORDS: [&str; 4] = ["no", "stop", "hold", "cancel"];
    let words = |text: &str| -> Vec<String> {
        text.to_ascii_lowercase().replace("don't", "do not").split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
    };
    let key = words(answer_key);
    let label = options.iter().find(|o| o.key == answer_key).map(|o| words(&o.label)).unwrap_or_default();
    let opens = |text: &[String], with: &[&str]| text.first().is_some_and(|w| with.contains(&w.as_str()));
    let do_not = |text: &[String]| text.len() > 1 && text[0] == "do" && text[1] == "not";
    opens(&key, &VERBS) || opens(&key, &WORDS) || do_not(&key) || opens(&label, &VERBS) || do_not(&label) || (label.len() == 1 && opens(&label, &WORDS)) || label == ["no", "go"]
}

/// Whether a step has the owner's go-ahead. A launch gate needs one, so it says so before anyone has asked.
fn derive_approval_state(kind: &str, node_decisions: &[&PlanDecisionView]) -> String {
    if node_decisions.is_empty() {
        return if kind == "pilot_gate" { "needs_owner" } else { "not_required" }.into();
    }
    if node_decisions.iter().any(|d| d.status == "open") {
        return "pending_human".into();
    }
    if let Some(last) = node_decisions.iter().rev().find(|d| d.status == "answered") {
        return if last.answer_key.as_deref().is_some_and(|key| is_refusal(key, &last.options)) { "rejected" } else { "approved" }.into();
    }
    "not_required".into()
}

struct TargetProgress {
    observed: ObservedRuns,
    gates: GateProgress,
    matched_runs: Vec<MatchedRunSummary>,
    remediated_runs: i64,
    ahead_of_gate_run_ids: Vec<String>,
    imported_ok_run_ids: Vec<String>,
    missing_links: Vec<MissingLink>,
    latest_run_at: Option<String>,
    ready_to_complete: bool,
}

fn compute_target_progress(
    db: &Db,
    qid: &str,
    all_gates: &[GateRecord],
    t: &RunTargetInput,
    wave: Option<&str>,
    spec: &Value,
    gates_blocked: bool,
    imported_source_run_ids: &HashSet<String>,
    has_imported_smoke_gate: bool,
) -> LedgerResult<TargetProgress> {
    let rows = db.query(
        "SELECT run_id, status, timed_out, wave, benchmark_rev, tags_json, created_at, completed_at
         FROM runs
         WHERE benchmark_id = ? AND model = ? AND arm = ?
         ORDER BY created_at ASC, run_id ASC",
        args![t.benchmark_id.clone(), t.model.clone(), t.arm.clone()],
    )?;
    let credit_smoke_to_scored = spec.get("credit_smoke_to_scored").and_then(Value::as_bool) == Some(true);
    let allow_historical_controls = spec.get("allow_historical_controls").and_then(Value::as_bool) == Some(true);
    let source_run_set: HashSet<String> = spec_source_run_ids(spec).into_iter().collect();

    let mut ok = 0i64;
    let mut running = 0i64;
    let mut failed = 0i64;
    let mut timed_out = 0i64;
    let mut invalidated = 0i64;
    let mut ok_run_ids = Vec::new();
    let mut ahead_of_gate_run_ids = Vec::new();
    let mut imported_ok_run_ids = Vec::new();
    let mut matched_runs: Vec<MatchedRunSummary> = Vec::new();
    let mut seen_run_ids: HashSet<String> = HashSet::new();
    let mut missing_links: Vec<MissingLink> = Vec::new();
    let mut latest_run_at: Option<String> = None;
    let mut failed_created_at: Vec<String> = Vec::new();
    let mut ok_timestamps: Vec<String> = Vec::new();

    for r in rows {
        let run_id: String = r.get("run_id")?;
        if !seen_run_ids.insert(run_id.clone()) {
            continue;
        }
        let r_wave: Option<String> = r.get("wave")?;
        let tags_raw: Option<String> = r.get("tags_json")?;
        let tags: Value = tags_raw.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| json!({}));
        let r_question = tags
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let is_imported_source = imported_source_run_ids.contains(&run_id);
        let is_cited_source = source_run_set.contains(&run_id) || is_imported_source;

        if let Some(w) = wave {
            let wave_matches = r_wave.as_deref() == Some(w);
            let hist_ctrl_ok = t.arm.eq_ignore_ascii_case("CONTROL")
                && t.stage == "scored"
                && (allow_historical_controls || is_cited_source)
                && (r_question.is_some_and(|rq| rq.eq_ignore_ascii_case(qid)) || is_cited_source);
            if !wave_matches && !hist_ctrl_ok && !is_imported_source {
                continue;
            }
        } else if r_wave.is_some_and(|w| !w.trim().is_empty()) && !is_cited_source {
            continue; // a wave's run is not a run of a step outside any wave
        }
        if let Some(ref want_rev) = t.benchmark_rev {
            let r_rev: String = r.get("benchmark_rev")?;
            if &r_rev != want_rev {
                continue;
            }
        }
        let r_stage = tags.get("stage").and_then(Value::as_str).unwrap_or("scored");
        if t.stage == "smoke" && r_stage != "smoke" {
            continue;
        }
        if t.stage == "pilot" && r_stage != "pilot" {
            continue;
        }
        if t.stage == "scored" {
            if r_stage == "pilot" || r_stage == "screener" {
                continue;
            }
            if r_stage == "smoke" && !credit_smoke_to_scored {
                continue;
            }
        }
        if let Some(ref want_inst) = t.instrument {
            if tags.get("instrument").and_then(Value::as_str) != Some(want_inst.as_str()) {
                continue;
            }
        }
        if let Some(ref want_sub) = t.task_subset {
            let r_sub = tags.get("task_subset").and_then(Value::as_str).unwrap_or("all");
            if r_sub != want_sub.as_str() {
                continue;
            }
        }

        // Enforce explicit question link: never guess from shared benchmarks, and surface missing tags.question.
        match r_question {
            Some(rq) if rq.eq_ignore_ascii_case(qid) => {}
            Some(_) => {
                if !is_cited_source {
                    continue;
                }
            }
            None => {
                if !is_cited_source {
                    missing_links.push(MissingLink {
                        kind: "run".into(),
                        id: run_id.clone(),
                        node_id: Some(t.node_id.clone()),
                        target_id: t.target_id.clone(),
                        reason: format!(
                            "unlinked run {run_id} matches {} {} ({}) but is missing tags.question",
                            t.benchmark_id, t.arm, t.model
                        ),
                    });
                    continue;
                }
            }
        }

        let status: String = r.get("status")?;
        let to_flag: i64 = r.get("timed_out")?;
        let effective_status = if status == "ok" && to_flag != 0 {
            "timeout".to_string()
        } else {
            status.clone()
        };
        let created_at: String = r.get("created_at")?;
        let completed_at: Option<String> = r.get("completed_at")?;
        let ts = completed_at.as_deref().unwrap_or(created_at.as_str());
        if let Some(newer) = newer_timestamp(latest_run_at.as_deref(), Some(ts)) {
            latest_run_at = Some(newer.to_string());
        }

        matched_runs.push(MatchedRunSummary {
            run_id: run_id.clone(),
            status: effective_status.clone(),
            created_at: created_at.clone(),
            completed_at: completed_at.clone(),
            stage: Some(r_stage.to_string()),
        });

        match effective_status.as_str() {
            "ok" => {
                if gates_blocked {
                    ahead_of_gate_run_ids.push(run_id);
                } else {
                    ok += 1;
                    ok_run_ids.push(run_id.clone());
                    if is_imported_source {
                        imported_ok_run_ids.push(run_id);
                    }
                    ok_timestamps.push(completed_at.unwrap_or(created_at));
                }
            }
            "running" => running += 1,
            "failed" => {
                failed += 1;
                if to_flag != 0 {
                    timed_out += 1;
                }
                failed_created_at.push(created_at);
            }
            "timeout" => {
                failed += 1;
                timed_out += 1;
                failed_created_at.push(created_at);
            }
            "invalid" => invalidated += 1,
            _ => {}
        }
    }

    let remediated_runs = if ok >= t.target_n {
        failed_created_at.len() as i64
    } else {
        failed_created_at
            .iter()
            .filter(|ft| ok_timestamps.iter().any(|ot| newer_timestamp(Some(ft.as_str()), Some(ot.as_str())) == Some(ot.as_str()) && ot.as_str() != ft.as_str()))
            .count() as i64
    };

    let remaining = (t.target_n - ok).max(0);

    let gate_status = |kind: &str, required: bool| -> String {
        if !required {
            return "not_required".into();
        }
        let mut saw_failed = false;
        for g in all_gates {
            if g.benchmark_id != t.benchmark_id || g.kind != kind {
                continue;
            }
            let wave_ok = match (wave, g.wave.as_deref()) {
                (Some(w), Some(gw)) => gw == w,
                (None, _) => true,
                (Some(_), None) => g.theory_id.as_deref() == t.theory_id.as_deref(),
            };
            let tid_ok = match (g.theory_id.as_deref(), t.theory_id.as_deref()) {
                (Some(gt), Some(tt)) => gt == tt,
                (None, _) => true,
                (Some(_), None) => false,
            };
            if wave_ok && tid_ok {
                if g.passed {
                    return "passed".into();
                }
                saw_failed = true;
            }
        }
        if saw_failed { "failed".into() } else { "missing".into() }
    };

    let mut smoke = gate_status("smoke", t.requires_smoke_gate);
    if t.requires_smoke_gate && smoke == "missing" && has_imported_smoke_gate && !gates_blocked {
        smoke = "imported".into();
    }
    let canary = gate_status("canary", t.requires_canary_gate);
    let gates_ok = (!t.requires_smoke_gate || smoke == "passed" || smoke == "imported")
        && (!t.requires_canary_gate || canary == "passed");
    let ready_to_complete = !gates_blocked && remaining == 0 && gates_ok;

    Ok(TargetProgress {
        observed: ObservedRuns { ok, running, failed, timed_out, invalidated, remaining, run_ids: ok_run_ids },
        gates: GateProgress { smoke, canary },
        matched_runs,
        remediated_runs,
        ahead_of_gate_run_ids,
        imported_ok_run_ids,
        missing_links,
        latest_run_at,
        ready_to_complete,
    })
}

pub fn read_plan(ledger_db: &LedgerDb, qid: &str, wave_filter: Option<&str>) -> LedgerResult<PlanView> {
    let db = ledger_db.raw_db();
    let plan_row = db
        .query_optional(
            "SELECT question_id, playbook, status, revision, created_by, created_at, updated_at, runner_repo
             FROM experiment_plans WHERE question_id = ?",
            args![qid.to_string()],
        )?
        .ok_or_else(|| LedgerError::NotFound(format!("no experiment plan for {qid}")))?;

    let linked_benches: Vec<String> = ledger_db.list_question_benchmarks(qid).unwrap_or_default();
    let linked_bench_set: HashSet<&str> = linked_benches.iter().map(String::as_str).collect();
    let (baseline_cfg, _) = ledger_db.question_config(qid).unwrap_or((None, BTreeMap::new()));
    let registered_theories: Vec<String> = ledger_db.theories_of_question(qid).unwrap_or_default();

    let edge_rows = db.query(
        "SELECT from_node_id, to_node_id, edge_kind FROM plan_edges WHERE question_id = ? ORDER BY from_node_id, to_node_id",
        args![qid.to_string()],
    )?;
    let mut edges = Vec::new();
    let mut deps_by_node: HashMap<String, Vec<String>> = HashMap::new();
    for er in edge_rows {
        let from_id: String = er.get("from_node_id")?;
        let to_id: String = er.get("to_node_id")?;
        let edge_kind: String = er.get("edge_kind")?;
        deps_by_node.entry(to_id.clone()).or_default().push(from_id.clone());
        edges.push(PlanEdgeInput { from_node_id: from_id, to_node_id: to_id, edge_kind });
    }

    let dec_rows = db.query(
        "SELECT decision_id, question_id, node_id, question_text, options_json, recommended, status, answer_key, answer_note, answered_by, answered_at, created_at
         FROM plan_decisions WHERE question_id = ? ORDER BY created_at ASC",
        args![qid.to_string()],
    )?;
    let mut decisions = Vec::new();
    let mut open_dec_by_node: HashMap<String, Vec<String>> = HashMap::new();
    for dr in dec_rows {
        let did: String = dr.get("decision_id")?;
        let nid: String = dr.get("node_id")?;
        let status: String = dr.get("status")?;
        if status == "open" {
            open_dec_by_node.entry(nid.clone()).or_default().push(did.clone());
        }
        let opts_raw: String = dr.get("options_json")?;
        let options: Vec<DecisionOption> = serde_json::from_str(&opts_raw).unwrap_or_default();
        decisions.push(PlanDecisionView {
            decision_id: did,
            question_id: dr.get("question_id")?,
            node_id: nid,
            question_text: dr.get("question_text")?,
            options,
            recommended: dr.get("recommended")?,
            status,
            answer_key: dr.get("answer_key")?,
            answer_note: dr.get("answer_note")?,
            answered_by: dr.get("answered_by")?,
            answered_at: dr.get("answered_at")?,
            created_at: dr.get("created_at")?,
        });
    }

    let node_rows = db.query(
        "SELECT node_id, question_id, wave, kind, title, instructions, status, spec_json, outcome_note, completed_by, completed_at, contributor, last_activity_at, updated_at, outcome, evidence_json
         FROM plan_nodes WHERE question_id = ? ORDER BY position IS NULL, position, created_at, node_id",
        args![qid.to_string()],
    )?;
    let mut status_by_id: HashMap<String, String> = HashMap::new();
    let mut outcome_by_id: HashMap<String, Option<String>> = HashMap::new();
    let mut kind_by_id: HashMap<String, String> = HashMap::new();
    let mut evidence_by_id: HashMap<String, Option<StepEvidence>> = HashMap::new();
    let mut raw_nodes = Vec::new();
    for nr in node_rows {
        let nid: String = nr.get("node_id")?;
        let st: String = nr.get("status")?;
        let kind: String = nr.get("kind")?;
        let outcome: Option<String> = nr.get("outcome")?;
        let evidence_raw: Option<String> = nr.get("evidence_json")?;
        let evidence_parsed: Option<StepEvidence> = evidence_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        status_by_id.insert(nid.clone(), st.clone());
        outcome_by_id.insert(nid.clone(), outcome.clone());
        kind_by_id.insert(nid.clone(), kind.clone());
        evidence_by_id.insert(nid.clone(), evidence_parsed);
        let last_act: Option<String> = nr.get::<Option<String>>("last_activity_at")?.or(nr.get::<Option<String>>("updated_at")?);
        raw_nodes.push((
            nid,
            nr.get::<Option<String>>("wave")?,
            kind,
            nr.get::<String>("title")?,
            nr.get::<Option<String>>("instructions")?,
            st,
            nr.get::<String>("spec_json")?,
            nr.get::<Option<String>>("outcome_note")?,
            nr.get::<Option<String>>("completed_by")?,
            nr.get::<Option<String>>("completed_at")?,
            nr.get::<Option<String>>("contributor")?,
            last_act,
            outcome,
            evidence_raw,
        ));
    }

    let mut nodes = Vec::new();
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut ready_ids = Vec::new();
    let mut plan_missing_links: Vec<MissingLink> = Vec::new();
    let mut plan_warnings: Vec<String> = Vec::new();
    let mut planned_theory_set: HashSet<String> = HashSet::new();
    let mut arms_for_theory: HashMap<String, HashSet<String>> = HashMap::new();
    let mut wave_run_status: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut wave_planned_runs: BTreeMap<String, i64> = BTreeMap::new();
    let all_gates = ledger_db.list_gates()?;

    for (nid, wave, kind, title, instructions, status, spec_raw, outcome_note, completed_by, completed_at, contributor, last_activity_at, outcome, evidence_raw) in raw_nodes {
        let mut spec: Value = serde_json::from_str(&spec_raw).unwrap_or_else(|_| json!({}));
        // Auto-clear subjects_tbd on frame once benchmarks are linked on the question.
        if kind == "frame" && spec.get("subjects_tbd").and_then(Value::as_bool) == Some(true) && !linked_benches.is_empty() {
            if let Some(obj) = spec.as_object_mut() {
                obj.insert("subjects_tbd".into(), json!(false));
            }
        }
        let evidence: Option<StepEvidence> = evidence_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());

        let target_rows = db.query(
            "SELECT target_id, node_id, benchmark_id, benchmark_rev, model, arm, theory_id, stage, instrument, task_subset, target_n, requires_smoke_gate, requires_canary_gate
             FROM plan_run_targets WHERE question_id = ? AND node_id = ? ORDER BY position IS NULL, position, target_id",
            args![qid.to_string(), nid.clone()],
        )?;

        // Track planned theories and arm->theory bindings across all nodes (even if wave_filter is active) so untested_theories is accurate.
        for (arm, tid) in spec_arm_theories(&spec) {
            planned_theory_set.insert(tid.clone());
            arms_for_theory.entry(tid).or_default().insert(arm);
        }
        for tr in &target_rows {
            let tr_tid = tr.get::<Option<String>>("theory_id").ok().flatten().filter(|s| !s.trim().is_empty());
            let tr_arm = tr.get::<String>("arm").ok().filter(|s| !s.trim().is_empty());
            if let Some(ref tid) = tr_tid {
                planned_theory_set.insert(tid.clone());
                if let Some(ref arm) = tr_arm {
                    arms_for_theory.entry(tid.clone()).or_default().insert(arm.clone());
                }
            }
            if let Some(ref arm) = tr_arm {
                if !arm.eq_ignore_ascii_case("CONTROL") {
                    planned_theory_set.insert(arm.clone());
                }
            }
        }

        if let Some(wf) = wave_filter {
            if wave.as_deref() != Some(wf) {
                continue;
            }
        }

        // For scored_wave (BATCH) nodes, check whether all transitive upstream pre-batch gate steps
        // (prereg, prep, smoke, pilot_gate, gate) are satisfied (closed with outcome in ["passed", "imported"]).
        let mut unsatisfied_gate_deps: Vec<String> = Vec::new();
        let mut imported_source_run_ids: HashSet<String> = HashSet::new();
        let mut has_imported_smoke_gate = false;
        if kind == "scored_wave" {
            for anc in upstream_ancestors(&nid, &deps_by_node) {
                let anc_kind = kind_by_id.get(&anc).map(String::as_str).unwrap_or("");
                if !is_pre_batch_gate_kind(anc_kind) {
                    continue;
                }
                let anc_status = status_by_id.get(&anc).map(String::as_str);
                let anc_outcome = outcome_by_id.get(&anc).and_then(|o| o.as_deref());
                if !dep_is_satisfied(anc_status, anc_outcome) {
                    unsatisfied_gate_deps.push(anc.clone());
                } else if anc_outcome == Some("imported") {
                    has_imported_smoke_gate = true;
                    if let Some(Some(ev)) = evidence_by_id.get(&anc) {
                        for rid in &ev.source_run_ids {
                            let trimmed = rid.trim();
                            if !trimmed.is_empty() {
                                imported_source_run_ids.insert(trimmed.to_string());
                            }
                        }
                    }
                }
            }
        }
        let batch_gates_satisfied = unsatisfied_gate_deps.is_empty();
        let gates_blocked = kind == "scored_wave" && !batch_gates_satisfied;

        let mut run_targets = Vec::new();
        let mut node_missing_links: Vec<MissingLink> = Vec::new();
        let mut node_seen_runs: HashMap<String, String> = HashMap::new();
        let mut node_ahead_of_gate_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut node_imported_run_set: HashSet<String> = HashSet::new();
        let mut calib_control_ok_run_ids: Vec<String> = Vec::new();
        let mut node_remediated = 0i64;
        let mut node_gates_passed = 0usize;
        let mut node_gates_failed = 0usize;
        let mut node_gates_missing = 0usize;
        let mut node_latest_run_at: Option<String> = None;

        let mut planned_theories: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut planned_benchmarks: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut planned_stages: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut total_planned_runs = 0i64;

        for tr in target_rows {
            let input = RunTargetInput {
                target_id: Some(tr.get("target_id")?),
                node_id: tr.get("node_id")?,
                benchmark_id: tr.get("benchmark_id")?,
                benchmark_rev: tr.get("benchmark_rev")?,
                model: tr.get("model")?,
                arm: tr.get("arm")?,
                theory_id: tr.get("theory_id")?,
                stage: tr.get("stage")?,
                instrument: tr.get("instrument")?,
                task_subset: tr.get("task_subset")?,
                target_n: tr.get("target_n")?,
                requires_smoke_gate: tr.get::<i64>("requires_smoke_gate")? != 0,
                requires_canary_gate: tr.get::<i64>("requires_canary_gate")? != 0,
            };
            total_planned_runs += input.target_n;
            planned_benchmarks.insert(input.benchmark_id.clone());
            planned_stages.insert(input.stage.clone());
            if let Some(ref tid) = input.theory_id {
                planned_theories.insert(tid.clone());
            } else if !input.arm.eq_ignore_ascii_case("CONTROL") {
                planned_theories.insert(input.arm.clone());
            }

            if !linked_benches.is_empty() && !linked_bench_set.contains(input.benchmark_id.as_str()) {
                node_missing_links.push(MissingLink {
                    kind: "benchmark".into(),
                    id: input.benchmark_id.clone(),
                    node_id: Some(nid.clone()),
                    target_id: input.target_id.clone(),
                    reason: format!("benchmark {} is targeted on {} but not linked to {}", input.benchmark_id, nid, qid),
                });
            }

            let prog = compute_target_progress(
                db,
                qid,
                &all_gates,
                &input,
                wave.as_deref(),
                &spec,
                gates_blocked,
                &imported_source_run_ids,
                has_imported_smoke_gate,
            )?;
            if let Some(newer) = newer_timestamp(node_latest_run_at.as_deref(), prog.latest_run_at.as_deref()) {
                node_latest_run_at = Some(newer.to_string());
            }
            node_remediated += prog.remediated_runs;
            let ahead_set: HashSet<&str> = prog.ahead_of_gate_run_ids.iter().map(String::as_str).collect();
            for rid in &prog.ahead_of_gate_run_ids {
                node_ahead_of_gate_set.insert(rid.clone());
            }
            for rid in &prog.imported_ok_run_ids {
                node_imported_run_set.insert(rid.clone());
            }
            if kind == "calibration" && input.arm.eq_ignore_ascii_case("CONTROL") {
                calib_control_ok_run_ids.extend(prog.observed.run_ids.iter().cloned());
            }
            for mr in &prog.matched_runs {
                if ahead_set.contains(mr.run_id.as_str()) {
                    continue;
                }
                node_seen_runs.entry(mr.run_id.clone()).or_insert_with(|| mr.status.clone());
                if let Some(ref w) = wave {
                    wave_run_status
                        .entry(w.clone())
                        .or_default()
                        .entry(mr.run_id.clone())
                        .or_insert_with(|| mr.status.clone());
                }
            }
            if input.requires_smoke_gate {
                match prog.gates.smoke.as_str() {
                    "passed" | "imported" => node_gates_passed += 1,
                    "failed" => node_gates_failed += 1,
                    _ => node_gates_missing += 1,
                }
            }
            if input.requires_canary_gate {
                match prog.gates.canary.as_str() {
                    "passed" => node_gates_passed += 1,
                    "failed" => node_gates_failed += 1,
                    _ => node_gates_missing += 1,
                }
            }
            let has_missing_link = !prog.missing_links.is_empty();
            node_missing_links.extend(prog.missing_links);

            let matched_run_ids: Vec<String> = prog.matched_runs.iter().map(|m| m.run_id.clone()).collect();
            let observed_ok = prog.observed.ok;
            let observed_running = prog.observed.running;
            let observed_failed = prog.observed.failed;
            let observed_invalid = prog.observed.invalidated;
            let ahead_of_gate_runs = prog.ahead_of_gate_run_ids.len() as i64;

            run_targets.push(RunTargetView {
                target_id: input.target_id.unwrap(),
                node_id: input.node_id,
                benchmark_id: input.benchmark_id,
                benchmark_rev: input.benchmark_rev,
                model: input.model,
                arm: input.arm,
                theory_id: input.theory_id,
                stage: input.stage,
                instrument: input.instrument,
                task_subset: input.task_subset,
                target_n: input.target_n,
                requires_smoke_gate: input.requires_smoke_gate,
                requires_canary_gate: input.requires_canary_gate,
                observed: prog.observed,
                observed_ok,
                observed_running,
                observed_failed,
                observed_invalid,
                ahead_of_gate_runs,
                ahead_of_gate_run_ids: prog.ahead_of_gate_run_ids,
                matched_run_ids,
                matched_runs: prog.matched_runs,
                gates: prog.gates,
                missing_link: has_missing_link,
                ready_to_complete: prog.ready_to_complete,
            });
        }

        if let Some(ref w) = wave {
            if kind == "scored_wave" {
                *wave_planned_runs.entry(w.clone()).or_insert(0) += total_planned_runs;
            }
        }

        // Populate planned metadata from spec even when run_targets is empty (e.g. 0 runs / prereg / retrospective).
        if planned_benchmarks.is_empty() {
            for key in ["benchmarks", "source_benchmarks"] {
                if let Some(arr) = spec.get(key).and_then(Value::as_array) {
                    for b in arr.iter().filter_map(Value::as_str) {
                        planned_benchmarks.insert(b.to_string());
                    }
                }
            }
        }
        if planned_theories.is_empty() {
            let mapped = spec_arm_theories(&spec);
            for tid in mapped.values() {
                planned_theories.insert(tid.clone());
            }
            if let Some(arr) = spec.get("arms").and_then(Value::as_array) {
                for a in arr.iter().filter_map(Value::as_str) {
                    if !a.eq_ignore_ascii_case("CONTROL") {
                        if let Some(tid) = mapped.get(a) {
                            planned_theories.insert(tid.clone());
                        } else {
                            planned_theories.insert(a.to_string());
                        }
                    }
                }
            }
        }
        let stage = derive_stage(&kind);
        if planned_stages.is_empty() && is_run_bearing_kind(&kind) {
            planned_stages.insert(stage.clone());
        }

        let planned = NodePlanned {
            target_count: run_targets.len(),
            total_planned_runs,
            theories: planned_theories.into_iter().collect(),
            benchmarks: planned_benchmarks.into_iter().collect(),
            stages: planned_stages.into_iter().collect(),
        };

        let depends_on = deps_by_node.get(&nid).cloned().unwrap_or_default();
        let node_is_terminal = is_terminal_status(&status);
        let mut unsatisfied_deps: Vec<String> = Vec::new();
        let mut blocked_reasons: Vec<String> = Vec::new();
        let mut upstream_warnings: Vec<String> = Vec::new();
        for d in &depends_on {
            let dep_st = status_by_id.get(d.as_str()).map(String::as_str);
            let dep_out = outcome_by_id.get(d.as_str()).and_then(|o| o.as_deref());
            if !dep_is_satisfied(dep_st, dep_out) {
                if node_is_terminal {
                    if let Some(warning) = dep_upstream_warning(d, dep_st, dep_out) {
                        upstream_warnings.push(warning);
                    }
                } else {
                    unsatisfied_deps.push(d.clone());
                    if let Some(reason) = dep_block_reason(d, dep_st, dep_out) {
                        blocked_reasons.push(reason);
                    }
                }
            }
        }
        let open_decisions = open_dec_by_node.get(&nid).cloned().unwrap_or_default();
        let prereqs_met = unsatisfied_deps.is_empty();

        let retrospective_calib = is_retrospective_calibration(&kind, &spec);
        let mut retro_found_runs: Vec<String> = Vec::new();
        let retro_verified = if retrospective_calib && run_targets.is_empty() {
            let mut cited = spec_source_run_ids(&spec);
            if let Some(ref ev) = evidence {
                cited.extend(ev.run_ids.clone());
            }
            let (found, missing) = verified_run_ids(db, &cited)?;
            retro_found_runs = found.clone();
            let min_n = spec.get("calibration_n").and_then(Value::as_i64).unwrap_or(1).max(1);
            !found.is_empty() && missing.is_empty() && (found.len() as i64) >= min_n
        } else {
            false
        };

        // Derive control_band, observed_control_score (raw), observed_control_progress (0..=1), and band_ok live from matched CONTROL runs on CALIB steps.
        let (control_band, observed_control_score, observed_control_progress, control_band_unit, band_ok) =
            if kind == "calibration" {
                let band = parse_control_band(&spec);
                let run_ids_for_band = if !run_targets.is_empty() {
                    &calib_control_ok_run_ids
                } else {
                    &retro_found_runs
                };
                let eval = compute_control_band_eval(ledger_db, run_ids_for_band, band)?;
                (Some(band), eval.raw_score, eval.progress, eval.unit, eval.band_ok)
            } else {
                (None, None, None, None, None)
            };
        let calib_band_failed = kind == "calibration" && band_ok == Some(false);

        let all_targets_ok = if is_run_bearing_kind(&kind) && run_targets.is_empty() {
            retro_verified && !calib_band_failed
        } else {
            !gates_blocked && !calib_band_failed && run_targets.iter().all(|t| t.ready_to_complete)
        };
        let active_status = matches!(status.as_str(), "pending" | "in_progress");
        let node_decisions: Vec<&PlanDecisionView> = decisions.iter().filter(|d| d.node_id == nid).collect();
        let approval_state = derive_approval_state(&kind, &node_decisions);
        let ready_to_complete =
            active_status && prereqs_met && open_decisions.is_empty() && all_targets_ok && approval_state != "needs_owner";
        let ready = open_decisions.is_empty()
            && ((status == "pending" && prereqs_met)
                || (status == "in_progress"
                    && prereqs_met
                    && ((!run_targets.is_empty() && all_targets_ok) || (retro_verified && !calib_band_failed))));
        if ready {
            ready_ids.push(nid.clone());
        }
        *counts.entry(status.clone()).or_insert(0) += 1;

        let mut ok_runs = 0i64;
        let mut running_runs = 0i64;
        let mut failed_runs = 0i64;
        let mut invalid_runs = 0i64;
        for st in node_seen_runs.values() {
            match st.as_str() {
                "ok" => ok_runs += 1,
                "running" => running_runs += 1,
                "failed" | "timeout" => failed_runs += 1,
                "invalid" => invalid_runs += 1,
                _ => {}
            }
        }
        let ahead_of_gate_run_ids: Vec<String> = node_ahead_of_gate_set.into_iter().collect();
        let ahead_of_gate_runs = ahead_of_gate_run_ids.len() as i64;
        let imported_run_count = node_imported_run_set.len() as i64;
        let data_origin = if imported_run_count > 0 {
            if ok_runs > imported_run_count {
                Some("mixed".into())
            } else {
                Some("imported".into())
            }
        } else {
            None
        };

        let any_dep_blocked = !node_is_terminal && !blocked_reasons.is_empty();

        let evidence_state = if status == "done" && matches!(outcome.as_deref(), Some("imported" | "passed")) {
            "satisfied"
        } else if !run_targets.is_empty() {
            if gates_blocked && ahead_of_gate_runs > 0 {
                "blocked"
            } else if calib_band_failed {
                "failed"
            } else if all_targets_ok {
                "satisfied"
            } else if node_gates_failed > 0 {
                "failed"
            } else if ok_runs > 0 || running_runs > 0 {
                "partial"
            } else if failed_runs > node_remediated {
                "failed"
            } else if !open_decisions.is_empty() || status == "blocked" || any_dep_blocked {
                "blocked"
            } else {
                "not_started"
            }
        } else if is_run_bearing_kind(&kind) {
            if status == "failed" || outcome.as_deref() == Some("failed") || calib_band_failed {
                "failed"
            } else if retro_verified {
                "satisfied"
            } else if retrospective_calib && !spec_source_run_ids(&spec).is_empty() {
                let (found, _) = verified_run_ids(db, &spec_source_run_ids(&spec))?;
                if !found.is_empty() { "partial" } else { "not_started" }
            } else if !open_decisions.is_empty() || status == "blocked" || any_dep_blocked {
                "blocked"
            } else {
                "not_started"
            }
        } else {
            if status == "failed" || outcome.as_deref() == Some("failed") {
                "failed"
            } else if status == "done" {
                "satisfied"
            } else if !open_decisions.is_empty() || status == "blocked" || any_dep_blocked {
                "blocked"
            } else if status == "in_progress" || evidence.is_some() {
                "partial"
            } else {
                "not_started"
            }
        }
        .to_string();

        // Surface warnings for subjects_tbd / unconfigured run-bearing steps / blocked deps / band / ahead-of-gate.
        if spec.get("subjects_tbd").and_then(Value::as_bool) == Some(true) && (linked_benches.is_empty() || baseline_cfg.is_none()) {
            plan_warnings.push(format!(
                "Node {nid} still has spec.subjects_tbd=true with no linked benchmarks or baseline_model"
            ));
        }
        if is_run_bearing_kind(&kind) && run_targets.is_empty() && !retro_verified && status != "skipped" && status != "cancelled" && outcome.as_deref() != Some("imported") {
            plan_warnings.push(format!(
                "Run-bearing node {nid} ({kind}) has 0 run_targets and no verified source runs"
            ));
        }
        if any_dep_blocked && !node_is_terminal {
            plan_warnings.push(format!("Node {nid} is blocked: {}", blocked_reasons.join("; ")));
        }
        if !upstream_warnings.is_empty() {
            plan_warnings.push(format!(
                "Node {nid} completed with upstream warning: {}",
                upstream_warnings.join("; ")
            ));
        }
        if calib_band_failed {
            if let (Some(prog), Some(band)) = (observed_control_progress, control_band) {
                plan_warnings.push(format_control_band_mismatch(
                    "Calibration node",
                    &nid,
                    prog,
                    control_band_unit.as_deref(),
                    observed_control_score,
                    band,
                ));
            }
        }
        if ahead_of_gate_runs > 0 {
            plan_warnings.push(format!(
                "Node {nid} has {ahead_of_gate_runs} ahead-of-gate run(s) not credited while prerequisite gate(s) are unsatisfied ({}): {}",
                unsatisfied_gate_deps.join(", "),
                ahead_of_gate_run_ids.join(", ")
            ));
        }

        plan_missing_links.extend(node_missing_links.clone());

        let (freshness, age_hours) = compute_freshness_for_status(
            &status,
            last_activity_at.as_deref(),
            node_latest_run_at.as_deref(),
        );

        let observed = NodeObserved {
            ok_runs,
            running_runs,
            failed_runs,
            invalid_runs,
            remediated_runs: node_remediated,
            gates_passed: node_gates_passed,
            gates_failed: node_gates_failed,
            gates_missing: node_gates_missing,
            unsatisfied_deps,
            blocked_reasons,
            upstream_warnings,
            control_band,
            observed_control_score,
            observed_control_progress,
            control_band_unit,
            band_ok,
            ahead_of_gate_runs,
            ahead_of_gate_run_ids,
            imported_run_count,
            data_origin,
            missing_links: node_missing_links,
            latest_run_at: node_latest_run_at,
        };

        let declared_status = status.clone();
        nodes.push(PlanNodeView {
            node_id: nid,
            question_id: qid.to_string(),
            wave,
            kind,
            stage,
            title,
            instructions,
            status,
            declared_status,
            evidence_state,
            approval_state,
            spec,
            planned,
            observed,
            outcome,
            evidence,
            outcome_note,
            completed_by,
            completed_at,
            contributor,
            last_activity_at,
            freshness,
            age_hours,
            hours_since_activity: age_hours.map(|h| (h * 10.0).round() / 10.0),
            depends_on,
            run_targets,
            open_decisions,
            ready_to_complete,
            ready,
        });
    }

    // Reconcile registered theories on the question against runs and plan targets (including arm_theories bindings).
    let mut untested_theories = Vec::new();
    for tid in &registered_theories {
        let name: String = db
            .query_optional("SELECT name FROM theories WHERE theory_id = ?", args![tid.clone()])?
            .and_then(|r| r.get::<String>("name").ok())
            .unwrap_or_else(|| tid.clone());
        let mut matched_run_ids: HashSet<String> = HashSet::new();
        let direct_rows = db.query(
            "SELECT run_id FROM runs WHERE theory_id = ? OR arm = ?",
            args![tid.clone(), tid.clone()],
        )?;
        for r in direct_rows {
            if let Ok(rid) = r.get::<String>("run_id") {
                matched_run_ids.insert(rid);
            }
        }
        if let Some(mapped_arms) = arms_for_theory.get(tid) {
            for arm in mapped_arms {
                let arm_rows = db.query(
                    "SELECT run_id, benchmark_id, tags_json FROM runs WHERE arm = ?",
                    args![arm.clone()],
                )?;
                for r in arm_rows {
                    let Ok(rid) = r.get::<String>("run_id") else { continue };
                    let b_id = r.get::<String>("benchmark_id").unwrap_or_default();
                    let tags_raw = r.get::<Option<String>>("tags_json").ok().flatten();
                    let tags: Value = tags_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_else(|| json!({}));
                    let q_match = tags
                        .get("question")
                        .and_then(Value::as_str)
                        .map(|q| q.trim().eq_ignore_ascii_case(qid));
                    let belongs = match q_match {
                        Some(true) => true,
                        Some(false) => false,
                        None => linked_bench_set.contains(b_id.as_str()),
                    };
                    if belongs {
                        matched_run_ids.insert(rid);
                    }
                }
            }
        }
        let run_count = matched_run_ids.len() as i64;
        let has_plan_target = planned_theory_set.contains(tid);
        if run_count == 0 || !has_plan_target {
            untested_theories.push(UntestedTheory {
                theory_id: tid.clone(),
                name,
                run_count,
                has_plan_target,
            });
        }
    }
    if !untested_theories.is_empty() {
        let sample: Vec<&str> = untested_theories.iter().map(|t| t.theory_id.as_str()).collect();
        plan_warnings.push(format!(
            "{} registered theory/theories on {qid} have 0 runs or no plan target: {}",
            untested_theories.len(),
            sample.join(", ")
        ));
    }
    if !plan_missing_links.is_empty() {
        plan_warnings.push(format!(
            "{} unlinked run/benchmark reference(s) detected on {qid}; see missing_links",
            plan_missing_links.len()
        ));
    }

    // Warn on (1) non-CONTROL runs with missing/empty theory_id and (2) ungated scored (benchmark_id, wave) cells.
    {
        let mut unattributed_count: usize = 0;
        let mut unattributed_arms: BTreeSet<String> = BTreeSet::new();
        let mut ungated_cells: BTreeSet<(String, String)> = BTreeSet::new();

        let q_run_rows = db.query(
            "SELECT benchmark_id, arm, theory_id, wave, status, tags_json FROM runs WHERE status != 'invalid'",
            args![],
        )?;
        for r in q_run_rows {
            let tags_raw = r.get::<Option<String>>("tags_json").ok().flatten();
            let tags: Value = tags_raw
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            let belongs_to_q = tags
                .get("question")
                .and_then(Value::as_str)
                .is_some_and(|q| q.trim().eq_ignore_ascii_case(qid));
            if !belongs_to_q {
                continue;
            }
            let wave_opt = r
                .get::<Option<String>>("wave")
                .ok()
                .flatten()
                .map(|w| w.trim().to_string())
                .filter(|w| !w.is_empty());
            if let Some(wf) = wave_filter {
                if wave_opt.as_deref() != Some(wf) {
                    continue;
                }
            }
            let arm = r.get::<String>("arm").unwrap_or_default();
            let arm_trimmed = arm.trim();
            let is_control = arm_trimmed.eq_ignore_ascii_case("CONTROL");
            let theory_id = r
                .get::<Option<String>>("theory_id")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty());
            if !is_control && theory_id.is_none() {
                unattributed_count += 1;
                unattributed_arms.insert(arm_trimmed.to_string());
            }

            let status = r.get::<String>("status").unwrap_or_default();
            if status == "ok" {
                let stage = tags
                    .get("stage")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                let is_non_scored = matches!(
                    stage.as_deref(),
                    Some("smoke" | "pilot" | "screener" | "calibration")
                );
                let is_calibration_ctrl = is_control && wave_opt.is_none();
                if !is_non_scored && !is_calibration_ctrl {
                    let bm = r.get::<String>("benchmark_id").unwrap_or_default();
                    let has_smoke_gate = all_gates.iter().any(|g| {
                        g.passed
                            && g.kind.eq_ignore_ascii_case("smoke")
                            && g.benchmark_id == bm
                            && match wave_opt.as_deref() {
                                Some(w) => g.wave.as_deref() == Some(w) || g.wave.is_none(),
                                None => true,
                            }
                    });
                    if !has_smoke_gate {
                        ungated_cells.insert((bm, wave_opt.unwrap_or_else(|| "<none>".to_string())));
                    }
                }
            }
        }

        if unattributed_count > 0 {
            let arms_list: Vec<String> = unattributed_arms.into_iter().collect();
            plan_warnings.push(format!(
                "{unattributed_count} non-CONTROL run(s) on {qid} have no theory_id (arms: {}) and will not appear in question leaderboards or theory verdicts; attribute them with set_run_theory or PATCH /api/v1/runs/{{run_id}}.",
                arms_list.join(", ")
            ));
        }
        if !ungated_cells.is_empty() {
            let cell_list: Vec<String> = ungated_cells
                .iter()
                .map(|(bm, w)| format!("({bm}, wave={w})"))
                .collect();
            plan_warnings.push(format!(
                "{} ungated scored cell(s) on {qid} have no passing smoke gate and are reported ungated by the rule advice and left out of theory verdicts: {}; once a real smoke run has passed, record it with record_gate (kind='smoke', passed=true, citing those runs) for each affected (benchmark_id, wave).",
                ungated_cells.len(),
                cell_list.join(", ")
            ));
        }
    }

    // Build wave-level deduplicated summary.
    let mut by_wave = serde_json::Map::new();
    for (w, runs_map) in &wave_run_status {
        let mut w_ok = 0i64;
        let mut w_running = 0i64;
        let mut w_failed = 0i64;
        let mut w_invalid = 0i64;
        for st in runs_map.values() {
            match st.as_str() {
                "ok" => w_ok += 1,
                "running" => w_running += 1,
                "failed" | "timeout" => w_failed += 1,
                "invalid" => w_invalid += 1,
                _ => {}
            }
        }
        by_wave.insert(
            w.clone(),
            json!({
                "ok_runs": w_ok,
                "running_runs": w_running,
                "failed_runs": w_failed,
                "invalid_runs": w_invalid,
                "unique_runs": runs_map.len(),
                "planned_runs": wave_planned_runs.get(w).copied().unwrap_or(0),
            }),
        );
    }

    let open_decision_count = decisions.iter().filter(|d| d.status == "open").count();
    let summary = json!({
        "total_nodes": nodes.len(),
        "by_status": counts,
        "ready_nodes": ready_ids,
        "open_decisions": open_decision_count,
        "by_wave": by_wave,
        "untested_theories_count": untested_theories.len(),
        "missing_links_count": plan_missing_links.len(),
        "warnings_count": plan_warnings.len(),
    });

    let mut benchmark_versions = BTreeMap::new();
    let of_steps = nodes.iter().filter_map(|n| n.spec["benchmark_id"].as_str());
    for id in nodes.iter().flat_map(|n| &n.run_targets).map(|t| t.benchmark_id.as_str()).chain(of_steps) {
        if !benchmark_versions.contains_key(id)
            && let Some(b) = ledger_db.get_benchmark(id)?
        {
            benchmark_versions.insert(id.to_string(), b.current_version);
        }
    }

    Ok(PlanView {
        question_id: plan_row.get("question_id")?,
        playbook: plan_row.get("playbook")?,
        status: plan_row.get("status")?,
        revision: plan_row.get("revision")?,
        created_by: plan_row.get("created_by")?,
        created_at: plan_row.get("created_at")?,
        updated_at: plan_row.get("updated_at")?,
        nodes,
        edges,
        decisions,
        untested_theories,
        missing_links: plan_missing_links,
        warnings: plan_warnings,
        summary,
        runner_repo: plan_row.get("runner_repo")?,
        benchmark_versions,
    })
}

pub fn next_steps(ledger_db: &LedgerDb, qid: &str) -> LedgerResult<Value> {
    let plan = read_plan(ledger_db, qid, None)?;
    let ready: Vec<&PlanNodeView> = plan.nodes.iter().filter(|n| n.ready).collect();
    let in_progress: Vec<&PlanNodeView> = plan.nodes.iter().filter(|n| n.status == "in_progress").collect();
    let open_decisions: Vec<&PlanDecisionView> = plan.decisions.iter().filter(|d| d.status == "open").collect();
    Ok(json!({
        "question_id": plan.question_id,
        "revision": plan.revision,
        "ready": ready,
        "in_progress": in_progress,
        "open_decisions": open_decisions,
        "untested_theories": plan.untested_theories,
        "missing_links": plan.missing_links,
        "warnings": plan.warnings,
        "summary": plan.summary,
    }))
}

pub fn update_step(
    ledger_db: &LedgerDb,
    qid: &str,
    node_id: &str,
    req: &UpdateStepReq,
    actor: Option<&str>,
) -> LedgerResult<Written<PlanView>> {
    let db = ledger_db.raw_db();
    require_plan(db, qid)?;
    let row = db
        .query_optional(
            "SELECT status, title, instructions, spec_json, outcome_note, contributor FROM plan_nodes WHERE question_id = ? AND node_id = ?",
            args![qid.to_string(), node_id.to_string()],
        )?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown node_id: {node_id}")))?;

    let owner = step_owner(db, qid, node_id)?;
    if let (Some(who), Some(step_owner)) = (actor, owner.as_deref()) {
        if step_owner != who {
            return Ok(Err(refused(
                "not_step_owner",
                format!("{node_id} belongs to {step_owner}; only its contributor may modify or cancel it"),
                json!({"node_id": node_id, "contributor": step_owner, "caller": who}),
            )));
        }
    }

    let new_status = match req.status.as_deref() {
        Some(s) => {
            if !VALID_NODE_STATUSES.contains(&s) {
                return Err(LedgerError::BadRequest(format!("invalid status '{s}'")));
            }
            if s == "done" {
                return Err(LedgerError::BadRequest("use complete_experiment_step to mark a node done".into()));
            }
            s.to_string()
        }
        None => row.get("status")?,
    };
    let new_title: String = req.title.clone().unwrap_or(row.get("title")?);
    let new_instr: Option<String> = if req.instructions.is_some() { req.instructions.clone() } else { row.get("instructions")? };
    let new_spec: String = match &req.spec {
        Some(v) => {
            validate_node_spec(v)?;
            let existing_raw: String = row.get("spec_json")?;
            let merged = match (serde_json::from_str::<Value>(&existing_raw).ok(), v) {
                (Some(Value::Object(mut base)), Value::Object(patch)) => {
                    for (k, val) in patch {
                        base.insert(k.clone(), val.clone());
                    }
                    Value::Object(base)
                }
                _ => v.clone(),
            };
            validate_node_spec(&merged)?;
            serde_json::to_string(&merged).unwrap_or_else(|_| "{}".into())
        }
        None => row.get("spec_json")?,
    };
    let new_note: Option<String> = if req.outcome_note.is_some() { req.outcome_note.clone() } else { row.get("outcome_note")? };
    target_ids(stored_target_ids(db, qid)?, &req.add_run_targets)?;
    let now = now_iso();
    db.execute(
        "UPDATE plan_nodes SET status = ?, title = ?, instructions = ?, spec_json = ?, outcome_note = ?, updated_at = ?, last_activity_at = ?
         WHERE question_id = ? AND node_id = ?",
        args![new_status, new_title, new_instr, new_spec, new_note, now.clone(), now.clone(), qid.to_string(), node_id.to_string()],
    )?;
    if !req.add_run_targets.is_empty() {
        let mut normalized = req.add_run_targets.clone();
        for t in &mut normalized {
            t.node_id = node_id.to_string();
        }
        insert_nodes_edges_targets(db, qid, &[], &[], &normalized, &now, actor)?;
    }
    db.execute("UPDATE experiment_plans SET revision = revision + 1, updated_at = ? WHERE question_id = ?", args![now, qid.to_string()])?;
    read_plan(ledger_db, qid, None).map(Ok)
}

pub fn require_plan(db: &Db, qid: &str) -> LedgerResult<()> {
    db.query_optional("SELECT question_id FROM experiment_plans WHERE question_id = ?", args![qid.to_string()])?
        .map(|_| ())
        .ok_or_else(|| LedgerError::NotFound(format!("no experiment plan for {qid}")))
}

/// Who may work a step: its contributor, or whoever made the plan when it has none.
fn step_owner(db: &Db, qid: &str, node_id: &str) -> LedgerResult<Option<String>> {
    let row = db.query_optional(
        "SELECT n.contributor, p.created_by FROM plan_nodes n JOIN experiment_plans p ON p.question_id = n.question_id
         WHERE n.question_id = ? AND n.node_id = ?",
        args![qid.to_string(), node_id.to_string()],
    )?;
    let Some(row) = row else { return Ok(None) };
    let contributor: Option<String> = row.get("contributor")?;
    Ok(contributor.filter(|c| !c.trim().is_empty()).or(row.get("created_by")?))
}

/// Whether `who` works this step. Faults when the question has no plan or the plan no such step.
pub fn is_step_owner(ledger_db: &LedgerDb, qid: &str, node_id: &str, who: Option<&str>) -> LedgerResult<bool> {
    let db = ledger_db.raw_db();
    require_plan(db, qid)?;
    db.query_optional("SELECT node_id FROM plan_nodes WHERE question_id = ? AND node_id = ?", args![qid.to_string(), node_id.to_string()])?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown plan node {node_id} on {qid}")))?;
    Ok(who.is_some() && step_owner(db, qid, node_id)?.as_deref() == who)
}

fn spec_allows_unattributed_ablations(spec: &Value) -> bool {
    spec.get("allow_unattributed_ablations").and_then(Value::as_bool) == Some(true)
}

fn spec_unattributed_arms(spec: &Value) -> Vec<String> {
    spec.get("unattributed_arms")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// A run stage the question page never scores. Smoke is not one of them: the page counts a clean smoke run unless the
/// theory's scope sets smoke_counts=false (applied below). A plan's scored target does not count one, unless the step
/// asks for it (credit_smoke_to_scored=true, already applied to the target's matched runs).
fn is_non_scored_run_stage(stage: &str) -> bool {
    matches!(stage.trim().to_ascii_lowercase().as_str(), "pilot" | "screener" | "calibration")
}

fn is_non_scored_stage(stage: &str) -> bool {
    matches!(
        stage.trim().to_ascii_lowercase().as_str(),
        "smoke" | "pilot" | "screener" | "calibration"
    )
}

/// (matched run ids, how many the validity rules cover, the gate kinds the uncovered ones lack).
type DeliveryCell = (Vec<String>, usize, BTreeSet<&'static str>);

/// What one (wave, benchmark) of a closing wave delivered to the question page, from the runs its scored targets
/// matched. Keyed per wave so that one wave's healthy runs never cover another wave's gaps.
#[derive(Default)]
struct BenchWaveDelivery {
    wave_label: Option<String>,
    matched: usize,
    unattributed: BTreeSet<String>,
    unattributed_arms: BTreeSet<String>,
    unlinked_theories: BTreeSet<String>,
    off_revision: BTreeSet<String>,
    /// (theory, model family, instrument, task subset) -> (matched run ids, how many the ledger's validity rules cover).
    /// Keyed by (theory, model family, instrument, subset, the run's own wave): a prior-data import from another wave
    /// is judged on its own wave's cell and can never cover this wave's fresh runs.
    cells: BTreeMap<(String, String, String, String, String), DeliveryCell>,
}

fn run_id_list(ids: impl IntoIterator<Item = String>) -> String {
    let all: Vec<String> = ids.into_iter().collect();
    let shown: Vec<&str> = all.iter().take(5).map(String::as_str).collect();
    if all.len() > shown.len() {
        format!("{} (+{} more)", shown.join(", "), all.len() - shown.len())
    } else {
        shown.join(", ")
    }
}

/// Bounded, read-only, wave-scoped delivery verification for `verdict` (`WRITEUP`) steps closing
/// with `outcome == "passed"`. Verifies that this wave's scored treatment runs actually reach the
/// Theorycraft question page, using the page's own rules: the run must be one the target names (benchmark,
/// model, arm, wave, instrument, task subset, the benchmark's current revision, this question), carry a
/// theory the question links, sit on a benchmark the question links, and, when the ledger enforces
/// validity, be covered by a valid passing gate or the legacy exemption (`ValidityRules::covers`).
/// Each (wave, benchmark) is judged on its own, so an unlabelled WRITEUP over several waves never lets
/// one wave's healthy runs cover another's. A saturated benchmark is skipped before anything else.
fn verify_verdict_wave_delivery(
    ledger_db: &LedgerDb,
    qid: &str,
    plan: &PlanView,
    node: &PlanNodeView,
    enforce_validity: bool,
    unmet: &mut Vec<String>,
) -> LedgerResult<()> {
    let verdict_wave = node.wave.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let wave_scored_nodes: Vec<&PlanNodeView> = if let Some(w) = verdict_wave {
        plan.nodes
            .iter()
            .filter(|n| n.kind == "scored_wave" && n.wave.as_deref().map(str::trim) == Some(w))
            .collect()
    } else {
        let by_id: HashMap<&str, &PlanNodeView> = plan.nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut queue: VecDeque<&str> = node.depends_on.iter().map(String::as_str).collect();
        let mut found = Vec::new();
        while let Some(id) = queue.pop_front() {
            if !visited.insert(id) {
                continue;
            }
            if let Some(anc) = by_id.get(id) {
                if anc.kind == "scored_wave" {
                    found.push(*anc);
                }
                for dep in &anc.depends_on {
                    if !visited.contains(dep.as_str()) {
                        queue.push_back(dep.as_str());
                    }
                }
            }
        }
        found
    };

    let verdict_allows_all = spec_allows_unattributed_ablations(&node.spec);
    let verdict_unattr_arms = spec_unattributed_arms(&node.spec);

    let mut active_targets: Vec<(Option<&str>, &RunTargetView)> = Vec::new();
    for sw in &wave_scored_nodes {
        if verdict_allows_all || spec_allows_unattributed_ablations(&sw.spec) {
            continue;
        }
        let sw_unattr_arms = spec_unattributed_arms(&sw.spec);
        let sw_wave = sw.wave.as_deref().map(str::trim).filter(|s| !s.is_empty());
        for t in &sw.run_targets {
            let arm = t.arm.trim();
            if arm.eq_ignore_ascii_case("CONTROL") || is_non_scored_stage(&t.stage) {
                continue;
            }
            if verdict_unattr_arms.iter().any(|a| a.eq_ignore_ascii_case(arm))
                || sw_unattr_arms.iter().any(|a| a.eq_ignore_ascii_case(arm))
            {
                continue;
            }
            active_targets.push((sw_wave, t));
        }
    }

    // Control-only waves, calibration-only waves, and explicitly exempted ablations pass cleanly.
    if active_targets.is_empty() {
        return Ok(());
    }

    let linked_theories: HashSet<String> = ledger_db.theories_of_question(qid)?.into_iter().collect();
    let linked_benchmarks: HashSet<String> = ledger_db.list_question_benchmarks(qid)?.into_iter().collect();

    let wave_label_of = |w: Option<&str>| -> String {
        w.map(String::from)
            .or_else(|| verdict_wave.map(String::from))
            .unwrap_or_else(|| "<unscoped>".to_string())
    };

    let mut saturated: HashMap<String, Option<crate::models::BenchmarkRecord>> = HashMap::new();
    let mut rules_by_theory: HashMap<String, Option<crate::service::ValidityRules>> = HashMap::new();
    let mut by_cell: BTreeMap<(String, String), BenchWaveDelivery> = BTreeMap::new();

    for (sw_wave, t) in &active_targets {
        let bench = match saturated.entry(t.benchmark_id.clone()) {
            std::collections::hash_map::Entry::Occupied(e) => e.get().clone(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(ledger_db.get_benchmark(&t.benchmark_id)?).clone(),
        };
        // A saturated benchmark never reaches the page by design: no delivery is expected of it.
        if bench.as_ref().is_some_and(|b| b.status.eq_ignore_ascii_case("saturated")) {
            continue;
        }
        let current_rev = bench.as_ref().map(|b| b.current_version.clone());
        let label = wave_label_of(*sw_wave);
        let entry = by_cell.entry((label.clone(), t.benchmark_id.clone())).or_default();
        entry.wave_label = Some(label);

        // The target's own observations decide eligibility: compute_target_progress already applied the wave,
        // model, arm, benchmark revision, instrument, task subset, question tag (an untagged run only when the step
        // cites it as a source) and stage rules, including credit_smoke_to_scored. Reuse them, not a second copy.
        for m in t.matched_runs.iter().filter(|m| m.status == "ok") {
            let run_id = m.run_id.clone();
            let Some(run) = ledger_db.get_run(&run_id)? else { continue };
            if run.tags.get("stage").and_then(Value::as_str).is_some_and(is_non_scored_run_stage) {
                continue;
            }
            if entry.cells.values().any(|(ids, _, _)| ids.contains(&run_id))
                || entry.unattributed.contains(&run_id)
                || entry.off_revision.contains(&run_id)
            {
                continue;
            }
            entry.matched += 1;

            // The page reads each benchmark at its current revision only.
            if current_rev.as_deref().is_some_and(|c| c != run.benchmark_rev) {
                entry.off_revision.insert(run_id);
                continue;
            }
            let Some(tid) = run.theory_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from) else {
                entry.unattributed.insert(run_id);
                entry.unattributed_arms.insert(t.arm.trim().to_string());
                continue;
            };
            if !linked_theories.contains(&tid) {
                entry.unlinked_theories.insert(tid);
                continue;
            }
            if run.tags.get("stage").and_then(Value::as_str) == Some("smoke")
                && ledger_db.get_theory_scope(&tid)?.and_then(|s| s.smoke_counts) == Some(false)
            {
                entry.matched -= 1;
                continue;
            }
            let mut missing_kinds: Vec<&'static str> = Vec::new();
            let covered = if enforce_validity {
                if !rules_by_theory.contains_key(&tid) {
                    let rules = match ledger_db.get_theory(&tid)? {
                        Some(th) => {
                            let smoke_counts = ledger_db.get_theory_scope(&tid)?.and_then(|s| s.smoke_counts).unwrap_or(true);
                            Some(crate::service::ValidityRules::load(ledger_db, &th, None, smoke_counts)?)
                        }
                        None => None,
                    };
                    rules_by_theory.insert(tid.clone(), rules);
                }
                match rules_by_theory.get(&tid).and_then(Option::as_ref) {
                    Some(rules) => {
                        missing_kinds = rules.missing(&run).0;
                        missing_kinds.is_empty()
                    }
                    None => true,
                }
            } else {
                true
            };
            let group = crate::service::CellGroup::for_run(&run, true);
            let cell = entry
                .cells
                .entry((tid, group.family, group.instrument, group.task_subset, run.wave.clone().unwrap_or_else(|| "<unwaved>".to_string())))
                .or_default();
            cell.0.push(run_id);
            if covered {
                cell.1 += 1;
            } else {
                cell.2.extend(missing_kinds);
            }
        }
    }

    for ((_, bm), d) in &by_cell {
        let w = d.wave_label.as_deref().unwrap_or("<unscoped>");
        let nid = &node.node_id;
        let mut reported = false;
        if !linked_benchmarks.contains(bm) && d.matched > 0 {
            unmet.push(format!(
                "verdict step {nid} (wave {w}) cannot pass: benchmark {bm} is not linked to {qid}, so its {} scored treatment run(s) in wave {w} never reach the {qid} question page; link it via update_research_question before closing",
                d.matched,
            ));
            reported = true;
        }
        if !d.unattributed.is_empty() {
            unmet.push(format!(
                "verdict step {nid} (wave {w}) cannot pass: {} scored treatment run(s) on {bm} have no theory_id (arms: {}; runs: {}) and will not reach the {qid} question page; attribute them with set_run_theory or PATCH /api/v1/runs/{{run_id}}",
                d.unattributed.len(),
                d.unattributed_arms.iter().cloned().collect::<Vec<_>>().join(", "),
                run_id_list(d.unattributed.iter().cloned()),
            ));
            reported = true;
        }
        if !d.unlinked_theories.is_empty() {
            unmet.push(format!(
                "verdict step {nid} (wave {w}) cannot pass: benchmark {bm} has attributed treatment run(s) in wave {w} whose theory_id(s) ({}) are not linked to {qid} in question_theories; link them via update_research_question before closing",
                d.unlinked_theories.iter().cloned().collect::<Vec<_>>().join(", "),
            ));
            reported = true;
        }
        if !d.off_revision.is_empty() {
            unmet.push(format!(
                "verdict step {nid} (wave {w}) cannot pass: {} scored treatment run(s) on {bm} (runs: {}) are not on the benchmark's current revision, which is the only one the {qid} question page reads",
                d.off_revision.len(),
                run_id_list(d.off_revision.iter().cloned()),
            ));
            reported = true;
        }
        for ((tid, family, instrument, subset, cw), (ids, covered, missing)) in &d.cells {
            if *covered == 0 {
                // Name what is actually missing (ValidityRules::missing): smoke, canary for a tool-mediated theory, or both.
                let kinds: Vec<&str> = if missing.is_empty() { vec!["smoke"] } else { missing.iter().copied().collect() };
                let advice = kinds.iter().map(|k| format!("record_gate (kind=\"{k}\", passed=true)")).collect::<Vec<_>>().join(" and ");
                unmet.push(format!(
                    "verdict step {nid} (wave {w}) cannot pass: benchmark {bm} has {} attributed treatment run(s) of {tid} in wave {cw} (cell {family}/{instrument}/{subset}; runs: {}) but no passing {} gate covering them ({bm}, wave={cw}); the rule advice reports such a cell as ungated and leaves it out of the theory's verdict, so the question page would not credit this wave. If a real {} run did pass for these runs, {advice} citing them; never record a gate that did not pass",
                    ids.len(),
                    run_id_list(ids.iter().cloned()),
                    kinds.join(" and "),
                    kinds.join("/"),
                ));
                reported = true;
            }
        }
        if !reported && d.matched == 0 {
            unmet.push(format!(
                "verdict step {nid} (wave {w}) cannot pass: benchmark {bm} has 0 attributed scored treatment runs in wave {w} reaching the {qid} question page",
            ));
        }
    }

    Ok(())
}

/// `complete_step_with_auth` for a signed-in caller, without the plan.
#[cfg(test)]
fn complete_step(
    ledger_db: &LedgerDb,
    qid: &str,
    node_id: &str,
    req: &CompleteStepReq,
    actor: Option<&str>,
) -> LedgerResult<Value> {
    let (answer, _) = complete_step_with_auth(ledger_db, qid, node_id, req, actor, false, true)?;
    Ok(answer)
}

/// Closes a step. The first answer says what was closed, or what is still missing; the plan is the plan after it.
pub fn complete_step_with_auth(
    ledger_db: &LedgerDb,
    qid: &str,
    node_id: &str,
    req: &CompleteStepReq,
    actor: Option<&str>,
    via_runner: bool,
    enforce_validity: bool,
) -> LedgerResult<(Value, Option<PlanView>)> {
    if req.outcome_note.trim().is_empty() {
        return Err(LedgerError::BadRequest("outcome_note must be non-empty".into()));
    }
    let outcome = req.outcome.trim().to_ascii_lowercase();
    if !VALID_OUTCOMES.contains(&outcome.as_str()) {
        return Err(LedgerError::BadRequest(format!(
            "outcome must be one of: {}",
            VALID_OUTCOMES.join(", ")
        )));
    }

    let db = ledger_db.raw_db();
    // Verify all structured evidence references before accepting completion.
    if let Some(ref ev) = req.evidence {
        if !ev.run_ids.is_empty() {
            let (_, missing) = verified_run_ids(db, &ev.run_ids)?;
            if !missing.is_empty() {
                return Err(LedgerError::BadRequest(format!(
                    "evidence.run_ids cites unknown run_id(s): {}",
                    missing.join(", ")
                )));
            }
        }
        if !ev.gate_ids.is_empty() {
            let (_, missing) = verified_gate_ids(db, &ev.gate_ids)?;
            if !missing.is_empty() {
                return Err(LedgerError::BadRequest(format!(
                    "evidence.gate_ids cites unknown gate_id(s): {}",
                    missing.join(", ")
                )));
            }
        }
        if !ev.theory_log_ids.is_empty() {
            let (_, missing) = verified_theory_log_ids(db, &ev.theory_log_ids)?;
            if !missing.is_empty() {
                return Err(LedgerError::BadRequest(format!(
                    "evidence.theory_log_ids cites unknown theory_log_id(s): {}",
                    missing.join(", ")
                )));
            }
        }
        if let Some(ref cr) = ev.code_ref {
            if cr.repo.trim().is_empty() || cr.commit.trim().is_empty() {
                return Err(LedgerError::BadRequest(
                    "evidence.code_ref requires non-empty repo and commit".into(),
                ));
            }
        }
        for (idx, u) in ev.benchmark_updates.iter().enumerate() {
            if u.benchmark_id.trim().is_empty() {
                return Err(LedgerError::BadRequest(format!(
                    "evidence.benchmark_updates[{idx}].benchmark_id must be non-empty"
                )));
            }
            match u.operation.trim() {
                "create_benchmark_version" => {
                    if u.version.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        return Err(LedgerError::BadRequest(format!(
                            "evidence.benchmark_updates[{idx}] (create_benchmark_version) requires non-empty version"
                        )));
                    }
                }
                "set_delta_min" => {
                    if let Some(d) = u.delta_min
                        && (!d.is_finite() || d < 0.0)
                    {
                        return Err(LedgerError::BadRequest(format!(
                            "evidence.benchmark_updates[{idx}] (set_delta_min) delta_min must be a finite number >= 0"
                        )));
                    }
                    if let Some(ref m) = u.delta_min_mode {
                        let norm = m.trim().to_ascii_lowercase();
                        if norm != "absolute" && norm != "relative" {
                            return Err(LedgerError::BadRequest(format!(
                                "evidence.benchmark_updates[{idx}] (set_delta_min) delta_min_mode must be 'absolute' or 'relative'"
                            )));
                        }
                    }
                }
                "set_inference_engine" => {
                    if u.inference_engine.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        return Err(LedgerError::BadRequest(format!(
                            "evidence.benchmark_updates[{idx}] (set_inference_engine) requires non-empty inference_engine"
                        )));
                    }
                }
                other => {
                    return Err(LedgerError::BadRequest(format!(
                        "evidence.benchmark_updates[{idx}].operation must be one of create_benchmark_version, set_delta_min, set_inference_engine (got '{other}')"
                    )));
                }
            }
        }
    }

    let plan = read_plan(ledger_db, qid, None)?;
    let node = plan
        .nodes
        .iter()
        .find(|n| n.node_id == node_id)
        .ok_or_else(|| LedgerError::NotFound(format!("unknown plan node {node_id} on {qid}")))?;

    // Strict guardrails for outcome="imported" (cannot be bypassed with force=true).
    if outcome == "imported" {
        if !is_pre_batch_gate_kind(&node.kind) {
            return Err(LedgerError::Unprocessable(format!(
                "outcome \"imported\" is only allowed on pre-batch gate steps (prereg, prep, smoke, pilot_gate, gate), not {} ({})",
                node.node_id, node.kind
            )));
        }
        let Some(ref ev) = req.evidence else {
            return Err(LedgerError::Unprocessable(
                "outcome \"imported\" requires structured evidence with source_run_ids, approval_ref, and reason (or note)".into(),
            ));
        };
        let raw_source_ids: Vec<String> = ev
            .source_run_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if raw_source_ids.is_empty() {
            return Err(LedgerError::Unprocessable(
                "outcome \"imported\" requires non-empty evidence.source_run_ids citing existing runs on linked benchmarks".into(),
            ));
        }
        let (found_runs, missing_runs) = verified_run_ids(db, &raw_source_ids)?;
        if !missing_runs.is_empty() {
            return Err(LedgerError::Unprocessable(format!(
                "evidence.source_run_ids cites unknown run_id(s): {}",
                missing_runs.join(", ")
            )));
        }
        let linked_benches: HashSet<String> = ledger_db.list_question_benchmarks(qid)?.into_iter().collect();
        let mut unlinked_runs = Vec::new();
        for rid in &found_runs {
            let b_id: Option<String> = db
                .query_optional("SELECT benchmark_id FROM runs WHERE run_id = ?", args![rid.clone()])?
                .and_then(|r| r.get::<String>("benchmark_id").ok());
            match b_id {
                Some(ref b) if linked_benches.contains(b) => {}
                Some(b) => unlinked_runs.push(format!("{rid} ({b})")),
                None => unlinked_runs.push(rid.clone()),
            }
        }
        if !unlinked_runs.is_empty() {
            return Err(LedgerError::Unprocessable(format!(
                "evidence.source_run_ids cites run(s) not belonging to a benchmark linked to {qid}: {}",
                unlinked_runs.join(", ")
            )));
        }
        let approval_ref = ev.approval_ref.as_deref().map(str::trim).unwrap_or("");
        if approval_ref.is_empty() {
            return Err(LedgerError::Unprocessable(
                "outcome \"imported\" requires non-empty evidence.approval_ref identifying human/principal approval".into(),
            ));
        }
        let import_reason = ev
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| ev.note.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or("");
        if import_reason.is_empty() {
            return Err(LedgerError::Unprocessable(
                "outcome \"imported\" requires non-empty evidence.reason (or evidence.note) explaining why the data was already paid prior to the plan".into(),
            ));
        }
    }

    let status_by_id: HashMap<&str, &str> = plan.nodes.iter().map(|n| (n.node_id.as_str(), n.status.as_str())).collect();
    let outcome_by_id: HashMap<&str, Option<&str>> = plan.nodes.iter().map(|n| (n.node_id.as_str(), n.outcome.as_deref())).collect();
    let mut unmet = Vec::new();
    let mut pending_deps = Vec::new();
    for d in &node.depends_on {
        let dep_st = status_by_id.get(d.as_str()).copied();
        let dep_out = outcome_by_id.get(d.as_str()).copied().flatten();
        if !dep_is_satisfied(dep_st, dep_out) {
            if let Some(reason) = dep_block_reason(d, dep_st, dep_out) {
                unmet.push(reason);
            } else {
                pending_deps.push(d.as_str());
            }
        }
    }
    if !pending_deps.is_empty() {
        unmet.push(format!("upstream dependencies not satisfied: {}", pending_deps.join(", ")));
    }
    if !node.open_decisions.is_empty() {
        unmet.push(format!("open decisions blocking node: {}", node.open_decisions.join(", ")));
    }

    if outcome != "failed" && outcome != "imported" {
        let calib_inconclusive_out_of_band =
            node.kind == "calibration" && outcome == "inconclusive" && node.observed.band_ok == Some(false);
        if !calib_inconclusive_out_of_band {
            if is_run_bearing_kind(&node.kind) && node.run_targets.is_empty() {
                if is_retrospective_calibration(&node.kind, &node.spec) {
                    let mut cited = spec_source_run_ids(&node.spec);
                    if let Some(ref ev) = req.evidence {
                        cited.extend(ev.run_ids.clone());
                    }
                    let (found, missing) = verified_run_ids(db, &cited)?;
                    if !missing.is_empty() {
                        unmet.push(format!(
                            "calibration node {} cites nonexistent source_run_ids: {}",
                            node.node_id,
                            missing.join(", ")
                        ));
                    }
                    let min_n = node.spec.get("calibration_n").and_then(Value::as_i64).unwrap_or(1).max(1);
                    if found.is_empty() {
                        unmet.push(format!(
                            "calibration node {} has 0 verified source runs in runs; cite existing source_run_ids before completing",
                            node.node_id
                        ));
                    } else if (found.len() as i64) < min_n {
                        unmet.push(format!(
                            "calibration node {} has {}/{} verified source runs (calibration_n={})",
                            node.node_id,
                            found.len(),
                            min_n,
                            min_n
                        ));
                    }
                } else if node.kind == "calibration" {
                    unmet.push(format!(
                        "calibration node {} has 0 run_targets; schedule CONTROL run_targets and record runs before completing",
                        node.node_id
                    ));
                } else {
                    unmet.push(format!(
                        "{} node {} has 0 run_targets; add run_targets before completing",
                        node.kind, node.node_id
                    ));
                }
            }
            for t in &node.run_targets {
                if t.observed.remaining > 0 {
                    unmet.push(format!(
                        "{} {} ({}): {}/{} ok runs ({} remaining)",
                        t.benchmark_id, t.arm, t.model, t.observed.ok, t.target_n, t.observed.remaining
                    ));
                }
                if t.requires_smoke_gate && t.gates.smoke != "passed" && t.gates.smoke != "imported" {
                    unmet.push(format!("{} {}: smoke gate is {}", t.benchmark_id, t.arm, t.gates.smoke));
                }
                if t.requires_canary_gate && t.gates.canary != "passed" {
                    unmet.push(format!("{} {}: canary gate is {}", t.benchmark_id, t.arm, t.gates.canary));
                }
            }
            if node.kind == "calibration" && !node.run_targets.is_empty() {
                if let Some(min_n) = node.spec.get("calibration_n").and_then(Value::as_i64) {
                    if node.observed.ok_runs < min_n {
                        unmet.push(format!(
                            "calibration node {} has {}/{} ok runs (calibration_n={})",
                            node.node_id, node.observed.ok_runs, min_n, min_n
                        ));
                    }
                }
            }
        }
        // Derive CALIB band_ok from observed CONTROL runs; never allow outcome="passed" when band_ok == false.
        if node.kind == "calibration" && outcome == "passed" && node.observed.band_ok == Some(false) {
            let band = node.observed.control_band.unwrap_or([0.20, 0.75]);
            let prog = node
                .observed
                .observed_control_progress
                .or(node.observed.observed_control_score)
                .unwrap_or(f64::NAN);
            let msg = format_control_band_mismatch(
                "calibration node",
                &node.node_id,
                prog,
                node.observed.control_band_unit.as_deref(),
                node.observed.observed_control_score,
                band,
            );
            unmet.push(format!(
                "{msg}; cannot close with outcome \"passed\" (close with outcome \"inconclusive\" or \"failed\" instead)"
            ));
        }
        // THEORIES step coverage check: refuse outcome="passed" when registered theories exist and 0 have runs or a plan arm target.
        if outcome == "passed" && is_theories_step(&node.node_id, &node.kind) {
            let registered_theories = ledger_db.theories_of_question(qid)?;
            if !registered_theories.is_empty() {
                let untested_map: HashMap<&str, &UntestedTheory> = plan
                    .untested_theories
                    .iter()
                    .map(|u| (u.theory_id.as_str(), u))
                    .collect();
                let any_covered = registered_theories.iter().any(|tid| {
                    match untested_map.get(tid.as_str()) {
                        None => true,
                        Some(u) => u.run_count > 0 || u.has_plan_target,
                    }
                });
                if !any_covered {
                    unmet.push(format!(
                        "THEORIES step {} cannot pass: question {qid} has {} registered theory/theories ({}), and 0 of them have runs or a plan arm target; bind arms via arm_theories (on create_experiment_plan or amend_experiment_plan) or target registered theory IDs in the wave",
                        node.node_id,
                        registered_theories.len(),
                        registered_theories.join(", ")
                    ));
                }
            }
        }
        // VERDICT (WRITEUP) wave-scoped delivery check: refuse outcome="passed" when this wave's
        // scored treatment runs do not reach the question page (unattributed, unlinked, or ungated).
        if outcome == "passed" && node.kind == "verdict" {
            verify_verdict_wave_delivery(ledger_db, qid, &plan, node, enforce_validity, &mut unmet)?;
        }
    }

    if !unmet.is_empty() {
        if !req.force {
            let refusal = json!({
                "ok": false,
                "applied": false,
                "code": "guardrail_failed",
                "reason": format!("Step {node_id} has unmet completion guardrails; satisfy them or pass force=true with override_reason."),
                "unmet": unmet,
            });
            return Ok((refusal, None));
        }
        let reason = req.override_reason.as_deref().map(str::trim).unwrap_or("");
        if reason.is_empty() {
            return Err(LedgerError::BadRequest("force=true requires a non-empty override_reason".into()));
        }
    }

    let final_note = if !unmet.is_empty() {
        format!("{} [override: {}]", req.outcome_note.trim(), req.override_reason.as_deref().unwrap_or("").trim())
    } else {
        req.outcome_note.trim().to_string()
    };
    let final_status = if outcome == "failed" { "failed" } else { "done" };

    // Mirror structured outcome (and derived band_ok for calibration nodes; never trust free-typed band_ok on calibration).
    let mut updated_spec = node.spec.clone();
    if let Some(obj) = updated_spec.as_object_mut() {
        obj.insert("outcome".into(), json!(outcome));
        if node.kind == "calibration" {
            if let Some(derived_band_ok) = node.observed.band_ok {
                obj.insert("band_ok".into(), json!(derived_band_ok));
            } else if outcome != "passed" && req.evidence.as_ref().and_then(|e| e.band_ok) == Some(false) {
                obj.insert("band_ok".into(), json!(false));
            }
        } else if let Some(band_ok) = req.evidence.as_ref().and_then(|e| e.band_ok) {
            obj.insert("band_ok".into(), json!(band_ok));
        }
    }
    let spec_json = serde_json::to_string(&updated_spec).unwrap_or_else(|_| "{}".into());
    let evidence_json: Option<String> = req
        .evidence
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;

    let now = now_iso();
    let completed_via_runner: i64 = if via_runner { 1 } else { 0 };
    db.execute(
        "UPDATE plan_nodes SET status = ?, outcome = ?, evidence_json = ?, spec_json = ?, outcome_note = ?, completed_by = ?, completed_via_runner = ?, completed_at = ?, updated_at = ?, last_activity_at = ?
         WHERE question_id = ? AND node_id = ?",
        args![
            final_status.to_string(),
            outcome.clone(),
            evidence_json,
            spec_json,
            final_note,
            actor.map(String::from),
            completed_via_runner,
            now.clone(),
            now.clone(),
            now.clone(),
            qid.to_string(),
            node_id.to_string()
        ],
    )?;
    db.execute("UPDATE experiment_plans SET revision = revision + 1, updated_at = ? WHERE question_id = ?", args![now, qid.to_string()])?;

    let updated = read_plan(ledger_db, qid, None)?;
    let closed = json!({
        "ok": true,
        "node_id": node_id,
        "status": final_status,
        "outcome": outcome,
        "ready_nodes": updated.summary["ready_nodes"],
    });
    Ok((closed, Some(updated)))
}

pub fn amend_plan(
    ledger_db: &LedgerDb,
    qid: &str,
    req: &AmendPlanReq,
    actor: Option<&str>,
) -> LedgerResult<Written<(PlanView, Vec<String>)>> {
    let existing = read_plan(ledger_db, qid, None)?;
    if req.add_nodes.is_empty() && req.add_wave.is_none() && req.arm_theories.is_empty() && req.add_edges.is_empty() && req.add_run_targets.is_empty() {
        return Ok(Err(refused(
            "FIELD_REQUIRED",
            "nothing to amend: send add_wave with theory_id (your own steps for testing a theory) or nodes (steps to add)",
            json!({"field": "add_wave"}),
        )));
    }
    let db = ledger_db.raw_db();
    if let Some(refusal) = taken_node(&existing, &req.add_nodes) {
        return Ok(Err(refusal));
    }
    let _q = ledger_db
        .get_question(qid)?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {qid}")))?;
    let mut new_nodes = req.add_nodes.clone();
    let mut new_edges = req.add_edges.clone();
    let mut new_targets = req.add_run_targets.clone();

    if let Some(ref wave) = req.add_wave {
        let theory = req.theory_id.as_deref().or(req.arm_theories.values().next().map(String::as_str)).map(str::trim);
        let registered = ledger_db.theories_of_question(qid)?;
        let Some(theory) = theory.filter(|t| registered.iter().any(|r| r == t)) else {
            return Ok(Err(refused(
                "unknown_theory",
                "add_wave needs theory_id: a theory registered on the question. Register it with submit_theory first.",
                json!({"theory_id": theory}),
            )));
        };
        if existing.nodes.iter().any(|n| n.wave.as_ref() == Some(wave)) {
            return Ok(Err(refused("already_exists", format!("wave {wave} already exists in the plan for {qid}"), json!({"wave": wave}))));
        }
        let linked = ledger_db.list_question_benchmarks(qid)?;
        let Some(bench) = req.benchmark_id.as_ref().or(req.benchmarks.first()).or(linked.first()) else {
            return Err(LedgerError::BadRequest("benchmark_id is required".into()));
        };
        if ledger_db.get_benchmark(bench)?.is_none() {
            return Ok(Err(refused("unknown_benchmark", format!("no benchmark {bench}"), json!({"unknown": [bench]}))));
        }
        let Some(model) = theory_wave_model(ledger_db, qid, bench, req.model.as_deref())? else {
            return Err(LedgerError::BadRequest("model is required".into()));
        };
        let n = req.n.unwrap_or(3).max(1);
        let (wn, we, wt) = build_theory_wave(wave, theory, bench, &model, n, req.instrument.as_deref(), req.task_subset.as_deref());
        if let Some(refusal) = taken_node(&existing, &wn) {
            return Ok(Err(refusal));
        }
        new_edges.extend(req.after_nodes.iter().map(|p| PlanEdgeInput {
            from_node_id: p.clone(),
            to_node_id: wn[0].node_id.clone(),
            edge_kind: "blocks".into(),
        }));
        new_nodes.extend(wn);
        new_edges.extend(we);
        new_targets.extend(wt);
    }
    validate_arm_theories(ledger_db, qid, &req.arm_theories)?;
    // a step belongs to whoever adds it
    if let Some(who) = actor {
        new_nodes.iter_mut().for_each(|n| n.contributor = Some(who.into()));
    }

    // Validate combined graph is acyclic and has no duplicate node IDs.
    let mut all_ids: Vec<String> = existing.nodes.iter().map(|n| n.node_id.clone()).collect();
    let mut id_set: HashSet<String> = all_ids.iter().cloned().collect();
    for n in &new_nodes {
        if !VALID_NODE_KINDS.contains(&n.kind.as_str()) {
            return Err(LedgerError::BadRequest(format!("invalid node kind '{}'", n.kind)));
        }
        if let Some(ref s) = n.spec {
            validate_node_spec(s)?;
        }
        if !id_set.insert(n.node_id.clone()) {
            return Err(LedgerError::BadRequest(format!("duplicate node_id '{}'", n.node_id)));
        }
        all_ids.push(n.node_id.clone());
    }
    let mut all_edges: Vec<(String, String)> = existing.edges.iter().map(|e| (e.from_node_id.clone(), e.to_node_id.clone())).collect();
    for e in &new_edges {
        if !id_set.contains(&e.from_node_id) || !id_set.contains(&e.to_node_id) {
            return Err(LedgerError::BadRequest(format!("edge {} -> {} references unknown node", e.from_node_id, e.to_node_id)));
        }
        all_edges.push((e.from_node_id.clone(), e.to_node_id.clone()));
    }
    if has_cycle(&all_ids, &all_edges) {
        return Err(LedgerError::BadRequest("amended plan graph contains a cycle".into()));
    }

    let added_ids: Vec<String> = new_nodes.iter().map(|n| n.node_id.clone()).collect();
    let now = now_iso();
    insert_nodes_edges_targets(db, qid, &new_nodes, &new_edges, &new_targets, &now, actor)?;
    if !req.arm_theories.is_empty() {
        // Apply arm -> theory_id bindings to existing plan_run_targets and wave node specs for this question.
        for (arm, tid) in &req.arm_theories {
            db.execute(
                "UPDATE plan_run_targets SET theory_id = ? WHERE arm = ? AND question_id = ?",
                args![tid.clone(), arm.clone(), qid.to_string()],
            )?;
        }
        let spec_rows = db.query(
            "SELECT node_id, spec_json FROM plan_nodes
             WHERE question_id = ? AND kind IN ('theory_gen', 'prereg', 'scored_wave')",
            args![qid.to_string()],
        )?;
        for sr in spec_rows {
            let nid: String = sr.get("node_id")?;
            let raw: String = sr.get("spec_json")?;
            let mut spec_val: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
            if let Some(obj) = spec_val.as_object_mut() {
                let mut merged = spec_arm_theories(&Value::Object(obj.clone()));
                for (arm, tid) in &req.arm_theories {
                    merged.insert(arm.clone(), tid.clone());
                }
                obj.insert("arm_theories".into(), json!(merged));
            }
            let updated_json = serde_json::to_string(&spec_val).unwrap_or_else(|_| "{}".into());
            db.execute(
                "UPDATE plan_nodes SET spec_json = ?, updated_at = ? WHERE question_id = ? AND node_id = ?",
                args![updated_json, now.clone(), qid.to_string(), nid],
            )?;
        }
    }
    db.execute(
        "UPDATE experiment_plans SET revision = revision + 1, updated_at = ? WHERE question_id = ?",
        args![now, qid.to_string()],
    )?;
    let updated = read_plan(ledger_db, qid, None)?;
    Ok(Ok((updated, added_ids)))
}

/// The model a theory's wave runs on: the one asked for, else the question's baseline, else the one the benchmark's
/// control runs used.
fn theory_wave_model(ledger_db: &LedgerDb, qid: &str, bench: &str, asked: Option<&str>) -> LedgerResult<Option<String>> {
    let (baseline, _) = ledger_db.question_config(qid)?;
    if let Some(model) = asked.map(String::from).or(baseline.map(|b| b.model)).filter(|m| !m.trim().is_empty()) {
        return Ok(Some(model));
    }
    let row = ledger_db.raw_db().query_optional(
        "SELECT model FROM runs WHERE benchmark_id = ? AND arm = 'CONTROL' ORDER BY created_at, run_id LIMIT 1",
        args![bench.to_string()],
    )?;
    Ok(row.map(|r| r.get("model")).transpose()?)
}

pub fn raise_decision(ledger_db: &LedgerDb, qid: &str, req: &RaiseDecisionReq) -> LedgerResult<Written<(PlanDecisionView, PlanView)>> {
    if req.decision_id.trim().is_empty() || req.question_text.trim().is_empty() || req.options.is_empty() {
        return Err(LedgerError::BadRequest("decision_id, question_text, and at least one option are required".into()));
    }
    let db = ledger_db.raw_db();
    let exists = db.query_optional(
        "SELECT node_id FROM plan_nodes WHERE question_id = ? AND node_id = ?",
        args![qid.to_string(), req.node_id.clone()],
    )?;
    if exists.is_none() {
        return Err(LedgerError::NotFound(format!("unknown plan node {} on {qid}", req.node_id)));
    }
    if db.query_optional("SELECT decision_id FROM plan_decisions WHERE question_id = ? AND decision_id = ?", args![qid.to_string(), req.decision_id.clone()])?.is_some() {
        return Ok(Err(refused("already_exists", format!("decision {} already exists", req.decision_id), json!({}))));
    }
    let now = now_iso();
    let opts_json = serde_json::to_string(&req.options).unwrap_or_else(|_| "[]".into());
    db.execute(
        "INSERT INTO plan_decisions (decision_id, question_id, node_id, question_text, options_json, recommended, status, answer_key, answer_note, answered_by, answered_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, 'open', NULL, NULL, NULL, NULL, ?)",
        args![
            req.decision_id.clone(),
            qid.to_string(),
            req.node_id.clone(),
            req.question_text.clone(),
            opts_json,
            req.recommended.clone(),
            now.clone()
        ],
    )?;
    db.execute(
        "UPDATE plan_nodes SET status = 'blocked', updated_at = ? WHERE question_id = ? AND node_id = ? AND status IN ('pending', 'in_progress')",
        args![now.clone(), qid.to_string(), req.node_id.clone()],
    )?;
    db.execute("UPDATE experiment_plans SET updated_at = ? WHERE question_id = ?", args![now, qid.to_string()])?;
    decision_of(ledger_db, qid, &req.decision_id).map(Ok)
}

/// A decision as it stands now, with its plan.
fn decision_of(ledger_db: &LedgerDb, qid: &str, decision_id: &str) -> LedgerResult<(PlanDecisionView, PlanView)> {
    let plan = read_plan(ledger_db, qid, None)?;
    let found = plan.decisions.iter().find(|d| d.decision_id == decision_id).cloned();
    Ok((found.ok_or_else(|| LedgerError::NotFound(format!("unknown decision {decision_id} on {qid}")))?, plan))
}

pub fn answer_decision(
    ledger_db: &LedgerDb,
    qid: &str,
    decision_id: &str,
    req: &AnswerDecisionReq,
    actor: Option<&str>,
) -> LedgerResult<(PlanDecisionView, PlanView)> {
    let db = ledger_db.raw_db();
    require_plan(db, qid)?;
    let row = db
        .query_optional(
            "SELECT node_id, options_json, status FROM plan_decisions WHERE question_id = ? AND decision_id = ?",
            args![qid.to_string(), decision_id.to_string()],
        )?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown decision {decision_id} on {qid}")))?;
    let status: String = row.get("status")?;
    if status != "open" {
        return Err(LedgerError::BadRequest(format!("decision {decision_id} is already {status}")));
    }
    let opts_raw: String = row.get("options_json")?;
    let opts: Vec<DecisionOption> = serde_json::from_str(&opts_raw).unwrap_or_default();
    if !opts.iter().any(|o| o.key == req.answer_key) {
        return Err(LedgerError::BadRequest(format!("invalid answer_key '{}'", req.answer_key)));
    }
    let node_id: String = row.get("node_id")?;
    let now = now_iso();
    db.execute(
        "UPDATE plan_decisions SET status = 'answered', answer_key = ?, answer_note = ?, answered_by = ?, answered_at = ?
         WHERE question_id = ? AND decision_id = ?",
        args![
            req.answer_key.clone(),
            req.answer_note.clone(),
            actor.map(String::from),
            now.clone(),
            qid.to_string(),
            decision_id.to_string()
        ],
    )?;
    // Unblock node if no other open decisions remain on it.
    let remaining_open = db.query(
        "SELECT decision_id FROM plan_decisions WHERE question_id = ? AND node_id = ? AND status = 'open'",
        args![qid.to_string(), node_id.clone()],
    )?;
    if remaining_open.is_empty() {
        db.execute(
            "UPDATE plan_nodes SET status = 'pending', updated_at = ? WHERE question_id = ? AND node_id = ? AND status = 'blocked'",
            args![now.clone(), qid.to_string(), node_id],
        )?;
    }
    db.execute("UPDATE experiment_plans SET updated_at = ? WHERE question_id = ?", args![now, qid.to_string()])?;
    decision_of(ledger_db, qid, decision_id)
}

/// A requested benchmark write to check against approved PREREG `evidence.benchmark_updates`.
#[derive(Debug, Clone)]
pub enum RequestedBenchmarkUpdate {
    CreateBenchmarkVersion { version: String },
    SetDeltaMin { delta_min: Option<f64>, mode: Option<String> },
    SetInferenceEngine { inference_engine: String },
}

impl RequestedBenchmarkUpdate {
    pub fn operation_name(&self) -> &'static str {
        match self {
            Self::CreateBenchmarkVersion { .. } => "create_benchmark_version",
            Self::SetDeltaMin { .. } => "set_delta_min",
            Self::SetInferenceEngine { .. } => "set_inference_engine",
        }
    }
}

fn prereg_update_matches(decl: &PreregBenchmarkUpdate, benchmark_id: &str, requested: &RequestedBenchmarkUpdate) -> bool {
    if decl.benchmark_id.trim() != benchmark_id.trim() {
        return false;
    }
    match requested {
        RequestedBenchmarkUpdate::CreateBenchmarkVersion { version } => {
            let v = version.trim();
            !v.is_empty()
                && decl.operation.trim() == "create_benchmark_version"
                && decl.version.as_deref().map(str::trim) == Some(v)
        }
        RequestedBenchmarkUpdate::SetDeltaMin { delta_min, mode } => {
            if decl.operation.trim() != "set_delta_min" {
                return false;
            }
            let req_mode = mode
                .as_deref()
                .map(|m| m.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "absolute".to_string());
            let decl_mode = decl
                .delta_min_mode
                .as_deref()
                .map(|m| m.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "absolute".to_string());
            if req_mode != decl_mode {
                return false;
            }
            match (decl.delta_min, *delta_min) {
                (None, None) => true,
                (Some(a), Some(b)) => (a - b).abs() <= 1e-12,
                _ => false,
            }
        }
        RequestedBenchmarkUpdate::SetInferenceEngine { inference_engine } => {
            let eng = inference_engine.trim().to_ascii_lowercase();
            !eng.is_empty()
                && decl.operation.trim() == "set_inference_engine"
                && decl
                    .inference_engine
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                    == Some(eng.as_str())
        }
    }
}

struct DecisionBrief {
    node_id: String,
    status: String,
    options: Vec<DecisionOption>,
    answer_key: Option<String>,
    answered_by: Option<String>,
}

fn decision_state(node_decisions: &[&DecisionBrief]) -> &'static str {
    if node_decisions.is_empty() {
        return "not_required";
    }
    if node_decisions.iter().any(|d| d.status == "open") {
        return "pending_human";
    }
    if let Some(last) = node_decisions.iter().rev().find(|d| d.status == "answered") {
        return if last.answer_key.as_deref().is_some_and(|key| is_refusal(key, &last.options)) { "rejected" } else { "approved" };
    }
    "not_required"
}

/// Checks whether a runner token minted by `minter` is authorized to apply `requested` on `benchmark_id`
/// via an approved wave's frozen `PREREG` step on a linked question owned by `minter`.
///
/// Returns `Ok(Ok(()))` when authorized, or `Ok(Err(reason))` with a diagnostic refusal reason.
pub fn authorize_prereg_benchmark_update(
    ledger_db: &LedgerDb,
    minter: &str,
    benchmark_id: &str,
    requested: &RequestedBenchmarkUpdate,
) -> LedgerResult<Result<(), String>> {
    let bm = benchmark_id.trim();
    let owner = ledger_db.benchmark_owner(bm)?.flatten();
    if owner.as_deref() != Some(minter) {
        return Ok(Err(format!("minter ({minter}) does not own benchmark {bm}")));
    }
    let db = ledger_db.raw_db();
    let q_rows = db.query(
        "SELECT q.question_id
         FROM questions q
         JOIN question_benchmarks qb ON qb.question_id = q.question_id
         WHERE q.owner = ? AND qb.benchmark_id = ?
         ORDER BY q.question_id ASC",
        args![minter.to_string(), bm.to_string()],
    )?;
    if q_rows.is_empty() {
        return Ok(Err(format!("no question owned by {minter} links benchmark {bm}")));
    }

    let mut unapproved_reason: Option<String> = None;
    for qr in q_rows {
        let qid: String = qr.get("question_id")?;
        let prereg_rows = db.query(
            "SELECT node_id, wave, evidence_json, completed_by, completed_via_runner
             FROM plan_nodes
             WHERE question_id = ?
               AND kind = 'prereg'
               AND status = 'done'
               AND outcome = 'passed'
               AND evidence_json IS NOT NULL",
            args![qid.clone()],
        )?;
        if prereg_rows.is_empty() {
            continue;
        }
        let dec_rows = db.query(
            "SELECT node_id, status, options_json, answer_key, answered_by
             FROM plan_decisions
             WHERE question_id = ?
             ORDER BY created_at ASC",
            args![qid.clone()],
        )?;
        let decisions: Vec<DecisionBrief> = dec_rows
            .into_iter()
            .map(|r| -> LedgerResult<DecisionBrief> {
                Ok(DecisionBrief {
                    node_id: r.get("node_id")?,
                    status: r.get("status")?,
                    options: serde_json::from_str(&r.get::<String>("options_json")?).unwrap_or_default(),
                    answer_key: r.get("answer_key")?,
                    answered_by: r.get("answered_by")?,
                })
            })
            .collect::<LedgerResult<Vec<_>>>()?;

        for pr in prereg_rows {
            let ev_raw: String = pr.get("evidence_json")?;
            let Ok(ev) = serde_json::from_str::<StepEvidence>(&ev_raw) else {
                continue;
            };
            if !ev
                .benchmark_updates
                .iter()
                .any(|u| prereg_update_matches(u, bm, requested))
            {
                continue;
            }
            let node_id: String = pr.get("node_id")?;
            let wave: Option<String> = pr.get("wave")?;
            let completed_by: Option<String> = pr.get("completed_by")?;
            let completed_via_runner: Option<i64> = pr.get("completed_via_runner")?;

            // Any open or rejected decision directly on the PREREG node blocks authorization.
            let prereg_decs: Vec<&DecisionBrief> =
                decisions.iter().filter(|d| d.node_id == node_id).collect();
            let prereg_state = decision_state(&prereg_decs);
            if prereg_state == "pending_human" || prereg_state == "rejected" {
                unapproved_reason = Some(format!(
                    "matching PREREG declaration on {qid}/{node_id} is blocked by an open or rejected plan_decision"
                ));
                continue;
            }

            // Path 1: PREREG closed directly by a signed-in non-runner owner session.
            if completed_via_runner == Some(0) && completed_by.as_deref() == Some(minter) {
                return Ok(Ok(()));
            }

            // Path 2: Owner-approved plan_decision on the PREREG node or on any node in the same wave.
            let mut candidate_nodes: Vec<String> = vec![node_id.clone()];
            if let Some(ref w) = wave {
                let wave_rows = db.query(
                    "SELECT node_id FROM plan_nodes WHERE question_id = ? AND wave = ?",
                    args![qid.clone(), w.clone()],
                )?;
                for wr in wave_rows {
                    let wid: String = wr.get("node_id")?;
                    if !candidate_nodes.contains(&wid) {
                        candidate_nodes.push(wid);
                    }
                }
            }
            let wave_approved = candidate_nodes.iter().any(|cid| {
                let cdecs: Vec<&DecisionBrief> =
                    decisions.iter().filter(|d| d.node_id == *cid).collect();
                decision_state(&cdecs) == "approved"
                    && cdecs
                        .iter()
                        .any(|d| d.status == "answered" && d.answered_by.as_deref() == Some(minter))
            });
            if wave_approved {
                return Ok(Ok(()));
            }

            unapproved_reason = Some(format!(
                "matching PREREG declaration found on {qid}/{node_id}, but the wave is not approved (PREREG was closed by a runner token with no owner-approved plan_decision)"
            ));
        }
    }

    Ok(Err(unapproved_reason.unwrap_or_else(|| {
        format!(
            "no approved PREREG step on a linked question owned by {minter} declares this exact {} update for benchmark {bm}",
            requested.operation_name()
        )
    })))
}

/// Inspects active experiment plans after a run completes and returns `(event_type, key, payload)` notifications
/// (`plan.target_reached` or `plan.alert`) to emit on the SSE stream.
pub fn plan_events_for_run(
    ledger_db: &LedgerDb,
    benchmark_id: &str,
    model: &str,
    arm: &str,
    run_id: &str,
    status: &str,
) -> Vec<(&'static str, String, Value)> {
    let db = ledger_db.raw_db();
    let Ok(rows) = db.query(
        "SELECT DISTINCT n.question_id, n.node_id, n.wave
         FROM plan_run_targets t
         JOIN plan_nodes n ON n.question_id = t.question_id AND n.node_id = t.node_id
         WHERE t.benchmark_id = ? AND t.model = ? AND t.arm = ? AND n.status IN ('pending', 'in_progress')",
        args![benchmark_id.to_string(), model.to_string(), arm.to_string()],
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in rows {
        let Ok(qid) = r.get::<String>("question_id") else { continue };
        let Ok(nid) = r.get::<String>("node_id") else { continue };
        if status == "failed" || status == "invalid" {
            out.push((
                "plan.alert",
                qid.clone(),
                json!({
                    "question_id": qid,
                    "node_id": nid,
                    "alert_kind": "run_failed",
                    "run_id": run_id,
                    "benchmark_id": benchmark_id,
                    "arm": arm,
                    "model": model,
                }),
            ));
            continue;
        }
        if let Ok(plan) = read_plan(ledger_db, &qid, None) {
            if let Some(node) = plan.nodes.iter().find(|n| n.node_id == nid) {
                for t in &node.run_targets {
                    if t.benchmark_id == benchmark_id && t.model == model && t.arm == arm && t.observed.remaining == 0 {
                        out.push((
                            "plan.target_reached",
                            qid.clone(),
                            json!({
                                "question_id": qid,
                                "node_id": nid,
                                "wave": node.wave,
                                "target_id": t.target_id,
                                "benchmark_id": benchmark_id,
                                "arm": arm,
                                "model": model,
                                "ok": t.observed.ok,
                                "target_n": t.target_n,
                                "all_targets_complete": node.ready_to_complete,
                            }),
                        ));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::models::{GateRecord, QuestionRecord};

    /// A question with the standard plan: CONTROL against TH-1, three runs each.
    pub(crate) fn wave_plan(db: &LedgerDb) -> PlanView {
        let q = QuestionRecord { question_id: "Q1".into(), title: "T".into(), question: "Does it?".into(), status: "open".into(), created_at: now_iso() };
        db.upsert_question(&q).unwrap();
        let req = serde_json::from_value(json!({"benchmarks": ["b"], "model": "m-1", "arms": ["CONTROL", "TH-1"], "n": 3})).unwrap();
        create_plan(db, "Q1", &req, Some("rae")).unwrap().unwrap()
    }

    /// Only an option that says no in so many words refuses, for a step and for a runner token under PREREG alike.
    #[test]
    fn an_answer_that_says_no_refuses_and_a_doubtful_key_does_too() {
        let state = |key: &str, label: &str| {
            let options = vec![DecisionOption { key: key.into(), label: label.into(), text: String::new() }];
            let brief = DecisionBrief { node_id: "N".into(), status: "answered".into(), options: options.clone(), answer_key: Some(key.into()), answered_by: Some("rae".into()) };
            let view = PlanDecisionView {
                decision_id: "D-1".into(),
                question_id: "Q1".into(),
                node_id: "N".into(),
                question_text: "Go?".into(),
                options,
                recommended: None,
                status: "answered".into(),
                answer_key: Some(key.into()),
                answer_note: None,
                answered_by: Some("rae".into()),
                answered_at: None,
                created_at: now_iso(),
            };
            assert_eq!(derive_approval_state("pilot_gate", &[&view]), decision_state(&[&brief]), "{key}");
            decision_state(&[&brief])
        };
        for (key, label) in [("no", "Stop at three"), ("No-Go", "Do not launch"), ("reject", "Reject"), ("abort", "Abort"), ("stop", "Stop"), ("hold", "Hold"), ("cancel", "Cancel"), ("b", "No"), ("reject_wave", "Reject the wave"), ("b", "Reject the wave"), ("b", "Do not launch"), ("b", "Don't launch"), ("hold_for_budget", "Wait for the budget"), ("stop_rule_ok", "Launch with the stop rule")] {
            assert_eq!(state(key, label), "rejected", "{key} ({label})");
        }
        for (key, label) in [("notify", "Launch and tell the team"), ("not_needed", "No fourth seed needed"), ("holdout_ok", "The holdout is fine"), ("yes", "Stop at three"), ("launch", "Launch")] {
            assert_eq!(state(key, label), "approved", "{key} ({label})");
        }
    }

    /// An existing ledger's plans keep their order of work: dependencies first, not step ids.
    #[test]
    fn migration_29_puts_the_steps_of_an_existing_plan_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite");
        let as_added: Vec<String> = {
            let db = LedgerDb::open(&path).unwrap();
            let plan = wave_plan(&db);
            db.raw_db().execute("UPDATE plan_nodes SET position = NULL", &[]).unwrap();
            db.raw_db().execute("UPDATE plan_run_targets SET position = NULL", &[]).unwrap();
            db.raw_db().execute("DELETE FROM emcp_migrations WHERE version >= 29", &[]).unwrap();
            plan.nodes.into_iter().map(|n| n.node_id).collect()
        };
        assert_eq!(as_added[..3], ["Q1-FRAME", "Q1-CALIB", "Q1W1-LIT"]);
        let db = LedgerDb::open(&path).unwrap();
        let places = db.raw_db().query("SELECT node_id FROM plan_nodes WHERE position IS NOT NULL ORDER BY position", &[]).unwrap();
        let places: Vec<String> = places.iter().map(|r| r.get("node_id").unwrap()).collect();
        assert_eq!(places, as_added);
        assert!(db.raw_db().query("SELECT target_id FROM plan_run_targets WHERE position IS NULL", &[]).unwrap().is_empty());
    }

    #[test]
    fn cycle_detection_rejects_cycles_and_accepts_dags() {
        let nodes = vec!["A".into(), "B".into(), "C".into()];
        assert!(!has_cycle(&nodes, &[("A".into(), "B".into()), ("B".into(), "C".into())]));
        assert!(has_cycle(&nodes, &[("A".into(), "B".into()), ("B".into(), "C".into()), ("C".into(), "A".into())]));
    }

    #[test]
    fn standard_playbook_reconciles_runs_gates_and_guardrails() {
        let db = LedgerDb::open_in_memory().unwrap();
        let q = QuestionRecord {
            question_id: "Q99".into(),
            title: "Toy 1+1=2 question".into(),
            question: "Does 1+1=2?".into(),
            status: "open".into(),
            created_at: now_iso(),
        };
        db.upsert_question(&q).unwrap();
        db.configure_question("Q99", Some(("toy-add", "pass_rate")), Some(("CONTROL", "toy-model")), None).unwrap();

        let req = CreatePlanReq {
            playbook: "standard-research-loop-v1".into(),
            wave: Some("q99w1".into()),
            benchmarks: vec!["toy-add".into()],
            model: Some("toy-model".into()),
            arms: vec!["CONTROL".into(), "TH-001".into()],
            arm_theories: BTreeMap::new(),
            n: 2,
            calibration_n: 1,
            instrument: None,
            task_subset: Some("all".into()),
            retrospective_calibration: false,
            source_benchmarks: vec![],
            source_run_ids: vec![],
            subjects_tbd: false,
            nodes: vec![],
            edges: vec![],
            run_targets: vec![],
            replace: false,
            force: false,
            override_reason: None,
        };
        let plan = create_plan(&db, "Q99", &req, Some("alice")).unwrap().unwrap();
        assert_eq!(plan.nodes.len(), 11);
        assert_eq!(plan.summary["ready_nodes"], json!(["Q99-FRAME"]));
        let calib_init = plan.nodes.iter().find(|n| n.node_id == "Q99-CALIB").unwrap();
        let calib_instr = calib_init.instructions.as_deref().unwrap_or("");
        assert!(calib_instr.contains("out of the box in its native harness"));
        assert!(calib_instr.contains("full default toolset + simple naive prompt"));

        // Complete FRAME -> CALIB becomes ready.
        let r = complete_step(&db, "Q99", "Q99-FRAME", &CompleteStepReq { outcome_note: "framed".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None }, Some("alice")).unwrap();
        assert_eq!(r["ok"], json!(true));
        assert_eq!(r["ready_nodes"], json!(["Q99-CALIB"]));

        // Attempting to complete CALIB before CONTROL run exists triggers guardrail_failed.
        let blocked = complete_step(&db, "Q99", "Q99-CALIB", &CompleteStepReq { outcome_note: "premature".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None }, Some("alice")).unwrap();
        assert_eq!(blocked["code"], json!("guardrail_failed"));

        // Insert a CONTROL run directly into runs and verify CALIB becomes ready_to_complete and completes cleanly.
        db.raw_db()
            .execute(
                "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
                 VALUES ('RUN-TOY-1', 'toy-add', 'v1', 'CONTROL', NULL, 'toy-model', 'ok', 10, 0.1, '{\"question\":\"Q99\",\"stage\":\"scored\",\"task_subset\":\"all\"}', ?, ?, 0)",
                args![now_iso(), now_iso()],
            )
            .unwrap();
        let after = read_plan(&db, "Q99", None).unwrap();
        let calib = after.nodes.iter().find(|n| n.node_id == "Q99-CALIB").unwrap();
        assert!(calib.ready_to_complete);
        let ok = complete_step(&db, "Q99", "Q99-CALIB", &CompleteStepReq { outcome_note: "calibrated".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None }, Some("alice")).unwrap();
        assert_eq!(ok["ok"], json!(true));

        // Decisions block and unblock nodes.
        let (dec, _) = raise_decision(
            &db,
            "Q99",
            &RaiseDecisionReq {
                decision_id: "Q99-DEC-1".into(),
                node_id: "Q99W1-LIT".into(),
                question_text: "Proceed with lit?".into(),
                options: vec![DecisionOption { key: "go".into(), label: "Go".into(), text: "Run it".into() }],
                recommended: Some("go".into()),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec.status, "open");
        let (ans, _) = answer_decision(&db, "Q99", "Q99-DEC-1", &AnswerDecisionReq { answer_key: "go".into(), answer_note: Some("approved".into()) }, Some("alice")).unwrap();
        assert_eq!(ans.status, "answered");

        // Record smoke gate and verify smoke target reads passed.
        let gate = GateRecord {
            gate_id: "GATE-TOY-1".into(),
            benchmark_id: "toy-add".into(),
            benchmark_rev: Some("v1".into()),
            wave: Some("q99w1".into()),
            kind: "smoke".into(),
            passed: true,
            run_ids: vec![],
            theory_id: None,
            model_family: None,
            instrument: None,
            task_subset: Some("all".into()),
            evidence_path: "smoke.log".into(),
            reason: "clean".into(),
        };
        db.record_gate(&gate).unwrap();
        let with_gate = read_plan(&db, "Q99", Some("q99w1")).unwrap();
        let smoke_node = with_gate.nodes.iter().find(|n| n.node_id == "Q99W1-SMOKE").unwrap();
        assert_eq!(smoke_node.run_targets[0].gates.smoke, "passed");
    }

    #[test]
    fn empty_run_targets_not_ready_to_complete_and_refused_unless_retrospective() {
        let db = LedgerDb::open_in_memory().unwrap();
        let q = QuestionRecord {
            question_id: "Q6".into(),
            title: "Q6 subjects TBD".into(),
            question: "Does retrospective calibration work?".into(),
            status: "open".into(),
            created_at: now_iso(),
        };
        db.upsert_question(&q).unwrap();
        // Deliberately do NOT call configure_question or link any benchmarks.

        let req = CreatePlanReq {
            playbook: "standard-research-loop-v1".into(),
            wave: Some("q6w1".into()),
            benchmarks: vec![],
            model: None,
            arms: vec!["CONTROL".into()],
            arm_theories: BTreeMap::new(),
            n: 6,
            calibration_n: 2,
            instrument: None,
            task_subset: Some("all".into()),
            retrospective_calibration: false,
            source_benchmarks: vec![],
            source_run_ids: vec![],
            subjects_tbd: true,
            nodes: vec![],
            edges: vec![],
            run_targets: vec![],
            replace: false,
            force: false,
            override_reason: None,
        };
        let plan = create_plan(&db, "Q6", &req, Some("alice")).unwrap().unwrap();

        // FRAME has subjects_tbd: true, baseline_model: null, ready: true, ready_to_complete: true.
        let frame = plan.nodes.iter().find(|n| n.node_id == "Q6-FRAME").unwrap();
        assert_eq!(frame.kind, "frame");
        assert_eq!(frame.spec["subjects_tbd"], json!(true));
        assert_eq!(frame.spec["baseline_model"], Value::Null);
        assert!(frame.ready);
        assert!(frame.ready_to_complete);

        // CALIB has 0 run_targets and upstream FRAME is pending -> NOT ready and NOT ready_to_complete.
        let calib = plan.nodes.iter().find(|n| n.node_id == "Q6-CALIB").unwrap();
        assert!(calib.run_targets.is_empty());
        assert!(!calib.ready);
        assert!(!calib.ready_to_complete);

        // Downstream wave nodes (including scored_wave and smoke with 0 targets) are NOT ready_to_complete.
        for nid in ["Q6W1-LIT", "Q6W1-SMOKE", "Q6W1-BATCH"] {
            let n = plan.nodes.iter().find(|n| n.node_id == nid).unwrap();
            assert!(!n.ready, "{nid} should not be ready while upstream is pending");
            assert!(!n.ready_to_complete, "{nid} should not be ready_to_complete while upstream is pending");
        }

        // Completing FRAME with subjects_tbd=true and no linked benchmarks / baseline_model: null succeeds cleanly.
        let r = complete_step(
            &db,
            "Q6",
            "Q6-FRAME",
            &CompleteStepReq { outcome_note: "Framed Q6 with subjects_tbd=true".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(r["ok"], json!(true));
        assert_eq!(r["ready_nodes"], json!(["Q6-CALIB"]));

        // Now CALIB's upstream is done, so ready=true, but it still has 0 run_targets and is NOT retrospective -> ready_to_complete=false!
        let after_frame = read_plan(&db, "Q6", None).unwrap();
        let calib = after_frame.nodes.iter().find(|n| n.node_id == "Q6-CALIB").unwrap();
        assert!(calib.ready);
        assert!(!calib.ready_to_complete);

        // Attempting to complete non-retrospective CALIB with 0 run_targets is refused with guardrail_failed (and does NOT name bypass).
        let blocked = complete_step(
            &db,
            "Q6",
            "Q6-CALIB",
            &CompleteStepReq { outcome_note: "trying to skip calibration".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(blocked["ok"], json!(false));
        assert_eq!(blocked["code"], json!("guardrail_failed"));
        assert!(!blocked.to_string().to_ascii_lowercase().contains("retrospective"));

        // Seed real runs in DB for retrospective calibration.
        for rid in ["RUN-FCS-1", "RUN-FCS-2"] {
            db.raw_db()
                .execute(
                    "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
                     VALUES (?, 'fcs-207', 'v1', 'CONTROL', NULL, 'claude-sonnet', 'ok', 10, 0.1, '{\"question\":\"Q6\",\"stage\":\"scored\"}', ?, ?, 0)",
                    args![rid.to_string(), now_iso(), now_iso()],
                )
                .unwrap();
        }

        // Mark CALIB as retrospective via update_step with real source_run_ids.
        let updated = update_step(
            &db,
            "Q6",
            "Q6-CALIB",
            &UpdateStepReq {
                status: None,
                title: None,
                instructions: None,
                spec: Some(json!({
                    "retrospective": true,
                    "source_benchmarks": ["fcs-207"],
                    "source_run_ids": ["RUN-FCS-1", "RUN-FCS-2"]
                })),
                outcome_note: None,
                add_run_targets: vec![],
            },
            Some("alice"),
        )
        .unwrap()
        .unwrap();
        let updated = serde_json::to_value(updated.nodes.iter().find(|n| n.node_id == "Q6-CALIB")).unwrap();
        assert_eq!(updated["spec"]["retrospective"], json!(true));
        assert_eq!(updated["spec"]["source_benchmarks"], json!(["fcs-207"]));
        assert_eq!(updated["spec"]["source_run_ids"], json!(["RUN-FCS-1", "RUN-FCS-2"]));
        assert_eq!(updated["spec"]["control_band"], json!([0.20, 0.75]));
        assert_eq!(updated["ready"], json!(true));
        assert_eq!(updated["ready_to_complete"], json!(true));

        // Now complete_step succeeds cleanly with verified retrospective runs.
        let ok = complete_step(
            &db,
            "Q6",
            "Q6-CALIB",
            &CompleteStepReq {
                outcome_note: "Retrospective calibration from fcs-207 runs RUN-FCS-1..2".into(),
                outcome: "passed".into(),
                evidence: None,
                force: false,
                override_reason: None,
            },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(ok["ok"], json!(true));
        assert_eq!(ok["ready_nodes"], json!(["Q6W1-LIT"]));
    }

    #[test]
    fn retrospective_calibration_via_create_plan_waits_for_upstream_frame_and_requires_real_runs() {
        let db = LedgerDb::open_in_memory().unwrap();
        let q = QuestionRecord {
            question_id: "Q7".into(),
            title: "Q7 retrospective calibration".into(),
            question: "Does retrospective calibration respect upstream dependencies?".into(),
            status: "open".into(),
            created_at: now_iso(),
        };
        db.upsert_question(&q).unwrap();

        // Seed 1 real run in DB.
        db.raw_db()
            .execute(
                "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
                 VALUES ('RUN-Q7-HIST-1', 'fcs-207', 'v1', 'CONTROL', NULL, 'claude-sonnet', 'ok', 10, 0.1, '{\"question\":\"Q7\",\"stage\":\"scored\"}', ?, ?, 0)",
                args![now_iso(), now_iso()],
            )
            .unwrap();

        let req = CreatePlanReq {
            playbook: "calibration-only".into(),
            wave: None,
            benchmarks: vec!["fcs-207".into()],
            model: Some("claude-sonnet".into()),
            arms: vec![],
            arm_theories: BTreeMap::new(),
            n: 6,
            calibration_n: 1,
            instrument: None,
            task_subset: None,
            retrospective_calibration: true,
            source_benchmarks: vec!["fcs-207".into()],
            source_run_ids: vec!["RUN-Q7-HIST-1".into()],
            subjects_tbd: false,
            nodes: vec![],
            edges: vec![],
            run_targets: vec![],
            replace: false,
            force: false,
            override_reason: None,
        };
        let plan = create_plan(&db, "Q7", &req, Some("alice")).unwrap().unwrap();
        let calib = plan.nodes.iter().find(|n| n.node_id == "Q7-CALIB").unwrap();
        assert_eq!(calib.spec["retrospective"], json!(true));
        assert_eq!(calib.spec["source_benchmarks"], json!(["fcs-207"]));
        assert!(calib.run_targets.is_empty(), "retrospective calibration should not auto-create CONTROL targets");
        // Upstream Q7-FRAME is still pending -> ready_to_complete MUST be false.
        assert!(!calib.ready);
        assert!(!calib.ready_to_complete);

        // Attempting to complete Q7-CALIB before Q7-FRAME is done fails guardrail.
        let early = complete_step(
            &db,
            "Q7",
            "Q7-CALIB",
            &CompleteStepReq { outcome_note: "too early".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(early["ok"], json!(false));
        assert_eq!(early["code"], json!("guardrail_failed"));

        // Complete Q7-FRAME -> Q7-CALIB becomes ready_to_complete == true and completes cleanly.
        let r = complete_step(
            &db,
            "Q7",
            "Q7-FRAME",
            &CompleteStepReq { outcome_note: "framed".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(r["ok"], json!(true));

        let after = read_plan(&db, "Q7", None).unwrap();
        let calib = after.nodes.iter().find(|n| n.node_id == "Q7-CALIB").unwrap();
        assert!(calib.ready);
        assert!(calib.ready_to_complete);

        let done = complete_step(
            &db,
            "Q7",
            "Q7-CALIB",
            &CompleteStepReq { outcome_note: "retrospective calibration complete".into(), outcome: "passed".into(), evidence: None, force: false, override_reason: None },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(done["ok"], json!(true));
    }

    #[test]
    fn control_band_eval_normalizes_jeffreys_bits_and_fixed_bounds() {
        let db = LedgerDb::open_in_memory().unwrap();
        let raw = db.raw_db();
        let now = now_iso();

        // 1. Binary battery with jeffreys_net_bits raw score 18.49 and 48/96 (0.50) pass rate -> band_ok=true.
        raw.execute(
            "INSERT INTO benchmarks (benchmark_id, type, status, current_version, official_scorer, measurement_class, created_at, updated_at) VALUES ('bm-jnb', 'spec_fidelity', 'active', 'v1', 'jeffreys_net_bits', 'binary_battery', ?, ?)",
            args![now.clone(), now.clone()],
        ).unwrap();
        raw.execute(
            "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, model, arm, status, created_at) VALUES ('RUN-HALF', 'bm-jnb', 'v1', 'm1', 'CONTROL', 'ok', ?)",
            args![now.clone()],
        ).unwrap();
        for i in 0..48 {
            raw.execute(
                "INSERT INTO outcomes (run_id, item_id, status, split) VALUES ('RUN-HALF', ?, 'passed', 'hidden')",
                args![format!("p-{i}")],
            ).unwrap();
        }
        for i in 0..48 {
            raw.execute(
                "INSERT INTO outcomes (run_id, item_id, status, split) VALUES ('RUN-HALF', ?, 'failed', 'hidden')",
                args![format!("f-{i}")],
            ).unwrap();
        }
        raw.execute(
            "INSERT INTO run_scores (run_id, scorer_id, plugin_sha256, value, details_json, computed_at) VALUES ('RUN-HALF', 'jeffreys_net_bits', 'sha-test', 18.49, '{}', ?)",
            args![now.clone()],
        ).unwrap();

        let eval_half = compute_control_band_eval(&db, &["RUN-HALF".into()], [0.20, 0.75]).unwrap();
        assert_eq!(eval_half.raw_score, Some(18.49));
        assert_eq!(eval_half.progress, Some(0.5));
        assert_eq!(eval_half.unit.as_deref(), Some("pass_rate"));
        assert_eq!(eval_half.band_ok, Some(true));

        // 2. Binary battery with jeffreys_net_bits raw score 18.49 and 96/96 (1.00) pass rate -> band_ok=false citing 1.000.
        raw.execute(
            "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, model, arm, status, created_at) VALUES ('RUN-FULL', 'bm-jnb', 'v1', 'm1', 'CONTROL', 'ok', ?)",
            args![now.clone()],
        ).unwrap();
        for i in 0..96 {
            raw.execute(
                "INSERT INTO outcomes (run_id, item_id, status, split) VALUES ('RUN-FULL', ?, 'passed', 'hidden')",
                args![format!("item-{i}")],
            ).unwrap();
        }
        raw.execute(
            "INSERT INTO run_scores (run_id, scorer_id, plugin_sha256, value, details_json, computed_at) VALUES ('RUN-FULL', 'jeffreys_net_bits', 'sha-test', 18.49, '{}', ?)",
            args![now.clone()],
        ).unwrap();

        let eval_full = compute_control_band_eval(&db, &["RUN-FULL".into()], [0.20, 0.75]).unwrap();
        assert_eq!(eval_full.raw_score, Some(18.49));
        assert_eq!(eval_full.progress, Some(1.0));
        assert_eq!(eval_full.unit.as_deref(), Some("pass_rate"));
        assert_eq!(eval_full.band_ok, Some(false));
        let msg = format_control_band_mismatch(
            "Calibration node",
            "Q6-CALIB",
            eval_full.progress.unwrap(),
            eval_full.unit.as_deref(),
            eval_full.raw_score,
            [0.20, 0.75],
        );
        assert_eq!(
            msg,
            "Calibration node Q6-CALIB observed CONTROL pass_rate 1.000 (raw score 18.490) is outside control_band [0.20, 0.75] (band_ok=false)"
        );

        // 3. Continuous scorer with fixed floor=0, ceiling=100 and raw value=50.0 -> progress_0_to_1 = 0.50 -> band_ok=true.
        raw.execute(
            "INSERT INTO benchmarks (benchmark_id, type, status, current_version, official_scorer, measurement_class, created_at, updated_at) VALUES ('bm-cont', 'continuous', 'active', 'v1', 'bounded_100', 'continuous', ?, ?)",
            args![now.clone(), now.clone()],
        ).unwrap();
        raw.execute(
            "INSERT INTO scorers (benchmark_id, scorer_id, direction, unit, floor_kind, floor, ceiling) VALUES ('bm-cont', 'bounded_100', 'higher', 'pts', 'fixed', 0.0, 100.0)",
            args![],
        ).unwrap();
        raw.execute(
            "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, model, arm, status, created_at) VALUES ('RUN-CONT', 'bm-cont', 'v1', 'm1', 'CONTROL', 'ok', ?)",
            args![now.clone()],
        ).unwrap();
        raw.execute(
            "INSERT INTO run_scores (run_id, scorer_id, plugin_sha256, value, details_json, computed_at) VALUES ('RUN-CONT', 'bounded_100', 'sha-test', 50.0, '{}', ?)",
            args![now],
        ).unwrap();

        let eval_cont = compute_control_band_eval(&db, &["RUN-CONT".into()], [0.20, 0.75]).unwrap();
        assert_eq!(eval_cont.raw_score, Some(50.0));
        assert_eq!(eval_cont.progress, Some(0.5));
        assert_eq!(eval_cont.unit.as_deref(), Some("progress_0_to_1"));
        assert_eq!(eval_cont.band_ok, Some(true));
    }

    #[tokio::test]
    async fn legacy_unattributed_runs_warn_and_bulk_attribution_clears_warning_and_surfaces_on_leaderboard() {
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(LedgerDb::open(&dir.path().join("legacy_attr.db")).unwrap());
        let scorers = std::sync::Arc::new(crate::scorers::ScorerEngine::new(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers"),
        ));
        let svc = crate::service::LedgerService::new(db.clone(), scorers).with_validity_rules(false);
        let raw = db.raw_db();
        let now = Utc::now().to_rfc3339();

        svc.create_benchmark(
            serde_json::from_value(json!({
                "benchmark_id": "bm-q6",
                "type": "spec_fidelity",
                "version": "v1",
                "official_scorer": "overall_pass_rate",
                "official_scorer_direction": "higher"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        svc.create_question(
            serde_json::from_value(json!({
                "question_id": "Q6",
                "title": "Q6 legacy attribution",
                "benchmark_ids": ["bm-q6"]
            }))
            .unwrap(),
        )
        .unwrap();
        svc.create_theory(
            serde_json::from_value(json!({
                "theory_id": "TH-167",
                "name": "Schema First",
                "owner_question_id": "Q6"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        svc.set_question_links(
            "Q6",
            serde_json::from_value(json!({
                "benchmark_ids": ["bm-q6"],
                "theory_ids": ["TH-167"]
            }))
            .unwrap(),
        )
        .unwrap();
        svc.configure_question(
            "Q6",
            serde_json::from_value(json!({
                "benchmark_id": "bm-q6",
                "scorer_id": "overall_pass_rate",
                "baseline": {"arm": "CONTROL", "model": "claude-sonnet-5"}
            }))
            .unwrap(),
            None,
        )
        .unwrap();

        create_plan(
            &db,
            "Q6",
            &serde_json::from_value(json!({
                "playbook": "wave-only",
                "wave": "q6w1",
                "benchmarks": ["bm-q6"],
                "model": "claude-sonnet-5",
                "arms": ["CONTROL", "H1"],
                "n": 3
            }))
            .unwrap(),
            None,
        )
        .unwrap()
        .unwrap();

        // Record 3 CONTROL runs in q6w1.
        for i in 1..=3 {
            svc.record_run(
                serde_json::from_value(json!({
                    "run_id": format!("q6-ctrl-{i}"),
                    "benchmark_id": "bm-q6",
                    "arm": "CONTROL",
                    "model": "claude-sonnet-5",
                    "wave": "q6w1",
                    "status": "ok",
                    "tags": {"question": "Q6", "stage": "scored"},
                    "outcomes": [
                        {"item_id": "i1", "status": "passed"},
                        {"item_id": "i2", "status": "failed"}
                    ]
                }))
                .unwrap(),
            )
            .unwrap();
        }

        // Simulate 3 legacy unattributed non-CONTROL runs (arm="H1", theory_id=NULL) inserted before the guard.
        for i in 1..=3 {
            let rid = format!("q6-h1-{i}");
            raw.execute(
                "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, wave, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
                 VALUES (?, 'bm-q6', 'v1', 'H1', NULL, 'claude-sonnet-5', 'q6w1', 'ok', 100, 1.0, '{\"question\":\"Q6\",\"stage\":\"scored\"}', ?, ?, 0)",
                args![rid.clone(), now.clone(), now.clone()],
            )
            .unwrap();
            for item in ["i1", "i2"] {
                raw.execute(
                    "INSERT INTO outcomes (run_id, item_id, status, split) VALUES (?, ?, 'passed', 'hidden')",
                    args![rid.clone(), item],
                )
                .unwrap();
            }
        }

        // 1. Before attribution & gate: read_plan and next_steps surface BOTH warnings.
        let plan_before = read_plan(&db, "Q6", None).unwrap();
        let w_before = plan_before.warnings.join("\n");
        assert!(
            w_before.contains("3 non-CONTROL run(s) on Q6 have no theory_id (arms: H1)")
                && w_before.contains("set_run_theory"),
            "expected unattributed warning: {w_before}"
        );
        assert!(
            w_before.contains("ungated scored cell(s) on Q6")
                && w_before.contains("(bm-q6, wave=q6w1)")
                && w_before.contains("record_gate"),
            "expected ungated warning: {w_before}"
        );
        let nxt_before = next_steps(&db, "Q6").unwrap();
        assert!(nxt_before["warnings"].to_string().contains("3 non-CONTROL run(s)"));
        assert!(nxt_before["warnings"].to_string().contains("(bm-q6, wave=q6w1)"));

        // 2. Bulk attribute via set_run_theory -> updates all 3 runs in place without mutating outcomes.
        let attr = svc
            .set_run_theory(
                serde_json::from_value(json!({
                    "question_id": "Q6",
                    "arm": "H1",
                    "theory_id": "TH-167"
                }))
                .unwrap(),
                None,
                false,
            )
            .unwrap();
        assert_eq!(attr["ok"], true);
        assert_eq!(attr["updated_count"], 3, "{attr}");

        // Unattributed warning is now gone; ungated warning remains until gate is recorded.
        let plan_mid = read_plan(&db, "Q6", None).unwrap();
        let w_mid = plan_mid.warnings.join("\n");
        assert!(!w_mid.contains("have no theory_id"), "unattributed warning should clear: {w_mid}");
        assert!(w_mid.contains("(bm-q6, wave=q6w1)"), "ungated warning should remain: {w_mid}");

        // 3. Record passing smoke gate -> ungated warning clears too!
        svc.record_gate(
            serde_json::from_value(json!({
                "gate_id": "g-q6w1",
                "benchmark_id": "bm-q6",
                "benchmark_rev": "v1",
                "wave": "q6w1",
                "kind": "smoke",
                "passed": true,
                "run_ids": ["q6-ctrl-1"],
                "model_family": "claude",
                "instrument": "unversioned",
                "task_subset": "all",
                "reason": "smoke passed",
                "evidence_path": "smoke.log"
            }))
            .unwrap(),
        )
        .unwrap();
        let plan_clean = read_plan(&db, "Q6", None).unwrap();
        let w_clean = plan_clean.warnings.join("\n");
        assert!(!w_clean.contains("ungated scored cell"), "ungated warning should clear: {w_clean}");

        // 4. Question leaderboard now shows TH-167 with its 3 attributed runs!
        let lb = svc.question_leaderboard("Q6", "bm-q6", false).await.unwrap();
        let rows = lb["rankings"].as_array().expect("rankings array");
        let th_row = rows.iter().find(|r| r["theory_id"] == "TH-167").expect("TH-167 must appear on leaderboard");
        assert_eq!(th_row["n_treatment"], 3, "{th_row}");
    }
}
