use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::builds::BenchmarkItem;

#[derive(Debug, Clone)]
pub enum LedgerError {
    NotFound(String),
    BadRequest(String),
    Unprocessable(String),
    Conflict(String),
    Internal(String),
}

impl LedgerError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            LedgerError::NotFound(_) => StatusCode::NOT_FOUND,
            LedgerError::BadRequest(_) => StatusCode::BAD_REQUEST,
            LedgerError::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            LedgerError::Conflict(_) => StatusCode::CONFLICT,
            LedgerError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            LedgerError::NotFound(m)
            | LedgerError::BadRequest(m)
            | LedgerError::Unprocessable(m)
            | LedgerError::Conflict(m)
            | LedgerError::Internal(m) => m,
        }
    }
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for LedgerError {}

impl From<emcp::db::DbError> for LedgerError {
    fn from(e: emcp::db::DbError) -> Self {
        match e {
            // A write lost a race for a unique key the transaction could not resolve (the id or row now exists).
            emcp::db::DbError::UniqueViolation => LedgerError::Conflict(format!("database: {e}")),
            _ => LedgerError::Internal(format!("database error: {e}")),
        }
    }
}

impl From<serde_json::Error> for LedgerError {
    fn from(e: serde_json::Error) -> Self {
        LedgerError::BadRequest(format!("json error: {e}"))
    }
}

impl IntoResponse for LedgerError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let body = json!({ "error": self.message() });
        (status, Json(body)).into_response()
    }
}

