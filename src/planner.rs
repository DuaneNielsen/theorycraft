//! Native per-question experiment planner & tracker (docs/experiment-planner.md).
//!
//! Stores a compact typed DAG per question (`experiment_plans`, `plan_nodes`, `plan_edges`,
//! `plan_run_targets`, `plan_decisions`) and joins run targets live against Theorycraft's
//! `runs` and `gates` tables on every read. The agent owns step completion (`complete_step`).
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use chrono::Utc;
use emcp::db::{Db, Value as DbValue};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

macro_rules! args {
    ($($e:expr),* $(,)?) => { &[$(DbValue::from($e)),*] };
}

use crate::db::LedgerDb;
use crate::models::{GateRecord, LedgerError, LedgerResult};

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

fn is_run_bearing_kind(kind: &str) -> bool {
    matches!(kind, "calibration" | "scored_wave" | "smoke")
}

fn is_retrospective_calibration(kind: &str, spec: &Value) -> bool {
    kind == "calibration" && spec.get("retrospective").and_then(Value::as_bool) == Some(true)
}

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
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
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
    let secs = (Utc::now() - dt.with_timezone(&Utc)).num_seconds().max(0);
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
    /// Built-in playbook: `standard-research-loop-v1` (default), `calibration-only`, `wave-only`, or `custom`.
    #[serde(default = "default_playbook")]
    pub playbook: String,
    /// Optional wave id for the initial wave (default: `<question_id_lower>w1`, e.g. `q6w1`).
    #[serde(default)]
    pub wave: Option<String>,
    /// Benchmarks to schedule run targets on (optional; defaults to the question's linked benchmarks).
    #[serde(default)]
    pub benchmarks: Vec<String>,
    /// Target model (optional; defaults to `question.baseline_model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Arms to schedule (e.g. `["CONTROL", "TH-001"]`). Defaults to `["CONTROL"]`.
    #[serde(default)]
    pub arms: Vec<String>,
    /// Target N per arm for the scored wave (default: 6).
    #[serde(default = "default_wave_n")]
    pub n: i64,
    /// Target N for the calibration CONTROL batch (default: 10).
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
    pub spec: Option<Value>,
    #[serde(default)]
    pub outcome_note: Option<String>,
    /// Optional run targets to add to this step.
    #[serde(default)]
    pub add_run_targets: Vec<RunTargetInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CompleteStepReq {
    /// Summary of what was done and evidence (commit SHA, PREREG/RESULTS paths, theory log IDs).
    pub outcome_note: String,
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
    /// Optional prerequisite node id(s) the new wave depends on (defaults to the current terminal nodes).
    #[serde(default)]
    pub after_nodes: Vec<String>,
    #[serde(default)]
    pub benchmarks: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub arms: Vec<String>,
    #[serde(default = "default_wave_n")]
    pub n: i64,
    #[serde(default)]
    pub instrument: Option<String>,
    #[serde(default)]
    pub task_subset: Option<String>,
    /// Arbitrary additional nodes, edges, or run targets to insert (`nodes` is accepted as an alias for `add_nodes`).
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
    pub gates: GateProgress,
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
    pub title: String,
    pub instructions: Option<String>,
    pub status: String,
    pub spec: Value,
    pub outcome_note: Option<String>,
    pub completed_by: Option<String>,
    pub completed_at: Option<String>,
    pub contributor: Option<String>,
    pub last_activity_at: Option<String>,
    pub freshness: String,
    pub age_hours: Option<f64>,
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
    pub summary: Value,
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
    n: i64,
    instrument: Option<&str>,
    task_subset: Option<&str>,
) -> (Vec<PlanNodeInput>, Vec<PlanEdgeInput>, Vec<RunTargetInput>) {
    let p = wave.to_ascii_uppercase();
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
            spec: Some(json!({})),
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
            spec: Some(json!({"n": n, "arms": arms, "benchmarks": benchmarks})),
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
            spec: Some(json!({"n": n})),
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
            instructions: Some("Inspect question_pooled_lift, theory_rule_advice, confidence, and median cost multiple vs CONTROL (plus BoN-k when >= 1.5x spend).".into()),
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
        let arm_list: Vec<String> = if arms.is_empty() { vec!["CONTROL".into()] } else { arms.to_vec() };
        for bench in benchmarks {
            for arm in &arm_list {
                let tid = if arm.eq_ignore_ascii_case("CONTROL") { None } else { Some(arm.clone()) };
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

fn build_playbook_graph(
    qid: &str,
    req: &CreatePlanReq,
    default_benchmarks: &[String],
    default_model: Option<&str>,
) -> LedgerResult<(Vec<PlanNodeInput>, Vec<PlanEdgeInput>, Vec<RunTargetInput>)> {
    if !VALID_PLAYBOOKS.contains(&req.playbook.as_str()) {
        return Err(LedgerError::BadRequest(format!(
            "unknown playbook '{}'; expected one of: {}",
            req.playbook,
            VALID_PLAYBOOKS.join(", ")
        )));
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
            "Run 10-20 CONTROL runs on baseline_model (or 1 deterministic), verify 20-75% operating band, calibrate cross-family judge if rubric-scored, pick non-parametric engine (hodges_lehmann/cluster_bootstrap), verify log_gap_score, and pre-register delta_min + n_req."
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
            let (wn, we, wt) = build_wave_nodes(qid, &wave, &benches, model, &req.arms, req.n, req.instrument.as_deref(), req.task_subset.as_deref());
            if let Some(first) = wn.first() {
                edges.push(PlanEdgeInput { from_node_id: calib_id, to_node_id: first.node_id.clone(), edge_kind: "blocks".into() });
            }
            nodes.extend(wn);
            edges.extend(we);
            targets.extend(wt);
        }
    } else if req.playbook == "wave-only" {
        let (wn, we, wt) = build_wave_nodes(qid, &wave, &benches, model, &req.arms, req.n, req.instrument.as_deref(), req.task_subset.as_deref());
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

fn insert_nodes_edges_targets(
    db: &Db,
    qid: &str,
    nodes: &[PlanNodeInput],
    edges: &[PlanEdgeInput],
    targets: &[RunTargetInput],
    now: &str,
    actor: Option<&str>,
) -> LedgerResult<()> {
    for n in nodes {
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
            "INSERT INTO plan_nodes (node_id, question_id, wave, kind, title, instructions, status, spec_json, outcome_note, completed_by, completed_at, created_at, updated_at, contributor, last_activity_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?, ?)",
            args![
                n.node_id.clone(),
                qid.to_string(),
                n.wave.clone(),
                n.kind.clone(),
                n.title.clone(),
                n.instructions.clone(),
                status,
                spec_json,
                now.to_string(),
                now.to_string(),
                contributor,
                last_activity_at
            ],
        )?;
    }
    for e in edges {
        db.execute(
            "INSERT INTO plan_edges (question_id, from_node_id, to_node_id, edge_kind) VALUES (?, ?, ?, ?)",
            args![qid.to_string(), e.from_node_id.clone(), e.to_node_id.clone(), e.edge_kind.clone()],
        )?;
    }
    for (idx, t) in targets.iter().enumerate() {
        let tid = t.target_id.clone().unwrap_or_else(|| format!("{}-T{}", t.node_id, idx + 1));
        db.execute(
            "INSERT INTO plan_run_targets (target_id, node_id, benchmark_id, benchmark_rev, model, arm, theory_id, stage, instrument, task_subset, target_n, requires_smoke_gate, requires_canary_gate)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            args![
                tid,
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
                if t.requires_canary_gate { 1i64 } else { 0i64 }
            ],
        )?;
    }
    Ok(())
}

pub fn create_plan(ledger_db: &LedgerDb, qid: &str, req: &CreatePlanReq, actor: Option<&str>) -> LedgerResult<PlanView> {
    let _q = ledger_db
        .get_question(qid)?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {qid}")))?;
    let linked_benches = ledger_db.list_question_benchmarks(qid)?;
    let (baseline, _) = ledger_db.question_config(qid)?;
    let baseline_model = baseline.map(|b| b.model);
    let db = ledger_db.raw_db();
    let existing = db.query_optional("SELECT question_id FROM experiment_plans WHERE question_id = ?", args![qid.to_string()])?;
    if existing.is_some() {
        if !req.replace {
            return Err(LedgerError::Conflict(format!("experiment plan already exists for question {qid}")));
        }
        // Cleanly replace prior plan rows for this question.
        db.execute("DELETE FROM plan_run_targets WHERE node_id IN (SELECT node_id FROM plan_nodes WHERE question_id = ?)", args![qid.to_string()])?;
        db.execute("DELETE FROM plan_decisions WHERE question_id = ?", args![qid.to_string()])?;
        db.execute("DELETE FROM plan_edges WHERE question_id = ?", args![qid.to_string()])?;
        db.execute("DELETE FROM plan_nodes WHERE question_id = ?", args![qid.to_string()])?;
        db.execute("DELETE FROM experiment_plans WHERE question_id = ?", args![qid.to_string()])?;
    }

    let (nodes, edges, targets) = build_playbook_graph(qid, req, &linked_benches, baseline_model.as_deref())?;
    let now = now_iso();
    db.execute(
        "INSERT INTO experiment_plans (question_id, playbook, status, revision, created_by, created_at, updated_at)
         VALUES (?, ?, 'active', 1, ?, ?, ?)",
        args![qid.to_string(), req.playbook.clone(), actor.map(String::from), now.clone(), now.clone()],
    )?;
    insert_nodes_edges_targets(db, qid, &nodes, &edges, &targets, &now, actor)?;
    read_plan(ledger_db, qid, None)
}

fn compute_target_progress(db: &Db, all_gates: &[GateRecord], t: &RunTargetInput, wave: Option<&str>) -> LedgerResult<(ObservedRuns, GateProgress, bool)> {
    let rows = db.query(
        "SELECT run_id, status, timed_out, wave, benchmark_rev, tags_json
         FROM runs
         WHERE benchmark_id = ? AND model = ? AND arm = ?",
        args![t.benchmark_id.clone(), t.model.clone(), t.arm.clone()],
    )?;
    let mut ok = 0i64;
    let mut running = 0i64;
    let mut failed = 0i64;
    let mut timed_out = 0i64;
    let mut invalidated = 0i64;
    let mut run_ids = Vec::new();
    for r in rows {
        let r_wave: Option<String> = r.get("wave")?;
        if let Some(w) = wave {
            if r_wave.as_deref() != Some(w) {
                continue;
            }
        }
        if let Some(ref want_rev) = t.benchmark_rev {
            let r_rev: String = r.get("benchmark_rev")?;
            if &r_rev != want_rev {
                continue;
            }
        }
        let tags_raw: Option<String> = r.get("tags_json")?;
        let tags: Value = tags_raw.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| json!({}));
        let r_stage = tags.get("stage").and_then(Value::as_str).unwrap_or("scored");
        if t.stage == "smoke" && r_stage != "smoke" {
            continue;
        }
        if t.stage == "pilot" && r_stage != "pilot" {
            continue;
        }
        if t.stage == "scored" && (r_stage == "pilot" || r_stage == "screener") {
            continue;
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
        let status: String = r.get("status")?;
        let to_flag: i64 = r.get("timed_out")?;
        let run_id: String = r.get("run_id")?;
        match status.as_str() {
            "ok" => {
                ok += 1;
                if to_flag != 0 {
                    timed_out += 1;
                }
                run_ids.push(run_id);
            }
            "running" => running += 1,
            "failed" => failed += 1,
            "invalid" => invalidated += 1,
            _ => {}
        }
    }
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

    let smoke = gate_status("smoke", t.requires_smoke_gate);
    let canary = gate_status("canary", t.requires_canary_gate);
    let gates_ok = (!t.requires_smoke_gate || smoke == "passed") && (!t.requires_canary_gate || canary == "passed");
    let ready = remaining == 0 && gates_ok;

    Ok((
        ObservedRuns { ok, running, failed, timed_out, invalidated, remaining, run_ids },
        GateProgress { smoke, canary },
        ready,
    ))
}

pub fn read_plan(ledger_db: &LedgerDb, qid: &str, wave_filter: Option<&str>) -> LedgerResult<PlanView> {
    let db = ledger_db.raw_db();
    let plan_row = db
        .query_optional(
            "SELECT question_id, playbook, status, revision, created_by, created_at, updated_at
             FROM experiment_plans WHERE question_id = ?",
            args![qid.to_string()],
        )?
        .ok_or_else(|| LedgerError::NotFound(format!("no experiment plan for question {qid}")))?;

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
        "SELECT node_id, question_id, wave, kind, title, instructions, status, spec_json, outcome_note, completed_by, completed_at, contributor, last_activity_at, updated_at
         FROM plan_nodes WHERE question_id = ? ORDER BY created_at ASC, node_id ASC",
        args![qid.to_string()],
    )?;
    let mut status_by_id: HashMap<String, String> = HashMap::new();
    let mut raw_nodes = Vec::new();
    for nr in node_rows {
        let nid: String = nr.get("node_id")?;
        let st: String = nr.get("status")?;
        status_by_id.insert(nid.clone(), st.clone());
        let last_act: Option<String> = nr.get::<Option<String>>("last_activity_at")?.or(nr.get::<Option<String>>("updated_at")?);
        raw_nodes.push((
            nid,
            nr.get::<Option<String>>("wave")?,
            nr.get::<String>("kind")?,
            nr.get::<String>("title")?,
            nr.get::<Option<String>>("instructions")?,
            st,
            nr.get::<String>("spec_json")?,
            nr.get::<Option<String>>("outcome_note")?,
            nr.get::<Option<String>>("completed_by")?,
            nr.get::<Option<String>>("completed_at")?,
            nr.get::<Option<String>>("contributor")?,
            last_act,
        ));
    }

    let mut nodes = Vec::new();
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut ready_ids = Vec::new();
    let all_gates = ledger_db.list_gates()?;
    for (nid, wave, kind, title, instructions, status, spec_raw, outcome_note, completed_by, completed_at, contributor, last_activity_at) in raw_nodes {
        if let Some(wf) = wave_filter {
            if wave.as_deref() != Some(wf) {
                continue;
            }
        }
        let target_rows = db.query(
            "SELECT target_id, node_id, benchmark_id, benchmark_rev, model, arm, theory_id, stage, instrument, task_subset, target_n, requires_smoke_gate, requires_canary_gate
             FROM plan_run_targets WHERE node_id = ? ORDER BY target_id ASC",
            args![nid.clone()],
        )?;
        let mut run_targets = Vec::new();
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
            let (observed, gates, ready_to_complete) = compute_target_progress(db, &all_gates, &input, wave.as_deref())?;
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
                observed,
                gates,
                ready_to_complete,
            });
        }

        let spec: Value = serde_json::from_str(&spec_raw).unwrap_or_else(|_| json!({}));
        let depends_on = deps_by_node.get(&nid).cloned().unwrap_or_default();
        let open_decisions = open_dec_by_node.get(&nid).cloned().unwrap_or_default();
        let prereqs_met = depends_on
            .iter()
            .all(|d| matches!(status_by_id.get(d).map(String::as_str), Some("done" | "skipped")));
        let retrospective_calib = is_retrospective_calibration(&kind, &spec);
        let all_targets_ok = if is_run_bearing_kind(&kind) && run_targets.is_empty() {
            retrospective_calib
        } else {
            run_targets.iter().all(|t| t.ready_to_complete)
        };
        let active_status = matches!(status.as_str(), "pending" | "in_progress");
        let ready_to_complete = active_status && prereqs_met && open_decisions.is_empty() && all_targets_ok;
        let ready = open_decisions.is_empty()
            && ((status == "pending" && prereqs_met)
                || (status == "in_progress"
                    && prereqs_met
                    && ((!run_targets.is_empty() && all_targets_ok) || retrospective_calib)));
        if ready {
            ready_ids.push(nid.clone());
        }
        *counts.entry(status.clone()).or_insert(0) += 1;

        let (freshness, age_hours) = compute_freshness(last_activity_at.as_deref());
        nodes.push(PlanNodeView {
            node_id: nid,
            question_id: qid.to_string(),
            wave,
            kind,
            title,
            instructions,
            status,
            spec,
            outcome_note,
            completed_by,
            completed_at,
            contributor,
            last_activity_at,
            freshness,
            age_hours,
            depends_on,
            run_targets,
            open_decisions,
            ready_to_complete,
            ready,
        });
    }

    let open_decision_count = decisions.iter().filter(|d| d.status == "open").count();
    let summary = json!({
        "total_nodes": nodes.len(),
        "by_status": counts,
        "ready_nodes": ready_ids,
        "open_decisions": open_decision_count,
    });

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
        summary,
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
        "summary": plan.summary,
    }))
}

