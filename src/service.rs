use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use emcp::paging::{ListSpec, PageOrder, PageWindow, PagedList};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::builds::{item_count, read_items};
use crate::db::{now_iso8601, LedgerDb};
use crate::models::{log_author, refused, CachedScore, CertifyRunReq, ListRunsReq, ConfigureQuestionReq, RunProvenance, StatusLogReq, SubmitRunReq, SubmitTheoryReq};
use crate::models::{canonical_run_status, canonical_theory_status, InvalidateRunsReq, SetControlTypeReq, SetDeltaMinReq, SetInferenceEngineReq, SetMeasurementClassReq, RUN_STATUSES, THEORY_STATUSES};
use crate::models::{
    AttachTheoryLogReq, BenchmarkRanking, BenchmarkRecord, CompleteRunReq, CreateBenchmarkReq,
    CreateBenchmarkVersionReq, CreateTheoryReq, LedgerError, LedgerResult, OutcomeRecord,
    RankedTheoryRow, RecordRunReq, RegisterScorerReq, RunRecord, ScorerRecord,
    SetBenchmarkStatusReq, SetOfficialScorerReq, SseEvent, TheoryLogRecord, TheoryRecord,
    SetRunEvidenceReq, SetRunTheoryReq, UpdateRunStatusReq, CodeRef, ReanalysisRecord, RecordReanalysisReq,
};
use crate::github::{code_path_ok, code_url, host_matches, parse_repo_with, path_ok, CodeHost, NamedCodeHost, RepoRef, Unchecked};
use crate::plan_brief;
use crate::scorers::ScorerEngine;
use crate::stats::{compute_ci90, compute_priors, mean, median, r4, sample_var, variance_band};

/// Why set_theory_benchmarks / create_theory.relevant_benchmarks no longer change anything.
pub const RELEVANT_BENCHMARKS_RETIRED: &str = "relevant_benchmarks is retired: a theory's benchmarks are its questions' benchmark_ids; \
link or unlink benchmarks on the question (PUT /api/v1/questions/{id}/links)";

// The enclosing benchmark loop already selects its current revision.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CellGroup {
    pub(crate) family: String,
    pub(crate) instrument: String,
    pub(crate) task_subset: String,
}

impl CellGroup {
    pub(crate) fn for_run(r: &RunRecord, versioned: bool) -> Self {
        let tag = |name: &str, default: &str| {
            r.tags[name].as_str().filter(|s| versioned && !s.trim().is_empty()).unwrap_or(default).to_owned()
        };
        Self {
            family: crate::advice::model_family(&r.model),
            instrument: tag("instrument", "unversioned"),
            task_subset: tag("task_subset", "all"),
        }
    }
}

pub(crate) fn excluded_stage(r: &RunRecord, smoke_counts: bool) -> Option<&str> {
    match r.tags["stage"].as_str()? {
        stage @ ("screener" | "pilot") => Some(stage),
        "smoke" if !smoke_counts => Some("smoke"),
        _ => None,
    }
}

pub(crate) struct ValidityRules {
    gates: Vec<crate::models::GateRecord>,
    legacy_waves: BTreeSet<(String, String, String, CellGroup)>,
    mechanism_runs: BTreeSet<String>,
    theory_id: String,
    tool_mediated: bool,
}

impl ValidityRules {
    pub(crate) fn legacy(&self, r: &RunRecord) -> bool {
        r.created_at.as_str() < "2026-12-08" || r.wave.as_ref().is_some_and(|w|
            self.legacy_waves.contains(&(r.benchmark_id.clone(), r.benchmark_rev.clone(), w.clone(), CellGroup::for_run(r, true))))
    }

    /// A gate record whose scope covers this run, passed or not.
    fn scope_covers(&self, g: &crate::models::GateRecord, r: &RunRecord, group: &CellGroup) -> bool {
        g.benchmark_id == r.benchmark_id
            && g.theory_id.as_ref().is_none_or(|t| t == &self.theory_id)
            && g.instrument.as_deref().unwrap_or("unversioned") == group.instrument
            && g.task_subset.as_deref().unwrap_or("all") == group.task_subset
            && g.benchmark_rev.as_ref().is_none_or(|v| v == &r.benchmark_rev)
            && g.model_family.as_ref().is_none_or(|f| f == &group.family)
            && match &g.wave {
                Some(w) => r.wave.as_ref() == Some(w),
                None => g.run_ids.contains(&r.run_id),
            }
    }

    /// The gate kinds a run still needs (smoke, then canary for a tool_mediated theory), with the ids of gates in
    /// its scope that were recorded as not passed. Empty kinds: the run is covered.
    pub(crate) fn missing(&self, r: &RunRecord) -> (Vec<&'static str>, Vec<String>) {
        if self.legacy(r) { return (Vec::new(), Vec::new()); }
        let group = CellGroup::for_run(r, true);
        let (mut smoke, mut canary, mut failed) = (false, false, Vec::new());
        for g in self.gates.iter().filter(|g| self.scope_covers(g, r, &group)) {
            if g.passed {
                smoke |= g.kind == "smoke";
                canary |= g.kind == "canary";
            } else {
                failed.push(g.gate_id.clone());
            }
        }
        let mut kinds = Vec::new();
        if !smoke { kinds.push("smoke"); }
        if self.tool_mediated && !canary { kinds.push("canary"); }
        (kinds, failed)
    }

    pub(crate) fn covers(&self, r: &RunRecord) -> bool {
        self.missing(r).0.is_empty()
    }

    /// Explain an ungated cell from its runs before select_interleaved. Only post-cutoff treatments can be
    /// dropped; for each one with an interleaved control, the treatment needs covering, and so do its paired controls
    /// when none of them is covered. Each needed gate is a scope covers() accepts, grouped by wave (or, for runs
    /// without a wave, by the cited run ids with this theory).
    fn ungated_detail(&self, arm: &Scored, ctrl: &Scored, unmatched: &[String]) -> crate::advice::UngatedDetail {
        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        struct Scope { benchmark_id: String, benchmark_rev: String, group: CellGroup, wave: Option<String> }
        let mut scopes = BTreeMap::<Scope, (BTreeSet<&'static str>, BTreeSet<String>, BTreeSet<String>)>::new();
        let mut need = |r: &RunRecord| {
            let (kinds, failed) = self.missing(r);
            if kinds.is_empty() { return; }
            let scope = Scope {
                benchmark_id: r.benchmark_id.clone(), benchmark_rev: r.benchmark_rev.clone(), group: CellGroup::for_run(r, true),
                wave: r.wave.clone().filter(|w| !w.trim().is_empty()),
            };
            let entry = scopes.entry(scope).or_default();
            entry.0.extend(kinds);
            entry.1.insert(r.run_id.clone());
            entry.2.extend(failed);
        };
        for (t, _) in arm {
            if predates_interleaving(t) || unmatched.contains(&t.run_id) { continue; }
            let paired: Vec<&RunRecord> = ctrl.iter().map(|(c, _)| c).filter(|c| interleaves(t, c)).collect();
            need(t);
            if !paired.iter().any(|c| self.covers(c)) {
                for c in paired { need(c); }
            }
        }
        let mut reasons = Vec::new();
        let mut needed_gates = Vec::new();
        for (scope, (kinds, run_ids, failed)) in &scopes {
            let what = match (kinds.contains("smoke"), kinds.contains("canary")) {
                (true, true) => "no passed smoke gate and no passed canary gate (the theory is tool_mediated)",
                (false, true) => "no passed canary gate (the theory is tool_mediated: a passed smoke gate covers it, the canary is missing)",
                _ => "no passed smoke gate",
            };
            let target = match &scope.wave {
                Some(w) => format!("wave {w}"),
                None => format!("runs {} of theory {}", run_ids.iter().cloned().collect::<Vec<_>>().join(", "), self.theory_id),
            };
            let mut reason = format!("{what} for {target} (benchmark {}, rev {}, family {}, instrument {}, subset {})",
                scope.benchmark_id, scope.benchmark_rev, scope.group.family, scope.group.instrument, scope.group.task_subset);
            if !failed.is_empty() {
                let ids: Vec<_> = failed.iter().cloned().collect();
                reason.push_str(&format!("; recorded but not passed: {}", ids.join(", ")));
            }
            reasons.push(reason);
            for kind in ["smoke", "canary"].into_iter().filter(|k| kinds.contains(k)) {
                let mut gate = json!({"kind": kind, "benchmark_id": scope.benchmark_id, "benchmark_rev": scope.benchmark_rev,
                    "model_family": scope.group.family, "instrument": scope.group.instrument, "task_subset": scope.group.task_subset});
                match &scope.wave {
                    Some(w) => gate["wave"] = json!(w),
                    None => {
                        gate["run_ids"] = json!(run_ids);
                        gate["theory_id"] = json!(self.theory_id);
                    }
                }
                needed_gates.push(gate);
            }
        }
        if reasons.is_empty() {
            reasons.push("no treatment run has a covered interleaved control".to_owned());
        }
        if !unmatched.is_empty() {
            reasons.push(format!("{} treatment run(s) have no interleaved control (see no_interleaved_control); a gate does not change that",
                unmatched.len()));
        }
        crate::advice::UngatedDetail { n_control: ctrl.len(), n_treatment: arm.len(), reason: reasons.join("; "), needed_gates }
    }
}

type Scored = Vec<(RunRecord, f64)>;

fn interleaves(treatment: &RunRecord, control: &RunRecord) -> bool {
    if let Some(id) = &treatment.paired_control_run_id {
        if id != &control.run_id { return false; }
        let parse = chrono::DateTime::parse_from_rfc3339;
        return match (parse(&treatment.created_at), parse(&control.created_at)) {
            (Ok(t), Ok(c)) => (t - c).abs() <= chrono::Duration::hours(6),
            _ => false,
        };
    }
    treatment.wave.as_ref().is_some_and(|w| !w.trim().is_empty() && Some(w) == control.wave.as_ref())
}

fn predates_interleaving(run: &RunRecord) -> bool {
    // Epoch seconds for 2026-12-08T00:00:00Z. Compare instants so timezone offsets work too.
    const CUTOFF: i64 = 1_796_688_000;
    chrono::DateTime::parse_from_rfc3339(&run.created_at).is_ok_and(|at| at.timestamp() < CUTOFF)
}

/// Select controls per treatment. Apply gates to those same comparisons so that the two
/// covered halves of different launches cannot be combined into a counted cell.
fn select_interleaved(arm: &mut Scored, ctrl: &mut Scored, rules: &ValidityRules)
    -> (crate::advice::Interleaving, Vec<String>)
{
    use crate::advice::Interleaving;
    let mut used = BTreeSet::new();
    let mut unmatched = Vec::new();
    let mut reused = false;
    let mut had_match = false;
    arm.retain(|(t, _)| {
        let historical = predates_interleaving(t);
        let treatment_covered = historical || rules.covers(t);
        let mut matched = false;
        let mut covered = false;
        for (c, _) in ctrl.iter() {
            let paired = interleaves(t, c);
            matched |= paired;
            // The historical baseline also includes controls recorded later in ungated waves.
            if treatment_covered && (historical || (paired && rules.covers(c))) {
                used.insert(c.run_id.clone());
                covered = true;
                reused |= !paired;
            }
        }
        had_match |= matched;
        if !historical && !matched {
            unmatched.push(t.run_id.clone());
        }
        // Historical treatments without any controls still form a NEEDS_RUNS cell.
        if historical && ctrl.is_empty() { return treatment_covered; }
        covered
    });
    ctrl.retain(|(c, _)| used.contains(&c.run_id));
    let decision = if reused { Interleaving::LegacyReused } else if had_match {
        Interleaving::Matched
    } else { Interleaving::Missing };
    (decision, unmatched)
}

fn has_scored_pair(cell: &Value) -> bool {
    cell["n_treatment"].as_u64().unwrap_or(0) > 0 && cell["n_control"].as_u64().unwrap_or(0) > 0
}

fn beats_control(cell: &Value) -> bool {
    cell["delta_signed"].as_f64().is_some_and(|delta| delta > 0.0)
}

/// What a benchmark's measurement is, and so which scorers may be its official one.
pub const MEASUREMENT_CLASSES: &[(&str, &[&str])] = &[
    ("binary_battery", &["jeffreys_net_bits"]),
    ("continuous", &["speedup_eval", "bpb_weighted_eval", "log_gap_score", "lit_discovery_eval", "theories_extracted"]),
    ("judge_rubric", &["lit_discovery_eval"]),
];

fn check_class_value(class: &str) -> LedgerResult<&'static [&'static str]> {
    MEASUREMENT_CLASSES.iter().find(|(c, _)| *c == class).map(|(_, s)| *s).ok_or_else(|| {
        LedgerError::BadRequest(format!("measurement_class must be one of binary_battery, continuous, judge_rubric (got {class})"))
    })
}

pub fn check_class_fit(class: &str, scorer: &str) -> LedgerResult<()> {
    let allowed = check_class_value(class)?;
    if allowed.contains(&scorer) {
        return Ok(());
    }
    Err(LedgerError::BadRequest(format!("{scorer} cannot be the official scorer of a {class} benchmark")))
}

/// Linear-interpolated quantile of an ascending slice.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() { return 0.0; }
    let pos = q * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

/// What a benchmark's baseline CONTROL runs look like: spread, crash tail, multimodality hint, headroom.
/// `vals` ascending. A crash is a control below the Tukey low fence (Q1 - 1.5 IQR); the multimodality hint fires when
/// the largest gap between neighbouring controls exceeds twice the IQR. Headroom is the attainable ceiling of the
/// scorer minus the control mean (null when the scorer has no known ceiling).
fn control_profile(
    vals: &[f64],
    scorer_id: &str,
    direction: &str,
    control_mean: f64,
    priors: &std::collections::BTreeMap<String, crate::models::ItemPrior>,
    ctrl_runs: &[crate::models::RunWithOutcomes],
    sd: f64,
    delta_min: Option<f64>,
) -> Value {
    let (q1, q3) = (quantile(vals, 0.25), quantile(vals, 0.75));
    let iqr = q3 - q1;
    let fence = q1 - 1.5 * iqr;
    let crashes = vals.iter().filter(|v| **v < fence - 1e-12).count();
    let largest_gap = vals.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
    let ceiling = match scorer_id {
        "overall_pass_rate" | "oracle_pass_rate" | "hidden_s_test" | "lit_discovery_eval" | "log_gap_score" => Some(1.0),
        "bpb_weighted_eval" => Some(0.0),
        "jeffreys_net_bits" => ctrl_runs.first().map(|r| {
            let hidden = r.outcomes.iter().any(|o| o.split == "hidden");
            r.outcomes.iter()
                .filter(|o| !hidden || o.split == "hidden")
                .filter_map(|o| priors.get(&o.item_id).map(|p| p.pass_bits))
                .sum::<f64>()
        }),
        _ => None,
    };
    let headroom = ceiling.map(|c| if direction == "lower" { control_mean - c } else { c - control_mean });
    json!({
        "n": vals.len(),
        "q1": r4(q1), "q3": r4(q3), "iqr": r4(iqr),
        "crash_tail_n": crashes,
        "crash_tail_rate": if vals.is_empty() { Value::Null } else { json!(r4(crashes as f64 / vals.len() as f64)) },
        "multimodal_hint": vals.len() >= 4 && iqr > 0.0 && largest_gap > 2.0 * iqr,
        "headroom": headroom.map(r4),
        "n_req": n_req(sd, vals.len(), delta_min, if vals.is_empty() { 0.0 } else { crashes as f64 / vals.len() as f64 }),
    })
}

/// Estimated treatment trials needed for a CI90 to clear delta_min with about 80% power.
/// Assumes a treatment worth twice the minimum effect (true effect = 2 x delta_min), normal errors with the CONTROL SD,
/// and the benchmark's current control size: lower bound d - 1.645 * sd * sqrt(1/n + 1/m) > delta_min fails to clear
/// with probability 20% when d - delta_min = (1.645 + 0.8416) * sd * sqrt(1/n + 1/m). Solving for n gives
/// 1/n = ((d - delta_min) / (2.486 * sd))^2 - 1/m. When that is not positive, no number of treatment runs is enough
/// against this many controls (more controls are needed). A crash-prone control (15% or more below the Tukey low
/// fence) is always an exhaustive-proof benchmark: the normal estimate understates it.
fn n_req(sd: f64, n_control: usize, delta_min: Option<f64>, crash_rate: f64) -> Value {
    const Z_SUM: f64 = 1.645 + 0.8416;
    let Some(dmin) = delta_min.filter(|d| *d > 0.0) else {
        return json!({"n_treatment_required": null, "tier": null, "note": "delta_min is not set"});
    };
    if n_control < 2 || sd <= 0.0 {
        return json!({"n_treatment_required": null, "tier": null, "delta_min": dmin, "note": "needs at least 2 controls with spread"});
    }
    let assumed_effect = 2.0 * dmin;
    let inv = ((assumed_effect - dmin) / (Z_SUM * sd)).powi(2) - 1.0 / n_control as f64;
    let needed = (inv > 0.0).then(|| (1.0 / inv).ceil().max(2.0) as u64);
    let tier = match needed {
        Some(n) if n <= 5 && crash_rate < 0.15 => "quick_screening",
        Some(n) if n <= 12 && crash_rate < 0.15 => "standard",
        _ => "exhaustive_proof",
    };
    json!({
        "n_treatment_required": needed,
        "tier": tier,
        "delta_min": dmin,
        "assumed_effect": assumed_effect,
        "control_sd": r4(sd),
        "control_n": n_control,
        "note": if needed.is_none() { "no number of treatment runs suffices with this few controls; run more controls" } else { "normal estimate, 80% power, effect assumed 2 x delta_min" },
    })
}

/// Which benchmarks count for a theory. Relevance comes from questions only: a theory's benchmarks on a
/// question are that question's current benchmark_ids. `questions` is None for a theory that belongs to no question
/// on record (unassigned; status_guard lists it), which keeps the pre-question unscoped reading.
#[derive(Clone, Debug, Default)]
pub struct Relevance {
    pub questions: Option<BTreeMap<String, Vec<String>>>,
}

impl Relevance {
    /// Runs on this benchmark count toward the theory's score.
    pub fn counts(&self, benchmark_id: &str) -> bool {
        self.questions.as_ref().is_none_or(|qs| qs.values().any(|bs| bs.iter().any(|b| b == benchmark_id)))
    }

    /// The union of the questions' linked benchmarks (empty when unassigned).
    pub fn benchmarks(&self) -> Vec<String> {
        let set: BTreeSet<&String> = self.questions.iter().flat_map(|qs| qs.values().flatten()).collect();
        set.into_iter().cloned().collect()
    }

    /// The theory's questions that link this benchmark.
    pub fn questions_for(&self, benchmark_id: &str) -> Vec<String> {
        self.questions.iter().flatten().filter(|(_, bs)| bs.iter().any(|b| b == benchmark_id)).map(|(q, _)| q.clone()).collect()
    }

    pub fn question_benchmarks(&self) -> Value {
        json!(self.questions.clone().unwrap_or_default())
    }
}

/// Structured error for in-place `theory_id` attribution (`PATCH /api/v1/runs/{run_id}` and `set_run_theory`).
#[derive(Debug)]
pub enum AttributionError {
    BadRequest {
        code: &'static str,
        message: String,
        details: Value,
    },
    Forbidden {
        code: &'static str,
        message: String,
        details: Value,
    },
    NotFound(String),
    Conflict {
        code: &'static str,
        message: String,
        details: Value,
    },
    Internal(LedgerError),
}

pub struct LedgerService {
    enforce_validity: bool,
    require_run_question: bool,
    require_benchmark_class: bool,
    pub db: Arc<LedgerDb>,
    pub scorers: Arc<ScorerEngine>,
    /// The event sink: every emitted event is queued here, in order and without loss, for the forwarder that publishes
    /// it to the framework event stream (unset: events are dropped).
    event_sink: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<SseEvent>>,
    /// Said when a person wrote to their agent. No event of the ledger tells of it: what they write is theirs.
    inbox: tokio::sync::broadcast::Sender<()>,
    /// Where the repo and commit a signed-in caller names are checked (multi-user phase 1); `Unchecked` by default.
    code_host: Arc<dyn CodeHost>,
    /// The other code hosts (a GitLab such as a self-hosted one, `app.code_hosts`); a signed-in caller's repo on a host not
    /// listed here is refused (code_host_unsupported).
    code_hosts: Vec<NamedCodeHost>,
    /// The hosts a run may cite (`app.run_code_hosts`); None is GitHub plus every configured code host.
    run_code_hosts: Option<Vec<String>>,
    /// Display names already recorded this process, so a signed-in caller's writes record its name once, not per call.
    recorded_names: std::sync::Mutex<HashMap<String, String>>,
}

/// A readable name for `id`: its recorded display name, else the id itself.
pub fn display_name(names: &HashMap<String, String>, id: &str) -> String {
    names.get(id).cloned().unwrap_or_else(|| id.to_string())
}

/// `display_name` for an optional id (None stays None).
fn name_of(names: &HashMap<String, String>, id: Option<&str>) -> Option<String> {
    id.map(|id| display_name(names, id))
}

/// The display name a signed-in caller's token claims carry: `name`, else `email` (trimmed, non-empty).
pub fn claims_display_name(claims: &Value) -> Option<String> {
    ["name", "email"]
        .iter()
        .filter_map(|k| claims.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Where the standard for citing code is written down (the `submitting-runs` skill says the same).
pub const SUBMITTING_RUNS_DOC: &str = "docs/submitting-runs.md";

/// What a code reference is for: its how-to differs, and `app.run_code_hosts` narrows only a run's hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeUse {
    Benchmark,
    Scorer,
    Run,
}

impl CodeUse {
    fn subject(self) -> &'static str {
        match self {
            CodeUse::Benchmark => "the benchmark",
            CodeUse::Scorer => "the scorer",
            CodeUse::Run => "the run",
        }
    }
}

/// "github" / "github.com" as an `app.run_code_hosts` entry.
fn is_github_name(h: &str) -> bool {
    matches!(h.trim().to_ascii_lowercase().as_str(), "github" | "github.com" | "www.github.com")
}


/// The repo as its host's API names it: "owner/name" on GitHub, the project path on a configured GitLab.
fn host_path(repo: &str, host_hint: Option<&str>, hosts: &[NamedCodeHost]) -> String {
    let mut known: Vec<String> = hosts.iter().flat_map(|h| h.aliases.iter().cloned()).collect();
    known.extend(host_hint.map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned));
    match parse_repo_with(repo, &known) {
        RepoRef::GitHub(r) => r,
        RepoRef::Other { path, .. } => path,
        RepoRef::Malformed => repo.to_string(),
    }
}

/// The certifier with auth off (no signed-in caller): the framework's `auth.default_user` default.
pub const LOCAL_USER: &str = "local";

/// What the scoring answered; None, with the cause in the log, when a plugin failed.
pub(crate) fn scored<T>(answer: LedgerResult<T>) -> LedgerResult<Option<T>> {
    match answer {
        Err(LedgerError::Internal(cause)) => {
            tracing::error!(%cause, "a scorer plugin failed");
            Ok(None)
        }
        other => other.map(Some),
    }
}

/// The note an answer carries in place of what `scored` could not work out.
pub(crate) fn not_scored(scorer_id: &str) -> String {
    format!(
        "{scorer_id} could not score every run here, so the baseline or the ranking is missing. Often there are no control runs yet \
         on the same model and items to score against. The server's log names the run it failed on."
    )
}

impl LedgerService {
    pub fn new(db: Arc<LedgerDb>, scorers: Arc<ScorerEngine>) -> Self {
        Self {
            enforce_validity: false,
            require_run_question: false,
            require_benchmark_class: false,
            db,
            scorers,
            event_sink: std::sync::OnceLock::new(),
            inbox: tokio::sync::broadcast::channel(16).0,
            code_host: Arc::new(Unchecked),
            code_hosts: Vec::new(),
            run_code_hosts: None,
            recorded_names: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Records `user_id`'s display name when it differs from the one this process last recorded (a signed-in
    /// caller's write; the name comes from its token claims, never from the identity provider).
    pub fn remember_user_name(&self, user_id: &str, name: &str) -> LedgerResult<()> {
        let mut seen = self.recorded_names.lock().unwrap_or_else(|e| e.into_inner());
        if seen.get(user_id).map(String::as_str) == Some(name) {
            return Ok(());
        }
        self.db.record_user_name(user_id, name)?;
        seen.insert(user_id.to_string(), name.to_string());
        Ok(())
    }

    /// Persists a signed-in JWT caller's identity link (`oidc_sub`, `email`, `email_verified`) alongside
    /// `display_name` so API-token callers (`emcp_pat_*`) inherit their recorded Keycloak link.
    pub fn remember_user_identity(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        oidc_sub: Option<&str>,
        email: Option<&str>,
        email_verified: Option<bool>,
    ) -> LedgerResult<()> {
        self.db
            .record_user_identity(user_id, display_name, oidc_sub, email, email_verified)?;
        if let Some(name) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
            let mut seen = self.recorded_names.lock().unwrap_or_else(|e| e.into_inner());
            seen.insert(user_id.to_string(), name.to_string());
        }
        Ok(())
    }

    /// The code host that checks the repo and commit a signed-in caller names (code_not_found).
    pub fn with_code_host(mut self, host: Arc<dyn CodeHost>) -> Self {
        self.code_host = host;
        self
    }

    /// Another code host (a GitLab, `app.code_hosts`) whose repos and commits are checked, as GitHub's are.
    /// A code_ref names it by URL ("git@forge:group/name", "http://forge:8929/group/name"), as "forge/group/name", or by
    /// `host` with a bare path.
    pub fn with_named_code_host(mut self, host: NamedCodeHost) -> Self {
        self.code_hosts.push(host);
        self
    }

    /// Which hosts a run may cite (`app.run_code_hosts`): "github" and configured hosts by name ("forge:8929", "forge").
    /// None (the default) is GitHub plus every configured code host; `["github"]` is GitHub only (code_host_not_allowed).
    pub fn with_run_code_hosts(mut self, hosts: Option<Vec<String>>) -> Self {
        self.run_code_hosts = hosts.map(|v| v.into_iter().map(|h| h.trim().to_string()).filter(|h| !h.is_empty()).collect());
        self
    }

    /// Whether a run may cite GitHub (`app.run_code_hosts`).
    fn run_may_use_github(&self) -> bool {
        self.run_code_hosts.as_ref().is_none_or(|l| l.iter().any(|h| is_github_name(h)))
    }

    /// Whether a run may cite the configured host `h` (`app.run_code_hosts`, by any of its names or its label).
    fn run_may_use(&self, h: &NamedCodeHost) -> bool {
        self.run_code_hosts.as_ref().is_none_or(|l| l.iter().any(|e| e.eq_ignore_ascii_case(&h.label) || host_matches(e, &h.aliases)))
    }

    /// The hosts code for `use_` may be on, by label: GitHub and every configured code host; for a run, only those
    /// `app.run_code_hosts` allows.
    pub fn code_hosts_for(&self, use_: CodeUse) -> Vec<String> {
        let run = use_ == CodeUse::Run;
        let mut out = Vec::new();
        if !run || self.run_may_use_github() {
            out.push("GitHub".to_string());
        }
        out.extend(self.code_hosts.iter().filter(|h| !run || self.run_may_use(h)).map(|h| h.label.clone()));
        out
    }

    /// What a caller must send to cite its code (every code refusal carries it): a sentence for the refusal's reason and
    /// `details.how_to`, an example body with the docs and skill that explain the standard (docs/submitting-runs.md).
    /// `benchmark_id` and `theory_id` fill the example when known.
    pub fn code_how_to(&self, use_: CodeUse, benchmark_id: Option<&str>, theory_id: Option<&str>) -> (String, Value) {
        let hosts = self.code_hosts_for(use_);
        let others: Vec<&str> = hosts.iter().map(String::as_str).filter(|h| *h != "GitHub").collect();
        let github = hosts.iter().any(|h| h == "GitHub");
        let on = match (github, others.is_empty()) {
            (true, true) => "GitHub".to_string(),
            (true, false) => format!("GitHub, or {} by URL or code_ref.host", others.join(", ")),
            (false, false) => format!("{} by URL or code_ref.host", others.join(", ")),
            (false, true) => "no code host is allowed".to_string(),
        };
        let bench = benchmark_id.map(str::trim).filter(|s| !s.is_empty());
        let theory = theory_id.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("CONTROL"));
        // The example path: where this code would sit in one monorepo (any repo and path will do; none is required).
        let path = match use_ {
            CodeUse::Run => match (theory, bench) {
                (Some(t), _) => format!("theories/{t}"),
                (None, Some(b)) => format!("benchmarks/{b}"),
                (None, None) => "theories/<theory id>".to_string(),
            },
            CodeUse::Scorer => "scorers/<scorer file>".to_string(),
            CodeUse::Benchmark => format!("benchmarks/{}", bench.unwrap_or("<benchmark id>")),
        };
        let code = json!({"repo": "<owner>/<repo>", "commit": "<full 40-char commit sha>", "path": path});
        let cite = format!("code_ref {{\"repo\": \"<owner>/<repo>\", \"commit\": \"<sha>\", \"path\": \"{path}\"}}");
        let (what, example) = match use_ {
            CodeUse::Run => {
                let mut ex = json!({});
                if let Some(b) = bench {
                    ex["benchmark_id"] = json!(b);
                }
                if let Some(t) = theory {
                    ex["theory_id"] = json!(t);
                }
                ex["code_ref"] = code;
                ("Push your experiment code and cite the commit", ex)
            }
            CodeUse::Scorer => ("Push the scorer plugin and cite it", json!({ "code_ref": code })),
            CodeUse::Benchmark => ("Push the benchmark code and cite it", json!({ "code_ref": code })),
        };
        let sentence = format!(
            "{what}: {cite} ({on}). The code can be anywhere: one monorepo with a path per theory, benchmark or scorer, or a \
             repo of its own; give repo and commit, plus path when it is not the repo root. See get_skill(\"submitting-runs\") \
             or {SUBMITTING_RUNS_DOC}."
        );
        let how_to = json!({
            "message": sentence,
            "example": example,
            "hosts": hosts,
            "skill": "submitting-runs",
            "docs": SUBMITTING_RUNS_DOC,
        });
        (sentence, how_to)
    }