pub type LedgerResult<T> = Result<T, LedgerError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SseEvent {
    pub event_type: String,
    pub benchmark_id: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkRecord {
    pub benchmark_id: String,
    #[serde(rename = "type")]
    pub bench_type: String,
    pub current_version: String,
    pub status: String,
    pub status_reason: String,
    #[serde(default)]
    pub description: String,
    /// Official scorer plugin id; must fit `measurement_class`; list_scorers says which scorers each class allows.
    pub official_scorer: String,
    pub prior_flawed_version: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub measurement_class: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkVersionRecord {
    pub benchmark_id: String,
    pub version: String,
    pub status: String,
    pub parent_version: Option<String>,
    pub reason: String,
    pub created_at: String,
}

/// One correction of a benchmark's description: the text it replaced, and who changed it, when and why.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescriptionChange {
    pub previous_description: String,
    pub reason: String,
    pub changed_by: String,
    pub changed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScorerRecord {
    pub benchmark_id: String,
    pub scorer_id: String,
    pub direction: String,
    pub unit: String,
    pub description: String,
    pub plugin_path: Option<String>,
    /// The scorer's own statement of its meaningful zero (from `--describe`): `fixed` (floor and ceiling declared), `data_dependent`
    /// (each run's score carries its floor and ceiling) or `none` (no meaningful zero, no progress bar).
    #[serde(default = "default_floor_kind")]
    pub floor_kind: String,
    #[serde(default)]
    pub floor: Option<f64>,
    #[serde(default)]
    pub ceiling: Option<f64>,
}

pub fn default_floor_kind() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TheoryRecord {
    pub owner_question_id: Option<String>,
    #[serde(default)]
    pub tool_mediated: bool,
    pub theory_id: String,
    pub name: String,
    pub hypothesis: String,
    pub status: String,
    #[serde(default)]
    pub reference_url: String,
    #[serde(default)]
    pub reference_citation: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TheoryLogRecord {
    pub log_id: String,
    pub theory_id: String,
    pub kind: String,
    pub author: String,
    pub run_ids: Vec<String>,
    pub body: String,
    pub created_at: String,
}

// The read of GET /api/v1/runs and the MCP tool `list_runs`: filters, one page, the fields to return.
// A page is `{runs, total, limit, offset, next, fields}`: `total` counts every match, `next` is the offset of the
// next page (null on the last). Default 50 runs per page (at most 500) in the compact field set.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct ListRunsReq {
    pub benchmark_id: Option<String>,
    /// Benchmark version (v1, v2, ...).
    pub benchmark_rev: Option<String>,
    pub model: Option<String>,
    /// CONTROL or a theory id.
    pub arm: Option<String>,
    pub theory_id: Option<String>,
    /// Filter strictly by `tags.question` (case-insensitive, e.g. `Q6` or `q6`). Does not infer from shared benchmarks.
    pub question: Option<String>,
    /// Alias for `question`.
    pub question_id: Option<String>,
    /// running, ok, invalid or timeout.
    pub status: Option<String>,
    pub wave: Option<String>,
    #[schemars(transform = emcp::paging::limit_schema)]
    pub limit: Option<u64>,
    #[schemars(transform = emcp::paging::offset_schema)]
    pub offset: Option<u64>,
    #[schemars(transform = emcp::paging::fields_schema::<crate::service::RunList>)]
    pub fields: Option<String>,
    #[schemars(transform = emcp::paging::order_schema)]
    pub order: Option<String>,
    /// Captures any unrecognized query/tool parameters so the handler rejects them with HTTP 400 `INVALID_QUERY_PARAM`.
    #[serde(flatten, default)]
    #[schemars(skip)]
    pub unknown_params: std::collections::BTreeMap<String, Value>,
}

impl ListRunsReq {
    /// Resolves and normalizes `question` / `question_id` (trimmed, uppercased).
    /// Returns an error if both are provided with conflicting normalized values.
    pub fn resolved_question(&self) -> Result<Option<String>, String> {
        let norm = |opt: &Option<String>| {
            opt.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_uppercase)
        };
        match (norm(&self.question), norm(&self.question_id)) {
            (Some(a), Some(b)) if a != b => Err(format!(
                "list_runs: conflicting question ({a}) and question_id ({b}) filters"
            )),
            (Some(a), _) | (None, Some(a)) => Ok(Some(a)),
            (None, None) => Ok(None),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub benchmark_id: String,
    pub benchmark_rev: String,
    pub arm: String,
    pub theory_id: Option<String>,
    pub model: String,
    pub wave: Option<String>,
    pub status: String,
    pub failure_reason: Option<String>,
    pub failure_category: Option<String>,
    pub cause: Option<String>,
    /// Reference to the analysis supporting an instrument defect.
    pub analysis_ref: Option<String>,
    #[serde(default)]
    pub timed_out: bool,
    pub tokens: i64,
    pub agent_time_s: f64,
    pub paired_control_run_id: Option<String>,
    #[serde(default)]
    pub evidence_path: Option<String>,
    pub tags: Value,
    pub created_at: String,
    pub completed_at: Option<String>,
    /// Who submitted the run: a user id (a runner token's runs are its minter's). Null on a run with no submitter.
    #[serde(default)]
    pub submitted_by: Option<String>,
    /// The submitter's display name (recorded from their token claims when they last wrote), else the user id.
    #[serde(default)]
    pub submitted_by_name: Option<String>,
    /// Scorer or answer-key revision of the run's current outcomes (null before the first in-place rescore).
    #[serde(default)]
    pub scorer_revision: Option<String>,
}

/// One append-only history entry recorded before a run's outcomes are replaced by `rescore_run`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRescoreRecord {
    pub rescore_id: String,
    pub run_id: String,
    pub seq: i64,
    pub scorer_revision: String,
    pub reason: String,
    pub rescored_by: Option<String>,
    pub rescored_at: String,
    pub previous_scorer_revision: Option<String>,
    pub previous_score: Option<f64>,
    pub previous_score_details: Option<Value>,
    pub previous_outcome_count: usize,
    pub previous_status: String,
    pub previous_benchmark_rev: String,
    pub previous_failure_reason: Option<String>,
    pub previous_cause: Option<String>,
    pub new_outcome_count: usize,
    pub new_status: String,
    pub new_benchmark_rev: String,
}

/// One change of a run's theory: the theory before and after it, and who made it, when and (when given) why.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTheoryChange {
    pub previous_theory_id: Option<String>,
    pub theory_id: String,
    pub reason: Option<String>,
    pub changed_by: String,
    pub changed_at: String,
}

/// A user as the viewer shows one: the id and a readable name (the recorded display name, else the id).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Person {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OutcomeRecord {
    pub item_id: String,
    #[serde(default = "default_split")]
    pub split: String,
    #[serde(default)]
    pub category: String,
    pub status: String,
    #[serde(default)]
    pub numeric_value: Option<f64>,
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub duration_ms: Option<f64>,
    #[serde(default)]
    pub error: Option<String>,
    /// What the agent produced, whole: the text the judge graded, on a judge-scored benchmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

fn default_split() -> String {
    "eval".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunWithOutcomes {
    #[serde(flatten)]
    pub run: RunRecord,
    pub outcomes: Vec<OutcomeRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedScore {
    pub run_id: String,
    pub scorer_id: String,
    pub plugin_sha256: String,
    pub value: f64,
    pub details: Value,
    pub computed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemPrior {
    pub item_id: String,
    pub n_controls: usize,
    pub k_passed: usize,
    pub p_hat: f64,
    pub pass_bits: f64,
    pub fail_bits: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ci90Result {
    pub n_control: usize,
    pub n_treatment: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_mean: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub treatment_mean: Option<f64>,
    pub delta_signed: Option<f64>,
    pub ci90: Option<[f64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub df: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub verdict: String,
    pub has_confidence: bool,
    pub token_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_agent_time_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedTheoryRow {
    pub rank: usize,
    pub theory_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub treatment_median: Option<f64>,
    #[serde(default)]
    pub treatment_values: Vec<f64>,
    #[serde(default)]
    pub n_failed: usize,
    /// How many of the theory's ranked runs the benchmark's owner certified.
    #[serde(default)]
    pub certified_runs: usize,
    /// Who reproduced the theory: the submitters of its ranked runs that are reruns of someone else's theory.
    #[serde(default)]
    pub reproduced_by: Vec<String>,
    /// Who submitted the theory's ranked runs, each with a readable name (sorted by id).
    #[serde(default)]
    pub submitters: Vec<Person>,
    /// Immutable owner of the theory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theory_owner: Option<String>,
    /// All distinct contributor handles (theory owner, submitters, reproducers).
    #[serde(default)]
    pub contributors: Vec<String>,
    /// True when the theory achieved SIGNIFICANT_GAIN while still uncertified (`certified_runs == 0`).
    #[serde(default)]
    pub notable_result: bool,
    /// Badge label when `notable_result` is true (`"Notable Result"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(flatten)]
    pub ci: Ci90Result,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunScorePoint {
    pub run_id: String,
    pub arm: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theory_id: Option<String>,
    pub score: Option<f64>,
    pub tokens: i64,
    pub agent_time_s: f64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_by_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkRanking {
    pub benchmark_id: String,
    pub benchmark_rev: String,
    pub status: String,
    pub scorer_id: String,
    pub is_official_scorer: bool,
    pub direction: String,
    pub control_n: usize,
    pub control_mean: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_median: Option<f64>,
    #[serde(default)]
    pub control_values: Vec<f64>,
    /// Run ids of the baseline controls the benchmark's owner has not certified (empty under certified_only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertified_controls: Vec<String>,
    #[serde(default)]
    pub points: Vec<RunScorePoint>,
    pub rankings: Vec<RankedTheoryRow>,
}

// --- Request DTOs ---

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct CreateBenchmarkReq {
    pub benchmark_id: String,
    /// What kind of work the benchmark tests; the app groups benchmarks by it. Values in use: "spec_fidelity" (the default:
    /// pass/fail tests of whether the work does what a written spec says), "continuous_opt" (a number to push up or down,
    /// such as a speed-up or bits per base), "oracle_conformance" (checks against a reference implementation, scored as the
    /// share that pass), "literature_discovery" (finding the papers on a topic, scored on recall, lineage and precision) and
    /// "eval". Any other text is accepted. (alias: bench_type)
    #[serde(rename = "type", alias = "bench_type", default = "default_bench_type")]
    pub bench_type: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_active")]
    pub status: String,
    /// (alias: status_reason)
    #[serde(default, alias = "status_reason")]
    pub reason: String,
    #[serde(default)]
    pub description: String,
    /// Official scorer plugin id; must fit `measurement_class`; list_scorers says which scorers each class allows.
    pub official_scorer: String,
    #[serde(default)]
    pub official_scorer_direction: String,
    #[serde(default)]
    pub official_scorer_unit: String,
    #[serde(default)]
    pub official_scorer_description: String,
    /// Pre-registered minimum practically significant effect, in official-scorer units (null = unset).
    #[serde(default)]
    pub delta_min: Option<f64>,
    /// "absolute" (scorer units, default) or "relative" (a fraction of each cell's CONTROL median).
    #[serde(default)]
    pub delta_min_mode: Option<String>,
    #[serde(default)]
    pub delta_min_note: Option<String>,
    /// binary_battery | continuous | judge_rubric. Decides which scorers may be official; list_scorers says which.
    #[serde(default)]
    pub measurement_class: Option<String>,
    /// stochastic (default) | deterministic: the benchmark's control type (as set_control_type).
    #[serde(default)]
    pub control_type: Option<String>,
    /// Every item of this version. Can be sent later with update_benchmark.
    #[serde(default)]
    pub items: Option<Vec<BenchmarkItem>>,
    /// The benchmark's code {repo, commit, path?, host?}, like a run's: any repo (one monorepo with a path per benchmark,
    /// or a repo of its own), the commit, and the folder or file in it when that is not the root. A signed-in caller
    /// gives this or github_repo; it is checked to exist on its host (code_not_found), the path at that commit.
    #[serde(default)]
    pub code_ref: Option<CodeRef>,
    /// The repo alone (the older form of code_ref, no commit or path): "owner/name" on GitHub, or a repo on a configured
    /// GitLab by URL ("git@forge:group/name"). Checked to exist (code_not_found). Ignored when code_ref is given.
    #[serde(default)]
    pub github_repo: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetControlTypeReq {
    /// stochastic (an LLM baseline across seeds) | deterministic (a fixed reference program with one value c0)
    pub control_type: String,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetInferenceEngineReq {
    /// welch_t | hodges_lehmann | cluster_bootstrap | hodges_lehmann_1sample | cluster_bootstrap_1sample
    pub inference_engine: String,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetMeasurementClassReq {
    /// binary_battery | continuous | judge_rubric
    pub measurement_class: String,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetDeltaMinReq {
    /// null clears it.
    #[serde(default)]
    pub delta_min: Option<f64>,
    /// "absolute" (default) or "relative": delta_min is then a fraction (0.10 = 10%) of each cell's
    /// CONTROL median, for multiplicative scorers whose control level differs across models.
    #[serde(default)]
    pub mode: Option<String>,
    /// Rationale / provenance, e.g. "set 2026-12-08 after the fact; binding for future waves".
    #[serde(default)]
    pub note: Option<String>,
}

fn default_bench_type() -> String {
    "spec_fidelity".to_string()
}
fn default_version() -> String {
    "v1".to_string()
}
fn default_active() -> String {
    "active".to_string()
}
fn default_direction() -> String {
    "higher".to_string()
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetBenchmarkStatusReq {
    pub status: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct CreateBenchmarkVersionReq {
    pub version: String,
    #[serde(default)]
    pub reason: String,
    /// Every item of the new version. Leave out to keep the items of the version before.
    #[serde(default)]
    pub items: Option<Vec<BenchmarkItem>>,
    /// The ids of the challenges to this benchmark that the new version fixes.
    #[serde(default)]
    pub fixes_challenges: Option<Vec<String>>,
}

/// A hand-made batch for a scorer's "try it" widget: lightweight runs ({run_id, outcomes: [...]}) and the control runs that
/// set the baseline. Nothing is stored.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct TryScorerReq {
    /// Optional benchmark context a scorer may read: type, official_scorer, measurement_class.
    #[serde(default)]
    pub benchmark: Option<serde_json::Value>,
    #[serde(default)]
    pub control_runs: Vec<serde_json::Value>,
    pub runs: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct RegisterScorerReq {
    pub scorer_id: String,
    #[serde(default = "default_direction")]
    pub direction: String,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub plugin_path: Option<String>,
    /// The plugin's code {repo, commit, path?, host?}: any repo, the commit, and the plugin's file or folder in it when
    /// that is not the root. Required (with unit) for a signed-in caller; the repo, commit and path are checked to exist
    /// on their host, GitHub or a configured GitLab (code_not_found).
    #[serde(default)]
    pub code_ref: Option<CodeRef>,
}

/// Where code lives: a repo and commit on a code host, plus an optional path (a folder or file inside the repo; the repo
/// root when absent). Any repo is accepted, one monorepo for everything or a repo per theory alike; no naming convention
/// is enforced. The host is github.com unless `host` or the repo itself names another (docs/code-hosts.md,
/// docs/submitting-runs.md).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct CodeRef {
    /// "owner/name" on GitHub; on another host its path ("jdoe/research", with `host`) or its clone URL
    /// ("git@forge:jdoe/research", "http://forge:8929/jdoe/research").
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub commit: String,
    /// A folder or file inside the repo ("theories/TH-201", "scorers/jeffreys.py"); absent is the repo root. Checked to
    /// exist at `commit` when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Leave out for GitHub. Only for a bare `repo` path on another code host this server is configured for; folded into
    /// `repo` on record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl CodeRef {
    /// The code ref with `host` folded into `repo`: a bare path on a host other than GitHub becomes "host/path", so
    /// the one recorded repo string names its host. A repo that is already a URL or names a host keeps its form. The path
    /// is cleaned (`github::clean_code_path`): no leading "./" or slashes, and None for the root.
    pub fn qualified(&self) -> CodeRef {
        let host = self.host.as_deref().map(str::trim).filter(|h| !h.is_empty());
        let repo = self.repo.trim();
        let repo = match host {
            Some(h) if !matches!(h.to_ascii_lowercase().as_str(), "github.com" | "www.github.com" | "github")
                && !repo.is_empty()
                && !repo.contains("://")
                && !repo.split_once(':').is_some_and(|(u, _)| u.contains('@'))
                && !repo.trim_start_matches('/').to_ascii_lowercase().starts_with(&format!("{}/", h.to_ascii_lowercase())) =>
            {
                format!("{}/{}", h.trim_end_matches('/'), repo.trim_start_matches('/'))
            }
            _ => repo.to_string(),
        };
        CodeRef { repo, commit: self.commit.trim().to_string(), path: crate::github::clean_code_path(self.path.as_deref()), host: None }
    }

    /// The trimmed (repo, commit), when both are given.
    pub fn repo_commit(&self) -> Option<(&str, &str)> {
        let (r, c) = (self.repo.trim(), self.commit.trim());
        (!r.is_empty() && !c.is_empty()).then_some((r, c))
    }
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SubmitTheoryReq {
    /// Omit (or "auto") to allocate one; an existing id is refused with already_exists.
    #[serde(default)]
    pub theory_id: String,
    pub name: String,
    /// The question the theory is submitted against: its first link (unknown_question if there is none).
    pub question_id: String,
    #[serde(default)]
    pub hypothesis: String,
    #[serde(default)]
    pub reference_url: String,
    #[serde(default)]
    pub reference_citation: String,
    /// Only "testing" (or omitted) is allowed on submit_theory; any other status is refused.
    #[serde(default)]
    pub status: Option<String>,
    /// Overwriting an existing theory is never allowed on submit_theory; overwrite=true is refused.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SubmitRunReq {
    /// Omit (or "auto") to allocate one; an existing id is refused with already_exists.
    #[serde(default)]
    pub run_id: String,
    pub benchmark_id: String,
    /// The theory the run tests; omit it for a control run (control: true).
    #[serde(default)]
    pub theory_id: Option<String>,
    /// A control run (arm CONTROL, no theory).
    #[serde(default)]
    pub control: bool,
    #[serde(default = "default_model")]
    pub model: String,
    /// The exact code the run ran {repo, commit, path?, host?}: any repo, plus the folder or file in it when the code is
    /// not the whole repo (a monorepo's "theories/TH-201"). Required for a signed-in caller; checked to exist on its host
    /// (GitHub, or a configured GitLab such as a self-hosted one: host "forge" or repo "git@forge:group/name"), the path at
    /// that commit.
    #[serde(default)]
    pub code_ref: Option<CodeRef>,
    #[serde(default)]
    pub tokens: i64,
    #[serde(default)]
    pub agent_time_s: f64,
    /// Run tags; tags.question defaults to the theory's question.
    #[serde(default = "default_tags")]
    #[schemars(with = "serde_json::Map<String, Value>")]
    pub tags: Value,
    /// Shorthand for `tags.question`: when set and `tags.question` is absent, copied into `tags.question`.
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub outcomes: Vec<OutcomeRecord>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct CertifyRunReq {
    /// How the benchmark owner satisfied themselves (reran the commit, read the code, trusts the submitter).
    #[serde(default)]
    pub note: Option<String>,
}

/// Who submitted a run, with what code, whether it reproduces someone else's theory, and its certification.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RunProvenance {
    pub submitted_by: Option<String>,
    pub code_repo: Option<String>,
    pub code_commit: Option<String>,
    /// The folder or file in the repo the run's code is (None: the repo root).
    pub code_path: Option<String>,
    pub reproduced_by: Option<String>,
    pub certified_by: Option<String>,
    pub certified_at: Option<String>,
    pub certification_note: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct ScoreRunsReq {
    pub scorer_id: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    /// Rank on certified runs only (the runs and controls the benchmark's owner certified).
    #[serde(default)]
    pub certified_only: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetOfficialScorerReq {
    pub scorer_id: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct GateRecord {
    pub gate_id: String,
    pub wave: Option<String>,
    pub benchmark_id: String,
    pub theory_id: Option<String>,
    pub instrument: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_subset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark_rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    pub kind: String,
    pub passed: bool,
    pub run_ids: Vec<String>,
    pub evidence_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct CreateTheoryReq {
    pub owner_question_id: Option<String>,
    pub tool_mediated: Option<bool>,
    #[serde(default)]
    pub theory_id: String,
    pub name: String,
    #[serde(default)]
    pub hypothesis: String,
    /// Omitted keeps the theory's current status (new theories start at "testing").
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub reference_url: String,
    #[serde(default)]
    pub reference_citation: String,
    #[serde(default)]
    pub relevant_benchmarks: Vec<String>,
    #[serde(default)]
    pub overwrite: bool,
    /// Required when this request changes an existing theory's status: why, and the run ids it rests on.
    #[serde(default)]
    pub status_log: Option<StatusLogReq>,
    /// Declared scope (benchmarks and/or model families); unset leaves it unchanged, {} clears to all.
    #[serde(default)]
    pub scope: Option<TheoryScope>,
}

/// A theory's declared scope: where it claims to hold. Empty/absent list = all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TheoryScope {
    /// Absent means clean smoke runs count as scored evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smoke_counts: Option<bool>,
    #[serde(default)]
    pub benchmarks: Vec<String>,
    #[serde(default)]
    pub model_families: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_subset: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct StatusLogReq {
    // Absent: the caller's subject, else "analyst" (`log_author`). A plain comment keeps the tool schema unchanged.
    #[serde(default)]
    #[schemars(with = "String", extend("default" = "analyst"))]
    pub author: Option<String>,
    #[serde(default)]
    pub run_ids: Vec<String>,
    pub body: String,
    /// For a cross-model theory (no same-model control cell): where its scored comparison lives, e.g. a
    /// score_runs result. Lets accepted/rejected stand without a same-cell control.
    #[serde(default)]
    pub comparison: Option<String>,
}

/// The statuses a theory may have (research README measurement standard item 5).
pub const THEORY_STATUSES: [&str; 5] = ["testing", "accepted", "rejected", "inconclusive", "retired"];

/// Canonical status: trimmed, lowercase, legacy "confirmed" folded into "accepted".
pub fn canonical_theory_status(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    if s == "confirmed" { "accepted".to_string() } else { s }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionRecord {
    pub question_id: String,
    pub title: String,
    pub question: String,
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct CreateQuestionReq {
    #[serde(default)]
    pub question_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub question: String,
    #[serde(default = "default_open")]
    pub status: String,
    #[serde(default)]
    pub benchmark_ids: Vec<String>,
    #[serde(default)]
    pub theory_ids: Vec<String>,
    #[serde(default)]
    pub overwrite: bool,
}

fn default_open() -> String {
    "open".to_string()
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetQuestionLinksReq {
    #[serde(default)]
    pub benchmark_ids: Option<Vec<String>>,
    #[serde(default)]
    pub theory_ids: Option<Vec<String>>,
}

/// The question owner's baseline: the control arm and the model its benchmarks are ranked against.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct QuestionBaseline {
    pub arm: String,
    pub model: String,
}

/// Allowed lifecycle statuses for a research question.
pub const QUESTION_STATUSES: &[&str] = &["open", "answered", "closed", "archived"];

/// Validates and normalizes a question lifecycle status (`open`, `answered`, `closed`, `archived`).
pub fn validate_question_status(status: &str) -> Result<&'static str, String> {
    let norm = status.trim().to_ascii_lowercase();
    QUESTION_STATUSES
        .iter()
        .copied()
        .find(|&s| s == norm)
        .ok_or_else(|| {
            format!(
                "question status '{}' is not one of {}",
                status,
                QUESTION_STATUSES.join(", ")
            )
        })
}

// What an update changes in a question; what is absent stays.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct QuestionChange {
    pub title: Option<String>,
    /// The question statement.
    pub question: Option<String>,
    /// open, answered, closed or archived.
    pub status: Option<String>,
    /// The benchmarks in the question. Replaces the list.
    pub benchmark_ids: Option<Vec<String>>,
    pub theory_ids: Option<Vec<String>>,
    /// What every theory is compared against, such as {arm: "CONTROL", model: "<model>"}.
    pub baseline: Option<QuestionBaseline>,
    /// Which metric each benchmark is ranked by in this question: {"<benchmark_id>": "<scorer_id>"}.
    #[serde(default)]
    pub scoring: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct ConfigureQuestionReq {
    /// A benchmark linked to the question. Required together with `scorer_id` when configuring per-benchmark scoring; optional when only updating `baseline` or `status`.
    #[serde(default)]
    pub benchmark_id: Option<String>,
    /// The scoring metric the question ranks this benchmark by; it must be registered on the benchmark.
    #[serde(default)]
    pub scorer_id: Option<String>,
    /// The question's baseline (control arm and model); absent leaves it unchanged.
    #[serde(default)]
    pub baseline: Option<QuestionBaseline>,
    /// Question lifecycle status: `open`, `answered`, `closed`, or `archived`. Absent leaves it unchanged.
    #[serde(default)]
    #[schemars(extend("enum" = ["open", "answered", "closed", "archived"]))]
    pub status: Option<String>,
}

/// A semantic refusal decided by the service itself (ownership and link checks), in the shape the v2 layer answers
/// with: `{ok: false, applied: false, code, reason, details}`. Its codes are listed in `v2/refusal.rs` CODES.
pub fn refused(code: &str, reason: impl Into<String>, details: Value) -> Value {
    json!({"ok": false, "applied": false, "code": code, "reason": reason.into(), "details": details})
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetTheoryBenchmarksReq {
    pub benchmark_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct AttachTheoryLogReq {
    #[serde(default = "default_note")]
    pub kind: String,
    // Absent: the caller's subject, else "analyst" (`log_author`). A plain comment keeps the tool schema unchanged.
    #[serde(default)]
    #[schemars(with = "String", extend("default" = "analyst"))]
    pub author: Option<String>,
    #[serde(default)]
    pub run_ids: Vec<String>,
    pub body: String,
}

fn default_note() -> String {
    "note".to_string()
}
/// The author of a log written with no author by an unauthenticated caller.
pub const DEFAULT_AUTHOR: &str = "analyst";

/// A log's author: the one given, else the caller, else `DEFAULT_AUTHOR`.
pub fn log_author(given: Option<String>, caller: Option<&str>) -> String {
    given.unwrap_or_else(|| caller.unwrap_or(DEFAULT_AUTHOR).to_string())
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct RecordRunReq {
    #[serde(default)]
    pub run_id: String,
    pub benchmark_id: String,
    #[serde(default)]
    pub benchmark_rev: Option<String>,
    /// Default: the theory_id, or CONTROL when there is no theory.
    #[serde(default)]
    pub arm: String,
    /// The theory the run tests. Leave it out for a control run.
    #[serde(default)]
    pub theory_id: Option<String>,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub wave: Option<String>,
    #[serde(default = "default_ok")]
    pub status: String,
    #[serde(default)]
    pub failure_reason: Option<String>,
    #[serde(default)]
    pub failure_category: Option<String>,
    pub cause: Option<String>,
    /// Reference to the analysis supporting an instrument defect.
    pub analysis_ref: Option<String>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub tokens: i64,
    #[serde(default)]
    pub agent_time_s: f64,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub paired_control_run_id: Option<String>,
    #[serde(default)]
    pub evidence_path: Option<String>,
    #[serde(default = "default_tags")]
    #[schemars(with = "serde_json::Map<String, Value>")]
    pub tags: Value,
    /// Shorthand for `tags.question`: when set and `tags.question` is absent, copied into `tags.question`.
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub outcomes: Vec<OutcomeRecord>,
    /// The exact code the run ran {repo, commit, path?, host?}: any repo, plus the folder or file in it when the code is not
    /// the whole repo (a monorepo's "theories/TH-201"). Push it first, then cite the commit. Required for a signed-in caller
    /// (a runner token included) and checked on its code host (docs/submitting-runs.md).
    #[serde(default)]
    pub code_ref: Option<CodeRef>,
}

/// A retrospective re-analysis of existing runs attached to a research question.
/// Stored in `question_reanalyses` and strictly isolated from controlled-wave verdicts and pooled lift.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReanalysisRecord {
    pub reanalysis_id: String,
    pub question_id: String,
    pub theory_id: Option<String>,
    pub title: String,
    pub method: String,
    pub findings: String,
    pub source_run_ids: Vec<String>,
    pub code_repo: String,
    pub code_commit: String,
    pub code_path: String,
    pub cost_usd: Option<f64>,
    pub submitted_by: String,
    pub created_at: String,
}

// Request payload for `POST /api/v1/questions/{question_id}/reanalyses` and MCP `record_reanalysis`.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct RecordReanalysisReq {
    /// Short descriptive title for the retrospective re-analysis.
    pub title: String,
    /// Analysis methodology applied to the existing source runs.
    pub method: String,
    /// Summary of findings from the re-analysis (kept separate from controlled-wave verdicts).
    pub findings: String,
    /// Existing ledger `run_id`s analyzed (must be non-empty; every ID must exist in `runs`).
    pub source_run_ids: Vec<String>,
    /// Analysis code reference `{repo, commit, path?, host?}`, verified on its code host via the same check as a run's.
    #[serde(default)]
    pub code_ref: Option<CodeRef>,
    /// Optional compute/API cost in USD incurred by the re-analysis (must be >= 0).
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// Optional registered `theory_id` this re-analysis examines (never feeds theory verdicts or pooled lift).
    #[serde(default)]
    pub theory_id: Option<String>,
}

fn default_model() -> String {
    "gemini-4-hydrogen-medium".to_string()
}
fn default_ok() -> String {
    "ok".to_string()
}
fn default_tags() -> Value {
    json!({})
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct AppendOutcomesReq {
    pub outcomes: Vec<OutcomeRecord>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct CompleteRunReq {
    #[serde(default = "default_ok")]
    pub status: String,
    #[serde(default)]
    pub tokens: Option<i64>,
    #[serde(default)]
    pub agent_time_s: Option<f64>,
    #[serde(default)]
    pub failure_reason: Option<String>,
    #[serde(default)]
    pub failure_category: Option<String>,
    pub cause: Option<String>,
    /// Reference to the analysis supporting an instrument defect.
    pub analysis_ref: Option<String>,
    pub timed_out: Option<bool>,
    #[serde(default)]
    pub evidence_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct SetRunEvidenceReq {
    pub evidence_path: String,
}

/// Lightweight in-place patch for a single run (`PATCH /api/v1/runs/{run_id}`): attributes an unattributed
/// treatment run to a registered `theory_id` without mutating outcomes, scores, or gates.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PatchRunReq {
    /// Registered theory_id to attribute to the run.
    pub theory_id: String,
    /// When true, allow overwriting an existing different theory_id (default: false; same theory_id is always idempotent).
    #[serde(default)]
    pub force: bool,
    /// Why the theory changes. Kept with the change.
    #[serde(default)]
    pub reason: Option<String>,
}

// Attribute a registered `theory_id` to one run (`run_id`) or a bulk selection of unattributed treatment runs
// (`question_id` + `arm`, optionally narrowed by `benchmark_id` and `wave`) without touching outcomes, scores, or gates.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct SetRunTheoryReq {
    /// Target a single run by ID. Mutually exclusive with bulk selector (`question_id` + `arm`).
    #[serde(default)]
    pub run_id: Option<String>,
    /// Bulk selector: target non-CONTROL runs tagged with this question_id.
    #[serde(default)]
    pub question_id: Option<String>,
    /// Bulk selector: arm name to match (must not be CONTROL). Required when `run_id` is omitted.
    #[serde(default)]
    pub arm: Option<String>,
    /// Optional bulk filter: narrow to one benchmark_id.
    #[serde(default)]
    pub benchmark_id: Option<String>,
    /// Optional bulk filter: narrow to one wave.
    #[serde(default)]
    pub wave: Option<String>,
    /// Registered theory_id to attribute to the matching run(s).
    pub theory_id: String,
    /// When true, allow overwriting an existing different theory_id (default: false; same theory_id is always idempotent).
    #[serde(default)]
    pub force: bool,
    /// Why the theory changes. Kept with the change.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Run statuses: "failed" is an alias for "invalid" (a failed run is a bad experiment).
pub const RUN_STATUSES: [&str; 4] = ["running", "ok", "invalid", "timeout"];

pub fn canonical_run_status(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    if s == "failed" { "invalid".to_string() } else { s }
}

// Mark a set of runs invalid in one call: explicit run_ids, or every run of a wave (narrowed by the
// optional filters). A reason is mandatory.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct InvalidateRunsReq {
    #[serde(default)]
    pub run_ids: Vec<String>,
    #[serde(default)]
    pub wave: Option<String>,
    #[serde(default)]
    pub benchmark_id: Option<String>,
    #[serde(default)]
    pub arm: Option<String>,
    #[serde(default)]
    pub theory_id: Option<String>,
    /// Only runs currently in this status (e.g. "running" to clear stale runs).
    #[serde(default)]
    pub status: Option<String>,
    pub reason: String,
    #[serde(default)]
    pub failure_category: Option<String>,
    pub cause: Option<String>,
    /// Reference to the analysis supporting an instrument defect.
    pub analysis_ref: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct UpdateRunStatusReq {
    pub status: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub failure_category: Option<String>,
    pub cause: Option<String>,
    /// Reference to the analysis supporting an instrument defect.
    pub analysis_ref: Option<String>,
}

// Record a rescore in place on an existing run row: replaces outcomes[], records the prior score/status/rev in
// `run_rescores` history, updates `scorer_revision`, invalidates cached scores, and recomputes the official score.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct RescoreRunReq {
    /// Replacement per-item outcomes produced by the updated scorer or answer key.
    pub outcomes: Vec<OutcomeRecord>,
    /// Scorer or answer-key revision that produced these outcomes (e.g. "pool-v4" or a commit SHA).
    pub scorer_revision: String,
    /// Plain-language note explaining why the run was rescored.
    pub reason: String,
    /// When true on an invalid run, restores status to "ok" and clears failure_reason/cause/analysis_ref on the active
    /// row (their prior values remain in rescore_history). Defaults to false so invalid runs stay invalid.
    #[serde(default)]
    pub restore_valid: bool,
    /// When true, aligns benchmark_rev to the benchmark's current_version (recording previous_benchmark_rev in
    /// rescore_history) so a run from a retired version counts again without bumping the benchmark version.
    #[serde(default)]
    pub align_benchmark_rev: bool,
}