pub fn update_step(
    ledger_db: &LedgerDb,
    qid: &str,
    node_id: &str,
    req: &UpdateStepReq,
    actor: Option<&str>,
) -> LedgerResult<Value> {
    let db = ledger_db.raw_db();
    let row = db
        .query_optional(
            "SELECT status, title, instructions, spec_json, outcome_note, contributor FROM plan_nodes WHERE question_id = ? AND node_id = ?",
            args![qid.to_string(), node_id.to_string()],
        )?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown plan node {node_id} on {qid}")))?;

    let contributor: Option<String> = row.get("contributor")?;
    let owner = match contributor {
        Some(c) if !c.trim().is_empty() => Some(c),
        _ => db
            .query_optional(
                "SELECT created_by FROM experiment_plans WHERE question_id = ?",
                args![qid.to_string()],
            )?
            .and_then(|r| r.get::<Option<String>>("created_by").ok().flatten()),
    };
    if let (Some(who), Some(step_owner)) = (actor, owner.as_deref()) {
        if step_owner != who {
            return Ok(crate::models::refused(
                "not_step_owner",
                format!("{node_id} belongs to {step_owner}; only its contributor may modify or cancel it"),
                json!({"node_id": node_id, "contributor": step_owner, "caller": who}),
            ));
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
    db.execute("UPDATE experiment_plans SET updated_at = ? WHERE question_id = ?", args![now, qid.to_string()])?;
    let plan = read_plan(ledger_db, qid, None)?;
    let node = plan
        .nodes
        .into_iter()
        .find(|n| n.node_id == node_id)
        .ok_or_else(|| LedgerError::NotFound(format!("unknown plan node {node_id}")))?;
    Ok(serde_json::to_value(node)?)
}

pub fn complete_step(
    ledger_db: &LedgerDb,
    qid: &str,
    node_id: &str,
    req: &CompleteStepReq,
    actor: Option<&str>,
) -> LedgerResult<Value> {
    if req.outcome_note.trim().is_empty() {
        return Err(LedgerError::BadRequest("outcome_note must be non-empty".into()));
    }
    let plan = read_plan(ledger_db, qid, None)?;
    let node = plan
        .nodes
        .iter()
        .find(|n| n.node_id == node_id)
        .ok_or_else(|| LedgerError::NotFound(format!("unknown plan node {node_id} on {qid}")))?;

    let status_by_id: HashMap<&str, &str> = plan.nodes.iter().map(|n| (n.node_id.as_str(), n.status.as_str())).collect();
    let mut unmet = Vec::new();
    let unmet_deps: Vec<&str> = node
        .depends_on
        .iter()
        .filter(|d| !matches!(status_by_id.get(d.as_str()).copied(), Some("done" | "skipped")))
        .map(String::as_str)
        .collect();
    if !unmet_deps.is_empty() {
        unmet.push(format!("upstream dependencies not satisfied: {}", unmet_deps.join(", ")));
    }
    if !node.open_decisions.is_empty() {
        unmet.push(format!("open decisions blocking node: {}", node.open_decisions.join(", ")));
    }
    if is_run_bearing_kind(&node.kind) && node.run_targets.is_empty() && !is_retrospective_calibration(&node.kind, &node.spec) {
        if node.kind == "calibration" {
            unmet.push(format!(
                "calibration node {} has 0 run_targets; schedule CONTROL run_targets or set spec.retrospective=true",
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
        if t.requires_smoke_gate && t.gates.smoke != "passed" {
            unmet.push(format!("{} {}: smoke gate is {}", t.benchmark_id, t.arm, t.gates.smoke));
        }
        if t.requires_canary_gate && t.gates.canary != "passed" {
            unmet.push(format!("{} {}: canary gate is {}", t.benchmark_id, t.arm, t.gates.canary));
        }
    }

    if !unmet.is_empty() {
        if !req.force {
            return Ok(json!({
                "ok": false,
                "applied": false,
                "code": "guardrail_failed",
                "reason": format!("Step {node_id} has unmet completion guardrails; satisfy them or pass force=true with override_reason."),
                "unmet": unmet,
            }));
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
    let now = now_iso();
    let db = ledger_db.raw_db();
    db.execute(
        "UPDATE plan_nodes SET status = 'done', outcome_note = ?, completed_by = ?, completed_at = ?, updated_at = ?
         WHERE question_id = ? AND node_id = ?",
        args![final_note, actor.map(String::from), now.clone(), now.clone(), qid.to_string(), node_id.to_string()],
    )?;
    db.execute("UPDATE experiment_plans SET updated_at = ? WHERE question_id = ?", args![now, qid.to_string()])?;

    let updated = read_plan(ledger_db, qid, None)?;
    Ok(json!({
        "ok": true,
        "applied": true,
        "node_id": node_id,
        "status": "done",
        "ready_nodes": updated.summary["ready_nodes"],
    }))
}

pub fn amend_plan(
    ledger_db: &LedgerDb,
    qid: &str,
    req: &AmendPlanReq,
    actor: Option<&str>,
) -> LedgerResult<(PlanView, Vec<String>)> {
    if req.reason.trim().is_empty() && req.add_nodes.is_empty() && req.add_wave.is_none() {
        return Err(LedgerError::BadRequest("amendment reason must be non-empty".into()));
    }
    let existing = read_plan(ledger_db, qid, None)?;
    let _q = ledger_db
        .get_question(qid)?
        .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {qid}")))?;
    let linked_benches = ledger_db.list_question_benchmarks(qid)?;
    let (baseline, _) = ledger_db.question_config(qid)?;
    let baseline_model = baseline.map(|b| b.model);

    let mut new_nodes = req.add_nodes.clone();
    let mut new_edges = req.add_edges.clone();
    let mut new_targets = req.add_run_targets.clone();

    if let Some(ref wave) = req.add_wave {
        let benches = if req.benchmarks.is_empty() { linked_benches } else { req.benchmarks.clone() };
        let model = req.model.as_deref().or(baseline_model.as_deref());
        let (wn, we, wt) = build_wave_nodes(qid, wave, &benches, model, &req.arms, req.n, req.instrument.as_deref(), req.task_subset.as_deref());
        if let Some(first) = wn.first() {
            let parents: Vec<String> = if !req.after_nodes.is_empty() {
                req.after_nodes.clone()
            } else {
                // Attach after current terminal nodes (nodes with no outgoing edges).
                let has_out: HashSet<&str> = existing.edges.iter().map(|e| e.from_node_id.as_str()).collect();
                existing.nodes.iter().filter(|n| !has_out.contains(n.node_id.as_str())).map(|n| n.node_id.clone()).collect()
            };
            for p in parents {
                new_edges.push(PlanEdgeInput {
                    from_node_id: p,
                    to_node_id: first.node_id.clone(),
                    edge_kind: "blocks".into(),
                });
            }
        }
        new_nodes.extend(wn);
        new_edges.extend(we);
        new_targets.extend(wt);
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
    let db = ledger_db.raw_db();
    insert_nodes_edges_targets(db, qid, &new_nodes, &new_edges, &new_targets, &now, actor)?;
    db.execute(
        "UPDATE experiment_plans SET revision = revision + 1, updated_at = ? WHERE question_id = ?",
        args![now, qid.to_string()],
    )?;
    let updated = read_plan(ledger_db, qid, None)?;
    Ok((updated, added_ids))
}

pub fn raise_decision(ledger_db: &LedgerDb, qid: &str, req: &RaiseDecisionReq) -> LedgerResult<PlanDecisionView> {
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
    let plan = read_plan(ledger_db, qid, None)?;
    plan.decisions
        .into_iter()
        .find(|d| d.decision_id == req.decision_id)
        .ok_or_else(|| LedgerError::NotFound(format!("unknown decision {}", req.decision_id)))
}

pub fn answer_decision(
    ledger_db: &LedgerDb,
    qid: &str,
    decision_id: &str,
    req: &AnswerDecisionReq,
    actor: Option<&str>,
) -> LedgerResult<PlanDecisionView> {
    let db = ledger_db.raw_db();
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
    let plan = read_plan(ledger_db, qid, None)?;
    plan.decisions
        .into_iter()
        .find(|d| d.decision_id == decision_id)
        .ok_or_else(|| LedgerError::NotFound(format!("unknown decision {decision_id}")))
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
         JOIN plan_nodes n ON n.node_id = t.node_id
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
mod tests {
    use super::*;
    use crate::models::{GateRecord, QuestionRecord};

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
        };
        let plan = create_plan(&db, "Q99", &req, Some("alice")).unwrap();
        assert_eq!(plan.nodes.len(), 11);
        assert_eq!(plan.summary["ready_nodes"], json!(["Q99-FRAME"]));

        // Complete FRAME -> CALIB becomes ready.
        let r = complete_step(&db, "Q99", "Q99-FRAME", &CompleteStepReq { outcome_note: "framed".into(), force: false, override_reason: None }, Some("alice")).unwrap();
        assert_eq!(r["ok"], json!(true));
        assert_eq!(r["ready_nodes"], json!(["Q99-CALIB"]));

        // Attempting to complete CALIB before CONTROL run exists triggers guardrail_failed.
        let blocked = complete_step(&db, "Q99", "Q99-CALIB", &CompleteStepReq { outcome_note: "premature".into(), force: false, override_reason: None }, Some("alice")).unwrap();
        assert_eq!(blocked["code"], json!("guardrail_failed"));

        // Insert a CONTROL run directly into runs and verify CALIB becomes ready_to_complete and completes cleanly.
        db.raw_db()
            .execute(
                "INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, theory_id, model, status, tokens, agent_time_s, tags_json, created_at, completed_at, timed_out)
                 VALUES ('RUN-TOY-1', 'toy-add', 'v1', 'CONTROL', NULL, 'toy-model', 'ok', 10, 0.1, '{\"stage\":\"scored\",\"task_subset\":\"all\"}', ?, ?, 0)",
                args![now_iso(), now_iso()],
            )
            .unwrap();
        let after = read_plan(&db, "Q99", None).unwrap();
        let calib = after.nodes.iter().find(|n| n.node_id == "Q99-CALIB").unwrap();
        assert!(calib.ready_to_complete);
        let ok = complete_step(&db, "Q99", "Q99-CALIB", &CompleteStepReq { outcome_note: "calibrated".into(), force: false, override_reason: None }, Some("alice")).unwrap();
        assert_eq!(ok["ok"], json!(true));

        // Decisions block and unblock nodes.
        let dec = raise_decision(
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
        .unwrap();
        assert_eq!(dec.status, "open");
        let ans = answer_decision(&db, "Q99", "Q99-DEC-1", &AnswerDecisionReq { answer_key: "go".into(), answer_note: Some("approved".into()) }, Some("alice")).unwrap();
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
            n: 6,
            calibration_n: 10,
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
        };
        let plan = create_plan(&db, "Q6", &req, Some("alice")).unwrap();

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
            &CompleteStepReq { outcome_note: "Framed Q6 with subjects_tbd=true".into(), force: false, override_reason: None },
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

        // Attempting to complete non-retrospective CALIB with 0 run_targets is refused with guardrail_failed.
        let blocked = complete_step(
            &db,
            "Q6",
            "Q6-CALIB",
            &CompleteStepReq { outcome_note: "trying to skip calibration".into(), force: false, override_reason: None },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(blocked["ok"], json!(false));
        assert_eq!(blocked["code"], json!("guardrail_failed"));

        // Mark CALIB as retrospective via update_step with source_benchmarks & source_run_ids.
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
        .unwrap();
        assert_eq!(updated["spec"]["retrospective"], json!(true));
        assert_eq!(updated["spec"]["source_benchmarks"], json!(["fcs-207"]));
        assert_eq!(updated["spec"]["source_run_ids"], json!(["RUN-FCS-1", "RUN-FCS-2"]));
        assert_eq!(updated["spec"]["control_band"], json!([0.20, 0.75]));
        assert_eq!(updated["ready"], json!(true));
        assert_eq!(updated["ready_to_complete"], json!(true));

        // Now complete_step succeeds cleanly with retrospective evidence.
        let ok = complete_step(
            &db,
            "Q6",
            "Q6-CALIB",
            &CompleteStepReq {
                outcome_note: "Retrospective calibration from fcs-207 runs RUN-FCS-1..2".into(),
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
    fn retrospective_calibration_via_create_plan_waits_for_upstream_frame() {
        let db = LedgerDb::open_in_memory().unwrap();
        let q = QuestionRecord {
            question_id: "Q7".into(),
            title: "Q7 retrospective calibration".into(),
            question: "Does retrospective calibration respect upstream dependencies?".into(),
            status: "open".into(),
            created_at: now_iso(),
        };
        db.upsert_question(&q).unwrap();

        let req = CreatePlanReq {
            playbook: "calibration-only".into(),
            wave: None,
            benchmarks: vec!["fcs-207".into()],
            model: Some("claude-sonnet".into()),
            arms: vec![],
            n: 6,
            calibration_n: 10,
            instrument: None,
            task_subset: None,
            retrospective_calibration: true,
            source_benchmarks: vec!["fcs-207".into()],
            source_run_ids: vec![],
            subjects_tbd: false,
            nodes: vec![],
            edges: vec![],
            run_targets: vec![],
            replace: false,
        };
        let plan = create_plan(&db, "Q7", &req, Some("alice")).unwrap();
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
            &CompleteStepReq { outcome_note: "too early".into(), force: false, override_reason: None },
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
            &CompleteStepReq { outcome_note: "framed".into(), force: false, override_reason: None },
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
            &CompleteStepReq { outcome_note: "retrospective calibration complete".into(), force: false, override_reason: None },
            Some("alice"),
        )
        .unwrap();
        assert_eq!(done["ok"], json!(true));
    }
}