    /// The refusal for code that was not given at all (FIELD_REQUIRED, `details.field`), with the how-to.
    fn code_required(&self, use_: CodeUse, field: &str, why: &str, benchmark_id: Option<&str>, theory_id: Option<&str>) -> Value {
        let how_to = self.code_how_to(use_, benchmark_id, theory_id).1;
        refused("FIELD_REQUIRED", format!("{field} is required: {why}"), json!({ "field": field.split_whitespace().next().unwrap_or(field), "how_to": how_to }))
    }

    /// The code check for a signed-in caller. A github.com repo (and commit, when given) must exist on GitHub, a repo on
    /// a configured code host (a GitLab) on that host; a repo on any other host is refused (code_host_unsupported), and
    /// a run citing a host `app.run_code_hosts` leaves out is refused (code_host_not_allowed). `host_hint` is the
    /// code_ref's own `host`, read as a host name in "host/path". `path` (cleaned, a folder or file inside the repo;
    /// None is the root) must then exist at `commit` on that host (code_not_found, `details.path`); a host left
    /// unchecked (no token) finds every path, as it finds every repo. Every refusal names `use_`'s subject and carries
    /// `details.how_to` (`code_how_to`).
    async fn code_refusal(
        &self,
        use_: CodeUse,
        repo: &str,
        commit: Option<&str>,
        path: Option<&str>,
        host_hint: Option<&str>,
        ids: (Option<&str>, Option<&str>),
    ) -> LedgerResult<Option<Value>> {
        let (benchmark_id, theory_id) = ids;
        if let Some(r) = self.repo_refusal(use_, repo, commit, host_hint, ids).await? {
            return Ok(Some(r));
        }
        let Some(p) = path else { return Ok(None) };
        let at = commit.map(|c| format!("@{c}")).unwrap_or_default();
        let found = code_path_ok(p) && match (commit, self.host_for(repo, host_hint)) {
            (Some(c), Some(host)) => host.path_exists(&host_path(repo, host_hint, &self.code_hosts), c, p).await?,
            _ => true,
        };
        if found {
            return Ok(None);
        }
        let (sentence, how_to) = self.code_how_to(use_, benchmark_id, theory_id);
        Ok(Some(refused(
            "code_not_found",
            format!("{} names {repo}{at}, which has no {p} (the path is a folder or file inside the repo, relative to its root). {sentence}", use_.subject()),
            json!({ "repo": repo, "commit": commit, "path": p, "how_to": how_to }),
        )))
    }

    /// The code host that holds `repo` (GitHub or a configured one), None when it is neither or not a repo reference.
    fn host_for(&self, repo: &str, host_hint: Option<&str>) -> Option<&dyn CodeHost> {
        let mut known: Vec<String> = self.code_hosts.iter().flat_map(|h| h.aliases.iter().cloned()).collect();
        known.extend(host_hint.map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned));
        match parse_repo_with(repo, &known) {
            RepoRef::GitHub(_) => Some(self.code_host.as_ref()),
            RepoRef::Other { host, .. } => self.code_hosts.iter().find(|h| host_matches(&host, &h.aliases)).map(|h| h.host.as_ref()),
            RepoRef::Malformed => None,
        }
    }

    /// Whether `repo` has `commit` on its code host. False when nothing knows the host.
    pub(crate) async fn commit_exists(&self, repo: &str, commit: &str, host_hint: Option<&str>) -> LedgerResult<bool> {
        match self.host_for(repo, host_hint) {
            Some(host) => host.exists(&host_path(repo, host_hint, &self.code_hosts), Some(commit)).await,
            None => Ok(false),
        }
    }

    /// The text of one file of `repo` at `commit`; None when it is not there or nothing knows the host.
    pub(crate) async fn read_code_file(&self, repo: &str, commit: &str, path: &str, host_hint: Option<&str>) -> LedgerResult<Option<String>> {
        match self.host_for(repo, host_hint) {
            Some(host) if code_path_ok(path) => host.read_file(&host_path(repo, host_hint, &self.code_hosts), commit, path).await,
            _ => Ok(None),
        }
    }

    /// The repo and commit half of `code_refusal`.
    async fn repo_refusal(
        &self,
        use_: CodeUse,
        repo: &str,
        commit: Option<&str>,
        host_hint: Option<&str>,
        (benchmark_id, theory_id): (Option<&str>, Option<&str>),
    ) -> LedgerResult<Option<Value>> {
        let what = use_.subject();
        let mut known: Vec<String> = self.code_hosts.iter().flat_map(|h| h.aliases.iter().cloned()).collect();
        known.extend(host_hint.map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned));
        let commit_ok = commit.is_none_or(|c| c.chars().all(|x| x.is_ascii_alphanumeric() || matches!(x, '-' | '_' | '.')));
        let at = commit.map(|c| format!("@{c}")).unwrap_or_default();
        let run = use_ == CodeUse::Run;
        let refuse = |code: &str, reason: String, mut details: Value| {
            let (sentence, how_to) = self.code_how_to(use_, benchmark_id, theory_id);
            details["how_to"] = how_to;
            Some(refused(code, format!("{reason}. {sentence}"), details))
        };
        // The reason is one plain sentence; how to cite code, on whichever host, is in details.how_to.
        let not_found = |host: &str, mut details: Value| {
            details["how_to"] = self.code_how_to(use_, benchmark_id, theory_id).1;
            Some(refused("code_not_found", format!("{what} names {repo}{at}, which is not on {host}"), details))
        };
        let not_allowed = |host: &str| {
            refuse(
                "code_host_not_allowed",
                format!("{what} names {repo}{at}, on {host}, which this ledger does not take run code from (app.run_code_hosts)"),
                json!({ "repo": repo, "commit": commit, "host": host, "allowed": self.code_hosts_for(CodeUse::Run) }),
            )
        };
        Ok(match parse_repo_with(repo, &known) {
            RepoRef::GitHub(_) if run && !self.run_may_use_github() => not_allowed("GitHub"),
            RepoRef::GitHub(r) if commit_ok && self.code_host.exists(&r, commit).await? => None,
            // GitHub (or not a repo reference at all): the refusal is as before, plus where code on another host goes
            RepoRef::GitHub(_) | RepoRef::Malformed => not_found("GitHub", json!({ "repo": repo, "commit": commit })),
            RepoRef::Other { host, path } => match self.code_hosts.iter().find(|h| host_matches(&host, &h.aliases)) {
                None => refuse(
                    "code_host_unsupported",
                    format!(
                        "{what} names {repo}{at}, on {host}, which is neither GitHub nor a configured code host (supported: {}){}",
                        self.code_hosts_for(CodeUse::Benchmark).join(", "),
                        // GitHub is not asked about a repo said to be elsewhere, so whoever guessed the host is told what to do
                        if host_hint.is_some_and(|h| !h.trim().is_empty()) {
                            format!(". If you mean {path} on GitHub, send the same code_ref without host")
                        } else {
                            String::new()
                        }
                    ),
                    json!({ "repo": repo, "commit": commit, "host": host, "supported": self.code_hosts_for(CodeUse::Benchmark) }),
                ),
                Some(h) if run && !self.run_may_use(h) => not_allowed(&h.label),
                Some(h) if commit_ok && path_ok(&path) && h.host.exists(&path, commit).await? => None,
                Some(h) => not_found(&h.label, json!({ "repo": repo, "commit": commit, "host": h.label })),
            },
        })
    }

    /// Rewrites a qualified `CodeRef`'s repo through any configured `app.code_hosts[].repo_aliases`
    /// so legacy repo URLs are stored and verified under their canonical target URL.
    fn normalize_code_ref(&self, mut c: CodeRef) -> CodeRef {
        c.repo = crate::github::canonicalize_repo(&c.repo, &self.code_hosts);
        c
    }

    /// A run's code for the record: the code_ref's {repo, commit, path?}, `host` folded into the repo and the path
    /// cleaned. A signed-in caller (a runner token included) must give one and it must pass `code_refusal`; the refusal
    /// comes back as Err. With auth off (None) a given code_ref is recorded unchecked and none is required.
    async fn run_code(
        &self,
        code_ref: Option<&CodeRef>,
        caller: Option<&str>,
        benchmark_id: &str,
        theory_id: Option<&str>,
        question_id: Option<&str>,
    ) -> LedgerResult<Result<Option<CodeRef>, Value>> {
        let code = code_ref.map(|c| self.normalize_code_ref(c.qualified())).filter(|c| c.repo_commit().is_some());
        if caller.is_none() {
            return Ok(Ok(code));
        }
        let Some(c) = &code else {
            return Ok(Err(self.code_required(
                CodeUse::Run,
                "code_ref {repo, commit, path?}",
                "push the experiment code first and cite the commit",
                Some(benchmark_id),
                theory_id,
            )));
        };
        if let Some(found) = self.in_question_repo(c, question_id).await? {
            return Ok(if found {
                Ok(code)
            } else {
                Err(refused(
                    "code_not_found",
                    format!("the run names {}@{}, which is not in the question's repo", c.repo, c.commit),
                    json!({ "repo": c.repo, "commit": c.commit, "how_to": self.code_how_to(CodeUse::Run, Some(benchmark_id), theory_id).1 }),
                ))
            });
        }
        let host_hint = code_ref.and_then(|c| c.host.as_deref());
        Ok(match self.code_refusal(CodeUse::Run, &c.repo, Some(&c.commit), c.path.as_deref(), host_hint, (Some(benchmark_id), theory_id)).await? {
            Some(r) => Err(r),
            None => Ok(code),
        })
    }

    /// Whether a run's code is a commit in its question's own Forgejo repo, named by its URL or as "questions/<id>":
    /// None when the run cites some other repo or that repo is on a configured code host (the ordinary check applies).
    /// The commit is one the ledger recorded there, or one the ledger's Forgejo has.
    async fn in_question_repo(&self, code: &CodeRef, question_id: Option<&str>) -> LedgerResult<Option<bool>> {
        let Some(qid) = question_id.map(|q| crate::db::normalize_id_case(q.trim(), "Q")) else { return Ok(None) };
        if self.db.get_question(&qid)?.is_none() {
            return Ok(None);
        }
        let plain = |s: &str| {
            let s = s.trim().trim_end_matches('/');
            let s = s.strip_suffix(".git").unwrap_or(s);
            s.split_once("://").map_or(s, |(_, rest)| rest).to_ascii_lowercase()
        };
        let Ok(cfg) = crate::forgejo_push::ForgejoPushConfig::from_env_optional_admin() else { return Ok(None) };
        // Read, never created here: recording a run on another repo must not open one for the question.
        let url = self.db.question_repo_url(&qid)?.unwrap_or_else(|| format!("{}/{}/{qid}", cfg.base_url, cfg.org));
        let cited = plain(&code.repo);
        if cited != plain(&url) && cited != format!("questions/{}", qid.to_ascii_lowercase()) {
            return Ok(None);
        }
        if let RepoRef::Other { host, .. } = parse_repo_with(&url, &[])
            && self.code_hosts.iter().any(|h| host_matches(&host, &h.aliases))
            && cited == plain(&url)
        {
            return Ok(None);
        }
        let path_ok = code.path.as_deref().is_none_or(code_path_ok);
        if self.db.question_repo_has_commit(&qid, &code.commit)? {
            return Ok(Some(path_ok));
        }
        let Some((owner, repo)) = crate::forgejo_push::parse_forgejo_repo_url(&url, &cfg.host()) else { return Ok(Some(false)) };
        let forgejo = match (cfg.admin_token.clone(), cfg.admin_basic.clone()) {
            (None, Some((user, password))) => crate::github::Forgejo::with_basic_auth(&cfg.base_url, "Forgejo", user, password)?,
            (token, _) => crate::github::Forgejo::new(&cfg.base_url, "Forgejo", token)?,
        };
        let name = format!("{owner}/{repo}");
        let found = forgejo.exists(&name, Some(&code.commit)).await?
            && match code.path.as_deref() {
                Some(p) => path_ok && forgejo.path_exists(&name, &code.commit, p).await?,
                None => true,
            };
        Ok(Some(found))
    }

    /// The check a signed-in run write makes of its code (record_run, submit_run): `code` (its host folded in, its path
    /// cleaned) must be on a host a run may cite and exist there, path included. None when it passes, else the refusal
    /// those writes would answer (code_not_found, code_host_unsupported, code_host_not_allowed). For operator tools that
    /// record code on existing runs (`backfill-run-code`), so they hold it to the same standard.
    pub async fn check_run_code(&self, code: &CodeRef, benchmark_id: Option<&str>, theory_id: Option<&str>) -> LedgerResult<Option<Value>> {
        let host_hint = code.host.as_deref();
        let c = self.normalize_code_ref(code.qualified());
        if c.repo_commit().is_none() {
            return Ok(Some(self.code_required(CodeUse::Run, "code_ref {repo, commit}", "it is the code the run ran", benchmark_id, theory_id)));
        }
        self.code_refusal(CodeUse::Run, &c.repo, Some(&c.commit), c.path.as_deref(), host_hint, (benchmark_id, theory_id)).await
    }

    pub fn with_validity_rules(mut self, require_run_question: bool) -> Self {
        self.require_run_question = require_run_question;
        self.enforce_validity = true;
        self
    }

    /// Require measurement_class on new benchmarks (rollout switch, like the run question tag).
    pub fn with_require_benchmark_class(mut self, on: bool) -> Self {
        self.require_benchmark_class = on;
        self
    }

    fn validity_rules(&self, theory: &TheoryRecord, tool_mediated: Option<bool>, smoke_counts: bool) -> LedgerResult<Option<ValidityRules>> {
        if !self.enforce_validity { return Ok(None); }
        ValidityRules::load(&self.db, theory, tool_mediated, smoke_counts).map(Some)
    }
}

impl ValidityRules {
    /// The ledger's validity rules for one theory, read from the database alone (the planner's delivery check shares them).
    pub(crate) fn load(db: &LedgerDb, theory: &TheoryRecord, tool_mediated: Option<bool>, smoke_counts: bool) -> LedgerResult<Self> {
        let mut gates = Vec::new();
        for gate in db.list_gates()? {
            if gate.benchmark_rev.is_some() || gate.run_ids.is_empty() {
                gates.push(gate);
                continue;
            }
            // Pre-scope gate records have no stored revision. Recover their covered
            // cells from the cited runs, including old wave gates citing several cells.
            let mut covered = BTreeSet::new();
            for id in &gate.run_ids {
                if let Some(run) = db.get_run(id)? {
                    covered.insert((CellGroup::for_run(&run, true), run.benchmark_rev));
                }
            }
            for (group, revision) in covered {
                let mut scoped = gate.clone();
                scoped.benchmark_rev = Some(revision);
                scoped.model_family = Some(group.family);
                scoped.instrument.get_or_insert(group.instrument);
                scoped.task_subset = Some(group.task_subset);
                gates.push(scoped);
            }
        }
        Ok(ValidityRules {
            gates,
            legacy_waves: db.legacy_wave_runs()?.into_iter().filter(|r| excluded_stage(r, smoke_counts).is_none()).map(|r| {
                let group = CellGroup::for_run(&r, true);
                (r.benchmark_id, r.benchmark_rev, r.wave.expect("query selects waves"), group)
            }).collect(),
            mechanism_runs: db.list_theory_logs(&theory.theory_id)?.into_iter()
                .filter(|log| log.kind == "mechanism").flat_map(|log| log.run_ids).collect(),
            theory_id: theory.theory_id.clone(),
            tool_mediated: tool_mediated.unwrap_or(theory.tool_mediated),
        })
    }
}

impl LedgerService {

    /// A theory's relevance: each of its questions on record with that question's current benchmark_ids.
    pub fn relevance(&self, theory: &TheoryRecord) -> LedgerResult<Relevance> {
        let qids = self.db.questions_of_theory(&theory.theory_id, theory.owner_question_id.as_deref())?;
        if qids.is_empty() {
            return Ok(Relevance::default());
        }
        let mut questions = BTreeMap::new();
        for q in qids {
            let bs = self.db.list_question_benchmarks(&q)?;
            questions.insert(q, bs);
        }
        Ok(Relevance { questions: Some(questions) })
    }

    /// Relevance narrowed to one question the theory competes on (None: all of its questions).
    fn relevance_on(&self, theory: &TheoryRecord, question_id: Option<&str>) -> LedgerResult<Relevance> {
        let rel = self.relevance(theory)?;
        let Some(q) = question_id.map(str::trim).filter(|q| !q.is_empty()) else { return Ok(rel) };
        let q = crate::db::normalize_id_case(q, "Q");
        match rel.questions.as_ref().and_then(|qs| qs.get(&q)) {
            Some(bs) => Ok(Relevance { questions: Some(BTreeMap::from([(q, bs.clone())])) }),
            None => Err(LedgerError::BadRequest(format!("{} does not compete on question {q}", theory.theory_id))),
        }
    }

    pub fn record_gate(&self, mut gate: crate::models::GateRecord) -> LedgerResult<Value> {
        for (field, value) in [("gate_id", &gate.gate_id), ("benchmark_id", &gate.benchmark_id),
                               ("evidence_path", &gate.evidence_path), ("reason", &gate.reason)] {
            if value.trim().is_empty() {
                return Err(LedgerError::BadRequest(format!("{field} is required")));
            }
        }
        if !matches!(gate.kind.as_str(), "smoke" | "canary") {
            return Err(LedgerError::BadRequest("gate kind must be smoke or canary".into()));
        }
        if gate.wave.iter().chain(&gate.theory_id).chain(&gate.instrument).chain(&gate.task_subset).chain(&gate.model_family).chain(&gate.benchmark_rev).any(|s| s.trim().is_empty())
            || (gate.wave.is_none() && (gate.theory_id.is_none() || gate.instrument.is_none() || gate.run_ids.is_empty())) {
            return Err(LedgerError::BadRequest("gate scope needs a wave or theory, instrument and run_ids".into()));
        }
        let benchmark = self.db.get_benchmark(&gate.benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {}", gate.benchmark_id)))?;
        if let Some(t) = &gate.theory_id {
            if self.db.get_theory(t)?.is_none() {
                return Err(LedgerError::NotFound(format!("unknown theory: {t}")));
            }
        }
        for id in &gate.run_ids {
            let run = self.db.get_run(id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown run: {id}")))?;
            let group = CellGroup::for_run(&run, true);
            gate.benchmark_rev.get_or_insert(run.benchmark_rev.clone());
            gate.model_family.get_or_insert(group.family.clone());
            gate.instrument.get_or_insert(group.instrument.clone());
            gate.task_subset.get_or_insert(group.task_subset.clone());
            let mut mismatches: Vec<String> = Vec::new();
            if run.benchmark_id != gate.benchmark_id {
                mismatches.push(format!("benchmark_id: gate='{}' vs run='{}'", gate.benchmark_id, run.benchmark_id));
            }
            if let Some(w) = &gate.wave
                && run.wave.as_ref() != Some(w)
            {
                mismatches.push(format!("wave: gate='{w}' vs run={:?}", run.wave));
            }
            if gate.instrument.as_ref() != Some(&group.instrument) {
                mismatches.push(format!("instrument: gate={:?} vs run='{}'", gate.instrument, group.instrument));
            }
            if gate.task_subset.as_ref() != Some(&group.task_subset) {
                mismatches.push(format!("task_subset: gate={:?} vs run='{}'", gate.task_subset, group.task_subset));
            }
            if gate.benchmark_rev.as_ref() != Some(&run.benchmark_rev) {
                mismatches.push(format!("benchmark_rev: gate={:?} vs run='{}'", gate.benchmark_rev, run.benchmark_rev));
            }
            if gate.model_family.as_ref() != Some(&group.family) {
                mismatches.push(format!(
                    "model_family: gate={:?} vs run='{}' (first dash-separated token of model '{}')",
                    gate.model_family, group.family, run.model
                ));
            }
            if run.arm != "CONTROL"
                && let Some(t) = &gate.theory_id
                && run.theory_id.as_ref() != Some(t)
            {
                mismatches.push(format!("theory_id: gate='{t}' vs run={:?}", run.theory_id));
            }
            if !mismatches.is_empty() {
                return Err(LedgerError::BadRequest(format!(
                    "gate scope does not cover cited run {id} ({})",
                    mismatches.join("; ")
                )));
            }
        }
        if gate.model_family.is_none() && (gate.instrument.as_deref().unwrap_or("unversioned") != "unversioned"
            || gate.task_subset.as_deref().unwrap_or("all") != "all") {
            return Err(LedgerError::BadRequest("gate scope needs model_family or cited runs for a tagged cell".into()));
        }
        gate.benchmark_rev.get_or_insert(benchmark.current_version);
        self.db.record_gate(&gate)?;
        self.emit("ledger.updated", &gate.benchmark_id, json!({"entity":"gate","id":gate.gate_id}));
        Ok(json!({ "ok": true, "applied": true, "gate": gate }))
    }

    /// Installs the ordered event sink (once).
    pub fn set_event_sink(&self, tx: tokio::sync::mpsc::UnboundedSender<SseEvent>) {
        let _ = self.event_sink.set(tx);
    }

    pub(crate) fn inbox_changed(&self) {
        let _ = self.inbox.send(());
    }

    pub(crate) fn inbox_changes(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.inbox.subscribe()
    }

    /// Tells the pages that show this benchmark to read it again.
    pub(crate) fn benchmark_changed(&self, id: &str) {
        self.emit("ledger.updated", id, json!({ "entity": "benchmark", "id": id }));
    }

    pub(crate) fn emit(&self, event_type: &str, benchmark_id: &str, payload: Value) {
        let ev = SseEvent {
            event_type: event_type.to_string(),
            benchmark_id: benchmark_id.to_string(),
            payload,
        };
        if let Some(sink) = self.event_sink.get() {
            let _ = sink.send(ev);
        }
    }

    // --- Benchmarks ---

    pub fn list_benchmarks(
        &self,
        status: Option<&str>,
        bench_type: Option<&str>,
    ) -> LedgerResult<Value> {
        Ok(json!({ "benchmarks": self.benchmark_views(self.db.list_benchmarks(status, bench_type)?)? }))
    }

    /// Each benchmark with its versions, scorers and settings.
    pub(crate) fn benchmark_views(&self, list: Vec<BenchmarkRecord>) -> LedgerResult<Vec<Value>> {
        let names = self.db.user_names()?;
        list.into_iter().map(|b| self.benchmark_view(b, &names)).collect()
    }

    /// One benchmark, the same object as its `list_benchmarks` row.
    pub fn get_benchmark(&self, benchmark_id: &str) -> LedgerResult<Value> {
        let b = self
            .db
            .get_benchmark(benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("benchmark not found: {benchmark_id}")))?;
        let names = self.db.user_names()?;
        self.benchmark_view(b, &names)
    }

    fn benchmark_view(&self, b: crate::models::BenchmarkRecord, names: &HashMap<String, String>) -> LedgerResult<Value> {
        let ok_runs = self.db.count_ok_runs(&b.benchmark_id, &b.current_version)?;
        let versions = self.db.list_benchmark_versions(&b.benchmark_id)?;
        let scorers = self.scorer_views(&b.benchmark_id)?;
        let owner = self.db.benchmark_owner(&b.benchmark_id)?.flatten();
        Ok(json!({
            "benchmark_id": b.benchmark_id,
            "owner": owner,
            "owner_name": name_of(names, owner.as_deref()),
            "type": b.bench_type,
            "benchmark_rev": b.current_version,
            "version": b.current_version,
            "status": b.status,
            "status_reason": b.status_reason,
            "description": b.description,
            "official_scorer": b.official_scorer,
            "measurement_class": self.db.get_measurement_class(&b.benchmark_id)?,
            "inference_engine": self.db.get_inference_engine(&b.benchmark_id)?,
            "control_type": self.db.get_control_type(&b.benchmark_id)?,
            "delta_min": self.db.get_delta_min(&b.benchmark_id)?,
            "delta_min_mode": self.db.get_delta_min_meta(&b.benchmark_id)?.0,
            "delta_min_note": self.db.get_delta_min_meta(&b.benchmark_id)?.1,
            "delta_min_set_at": self.db.get_delta_min_meta(&b.benchmark_id)?.2,
            "prior_flawed_version": b.prior_flawed_version,
            "code_ref": self.benchmark_code_json(&b.benchmark_id)?,
            "ok_runs": ok_runs,
            "versions": versions,
            "scorers": scorers,
        }))
    }

    /// The scorers registered on a benchmark, each with where its code is.
    fn scorer_views(&self, benchmark_id: &str) -> LedgerResult<Vec<Value>> {
        let code = self.db.scorer_code_refs(benchmark_id)?;
        self.db
            .list_scorers(benchmark_id)?
            .into_iter()
            .map(|s| {
                let code = code.get(&s.scorer_id).map_or(Value::Null, |c| self.code_json(c));
                let mut v = serde_json::to_value(s)?;
                v["code_ref"] = code;
                Ok(v)
            })
            .collect()
    }

    /// Says where a benchmark's code is, or points it at a new commit. A signed-in caller's code is checked on its host.
    pub(crate) async fn set_benchmark_code(&self, id: &str, code_ref: &CodeRef, caller: Option<&str>) -> LedgerResult<Value> {
        let code = self.normalize_code_ref(code_ref.qualified());
        if code.repo.is_empty() {
            return Ok(refused("FIELD_REQUIRED", "code_ref {repo, commit, path?} is required", json!({ "field": "code_ref" })));
        }
        let commit = Some(code.commit.as_str()).filter(|c| !c.is_empty());
        if caller.is_some()
            && let Some(r) = self
                .code_refusal(CodeUse::Benchmark, &code.repo, commit, code.path.as_deref(), code_ref.host.as_deref(), (Some(id), None))
                .await?
        {
            return Ok(r);
        }
        self.db.set_benchmark_code(id, &code)?;
        Ok(json!({"ok": true, "applied": true, "benchmark_id": id, "github_repo": code.repo, "code_ref": self.benchmark_code_json(id)?}))
    }

    pub fn set_benchmark_delta_min(&self, id: &str, req: SetDeltaMinReq) -> LedgerResult<Value> {
        if let Some(d) = req.delta_min
            && (!d.is_finite() || d < 0.0)
        {
            return Err(LedgerError::BadRequest("delta_min must be a finite number >= 0 (or null to clear)".into()));
        }
        let mode = req.mode.as_deref().map(|m| m.trim().to_ascii_lowercase()).unwrap_or_else(|| "absolute".to_string());
        if mode != "absolute" && mode != "relative" {
            return Err(LedgerError::BadRequest("mode must be 'absolute' or 'relative'".into()));
        }
        if mode == "relative" && req.delta_min.is_some_and(|d| d <= 0.0 || d >= 10.0) {
            return Err(LedgerError::BadRequest(
                "a relative delta_min is a fraction of the CONTROL median, e.g. 0.10 for 10%".into(),
            ));
        }
        let note = req.note.as_deref().map(str::trim).filter(|n| !n.is_empty());
        self.db.set_delta_min(id, req.delta_min, &mode, note)?;
        self.emit("ledger.updated", id, json!({ "entity": "benchmark", "id": id }));
        Ok(json!({ "benchmark_id": id, "delta_min": req.delta_min, "mode": mode, "note": note }))
    }

    pub async fn create_benchmark(&self, req: CreateBenchmarkReq) -> LedgerResult<Value> {
        self.create_benchmark_as(req, None).await
    }

    /// `create_benchmark` on behalf of `caller`. Authenticated, the caller owns the new benchmark, an existing id is
    /// refused with already_owned (never overwritten) and measurement_class is required. None (auth off) upserts as
    /// before multi-user.
    pub async fn create_benchmark_as(&self, req: CreateBenchmarkReq, caller: Option<&str>) -> LedgerResult<Value> {
        if caller.is_some()
            && let Some(owner) = self.db.benchmark_owner(req.benchmark_id.trim())?
        {
            return Ok(already_owned("benchmark_id", req.benchmark_id.trim(), owner));
        }
        if req.benchmark_id.trim().is_empty() {
            return Err(LedgerError::BadRequest("benchmark_id is required".into()));
        }
        if req.official_scorer.trim().is_empty() {
            return Err(LedgerError::BadRequest(
                "official_scorer is required".into(),
            ));
        }

        match req.measurement_class.as_deref() {
            Some(class) => {
                check_class_value(class)?;
                if !self.scorers.installed(&req.official_scorer).is_some() {
                    return Err(LedgerError::BadRequest(format!("unknown scorer plugin: {}", req.official_scorer)));
                }
                check_class_fit(class, &req.official_scorer)?;
            }
            None if self.require_benchmark_class || caller.is_some() => {
                return Err(LedgerError::BadRequest("measurement_class is required: binary_battery, continuous or judge_rubric".into()));
            }
            None => {}
        }
        if let Some(ct) = req.control_type.as_deref() {
            check_control_type(ct)?;
        }
        let items = match req.items.clone().map(read_items).transpose() {
            Ok(items) => items,
            Err(refusal) => return Ok(refusal),
        };
        // The benchmark's code: code_ref {repo, commit, path?, host?}, or the older github_repo (the repo alone).
        let code: Option<CodeRef> = match (&req.code_ref, req.github_repo.as_deref().map(str::trim).filter(|s| !s.is_empty())) {
            (Some(c), _) => Some(self.normalize_code_ref(c.qualified())),
            (None, Some(repo)) => Some(self.normalize_code_ref(CodeRef { repo: repo.to_string(), commit: String::new(), path: None, host: None })),
            (None, None) => None,
        };
        // Signed in, code that is cited is checked. None at all is allowed: a benchmark that starts from an idea has no
        // repo yet, and its code is attached once there is one.
        if caller.is_some() && code.is_some() {
            let Some(c) = code.as_ref().filter(|c| !c.repo.is_empty()) else {
                return Ok(self.code_required(CodeUse::Benchmark, "code_ref {repo, commit}", "it is the code the benchmark's runs are measured with",
                    Some(&req.benchmark_id), None));
            };
            let commit = Some(c.commit.as_str()).filter(|s| !s.is_empty());
            let host_hint = req.code_ref.as_ref().and_then(|c| c.host.as_deref());
            if let Some(r) = self.code_refusal(CodeUse::Benchmark, &c.repo, commit, c.path.as_deref(), host_hint, (Some(&req.benchmark_id), None)).await? {
                return Ok(r);
            }
        }
        let code = code.filter(|c| !c.repo.is_empty());
        let mut direction = req.official_scorer_direction.clone();
        let mut unit = req.official_scorer_unit.clone();
        let mut description = req.official_scorer_description.clone();
        let probe_scorer = ScorerRecord {
            benchmark_id: req.benchmark_id.clone(),
            scorer_id: req.official_scorer.clone(),
            direction: direction.clone(),
            unit: unit.clone(),
            description: description.clone(),
            plugin_path: None,
            floor_kind: "none".to_string(),
            floor: None,
            ceiling: None,
        };
        let (mut floor_kind, mut floor, mut ceiling) = ("none".to_string(), None, None);
        if let Ok(path) = self.scorers.resolve_plugin_path(&probe_scorer)
            && let Ok(meta) = self.scorers.describe_plugin(&path).await
        {
            meta.check_bounds()?;
            floor_kind = meta.floor_kind.clone();
            floor = meta.floor;
            ceiling = meta.ceiling;
            if direction.is_empty() {
                direction = meta.direction;
            }
            if unit.is_empty() {
                unit = meta.unit;
            }
            if description.is_empty() {
                description = meta.description;
            }
        }
        if direction.is_empty() {
            direction = "higher".to_string();
        }

        let now = now_iso8601();
        let bench = BenchmarkRecord {
            benchmark_id: req.benchmark_id.clone(),
            bench_type: req.bench_type,
            current_version: req.version,
            status: req.status,
            status_reason: if req.reason.trim().is_empty() { "created".into() } else { req.reason },
            description: req.description,
            official_scorer: req.official_scorer.clone(),
            prior_flawed_version: None,
            created_at: now.clone(),
            updated_at: now,
            measurement_class: req.measurement_class.clone(),
        };
        let scorer = ScorerRecord {
            benchmark_id: req.benchmark_id,
            scorer_id: req.official_scorer,
            direction,
            unit,
            description,
            plugin_path: None,
            floor_kind,
            floor,
            ceiling,
        };
        match caller {
            None => self.db.upsert_benchmark(&bench, &scorer)?,
            Some(who) => {
                if let Some(owner) = self.db.create_benchmark_owned(&bench, &scorer, who, code.as_ref())? {
                    return Ok(already_owned("benchmark_id", &bench.benchmark_id, owner));
                }
            }
        }
        if caller.is_none()
            && let Some(c) = code.as_ref()
        {
            self.db.set_benchmark_code(&bench.benchmark_id, c)?;
        }
        if let Some(class) = req.measurement_class.as_deref() {
            self.db.set_measurement_class(&bench.benchmark_id, Some(class))?;
        }
        if let Some(ct) = req.control_type.as_deref() {
            self.db.set_control_type(&bench.benchmark_id, ct)?;
        }
        if let Some(d) = req.delta_min {
            self.set_benchmark_delta_min(
                &bench.benchmark_id,
                SetDeltaMinReq { delta_min: Some(d), mode: req.delta_min_mode.clone(), note: req.delta_min_note.clone() },
            )?;
        }
        // Auto-register FantasticML log_gap_score on compatible benchmarks so every newly created benchmark
        // immediately gets normalized 0..1 progress bars, pooled logit lift, and cross-benchmark alignment.
        if crate::db::supports_log_gap_score(&bench.official_scorer)
            && self.db.get_scorer(&bench.benchmark_id, crate::pooled_lift::LIFT_SCORER)?.is_none()
        {
            let mut lg = ScorerRecord {
                benchmark_id: bench.benchmark_id.clone(),
                scorer_id: crate::pooled_lift::LIFT_SCORER.to_string(),
                direction: "higher".to_string(),
                unit: "log_gap_0_1".to_string(),
                description: crate::db::LOG_GAP_DESCRIPTION.to_string(),
                plugin_path: None,
                floor_kind: "fixed".to_string(),
                floor: Some(0.0),
                ceiling: Some(1.0),
            };
            if let Ok(path) = self.scorers.resolve_plugin_path(&lg) {
                if let Ok(meta) = self.scorers.describe_plugin(&path).await {
                    lg.direction = meta.direction;
                    lg.unit = meta.unit;
                    lg.description = meta.description;
                    lg.floor_kind = meta.floor_kind;
                    lg.floor = meta.floor;
                    lg.ceiling = meta.ceiling;
                }
                self.db.register_scorer(&lg)?;
            }
        }
        if let Some(items) = &items {
            self.db.set_benchmark_items(&bench.benchmark_id, items)?;
        }
        let mut out = json!({
            "benchmark_id": bench.benchmark_id,
            "type": bench.bench_type,
            "version": bench.current_version,
            "current_version": bench.current_version,
            "status": bench.status,
            "official_scorer": bench.official_scorer,
            "measurement_class": req.measurement_class,
        });
        if let Some(items) = &items {
            out["items"] = item_count(items);
        }
        if let Some(who) = caller {
            out["ok"] = json!(true);
            out["applied"] = json!(true);
            out["owner"] = json!(who);
            out["github_repo"] = json!(code.as_ref().map(|c| c.repo.clone()));
            out["code_ref"] = self.benchmark_code_json(&bench.benchmark_id)?;
            out["control_type"] = json!(self.db.get_control_type(&bench.benchmark_id)?);
        }
        Ok(out)
    }

    /// The benchmark-owner guard on every call that changes a benchmark: an authenticated caller who does not own the
    /// benchmark is refused with not_owner. Auth off (None) and an unknown benchmark pass (the call's own answer for
    /// an unknown id stands).
    pub fn benchmark_guard(&self, benchmark_id: &str, caller: Option<&str>) -> LedgerResult<Option<Value>> {
        let Some(who) = caller else { return Ok(None) };
        match self.db.benchmark_owner(benchmark_id)? {
            None => Ok(None),
            Some(owner) if owner.as_deref() == Some(who) => Ok(None),
            Some(owner) => Ok(Some(refused(
                "not_owner",
                format!("{benchmark_id} is owned by {}; only the owner may change it", owner.as_deref().unwrap_or("nobody")),
                json!({"benchmark_id": benchmark_id, "owner": owner, "caller": who}),
            ))),
        }
    }

    pub fn set_benchmark_delta_min_as(&self, id: &str, req: SetDeltaMinReq, caller: Option<&str>) -> LedgerResult<Value> {
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        self.set_benchmark_delta_min(id, req)
    }

    pub fn set_control_type_as(&self, id: &str, req: SetControlTypeReq, caller: Option<&str>) -> LedgerResult<Value> {
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        self.set_control_type(id, req)
    }

    pub fn set_inference_engine_as(&self, id: &str, req: SetInferenceEngineReq, caller: Option<&str>) -> LedgerResult<Value> {
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        self.set_inference_engine(id, req)
    }

    pub fn set_measurement_class_as(&self, id: &str, req: SetMeasurementClassReq, caller: Option<&str>) -> LedgerResult<Value> {
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        self.set_measurement_class(id, req)
    }

    pub fn set_benchmark_status_as(&self, id: &str, req: SetBenchmarkStatusReq, caller: Option<&str>) -> LedgerResult<Value> {
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        self.set_benchmark_status(id, req)
    }

    pub fn create_benchmark_version_as(
        &self,
        id: &str,
        req: CreateBenchmarkVersionReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        self.create_benchmark_version(id, req)
    }

    /// `register_scorer` on behalf of `caller`. The plugin is one installed here, or the one in the owner's repo at
    /// `code_ref`, which is read and never run (repo_scorer.rs); its bounds are checked. Authenticated: benchmark owner only
    /// (not_owner), a `plugin_path` stays inside the scorers folder (plugin_path_not_allowed), `unit` and `code_ref {repo, commit, path?}` are required and the repo, commit and path (when given)
    /// must exist on their code host, GitHub or a configured GitLab (code_not_found). A given code_ref is recorded either
    /// way, its `host` folded into `repo`.
    pub async fn register_scorer_as(&self, id: &str, req: RegisterScorerReq, caller: Option<&str>) -> LedgerResult<Value> {
        let b = self.db.get_benchmark(id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {id}")))?;
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        // The server runs the file this names: only the operator (sign-in off) may name one outside the scorers folder.
        if caller.is_some()
            && let Some(path) = req.plugin_path.as_deref().filter(|p| !p.is_empty() && !self.scorers.in_scorers_dir(p))
        {
            return Ok(refused(
                "plugin_path_not_allowed",
                "plugin_path must name a file in the server's scorers folder; for a plugin in your own repo leave it out and cite code_ref",
                json!({ "plugin_path": path }),
            ));
        }
        let host_hint = req.code_ref.as_ref().and_then(|c| c.host.as_deref());
        let code = req.code_ref.as_ref().map(|c| self.normalize_code_ref(c.qualified())).filter(|c| c.repo_commit().is_some());
        let mut scorer = ScorerRecord {
            benchmark_id: b.benchmark_id.clone(),
            scorer_id: req.scorer_id.clone(),
            direction: req.direction.clone(),
            unit: req.unit.clone(),
            description: req.description.clone(),
            plugin_path: req.plugin_path.clone(),
            floor_kind: "none".to_string(),
            floor: None,
            ceiling: None,
        };
        let installed = self.scorers.resolve_plugin_path(&scorer).ok();
        if let Some(path) = &installed {
            if let Ok(meta) = self.scorers.describe_plugin(path).await {
                meta.check_bounds()?;
                (scorer.floor_kind, scorer.floor, scorer.ceiling) = (meta.floor_kind, meta.floor, meta.ceiling);
                if scorer.unit.is_empty() && caller.is_none() {
                    scorer.unit = meta.unit;
                }
                if scorer.description.is_empty() {
                    scorer.description = meta.description;
                }
            }
        } else {
            let found = match &code {
                Some(c) => self.repo_scorer(c, host_hint, &req.scorer_id).await?,
                None => None,
            };
            let Some(found) = found else {
                return Err(LedgerError::BadRequest(format!("unknown scorer plugin: {}", req.scorer_id)));
            };
            crate::scorers::check_bounds_contract(&req.scorer_id, &found.floor_kind, found.floor, found.ceiling)?;
            (scorer.floor_kind, scorer.floor, scorer.ceiling) = (found.floor_kind, found.floor, found.ceiling);
        }
        if caller.is_some() {
            if req.unit.trim().is_empty() {
                return Err(LedgerError::BadRequest("unit is required".into()));
            }
            let Some(c) = &code else {
                return Ok(self.code_required(CodeUse::Scorer, "code_ref {repo, commit, path?}", "it is the scorer plugin that computes the score",
                    Some(id), None));
            };
            if let Some(r) = self.code_refusal(CodeUse::Scorer, &c.repo, Some(&c.commit), c.path.as_deref(), host_hint, (Some(id), None)).await? {
                return Ok(r);
            }
        }

        self.db.register_scorer(&scorer)?;
        let mut out = json!({ "benchmark_id": b.benchmark_id, "official_scorer": b.official_scorer });
        if let Some(c) = &code {
            self.db.set_scorer_code_ref(id, &scorer.scorer_id, c)?;
            out["code_ref"] = self.code_json(c);
        }
        out["scorers"] = json!(self.scorer_views(&b.benchmark_id)?);
        if installed.is_none() {
            out["note"] = json!(self.not_installed(&scorer.scorer_id));
        }
        Ok(out)
    }

    /// What a scorer registered from its owner's repo still needs before it can score.
    pub(crate) fn not_installed(&self, scorer_id: &str) -> String {
        format!(
            "{scorer_id} is registered on what its file declares, but its plugin is not installed on this server, so runs have no \
             {scorer_id} score yet. Whoever runs the server puts the plugin in its scorers folder; saved runs are then scored as they are."
        )
    }

    pub async fn set_official_scorer_as(
        &self,
        id: &str,
        req: SetOfficialScorerReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        if let Some(r) = self.benchmark_guard(id, caller)? {
            return Ok(r);
        }
        self.set_official_scorer(id, req).await
    }

    /// Say whether the benchmark's control is stochastic (an LLM baseline across seeds) or deterministic (a fixed
    /// reference program with a single value). A deterministic control is read with the 1-sample engines.
    pub fn set_control_type(&self, id: &str, req: SetControlTypeReq) -> LedgerResult<Value> {
        check_control_type(&req.control_type)?;
        self.db.set_control_type(id, &req.control_type)?;
        Ok(json!({ "benchmark_id": id, "control_type": req.control_type }))
    }

    /// Choose the engine that turns a cell's runs into its interval (see inference.rs). welch_t is the default.
    pub fn set_inference_engine(&self, id: &str, req: SetInferenceEngineReq) -> LedgerResult<Value> {
        if !crate::inference::ENGINES.contains(&req.inference_engine.as_str()) {
            return Err(LedgerError::BadRequest(format!(
                "inference_engine must be one of {}",
                crate::inference::ENGINES.join(", ")
            )));
        }
        self.db.set_inference_engine(id, &req.inference_engine)?;
        self.db.set_inference_engine_chosen(id, true)?;
        Ok(json!({ "benchmark_id": id, "inference_engine": req.inference_engine }))
    }

    /// Classify a benchmark. The current official scorer must fit the class (change the scorer first, or both together
    /// by promoting a fitting scorer before the class).
    pub fn set_measurement_class(&self, id: &str, req: SetMeasurementClassReq) -> LedgerResult<Value> {
        let b = self
            .db
            .get_benchmark(id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {id}")))?;
        check_class_fit(&req.measurement_class, &b.official_scorer)?;
        self.db.set_measurement_class(id, Some(&req.measurement_class))?;
        Ok(json!({ "benchmark_id": id, "measurement_class": req.measurement_class, "official_scorer": b.official_scorer }))
    }

    pub fn set_benchmark_status(
        &self,
        benchmark_id: &str,
        req: SetBenchmarkStatusReq,
    ) -> LedgerResult<Value> {
        let reason = req.reason.trim();
        if reason.is_empty() {
            return Err(LedgerError::BadRequest("reason is required".into()));
        }
        let b = self
            .db
            .set_benchmark_status(benchmark_id, &req.status, reason)?;
        Ok(json!({
            "benchmark_id": b.benchmark_id,
            "version": b.current_version,
            "status": b.status,
            "status_reason": b.status_reason,
        }))
    }

    /// Corrects a benchmark's description and keeps the old text. Nothing else about the benchmark changes. None when the
    /// benchmark says this already.
    pub(crate) fn set_benchmark_description(&self, id: &str, description: &str, reason: Option<&str>, caller: Option<&str>) -> LedgerResult<Option<Value>> {
        let description = description.trim();
        if description.is_empty() {
            return Ok(Some(refused("FIELD_REQUIRED", "description must not be empty", json!({"field": "description"}))));
        }
        let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) else {
            return Ok(Some(refused("FIELD_REQUIRED", "reason is required with description", json!({"field": "reason"}))));
        };
        let previous = self.db.set_benchmark_description(id, description, reason, caller.unwrap_or(LOCAL_USER))?;
        Ok(previous.map(|previous| json!({"description": description, "previous_description": previous})))
    }

    pub fn create_benchmark_version(
        &self,
        benchmark_id: &str,
        req: CreateBenchmarkVersionReq,
    ) -> LedgerResult<Value> {
        if req.version.trim().is_empty() {
            return Err(LedgerError::BadRequest("version is required".into()));
        }
        let items = match req.items.map(read_items).transpose() {
            Ok(items) => items,
            Err(refusal) => return Ok(refusal),
        };
        let fixes = req.fixes_challenges.unwrap_or_default();
        let (b, prev, fixed) = match self.db.create_benchmark_version(benchmark_id, req.version.trim(), req.reason.trim(), &fixes)? {
            Ok(published) => published,
            Err(refusal) => return Ok(refusal),
        };
        let versions = self.db.list_benchmark_versions(benchmark_id)?;
        let mut out = json!({
            "benchmark_id": b.benchmark_id,
            "current_version": b.current_version,
            "prior_version": prev,
            "versions": versions,
        });
        // without items the new version keeps those of the old one
        if let Some(items) = &items {
            self.db.set_benchmark_items(benchmark_id, items)?;
            out["items"] = item_count(items);
        }
        if !fixed.is_empty() {
            let names = self.db.user_names()?;
            out["fixes_challenges"] = fixed
                .iter()
                .map(|c| json!({"challenge_id": c.challenge_id, "title": c.title, "raised_by": c.raised_by, "raised_by_name": display_name(&names, &c.raised_by)}))
                .collect();
            self.benchmark_changed(benchmark_id);
        }
        Ok(out)
    }

    pub async fn list_rerun_candidates(
        &self,
        benchmark_id: &str,
        from_version: Option<&str>,
        model: Option<&str>,
    ) -> LedgerResult<Value> {
        let b = self
            .db
            .get_benchmark(benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))?;
        let from_rev = from_version
            .map(str::to_string)
            .or_else(|| b.prior_flawed_version.clone())
            .unwrap_or_else(|| b.current_version.clone());
        // No model: every model with runs on the benchmark answers, never a silent default.
        let models = match model {
            Some(m) => vec![m.to_string()],
            None => self.models_with_data(std::slice::from_ref(&b.benchmark_id))?,
        };
        let mut by_model = Vec::with_capacity(models.len());
        for m in &models {
            let old_rank = self
                .rank_benchmark(benchmark_id, Some(&b.official_scorer), m, Some(&from_rev))
                .await?;
            let candidates: Vec<Value> = old_rank
                .rankings
                .into_iter()
                .filter(|r| r.ci.verdict == "NOISE" || r.ci.verdict == "SIGNIFICANT_HARM")
                .map(|r| {
                    json!({
                        "theory_id": r.theory_id,
                        "name": r.name,
                        "old_verdict": r.ci.verdict,
                        "delta_signed": r.ci.delta_signed,
                        "ci90": r.ci.ci90,
                    })
                })
                .collect();
            by_model.push(json!({"model": m, "rerun_candidates": candidates}));
        }
        let mut out = json!({
            "benchmark_id": b.benchmark_id,
            "from_version": from_rev,
            "target_version": b.current_version,
        });
        match model {
            Some(m) => {
                out["model"] = json!(m);
                out["rerun_candidates"] = by_model.pop().map(|v| v["rerun_candidates"].clone()).unwrap_or(json!([]));
            }
            None => {
                out["models"] = json!(models);
                out["by_model"] = json!(by_model);
            }
        }
        Ok(out)
    }

    // --- Model scope (a read that omits model answers for every model with data, or refuses naming them) ---

    /// The models the ledger holds runs for on any of `benchmark_ids`, sorted.
    pub fn models_with_data(&self, benchmark_ids: &[String]) -> LedgerResult<Vec<String>> {
        let set: BTreeSet<String> = self
            .db
            .run_models_by_benchmark()?
            .into_iter()
            .filter(|(b, _)| benchmark_ids.iter().any(|x| x == b))
            .map(|(_, m)| m)
            .collect();
        Ok(set.into_iter().collect())
    }

    /// The models a theory has runs for, sorted.
    pub fn theory_models(&self, theory_id: &str) -> LedgerResult<Vec<String>> {
        let set: BTreeSet<String> = self
            .db
            .list_runs(None, None, None, None, Some(theory_id), None, None)?
            .into_iter()
            .map(|r| r.model)
            .collect();
        Ok(set.into_iter().collect())
    }

    /// The `model_required` refusal of a read that answers for exactly one model when none was given. It lists the
    /// models with data (details.models) so the caller can pick one; it never picks one itself.
    pub fn model_required(&self, what: &str, benchmark_id: &str) -> LedgerResult<Value> {
        let models = self.models_with_data(&[benchmark_id.to_string()])?;
        let list = if models.is_empty() { "none".to_string() } else { models.join(", ") };
        Ok(refused(
            "model_required",
            format!("{what} answers for one model: pass model (models with data on {benchmark_id}: {list})"),
            json!({"benchmark_id": benchmark_id, "models": models}),
        ))
    }

    /// score_runs: one benchmark ranked through one scorer for one model. With no model it refuses (model_required).
    pub async fn score_runs(&self, benchmark_id: &str, req: &crate::models::ScoreRunsReq) -> LedgerResult<Value> {
        if self.db.get_benchmark(benchmark_id)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")));
        }
        let Some(model) = req.model.as_deref() else {
            return self.model_required("score_runs", benchmark_id);
        };
        let ranking = self
            .rank_benchmark_filtered(benchmark_id, Some(&req.scorer_id), model, req.version.as_deref(), req.certified_only == Some(true))
            .await?;
        Ok(serde_json::to_value(&ranking)?)
    }

    // --- Scorers & Ranking ---

    /// Re-read every registered scorer's `--describe` and store its current bounds contract, so a plugin that gained
    /// (or changed) its meaningful zero is picked up at startup without re-registering it. Returns how many changed.
    pub async fn refresh_scorer_contracts(&self) -> LedgerResult<usize> {
        let mut changed = 0;
        for mut s in self.db.all_scorers()? {
            let Ok(path) = self.scorers.resolve_plugin_path(&s) else { continue };
            let Ok(meta) = self.scorers.describe_plugin(&path).await else { continue };
            if meta.check_bounds().is_err() {
                continue;
            }
            if (s.floor_kind.as_str(), s.floor, s.ceiling) != (meta.floor_kind.as_str(), meta.floor, meta.ceiling) {
                s.floor_kind = meta.floor_kind;
                s.floor = meta.floor;
                s.ceiling = meta.ceiling;
                self.db.register_scorer(&s)?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Every distinct scorer plugin in use, with its live `--describe` (including its explanation of how the score is
    /// calculated), its unit and code as the benchmarks registered them, the benchmarks that use it, and which scorers each
    /// measurement class allows as official.
    pub async fn list_scorers(&self) -> LedgerResult<Value> {
        let official: std::collections::HashMap<String, String> = self
            .db
            .list_benchmarks(None, None)?
            .into_iter()
            .map(|b| (b.benchmark_id, b.official_scorer))
            .collect();
        let mut by_id: std::collections::BTreeMap<String, Vec<ScorerRecord>> = std::collections::BTreeMap::new();
        for s in self.db.all_scorers()? {
            by_id.entry(s.scorer_id.clone()).or_default().push(s);
        }
        let mut out = Vec::with_capacity(by_id.len());
        for (id, records) in by_id {
            let first = &records[0];
            let meta = match self.scorers.resolve_plugin_path(first) {
                Ok(path) => self.scorers.describe_plugin(&path).await.ok(),
                Err(_) => None,
            };
            let mut code = None;
            for r in &records {
                code = code.or(self.db.scorer_code_ref(&r.benchmark_id, &id)?);
            }
            let unit = records.iter().map(|r| r.unit.clone()).find(|u| !u.is_empty());
            let benchmarks: Vec<Value> = records
                .iter()
                .map(|r| json!({"benchmark_id": r.benchmark_id, "official": official.get(&r.benchmark_id) == Some(&id)}))
                .collect();
            out.push(json!({
                "scorer_id": id,
                "direction": meta.as_ref().map(|m| m.direction.clone()).unwrap_or_else(|| first.direction.clone()),
                "unit": unit.or_else(|| meta.as_ref().map(|m| m.unit.clone())).unwrap_or_default(),
                "code_ref": code.map(|c| self.code_json(&c)),
                "description": meta.as_ref().map(|m| m.description.clone()).unwrap_or_else(|| first.description.clone()),
                "explanation": meta.as_ref().map(|m| m.explanation.clone()).unwrap_or_default(),
                "doc": meta.as_ref().map(|m| m.doc.clone()).unwrap_or(Value::Null),
                "applies_to": meta.as_ref().map(|m| m.applies_to.clone()).unwrap_or_default(),
                "floor_kind": first.floor_kind,
                "floor": first.floor,
                "ceiling": first.ceiling,
                "plugin_found": meta.is_some(),
                "benchmarks": benchmarks,
            }));
        }
        let classes: serde_json::Map<String, Value> = MEASUREMENT_CLASSES.iter().map(|(c, s)| (c.to_string(), json!(s))).collect();
        Ok(json!({ "measurement_classes": classes, "scorers": out }))
    }

    /// Run a scorer plugin on a small hand-made batch (the viewer's "try it" widget). Nothing is stored. The item priors
    /// are computed from the batch's control runs exactly as the ledger does for real runs.
    pub async fn try_scorer(&self, scorer_id: &str, req: crate::models::TryScorerReq) -> LedgerResult<Value> {
        let record = self
            .db
            .all_scorers()?
            .into_iter()
            .find(|s| s.scorer_id == scorer_id)
            .ok_or_else(|| LedgerError::NotFound(format!("unknown scorer: {scorer_id}")))?;
        let path = self.scorers.resolve_plugin_path(&record)?;
        let outcomes_of = |run: &Value| run["outcomes"].as_array().map(|a| a.len()).unwrap_or(0);
        let total: usize = req.runs.iter().chain(req.control_runs.iter()).map(outcomes_of).sum();
        if req.runs.len() + req.control_runs.len() > 40 || total > 2000 {
            return Err(LedgerError::BadRequest("too large for a trial: at most 40 runs and 2000 outcomes".into()));
        }
        // Jeffreys-smoothed pass probability and bits per item, from the control runs (as stats::compute_priors does).
        let mut item_ids = std::collections::BTreeSet::new();
        for r in &req.control_runs {
            for o in r["outcomes"].as_array().into_iter().flatten() {
                if let Some(id) = o["item_id"].as_str() {
                    item_ids.insert(id.to_string());
                }
            }
        }
        let n = req.control_runs.len();
        let r4 = |x: f64| (x * 10000.0).round() / 10000.0;
        let mut priors = serde_json::Map::new();
        for id in item_ids {
            let k = req
                .control_runs
                .iter()
                .filter(|r| r["outcomes"].as_array().into_iter().flatten().any(|o| o["item_id"] == id.as_str() && o["status"] == "passed"))
                .count();
            let p = (k as f64 + 0.5) / (n as f64 + 1.0);
            priors.insert(
                id.clone(),
                json!({"item_id": id, "n_controls": n, "k_passed": k, "p_hat": r4(p),
                       "pass_bits": r4((1.0 / p).log2()), "fail_bits": r4(-(1.0 / (1.0 - p)).log2())}),
            );
        }
        let text = |k: &str, d: &str| req.benchmark.as_ref().and_then(|b| b[k].as_str()).unwrap_or(d).to_string();
        let payload = json!({
            "benchmark": {
                "benchmark_id": "try-it",
                "type": text("type", "spec_fidelity"),
                "official_scorer": text("official_scorer", scorer_id),
                "measurement_class": text("measurement_class", ""),
                "current_version": "v1",
            },
            "priors": priors,
            "control_runs": req.control_runs,
            "runs": req.runs,
        });
        let output = self.scorers.run_raw(&path, &payload).await?;
        Ok(json!({ "ok": true, "input": payload, "output": output }))
    }

    pub async fn register_scorer(&self, benchmark_id: &str, req: RegisterScorerReq) -> LedgerResult<Value> {
        self.register_scorer_as(benchmark_id, req, None).await
    }

    /// A scorer as the ledger knows it, on `benchmark_id`: as registered there, else as another benchmark registered it,
    /// else as its installed plugin describes itself. With it, the code the registration cites. None for an unknown one.
    pub(crate) async fn known_scorer(&self, benchmark_id: &str, scorer_id: &str) -> LedgerResult<Option<(ScorerRecord, Option<CodeRef>)>> {
        let registered = match self.db.get_scorer(benchmark_id, scorer_id)? {
            Some(s) => Some(s),
            None => self.db.all_scorers()?.into_iter().find(|s| s.scorer_id == scorer_id),
        };
        if let Some(mut s) = registered {
            let code = self.db.scorer_code_ref(&s.benchmark_id, scorer_id)?;
            s.benchmark_id = benchmark_id.to_string();
            return Ok(Some((s, code)));
        }
        let Some(path) = self.scorers.installed(scorer_id) else { return Ok(None) };
        let meta = self.scorers.describe_plugin(&path).await?;
        meta.check_bounds()?;
        Ok(Some((
            ScorerRecord {
                benchmark_id: benchmark_id.to_string(),
                scorer_id: scorer_id.to_string(),
                direction: meta.direction,
                unit: meta.unit,
                description: meta.description,
                plugin_path: None,
                floor_kind: meta.floor_kind,
                floor: meta.floor,
                ceiling: meta.ceiling,
            },
            None,
        )))
    }

    pub async fn rank_benchmark(
        &self,
        benchmark_id: &str,
        scorer_id_override: Option<&str>,
        model: &str,
        rev_override: Option<&str>,
    ) -> LedgerResult<BenchmarkRanking> {
        self.rank_benchmark_filtered(benchmark_id, scorer_id_override, model, rev_override, false).await
    }

    /// `rank_benchmark`, optionally narrowed to certified runs. Every run counts by default; `certified_only` keeps only
    /// the runs (controls included) the benchmark's owner certified. Each row says how many of its runs are certified and
    /// who reproduced the theory.
    pub async fn rank_benchmark_filtered(
        &self,
        benchmark_id: &str,
        scorer_id_override: Option<&str>,
        model: &str,
        rev_override: Option<&str>,
        certified_only: bool,
    ) -> LedgerResult<BenchmarkRanking> {
        let b = self
            .db
            .get_benchmark(benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))?;
        let scorer_id = scorer_id_override.unwrap_or(&b.official_scorer);
        let scorer = self
            .db
            .get_scorer(&b.benchmark_id, scorer_id)?
            .ok_or_else(|| {
                LedgerError::NotFound(format!(
                    "scorer {scorer_id} not registered on {benchmark_id}"
                ))
            })?;
        self.rank_by(&b, &scorer, model, rev_override, certified_only).await
    }

    /// The score of each of these runs of one benchmark version and model: the saved ones, or, when one is not saved,
    /// worked out from the outcomes against the controls among them.
    async fn scores_of(&self, b: &BenchmarkRecord, scorer: &ScorerRecord, runs: &[RunRecord]) -> LedgerResult<HashMap<String, CachedScore>> {
        if let Some(saved) = self.scorers.saved_scores(&self.db, b, scorer, runs)? {
            return Ok(saved);
        }
        let runs = self.db.with_outcomes(runs.to_vec())?;
        let controls: Vec<_> = runs.iter().filter(|r| r.run.arm == "CONTROL").cloned().collect();
        self.scorers.score_runs_batch(&self.db, b, scorer, &compute_priors(&controls), &controls, &runs).await
    }

    /// The theories on a benchmark ranked as `scorer` scores their saved outcomes, registered there or not.
    pub(crate) async fn rank_by(
        &self,
        b: &BenchmarkRecord,
        scorer: &ScorerRecord,
        model: &str,
        rev_override: Option<&str>,
        certified_only: bool,
    ) -> LedgerResult<BenchmarkRanking> {
        let rev = rev_override.unwrap_or(&b.current_version);
        let mut ok_runs = self.db.list_runs(Some(&b.benchmark_id), Some(rev), Some(model), None, None, Some("ok"), None)?;
        let certs = self.db.run_certifications(&b.benchmark_id)?;
        let certified = |run_id: &str| certs.get(run_id).is_some_and(|c| c.0);
        if certified_only {
            ok_runs.retain(|r| certified(&r.run_id));
        }

        let score_map = self.scores_of(b, scorer, &ok_runs).await?;

        let ctrl_scored: Vec<(&RunRecord, f64)> = ok_runs
            .iter()
            .filter(|r| r.arm == "CONTROL")
            .filter_map(|r| score_map.get(&r.run_id).map(|s| (r, s.value)))
            .collect();

        let mut ctrl_vals: Vec<f64> = ctrl_scored.iter().map(|(_, v)| r4(*v)).collect();
        ctrl_vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        let control_mean = if !ctrl_vals.is_empty() {
            Some(r4(mean(&ctrl_vals)))
        } else {
            None
        };
        let control_median = if !ctrl_vals.is_empty() {
            Some(r4(median(&ctrl_vals)))
        } else {
            None
        };

        // Count failed/timeout/invalid runs per theory for this (benchmark, rev, model)
        let mut all_model_runs = self
            .db
            .list_runs(Some(&b.benchmark_id), Some(rev), Some(model), None, None, None, None)?;
        if certified_only {
            all_model_runs.retain(|r| certified(&r.run_id));
        }
        let mut fail_counts: BTreeMap<String, usize> = BTreeMap::new();
        for r in &all_model_runs {
            if r.status != "ok" && r.status != "running" {
                if let Some(ref tid) = r.theory_id {
                    *fail_counts.entry(tid.clone()).or_insert(0) += 1;
                }
            }
        }

        let mut theory_ids = BTreeSet::new();
        for r in &ok_runs {
            if let Some(ref tid) = r.theory_id {
                theory_ids.insert(tid.clone());
            }
        }

        let mut rows = Vec::new();
        let mut theories = self.db.theories_run_on(&b.benchmark_id)?;
        for tid in theory_ids {
            let (name, theory_owner, counts) = theories.remove(&tid).unwrap_or_else(|| (tid.clone(), None, true));
            // A theory is ranked only on its questions' linked benchmarks; other runs stay as history.
            if !counts {
                continue;
            }
            let arm_scored: Vec<(&RunRecord, f64)> = ok_runs
                .iter()
                .filter(|r| r.theory_id.as_deref() == Some(tid.as_str()))
                .filter_map(|r| score_map.get(&r.run_id).map(|s| (r, s.value)))
                .collect();
            let mut arm_vals: Vec<f64> = arm_scored.iter().map(|(_, v)| r4(*v)).collect();
            arm_vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let arm_median = if !arm_vals.is_empty() {
                Some(r4(median(&arm_vals)))
            } else {
                None
            };
            let n_failed = *fail_counts.get(&tid).unwrap_or(&0);
            let ci = compute_ci90(&scorer.direction, &ctrl_scored, &arm_scored);
            let theirs = || ok_runs.iter().filter(|r| r.theory_id.as_deref() == Some(tid.as_str()));
            let certified_runs = theirs().filter(|r| certified(&r.run_id)).count();
            let reproduced_by: Vec<String> = theirs()
                .filter_map(|r| certs.get(&r.run_id).and_then(|c| c.1.clone()))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let submitters: BTreeSet<String> = theirs().filter_map(|r| r.submitted_by.clone()).collect();
            let mut contributors_set: BTreeSet<String> = submitters.clone();
            if let Some(ref owner) = theory_owner {
                contributors_set.insert(owner.clone());
            }
            for rep in &reproduced_by {
                contributors_set.insert(rep.clone());
            }
            let contributors: Vec<String> = contributors_set.into_iter().collect();
            let notable_result = ci.verdict == "SIGNIFICANT_GAIN" && certified_runs == 0;
            let badge = notable_result.then(|| "Notable Result".to_string());
            rows.push((tid, name, arm_median, arm_vals, n_failed, ci, certified_runs, reproduced_by, submitters, theory_owner, contributors, notable_result, badge));
        }

        rows.sort_by(|a, b| {
            let da = a.5.delta_signed.unwrap_or(-999.0);
            let db_v = b.5.delta_signed.unwrap_or(-999.0);
            db_v.partial_cmp(&da)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        let names = self.db.user_names()?;
        let rankings: Vec<RankedTheoryRow> = rows
            .into_iter()
            .enumerate()
            .map(
                |(idx, (theory_id, name, treatment_median, treatment_values, n_failed, ci, certified_runs, reproduced_by, submitters, theory_owner, contributors, notable_result, badge))| {
                    RankedTheoryRow {
                        rank: idx + 1,
                        theory_id,
                        name,
                        treatment_median,
                        treatment_values,
                        n_failed,
                        certified_runs,
                        reproduced_by,
                        submitters: submitters
                            .into_iter()
                            .map(|id| crate::models::Person { name: display_name(&names, &id), id })
                            .collect(),
                        theory_owner,
                        contributors,
                        notable_result,
                        badge,
                        ci,
                    }
                },
            )
            .collect();

        let points: Vec<crate::models::RunScorePoint> = all_model_runs
            .iter()
            .filter(|r| r.status != "running")
            .map(|r| crate::models::RunScorePoint {
                run_id: r.run_id.clone(),
                arm: r.arm.clone(),
                theory_id: r.theory_id.clone(),
                score: score_map.get(&r.run_id).map(|s| r4(s.value)),
                tokens: r.tokens,
                agent_time_s: r4(r.agent_time_s),
                status: r.status.clone(),
                submitted_by: r.submitted_by.clone(),
                submitted_by_name: r.submitted_by_name.clone(),
            })
            .collect();

        let uncertified_controls: Vec<String> = ctrl_scored
            .iter()
            .filter(|(r, _)| !certified(&r.run_id))
            .map(|(r, _)| r.run_id.clone())
            .collect();

        Ok(BenchmarkRanking {
            benchmark_id: b.benchmark_id.clone(),
            benchmark_rev: rev.to_string(),
            status: b.status.clone(),
            scorer_id: scorer.scorer_id.clone(),
            is_official_scorer: scorer.scorer_id == b.official_scorer,
            direction: scorer.direction.clone(),
            control_n: ctrl_scored.len(),
            control_mean,
            control_median,
            control_values: ctrl_vals,
            uncertified_controls,
            points,
            rankings,
        })
    }

    pub async fn set_official_scorer(
        &self,
        benchmark_id: &str,
        req: SetOfficialScorerReq,
    ) -> LedgerResult<Value> {
        if let Some(class) = self.db.get_measurement_class(benchmark_id)? {
            check_class_fit(&class, &req.scorer_id)?;
        }
        self.make_scorer_official(benchmark_id, req).await
    }

    /// Makes a registered scorer official and answers with the new ranking. The measurement class is not asked: it lists
    /// the shipped scorers only, and an owner may make a scorer of their own official.
    pub(crate) async fn make_scorer_official(&self, benchmark_id: &str, req: SetOfficialScorerReq) -> LedgerResult<Value> {
        if self.db.get_benchmark(benchmark_id)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")));
        }
        if self
            .db
            .get_scorer(benchmark_id, &req.scorer_id)?
            .is_none()
        {
            return Err(LedgerError::NotFound(format!(
                "scorer {} not registered on {}",
                req.scorer_id, benchmark_id
            )));
        }
        let prev = self.db.set_official_scorer(benchmark_id, &req.scorer_id)?;
        // The re-rank: the given model's ranking, else every model with runs on the benchmark (by_model). The change is made
        // by now, so a ranking that cannot be worked out yet is left out with a note.
        let mut unscored = false;
        let mut val = match req.model.as_deref() {
            Some(model) => match scored(self.rank_benchmark(benchmark_id, Some(&req.scorer_id), model, None).await)? {
                Some(r) => serde_json::to_value(&r)?,
                None => {
                    unscored = true;
                    json!({"benchmark_id": benchmark_id, "scorer_id": req.scorer_id, "is_official_scorer": true})
                }
            },
            None => {
                let models = self.models_with_data(&[benchmark_id.to_string()])?;
                let mut by_model = Vec::with_capacity(models.len());
                for m in &models {
                    let Some(r) = scored(self.rank_benchmark(benchmark_id, Some(&req.scorer_id), m, None).await)? else {
                        unscored = true;
                        continue;
                    };
                    let mut r = serde_json::to_value(&r)?;
                    r["model"] = json!(m);
                    by_model.push(r);
                }
                json!({"benchmark_id": benchmark_id, "scorer_id": req.scorer_id, "models": models, "by_model": by_model})
            }
        };
        if let Some(obj) = val.as_object_mut() {
            if unscored {
                obj.insert("note".into(), json!(not_scored(&req.scorer_id)));
            }
            obj.insert("previous_official_scorer".into(), json!(prev));
            if !req.reason.is_empty() {
                obj.insert("reason".into(), json!(req.reason));
            }
        }
        Ok(val)
    }

    // --- Controls & Leaderboard ---

    pub async fn get_controls_summary(
        &self,
        model: Option<&str>,
        benchmark_id: Option<&str>,
        version: Option<&str>,
        scorer_id: Option<&str>,
    ) -> LedgerResult<Value> {
        self.get_controls_by_model(model, benchmark_id, version, scorer_id, false).await
    }

    /// One model's baseline controls on one benchmark or on every active one: `{model, controls:[per benchmark]}`. This
    /// is the old shape of `get_controls_summary`, still served at GET /api/v1/controls until the viewer moves to
    /// `benchmark_controls`. `certified_only` keeps only the controls the benchmark's owner certified.
    pub async fn get_controls_by_model(
        &self,
        model: Option<&str>,
        benchmark_id: Option<&str>,
        version: Option<&str>,
        scorer_id: Option<&str>,
        certified_only: bool,
    ) -> LedgerResult<Value> {
        let benchmarks = if let Some(bid) = benchmark_id {
            let b = self
                .db
                .get_benchmark(bid)?
                .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {bid}")))?;
            vec![b]
        } else {
            self.db.list_benchmarks(Some("active"), None)?
        };
        // No model: one {model, controls} per model with runs on these benchmarks, never a silent default.
        let models = match model {
            Some(m) => vec![m.to_string()],
            None => self.models_with_data(&benchmarks.iter().map(|b| b.benchmark_id.clone()).collect::<Vec<_>>())?,
        };
        let mut by_model = Vec::with_capacity(models.len());
        for m in &models {
            let mut controls = Vec::with_capacity(benchmarks.len());
            for b in &benchmarks {
                let ver = version.unwrap_or(&b.current_version);
                let sid = scorer_id.unwrap_or(&b.official_scorer);
                controls.push(self.control_stats(b, ver, sid, m, certified_only).await?);
            }
            by_model.push(json!({"model": m, "controls": controls}));
        }
        if model.is_some() {
            return Ok(by_model.pop().expect("one model"));
        }
        Ok(json!({
            "model": null,
            "models": models,
            "by_model": by_model,
        }))
    }

    /// One benchmark, every model: the baseline controls and variance of each model the ledger holds runs for, in one
    /// call (`{benchmark_id, version, scorer_id, models:[{model, n_ok, mean, sd, cv_pct, variance_band, ...}]}`). A
    /// model with no control on the benchmark reports n_ok 0 and variance_band "missing". `model` narrows to one model,
    /// `certified_only` to the controls the benchmark's owner certified. Benchmarks are never compared with each other.
    pub async fn benchmark_controls(
        &self,
        benchmark_id: &str,
        model: Option<&str>,
        version: Option<&str>,
        scorer_id: Option<&str>,
        certified_only: bool,
    ) -> LedgerResult<Value> {
        let b = self
            .db
            .get_benchmark(benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))?;
        let ver = version.unwrap_or(&b.current_version);
        let sid = scorer_id.unwrap_or(&b.official_scorer);
        let mut models = Vec::new();
        for m in self.db.run_models()?.into_iter().filter(|m| model.is_none_or(|x| x == m)) {
            let mut row = self.control_stats(&b, ver, sid, &m, certified_only).await?;
            if let Some(obj) = row.as_object_mut() {
                for k in ["benchmark_id", "version", "scorer_id"] {
                    obj.remove(k);
                }
            }
            row["model"] = json!(m);
            models.push(row);
        }
        Ok(json!({
            "benchmark_id": b.benchmark_id,
            "version": ver,
            "scorer_id": sid,
            "certified_only": certified_only,
            "models": models,
        }))
    }

    /// The control statistics of one (benchmark, version, scorer, model) cell.
    async fn control_stats(
        &self,
        b: &BenchmarkRecord,
        ver: &str,
        sid: &str,
        model: &str,
        certified_only: bool,
    ) -> LedgerResult<Value> {
        let ok_runs = self
            .db
            .load_runs_with_outcomes(&b.benchmark_id, ver, model, "ok")?;
        let certs = if certified_only { Some(self.db.run_certifications(&b.benchmark_id)?) } else { None };
        let ctrl_runs: Vec<_> = ok_runs
            .into_iter()
            .filter(|r| r.run.arm == "CONTROL")
            .filter(|r| certs.as_ref().is_none_or(|c| c.get(&r.run.run_id).is_some_and(|x| x.0)))
            .collect();
        if ctrl_runs.is_empty() {
            return Ok(json!({
                "benchmark_id": b.benchmark_id,
                "control_type": self.db.get_control_type(&b.benchmark_id)?,
                "version": ver,
                "scorer_id": sid,
                "n_ok": 0,
                "variance_band": "missing",
            }));
        }
        let (scorer, _) = self
            .known_scorer(&b.benchmark_id, sid)
            .await?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown scorer {sid}: list_scorers lists the scorers the ledger has")))?;
        if !self.scorers.can_score(&scorer) {
            return Ok(json!({
                "benchmark_id": b.benchmark_id,
                "control_type": self.db.get_control_type(&b.benchmark_id)?,
                "version": ver,
                "scorer_id": sid,
                "n_ok": 0,
                "variance_band": "missing",
                "note": self.not_installed(sid),
            }));
        }
        let priors = compute_priors(&ctrl_runs);
        let score_map = self
            .scorers
            .score_runs_batch(&self.db, b, &scorer, &priors, &ctrl_runs, &ctrl_runs)
            .await?;
        let mut vals: Vec<f64> = ctrl_runs
            .iter()
            .filter_map(|r| score_map.get(&r.run.run_id).map(|s| r4(s.value)))
            .collect();
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n_ok = vals.len();
        let m = mean(&vals);
        let med = median(&vals);
        let sd = sample_var(&vals).sqrt();
        let cv_pct = if n_ok >= 2 && m.abs() > 1e-9 {
            Some(r4((sd / m.abs()) * 100.0))
        } else {
            None
        };
        let min_v = vals.first().copied().unwrap_or(0.0);
        let max_v = vals.last().copied().unwrap_or(0.0);
        let tok_vals: Vec<f64> = ctrl_runs
            .iter()
            .filter(|r| r.run.tokens > 0)
            .map(|r| r.run.tokens as f64)
            .collect();
        let time_vals: Vec<f64> = ctrl_runs
            .iter()
            .filter(|r| r.run.agent_time_s > 0.0)
            .map(|r| r.run.agent_time_s)
            .collect();
        let band = variance_band(n_ok, cv_pct);
        let dmin_spec = self.db.get_delta_min(&b.benchmark_id)?;
        let (dmin_mode, _, _) = self.db.get_delta_min_meta(&b.benchmark_id)?;
        let dmin = match (dmin_spec, dmin_mode.as_str()) {
            (Some(f), "relative") => Some(f * med.abs()),
            (s, _) => s,
        };
        let profile = control_profile(&vals, sid, &scorer.direction, m, &priors, &ctrl_runs, sd, dmin);
        // The scorer's meaningful zero for these controls: progress runs 0 (floor) to 1 (ceiling).
        let bounds = ctrl_runs.iter().find_map(|r| score_map.get(&r.run.run_id).and_then(|s| crate::scorers::score_bounds(&scorer, s)));
        let progress = bounds.map(|bd| {
            let p = |v: f64| r4(crate::scorers::progress_of(v, bd));
            json!({
                "floor": r4(bd.0), "ceiling": r4(bd.1),
                "control_median": p(med), "control_mean": p(m),
                "control_min": vals.iter().map(|v| p(*v)).fold(f64::INFINITY, f64::min),
                "control_max": vals.iter().map(|v| p(*v)).fold(f64::NEG_INFINITY, f64::max),
                "control_q1": p(quantile(&vals, 0.25)), "control_q3": p(quantile(&vals, 0.75)),
            })
        });
        Ok(json!({
            "floor_kind": scorer.floor_kind,
            "progress": progress,
            "control_profile": profile,
            "control_type": self.db.get_control_type(&b.benchmark_id)?,
            "benchmark_id": b.benchmark_id,
            "version": ver,
            "scorer_id": sid,
            "n_ok": n_ok,
            "mean": r4(m),
            "median": r4(med),
            "sd": r4(sd),
            "cv_pct": cv_pct,
            "min": r4(min_v),
            "max": r4(max_v),
            "values": vals,
            "median_tokens": if tok_vals.is_empty() { None } else { Some(r4(median(&tok_vals))) },
            "median_agent_time_s": if time_vals.is_empty() { None } else { Some(r4(median(&time_vals))) },
            "variance_band": band,
        }))
    }

    pub async fn top_theories(
        &self,
        model: Option<&str>,
        limit: Option<usize>,
        only_significant: Option<bool>,
        question_id: Option<&str>,
    ) -> LedgerResult<Value> {
        self.top_theories_filtered(model, limit, only_significant, question_id, None, false).await
    }

    /// `top_theories`, optionally narrowed to `benchmark_id` and/or ranked on certified runs only (`certified_only`: the
    /// runs and controls the benchmark's owner certified). With no model it answers for every model with runs on the
    /// active (question-linked) benchmarks, one `{model, by_benchmark}` each under `by_model`; it never picks a default
    /// model. Each benchmark lists, beside `top`, the theories it left out under `excluded`, each with its reason.
    pub async fn top_theories_filtered(
        &self,
        model: Option<&str>,
        limit: Option<usize>,
        only_significant: Option<bool>,
        question_id: Option<&str>,
        benchmark_id: Option<&str>,
        certified_only: bool,
    ) -> LedgerResult<Value> {
        let limit = limit.unwrap_or(5);
        let only_sig = only_significant.unwrap_or(true);
        let mut active = self.db.list_benchmarks(Some("active"), None)?;
        if let Some(bid) = benchmark_id.map(str::trim).filter(|b| !b.is_empty()) {
            self.db
                .get_benchmark(bid)?
                .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {bid}")))?;
            active.retain(|b| b.benchmark_id == bid);
        }
        // One question's leaderboard: its linked benchmarks, its theories.
        let question = match question_id.map(str::trim).filter(|q| !q.is_empty()) {
            Some(q) => {
                let q = crate::db::normalize_id_case(q, "Q");
                self.db.get_question(&q)?.ok_or_else(|| LedgerError::NotFound(format!("unknown question: {q}")))?;
                let linked = self.db.list_question_benchmarks(&q)?;
                active.retain(|b| linked.contains(&b.benchmark_id));
                let theories: BTreeSet<String> = self.db.ranked_theories(&q)?.into_iter().collect();
                Some((q, theories))
            }
            None => None,
        };
        let models = match model {
            Some(m) => vec![m.to_string()],
            None => self.models_with_data(&active.iter().map(|b| b.benchmark_id.clone()).collect::<Vec<_>>())?,
        };
        let mut by_model = Vec::with_capacity(models.len());
        for m in &models {
            let mut by_benchmark = Vec::with_capacity(active.len());
            for b in &active {
                let ranked = self
                    .rank_benchmark_filtered(&b.benchmark_id, Some(&b.official_scorer), m, None, certified_only)
                    .await?;
                let mut top: Vec<RankedTheoryRow> = Vec::new();
                let mut excluded: Vec<Value> = Vec::new();
                let mut seen: BTreeSet<String> = BTreeSet::new();
                for r in ranked.rankings {
                    if question.as_ref().is_some_and(|(_, ts)| !ts.contains(&r.theory_id)) {
                        continue;
                    }
                    seen.insert(r.theory_id.clone());
                    let reason = match top_exclusion(&r, only_sig) {
                        Some(why) => why,
                        None if top.len() >= limit => format!("beyond limit {limit}"),
                        None => {
                            top.push(r);
                            continue;
                        }
                    };
                    excluded.push(json!({
                        "theory_id": r.theory_id,
                        "name": r.name,
                        "verdict": r.ci.verdict,
                        "n_control": r.ci.n_control,
                        "n_treatment": r.ci.n_treatment,
                        "delta_signed": r.ci.delta_signed,
                        "ci90": r.ci.ci90,
                        "reason": reason,
                    }));
                }
                // A question's theory with no ok run on this benchmark for this model is excluded too, and says so.
                if let Some((_, ts)) = &question {
                    for t in ts.iter().filter(|t| !seen.contains(*t)) {
                        excluded.push(json!({
                            "theory_id": t,
                            "verdict": "NEEDS_RUNS",
                            "n_control": ranked.control_n,
                            "n_treatment": 0,
                            "reason": format!("needs runs: no ok run on this benchmark for {m} (n_control {}, n_treatment 0)", ranked.control_n),
                        }));
                    }
                }
                by_benchmark.push(json!({
                    "benchmark_id": b.benchmark_id,
                    "version": b.current_version,
                    "official_scorer": b.official_scorer,
                    "top": top,
                    "excluded": excluded,
                }));
            }
            by_model.push(json!({"model": m, "by_benchmark": by_benchmark}));
        }
        let mut out = match model {
            Some(m) => {
                let mut single = by_model.pop().expect("one model");
                let empty = single["by_benchmark"]
                    .as_array()
                    .is_some_and(|arr| {
                        arr.iter().all(|b| {
                            b["top"].as_array().is_none_or(|t| t.is_empty())
                                && b["excluded"].as_array().is_none_or(|e| e.is_empty())
                        })
                    });
                if empty {
                    let active_ids: Vec<String> = active.iter().map(|b| b.benchmark_id.clone()).collect();
                    let avail = self.models_with_data(&active_ids)?;
                    if !avail.is_empty() && !avail.iter().any(|x| x == m) {
                        let extra = if active_ids.iter().any(|b| b == m) {
                            format!(" Did you mean benchmark_id='{m}' instead of model='{m}'?")
                        } else {
                            String::new()
                        };
                        single["available_models"] = json!(avail);
                        single["model_hint"] = json!(format!(
                            "No runs found for model='{m}'. Available models: {}. Omit model to query all models.{extra}",
                            avail.join(", ")
                        ));
                    }
                }
                single
            }
            None => json!({"model": null, "models": models, "by_model": by_model}),
        };
        if let Some((q, _)) = question {
            out["question_id"] = json!(q);
        }
        if certified_only {
            out["certified_only"] = json!(true);
        }
        Ok(out)
    }

    /// A question's leaderboard on one of its linked benchmarks (only a linked benchmark has one), ranked by
    /// the question owner's metric for it (default: the benchmark's official scorer) against the owner's baseline model
    /// (with no baseline configured, every model with runs on the benchmark answers under `by_model`; no default). Every theory and run counts by default; each row says how many of its runs are
    /// certified and who reproduced it, and the uncertified controls in the baseline are listed. `certified_only`
    /// narrows the runs and the controls to those the benchmark's owner certified. A certification belongs to the
    /// benchmark, so it counts in every question that includes it.
    pub async fn question_leaderboard(
        &self,
        question_id: &str,
        benchmark_id: &str,
        certified_only: bool,
    ) -> LedgerResult<Value> {
        let q = question_id.trim();
        let owner = self
            .db
            .question_owner(q)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {q}")))?;
        let linked = self.db.list_question_benchmarks(q)?;
        if !linked.iter().any(|b| b == benchmark_id) {
            return Err(LedgerError::NotFound(format!("{benchmark_id} is not a benchmark of {q}")));
        }
        let b = self
            .db
            .get_benchmark(benchmark_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))?;
        let (baseline, scoring) = self.db.question_config(q)?;
        let scorer = scoring.get(&b.benchmark_id).map(String::as_str);
        let own = self.db.ranked_theories(q)?;
        let names = self.db.user_names()?;
        let benchmark_owner = self.db.benchmark_owner(&b.benchmark_id)?.flatten();
        let mut out = json!({
            "question_id": q,
            "owner": owner,
            "owner_name": name_of(&names, owner.as_deref()),
            "benchmark_id": b.benchmark_id,
            "benchmark_owner_name": name_of(&names, benchmark_owner.as_deref()),
            "benchmark_owner": benchmark_owner,
            "certified_only": certified_only,
            "baseline": baseline,
        });
        match &baseline {
            Some(base) => {
                let cell = self.leaderboard_cell(&b, scorer, &base.model, certified_only, &own).await?;
                for (k, v) in cell.as_object().into_iter().flatten() {
                    out[k.as_str()] = v.clone();
                }
            }
            // No baseline configured: every model with runs on the benchmark answers, never a silent default.
            None => {
                let models = self.models_with_data(std::slice::from_ref(&b.benchmark_id))?;
                let mut by_model = Vec::with_capacity(models.len());
                for m in &models {
                    by_model.push(self.leaderboard_cell(&b, scorer, m, certified_only, &own).await?);
                }
                out["model"] = json!(null);
                out["models"] = json!(models);
                out["by_model"] = json!(by_model);
            }
        }
        Ok(out)
    }

    /// One model's part of a question leaderboard on one benchmark: the ranking of the question's `own` theories and the
    /// baseline's uncertified controls.
    async fn leaderboard_cell(
        &self,
        b: &BenchmarkRecord,
        scorer: Option<&str>,
        model: &str,
        certified_only: bool,
        own: &[String],
    ) -> LedgerResult<Value> {
        let mut ranked = self
            .rank_benchmark_filtered(&b.benchmark_id, scorer, model, None, certified_only)
            .await?;
        ranked.rankings.retain(|r| own.contains(&r.theory_id));
        for (i, r) in ranked.rankings.iter_mut().enumerate() {
            r.rank = i + 1;
        }
        let uncertified_controls: Vec<String> = if certified_only {
            Vec::new()
        } else {
            let certs = self.db.run_certifications(&b.benchmark_id)?;
            self.db
                .list_runs(Some(&b.benchmark_id), Some(&b.current_version), Some(model), Some("CONTROL"), None, Some("ok"), None)?
                .into_iter()
                .filter(|r| !certs.get(&r.run_id).is_some_and(|c| c.0))
                .map(|r| r.run_id)
                .collect()
        };
        Ok(json!({
            "model": model,
            "benchmark_rev": ranked.benchmark_rev,
            "scorer_id": ranked.scorer_id,
            "is_official_scorer": ranked.is_official_scorer,
            "direction": ranked.direction,
            "control_n": ranked.control_n,
            "control_mean": ranked.control_mean,
            "uncertified_controls": uncertified_controls,
            "rankings": ranked.rankings,
        }))
    }

    // --- Research Questions ---

    pub fn list_questions(&self, status: Option<&str>) -> LedgerResult<Value> {
        self.list_questions_filtered(status, false)
    }

    pub fn list_questions_filtered(&self, status: Option<&str>, include_archived: bool) -> LedgerResult<Value> {
        let qs = self.db.list_questions(status)?;
        let names = self.db.user_names()?;
        let mut out = Vec::with_capacity(qs.len());
        for q in qs {
            if status.is_none() && !include_archived && q.status.eq_ignore_ascii_case("archived") {
                continue;
            }
            let benchmark_ids = self.db.list_question_benchmarks(&q.question_id)?;
            let theory_ids = self.db.ranked_theories(&q.question_id)?;
            let owner = self.db.question_owner(&q.question_id)?.flatten();
            out.push(json!({
                "question_id": q.question_id,
                "owner": owner,
                "owner_name": name_of(&names, owner.as_deref()),
                "title": q.title,
                "question": q.question,
                "status": q.status,
                "created_at": q.created_at,
                "benchmark_ids": benchmark_ids,
                "theory_ids": theory_ids,
            }));
        }
        Ok(json!({ "questions": out }))
    }

    /// Reads a single research question by ID (including archived questions). Returns `NotFound` if unknown.
    pub fn get_question(&self, question_id: &str) -> LedgerResult<Value> {
        let Some(q) = self.db.get_question(question_id)? else {
            return Err(LedgerError::NotFound(format!("unknown question: {question_id}")));
        };
        let names = self.db.user_names()?;
        let benchmark_ids = self.db.list_question_benchmarks(&q.question_id)?;
        let theory_ids = self.db.ranked_theories(&q.question_id)?;
        let owner = self.db.question_owner(&q.question_id)?.flatten();
        let (baseline, scoring) = self.db.question_config(&q.question_id)?;
        Ok(json!({
            "question_id": q.question_id,
            "owner": owner,
            "owner_name": name_of(&names, owner.as_deref()),
            "title": q.title,
            "question": q.question,
            "status": q.status,
            "created_at": q.created_at,
            "benchmark_ids": benchmark_ids,
            "theory_ids": theory_ids,
            "baseline": baseline,
            "scoring": scoring,
        }))
    }

    pub fn create_question(&self, req: crate::models::CreateQuestionReq) -> LedgerResult<Value> {
        self.create_question_as(req, None)
    }

    /// `create_question` on behalf of `caller`. Authenticated, the caller owns the new question, an existing id is
    /// refused with already_owned (`overwrite` included) and every linked benchmark must exist. None (auth off)
    /// creates or overwrites as before multi-user.
    pub fn create_question_as(&self, req: crate::models::CreateQuestionReq, caller: Option<&str>) -> LedgerResult<Value> {
        let resolved_title = if !req.title.trim().is_empty() {
            req.title.trim().to_string()
        } else if !req.question.trim().is_empty() {
            req.question.trim().to_string()
        } else {
            return Err(LedgerError::BadRequest("title is required (or provide question)".into()));
        };
        if caller.is_some() {
            let unknown = self.db.missing_benchmarks(&req.benchmark_ids)?;
            if !unknown.is_empty() {
                return Ok(unknown_benchmarks(unknown));
            }
        }
        let mut rec = crate::models::QuestionRecord {
            question_id: req.question_id.trim().to_string(),
            title: resolved_title,
            question: req.question,
            status: req.status,
            created_at: now_iso8601(),
        };
        match caller {
            None => self.db.create_or_update_question_atomic(&mut rec, req.overwrite)?,
            Some(who) => {
                if let Some(owner) = self.db.create_question_owned(&mut rec, who)? {
                    return Ok(already_owned("question_id", &rec.question_id, owner));
                }
            }
        }
        if !req.benchmark_ids.is_empty() {
            self.db.set_question_benchmarks(&rec.question_id, &req.benchmark_ids)?;
        }
        if !req.theory_ids.is_empty() {
            self.db.set_question_theories(&rec.question_id, &req.theory_ids)?;
        }
        let benchmark_ids = self.db.list_question_benchmarks(&rec.question_id)?;
        let theory_ids = self.db.ranked_theories(&rec.question_id)?;
        self.emit(
            "ledger.updated",
            "",
            json!({ "entity": "question", "id": rec.question_id }),
        );
        let mut out = json!({
            "question_id": rec.question_id,
            "title": rec.title,
            "question": rec.question,
            "status": rec.status,
            "benchmark_ids": benchmark_ids,
            "theory_ids": theory_ids,
        });
        if let Some(who) = caller {
            out["ok"] = json!(true);
            out["applied"] = json!(true);
            out["owner"] = json!(who);
        }
        Ok(out)
    }

    /// The question-owner guard: an authenticated caller must own the question. Refuses unknown_question for a missing
    /// question and not_owner for someone else's; `what` finishes the not_owner reason.
    pub(crate) fn question_guard(&self, question_id: &str, caller: Option<&str>, what: &str) -> LedgerResult<Option<Value>> {
        let Some(owner) = self.db.question_owner(question_id)? else {
            return Ok(Some(refused(
                "unknown_question",
                format!("no question {question_id}"),
                json!({"question_id": question_id}),
            )));
        };
        match caller {
            Some(who) if owner.as_deref() != Some(who) => Ok(Some(refused(
                "not_owner",
                format!("{question_id} is owned by {}; only the owner {what}", owner.as_deref().unwrap_or("nobody")),
                json!({"question_id": question_id, "owner": owner, "caller": who}),
            ))),
            _ => Ok(None),
        }
    }

    /// `set_question_links` on behalf of `caller`. Authenticated: question owner only (not_owner), a missing question
    /// is refused unknown_question and every benchmark must exist (unknown_benchmark). A dropped benchmark loses the
    /// question's metric for it. None (auth off) behaves as before multi-user.
    pub fn set_question_links_as(
        &self,
        question_id: &str,
        req: crate::models::SetQuestionLinksReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        if caller.is_none() {
            return self.set_question_links(question_id, req);
        }
        if let Some(r) = self.question_guard(question_id, caller, "decides which benchmarks are in it")? {
            return Ok(r);
        }
        if let Some(bids) = req.benchmark_ids.as_deref() {
            let unknown = self.db.missing_benchmarks(bids)?;
            if !unknown.is_empty() {
                return Ok(unknown_benchmarks(unknown));
            }
        }
        let mut out = self.set_question_links(question_id, req)?;
        out["ok"] = json!(true);
        out["applied"] = json!(true);
        Ok(out)
    }

    /// The question owner picks the metric one linked benchmark is ranked by for this question and, optionally, the
    /// question's baseline (control arm and model) and/or lifecycle status (`open`, `answered`, `closed`, `archived`).
    /// Refusals: unknown_question, not_owner (authenticated caller who does not own the question), unknown_benchmark
    /// (not linked to the question), scorer_not_registered (the metric is not registered on the benchmark; its owner
    /// registers it). Auth off (None) passes the owner guard.
    pub fn configure_question(
        &self,
        question_id: &str,
        req: ConfigureQuestionReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        if let Some(r) = self.question_guard(question_id, caller, "picks its baseline and scoring metric")? {
            return Ok(r);
        }
        let bench_scorer = match (req.benchmark_id.as_deref(), req.scorer_id.as_deref()) {
            (Some(bid), Some(sid)) => {
                let linked = self.db.list_question_benchmarks(question_id)?;
                if !linked.iter().any(|b| b == bid) {
                    return Ok(refused(
                        "unknown_benchmark",
                        format!("{bid} is not a benchmark of {question_id}"),
                        json!({"question_id": question_id, "benchmarks": linked}),
                    ));
                }
                let registered: Vec<String> =
                    self.db.list_scorers(bid)?.into_iter().map(|s| s.scorer_id).collect();
                if !registered.iter().any(|s| s == sid) {
                    let owner = self.db.benchmark_owner(bid)?.flatten();
                    return Ok(refused(
                        "scorer_not_registered",
                        format!("{sid} is not registered on {bid}; its owner registers it"),
                        json!({"benchmark_id": bid, "owner": owner, "registered": registered}),
                    ));
                }
                Some((bid, sid))
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(LedgerError::BadRequest(
                    "benchmark_id and scorer_id must be provided together".into(),
                ));
            }
            (None, None) => None,
        };
        if let Some(b) = req.baseline.as_ref() {
            for (field, v) in [("baseline.arm", &b.arm), ("baseline.model", &b.model)] {
                if v.trim().is_empty() {
                    return Err(LedgerError::BadRequest(format!("{field} is required")));
                }
            }
        }
        let status = match req.status.as_deref() {
            Some(s) => Some(crate::models::validate_question_status(s).map_err(LedgerError::BadRequest)?),
            None => None,
        };
        if bench_scorer.is_none() && req.baseline.is_none() && status.is_none() {
            return Err(LedgerError::BadRequest(
                "provide at least one of benchmark_id+scorer_id, baseline, or status".into(),
            ));
        }
        let baseline = req.baseline.as_ref().map(|b| (b.arm.trim(), b.model.trim()));
        self.db.configure_question(question_id, bench_scorer, baseline, status)?;
        let q = self.db.get_question(question_id)?;
        let (baseline, scoring) = self.db.question_config(question_id)?;
        self.emit("ledger.updated", "", json!({ "entity": "question_config", "id": question_id }));
        let mut out = json!({
            "ok": true,
            "applied": true,
            "question_id": question_id,
            "baseline": baseline,
            "scoring": scoring,
        });
        if status.is_some() {
            out["status"] = json!(q.map(|r| r.status));
        }
        Ok(out)
    }

    pub fn set_question_links(
        &self,
        question_id: &str,
        req: crate::models::SetQuestionLinksReq,
    ) -> LedgerResult<Value> {
        self.db
            .get_question(question_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown question: {question_id}")))?;
        if let Some(ref bids) = req.benchmark_ids {
            self.db.set_question_benchmarks(question_id, bids)?;
        }
        if let Some(ref tids) = req.theory_ids {
            self.db.set_question_theories(question_id, tids)?;
        }
        self.emit(
            "ledger.updated",
            "",
            json!({ "entity": "question_links", "id": question_id }),
        );
        Ok(json!({
            "question_id": question_id,
            "benchmark_ids": self.db.list_question_benchmarks(question_id)?,
            "theory_ids": self.db.ranked_theories(question_id)?,
        }))
    }

    // --- Theories ---

    pub fn list_theories(&self, status: Option<&str>) -> LedgerResult<Value> {
        let status = status.map(canonical_theory_status);
        let rows: Vec<Value> = self.db.list_theories(status.as_deref())?.iter().map(|t| self.theory_view(t)).collect::<LedgerResult<_>>()?;
        Ok(json!({ "theories": rows }))
    }

    /// A theory with what it was tested on. Run history (benchmarks_tested) is kept apart from relevance, which comes from
    /// the questions only.
    pub(crate) fn theory_view(&self, t: &TheoryRecord) -> LedgerResult<Value> {
        let rel = self.relevance(t)?;
        Ok(json!({
            "theory_id": t.theory_id,
            "owner_question_id": t.owner_question_id,
            "tool_mediated": t.tool_mediated,
            "name": t.name,
            "hypothesis": t.hypothesis,
            "status": t.status,
            "reference_url": t.reference_url,
            "reference_citation": t.reference_citation,
            "created_at": t.created_at,
            "relevant_benchmarks": rel.benchmarks(),
            "question_benchmarks": rel.question_benchmarks(),
            "benchmarks_tested": self.db.benchmarks_tested_by_theory(&t.theory_id)?,
            "log_count": self.db.count_theory_logs(&t.theory_id)?,
        }))
    }

    /// Light hygiene before a theory is marked accepted or rejected (the full status rule is advice only):
    /// cited runs are ok runs of this theory or controls; the theory has a scored treatment and a scored
    /// control in the same cell (or a cited cross-model comparison); and accepted needs a cell that beats its control.
    async fn check_status_hygiene(&self, theory: &TheoryRecord, status: &str, sl: &StatusLogReq, tool_mediated: Option<bool>, scope: &crate::models::TheoryScope) -> LedgerResult<()> {
        let theory_id = theory.theory_id.as_str();
        let smoke_counts = scope.smoke_counts.unwrap_or(true);
        let rules = self.validity_rules(theory, tool_mediated, smoke_counts)?;
        let mut cited_cells = BTreeSet::new();
        let rel = self.relevance(theory)?;
        for rid in &sl.run_ids {
            let Some(run) = self.db.get_run(rid)? else { continue };
            if !rel.counts(&run.benchmark_id) {
                return Err(LedgerError::BadRequest(format!(
                    "cannot mark {theory_id} {status}: cited run {rid} is on benchmark {}, which none of the theory's questions links",
                    run.benchmark_id
                )));
            }
            if run.arm != "CONTROL" && run.theory_id.as_deref() != Some(theory_id) {
                return Err(LedgerError::BadRequest(format!(
                    "cannot mark {theory_id} {status}: cited run {rid} is neither a run of this theory nor a control (arm {}, theory {})",
                    run.arm,
                    run.theory_id.as_deref().unwrap_or("none")
                )));
            }
            if self.enforce_validity && excluded_stage(&run, smoke_counts).is_some() {
                return Err(LedgerError::BadRequest(format!("cannot mark {theory_id} {status}: needs a scored treatment run and eligible control; cited run {rid} has an excluded stage")));
            }
            if run.status != "ok" {
                return Err(LedgerError::BadRequest(format!(
                    "cannot mark {theory_id} {status}: cited run {rid} has status '{}', not ok",
                    run.status
                )));
            }
            let group = CellGroup::for_run(&run, self.enforce_validity);
            cited_cells.insert((run.benchmark_id.clone(), run.benchmark_rev.clone(), group.family, group.instrument, group.task_subset));
            if rules.as_ref().is_some_and(|v| !v.covers(&run)) {
                return Err(LedgerError::BadRequest(format!("ungated evidence: cited run {rid} lacks a required validity gate")));
            }
        }
        let cross_model = sl.comparison.as_deref().is_some_and(|c| !c.trim().is_empty());
        let advice = self.rule_advice_inner(theory_id, false, tool_mediated, Some(scope.clone())).await?;
        if let Some(notes) = advice["no_interleaved_control"].as_array() {
            for id in notes.iter().filter_map(|n| n["treatment_run_ids"].as_array()).flatten() {
                if id.as_str().is_some_and(|rid| sl.run_ids.iter().any(|r| r == rid)) {
                    return Err(LedgerError::BadRequest(format!(
                        "cannot mark {theory_id} {status}: needs a scored treatment run with an interleaved control; cited run {id} has none"
                    )));
                }
            }
        }
        let mut cells = advice["cells"].as_array().cloned().unwrap_or_default();
        for c in &cells {
            let field = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
            let cited = cited_cells.contains(&(field("benchmark_id"), field("benchmark_rev"), field("model_family"),
                                               field("instrument"), field("task_subset")));
            if cited && c["verdict"] == "ungated" {
                return Err(LedgerError::BadRequest("ungated evidence: cited cell lacks a required validity gate".into()));
            }
        }
        let has_ungated = cells.iter().any(|c| c["verdict"] == "ungated");
        cells.retain(|c| c["verdict"] != "ungated");
        if has_ungated && cells.is_empty() {
            return Err(LedgerError::BadRequest("ungated evidence: no cell has the required validity gates".into()));
        }
        let backed: Vec<&Value> = cells
            .iter()
            .filter(|c| has_scored_pair(c))
            .collect();
        if cells.is_empty() || (backed.is_empty() && !cross_model) {
            return Err(LedgerError::BadRequest(format!(
                "cannot mark {theory_id} {status}: needs a scored treatment run and a scored control in the same (benchmark, model family) cell; \
                 a cross-model theory must cite its scored comparison in status_log.comparison"
            )));
        }
        if status == "accepted"
            && !cross_model
            && !backed.iter().any(|c| beats_control(c))
        {
            return Err(LedgerError::BadRequest(format!(
                "cannot accept {theory_id}: no benchmark cell beats its control baseline (delta <= 0 or too few runs to compare, in all {} cell(s))",
                backed.len()
            )));
        }
        Ok(())
    }

    /// Anyone submits a theory against a question (multi-user); `question_id` becomes its first link. Wraps
    /// `create_theory` but never updates: an existing id is refused with already_exists, a missing question with
    /// unknown_question. Authenticated, the caller is recorded as its submitter.
    pub async fn submit_theory_as(&self, req: SubmitTheoryReq, caller: Option<&str>) -> LedgerResult<Value> {
        if req.overwrite == Some(true) {
            return Err(LedgerError::BadRequest(
                "submit_theory does not allow overwrite=true; a theory can only be created once".into(),
            ));
        }
        if let Some(st) = req.status.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && !st.eq_ignore_ascii_case("testing")
        {
            return Err(LedgerError::BadRequest(format!(
                "submit_theory only accepts status 'testing', not '{st}'"
            )));
        }
        let qid = crate::db::normalize_id_case(req.question_id.trim(), "Q");
        if qid.is_empty() {
            return Err(LedgerError::BadRequest("question_id is required".into()));
        }
        let tid = crate::db::normalize_id_case(req.theory_id.trim(), "TH-");
        if !tid.is_empty()
            && !tid.eq_ignore_ascii_case("auto")
            && self.db.get_theory(&tid)?.is_some()
        {
            let by = self.db.theory_submitted_by(&tid)?;
            return Ok(refused(
                "already_exists",
                format!("{tid} exists, submitted by {}", by.as_deref().unwrap_or("nobody on record")),
                json!({ "theory_id": tid }),
            ));
        }
        if self.db.get_question(&qid)?.is_none() {
            return Ok(refused("unknown_question", format!("no question {qid}"), json!({ "question_id": qid })));
        }
        let mut out = self
            .create_theory_as(
                CreateTheoryReq {
                    owner_question_id: Some(qid.clone()),
                    tool_mediated: None,
                    theory_id: tid,
                    name: req.name,
                    hypothesis: req.hypothesis,
                    status: None,
                    reference_url: req.reference_url,
                    reference_citation: req.reference_citation,
                    relevant_benchmarks: Vec::new(),
                    overwrite: false,
                    status_log: None,
                    scope: None,
                },
                caller,
            )
            .await?;
        let theory_id = out["theory_id"].as_str().unwrap_or_default().to_string();
        self.db.add_question_theory(&qid, &theory_id)?;
        if let Some(who) = caller {
            self.db.set_theory_submitted_by(&theory_id, who)?;
        }
        let owner_to_set = caller.unwrap_or(LOCAL_USER);
        self.db.set_theory_owner(&theory_id, owner_to_set)?;
        out["ok"] = json!(true);
        out["applied"] = json!(true);
        out["question_id"] = json!(qid);
        out["submitted_by"] = json!(self.db.theory_submitted_by(&theory_id)?);
        out["owner"] = json!(self.db.theory_owner(&theory_id)?);
        if self.db.has_plan(&qid)? {
            out["next"] = json!(format!(
                "To test it: call amend_experiment_plan {{ question_id: \"{qid}\", add_wave: \"{owner_to_set}-w1\", theory_id: \"{theory_id}\" }}. \
                 It adds your steps to the question's experiment plan and answers with the first task."
            ));
        }
        Ok(out)
    }

    pub async fn create_theory(&self, req: CreateTheoryReq) -> LedgerResult<Value> {
        self.create_theory_as(req, None).await
    }

    /// `create_theory` on behalf of `caller` (None: unauthenticated, single-user). The caller is only the default
    /// author of the status-change log.
    pub async fn create_theory_as(&self, req: CreateTheoryReq, caller: Option<&str>) -> LedgerResult<Value> {
        if req.name.trim().is_empty() {
            return Err(LedgerError::BadRequest("name is required".into()));
        }
        let id_in = req.theory_id.trim();
        let existing = if id_in.is_empty() || id_in.eq_ignore_ascii_case("auto") {
            None
        } else {
            self.db.get_theory(&crate::db::normalize_id_case(id_in, "TH-"))?
        };
        let new_status = match req.status.as_deref() {
            Some(s) => canonical_theory_status(s),
            None => existing
                .as_ref()
                .map(|e| canonical_theory_status(&e.status))
                .unwrap_or_else(|| "testing".to_string()),
        };
        if !THEORY_STATUSES.contains(&new_status.as_str()) {
            return Err(LedgerError::BadRequest(format!(
                "status '{new_status}' is not one of {}",
                THEORY_STATUSES.join(", ")
            )));
        }
        let changed_from = match &existing {
            Some(e) if canonical_theory_status(&e.status) != new_status => {
                Some(canonical_theory_status(&e.status))
            }
            Some(_) => None,
            None if new_status != "testing" => {
                return Err(LedgerError::BadRequest(format!(
                    "a new theory starts at status 'testing', not '{new_status}'; create it, then change its status with a status_log citing run ids"
                )));
            }
            None => None,
        };
        if changed_from.is_some() {
            let Some(sl) = req.status_log.as_ref().filter(|l| !l.body.trim().is_empty()) else {
                return Err(LedgerError::BadRequest(format!(
                    "changing status to '{new_status}' requires status_log {{author, run_ids, body}}"
                )));
            };
            if sl.run_ids.is_empty() && new_status != "retired" {
                return Err(LedgerError::BadRequest(
                    "status_log.run_ids must cite the runs the status rests on".into(),
                ));
            }
            for rid in &sl.run_ids {
                if self.db.get_run(rid)?.is_none() {
                    return Err(LedgerError::BadRequest(format!(
                        "status_log cites unknown run_id: {rid}"
                    )));
                }
            }
            if new_status == "accepted" || new_status == "rejected" {
                let scope = req.scope.clone().or(self.db.get_theory_scope(&req.theory_id)?).unwrap_or_default();
                self.check_status_hygiene(existing.as_ref().expect("status changed on existing theory"), &new_status, sl, req.tool_mediated, &scope).await?;
            }
        }
        let owner_question_id = req.owner_question_id.as_deref().map(str::trim);
        if self.enforce_validity && (existing.is_none() || owner_question_id.is_some())
            && owner_question_id.is_none_or(str::is_empty) {
            return Err(LedgerError::BadRequest("owner_question_id is required".into()));
        }
        let mut rec = TheoryRecord {
            owner_question_id: owner_question_id.filter(|s| !s.is_empty()).map(str::to_owned),
            theory_id: req.theory_id.trim().to_string(),
            tool_mediated: req.tool_mediated.unwrap_or_else(|| existing.as_ref().is_some_and(|t| t.tool_mediated)),
            name: req.name.trim().to_string(),
            hypothesis: req.hypothesis,
            status: new_status.clone(),
            reference_url: req.reference_url,
            reference_citation: req.reference_citation,
            created_at: now_iso8601(),
        };
        self.db
            .create_or_update_theory_atomic(&mut rec, req.overwrite, req.tool_mediated)?;
        if let (Some(from), Some(sl)) = (changed_from, req.status_log) {
            self.db.insert_theory_log(&TheoryLogRecord {
                log_id: format!("log-{}", Uuid::new_v4().simple()),
                theory_id: rec.theory_id.clone(),
                kind: "status_change".to_string(),
                author: log_author(sl.author, caller),
                run_ids: sl.run_ids,
                body: format!("status {from} -> {new_status}: {}", sl.body.trim()),
                created_at: now_iso8601(),
            })?;
        }
        if let Some(mut scope) = req.scope {
            if !self.enforce_validity {
                scope.instrument = None;
                scope.task_subset = None;
                scope.smoke_counts = None;
            }
            scope.benchmarks.sort();
            scope.benchmarks.dedup();
            scope.model_families = scope.model_families.iter().map(|f| f.trim().to_ascii_lowercase()).collect();
            scope.model_families.sort();
            scope.model_families.dedup();
            let before = self.db.get_theory_scope(&rec.theory_id)?.unwrap_or_default();
            if before != scope {
                self.db.set_theory_scope(&rec.theory_id, &scope)?;
                let show = |s: &crate::models::TheoryScope| {
                    if s == &crate::models::TheoryScope::default() {
                        "all".to_string()
                    } else {
                        format!("benchmarks={:?} model_families={:?} instrument={:?} task_subset={:?} smoke_counts={}", s.benchmarks, s.model_families, s.instrument, s.task_subset, s.smoke_counts.unwrap_or(true))
                    }
                };
                self.db.insert_theory_log(&TheoryLogRecord {
                    log_id: format!("log-{}", Uuid::new_v4().simple()),
                    theory_id: rec.theory_id.clone(),
                    kind: "scope_change".to_string(),
                    author: "ledger".to_string(),
                    run_ids: Vec::new(),
                    body: format!("scope {} -> {}", show(&before), show(&scope)),
                    created_at: now_iso8601(),
                })?;
            }
        }
        let saved = self.db.get_theory(&rec.theory_id)?.unwrap_or(rec);
        let rel = self.relevance(&saved)?;
        self.emit(
            "ledger.updated",
            "",
            json!({ "entity": "theory", "id": saved.theory_id, "question_id": saved.owner_question_id }),
        );
        let mut out = json!({
            "theory_id": saved.theory_id,
            "owner_question_id": saved.owner_question_id,
            "tool_mediated": saved.tool_mediated,
            "name": saved.name,
            "hypothesis": saved.hypothesis,
            "status": saved.status,
            "reference_url": saved.reference_url,
            "reference_citation": saved.reference_citation,
            "relevant_benchmarks": rel.benchmarks(),
            "question_benchmarks": rel.question_benchmarks(),
            "scope": self.db.get_theory_scope(&saved.theory_id)?.unwrap_or_default(),
        });
        if !req.relevant_benchmarks.is_empty() {
            out["warnings"] = json!([RELEVANT_BENCHMARKS_RETIRED]);
        }
        Ok(out)
    }

    /// Deprecated no-op: a theory's benchmarks are its questions' benchmark_ids. Reports the derived
    /// relevance and changes nothing; link or unlink benchmarks on the question (PUT /api/v1/questions/{id}/links).
    pub fn set_theory_benchmarks(
        &self,
        theory_id: &str,
        _benchmark_ids: &[String],
    ) -> LedgerResult<Value> {
        let th = self
            .db
            .get_theory(theory_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {theory_id}")))?;
        let rel = self.relevance(&th)?;
        Ok(json!({
            "theory_id": th.theory_id,
            "deprecated": true,
            "applied": false,
            "reason": RELEVANT_BENCHMARKS_RETIRED,
            "relevant_benchmarks": rel.benchmarks(),
            "question_benchmarks": rel.question_benchmarks(),
        }))
    }

    /// A theory's CI90 confidence on its questions' linked active benchmarks for one model, or, with no model, for every
    /// model the theory has runs for (`by_model`): never for a silently chosen default model.
    pub async fn check_theory_confidence(
        &self,
        theory_id: &str,
        model: Option<&str>,
        question_id: Option<&str>,
    ) -> LedgerResult<Value> {
        if let Some(m) = model {
            return self.theory_confidence_one(theory_id, m, question_id).await;
        }
        let th = self
            .db
            .get_theory(theory_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {theory_id}")))?;
        let rel = self.relevance_on(&th, question_id)?;
        let models = self.theory_models(&th.theory_id)?;
        let mut by_model = Vec::with_capacity(models.len());
        for m in &models {
            by_model.push(self.theory_confidence_one(theory_id, m, question_id).await?);
        }
        Ok(json!({
            "theory_id": th.theory_id,
            "model": null,
            "models": models,
            "question_benchmarks": rel.question_benchmarks(),
            "by_model": by_model,
        }))
    }

    async fn theory_confidence_one(
        &self,
        theory_id: &str,
        model: &str,
        question_id: Option<&str>,
    ) -> LedgerResult<Value> {
        let th = self
            .db
            .get_theory(theory_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {theory_id}")))?;
        let rel = self.relevance_on(&th, question_id)?;
        let mut active = self.db.list_benchmarks(Some("active"), None)?;
        active.retain(|b| rel.counts(&b.benchmark_id));

        let mut details = Vec::new();
        let mut confident = Vec::new();
        let mut needs_conf = Vec::new();

        for b in active {
            let ci = self.official_ci(&b, model, &th.theory_id, false).await?;

            if ci.has_confidence {
                confident.push(json!({
                    "benchmark_id": b.benchmark_id,
                    "verdict": ci.verdict,
                    "delta_signed": ci.delta_signed,
                    "ci90": ci.ci90,
                }));
            } else {
                needs_conf.push(json!({
                    "benchmark_id": b.benchmark_id,
                    "verdict": ci.verdict,
                    "n_treatment": ci.n_treatment,
                }));
            }

            let mut detail = serde_json::to_value(&ci)?;
            if let Some(obj) = detail.as_object_mut() {
                obj.insert("benchmark_id".into(), json!(b.benchmark_id));
                obj.insert("version".into(), json!(b.current_version));
                obj.insert("official_scorer".into(), json!(b.official_scorer));
                if rel.questions.is_some() {
                    obj.insert("question_ids".into(), json!(rel.questions_for(&b.benchmark_id)));
                }
            }
            details.push(detail);
        }

        // Per question: each question's view is the details on its own linked benchmarks.
        let by_question: Vec<Value> = rel.questions.iter().flatten().map(|(q, bs)| {
            let pick = |list: &Vec<Value>| -> Vec<Value> {
                list.iter().filter(|v| v["benchmark_id"].as_str().is_some_and(|b| bs.iter().any(|x| x == b))).cloned().collect()
            };
            json!({
                "question_id": q,
                "benchmark_ids": bs,
                "confident_benchmarks": pick(&confident),
                "needs_confidence_benchmarks": pick(&needs_conf),
            })
        }).collect();

        Ok(json!({
            "theory_id": th.theory_id,
            "model": model,
            "question_benchmarks": rel.question_benchmarks(),
            "by_question": by_question,
            "confident_benchmarks": confident,
            "needs_confidence_benchmarks": needs_conf,
            "details": details,
        }))
    }

    /// A theory's result against the control on one benchmark's current version, by the official scorer.
    pub(crate) async fn official_ci(&self, b: &BenchmarkRecord, model: &str, theory_id: &str, certified_only: bool) -> LedgerResult<crate::models::Ci90Result> {
        let scorer = self
            .db
            .get_scorer(&b.benchmark_id, &b.official_scorer)?
            .ok_or_else(|| {
                LedgerError::NotFound(format!(
                    "scorer {} not registered on {}",
                    b.official_scorer, b.benchmark_id
                ))
            })?;
        let mut ok_runs = self.db.list_runs(Some(&b.benchmark_id), Some(&b.current_version), Some(model), None, None, Some("ok"), None)?;
        if certified_only {
            let certs = self.db.run_certifications(&b.benchmark_id)?;
            ok_runs.retain(|r| certs.get(&r.run_id).is_some_and(|c| c.0));
        }
        let score_map = self.scores_of(b, &scorer, &ok_runs).await?;

        let ctrl_scored: Vec<(&RunRecord, f64)> = ok_runs
            .iter()
            .filter(|r| r.arm == "CONTROL")
            .filter_map(|r| score_map.get(&r.run_id).map(|s| (r, s.value)))
            .collect();
        let arm_scored: Vec<(&RunRecord, f64)> = ok_runs
            .iter()
            .filter(|r| r.theory_id.as_deref() == Some(theory_id))
            .filter_map(|r| score_map.get(&r.run_id).map(|s| (r, s.value)))
            .collect();
        Ok(compute_ci90(&scorer.direction, &ctrl_scored, &arm_scored))
    }

    /// Audit the currently stored status against eligible in-scope comparisons.
    pub async fn status_guard(&self) -> LedgerResult<Value> {
        let mut unbacked = Vec::new();
        let mut unassigned = Vec::new();
        for theory in self.db.list_theories(None)? {
            if theory.owner_question_id.is_none() { unassigned.push(theory.theory_id.clone()); }
            let status = canonical_theory_status(&theory.status);
            if !matches!(status.as_str(), "accepted" | "rejected") { continue; }
            let advice = self.rule_advice(&theory.theory_id).await?;
            let backed = advice["cells"].as_array().is_some_and(|cells| cells.iter().any(|cell| {
                if !has_scored_pair(cell) || matches!(cell["verdict"].as_str(), Some("ungated" | "VOIDED")) {
                    return false;
                }
                // Saturation excludes null verdicts, while explained harm still counts.
                if status == "accepted" {
                    beats_control(cell) && (cell["saturated"] != true || cell["verdict"] == "ACCEPT")
                } else {
                    cell["saturated"] != true || cell["significant_harm"] == true
                }
            }));
            if !backed {
                unbacked.push(json!({"theory_id": theory.theory_id, "current_status": status, "owner_question_id": theory.owner_question_id,
                    "flags": advice["flags"], "reasons": advice["reasons"]}));
            }
        }
        let unclassified: Vec<String> = self.db.list_benchmarks(Some("active"), None)?.into_iter()
            .filter(|b| self.db.get_measurement_class(&b.benchmark_id).ok().flatten().is_none())
            .map(|b| b.benchmark_id).collect();
        Ok(json!({"unbacked": unbacked, "unassigned": unassigned, "unclassified": unclassified}))
    }

    /// Advice on the status the research rule implies for a theory (see advice.rs). Read-only.
    pub async fn rule_advice(&self, theory_id: &str) -> LedgerResult<Value> {
        self.rule_advice_inner(theory_id, true, None, None).await
    }

    /// `with_excluded` adds the invalid-run accounting (excluded_invalid, VOIDED cells). The status-rule
    /// gate in set-status passes false so a VOIDED cell never counts as a cell the status rests on.
    async fn rule_advice_inner(&self, theory_id: &str, with_excluded: bool, tool_mediated: Option<bool>, scope: Option<crate::models::TheoryScope>) -> LedgerResult<Value> {
        let th = self
            .db
            .get_theory(theory_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {theory_id}")))?;
        let mut scope = scope.or(self.db.get_theory_scope(&th.theory_id)?).unwrap_or_default();
        if !self.enforce_validity {
            scope.instrument = None;
            scope.task_subset = None;
            scope.smoke_counts = None;
        }
        let smoke_counts = scope.smoke_counts.unwrap_or(true);
        let eligible = |r: &RunRecord| !self.enforce_validity || excluded_stage(r, smoke_counts).is_none();
        let rules = self.validity_rules(&th, tool_mediated, smoke_counts)?;
        let mut empty_tags = BTreeMap::new();
        if self.enforce_validity {
            empty_tags.insert("untagged".to_owned(), 0);
            for question in self.db.list_questions(None)? {
                empty_tags.insert(question.question_id, 0);
            }
        }
        let mut stage_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut excluded_cells = Vec::new();
        let mut cells = Vec::new();
        let mut no_interleaved_control = Vec::new();
        let rel = self.relevance(&th)?;
        let mut unlinked: BTreeSet<String> = BTreeSet::new();
        for b in self.db.list_benchmarks(None, None)? {
            // Only the theory's questions' linked benchmarks count; runs elsewhere stay as history.
            if !rel.counts(&b.benchmark_id) {
                if self.db.list_runs(Some(&b.benchmark_id), None, None, None, Some(&th.theory_id), None, None)?
                    .iter().any(|r| r.status == "ok") {
                    unlinked.insert(b.benchmark_id.clone());
                }
                continue;
            }
            let Some(scorer) = self.db.get_scorer(&b.benchmark_id, &b.official_scorer)? else {
                continue;
            };
            let runs = self.db.list_runs(Some(&b.benchmark_id), Some(&b.current_version), None, None, None, None, None)?;
            let group = |r: &RunRecord| CellGroup::for_run(r, self.enforce_validity);
            let is_treatment = |r: &RunRecord| r.theory_id.as_deref() == Some(&th.theory_id);
            let groups: BTreeSet<_> = runs.iter().filter(|r| is_treatment(r)).map(&group).collect();
            if groups.is_empty() { continue; }
            let mut stage_ids = BTreeMap::<CellGroup, BTreeMap<&str, Vec<&str>>>::new();
            let mut accounting = BTreeMap::<CellGroup, (BTreeMap<String, usize>, Vec<String>)>::new();
            let mut theory_runs = Vec::new();
            let mut inv_t: BTreeMap<CellGroup, Vec<RunRecord>> = BTreeMap::new();
            let mut inv_c: BTreeMap<CellGroup, Vec<RunRecord>> = BTreeMap::new();
            for r in &runs {
                let key = group(r);
                if !is_treatment(r) && !(r.arm == "CONTROL" && groups.contains(&key)) { continue; }
                if let Some(stage) = excluded_stage(r, smoke_counts).filter(|_| self.enforce_validity) {
                    *stage_counts.entry(stage.to_owned()).or_default() += 1;
                    stage_ids.entry(key).or_default().entry(stage).or_default().push(&r.run_id);
                } else if r.status == "ok" {
                    if self.enforce_validity {
                        let (counts, ids) = accounting.entry(key).or_insert_with(|| (empty_tags.clone(), Vec::new()));
                        let question = r.tags["question"].as_str().unwrap_or("untagged");
                        *counts.entry(question.to_owned()).or_default() += 1;
                        ids.push(r.run_id.clone());
                    }
                    if is_treatment(r) { theory_runs.push(r); }
                } else if with_excluded && r.status == "invalid" {
                    let invalid = if is_treatment(r) { &mut inv_t } else { &mut inv_c };
                    invalid.entry(key).or_default().push(r.clone());
                }
            }
            for (key, ids) in stage_ids {
                excluded_cells.push(json!({"benchmark_id":b.benchmark_id, "benchmark_rev":b.current_version,
                    "model_family":key.family,"instrument":key.instrument,"task_subset":key.task_subset,"run_ids":ids}));
            }
            if theory_runs.is_empty() && inv_t.is_empty() {
                continue;
            }
            let treatment_models: BTreeSet<_> = theory_runs.iter().map(|r| (group(r), r.model.clone())).collect();
            let mut models: BTreeSet<_> = theory_runs.iter().map(|r| r.model.clone()).collect();
            let mut extra_controls = BTreeSet::new();
            if self.enforce_validity {
                // Preserve the existing model baselines. A named control can also belong to a
                // control-only model variant in the same family.
                for t in &theory_runs {
                    if let Some(id) = &t.paired_control_run_id {
                        if let Some(c) = self.db.get_run(id)? {
                            if c.arm == "CONTROL" && c.benchmark_id == b.benchmark_id && c.benchmark_rev == b.current_version
                                && c.status == "ok" && eligible(&c) && group(&c) == group(t)
                                && interleaves(t, &c) {
                                extra_controls.insert(c.run_id);
                                models.insert(c.model);
                            }
                        }
                    }
                }
            }
            let mut outcomes = BTreeMap::<CellGroup, crate::saturation::CellOutcomes>::new();
            let comparison_models = models.clone();
            if self.enforce_validity {
                // Another arm, including one on a different model variant in this family,
                // can demonstrate that a case is attainable without joining the comparison.
                let groups: BTreeSet<_> = theory_runs.iter().map(|r| group(r)).collect();
                models.extend(runs.iter().filter(|r| r.status == "ok" && eligible(r) && groups.contains(&group(r))).map(|r| r.model.clone()));
            }
            let mut all_scores: Vec<f64> = Vec::new();
            let mut timeouts = BTreeMap::<CellGroup, crate::advice::TimeoutCounts>::new();
            let mut bounds_by_family = BTreeMap::<CellGroup, (f64, f64)>::new();
            let mut by_family: BTreeMap<CellGroup, (Vec<String>, Scored, Scored, Scored)> = BTreeMap::new();
            for model in models {
                let ok_runs = self.db.load_runs_with_outcomes(&b.benchmark_id, &b.current_version, &model, "ok")?;
                let full_batch = ok_runs.iter().all(|r| eligible(&r.run));
                let mut batches = BTreeMap::<_, Vec<_>>::new();
                for run in ok_runs.into_iter().filter(|r| eligible(&r.run)) {
                    batches.entry(group(&run.run)).or_default().push(run);
                }
                let cache = (full_batch && batches.len() == 1).then_some(self.db.as_ref());
                for (key, ok_runs) in batches {
                    let ctrl_runs: Vec<_> = ok_runs.iter().filter(|r| r.run.arm == "CONTROL").cloned().collect();
                    let priors = compute_priors(&ctrl_runs);
                    let score_map = self
                        .scorers
                        .score_batch(cache, &b, &scorer, &priors, &ctrl_runs, &ok_runs)
                        .await?;
                    if self.enforce_validity {
                        outcomes.entry(key.clone()).or_default().observe_batch(&scorer.scorer_id, &ok_runs, &score_map, priors);
                    }
                    if !comparison_models.contains(&model) { continue; }
                    all_scores.extend(ok_runs.iter().filter(|r| rules.as_ref().is_none_or(|v| v.covers(&r.run)))
                        .filter_map(|r| score_map.get(&r.run.run_id).map(|s| s.value)));
                    let has_treatment = treatment_models.contains(&(key.clone(), model.clone()));
                    for r in &ok_runs {
                        if !has_treatment && !extra_controls.contains(&r.run.run_id) { continue; }
                        let counts = timeouts.entry(key.clone()).or_default();
                        let entry = by_family.entry(key.clone()).or_default();
                        if entry.0.last() != Some(&model) { entry.0.push(model.clone()); }
                        if r.run.timed_out {
                            if r.run.arm == "CONTROL" {
                                counts.control += 1;
                            } else if r.run.theory_id.as_deref() == Some(&th.theory_id) {
                                counts.treatment += 1;
                            }
                        }
                        let Some(s) = score_map.get(&r.run.run_id) else { continue };
                        if let Some(bd) = crate::scorers::score_bounds(&scorer, s) {
                            bounds_by_family.entry(key.clone()).or_insert(bd);
                        }
                        if r.run.arm == "CONTROL" {
                            entry.1.push((r.run.clone(), s.value));
                        } else if r.run.theory_id.as_deref() == Some(th.theory_id.as_str()) {
                            entry.2.push((r.run.clone(), s.value));
                        } else if r.run.theory_id.as_deref() == Some("TH-116") {
                            entry.3.push((r.run.clone(), s.value));
                        }
                    }
                }
            }
            let delta_min_spec = self.db.get_delta_min(&b.benchmark_id)?;
            let (delta_min_mode, _, _) = self.db.get_delta_min_meta(&b.benchmark_id)?;
            let engine = self.db.get_inference_engine(&b.benchmark_id)?;
            all_scores.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let granularity = all_scores
                .windows(2)
                .map(|w| w[1] - w[0])
                .filter(|d| *d > 1e-9)
                .fold(None, |m: Option<f64>, d| Some(m.map_or(d, |x| x.min(d))));
            for (family, runs) in &inv_t {
                timeouts.entry(family.clone()).or_default().treatment += runs.iter().filter(|r| r.timed_out).count();
            }
            for (family, runs) in &inv_c {
                timeouts.entry(family.clone()).or_default().control += runs.iter().filter(|r| r.timed_out).count();
            }
            let excluded_for = |family: &CellGroup| -> Option<crate::advice::Excluded> {
                let t = inv_t.get(family).map_or(&[][..], |v| v.as_slice());
                let c = inv_c.get(family).map_or(&[][..], |v| v.as_slice());
                crate::advice::Excluded::from_runs(t, c)
            };
            // Families whose only treatment runs are invalid become VOIDED cells (no stats).
            let voided_families: Vec<CellGroup> = inv_t
                .keys()
                .filter(|f| by_family.get(*f).is_none_or(|(_, _, arm, _)| arm.is_empty()))
                .cloned()
                .collect();
            if !voided_families.is_empty() {
                let ok_ctrl: Vec<_> = runs.iter().filter(|r| r.arm == "CONTROL" && r.status == "ok" && eligible(r)).collect();
                for family in voided_families {
                    let models: BTreeSet<String> = inv_t[&family].iter().map(|r| r.model.clone()).collect();
                    let n_ctrl = ok_ctrl.iter().filter(|r| group(r) == family).count();
                    let mut timed_out = timeouts.get(&family).copied().unwrap_or_default();
                    timed_out.control = inv_c.get(&family).map_or(0, |runs| runs.iter().filter(|r| r.timed_out).count())
                        + ok_ctrl.iter().filter(|r| r.timed_out && group(r) == family).count();
                    let (question_tags, run_ids) = accounting.remove(&family).unwrap_or_else(|| (empty_tags.clone(), Vec::new()));
                    cells.push(crate::advice::CellIn {
                        engine: engine.clone(), inference: None, cliffs_delta: None,
                        question_tags, run_ids,
                        interleaving: self.enforce_validity.then_some(crate::advice::Interleaving::Missing),
                        timed_out,
                        benchmark_id: b.benchmark_id.clone(),
                        family: family.family.clone(),
                        benchmark_rev: b.current_version.clone(),
                        instrument: family.instrument.clone(),
                        task_subset: family.task_subset.clone(),
                        models: models.into_iter().collect(),
                        delta_min: delta_min_spec,
                        delta_min_mode: delta_min_mode.clone(),
                        delta_min_spec,
                        attainable_ceiling: None, headroom: None,
                        // only the count is reported for a VOIDED cell: ok controls, no stats
                        ctrl_vals: vec![0.0; n_ctrl],
                        arm_vals: Vec::new(),
                        granularity,
                        ci: voided_ci(n_ctrl),
                        bon2: None,
                        excluded: excluded_for(&family),
                        voided: true,
                        ungated: false, ungated_detail: None, legacy: false, mechanism: false,
                        bounds: None,
                    });
                }
            }
            for (family, (models, mut ctrl, mut arm, mut bon2)) in by_family {
                if arm.is_empty() {
                    continue;
                }
                let mut interleaving = None;
                let mut ungated_detail = None;
                if let Some(v) = &rules {
                    let n_control = ctrl.len();
                    let n_treatment = arm.len();
                    let before = (arm.clone(), ctrl.clone());
                    let (decision, unmatched) = select_interleaved(&mut arm, &mut ctrl, v);
                    if arm.is_empty() && unmatched.len() < n_treatment {
                        ungated_detail = Some(v.ungated_detail(&before.0, &before.1, &unmatched));
                    }
                    interleaving = Some(decision);
                    if !unmatched.is_empty() {
                        no_interleaved_control.push(json!({
                            "benchmark_id": b.benchmark_id, "model_family": family.family, "interleaved": false,
                            "benchmark_rev": b.current_version, "instrument": family.instrument, "task_subset": family.task_subset,
                            "n_treatment": unmatched.len(), "n_control": n_control, "treatment_run_ids": unmatched,
                        }));
                        if unmatched.len() == n_treatment { continue; }
                    }
                    bon2.retain(|(r, _)| v.covers(r));
                }
                let ungated = arm.is_empty();
                let legacy = rules.as_ref().is_some_and(|v| ctrl.iter().chain(&arm).any(|(r, _)| v.legacy(r)));
                let mechanism = rules.as_ref().is_none_or(|v| ctrl.iter().chain(&arm).any(|(r, _)| v.mechanism_runs.contains(&r.run_id)));
                let ctrl_refs: Vec<(&RunRecord, f64)> = ctrl.iter().map(|(r, v)| (r, *v)).collect();
                let arm_refs: Vec<(&RunRecord, f64)> = arm.iter().map(|(r, v)| (r, *v)).collect();
                let bon2_refs: Vec<(&RunRecord, f64)> = bon2.iter().map(|(r, v)| (r, *v)).collect();
                let mut ci = compute_ci90(&scorer.direction, &ctrl_refs, &arm_refs);
                let ctrl_vals_v: Vec<f64> = ctrl.iter().map(|(_, v)| *v).collect();
                let arm_vals_v: Vec<f64> = arm.iter().map(|(_, v)| *v).collect();
                let sign = if scorer.direction == "lower" { -1.0 } else { 1.0 };
                let inference = crate::inference::run(&engine, &arm_vals_v, &ctrl_vals_v, sign);
                if let Some(inf) = &inference {
                    ci.delta_signed = Some(r4(inf.effect));
                    ci.ci90 = Some([r4(inf.ci90[0]), r4(inf.ci90[1])]);
                    ci.method = Some(inf.method.to_string());
                    ci.df = None;
                    ci.verdict = if inf.ci90[0] > 0.0 { "SIGNIFICANT_GAIN" } else if inf.ci90[1] < 0.0 { "SIGNIFICANT_HARM" } else { "NOISE" }.to_string();
                    ci.has_confidence = ci.verdict != "NOISE";
                }
                let cliffs = (!ctrl_vals_v.is_empty() && !arm_vals_v.is_empty()).then(|| sign * crate::inference::cliffs_delta(&arm_vals_v, &ctrl_vals_v));
                let bon2_ci = (!bon2_refs.is_empty() && th.theory_id != "TH-116")
                    .then(|| compute_ci90(&scorer.direction, &bon2_refs, &arm_refs));
                // A relative delta_min is a fraction of this cell's CONTROL median (multiplicative scorers).
                let ctrl_median = median(&ctrl.iter().map(|(_, v)| *v).collect::<Vec<_>>());
                let delta_min = match (delta_min_spec, delta_min_mode.as_str()) {
                    (Some(f), "relative") if !ctrl.is_empty() => Some(f * ctrl_median.abs()),
                    (s, _) => s,
                };
                let attainable_ceiling = outcomes.get(&family).and_then(|o| o.ceiling(&scorer.scorer_id));
                let headroom = attainable_ceiling.filter(|_| !ctrl.is_empty()).map(|best| {
                    let control_mean = ctrl.iter().map(|(_, value)| value).sum::<f64>() / ctrl.len() as f64;
                    if scorer.direction == "lower" { control_mean - best } else { best - control_mean }
                });
                let excluded = excluded_for(&family);
                let timed_out = timeouts.get(&family).copied().unwrap_or_default();
                let (question_tags, run_ids) = accounting.remove(&family).unwrap_or_default();
                let cell_bounds = bounds_by_family.get(&family).copied();
                cells.push(crate::advice::CellIn {
                    engine: engine.clone(), inference, cliffs_delta: cliffs,
                    question_tags, run_ids,
                    benchmark_id: b.benchmark_id.clone(),
                    family: family.family,
                    benchmark_rev: b.current_version.clone(),
                    instrument: family.instrument,
                    task_subset: family.task_subset,
                    models,
                    attainable_ceiling, headroom,
                    delta_min,
                    delta_min_mode: delta_min_mode.clone(),
                    delta_min_spec,
                    ctrl_vals: ctrl.iter().map(|(_, v)| *v).collect(),
                    arm_vals: arm.iter().map(|(_, v)| *v).collect(),
                    granularity,
                    ci,
                    bon2: bon2_ci,
                    excluded,
                    timed_out,
                    voided: false,
                    ungated, ungated_detail, legacy, mechanism, interleaving,
                    bounds: cell_bounds,
                });
            }
        }
        let mut out = crate::advice::evaluate(&th.theory_id, &th.status, th.theory_id == "TH-116", &scope, cells, self.enforce_validity);
        out["question_benchmarks"] = rel.question_benchmarks();
        out["unlinked_benchmarks"] = json!(unlinked);
        if self.enforce_validity {
            out["owner_question_id"] = json!(th.owner_question_id);
            out["no_interleaved_control"] = json!(no_interleaved_control);
            out["excluded_stage"] = json!({
                "screener": stage_counts.get("screener").copied().unwrap_or_default(),
                "pilot": stage_counts.get("pilot").copied().unwrap_or_default(),
                "smoke": stage_counts.get("smoke").copied().unwrap_or_default(),
                "cells": excluded_cells,
            });
        }
        let cur = canonical_theory_status(&th.status);
        let backed = out["cells"].as_array().is_some_and(|cs| {
            cs.iter().any(|c| c["n_treatment"].as_u64().unwrap_or(0) > 0 && c["n_control"].as_u64().unwrap_or(0) > 0)
        });
        if (cur == "accepted" || cur == "rejected") && !backed {
            if let Some(flags) = out["flags"].as_array_mut() {
                flags.push(json!(format!(
                    "status '{cur}' has no scored treatment + control cell behind it (a cross-model comparison must be cited in the status log)"
                )));
            }
        }
        Ok(out)
    }

    pub fn attach_theory_log(
        &self,
        theory_id: &str,
        req: AttachTheoryLogReq,
    ) -> LedgerResult<Value> {
        self.attach_theory_log_as(theory_id, req, None)
    }

    /// `attach_theory_log` on behalf of `caller`, the default author (None: unauthenticated, "analyst").
    pub fn attach_theory_log_as(
        &self,
        theory_id: &str,
        req: AttachTheoryLogReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        if self.db.get_theory(theory_id)?.is_none() {
            return Err(LedgerError::NotFound(format!(
                "unknown theory: {theory_id}"
            )));
        }
        if req.body.trim().is_empty() {
            return Err(LedgerError::BadRequest("body is required".into()));
        }
        let log = TheoryLogRecord {
            log_id: format!("log-{}", Uuid::new_v4().simple()),
            theory_id: theory_id.to_string(),
            kind: req.kind,
            author: log_author(req.author, caller),
            run_ids: req.run_ids,
            body: req.body,
            created_at: now_iso8601(),
        };
        self.db.insert_theory_log(&log)?;
        let mut out = serde_json::to_value(&log)?;
        out["ok"] = json!(true);
        out["applied"] = json!(true);
        out["logs"] = json!(self.db.list_theory_logs(theory_id)?.len());
        Ok(out)
    }

    pub async fn get_theory_results(
        &self,
        theory_id: &str,
        model: Option<&str>,
        question_id: Option<&str>,
    ) -> LedgerResult<Value> {
        let th = self
            .db
            .get_theory(theory_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {theory_id}")))?;
        let rel = self.relevance_on(&th, question_id)?;
        let logs = self.db.list_theory_logs(theory_id)?;
        let confidence = self.check_theory_confidence(theory_id, model, question_id).await?;
        // `runs` is the theory's full history; `counted_run_ids` are the ok runs on its questions' linked
        // benchmarks, the only ones that count toward its score (invalid runs never count).
        let runs = self
            .db
            .list_runs(None, None, model, None, Some(theory_id), None, None)?;
        let counted: Vec<&str> = runs.iter().filter(|r| r.status == "ok" && rel.counts(&r.benchmark_id)).map(|r| r.run_id.as_str()).collect();
        // No model: the confidence answers per model (by_model) and `models` names every model the theory has runs for.
        let models = match model {
            Some(m) => vec![m.to_string()],
            None => self.theory_models(theory_id)?,
        };
        Ok(json!({
            "theory": th,
            "models": models,
            "logs": logs,
            "question_benchmarks": rel.question_benchmarks(),
            "confidence": confidence,
            "counted_run_ids": counted,
            "runs": runs,
        }))
    }

    // --- Runs & High-Resolution Outcomes ---

    /// `record_run` with auth off: nothing is required; a given code_ref is recorded unchecked.
    pub fn record_run(&self, req: RecordRunReq) -> LedgerResult<Value> {
        let code = req.code_ref.as_ref().map(|c| c.qualified()).filter(|c| c.repo_commit().is_some());
        self.record_run_with(req, code, None)
    }

    /// `record_run` on behalf of `caller`: a control run, or a run of anyone's theory. The arm defaults to the theory,
    /// or to CONTROL without one. A signed-in caller (a runner token acts as its minter) must cite the code the run ran,
    /// `code_ref {repo, commit}` (`run_code`: FIELD_REQUIRED, code_not_found, code_host_unsupported,
    /// code_host_not_allowed, each with `details.how_to`), and is recorded as its submitter when the run has none yet; the
    /// run starts uncertified, and a run of someone else's theory is labelled reproduced_by the caller. A run on a
    /// benchmark with a build is labelled with the build's readiness. None (auth off) records no person and checks no code.
    pub async fn record_run_as(&self, mut req: RecordRunReq, caller: Option<&str>) -> LedgerResult<Value> {
        let b = self
            .db
            .get_benchmark(req.benchmark_id.trim())?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {}", req.benchmark_id)))?;
        req.benchmark_id = b.benchmark_id.clone();
        req.theory_id = req.theory_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let theory = match req.theory_id.as_deref() {
            Some(t) => self.db.get_theory(&crate::db::normalize_id_case(t, "TH-"))?,
            None => None,
        };
        if let Some(t) = &theory {
            req.theory_id = Some(t.theory_id.clone());
        }
        if req.arm.trim().is_empty() {
            req.arm = req.theory_id.clone().unwrap_or_else(|| "CONTROL".into());
        }
        let control = req.arm.trim().eq_ignore_ascii_case("CONTROL");
        if !control && req.theory_id.is_none() {
            return Ok(refused(
                "TREATMENT_MISSING_THEORY_ID",
                "a non-CONTROL (treatment) run requires a non-empty theory_id",
                json!({ "arm": req.arm }),
            ));
        }
        checked_run(&req.status, req.cause.as_deref(), req.analysis_ref.as_deref())?;
        let tag = |key: &str| req.tags.get(key).and_then(Value::as_str).map(str::to_owned);
        let question = tag("question").or_else(|| req.question.clone()).or_else(|| theory.as_ref().and_then(|t| t.owner_question_id.clone()));
        let stage = tag("stage");
        if control && let Some(refusal) = self.wrong_pilot_model(&b.benchmark_id, stage.as_deref(), &req.model)? {
            return Ok(refusal);
        }
        let code = match self.run_code(req.code_ref.as_ref(), caller, &b.benchmark_id, req.theory_id.as_deref(), question.as_deref()).await? {
            Ok(code) => code,
            Err(refusal) => return Ok(refusal),
        };
        if caller.is_some() && theory.is_none() && let Some(t) = &req.theory_id {
            return Err(LedgerError::NotFound(format!("unknown theory: {t}")));
        }
        let (theory_owner, theory_submitted_by) = match &theory {
            Some(t) => (self.db.theory_owner(&t.theory_id)?, self.db.theory_submitted_by(&t.theory_id)?),
            None => (None, None),
        };
        let reproduced_by = caller.filter(|who| theory.is_some() && theory_owner.as_deref() != Some(who));
        let build = self.build_label(&b.benchmark_id, stage.as_deref())?;

        let model = req.model.clone();
        let mut out = self.record_run_with(req, code.clone(), caller)?;
        let run_id = out["run_id"].as_str().unwrap_or_default().to_string();
        self.db.set_run_recorded(&run_id, reproduced_by)?;
        out["ok"] = json!(true);
        out["applied"] = json!(true);
        if let Some(who) = caller {
            out["as"] = json!(who);
            out["certification"] = json!("uncertified");
        }
        if control {
            out["control"] = json!(true);
        }
        if let Some(who) = reproduced_by {
            out["reproduced_by"] = json!(who);
            out["theory_submitted_by"] = json!(theory_submitted_by);
            out["theory_owner"] = json!(theory_owner);
        }
        if out["status"] == "ok"
            && let Some(t) = &theory
            && let Some(mut event) = self.check_and_emit_notable_result(&b.benchmark_id, &model, &t.theory_id).await
        {
            event["event"] = json!("benchmark.notable_result");
            event["code_ref"] = json!(code);
            out["notable_result"] = json!(true);
            out["badge"] = json!("Notable Result");
            out["notable_event"] = event;
        }
        if let Some(label) = build {
            self.start_progress(&run_id, out["status"] == "running", &label)?;
            out["build_readiness"] = json!(label.readiness);
            out["below_standard"] = json!(label.below_standard);
        }
        Ok(out)
    }

    /// record_run's write, then the submitter (when it has none) and the code (as given; never cleared by a run that
    /// gives none).
    fn record_run_with(&self, req: RecordRunReq, code: Option<CodeRef>, caller: Option<&str>) -> LedgerResult<Value> {
        let mut out = self.write_run(req, None)?.expect("record_run upserts");
        if let Some(run_id) = out["run_id"].as_str().map(str::to_owned) {
            if let Some(who) = caller {
                self.db.set_run_submitter(&run_id, who)?;
            }
            if let Some(c) = &code {
                self.db.set_run_code(&run_id, c)?;
                out["code_ref"] = self.run_code_ref(&run_id)?;
            }
        }
        Ok(out)
    }

    /// record_run's body. With a submission (submit_run) the run's provenance is written in the same transaction, an
    /// existing run id answers None (already_exists) and tags.question is not required (a supplied one is checked).
    fn write_run(&self, mut req: RecordRunReq, sub: Option<&RunProvenance>) -> LedgerResult<Option<Value>> {
        if let Some(q) = req.question.take().filter(|s| !s.trim().is_empty()) {
            if !req.tags.is_object() {
                req.tags = json!({});
            }
            if let Some(obj) = req.tags.as_object_mut() {
                obj.entry("question".to_string()).or_insert_with(|| json!(q.trim()));
            }
        }
        if self.enforce_validity && req.tags.get("stage").is_some_and(|stage|
            !matches!(stage.as_str(), Some("screener" | "pilot" | "smoke" | "scored"))) {
            return Err(LedgerError::BadRequest("tags.stage must be screener, pilot, smoke or scored".into()));
        }
        if req.arm.trim().is_empty() {
            return Err(LedgerError::BadRequest("arm is required".into()));
        }
        let arm_trimmed = req.arm.trim();
        let clean_theory_id = req
            .theory_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if !arm_trimmed.eq_ignore_ascii_case("CONTROL") && clean_theory_id.is_none() {
            return Err(LedgerError::BadRequest(format!(
                "treatment run (arm '{arm_trimmed}') requires a non-empty theory_id; supply theory_id (look up via list_theories or register via submit_theory) or use arm \"CONTROL\" for a baseline control run"
            )));
        }
        let b = self
            .db
            .get_benchmark(&req.benchmark_id)?
            .ok_or_else(|| {
                LedgerError::NotFound(format!("unknown benchmark: {}", req.benchmark_id))
            })?;
        let (run_status, cause) = checked_run(&req.status, req.cause.as_deref(), req.analysis_ref.as_deref())?;
        let now = now_iso8601();
        let completed_at = if run_status == "running" {
            None
        } else {
            Some(now.clone())
        };
        // Where a question is required, a run of a theory that names none is for the question the theory was proposed for.
        if self.require_run_question && req.tags.get("question").is_none()
            && let Some(tid) = &clean_theory_id
            && let Some(q) = self.db.get_theory(&crate::db::normalize_id_case(tid, "TH-"))?.and_then(|t| t.owner_question_id)
        {
            if !req.tags.is_object() {
                req.tags = json!({});
            }
            req.tags["question"] = json!(q);
        }
        if self.enforce_validity {
            match req.tags.get("question") {
                None if self.require_run_question && sub.is_none() && self.db.get_build(&b.benchmark_id)?.is_none() => return Err(LedgerError::BadRequest("tags.question is required".into())),
                Some(value) => {
                    let known = match value.as_str() {
                        Some(id) => self.db.get_question(id)?.is_some(),
                        None => false,
                    };
                    if !known {
                        return Err(LedgerError::BadRequest(format!("unknown tags.question: {value}")));
                    }
                }
                None => {}
            }
        }
        let mut rec = RunRecord {
            run_id: req.run_id.clone(),
            benchmark_id: b.benchmark_id.clone(),
            benchmark_rev: req.benchmark_rev.unwrap_or(b.current_version),
            arm: req.arm.clone(),
            theory_id: clean_theory_id,
            model: req.model.clone(),
            wave: req.wave,
            status: run_status.clone(),
            failure_reason: req.failure_reason,
            failure_category: req.failure_category,
            cause: cause.map(str::to_owned),
            analysis_ref: req.analysis_ref,
            timed_out: req.timed_out || req.status.trim().eq_ignore_ascii_case("timeout"),
            tokens: req.tokens,
            agent_time_s: req.agent_time_s,
            paired_control_run_id: req.paired_control_run_id,
            evidence_path: req.evidence_path.filter(|p| !p.trim().is_empty()),
            tags: req.tags,
            created_at: now,
            completed_at,
            submitted_by: None,
            submitted_by_name: None,
            scorer_revision: None,
        };
        let count = match sub {
            None => self.db.allocate_and_upsert_run_with_outcomes(&mut rec, &req.outcomes, req.overwrite)?,
            Some(p) => match self.db.insert_submitted_run(&mut rec, &req.outcomes, p)? {
                Some(n) => n,
                None => return Ok(None),
            },
        };

        if self.enforce_validity && rec.tags.get("question").is_none() {
            tracing::warn!(code = "question_required", run_id = %rec.run_id, benchmark_id = %rec.benchmark_id,
                "accepted run without tags.question during rollout");
        }
        let event_name = if rec.status == "running" {
            "run.started"
        } else {
            "run.completed"
        };
        self.emit(
            event_name,
            &rec.benchmark_id,
            json!({
                "run_id": rec.run_id,
                "benchmark_id": rec.benchmark_id,
                "benchmark_rev": rec.benchmark_rev,
                "arm": rec.arm,
                "theory_id": rec.theory_id,
                "question_id": rec.tags["question"],
                "wave": rec.wave,
                "model": rec.model,
                "status": rec.status,
                "tokens": rec.tokens,
                "agent_time_s": rec.agent_time_s,
                "total_outcomes": count,
            }),
        );
        if rec.status != "running" {
            for (ev_type, key, payload) in crate::planner::plan_events_for_run(
                &self.db,
                &rec.benchmark_id,
                &rec.model,
                &rec.arm,
                &rec.run_id,
                &rec.status,
            ) {
                self.emit(ev_type, &key, payload);
            }
        }
        let event_emitted: Option<&str> = Some(event_name);

        let mut resp = json!({
            "run_id": rec.run_id,
            "benchmark_id": rec.benchmark_id,
            "benchmark_rev": rec.benchmark_rev,
            "status": rec.status,
            "cause": rec.cause,
            "tags": rec.tags,
            "timed_out": rec.timed_out,
            "outcome_count": count,
            "event_emitted": event_emitted,
        });
        if rec.status == "ok" {
            let has_passing_gate = self
                .db
                .list_gates()?
                .iter()
                .any(|g| g.benchmark_id == rec.benchmark_id && g.passed);
            if !has_passing_gate {
                resp["gate_hint"] = json!(
                    "No passing smoke gate exists for this benchmark yet; call record_gate (kind='smoke', passed=true) so runs count toward the status a theory's results imply."
                );
            }
        }
        Ok(Some(resp))
    }

    /// Anyone submits a run with the exact code it ran (multi-user). A theory run's arm is its theory; `control: true`
    /// submits a control run (arm CONTROL, no theory). The run is complete (status ok), starts uncertified and ranks at
    /// once; a run of a theory someone else submitted is labelled reproduced_by the caller. Refusals: already_exists
    /// (the run id exists; never overwritten), code_not_found. Authenticated, `code_ref {repo, commit}` is required and
    /// checked on its code host (GitHub, or a configured GitLab; `host` is folded into the recorded repo). tags.question defaults to the theory's question and is not required (a control serves every
    /// question that links the benchmark). With auth off (None) nobody is recorded and nothing is checked.
    pub async fn submit_run_as(&self, req: SubmitRunReq, caller: Option<&str>) -> LedgerResult<Value> {
        let b = self
            .db
            .get_benchmark(req.benchmark_id.trim())?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {}", req.benchmark_id)))?;
        let theory_id = req.theory_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let theory = match (req.control, theory_id) {
            (true, Some(_)) => return Err(LedgerError::BadRequest("a control run (control: true) takes no theory_id".into())),
            (true, None) => None,
            (false, None) => return Err(LedgerError::BadRequest("theory_id is required (or control: true for a control run)".into())),
            (false, Some(tid)) => Some(
                self.db
                    .get_theory(&crate::db::normalize_id_case(tid, "TH-"))?
                    .ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {tid}")))?,
            ),
        };
        let run_id = req.run_id.trim().to_string();
        if !run_id.is_empty() && !run_id.eq_ignore_ascii_case("auto") && self.db.get_run(&run_id)?.is_some() {
            return Ok(run_exists(&run_id));
        }
        if theory.is_none() && let Some(refusal) = self.wrong_pilot_model(&b.benchmark_id, req.tags.get("stage").and_then(Value::as_str), &req.model)? {
            return Ok(refusal);
        }
        let theory_ref = theory.as_ref().map(|t| t.theory_id.clone());
        let question = req.tags.get("question").and_then(Value::as_str).map(str::to_owned).or_else(|| theory.as_ref().and_then(|t| t.owner_question_id.clone()));
        let code = match self.run_code(req.code_ref.as_ref(), caller, &b.benchmark_id, theory_ref.as_deref(), question.as_deref()).await? {
            Ok(code) => code,
            Err(refusal) => return Ok(refusal),
        };
        let theory_submitted_by = match &theory {
            Some(t) => self.db.theory_owner(&t.theory_id)?,
            None => None,
        };
        let reproduced_by = match (caller, &theory) {
            (Some(who), Some(_)) if theory_submitted_by.as_deref() != Some(who) => Some(who.to_string()),
            _ => None,
        };
        let model_for_check = req.model.clone();
        let mut tags = req.tags;
        if !tags.is_object() {
            tags = json!({});
        }
        if tags.get("question").is_none()
            && let Some(q) = theory.as_ref().and_then(|t| t.owner_question_id.clone())
        {
            tags["question"] = json!(q);
        }
        let sub = RunProvenance {
            submitted_by: caller.map(str::to_owned),
            code_repo: code.as_ref().map(|c| c.repo.clone()),
            code_commit: code.as_ref().map(|c| c.commit.clone()),
            code_path: code.as_ref().and_then(|c| c.path.clone()),
            reproduced_by: reproduced_by.clone(),
            ..Default::default()
        };
        let rec = RecordRunReq {
            run_id: run_id.clone(),
            benchmark_id: b.benchmark_id.clone(),
            benchmark_rev: None,
            arm: theory.as_ref().map(|t| t.theory_id.clone()).unwrap_or_else(|| "CONTROL".to_string()),
            theory_id: theory.as_ref().map(|t| t.theory_id.clone()),
            model: req.model,
            wave: None,
            status: "ok".to_string(),
            failure_reason: None,
            failure_category: None,
            cause: None,
            analysis_ref: None,
            timed_out: false,
            tokens: req.tokens,
            agent_time_s: req.agent_time_s,
            overwrite: false,
            paired_control_run_id: None,
            evidence_path: None,
            tags,
            question: None,
            outcomes: req.outcomes,
            code_ref: None,
        };
        let Some(mut out) = self.write_run(rec, Some(&sub))? else {
            return Ok(run_exists(&run_id));
        };
        out["ok"] = json!(true);
        out["applied"] = json!(true);
        out["certification"] = json!("uncertified");
        out["submitted_by"] = json!(caller);
        if theory.is_none() {
            out["control"] = json!(true);
        } else {
            out["theory_owner"] = json!(theory_submitted_by);
        }
        if let Some(who) = reproduced_by {
            out["reproduced_by"] = json!(who);
            out["theory_submitted_by"] = json!(theory_submitted_by);
        }
        if let Some(ref t) = theory {
            if let Some(ev) = self.check_and_emit_notable_result(&b.benchmark_id, &model_for_check, &t.theory_id).await {
                out["notable_result"] = json!(true);
                out["badge"] = json!("Notable Result");
                out["notable_event"] = ev;
            }
        }
        Ok(out)
    }

    /// The benchmark's owner certifies a run on it: an attestation (they may rerun the submitted commit, read the code
    /// or trust the submitter); the ledger records who, when and an optional note and keeps the submitted score.
    /// Refusals: not_owner (an authenticated caller who does not own the run's benchmark, the question owner
    /// included), already_certified (a run is certified once). With auth off the local user certifies.
    pub fn certify_run(&self, run_id: &str, req: CertifyRunReq, caller: Option<&str>) -> LedgerResult<Value> {
        let run = self
            .db
            .get_run(run_id.trim())?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))?;
        let owner = self.db.benchmark_owner(&run.benchmark_id)?.flatten();
        if let Some(who) = caller
            && owner.as_deref() != Some(who)
        {
            return Ok(refused(
                "not_owner",
                format!(
                    "only the owner of {} ({}) certifies runs on it",
                    run.benchmark_id,
                    owner.as_deref().unwrap_or("nobody")
                ),
                json!({"benchmark_id": run.benchmark_id, "owner": owner, "caller": who}),
            ));
        }
        let by = caller.unwrap_or(LOCAL_USER);
        let note = req.note.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(already) = self.db.certify_run(&run.run_id, by, note)? {
            return Ok(refused(
                "already_certified",
                format!("{} is already certified", run.run_id),
                json!({"run_id": run.run_id, "certified_by": already}),
            ));
        }
        self.emit("ledger.updated", &run.benchmark_id, json!({ "entity": "run_certification", "id": run.run_id }));
        let counts_in: Vec<Value> = self
            .db
            .questions_of_benchmark(&run.benchmark_id)?
            .into_iter()
            .map(|(id, title)| {
                let more = format!("Call get_research_question {{ question_id: \"{id}\", certified_only: true }} for this question's leaderboard on certified runs only.");
                json!({ "question_id": id, "title": title, "more": more })
            })
            .collect();
        Ok(json!({
            "ok": true,
            "applied": true,
            "run_id": run.run_id,
            "certification": "certified",
            "certified_by": by,
            "note": note,
            "counts_in": counts_in,
        }))
    }

    pub fn append_run_outcomes(
        &self,
        run_id: &str,
        outcomes: &[OutcomeRecord],
    ) -> LedgerResult<Value> {
        let total = self.db.append_outcomes(run_id, outcomes)?;
        let benchmark_id = self
            .db
            .get_run(run_id)?
            .map(|r| r.benchmark_id)
            .unwrap_or_default();
        self.emit(
            "run.outcomes",
            &benchmark_id,
            json!({
                "run_id": run_id,
                "benchmark_id": benchmark_id,
                "appended": outcomes.len(),
                "total_outcomes": total,
            }),
        );
        Ok(json!({
            "run_id": run_id,
            "appended": outcomes.len(),
            "total_outcomes": total,
        }))
    }

    pub fn complete_run(&self, run_id: &str, req: CompleteRunReq) -> LedgerResult<Value> {
        let (status, cause) = checked_run(&req.status, req.cause.as_deref(), req.analysis_ref.as_deref())?;
        // A failed run is a bad experiment: it is stored as invalid, with a reason.
        let failure_reason = match (&status[..], req.failure_reason.as_deref().map(str::trim)) {
            ("invalid", None | Some("")) => Some("run failed (no reason recorded)"),
            (_, r) => r,
        };
        let (run, total_outcomes) = self.db.complete_run(
            run_id,
            &status,
            req.tokens,
            req.agent_time_s,
            failure_reason,
            req.failure_category.as_deref(),
            cause,
            req.analysis_ref.as_deref(),
            req.evidence_path.as_deref().filter(|p| !p.trim().is_empty()),
            if req.status.trim().eq_ignore_ascii_case("timeout") { Some(true) } else { req.timed_out },
        )?;
        self.emit(
            "run.completed",
            &run.benchmark_id,
            json!({
                "run_id": run.run_id,
                "benchmark_id": run.benchmark_id,
                "benchmark_rev": run.benchmark_rev,
                "arm": run.arm,
                "theory_id": run.theory_id,
                "question_id": run.tags["question"],
                "wave": run.wave,
                "model": run.model,
                "status": run.status,
                "tokens": run.tokens,
                "agent_time_s": run.agent_time_s,
                "total_outcomes": total_outcomes,
            }),
        );
        self.end_progress(&run.run_id)?;
        for (ev_type, key, payload) in crate::planner::plan_events_for_run(
            &self.db,
            &run.benchmark_id,
            &run.model,
            &run.arm,
            &run.run_id,
            &run.status,
        ) {
            self.emit(ev_type, &key, payload);
        }
        Ok(json!({
            "run_id": run.run_id,
            "status": run.status,
            "cause": run.cause,
            "timed_out": run.timed_out,
            "benchmark_id": run.benchmark_id,
            "benchmark_rev": run.benchmark_rev,
            "outcome_count": total_outcomes,
            "total_outcomes": total_outcomes,
            "event_emitted": "run.completed",
        }))
    }

    pub async fn complete_run_async(&self, run_id: &str, req: CompleteRunReq) -> LedgerResult<Value> {
        let mut out = self.complete_run(run_id, req)?;
        if out.get("status").and_then(Value::as_str) == Some("ok") {
            if let Ok(Some(run)) = self.db.get_run(run_id) {
                if let Some(ref tid) = run.theory_id {
                    if let Some(ev) = self.check_and_emit_notable_result(&run.benchmark_id, &run.model, tid).await {
                        out["notable_result"] = json!(true);
                        out["badge"] = json!("Notable Result");
                        out["notable_event"] = ev;
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn set_run_evidence(&self, run_id: &str, req: SetRunEvidenceReq) -> LedgerResult<Value> {
        if req.evidence_path.trim().is_empty() {
            return Err(LedgerError::BadRequest("evidence_path must not be empty".into()));
        }
        let run = self.db.set_run_evidence(run_id, req.evidence_path.trim())?;
        self.emit(
            "run.updated",
            &run.benchmark_id,
            json!({"run_id": run.run_id, "benchmark_id": run.benchmark_id, "evidence_path": run.evidence_path}),
        );
        Ok(json!({"ok": true, "run": run}))
    }

    pub fn invalidate_runs(&self, req: InvalidateRunsReq) -> LedgerResult<Value> {
        let reason = req.reason.trim();
        if reason.is_empty() {
            return Err(LedgerError::BadRequest("reason is required".into()));
        }
        if req.run_ids.is_empty() && req.wave.as_deref().is_none_or(|w| w.trim().is_empty()) {
            return Err(LedgerError::BadRequest(
                "give run_ids or a wave (refusing to invalidate every run)".into(),
            ));
        }
        let cause = invalidation_cause(req.cause.as_deref(), req.analysis_ref.as_deref())?;
        let mut ids: Vec<String> = req.run_ids.iter().map(|s| s.trim().to_string()).collect();
        if let Some(wave) = req.wave.as_deref().filter(|w| !w.trim().is_empty()) {
            let status = req.status.as_deref().map(canonical_run_status);
            for r in self.db.list_runs(
                req.benchmark_id.as_deref(),
                None,
                None,
                req.arm.as_deref(),
                req.theory_id.as_deref(),
                status.as_deref(),
                Some(wave.trim()),
            )? {
                ids.push(r.run_id);
            }
        }
        ids.sort();
        ids.dedup();
        let (runs, already) = self.db.invalidate_runs(
            &ids, reason, req.failure_category.as_deref(), cause, req.analysis_ref.as_deref(),
        )?;
        for run in &runs {
            self.emit(
                "run.updated",
                &run.benchmark_id,
                json!({"run_id": run.run_id, "benchmark_id": run.benchmark_id, "status": run.status}),
            );
        }
        Ok(json!({
            "ok": true,
            "applied": true,
            "invalidated": runs.iter().map(|r| r.run_id.clone()).collect::<Vec<_>>(),
            "already_invalid": already,
            "count": runs.len(),
            "reason": reason,
        }))
    }

    pub fn update_run_status(&self, run_id: &str, req: UpdateRunStatusReq) -> LedgerResult<Value> {
        let reason = req.reason.trim();
        if reason.is_empty() {
            return Err(LedgerError::BadRequest("reason is required".into()));
        }
        let (status, cause) = checked_run(&req.status, req.cause.as_deref(), req.analysis_ref.as_deref())?;
        let run = self.db.update_run_status(
            run_id,
            &status,
            reason,
            req.failure_category.as_deref(),
            cause,
            req.analysis_ref.as_deref(),
            req.status.trim().eq_ignore_ascii_case("timeout"),
        )?;
        self.emit(
            "run.updated",
            &run.benchmark_id,
            json!({
                "run_id": run.run_id,
                "benchmark_id": run.benchmark_id,
                "status": run.status,
            }),
        );
        Ok(serde_json::to_value(&run)?)
    }

    /// True when `caller` is allowed to attribute `run`'s `theory_id`:
    /// the run's submitter, owner of the run's benchmark (or a question linking it), or owner of `tags.question`.
    pub fn can_attribute_run(&self, run: &RunRecord, caller: &str) -> LedgerResult<bool> {
        if run.submitted_by.as_deref() == Some(caller) {
            return Ok(true);
        }
        if self.db.owns_benchmark_or_linking_question(caller, &run.benchmark_id)? {
            return Ok(true);
        }
        if let Some(q) = run
            .tags
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let qid = crate::db::normalize_id_case(q, "Q");
            if self.db.question_owner(&qid)?.flatten().as_deref() == Some(caller) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn theory_belongs_to_question(&self, theory: &TheoryRecord, qid: &str) -> LedgerResult<bool> {
        let qnorm = crate::db::normalize_id_case(qid.trim(), "Q");
        if theory
            .owner_question_id
            .as_deref()
            .is_some_and(|oq| oq.eq_ignore_ascii_case(&qnorm))
        {
            return Ok(true);
        }
        let qids = self
            .db
            .questions_of_theory(&theory.theory_id, theory.owner_question_id.as_deref())?;
        Ok(qids.iter().any(|q| q.eq_ignore_ascii_case(&qnorm)))
    }

    /// Attribute a single existing run's `theory_id` in place without mutating outcomes, scores, or gates. The run keeps
    /// who changed it, when, the theory before and `reason`.
    pub fn attribute_single_run(
        &self,
        run_id: &str,
        theory_id: &str,
        force: bool,
        reason: Option<&str>,
        caller: Option<&str>,
        is_runner_token: bool,
    ) -> Result<Value, AttributionError> {
        let tid_raw = theory_id.trim();
        if tid_raw.is_empty() {
            return Err(AttributionError::BadRequest {
                code: "THEORY_ID_REQUIRED",
                message: "theory_id is required".into(),
                details: json!({"field": "theory_id"}),
            });
        }
        let tid = crate::db::normalize_id_case(tid_raw, "TH-");
        let theory = self
            .db
            .get_theory(&tid)
            .map_err(AttributionError::Internal)?
            .ok_or_else(|| AttributionError::NotFound(format!("unknown theory: {tid}")))?;
        let rid = run_id.trim();
        let run = self
            .db
            .get_run(rid)
            .map_err(AttributionError::Internal)?
            .ok_or_else(|| AttributionError::NotFound(format!("unknown run_id: {rid}")))?;

        if let Some(who) = caller {
            let allowed = self.can_attribute_run(&run, who).map_err(AttributionError::Internal)?;
            if !allowed {
                return Err(if is_runner_token {
                    AttributionError::Forbidden {
                        code: "RUNNER_TOKEN_FORBIDDEN",
                        message: format!(
                            "set_run_theory is refused for an API token on run '{}' (benchmark {}): a runner token may \
                             attribute runs only on work its minter ({who}) owns or submitted.",
                            run.run_id, run.benchmark_id
                        ),
                        details: json!({"tool": "set_run_theory", "run_id": run.run_id, "benchmark_id": run.benchmark_id, "minter": who}),
                    }
                } else {
                    AttributionError::Forbidden {
                        code: "NOT_OWNER",
                        message: format!(
                            "caller '{who}' does not own run '{}', its benchmark '{}', or its question",
                            run.run_id, run.benchmark_id
                        ),
                        details: json!({"run_id": run.run_id, "benchmark_id": run.benchmark_id, "caller": who}),
                    }
                });
            }
        }

        if run.arm.trim().eq_ignore_ascii_case("CONTROL") {
            return Err(AttributionError::BadRequest {
                code: "CANNOT_ATTRIBUTE_CONTROL",
                message: format!(
                    "cannot attribute CONTROL run '{}' to theory '{}'; CONTROL runs must have no theory_id",
                    run.run_id, theory.theory_id
                ),
                details: json!({"run_id": run.run_id, "arm": run.arm, "theory_id": theory.theory_id}),
            });
        }

        if let Some(run_q) = run
            .tags
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let belongs = self
                .theory_belongs_to_question(&theory, run_q)
                .map_err(AttributionError::Internal)?;
            if !belongs {
                return Err(AttributionError::BadRequest {
                    code: "THEORY_QUESTION_MISMATCH",
                    message: format!(
                        "theory '{}' does not belong to run '{}' question '{}'",
                        theory.theory_id, run.run_id, run_q
                    ),
                    details: json!({
                        "run_id": run.run_id,
                        "question_id": run_q,
                        "theory_id": theory.theory_id,
                        "theory_owner_question_id": theory.owner_question_id,
                    }),
                });
            }
        }

        if let Some(existing) = run
            .theory_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if existing.eq_ignore_ascii_case(&theory.theory_id) {
                return Ok(json!({
                    "ok": true,
                    "applied": false,
                    "unchanged": true,
                    "attributed": [],
                    "run_id": run.run_id,
                    "benchmark_id": run.benchmark_id,
                    "arm": run.arm,
                    "theory_id": theory.theory_id,
                }));
            }
            if !force {
                return Err(AttributionError::Conflict {
                    code: "RUN_ALREADY_ATTRIBUTED",
                    message: format!(
                        "run '{}' is already attributed to '{}'; pass force: true to reassign to '{}'",
                        run.run_id, existing, theory.theory_id
                    ),
                    details: json!({
                        "run_id": run.run_id,
                        "existing_theory_id": existing,
                        "requested_theory_id": theory.theory_id,
                    }),
                });
            }
        }

        let previous = run.theory_id.clone();
        let updated = self
            .db
            .set_run_theory(&run.run_id, &theory.theory_id, reason.map(str::trim).filter(|r| !r.is_empty()), caller.unwrap_or(LOCAL_USER))
            .map_err(AttributionError::Internal)?;
        self.emit(
            "run.attributed",
            &updated.benchmark_id,
            json!({
                "run_id": updated.run_id,
                "benchmark_id": updated.benchmark_id,
                "arm": updated.arm,
                "theory_id": updated.theory_id,
                "previous_theory_id": previous,
                "attributed_by": caller,
            }),
        );
        Ok(json!({
            "ok": true,
            "applied": true,
            "unchanged": false,
            "attributed": [&updated.run_id],
            "run_id": updated.run_id,
            "benchmark_id": updated.benchmark_id,
            "arm": updated.arm,
            "theory_id": updated.theory_id,
            "previous_theory_id": previous,
        }))
    }

    /// Attribute a registered `theory_id` to either one run (`run_id`) or all matching non-CONTROL runs on a
    /// question (`question_id` + `arm`, optionally narrowed by `benchmark_id` and `wave`).
    pub fn set_run_theory(
        &self,
        req: SetRunTheoryReq,
        caller: Option<&str>,
        is_runner_token: bool,
    ) -> Result<Value, AttributionError> {
        let single_id = req.run_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(rid) = single_id {
            return self.attribute_single_run(rid, &req.theory_id, req.force, req.reason.as_deref(), caller, is_runner_token);
        }

        let qid_raw = req
            .question_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AttributionError::BadRequest {
                code: "INVALID_SELECTOR",
                message: "provide either run_id or both question_id and arm".into(),
                details: json!({"required": ["run_id", "question_id + arm"]}),
            })?;
        let arm_raw = req
            .arm
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AttributionError::BadRequest {
                code: "INVALID_SELECTOR",
                message: "arm is required when run_id is omitted".into(),
                details: json!({"field": "arm"}),
            })?;
        if arm_raw.eq_ignore_ascii_case("CONTROL") {
            return Err(AttributionError::BadRequest {
                code: "CANNOT_ATTRIBUTE_CONTROL",
                message: "cannot attribute CONTROL runs to a theory_id".into(),
                details: json!({"arm": arm_raw}),
            });
        }
        let tid_raw = req.theory_id.trim();
        if tid_raw.is_empty() {
            return Err(AttributionError::BadRequest {
                code: "THEORY_ID_REQUIRED",
                message: "theory_id is required".into(),
                details: json!({"field": "theory_id"}),
            });
        }

        let qid = crate::db::normalize_id_case(qid_raw, "Q");
        if self.db.get_question(&qid).map_err(AttributionError::Internal)?.is_none() {
            return Err(AttributionError::NotFound(format!("unknown question: {qid}")));
        }
        let tid = crate::db::normalize_id_case(tid_raw, "TH-");
        let theory = self
            .db
            .get_theory(&tid)
            .map_err(AttributionError::Internal)?
            .ok_or_else(|| AttributionError::NotFound(format!("unknown theory: {tid}")))?;
        if !self
            .theory_belongs_to_question(&theory, &qid)
            .map_err(AttributionError::Internal)?
        {
            return Err(AttributionError::BadRequest {
                code: "THEORY_QUESTION_MISMATCH",
                message: format!("theory '{}' does not belong to question '{}'", theory.theory_id, qid),
                details: json!({
                    "question_id": qid,
                    "theory_id": theory.theory_id,
                    "theory_owner_question_id": theory.owner_question_id,
                }),
            });
        }

        let bench_filter = req.benchmark_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let wave_filter = req.wave.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let reason = req.reason.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let candidates: Vec<RunRecord> = self
            .db
            .list_runs(bench_filter, None, None, Some(arm_raw), None, None, wave_filter)
            .map_err(AttributionError::Internal)?
            .into_iter()
            .filter(|r| {
                r.status != "invalid"
                    && r.tags
                        .get("question")
                        .and_then(Value::as_str)
                        .is_some_and(|q| q.trim().eq_ignore_ascii_case(&qid))
            })
            .collect();

        if let Some(who) = caller {
            if candidates.is_empty() {
                let owns_q = self
                    .db
                    .question_owner(&qid)
                    .map_err(AttributionError::Internal)?
                    .flatten()
                    .as_deref()
                    == Some(who);
                if !owns_q {
                    return Err(if is_runner_token {
                        AttributionError::Forbidden {
                            code: "RUNNER_TOKEN_FORBIDDEN",
                            message: format!(
                                "set_run_theory is refused for an API token on question '{qid}': minter ({who}) does not own '{qid}'."
                            ),
                            details: json!({"tool": "set_run_theory", "question_id": qid, "minter": who}),
                        }
                    } else {
                        AttributionError::Forbidden {
                            code: "NOT_OWNER",
                            message: format!("caller '{who}' does not own question '{qid}'"),
                            details: json!({"question_id": qid, "caller": who}),
                        }
                    });
                }
            } else {
                for r in &candidates {
                    if !self.can_attribute_run(r, who).map_err(AttributionError::Internal)? {
                        return Err(if is_runner_token {
                            AttributionError::Forbidden {
                                code: "RUNNER_TOKEN_FORBIDDEN",
                                message: format!(
                                    "set_run_theory is refused for an API token on run '{}' (benchmark {}): minter ({who}) does not own or submit it.",
                                    r.run_id, r.benchmark_id
                                ),
                                details: json!({"tool": "set_run_theory", "run_id": r.run_id, "benchmark_id": r.benchmark_id, "minter": who}),
                            }
                        } else {
                            AttributionError::Forbidden {
                                code: "NOT_OWNER",
                                message: format!(
                                    "caller '{who}' does not own run '{}', its benchmark '{}', or its question",
                                    r.run_id, r.benchmark_id
                                ),
                                details: json!({"run_id": r.run_id, "benchmark_id": r.benchmark_id, "caller": who}),
                            }
                        });
                    }
                }
            }
        }

        let mut updated_run_ids = Vec::new();
        let mut unchanged_run_ids = Vec::new();
        let mut skipped_run_ids = Vec::new();

        for r in candidates {
            if let Some(existing) = r.theory_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if existing.eq_ignore_ascii_case(&theory.theory_id) {
                    unchanged_run_ids.push(r.run_id);
                    continue;
                }
                if !req.force {
                    skipped_run_ids.push(json!({"run_id": r.run_id, "existing_theory_id": existing}));
                    continue;
                }
            }
            let previous = r.theory_id.clone();
            let updated = self
                .db
                .set_run_theory(&r.run_id, &theory.theory_id, reason, caller.unwrap_or(LOCAL_USER))
                .map_err(AttributionError::Internal)?;
            self.emit(
                "run.attributed",
                &updated.benchmark_id,
                json!({
                    "run_id": updated.run_id,
                    "benchmark_id": updated.benchmark_id,
                    "arm": updated.arm,
                    "theory_id": updated.theory_id,
                    "previous_theory_id": previous,
                    "attributed_by": caller,
                }),
            );
            updated_run_ids.push(updated.run_id);
        }

        Ok(json!({
            "ok": true,
            "applied": !updated_run_ids.is_empty(),
            "question_id": qid,
            "arm": arm_raw,
            "theory_id": theory.theory_id,
            "updated_count": updated_run_ids.len(),
            "attributed": updated_run_ids,
            "updated_run_ids": updated_run_ids,
            "unchanged_run_ids": unchanged_run_ids,
            "skipped_run_ids": skipped_run_ids,
        }))
    }

    pub fn query_run_outcomes(
        &self,
        run_id: &str,
        status: Option<&str>,
        split: Option<&str>,
        category: Option<&str>,
    ) -> LedgerResult<Value> {
        if self.db.get_run(run_id)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown run_id: {run_id}")));
        }
        let outcomes = self.db.query_outcomes(run_id, status, split, category)?;
        Ok(json!({
            "run_id": run_id,
            "total_matching": outcomes.len(),
            "outcomes": outcomes,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    /// Best-effort official score for a single run: returns the cached score if present, otherwise scores it through
    /// the benchmark's official scorer plugin (populating `run_scores`). Returns `None` if no official scorer plugin
    /// is available for the benchmark.
    async fn official_score_for_run(&self, b: &BenchmarkRecord, run: &RunRecord) -> Option<(f64, String)> {
        if let Ok(Some(entry)) = self.db.cached_official_score_entry(&run.run_id) {
            return Some(entry);
        }
        let scorer = self
            .db
            .list_scorers(&b.benchmark_id)
            .ok()?
            .into_iter()
            .find(|s| s.scorer_id == b.official_scorer)?;
        let outcomes = self.db.query_outcomes(&run.run_id, None, None, None).ok()?;
        let ok_runs = self
            .db
            .load_runs_with_outcomes(&b.benchmark_id, &run.benchmark_rev, &run.model, "ok")
            .ok()
            .unwrap_or_default();
        let ctrl_runs: Vec<crate::models::RunWithOutcomes> = ok_runs.into_iter().filter(|r| r.run.arm == "CONTROL").collect();
        let priors = compute_priors(&ctrl_runs);
        let target = crate::models::RunWithOutcomes { run: run.clone(), outcomes };
        let map = self
            .scorers
            .score_runs_batch(&self.db, b, &scorer, &priors, &ctrl_runs, &[target])
            .await
            .ok()?;
        let cs = map.get(&run.run_id)?;
        let details = serde_json::to_string(&cs.details).unwrap_or_else(|_| "{}".into());
        Some((cs.value, details))
    }

    /// Record a rescore in place on an existing run row: snapshots the prior score, status, benchmark revision and
    /// outcome count into `run_rescores`, replaces `outcomes[]`, updates `runs.scorer_revision`, invalidates cached
    /// scores, and recomputes the official score. Auth: benchmark owner or owner of a question linking the benchmark
    /// (else `not_owner`); auth-off local callers pass.
    pub async fn rescore_run_as(
        &self,
        run_id: &str,
        req: crate::models::RescoreRunReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let run_id = run_id.trim();
        let scorer_revision = req.scorer_revision.trim();
        let reason = req.reason.trim();
        if scorer_revision.is_empty() {
            return Err(LedgerError::BadRequest("scorer_revision is required".into()));
        }
        if reason.is_empty() {
            return Err(LedgerError::BadRequest("reason is required".into()));
        }
        if req.outcomes.is_empty() {
            return Err(LedgerError::BadRequest("outcomes must not be empty".into()));
        }

        let run = self
            .db
            .get_run(run_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))?;
        if let Some(who) = caller
            && !self.db.owns_benchmark_or_linking_question(who, &run.benchmark_id)?
        {
            let owner = self.db.benchmark_owner(&run.benchmark_id)?.flatten();
            return Ok(refused(
                "not_owner",
                format!(
                    "only the owner of {} ({}) or an owner of a question linking it may rescore runs on it",
                    run.benchmark_id,
                    owner.as_deref().unwrap_or("nobody")
                ),
                json!({"benchmark_id": run.benchmark_id, "owner": owner, "caller": who}),
            ));
        }

        let b = self.db.get_benchmark(&run.benchmark_id)?;
        let previous_score = match &b {
            Some(bench) => self.official_score_for_run(bench, &run).await,
            None => self.db.cached_official_score_entry(&run.run_id)?,
        };

        let rescore_id = format!("rescore-{}", Uuid::new_v4().simple());
        let by = caller.unwrap_or(LOCAL_USER);
        let record = self.db.rescore_run(
            &rescore_id,
            &run.run_id,
            &req.outcomes,
            scorer_revision,
            reason,
            Some(by),
            previous_score,
            req.restore_valid,
            req.align_benchmark_rev,
        )?;

        let updated_run = self
            .db
            .get_run(&run.run_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {}", run.run_id)))?;
        let new_score = match &b {
            Some(bench) => self.official_score_for_run(bench, &updated_run).await.map(|(v, _)| v),
            None => None,
        };
        let history_count = self.db.list_run_rescores(&run.run_id)?.len();

        self.emit(
            "run.rescored",
            &run.benchmark_id,
            json!({
                "run_id": run.run_id,
                "rescore_id": record.rescore_id,
                "scorer_revision": record.scorer_revision,
                "previous_score": record.previous_score,
                "new_score": new_score,
                "status": record.new_status,
                "benchmark_rev": record.new_benchmark_rev,
            }),
        );

        Ok(json!({
            "ok": true,
            "applied": true,
            "run_id": record.run_id,
            "rescore_id": record.rescore_id,
            "scorer_revision": record.scorer_revision,
            "reason": record.reason,
            "rescored_by": record.rescored_by,
            "rescored_at": record.rescored_at,
            "previous_scorer_revision": record.previous_scorer_revision,
            "previous_score": record.previous_score,
            "new_score": new_score,
            "previous_outcome_count": record.previous_outcome_count,
            "new_outcome_count": record.new_outcome_count,
            "previous_status": record.previous_status,
            "status": record.new_status,
            "previous_benchmark_rev": record.previous_benchmark_rev,
            "benchmark_rev": record.new_benchmark_rev,
            "history_count": history_count,
            "rescores": history_count,
        }))
    }

    // ---- experiment planner ----

    /// The event of a changed plan.
    fn emit_plan_updated(&self, qid: &str, mut what: Value) {
        what["question_id"] = json!(qid);
        self.emit("plan.updated", qid, what);
    }

    pub fn create_experiment_plan(
        &self,
        question_id: &str,
        req: crate::planner::CreatePlanReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        if self.db.question_owner(&qid)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown question: {qid}")));
        }
        if let Some(r) = self.question_guard(&qid, caller, "creates its experiment plan")? {
            return Ok(r);
        }
        let plan = match crate::planner::create_plan(&self.db, &qid, &req, caller)? {
            Ok(plan) => plan,
            Err(refusal) => return Ok(refusal),
        };
        self.emit_plan_updated(
            &qid,
            json!({"revision": plan.revision, "action": "created", "playbook": plan.playbook, "ready_nodes": plan.summary["ready_nodes"]}),
        );
        let ahead = format!(
            "The plan has {} steps, done one at a time. A step that needs runs is several tasks (run one, run the rest, close), and you are given one task at a time. This answer is your first task. Do it, make the calls it lists, then call read_experiment_plan for the next one.{}",
            plan.nodes.len(),
            plan_brief::runs_planned(&plan)
        );
        Ok(plan_brief::joined(json!({"ok": true, "applied": true, "ahead": ahead}), plan_brief::brief(&plan, None)))
    }

    /// The caller's own steps and the one task in hand.
    pub fn read_plan_brief(&self, question_id: &str, caller: Option<&str>) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        let plan = crate::planner::read_plan(&self.db, &qid, None)?;
        Ok(Value::Object(plan_brief::brief(&plan, caller)))
    }

    /// The whole plan: every step, run target, gate and decision, beside everything `read_plan_brief` answers.
    pub fn read_experiment_plan(&self, question_id: &str, wave: Option<&str>, caller: Option<&str>) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        let plan = crate::planner::read_plan(&self.db, &qid, None)?;
        let full = match wave {
            Some(_) => full_plan(&crate::planner::read_plan(&self.db, &qid, wave)?)?,
            None => full_plan(&plan)?,
        };
        Ok(plan_brief::joined(full, plan_brief::brief(&plan, caller)))
    }

    pub fn next_experiment_steps(&self, question_id: &str) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        crate::planner::next_steps(&self.db, &qid)
    }

    pub fn update_experiment_step(
        &self,
        question_id: &str,
        node_id: &str,
        req: crate::planner::UpdateStepReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        let node_id = node_id.trim();
        let plan = match crate::planner::update_step(&self.db, &qid, node_id, &req, caller)? {
            Ok(plan) => plan,
            Err(refusal) => return Ok(refusal),
        };
        let status = plan.nodes.iter().find(|n| n.node_id == node_id).map(|n| n.status.clone());
        self.emit_plan_updated(&qid, json!({"node_id": node_id, "status": status, "action": "step_updated"}));
        Ok(plan_brief::joined(json!({"ok": true, "applied": true, "node_id": node_id, "status": status}), plan_brief::receipt(&plan, caller)))
    }

    /// A step is closed, and a decision on it raised, by whoever works it or by the question's owner.
    fn plan_step_guard(&self, qid: &str, node_id: &str, caller: Option<&str>, what: &str) -> LedgerResult<Option<Value>> {
        if crate::planner::is_step_owner(&self.db, qid, node_id, caller)? {
            return Ok(None);
        }
        self.question_guard(qid, caller, what)
    }

    pub async fn complete_experiment_step_with_auth(
        &self,
        question_id: &str,
        node_id: &str,
        req: crate::planner::CompleteStepReq,
        caller: Option<&str>,
        via_runner: bool,
    ) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        let node_id = node_id.trim();
        if let Some(r) = self.plan_step_guard(&qid, node_id, caller, "completes steps on its experiment plan")? {
            return Ok(r);
        }
        // Benchmark updates give the owner's runner tokens a right: only the owner declares them.
        if req.evidence.as_ref().is_some_and(|e| !e.benchmark_updates.is_empty())
            && let Some(r) = self.question_guard(&qid, caller, "declares benchmark_updates on its experiment plan")?
        {
            return Ok(r);
        }
        if let Some(ref cr) = req.evidence.as_ref().and_then(|e| e.code_ref.as_ref()) {
            if cr.repo.trim().is_empty() || cr.commit.trim().is_empty() {
                return Err(LedgerError::BadRequest(
                    "evidence.code_ref requires non-empty repo and commit".into(),
                ));
            }
            if let Some(refusal) = self
                .code_refusal(
                    CodeUse::Run,
                    cr.repo.trim(),
                    Some(cr.commit.trim()),
                    cr.path.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    cr.host.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    (None, None),
                )
                .await?
            {
                return Ok(refusal);
            }
        }
        let (closed, plan) = crate::planner::complete_step_with_auth(&self.db, &qid, node_id, &req, caller, via_runner, self.enforce_validity)?;
        let Some(plan) = plan else { return Ok(closed) };
        self.emit_plan_updated(
            &qid,
            json!({"node_id": node_id, "status": closed["status"], "outcome": closed["outcome"], "action": "step_completed", "ready_nodes": closed["ready_nodes"]}),
        );
        Ok(plan_brief::joined(json!({"ok": true, "applied": true, "completed": node_id}), plan_brief::receipt(&plan, caller)))
    }

    pub fn amend_experiment_plan(
        &self,
        question_id: &str,
        req: crate::planner::AmendPlanReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        let reason = if req.reason.trim().is_empty() { "collaborator amendment" } else { req.reason.as_str() };
        let (plan, added_ids) = match crate::planner::amend_plan(&self.db, &qid, &req, caller)? {
            Ok(amended) => amended,
            Err(refusal) => return Ok(refusal),
        };
        self.emit_plan_updated(
            &qid,
            json!({"revision": plan.revision, "action": "amended", "reason": reason, "ready_nodes": plan.summary["ready_nodes"]}),
        );
        let added = plan.nodes.iter().filter(|n| added_ids.contains(&n.node_id));
        let added: Vec<Value> = added.map(|n| json!({"node_id": n.node_id, "title": n.title, "contributor": n.contributor})).collect();
        let done = json!({"ok": true, "applied": true, "revision": plan.revision, "added_nodes": added});
        Ok(plan_brief::joined(done, plan_brief::receipt(&plan, caller)))
    }

    pub fn raise_plan_decision(
        &self,
        question_id: &str,
        req: crate::planner::RaiseDecisionReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        if let Some(r) = self.plan_step_guard(&qid, &req.node_id, caller, "raises decisions on its experiment plan")? {
            return Ok(r);
        }
        let (dec, plan) = match crate::planner::raise_decision(&self.db, &qid, &req)? {
            Ok(raised) => raised,
            Err(refusal) => return Ok(refusal),
        };
        self.emit_plan_updated(&qid, json!({"node_id": dec.node_id, "decision_id": dec.decision_id, "action": "decision_raised"}));
        let done = json!({"ok": true, "applied": true, "decision_id": dec.decision_id, "status": dec.status});
        Ok(plan_brief::joined(done, plan_brief::receipt(&plan, caller)))
    }

    pub fn answer_plan_decision(
        &self,
        question_id: &str,
        decision_id: &str,
        req: crate::planner::AnswerDecisionReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        let Some(owner) = self.db.question_owner(&qid)? else {
            return Err(LedgerError::NotFound(format!("unknown question: {qid}")));
        };
        if let Some(who) = caller.filter(|who| owner.as_deref() != Some(who)) {
            crate::planner::require_plan(self.db.raw_db(), &qid)?;
            let owned_by = owner.as_deref().unwrap_or("nobody");
            return Ok(refused(
                "not_owner",
                format!("{qid} is owned by {owned_by}; only the owner answers its plan decisions"),
                json!({"owner": owner, "caller": who}),
            ));
        }
        let (dec, plan) = crate::planner::answer_decision(&self.db, &qid, decision_id.trim(), &req, caller)?;
        self.emit(
            "plan.decision_answered",
            &qid,
            json!({
                "question_id": qid,
                "decision_id": dec.decision_id,
                "node_id": dec.node_id,
                "answer_key": dec.answer_key,
                "answer_note": dec.answer_note,
                "answered_by": dec.answered_by,
            }),
        );
        let done = json!({"ok": true, "applied": true, "decision_id": dec.decision_id, "answer_key": dec.answer_key, "answered_by": dec.answered_by});
        Ok(plan_brief::joined(done, plan_brief::receipt(&plan, caller)))
    }

    pub fn get_run(&self, run_id: &str) -> LedgerResult<Value> {
        let run = self.db.get_run(run_id)?
            .ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))?;
        // The same object as the run's fields=all list row, score included, plus the history of its scores and of its theory.
        let mut out = serde_json::to_value(run)?;
        out["score"] = json!(self.db.cached_official_score(run_id)?);
        out["code_ref"] = self.run_code_ref(run_id)?;
        out["rescore_history"] = serde_json::to_value(self.db.list_run_rescores(run_id)?)?;
        let theories = self.db.list_run_theory_changes(run_id)?;
        if !theories.is_empty() {
            out["theory_history"] = json!(theories);
        }
        let cert = self.db.run_certification(run_id)?;
        out["certification"] = json!(if cert.is_some() { "certified" } else { "uncertified" });
        out["certified_by"] = json!(cert.as_ref().map(|(by, _, _)| by));
        out["certified_at"] = json!(cert.as_ref().and_then(|(_, at, _)| at.as_deref()));
        out["certification_note"] = json!(cert.as_ref().and_then(|(_, _, note)| note.as_deref()));
        out["certified"] = json!(cert.is_some());
        let provenance = self.db.run_provenance(run_id)?.unwrap_or_default();
        out["reproduced_by"] = json!(provenance.reproduced_by);
        // What was certified is the code the run cites: recording the run again takes the certification away.
        out["certified_commit"] = json!(provenance.code_commit.filter(|_| cert.is_some()));
        if let Some(p) = self.db.run_progress(run_id)? {
            for (key, value) in serde_json::to_value(p)?.as_object().into_iter().flatten() {
                out[key] = value.clone();
            }
        }
        Ok(out)
    }

    /// The code a run ran, {repo, commit, path, url}: the repo as recorded, the commit, the folder or file in the repo
    /// (null: the root), and the web page of that commit (at that path) on its host (null when the host is not one the
    /// ledger knows). Null when the run recorded no code.
    fn run_code_ref(&self, run_id: &str) -> LedgerResult<Value> {
        Ok(self.db.run_provenance(run_id)?.map_or(Value::Null, |p| self.provenance_code_json(&p)))
    }

    fn provenance_code_json(&self, p: &crate::models::RunProvenance) -> Value {
        let code = p.code_repo.clone().zip(p.code_commit.clone())
            .map(|(repo, commit)| CodeRef { repo, commit, path: p.code_path.clone(), host: None });
        code.filter(|c| c.repo_commit().is_some()).map_or(Value::Null, |c| self.code_json(&c))
    }

    /// A recorded code reference as every read returns it: {repo, commit, path, url}. `commit` is null for a benchmark
    /// that named only its repo, `path` null for the repo root; `url` is the commit's page at that path on its host
    /// (`github::code_url`), null for a host the ledger does not know.
    pub fn code_json(&self, c: &CodeRef) -> Value {
        let commit = Some(c.commit.trim()).filter(|s| !s.is_empty());
        let path = crate::github::clean_code_path(c.path.as_deref());
        json!({
            "repo": c.repo,
            "commit": commit,
            "path": path,
            "url": code_url(&c.repo, commit, path.as_deref(), &self.code_hosts),
        })
    }

    /// A benchmark's code as `code_json`, null when it has none on record.
    pub(crate) fn benchmark_code_json(&self, benchmark_id: &str) -> LedgerResult<Value> {
        Ok(self.db.benchmark_code_ref(benchmark_id)?.map_or(Value::Null, |c| self.code_json(&c)))
    }

    fn reanalysis_json(&self, rec: &ReanalysisRecord) -> Value {
        let code = CodeRef {
            repo: rec.code_repo.clone(),
            commit: rec.code_commit.clone(),
            path: (!rec.code_path.trim().is_empty()).then(|| rec.code_path.clone()),
            host: None,
        };
        json!({
            "reanalysis_id": rec.reanalysis_id,
            "question_id": rec.question_id,
            "theory_id": rec.theory_id,
            "title": rec.title,
            "method": rec.method,
            "findings": rec.findings,
            "source_run_ids": rec.source_run_ids,
            "code_ref": self.code_json(&code),
            "cost_usd": rec.cost_usd,
            "submitted_by": rec.submitted_by,
            "recorded_by": rec.submitted_by,
            "created_at": rec.created_at,
        })
    }

    /// Record a retrospective re-analysis of existing runs on a question (`POST /api/v1/questions/{question_id}/reanalyses`
    /// and MCP `record_reanalysis`). Verifies `code_ref` through the exact same `CodeHosts` verifier as `submit_run`.
    /// Stored strictly separately in `question_reanalyses` and never feeds controlled-wave verdicts or pooled lift.
    pub async fn record_reanalysis_as(
        &self,
        question_id: &str,
        req: RecordReanalysisReq,
        caller: Option<&str>,
    ) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        if self.db.get_question(&qid)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown question: {question_id}")));
        }

        let theory_id = match req.theory_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(tid) => {
                let norm = crate::db::normalize_id_case(tid, "TH-");
                if self.db.get_theory(&norm)?.is_none() {
                    return Err(LedgerError::NotFound(format!("unknown theory: {tid}")));
                }
                Some(norm)
            }
            None => None,
        };

        let title = req.title.trim().to_string();
        if title.is_empty() {
            return Err(LedgerError::BadRequest("title is required".into()));
        }
        let method = req.method.trim().to_string();
        if method.is_empty() {
            return Err(LedgerError::BadRequest("method is required".into()));
        }
        let findings = req.findings.trim().to_string();
        if findings.is_empty() {
            return Err(LedgerError::BadRequest("findings is required".into()));
        }

        let mut source_run_ids: Vec<String> = Vec::new();
        let mut seen_runs: std::collections::HashSet<String> = std::collections::HashSet::new();
        for raw in req.source_run_ids {
            let rid = raw.trim().to_string();
            if !rid.is_empty() && seen_runs.insert(rid.clone()) {
                source_run_ids.push(rid);
            }
        }
        if source_run_ids.is_empty() {
            return Err(LedgerError::BadRequest("source_run_ids is required".into()));
        }
        for rid in &source_run_ids {
            if self.db.get_run(rid)?.is_none() {
                return Err(LedgerError::NotFound(format!("unknown source_run_id: {rid}")));
            }
        }

        if let Some(cost) = req.cost_usd {
            if !cost.is_finite() || cost < 0.0 {
                return Err(LedgerError::BadRequest("cost_usd must be a finite number >= 0".into()));
            }
        }

        let code = req
            .code_ref
            .as_ref()
            .map(|c| self.normalize_code_ref(c.qualified()))
            .filter(|c| c.repo_commit().is_some());
        let Some(c) = code else {
            return Ok(self.code_required(
                CodeUse::Run,
                "code_ref {repo, commit}",
                "it is the analysis code that produced the re-analysis",
                None,
                theory_id.as_deref(),
            ));
        };
        if caller.is_some() {
            let host_hint = req.code_ref.as_ref().and_then(|raw| raw.host.as_deref());
            if let Some(refusal) = self
                .code_refusal(
                    CodeUse::Run,
                    &c.repo,
                    Some(&c.commit),
                    c.path.as_deref(),
                    host_hint,
                    (None, theory_id.as_deref()),
                )
                .await?
            {
                return Ok(refusal);
            }
        }

        let mut rec = ReanalysisRecord {
            reanalysis_id: String::new(),
            question_id: qid,
            theory_id,
            title,
            method,
            findings,
            source_run_ids,
            code_repo: c.repo,
            code_commit: c.commit,
            code_path: c.path.unwrap_or_default(),
            cost_usd: req.cost_usd,
            submitted_by: caller.unwrap_or("local").to_string(),
            created_at: now_iso8601(),
        };
        self.db.insert_reanalysis(&mut rec)?;
        let mut out = self.reanalysis_json(&rec);
        out["ok"] = json!(true);
        out["applied"] = json!(true);
        Ok(out)
    }

    /// List retrospective re-analyses for a question (`GET /api/v1/questions/{question_id}/reanalyses`
    /// and MCP `list_reanalyses`), ordered newest-first.
    pub fn list_reanalyses(&self, question_id: &str) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        if self.db.get_question(&qid)?.is_none() {
            return Err(LedgerError::NotFound(format!("unknown question: {question_id}")));
        }
        let rows = self.db.list_reanalyses(&qid)?;
        let reanalyses: Vec<Value> = rows.iter().map(|r| self.reanalysis_json(r)).collect();
        Ok(json!({
            "question_id": qid,
            "count": reanalyses.len(),
            "reanalyses": reanalyses,
        }))
    }

    /// GET /api/v1/runs and the MCP tool `list_runs`: one page of the matching runs in the requested fields,
    /// `{runs, total, limit, offset, next, fields}`. `next` is the offset of the next page, null on the last one.
    pub fn list_runs(&self, q: &ListRunsReq) -> LedgerResult<Value> {
        Ok(serde_json::to_value(self.runs_page(q)?)?)
    }

    pub fn runs_page(&self, q: &ListRunsReq) -> LedgerResult<PagedList<RunList>> {
        let fields = run_fields(q.fields.as_deref())?;
        let order = PageOrder::parse(q.order.as_deref())
            .map_err(|e| LedgerError::BadRequest(format!("list_runs: {e}")))?;
        let window = PageWindow::new(q.limit, q.offset);
        let (rows, total) = self.db.list_runs_page(q, window.limit, window.offset, order == PageOrder::Desc)?;
        let want_history = fields.contains(&"rescore_history");
        let want_cert = fields.iter().any(|f| {
            matches!(*f, "certification" | "certified_by" | "certified_at" | "certification_note")
        });
        let ids: Vec<&str> = rows.iter().map(|(run, _)| run.run_id.as_str()).collect();
        let counts = if fields.contains(&"outcome_count") { self.db.outcome_counts(&ids)? } else { Default::default() };
        let provenance = if want_cert || fields.contains(&"code_ref") { self.db.run_provenances(&ids)? } else { Default::default() };
        let mut history: HashMap<String, Vec<crate::models::RunRescoreRecord>> = HashMap::new();
        if want_history {
            for rec in self.db.run_rescores(&ids)? {
                history.entry(rec.run_id.clone()).or_default().push(rec);
            }
        }
        let runs = rows.into_iter().map(|(run, score)| {
            let run_id = run.run_id.clone();
            let mut row = serde_json::to_value(run)?;
            row["outcome_count"] = json!(counts.get(&run_id).copied().unwrap_or(0));
            row["score"] = json!(score);
            let prov = provenance.get(&run_id);
            row["code_ref"] = prov.map_or(Value::Null, |p| self.provenance_code_json(p));
            if want_history {
                row["rescore_history"] = serde_json::to_value(history.remove(&run_id).unwrap_or_default())?;
            }
            if want_cert {
                let cert = prov.filter(|p| p.certified_by.is_some());
                row["certification"] = json!(if cert.is_some() { "certified" } else { "uncertified" });
                row["certified_by"] = json!(cert.and_then(|p| p.certified_by.as_deref()));
                row["certified_at"] = json!(cert.and_then(|p| p.certified_at.as_deref()));
                row["certification_note"] = json!(cert.and_then(|p| p.certification_note.as_deref()));
            }
            Ok(row)
        }).collect::<LedgerResult<Vec<_>>>()?;
        Ok(window.finish::<RunList>(runs, total, fields))
    }
}

pub use emcp::paging::{DEFAULT_LIMIT as RUNS_PAGE_DEFAULT, MAX_LIMIT as RUNS_PAGE_MAX};

/// The fields a run list returns by default: enough to pick a run, small enough to page through.
pub const RUN_FIELDS_COMPACT: &[&str] = &[
    "run_id", "benchmark_id", "benchmark_rev", "theory_id", "model", "arm", "status", "score", "outcome_count", "wave",
    "created_at", "completed_at", "submitted_by_name",
];

/// Every field a run list can return (`fields=all`): the run record plus `score`, the official scorer's last cached
/// value. A unit test keeps it in step with `RunRecord`.
pub const RUN_FIELDS_ALL: &[&str] = &[
    "run_id", "benchmark_id", "benchmark_rev", "arm", "theory_id", "model", "wave", "status", "failure_reason",
    "failure_category", "cause", "analysis_ref", "timed_out", "tokens", "agent_time_s", "paired_control_run_id",
    "evidence_path", "tags", "created_at", "completed_at", "submitted_by", "submitted_by_name", "scorer_revision",
    "score", "outcome_count", "code_ref", "rescore_history", "certification", "certified_by", "certified_at", "certification_note",
];

pub struct RunList;

impl ListSpec for RunList {
    const ROWS: &'static str = "runs";
    const COMPACT: &'static [&'static str] = RUN_FIELDS_COMPACT;
    const ALL: &'static [&'static str] = RUN_FIELDS_ALL;
    const ALWAYS: &'static [&'static str] = &["run_id"];
}

pub fn run_fields(spec: Option<&str>) -> LedgerResult<Vec<&'static str>> {
    RunList::select(spec).map_err(|e| LedgerError::BadRequest(format!("list_runs: {e}")))
}

fn invalidation_cause<'a>(cause: Option<&'a str>, analysis: Option<&str>) -> LedgerResult<&'a str> {
    match cause {
        Some("instrument_defect") if analysis.is_none_or(|s| s.trim().is_empty()) => {
            Err(LedgerError::BadRequest("instrument_defect requires analysis_ref".into()))
        }
        Some(c @ ("instrument_defect" | "infra_failure" | "leak" | "protocol_violation")) => Ok(c),
        _ => Err(LedgerError::BadRequest(
            "invalidation cause must be instrument_defect, infra_failure, leak or protocol_violation".into(),
        )),
    }
}

fn checked_run<'a>(raw: &str, cause: Option<&'a str>, analysis: Option<&str>) -> LedgerResult<(String, Option<&'a str>)> {
    let status = canonical_run_status(raw);
    if !RUN_STATUSES.contains(&status.as_str()) {
        return Err(LedgerError::BadRequest(format!(
            "run status '{status}' is not one of {} (failed counts as invalid)", RUN_STATUSES.join(", ")
        )));
    }
    if status == "invalid" {
        let default = raw.trim().eq_ignore_ascii_case("failed").then_some("infra_failure");
        return Ok((status, Some(invalidation_cause(cause.or(default), analysis)?)));
    }
    if cause.is_some() {
        return Err(LedgerError::BadRequest("invalidation cause requires invalid or failed status".into()));
    }
    Ok((if status == "timeout" { "ok".into() } else { status }, None))
}

/// Stat-free CI placeholder for a VOIDED advice cell (no ok treatment runs).
/// Why `top_theories` leaves a ranked theory out of `top` (None: it qualifies). Reasons name the numbers behind them.
fn top_exclusion(r: &RankedTheoryRow, only_sig: bool) -> Option<String> {
    let ci = &r.ci;
    let delta = ci.delta_signed.map_or("none".to_string(), |d| format!("{d:+.4}"));
    let interval = ci.ci90.map_or("none".to_string(), |[lo, hi]| format!("[{lo:.4}, {hi:.4}]"));
    let qualifies = if only_sig { ci.verdict == "SIGNIFICANT_GAIN" } else { ci.delta_signed.unwrap_or(0.0) > 0.0 };
    if qualifies {
        return None;
    }
    Some(match ci.verdict.as_str() {
        "NEEDS_RUNS" => format!("needs runs: n_control {}, n_treatment {}", ci.n_control, ci.n_treatment),
        "SIGNIFICANT_HARM" => format!("significant harm: delta {delta}, CI90 {interval}"),
        "NOISE" if only_sig => format!("not significant: CI90 {interval} includes 0 (n_control {}, n_treatment {})", ci.n_control, ci.n_treatment),
        v => format!("no gain: delta {delta} ({v})"),
    })
}

fn voided_ci(n_control: usize) -> crate::models::Ci90Result {
    crate::models::Ci90Result {
        n_control,
        n_treatment: 0,
        control_mean: None,
        treatment_mean: None,
        delta_signed: None,
        ci90: None,
        df: None,
        method: None,
        verdict: "VOIDED".into(),
        has_confidence: false,
        token_ratio: None,
        mean_agent_time_s: None,
    }
}

/// The already_owned refusal for an existing question or benchmark id (`key` names the id field).
fn already_owned(key: &str, id: &str, owner: Option<String>) -> Value {
    refused(
        "already_owned",
        format!("{id} already exists and is owned by {}", owner.as_deref().unwrap_or("nobody")),
        json!({ key: id, "owner": owner }),
    )
}

/// The already_exists refusal for a submitted run whose id is taken (never overwritten).
fn run_exists(run_id: &str) -> Value {
    refused("already_exists", format!("run {run_id} exists"), json!({ "run_id": run_id }))
}

/// Every step, run target, gate and decision of a plan, and how to add steps to it.
fn full_plan(plan: &crate::planner::PlanView) -> LedgerResult<Value> {
    let mut out = serde_json::to_value(plan)?;
    out["to_test_a_theory"] = json!(plan_brief::to_test_a_theory(&plan.question_id));
    Ok(out)
}

/// The unknown_benchmark refusal naming every benchmark id that does not exist.
pub(crate) fn unknown_benchmarks(unknown: Vec<String>) -> Value {
    refused("unknown_benchmark", format!("no benchmark {}", unknown.join(", ")), json!({ "unknown": unknown }))
}

fn check_control_type(control_type: &str) -> LedgerResult<()> {
    if matches!(control_type, "stochastic" | "deterministic") {
        Ok(())
    } else {
        Err(LedgerError::BadRequest("control_type must be stochastic or deterministic".into()))
    }
}
