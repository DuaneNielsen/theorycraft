//! The ledger's operations, defined once and served over REST (the /api/v1 paths and verbs) and MCP (the
//! tools) by the framework. Each handler is a value holding the shared service; the bodies call the unchanged
//! `LedgerService`. Every read is also an MCP tool; the writes that stay REST-only are listed in `register`.
//! The live SSE stream (`GET /api/v1/events`) is a hand route, not a handler, and has no tool: a tool call is one
//! request and one result, a stream never ends.
use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, RequestContext, SessionUse, Value, json};
use serde::Deserialize;

use super::Shared;
use super::refusal::lift;
use crate::models::*;
use crate::service::LedgerService;
use crate::skills::get_skill_body;

// ---- inputs: a path id merged into a request body (the framework merges {path} params into the input) ----

#[derive(Deserialize, JsonSchema)]
pub struct Bench<T> {
    pub benchmark_id: String,
    #[serde(flatten)]
    pub req: T,
}
#[derive(Deserialize, JsonSchema)]
pub struct ScorerOf<T> {
    pub scorer_id: String,
    #[serde(flatten)]
    pub req: T,
}
#[derive(Deserialize, JsonSchema)]
pub struct RunOf<T> {
    pub run_id: String,
    #[serde(flatten)]
    pub req: T,
}
#[derive(Deserialize, JsonSchema)]
pub struct TheoryOf<T> {
    pub theory_id: String,
    #[serde(flatten)]
    pub req: T,
}
#[derive(Deserialize, JsonSchema)]
pub struct QuestionOf<T> {
    pub question_id: String,
    #[serde(flatten)]
    pub req: T,
}
#[derive(Deserialize, JsonSchema)]
pub struct PlanNodeOf<T> {
    pub question_id: String,
    pub node_id: String,
    #[serde(flatten)]
    pub req: T,
}
#[derive(Deserialize, JsonSchema)]
pub struct PlanDecisionOf<T> {
    pub question_id: String,
    pub decision_id: String,
    #[serde(flatten)]
    pub req: T,
}
#[derive(Deserialize, JsonSchema)]
pub struct ReadPlanIn {
    pub question_id: String,
    /// Optional wave filter (e.g. `q5w2`).
    pub wave: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct QuestionIdIn {
    pub question_id: String,
}
#[derive(Deserialize, JsonSchema)]
pub struct DeleteQuestionIn {
    pub question_id: String,
    /// Required when the question has runs or reanalyses: must match `question_id` (case-insensitive)
    /// to confirm permanent deletion while preserving runs (detached with `tags.former_question`),
    /// reanalyses, theories, and benchmarks.
    pub confirm: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct Empty {}
#[derive(Deserialize, JsonSchema)]
pub struct ListBenchmarksIn {
    pub status: Option<String>,
    #[serde(rename = "type")]
    pub bench_type: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct BenchmarkIdIn {
    pub benchmark_id: String,
}
#[derive(Deserialize, JsonSchema)]
pub struct ListTheoriesIn {
    pub status: Option<String>,
    pub owner: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct ListQuestionsIn {
    /// Filter by lifecycle status (`open`, `answered`, `closed`, `archived`).
    pub status: Option<String>,
    /// Include `archived` questions when `status` is omitted (default: false).
    #[serde(default)]
    pub include_archived: Option<bool>,
}
#[derive(Deserialize, JsonSchema)]
pub struct RerunIn {
    pub benchmark_id: String,
    pub from_version: Option<String>,
    pub model: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct ControlsIn {
    pub model: Option<String>,
    pub benchmark_id: Option<String>,
    pub version: Option<String>,
    pub scorer_id: Option<String>,
    /// Only the controls the benchmark's owner certified.
    pub certified_only: Option<bool>,
}
#[derive(Deserialize, JsonSchema)]
pub struct BenchmarkControlsIn {
    /// Controls are read one benchmark at a time; benchmarks are never compared with each other.
    pub benchmark_id: String,
    /// Narrow to one model (default: every model the ledger holds runs for).
    pub model: Option<String>,
    pub version: Option<String>,
    pub scorer_id: Option<String>,
    /// Only the controls the benchmark's owner certified.
    pub certified_only: Option<bool>,
}
#[derive(Deserialize, JsonSchema)]
pub struct QuestionLeaderboardIn {
    pub question_id: String,
    /// One of the question's linked benchmarks.
    pub benchmark_id: String,
    /// Only the runs and controls the benchmark's owner certified.
    pub certified_only: Option<bool>,
}
#[derive(Deserialize, JsonSchema)]
pub struct QueryOutcomesIn {
    pub run_id: String,
    pub status: Option<String>,
    pub split: Option<String>,
    pub category: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct QuestionAnswerIn {
    /// One question (e.g. Q4). Omitted: every open question.
    pub question_id: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct ShareTheoryIn {
    pub theory_id: String,
    /// Optional linked question ID. Returns 404 if the theory is not linked to this question.
    pub question_id: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct ShareQuestionTheoryIn {
    pub question_id: String,
    pub theory_id: String,
}
#[derive(Deserialize, JsonSchema)]
pub struct TokenUsageIn {
    /// Filter by question ID (e.g. Q1, Q2, Q3, Q4).
    pub question: Option<String>,
    /// Filter by benchmark ID.
    pub benchmark: Option<String>,
    /// Filter by exact model ID.
    pub model: Option<String>,
    /// Filter by capacity pool (Hydrogen, Neon, Sonnet, Opus, Codex, Other).
    pub pool: Option<String>,
    /// Inclusive start UTC date (YYYY-MM-DD).
    pub since: Option<String>,
    /// Inclusive end UTC date (YYYY-MM-DD).
    pub until: Option<String>,
    /// Include invalidated runs (default false).
    pub include_invalid: Option<bool>,
}
#[derive(Deserialize, JsonSchema)]
pub struct CompareBenchmarksIn {
    /// One model's runs only. Omitted: every model, each benchmark taking its hardest model.
    pub model: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct QuestionPooledLiftIn {
    pub question_id: String,
    /// Only the runs and controls the benchmark's owner certified (the viewer's certified-only toggle).
    pub certified_only: Option<bool>,
}
#[derive(Deserialize, JsonSchema)]
pub struct TopIn {
    pub model: Option<String>,
    /// Narrow to one question: its linked benchmarks and its theories.
    pub question_id: Option<String>,
    /// Narrow to one benchmark by benchmark_id.
    pub benchmark_id: Option<String>,
    pub limit: Option<usize>,
    pub only_significant: Option<bool>,
    /// Rank on certified runs only (the runs and controls each benchmark's owner certified).
    pub certified_only: Option<bool>,
}
#[derive(Deserialize, JsonSchema)]
pub struct TheoryModelIn {
    pub theory_id: String,
    pub model: Option<String>,
    /// Narrow to one of the theory's questions (default: all of them, reported per question).
    pub question_id: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
pub struct TheoryIdIn {
    pub theory_id: String,
}
#[derive(Deserialize, JsonSchema)]
pub struct GetSkillIn {
    #[schemars(extend("enum" = ["integrate-runner", "build-scorer", "configure-benchmark", "submitting-runs", "question", "benchmark-calibration", "collaborate", "issue"]))]
    pub name: String,
}

// ---- handler generators ----

/// The caller a handler passes to the service: the verified subject, or None when the request is not authenticated
/// (auth off: the ledger is single-user and behaves as before multi-user).
pub fn caller_of(ctx: &RequestContext) -> Option<String> {
    let p = ctx.principal();
    p.authenticated.then(|| p.subject.clone())
}

/// Identity attributes extracted from a signed-in (OAuth JWT) caller's token claims, persisted in the
/// ledger's `users` table so reads show a display name and API-token callers (`emcp_pat_*`) inherit their
/// authoritative OIDC link (`oidc_sub`, `email`, `email_verified`) without calling the identity provider.
struct SignedInIdentity {
    user_id: String,
    display_name: Option<String>,
    oidc_sub: Option<String>,
    email: Option<String>,
    email_verified: Option<bool>,
}

fn signed_in_name(ctx: &RequestContext) -> Option<SignedInIdentity> {
    let p = ctx.principal();
    if !p.authenticated || p.api_token.is_some() {
        return None;
    }
    let display_name = crate::service::claims_display_name(&p.claims);
    let oidc_sub = claim_str(&p.claims, "sub");
    let email = claim_str(&p.claims, "email");
    let email_verified = p.claims.get("email_verified").and_then(Value::as_bool);
    if display_name.is_none() && oidc_sub.is_none() && email.is_none() {
        return None;
    }
    Some(SignedInIdentity {
        user_id: p.subject.clone(),
        display_name,
        oidc_sub,
        email,
        email_verified,
    })
}

/// Records the signed-in caller's display name and OAuth identity link (see `signed_in_name`).
/// A failure to record is logged, never fatal.
fn remember_caller(svc: &LedgerService, named: Option<SignedInIdentity>) {
    if let Some(id) = named
        && let Err(e) = svc.remember_user_identity(
            &id.user_id,
            id.display_name.as_deref(),
            id.oidc_sub.as_deref(),
            id.email.as_deref(),
            id.email_verified,
        )
    {
        tracing::warn!(error = %e, "could not record the caller's identity");
    }
}

/// A handler whose body is a synchronous service call: it runs on the blocking pool (the ledger connection is a
/// blocking mutex). `|s, i|` binds the service and the (moved) input; `|s, c, i|` also binds the caller
/// (`Option<&str>`, see `caller_of`). A leading `write` marks a mutating call `REQUIRES_AUTH` (multi-user step C).
macro_rules! sync_handler {
    (write $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $i:ident| $body:expr) => {
        sync_handler!(@impl true, $ty, $name, $desc, $status, $input, |$s, _caller, $i| $body);
    };
    (write $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        sync_handler!(@impl true, $ty, $name, $desc, $status, $input, |$s, $c, $i| $body);
    };
    ($ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $i:ident| $body:expr) => {
        sync_handler!(@impl false, $ty, $name, $desc, $status, $input, |$s, _caller, $i| $body);
    };
    ($ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        sync_handler!(@impl false, $ty, $name, $desc, $status, $input, |$s, $c, $i| $body);
    };
    (@impl $auth:literal, $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        pub struct $ty(pub Shared);
        impl Handler for $ty {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            const REST_SUCCESS_STATUS: StatusCode = $status;
            // A write: with auth on, an anonymous caller gets 401 and the protected-resource challenge (REST and MCP).
            const REQUIRES_AUTH: bool = $auth;
            fn rest_status(&self, out: &Value) -> StatusCode {
                // a semantic refusal is a normal result: 200, never the create status
                if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { $status }
            }
            async fn call(&self, ctx: &RequestContext, input: $input) -> AppResult<Value> {
                let svc = self.0.svc()?;
                let caller = caller_of(ctx);
                let named = if $auth { signed_in_name(ctx) } else { None };
                let r = tokio::task::spawn_blocking(move || {
                    remember_caller(&svc, named);
                    let $s: &LedgerService = &svc;
                    let $c: Option<&str> = caller.as_deref();
                    let $i = input;
                    $body
                })
                .await
                .map_err(AppError::internal)?;
                lift(r)
            }
        }
    };
}

/// A handler whose body awaits an async service method (scorer subprocesses, aggregate reads). Binds as `sync_handler`.
macro_rules! async_handler {
    (write $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $i:ident| $body:expr) => {
        async_handler!(@impl true, $ty, $name, $desc, $status, $input, |$s, _caller, $i| $body);
    };
    (write $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        async_handler!(@impl true, $ty, $name, $desc, $status, $input, |$s, $c, $i| $body);
    };
    ($ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $i:ident| $body:expr) => {
        async_handler!(@impl false, $ty, $name, $desc, $status, $input, |$s, _caller, $i| $body);
    };
    ($ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        async_handler!(@impl false, $ty, $name, $desc, $status, $input, |$s, $c, $i| $body);
    };
    (@impl $auth:literal, $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        pub struct $ty(pub Shared);
        impl Handler for $ty {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            const REST_SUCCESS_STATUS: StatusCode = $status;
            // A write: with auth on, an anonymous caller gets 401 and the protected-resource challenge (REST and MCP).
            const REQUIRES_AUTH: bool = $auth;
            fn rest_status(&self, out: &Value) -> StatusCode {
                // a semantic refusal is a normal result: 200, never the create status
                if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { $status }
            }
            async fn call(&self, ctx: &RequestContext, input: $input) -> AppResult<Value> {
                let svc = self.0.svc()?;
                let caller = caller_of(ctx);
                if $auth && let Some(named) = signed_in_name(ctx) {
                    let s2 = svc.clone();
                    tokio::task::spawn_blocking(move || remember_caller(&s2, Some(named))).await.map_err(AppError::internal)?;
                }
                let $s: &LedgerService = &svc;
                let $c: Option<&str> = caller.as_deref();
                let $i = input;
                lift($body.await)
            }
        }
    };
}

const OK: StatusCode = StatusCode::OK;
const CREATED: StatusCode = StatusCode::CREATED;

// ---- health ----

async_handler!(StatusGuard, "status_guard", "List accepted or rejected theories without a backing evidence cell.", OK, Empty,
    |s, _i| s.status_guard());

pub struct Health(pub Shared);
impl Handler for Health {
    type Input = Empty;
    type Output = Value;
    const NAME: &'static str = "health";
    const DESCRIPTION: &'static str = "Service health: {ok, service, storage}.";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, _ctx: &RequestContext, _i: Empty) -> AppResult<Value> {
        Ok(json!({"ok": true, "service": "emcp-ledger", "storage": self.0.svc()?.db.backend()}))
    }
}

// ---- identity ----

/// Which identity the caller acts as and what it owns (multi-user step C, the sim's `whoami`). Open on every surface:
/// with auth off it answers as `auth.default_user` (the one user: the pre-multi-user rows and every row with no owner on
/// record are its own); with auth on and no
/// token, `identity` is null and `owns` empty (a write answers 401 and starts the sign-in).
pub struct Whoami(pub Shared);
impl Handler for Whoami {
    type Input = Empty;
    type Output = Value;
    const NAME: &'static str = "whoami";
    const DESCRIPTION: &'static str = "Which identity this session acts as, and what it owns: {identity, issuer, authenticated, multi_user, session, owns {questions, benchmarks}}. With multi-user on and no token, identity is null: sign in (any write answers 401 and starts the sign-in).";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, ctx: &RequestContext, _i: Empty) -> AppResult<Value> {
        let svc = self.0.svc()?;
        // A signed-in caller's whoami records its display name too: the runner-token recipe runs it right after
        // minting, so the runs a token submits show the minter's name even before the minter writes anything else.
        if let Some(named) = signed_in_name(ctx) {
            let s2 = svc.clone();
            tokio::task::spawn_blocking(move || remember_caller(&s2, Some(named))).await.map_err(AppError::internal)?;
        }
        let p = ctx.principal();
        let multi_user = self.0.multi_user();
        let identity = (!multi_user || p.authenticated).then(|| p.subject.clone());
        let authenticated = p.authenticated;
        let is_new_user = authenticated
            && p.api_token.is_none()
            && p.claims
                .get(crate::web_auth::WEB_IS_NEW_USER_CLAIM)
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let (owns, onboarding, db_display_name) = match identity.clone() {
            Some(who) => tokio::task::spawn_blocking(move || -> crate::models::LedgerResult<_> {
                let owns = svc.db.owned_by(&who, !multi_user)?;
                let (ob, dn) = if authenticated {
                    (Some(svc.db.user_onboarding(&who)?), svc.db.user_display_name(&who)?)
                } else {
                    (None, None)
                };
                Ok((owns, ob, dn))
            })
            .await
            .map_err(AppError::internal)?
            .map_err(AppError::internal)?,
            None => ((vec![], vec![]), None, None),
        };
        let mut body = json!({
            "identity": identity,
            "issuer": p.issuer,
            "authenticated": authenticated,
            "multi_user": multi_user,
            "session": ctx.session_id(),
            "owns": {"questions": owns.0, "benchmarks": owns.1},
        });
        if authenticated {
            let claim_display_name = ["name", "preferred_username", "email"]
                .iter()
                .filter_map(|k| p.claims.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(str::to_owned);
            let display_name = claim_display_name.or_else(|| {
                db_display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != p.subject)
                    .map(str::to_owned)
            });
            let picture_url = ["picture", "picture_url", "avatar_url"]
                .iter()
                .find_map(|k| {
                    p.claims
                        .get(*k)
                        .and_then(Value::as_str)
                        .and_then(|s| crate::web_auth::sanitize_https_picture_url(Some(s)))
                });
            body["display_name"] = json!(display_name);
            body["picture_url"] = json!(picture_url);
        }
        if let Some(ob) = onboarding {
            body["onboarding"] = json!({
                "is_new_user": is_new_user,
                "first_web_signin_at": ob.first_web_signin_at,
                "first_mcp_connected_at": ob.first_mcp_connected_at,
                "mcp_connected": ob.first_mcp_connected_at.is_some(),
            });
        }
        Ok(body)
    }
}

// ---- benchmarks ----

sync_handler!(ListBenchmarks, "list_benchmarks", "List benchmarks with version history, status, official scorer, and run counts.", OK, ListBenchmarksIn,
    |s, i| s.list_benchmarks(i.status.as_deref(), i.bench_type.as_deref()));
sync_handler!(GetBenchmark, "get_benchmark", "One benchmark: version history, status, official scorer, measurement class, engine, control type, delta_min, scorers and run count (the list_benchmarks row of one benchmark). An unknown id is 404 NOT_FOUND.", OK, BenchmarkIdIn,
    |s, i| s.get_benchmark(&i.benchmark_id));
async_handler!(write CreateBenchmark, "create_benchmark", "Register a benchmark with its initial version, official scorer (direction, unit), measurement_class (binary_battery: jeffreys_net_bits; continuous: speedup_eval, bpb_weighted_eval, log_gap_score, lit_discovery_eval, theories_extracted; judge_rubric: lit_discovery_eval) and optional control_type. The caller owns it; an existing benchmark_id is refused with already_owned. Signed in, its code is required: code_ref {repo, commit, path?} (any repo; path when not the root), or github_repo naming the repo alone; checked on its code host (code_not_found).", CREATED, CreateBenchmarkReq,
    |s, c, i| s.create_benchmark_as(i, c));
sync_handler!(write SetBenchmarkStatus, "set_benchmark_status", "Quarantine, invalidate, or mark a benchmark version saturated (mandatory reason). Benchmark owner only (not_owner).", OK, Bench<SetBenchmarkStatusReq>,
    |s, c, i| s.set_benchmark_status_as(&i.benchmark_id, i.req, c));
/// A benchmark-configuration write (`create_benchmark_version`, `set_delta_min`, `set_inference_engine`) that a
/// signed-in owner may always call, and a runner token may call ONLY when the exact update is declared in an
/// approved wave's frozen `PREREG` step (`evidence.benchmark_updates`) on a linked question owned by the token's
/// minter (else `403 RUNNER_TOKEN_FORBIDDEN`).
macro_rules! prereg_bench_handler {
    ($ty:ident, $name:literal, $desc:literal, $status:ident, $input:ty, |$i_req:ident| $req_expr:expr, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        pub struct $ty(pub Shared);
        impl Handler for $ty {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            const REST_SUCCESS_STATUS: StatusCode = StatusCode::$status;
            const REQUIRES_AUTH: bool = true;
            fn rest_status(&self, out: &Value) -> StatusCode {
                if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { StatusCode::$status }
            }
            async fn call(&self, ctx: &RequestContext, $i: $input) -> AppResult<Value> {
                let $s = self.0.svc()?;
                let p = ctx.principal();
                let caller = p.authenticated.then(|| p.subject.clone());
                let token_minter = (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone());
                let named = signed_in_name(ctx);
                let r = tokio::task::spawn_blocking(move || -> Result<crate::models::LedgerResult<Value>, AppError> {
                    remember_caller(&$s, named);
                    if let Some(minter) = &token_minter {
                        let requested = {
                            let $i_req = &$i;
                            $req_expr
                        };
                        match crate::planner::authorize_prereg_benchmark_update(
                            &$s.db,
                            minter,
                            &$i.benchmark_id,
                            &requested,
                        )
                        .map_err(AppError::internal)?
                        {
                            Ok(()) => {}
                            Err(reason) => {
                                return Err(runner_prereg_refusal($name, minter, &$i.benchmark_id, &reason));
                            }
                        }
                    }
                    let $c = caller.as_deref();
                    Ok($body)
                })
                .await
                .map_err(AppError::internal)??;
                lift(r)
            }
        }
    };
}

fn runner_prereg_refusal(tool: &str, minter: &str, benchmark_id: &str, reason: &str) -> AppError {
    AppError::domain(
        emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
        format!(
            "{tool} is refused for an API token on benchmark {benchmark_id}: {reason}. Declare the exact update in an \
             approved PREREG step's evidence.benchmark_updates on a linked question owned by {minter}, or call {tool} \
             signed in as the user instead."
        ),
    )
    .with_details(json!({
        "tool": tool,
        "benchmark_id": benchmark_id,
        "minter": minter,
        "reason": reason,
    }))
    .with_http_status(StatusCode::FORBIDDEN)
}

prereg_bench_handler!(
    CreateBenchmarkVersion,
    "create_benchmark_version",
    "Publish a redesigned benchmark version (v2) isolated from flawed v1 runs. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"create_benchmark_version\", version} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN).",
    CREATED,
    Bench<CreateBenchmarkVersionReq>,
    |i| crate::planner::RequestedBenchmarkUpdate::CreateBenchmarkVersion { version: i.req.version.clone() },
    |s, c, i| s.create_benchmark_version_as(&i.benchmark_id, i.req, c)
);
async_handler!(ListRerunCandidates, "list_rerun_candidates", "List theories previously showing NOISE or SIGNIFICANT_HARM on a flawed version to rerun on current version. model narrows to one model; omitted, every model with runs on the benchmark answers under by_model.", OK, RerunIn,
    |s, i| s.list_rerun_candidates(&i.benchmark_id, i.from_version.as_deref(), i.model.as_deref()));
async_handler!(write RegisterScorer, "register_scorer", "Register an alternate pluggable scorer plugin on a benchmark. Benchmark owner only (not_owner). Signed in, unit and code_ref {repo, commit, path?} are required and checked on their code host like submit_run's (GitHub, or a configured GitLab via URL or code_ref.host; the path, a folder or file in the repo, at that commit; code_not_found).", CREATED, Bench<RegisterScorerReq>,
    |s, c, i| s.register_scorer_as(&i.benchmark_id, i.req, c));
async_handler!(ScoreRuns, "score_runs", "Evaluate saved raw outcomes[] through any registered scorer plugin to preview one model's rankings. model is required: without it the answer is a model_required refusal whose details.models lists the models with data on the benchmark.", OK, Bench<ScoreRunsReq>,
    |s, i| s.score_runs(&i.benchmark_id, &i.req));
async_handler!(ListScorers, "list_scorers", "List every scorer plugin in use with how its score is calculated (explanation), direction, unit, meaningful zero and the benchmarks using it.", OK, Empty,
    |s, _i| s.list_scorers());
async_handler!(TryScorer, "try_scorer", "Run a scorer plugin on a small hand-made batch (runs plus control runs) and return the exact input it was given and the output it printed. Stores nothing.", OK, ScorerOf<TryScorerReq>,
    |s, i| s.try_scorer(&i.scorer_id, i.req));
async_handler!(write SetOfficialScorer, "set_official_scorer", "Promote a registered scorer to official for a benchmark and immediately re-rank all theories, for model or, when it is omitted, for every model with runs on the benchmark (by_model). Benchmark owner only (not_owner).", OK, Bench<SetOfficialScorerReq>,
    |s, c, i| s.set_official_scorer_as(&i.benchmark_id, i.req, c));
async_handler!(GetControlsSummary, "get_controls_summary", "One benchmark, every model: the baseline controls and variance (N, mean, SD, CV%, min/max, variance_band) of each model the ledger holds runs for, in one call. model narrows to one model; certified_only to the controls the benchmark's owner certified.", OK, BenchmarkControlsIn,
    |s, i| s.benchmark_controls(&i.benchmark_id, i.model.as_deref(), i.version.as_deref(), i.scorer_id.as_deref(), i.certified_only == Some(true)));
async_handler!(GetControlsByModel, "get_controls_by_model", "One model's baseline controls & variance on one benchmark or every active one (the viewer's shape until it moves to get_controls_summary). Omitted, every model with runs on those benchmarks answers under by_model (no default model).", OK, ControlsIn,
    |s, i| s.get_controls_by_model(i.model.as_deref(), i.benchmark_id.as_deref(), i.version.as_deref(), i.scorer_id.as_deref(), i.certified_only == Some(true)));
async_handler!(CompareBenchmarks, "compare_benchmarks", "Use this for \"which benchmark is hardest?\" and \"which benchmark is most sensitive?\": every benchmark compared in one call. hardest.bounded ranks by the lowest CONTROL median as a share of saturation (the official scorer's progress scale, 0 floor to 1 ceiling; a benchmark takes its hardest model); benchmarks whose scorer has no floor and ceiling are ranked separately in hardest.unbounded on the raw control median within each scorer, never mixed with the bounded ones. most_sensitive.ranked ranks by the median |pooled logit lift| across the benchmark's theories (question_pooled_lift's computation on log_gap_score) divided by the control run-to-run spread (logit SD, floored at 0.2). A benchmark that is not active, has fewer than 2 control runs on any one model or (sensitivity) fewer than 2 theories with a lift or no log_gap_score scorer is listed under not_rankable with its reasons. model narrows to one model's runs.", OK, CompareBenchmarksIn,
    |s, i| s.compare_benchmarks(i.model.as_deref()));
sync_handler!(write SetControlType, "set_control_type", "Say whether a benchmark's control is stochastic (an LLM baseline across seeds) or deterministic (a fixed reference program).", OK, Bench<SetControlTypeReq>,
    |s, c, i| s.set_control_type_as(&i.benchmark_id, i.req, c));
prereg_bench_handler!(
    SetInferenceEngine,
    "set_inference_engine",
    "Choose the engine that turns a cell's runs into its interval: welch_t (default), hodges_lehmann, cluster_bootstrap, or the 1-sample twins for a deterministic control. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"set_inference_engine\", inference_engine} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN).",
    OK,
    Bench<SetInferenceEngineReq>,
    |i| crate::planner::RequestedBenchmarkUpdate::SetInferenceEngine { inference_engine: i.req.inference_engine.clone() },
    |s, c, i| s.set_inference_engine_as(&i.benchmark_id, i.req, c)
);
sync_handler!(write SetMeasurementClass, "set_measurement_class", "Classify a benchmark (binary_battery, continuous, judge_rubric); its official scorer must fit the class (binary_battery: jeffreys_net_bits; continuous: speedup_eval, bpb_weighted_eval, log_gap_score, lit_discovery_eval, theories_extracted; judge_rubric: lit_discovery_eval).", OK, Bench<SetMeasurementClassReq>,
    |s, c, i| s.set_measurement_class_as(&i.benchmark_id, i.req, c));
prereg_bench_handler!(
    SetBenchmarkDeltaMin,
    "set_delta_min",
    "Pre-register a benchmark's minimum practically significant effect: delta_min (null clears it), mode absolute (default, in the official scorer's unit) or relative (a fraction of each cell's CONTROL median, 0 < x < 10), and an optional note. Benchmark owner only (not_owner); a runner token may also call it when the exact {benchmark_id, operation: \"set_delta_min\", delta_min, delta_min_mode} is declared in an approved PREREG step's evidence.benchmark_updates on a linked question owned by the token's minter (else RUNNER_TOKEN_FORBIDDEN).",
    OK,
    Bench<SetDeltaMinReq>,
    |i| crate::planner::RequestedBenchmarkUpdate::SetDeltaMin { delta_min: i.req.delta_min, mode: i.req.mode.clone() },
    |s, c, i| s.set_benchmark_delta_min_as(&i.benchmark_id, i.req, c)
);

// ---- runs ----

/// Records a smoke or canary gate. A runner token (allow-owned) may record one
/// only on work its minter owns: the gate's benchmark, or a question that links it. Anything else is the
/// `RUNNER_TOKEN_FORBIDDEN` refusal (403) the authorizer gives every other token write. A JWT caller is unchanged.
pub struct RecordGate(pub Shared);
impl Handler for RecordGate {
    type Input = GateRecord;
    type Output = Value;
    const NAME: &'static str = "record_gate";
    const DESCRIPTION: &'static str = "Record a smoke or canary validity gate for a benchmark wave or cited runs. A runner token may record one only on a benchmark its minter owns or that a question its minter owns links (else RUNNER_TOKEN_FORBIDDEN).";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::CREATED;
    const REQUIRES_AUTH: bool = true;
    fn rest_status(&self, out: &Value) -> StatusCode {
        if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { StatusCode::CREATED }
    }
    async fn call(&self, ctx: &RequestContext, input: GateRecord) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let p = ctx.principal();
        let token_minter = (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone());
        let named = signed_in_name(ctx);
        let r = tokio::task::spawn_blocking(move || -> Result<LedgerResult<Value>, AppError> {
            remember_caller(&svc, named);
            if let Some(minter) = &token_minter {
                let owned = svc.db.owns_benchmark_or_linking_question(minter, &input.benchmark_id).map_err(AppError::internal)?;
                if !owned {
                    return Err(runner_gate_refusal(minter, &input.benchmark_id));
                }
            }
            Ok(svc.record_gate(input))
        })
        .await
        .map_err(AppError::internal)??;
        lift(r)
    }
}

/// The `RUNNER_TOKEN_FORBIDDEN` refusal for a runner token's `record_gate` on work its minter does not own.
fn runner_gate_refusal(minter: &str, benchmark_id: &str) -> AppError {
    AppError::domain(
        emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
        format!(
            "record_gate is refused for an API token on benchmark {benchmark_id}: a runner token records gates only on a \
             benchmark its minter ({minter}) owns or that a question its minter owns links; call record_gate signed in \
             as the user instead."
        ),
    )
    .with_details(json!({"tool": "record_gate", "benchmark_id": benchmark_id, "minter": minter}))
    .with_http_status(StatusCode::FORBIDDEN)
}
sync_handler!(ListGates, "list_gates", "List recorded validity gates.", OK, Empty,
    |s, _i| s.db.list_gates().map(|gates| json!({"gates": gates})));
pub struct RecordRun(pub Shared);
impl Handler for RecordRun {
    type Input = RecordRunReq;
    type Output = Value;
    const NAME: &'static str = "record_run";
    const DESCRIPTION: &'static str = "Record a raw run with full per-test / per-file outcomes[]. Set tags.question to a registered question ID. Non-CONTROL (treatment) runs require a non-empty theory_id (400 treatment_missing_theory_id). Omit run_id (or pass 'auto') for atomic server-side allocation. Signed in (a runner token included), code_ref {repo, commit, path?} is required and checked like submit_run's: push the experiment code first and cite the commit, plus its folder in the repo when that is not the root (refusals FIELD_REQUIRED, code_not_found, code_host_unsupported, code_host_not_allowed carry details.how_to; see get_skill(\"submitting-runs\")). A signed-in caller is recorded as its submitter.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::CREATED;
    const REQUIRES_AUTH: bool = true;

    fn rest_status(&self, out: &Value) -> StatusCode {
        if out.get("ok") == Some(&Value::Bool(false)) {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        }
    }

    async fn call(&self, ctx: &RequestContext, input: RecordRunReq) -> AppResult<Value> {
        let arm = input.arm.trim();
        let has_theory_id = input.theory_id.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
        if !arm.is_empty() && !arm.eq_ignore_ascii_case("CONTROL") && !has_theory_id {
            return Err(AppError::domain(
                emcp::ErrorCode::new("TREATMENT_MISSING_THEORY_ID"),
                format!("treatment run (arm '{arm}') requires a non-empty theory_id"),
            )
            .with_details(json!({
                "arm": arm,
                "field": "theory_id",
                "how_to": "Supply theory_id matching a registered theory (look up via list_theories or register via submit_theory), or use arm: \"CONTROL\" for a baseline control run."
            }))
            .with_http_status(StatusCode::BAD_REQUEST));
        }
        let svc = self.0.svc()?;
        let caller = caller_of(ctx);
        if let Some(named) = signed_in_name(ctx) {
            let s2 = svc.clone();
            tokio::task::spawn_blocking(move || remember_caller(&s2, Some(named)))
                .await
                .map_err(AppError::internal)?;
        }
        lift(svc.record_run_as(input, caller.as_deref()).await)
    }
}
async_handler!(write SubmitRun, "submit_run", "Submit a run with the exact code it ran: code_ref {repo, commit, path?}, checked to exist on its code host (code_not_found). Any repo will do (a monorepo with a path per theory, or a repo of its own); path is the folder or file in it, the root when absent, and must exist at that commit. The host is GitHub for owner/name; code on a self-hosted GitLab or another configured host is named by URL (git@forge:group/name, http://forge:8929/group/name) or by code_ref.host (\"forge\") with a bare group/name; a repo on any other host is refused (code_host_unsupported), and app.run_code_hosts may narrow a run's hosts to GitHub (code_host_not_allowed); every code refusal carries details.how_to (get_skill(\"submitting-runs\")). theory_id for a run of a theory, or control: true for a control run. It starts uncertified and ranks at once; a run of someone else's theory is labelled reproduced_by you. An existing run_id is refused with already_exists.", CREATED, SubmitRunReq,
    |s, c, i| s.submit_run_as(i, c));
sync_handler!(write CertifyRun, "certify_run", "Benchmark owner only (not_owner): certify a run on your benchmark, with an optional note on how you checked it (reran the commit, read the code, trust the submitter). A run is certified once (already_certified).", OK, RunOf<CertifyRunReq>,
    |s, c, i| s.certify_run(&i.run_id, i.req, c));
sync_handler!(GetRun, "get_run", "Read one run by ID.", OK, RunOf<Empty>,
    |s, i| s.get_run(&i.run_id));
pub struct ListRuns(pub Shared);
impl Handler for ListRuns {
    type Input = ListRunsReq;
    type Output = super::refusal::Answer<emcp::paging::PagedList<crate::service::RunList>>;
    const NAME: &'static str = "list_runs";
    const DESCRIPTION: &'static str = "List runs one page at a time. Start filtered (benchmark_id, theory_id, question / question_id, model, arm, status, wave, benchmark_rev), then page with next: pass it back as offset until next is null. Unknown query parameters are rejected with 400. question / question_id filters strictly by tags.question (case-insensitive) without inferring from shared benchmarks. Answers {runs, total, limit, offset, next, fields}; total counts every match. Default 50 runs per page (limit, at most 500) in a compact field set (run_id, benchmark_id, theory_id, model, arm, status, score, wave, created_at, completed_at, submitted_by_name; score is the official scorer's last cached value). fields=all, or fields=a,b,c, returns more (tokens, agent_time_s, tags, failure_reason, ...). order=desc lists newest first. For one run's detail use GET /api/v1/runs/{run_id}.";
    const SESSION: SessionUse = SessionUse::None;

    async fn call(&self, _ctx: &RequestContext, input: ListRunsReq) -> AppResult<Self::Output> {
        if !input.unknown_params.is_empty() {
            let keys: Vec<&str> = input.unknown_params.keys().map(String::as_str).collect();
            return Err(AppError::domain(
                emcp::ErrorCode::new("INVALID_QUERY_PARAM"),
                format!("list_runs: unknown query parameter(s): {}", keys.join(", ")),
            )
            .with_details(json!({"unknown_params": keys}))
            .with_http_status(StatusCode::BAD_REQUEST));
        }
        input.resolved_question().map_err(|m| {
            AppError::domain(emcp::ErrorCode::new("INVALID_QUERY_PARAM"), m)
                .with_http_status(StatusCode::BAD_REQUEST)
        })?;
        let svc = self.0.svc()?;
        let result = tokio::task::spawn_blocking(move || svc.runs_page(&input))
            .await.map_err(AppError::internal)?;
        super::refusal::lift_typed(result)
    }
}
sync_handler!(write InvalidateRuns, "invalidate_runs", "Mark bad experiment runs invalid by id or wave, with reason and cause (instrument_defect, infra_failure, leak, protocol_violation). An instrument defect also requires analysis_ref.", OK, InvalidateRunsReq,
    |s, i| s.invalidate_runs(i));

/// Records a rescore in place on an existing run row. A runner token (allow-owned) may rescore only runs on work its
/// minter owns: the run's benchmark, or a question that links it (else `RUNNER_TOKEN_FORBIDDEN`, 403). A signed-in user
/// is checked against the same ownership rule (`not_owner`).
pub struct RescoreRun(pub Shared);
impl Handler for RescoreRun {
    type Input = RunOf<RescoreRunReq>;
    type Output = Value;
    const NAME: &'static str = "rescore_run";
    const DESCRIPTION: &'static str = "Record a rescore in place on the same run row instead of duplicating it: snapshots the prior score, status, benchmark_rev and outcome count into rescore_history, replaces outcomes[], updates scorer_revision, invalidates cached scores, and recomputes the official score. Opt-in restore_valid restores an invalid run to ok; opt-in align_benchmark_rev aligns an older benchmark_rev to current_version. Allowed for the benchmark owner, an owner of a question linking it, or a runner token minted by either (else RUNNER_TOKEN_FORBIDDEN).";
    const SESSION: SessionUse = SessionUse::None;
    const REQUIRES_AUTH: bool = true;
    async fn call(&self, ctx: &RequestContext, input: RunOf<RescoreRunReq>) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let p = ctx.principal();
        let caller = p.authenticated.then(|| p.subject.clone());
        let token_minter = (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone());
        let named = signed_in_name(ctx);
        remember_caller(&svc, named);
        if let Some(minter) = &token_minter {
            if let Some(run) = svc.db.get_run(input.run_id.trim()).map_err(AppError::internal)? {
                let owned = svc
                    .db
                    .owns_benchmark_or_linking_question(minter, &run.benchmark_id)
                    .map_err(AppError::internal)?;
                if !owned {
                    return Err(runner_rescore_refusal(minter, &run.benchmark_id));
                }
            }
        }
        lift(svc.rescore_run_as(&input.run_id, input.req, caller.as_deref()).await)
    }
}

/// The `RUNNER_TOKEN_FORBIDDEN` refusal for a runner token's `rescore_run` on work its minter does not own.
fn runner_rescore_refusal(minter: &str, benchmark_id: &str) -> AppError {
    AppError::domain(
        emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
        format!(
            "rescore_run is refused for an API token on benchmark {benchmark_id}: a runner token rescores runs only on \
             a benchmark its minter ({minter}) owns or that a question its minter owns links; call rescore_run signed \
             in as the user instead."
        ),
    )
    .with_details(json!({"tool": "rescore_run", "benchmark_id": benchmark_id, "minter": minter}))
    .with_http_status(StatusCode::FORBIDDEN)
}
sync_handler!(write AppendRunOutcomes, "append_run_outcomes", "Stream/append chunked per-test outcomes to a run for 600+ test suites.", OK, RunOf<AppendOutcomesReq>,
    |s, i| s.append_run_outcomes(&i.run_id, &i.req.outcomes));
sync_handler!(QueryRunOutcomes, "query_run_outcomes", "Query individual test/instance outcomes for a run filtered by status, split, or category.", OK, QueryOutcomesIn,
    |s, i| s.query_run_outcomes(&i.run_id, i.status.as_deref(), i.split.as_deref(), i.category.as_deref()));
async_handler!(write CompleteRun, "complete_run", "Mark a running experiment complete and emit run.completed (and benchmark.notable_result if an uncertified theory hits SIGNIFICANT_GAIN).", OK, RunOf<CompleteRunReq>,
    |s, i| s.complete_run_async(&i.run_id, i.req));
sync_handler!(write UpdateRunStatus, "update_run_status", "Mark a run invalid/timeout with reason and cause (instrument_defect, infra_failure, leak, protocol_violation). An instrument defect also requires analysis_ref.", OK, RunOf<UpdateRunStatusReq>,
    |s, i| s.update_run_status(&i.run_id, i.req));
sync_handler!(write SetRunEvidence, "set_run_evidence", "Record where the run's raw evidence was archived.", OK, RunOf<SetRunEvidenceReq>,
    |s, i| s.set_run_evidence(&i.run_id, i.req));

fn map_attribution_err(e: crate::service::AttributionError) -> AppError {
    match e {
        crate::service::AttributionError::BadRequest { code, message, details } => {
            AppError::domain(emcp::ErrorCode::new(code), message)
                .with_details(details)
                .with_http_status(StatusCode::BAD_REQUEST)
        }
        crate::service::AttributionError::Forbidden { code, message, details } => {
            AppError::domain(emcp::ErrorCode::new(code), message)
                .with_details(details)
                .with_http_status(StatusCode::FORBIDDEN)
        }
        crate::service::AttributionError::NotFound(m) => AppError::not_found(m),
        crate::service::AttributionError::Conflict { code, message, details } => {
            AppError::domain(emcp::ErrorCode::new(code), message)
                .with_details(details)
                .with_http_status(StatusCode::CONFLICT)
        }
        crate::service::AttributionError::Internal(err) => AppError::internal(err),
    }
}

/// Lightweight in-place `theory_id` attribution on a single run (`PATCH /api/v1/runs/{run_id}`).
pub struct PatchRun(pub Shared);
impl Handler for PatchRun {
    type Input = RunOf<PatchRunReq>;
    type Output = Value;
    const NAME: &'static str = "patch_run";
    const DESCRIPTION: &'static str = "Attribute an existing non-CONTROL run to a registered theory_id in place without mutating outcomes, scores, or gates. Idempotent if the run already has the same theory_id; rejects CONTROL runs (400), unknown theories (404), question mismatches (400), and conflicting existing theory_id (409 unless force: true). Allowed for the run's submitter, the benchmark owner, or the question owner.";
    const SESSION: SessionUse = SessionUse::None;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: RunOf<PatchRunReq>) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let p = ctx.principal();
        let caller = p.authenticated.then(|| p.subject.clone());
        let is_runner_token = p.authenticated && p.api_token.is_some();
        let named = signed_in_name(ctx);
        tokio::task::spawn_blocking(move || {
            remember_caller(&svc, named);
            svc.attribute_single_run(
                &input.run_id,
                &input.req.theory_id,
                input.req.force,
                caller.as_deref(),
                is_runner_token,
            )
            .map_err(map_attribution_err)
        })
        .await
        .map_err(AppError::internal)?
    }
}

/// Attribute a registered `theory_id` to one run (`run_id`) or a bulk selection of non-CONTROL runs
/// (`question_id` + `arm`, optionally narrowed by `benchmark_id` and `wave`).
pub struct SetRunTheory(pub Shared);
impl Handler for SetRunTheory {
    type Input = SetRunTheoryReq;
    type Output = Value;
    const NAME: &'static str = "set_run_theory";
    const DESCRIPTION: &'static str = "Attribute a registered theory_id to an existing unattributed non-CONTROL run (pass run_id) or to all matching non-CONTROL runs on a question (pass question_id + arm, with optional benchmark_id and wave filters) without mutating outcomes, scores, or gates. Idempotent when already attributed to the same theory_id; rejects CONTROL runs (400), unknown theories (404), question mismatches (400), and conflicting existing theory_id (409 on single run unless force: true; skipped in bulk unless force: true).";
    const SESSION: SessionUse = SessionUse::None;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: SetRunTheoryReq) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let p = ctx.principal();
        let caller = p.authenticated.then(|| p.subject.clone());
        let is_runner_token = p.authenticated && p.api_token.is_some();
        let named = signed_in_name(ctx);
        tokio::task::spawn_blocking(move || {
            remember_caller(&svc, named);
            svc.set_run_theory(input, caller.as_deref(), is_runner_token)
                .map_err(map_attribution_err)
        })
        .await
        .map_err(AppError::internal)?
    }
}

// ---- leaderboard, questions, theories ----

async_handler!(TopTheories, "top_theories", "Return top N theories improving performance for each active benchmark (pure CI90). A theory is ranked only on benchmarks its questions link; question_id narrows to one question and benchmark_id narrows to one benchmark. model narrows to one model; omitted, every model with runs on those benchmarks answers under by_model (no default model). Each benchmark lists, beside top, the theories it left out under excluded with a reason (e.g. needs runs: n_control 1, n_treatment 1).", OK, TopIn,
    |s, i| s.top_theories_filtered(i.model.as_deref(), i.limit, i.only_significant, i.question_id.as_deref(), i.benchmark_id.as_deref(), i.certified_only == Some(true)));
async_handler!(QuestionLeaderboard, "question_leaderboard", "A question's leaderboard on one of its linked benchmarks, ranked by the question owner's metric against the owner's baseline. Every theory and run counts by default; each row carries certified_runs and reproduced_by, and uncertified_controls lists the baseline's uncertified controls. certified_only: true narrows the runs and controls to those the benchmark's owner certified (a certification counts in every question that includes the benchmark). With no baseline configured, every model with runs on the benchmark answers under by_model (no default model).", OK, QuestionLeaderboardIn,
    |s, i| s.question_leaderboard(&i.question_id, &i.benchmark_id, i.certified_only == Some(true)));
sync_handler!(ListQuestions, "list_questions", "List research questions with their linked benchmarks and theories. Hides archived questions by default unless include_archived=true or status=archived is passed.", OK, ListQuestionsIn,
    |s, i| s.list_questions_filtered(i.status.as_deref(), i.include_archived == Some(true)));
sync_handler!(GetQuestion, "get_question", "Read one research question by ID (including archived questions), with its linked benchmarks, theories, baseline, and per-benchmark scoring config. Answers 404 if unknown.", OK, QuestionIdIn,
    |s, i| s.get_question(&i.question_id));

/// Enforces question existence (404) and ownership (403) for single-question lifecycle mutations (`PATCH`/`DELETE`).
fn ensure_question_owner_403(
    svc: &LedgerService,
    question_id: &str,
    caller: Option<&str>,
    what: &str,
) -> AppResult<()> {
    let Some(owner) = svc.db.question_owner(question_id).map_err(AppError::internal)? else {
        return Err(AppError::not_found(format!("unknown question: {question_id}")));
    };
    if let Some(who) = caller
        && owner.as_deref() != Some(who)
    {
        return Err(AppError::domain(
            emcp::ErrorCode::new("NOT_OWNER"),
            format!(
                "{question_id} is owned by {}; only the owner {what}",
                owner.as_deref().unwrap_or("nobody")
            ),
        )
        .with_details(json!({"question_id": question_id, "owner": owner, "caller": who}))
        .with_http_status(StatusCode::FORBIDDEN));
    }
    Ok(())
}

pub struct UpdateQuestion(pub Shared);
impl Handler for UpdateQuestion {
    type Input = QuestionOf<UpdateQuestionReq>;
    type Output = Value;
    const NAME: &'static str = "update_question";
    const DESCRIPTION: &'static str = "Question owner only (403 not_owner; 403 RUNNER_TOKEN_FORBIDDEN for runner tokens): update a question's title, question statement, and/or lifecycle status (open, answered, closed, archived). Answers 404 if unknown.";
    const SESSION: SessionUse = SessionUse::None;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: QuestionOf<UpdateQuestionReq>) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let caller = caller_of(ctx);
        remember_caller(&svc, signed_in_name(ctx));
        let qid = input.question_id.clone();
        let req = input.req;
        tokio::task::spawn_blocking(move || {
            ensure_question_owner_403(&svc, &qid, caller.as_deref(), "may update it")?;
            if req.title.is_none() && req.question.is_none() && req.status.is_none() {
                return Err(AppError::domain(
                    emcp::ErrorCode::new("INVALID_QUESTION_UPDATE"),
                    "provide at least one of title, question, or status",
                )
                .with_http_status(StatusCode::BAD_REQUEST));
            }
            let title = match req.title.as_deref() {
                Some(t) => {
                    let trimmed = t.trim();
                    if trimmed.is_empty() {
                        return Err(AppError::domain(
                            emcp::ErrorCode::new("INVALID_QUESTION_UPDATE"),
                            "title must not be empty",
                        )
                        .with_http_status(StatusCode::BAD_REQUEST));
                    }
                    Some(trimmed.to_string())
                }
                None => None,
            };
            let status = match req.status.as_deref() {
                Some(s) => Some(validate_question_status(s).map_err(|m| {
                    AppError::domain(emcp::ErrorCode::new("INVALID_QUESTION_UPDATE"), m)
                        .with_http_status(StatusCode::BAD_REQUEST)
                })?),
                None => None,
            };
            lift(svc.update_question_fields(&qid, title.as_deref(), req.question.as_deref(), status))
        })
        .await
        .map_err(AppError::internal)?
    }
}

pub struct DeleteQuestion(pub Shared);
impl Handler for DeleteQuestion {
    type Input = DeleteQuestionIn;
    type Output = Value;
    const NAME: &'static str = "delete_question";
    const DESCRIPTION: &'static str = "Question owner only (403 not_owner; 403 RUNNER_TOKEN_FORBIDDEN for runner tokens): permanently delete a question and its plan, papers, and DB links while preserving runs (detached in place with tags.question removed and tags.former_question set), reanalyses, theories (owner_question_id cleared), benchmarks, and remote repos. When runs or reanalyses exist, requires confirm=<question_id> (case-insensitive); otherwise returns 409 DELETE_CONFIRM_REQUIRED with counts and a hint. Records a tombstone so the question_id cannot be reused. Answers 404 if unknown.";
    const SESSION: SessionUse = SessionUse::None;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: DeleteQuestionIn) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let caller = caller_of(ctx);
        remember_caller(&svc, signed_in_name(ctx));
        let qid = input.question_id;
        let confirm = input.confirm;
        tokio::task::spawn_blocking(move || {
            ensure_question_owner_403(&svc, &qid, caller.as_deref(), "may delete it")?;
            match svc
                .db
                .delete_question(&qid, confirm.as_deref(), caller.as_deref())
                .map_err(AppError::internal)?
            {
                crate::db::DeleteQuestionOutcome::NotFound => {
                    Err(AppError::not_found(format!("unknown question: {qid}")))
                }
                crate::db::DeleteQuestionOutcome::ConfirmRequired {
                    run_count,
                    reanalysis_count,
                    theory_count,
                    benchmark_count,
                } => Err(AppError::domain(
                    emcp::ErrorCode::new("DELETE_CONFIRM_REQUIRED"),
                    format!(
                        "deleting {qid} requires confirmation because it has {run_count} run(s) and {reanalysis_count} reanalysis record(s); pass confirm='{qid}' to delete while preserving runs, theories, reanalyses, and benchmarks (or PATCH status='archived')"
                    ),
                )
                .with_details(json!({
                    "question_id": qid,
                    "run_count": run_count,
                    "reanalysis_count": reanalysis_count,
                    "theory_count": theory_count,
                    "benchmark_count": benchmark_count,
                    "hint": format!(
                        "Pass confirm='{qid}' to delete this question while preserving its runs, theories, reanalyses, and benchmarks (or PATCH status='archived')."
                    ),
                }))
                .with_http_status(StatusCode::CONFLICT)),
                crate::db::DeleteQuestionOutcome::ConfirmMismatch {
                    run_count,
                    reanalysis_count,
                    theory_count,
                    benchmark_count,
                } => Err(AppError::domain(
                    emcp::ErrorCode::new("DELETE_CONFIRM_REQUIRED"),
                    format!(
                        "confirm value does not match question_id '{qid}'; pass confirm='{qid}' to delete while preserving runs, theories, reanalyses, and benchmarks (or PATCH status='archived')"
                    ),
                )
                .with_details(json!({
                    "question_id": qid,
                    "run_count": run_count,
                    "reanalysis_count": reanalysis_count,
                    "theory_count": theory_count,
                    "benchmark_count": benchmark_count,
                    "hint": format!(
                        "Pass confirm='{qid}' to delete this question while preserving its runs, theories, reanalyses, and benchmarks (or PATCH status='archived')."
                    ),
                }))
                .with_http_status(StatusCode::CONFLICT)),
                crate::db::DeleteQuestionOutcome::Deleted {
                    detached_run_count,
                    preserved_reanalysis_count,
                    unlinked_theory_count,
                    unlinked_benchmark_count,
                    unlinked_repo_count,
                } => {
                    svc.emit(
                        "question.deleted",
                        &qid,
                        json!({
                            "question_id": qid,
                            "deleted_by": caller,
                            "detached_run_count": detached_run_count,
                            "preserved_reanalysis_count": preserved_reanalysis_count,
                            "unlinked_theory_count": unlinked_theory_count,
                            "unlinked_benchmark_count": unlinked_benchmark_count,
                            "unlinked_repo_count": unlinked_repo_count,
                        }),
                    );
                    svc.emit(
                        "ledger.updated",
                        "",
                        json!({
                            "entity": "question",
                            "id": qid,
                            "deleted": true,
                            "deleted_by": caller,
                            "detached_run_count": detached_run_count,
                            "preserved_reanalysis_count": preserved_reanalysis_count,
                            "unlinked_theory_count": unlinked_theory_count,
                            "unlinked_benchmark_count": unlinked_benchmark_count,
                            "unlinked_repo_count": unlinked_repo_count,
                        }),
                    );
                    Ok(json!({
                        "ok": true,
                        "deleted": true,
                        "question_id": qid,
                        "detached_run_count": detached_run_count,
                        "preserved_reanalysis_count": preserved_reanalysis_count,
                        "unlinked_theory_count": unlinked_theory_count,
                        "unlinked_benchmark_count": unlinked_benchmark_count,
                        "unlinked_repo_count": unlinked_repo_count,
                    }))
                }
            }
        })
        .await
        .map_err(AppError::internal)?
    }
}
async_handler!(QuestionAnswer, "question_answer", "Use this for \"what is the answer to Q4?\", \"which theory leads?\" and \"how strong is the evidence?\". For one question (or every open question when question_id is omitted) it returns the question, the leading theory and the runner-up theories in the Questions view's order with their pooled logit lift (lift: delta, CI90, I², verdict; the same figures as question_pooled_lift and the viewer) and their gated pooled verdict (pooled: Hedges g, CI90, studies, tau2), the control baseline, the benchmarks used and how each is scored, the cells behind the lead (benchmark, model family, n, CI, gated or ungated with ungated_reason) and caveats (needs_runs, ungated_cells, single_study, wide_ci, ...). Report the evidence and every caveat honestly: a lead whose pooled verdict is not ACCEPT, or with caveats, is a candidate, not an established answer. Built from list_questions, question_pooled_lift, theory_rule_advice, get_controls_summary and list_scorers; it computes no statistics of its own.", OK, QuestionAnswerIn,
    |s, i| s.question_answer(i.question_id.as_deref()));
async_handler!(GetQuestionAnswer, "get_question_answer", "The current answer to one research question, mirroring the question_answer MCP tool: leading theory, runners-up, pooled logit lift, gated Hedges g verdict, control baseline, benchmarks, cells, and honest caveats. Returns 404 NOT_FOUND for an unknown question_id.", OK, QuestionIdIn,
    |s, i| s.question_answer(Some(&i.question_id)));

pub struct ShareQuestion(pub Shared);
impl Handler for ShareQuestion {
    type Input = QuestionIdIn;
    type Output = Value;
    const NAME: &'static str = "share_question";
    const DESCRIPTION: &'static str = "Anonymous read-only colleague sharing projection for a research question: canonical URL, OpenGraph metadata, plain-English verdict, lead & evidence (null when no scored data), caveats, and copyable Markdown summary. Returns 404 NOT_FOUND for an unknown question_id.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = false;

    async fn call(&self, _ctx: &RequestContext, input: QuestionIdIn) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let origin = self.0.public_origin().map(String::from);
        let summary = svc.share_question(&input.question_id, origin.as_deref()).await;
        lift(summary.and_then(|s| serde_json::to_value(s).map_err(|e| LedgerError::Internal(e.to_string()))))
    }
}

pub struct ShareTheory(pub Shared);
impl Handler for ShareTheory {
    type Input = ShareTheoryIn;
    type Output = Value;
    const NAME: &'static str = "share_theory";
    const DESCRIPTION: &'static str = "Anonymous read-only colleague sharing projection for a theory (optionally scoped to ?question_id=): canonical URL, OpenGraph metadata, plain-English verdict, lead & evidence (null when no scored data), caveats, and copyable Markdown summary. Returns 404 NOT_FOUND on unknown theory or when ?question_id= is not linked to the theory.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = false;

    async fn call(&self, _ctx: &RequestContext, input: ShareTheoryIn) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let origin = self.0.public_origin().map(String::from);
        let summary = svc
            .share_theory(&input.theory_id, input.question_id.as_deref(), origin.as_deref())
            .await;
        lift(summary.and_then(|s| serde_json::to_value(s).map_err(|e| LedgerError::Internal(e.to_string()))))
    }
}

pub struct ShareQuestionTheory(pub Shared);
impl Handler for ShareQuestionTheory {
    type Input = ShareQuestionTheoryIn;
    type Output = Value;
    const NAME: &'static str = "share_question_theory";
    const DESCRIPTION: &'static str = "Anonymous read-only colleague sharing projection for a theory in the context of a specific linked question. Returns 404 NOT_FOUND on unknown question, unknown theory, or mismatched (question_id, theory_id) pair.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = false;

    async fn call(&self, _ctx: &RequestContext, input: ShareQuestionTheoryIn) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let origin = self.0.public_origin().map(String::from);
        let summary = svc
            .share_theory(&input.theory_id, Some(&input.question_id), origin.as_deref())
            .await;
        lift(summary.and_then(|s| serde_json::to_value(s).map_err(|e| LedgerError::Internal(e.to_string()))))
    }
}
async_handler!(QuestionPooledLift, "question_pooled_lift", "The Questions view's pooled logit lift of every theory of one question, in lead order: per theory the DerSimonian-Laird random-effects pooled lift vs same-model CONTROL (delta, se, CI90, tau2, I², verdict SIGNIFICANT_GAIN / SIGNIFICANT_HARM / NOISE / NEEDS_RUNS) and its studies (benchmark x model on active log_gap_score benchmarks, with weights); lead is the first theory with a pooled lift. question_answer reports the same lead and lift.", OK, QuestionPooledLiftIn,
    |s, i| s.question_pooled_lift(&i.question_id, i.certified_only == Some(true)));
async_handler!(GetTokenUsage, "get_token_usage", "Read-only token usage analytics computed from the run ledger: totals per question (with decided vs inconclusive efficiency), per theory ranked by tokens, per benchmark (with tokens/run and control noise), per model/pool (Hydrogen, Neon, Sonnet, Opus, Codex, Other), and over time (by day and by wave). Supports question, benchmark, model, pool, since, until, and include_invalid filters.", OK, TokenUsageIn,
    |s, i| s.token_usage(&crate::token_usage::TokenUsageQuery {
        question: i.question,
        benchmark: i.benchmark,
        model: i.model,
        pool: i.pool,
        since: i.since,
        until: i.until,
        include_invalid: i.include_invalid,
    }));
pub struct CreateQuestion(pub Shared);
impl Handler for CreateQuestion {
    type Input = CreateQuestionReq;
    type Output = Value;
    const NAME: &'static str = "create_question";
    const DESCRIPTION: &'static str = "Create a research question. The caller owns it; an existing question_id is refused with already_owned, and a previously deleted (tombstoned) question_id is refused with 409 QUESTION_ID_TOMBSTONED.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::CREATED;
    const REQUIRES_AUTH: bool = true;

    fn rest_status(&self, out: &Value) -> StatusCode {
        if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { StatusCode::CREATED }
    }

    async fn call(&self, ctx: &RequestContext, input: CreateQuestionReq) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let caller = caller_of(ctx);
        let named = signed_in_name(ctx);
        tokio::task::spawn_blocking(move || {
            remember_caller(&svc, named);
            let req_id = crate::db::normalize_id_case(input.question_id.trim(), "Q");
            if !req_id.is_empty()
                && let Some(tombstone) = svc
                    .db
                    .get_deleted_question_tombstone(&req_id)
                    .map_err(AppError::internal)?
            {
                return Err(AppError::domain(
                    emcp::ErrorCode::new("QUESTION_ID_TOMBSTONED"),
                    format!(
                        "question_id '{}' was previously deleted on {} and cannot be reused (detached_run_count={}, preserved_reanalysis_count={}); choose a new question_id so historical detached runs and reanalyses remain unambiguous",
                        tombstone.question_id,
                        tombstone.deleted_at,
                        tombstone.detached_run_count,
                        tombstone.preserved_reanalysis_count,
                    ),
                )
                .with_details(json!({
                    "question_id": tombstone.question_id,
                    "deleted_at": tombstone.deleted_at,
                    "deleted_by": tombstone.deleted_by,
                    "detached_run_count": tombstone.detached_run_count,
                    "preserved_reanalysis_count": tombstone.preserved_reanalysis_count,
                    "hint": format!(
                        "Pick a new question_id instead of '{}' so historical detached runs (tags.former_question='{}') and preserved reanalyses never become ambiguous.",
                        tombstone.question_id, tombstone.question_id
                    ),
                }))
                .with_http_status(StatusCode::CONFLICT));
            }
            lift(svc.create_question_as(input, caller.as_deref()))
        })
        .await
        .map_err(AppError::internal)?
    }
}
sync_handler!(write SetQuestionLinks, "set_question_links", "Question owner only (not_owner): replace the question's linked benchmarks and/or theories. Every benchmark must exist (unknown_benchmark).", OK, QuestionOf<SetQuestionLinksReq>,
    |s, c, i| s.set_question_links_as(&i.question_id, i.req, c));
sync_handler!(write ConfigureQuestion, "configure_question", "Question owner only (not_owner): pick the scoring metric one linked benchmark is ranked by for this question (scorer_not_registered unless registered on the benchmark; unknown_benchmark unless linked), and optionally set the baseline {arm, model} and/or lifecycle status (open, answered, closed, archived).", OK, QuestionOf<ConfigureQuestionReq>,
    |s, c, i| s.configure_question(&i.question_id, i.req, c));
sync_handler!(ListTheories, "list_theories", "List all theories with coverage and log counts.", OK, ListTheoriesIn,
    |s, i| s.list_theories_by_owner(i.status.as_deref(), i.owner.as_deref()));
/// Submits a new testing-only theory against a question. A runner token (allow-owned) may submit a theory only
/// against a question its minter owns (else `RUNNER_TOKEN_FORBIDDEN`, 403); overwrite=true and any status other than
/// "testing" are refused. JWT and local callers are unchanged.
pub struct SubmitTheory(pub Shared);
impl Handler for SubmitTheory {
    type Input = SubmitTheoryReq;
    type Output = Value;
    const NAME: &'static str = "submit_theory";
    const DESCRIPTION: &'static str = "Submit a new theory (status 'testing', overwrite=false) against a question (its first link). The caller is recorded as its submitter. A runner token may submit only against a question its minter owns (else RUNNER_TOKEN_FORBIDDEN). An existing theory_id is refused with already_exists, a missing question with unknown_question, and overwrite=true or any status other than 'testing' is refused.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::CREATED;
    const REQUIRES_AUTH: bool = true;
    fn rest_status(&self, out: &Value) -> StatusCode {
        if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { StatusCode::CREATED }
    }
    async fn call(&self, ctx: &RequestContext, input: SubmitTheoryReq) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let p = ctx.principal();
        let caller = p.authenticated.then(|| p.subject.clone());
        let token_minter = (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone());
        let named = signed_in_name(ctx);
        remember_caller(&svc, named);
        if let Some(minter) = &token_minter {
            let qid = crate::db::normalize_id_case(input.question_id.trim(), "Q");
            let owner = svc.db.question_owner(&qid).map_err(AppError::internal)?.flatten();
            if owner.as_deref() != Some(minter.as_str()) {
                return Err(runner_submit_theory_refusal(minter, &qid));
            }
        }
        if !input.name.trim().is_empty() || !input.hypothesis.trim().is_empty() {
            let judge = self.0.clarity_judge();
            if judge.is_active() {
                let rate_key = caller.as_deref().unwrap_or("anonymous");
                if let Err(exceeded) = self.0.clarity_rate_limiter().check_and_record(rate_key) {
                    return Err(clarity_rate_limited_error(&exceeded));
                }
                let qid = crate::db::normalize_id_case(input.question_id.trim(), "Q");
                let question_context = svc
                    .db
                    .get_question(&qid)
                    .ok()
                    .flatten()
                    .and_then(|q| {
                        let title = q.title.trim();
                        let body = q.question.trim();
                        match (title.is_empty(), body.is_empty()) {
                            (false, false) if title != body => {
                                Some(format!("Research question ({qid}): {title} — {body}"))
                            }
                            (false, _) => Some(format!("Research question ({qid}): {title}")),
                            (true, false) => Some(format!("Research question ({qid}): {body}")),
                            (true, true) => None,
                        }
                    });
                let mut clarity_input =
                    crate::clarity::ClarityInput::new(&input.name, &input.hypothesis);
                if let Some(context) = question_context {
                    clarity_input = clarity_input.with_context(context);
                }
                let verdict = judge.evaluate(&clarity_input).await;
                if !verdict.clear {
                    return Err(jargon_rejected_error(&verdict));
                }
            }
        }
        lift(svc.submit_theory_as(input, caller.as_deref()).await)
    }
}

/// Error code returned when `submit_theory` exceeds the per-user clarity-judge rate limit (HTTP 429).
pub const RATE_LIMITED: &str = "RATE_LIMITED";

fn clarity_rate_limited_error(exceeded: &crate::clarity::RateLimitExceeded) -> AppError {
    AppError::domain(
        emcp::ErrorCode::new(RATE_LIMITED),
        format!(
            "Theory submission clarity check rate limit exceeded (limits: {}/min, {}/hour). Retry after {}s.",
            exceeded.limit_per_min, exceeded.limit_per_hour, exceeded.retry_after_secs
        ),
    )
    .with_details(json!({
        "retry_after_secs": exceeded.retry_after_secs,
        "limit_per_min": exceeded.limit_per_min,
        "limit_per_hour": exceeded.limit_per_hour,
    }))
    .with_http_status(StatusCode::TOO_MANY_REQUESTS)
}

/// Error code returned when `submit_theory` is rejected by the clarity/jargon gate (HTTP 422).
pub const JARGON_REJECTED: &str = "JARGON_REJECTED";

fn jargon_rejected_error(verdict: &crate::clarity::ClarityVerdict) -> AppError {
    let guidance = if verdict.rewrite_guidance.trim().is_empty() {
        crate::clarity::DEFAULT_REWRITE_GUIDANCE
    } else {
        verdict.rewrite_guidance.trim()
    };
    let failed = if verdict.failed_checks.is_empty() {
        "clarity".to_string()
    } else {
        verdict.failed_checks.join(", ")
    };
    let scores = verdict.scores.map(|s| {
        json!({
            "self_contained": s.self_contained,
            "free_of_internal_jargon": s.free_of_internal_jargon,
        })
    });
    AppError::domain(
        emcp::ErrorCode::new(JARGON_REJECTED),
        format!(
            "Theory submission rejected by clarity gate (failed checks: {failed}). {guidance}"
        ),
    )
    .with_details(json!({
        "scores": scores,
        "threshold": verdict.threshold,
        "failed_checks": verdict.failed_checks,
        "rewrite_guidance": guidance,
    }))
    .with_http_status(StatusCode::UNPROCESSABLE_ENTITY)
}

/// The `RUNNER_TOKEN_FORBIDDEN` refusal for a runner token's `submit_theory` on a question its minter does not own.
fn runner_submit_theory_refusal(minter: &str, question_id: &str) -> AppError {
    AppError::domain(
        emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
        format!(
            "submit_theory is refused for an API token on question {question_id}: a runner token submits theories \
             only against a question its minter ({minter}) owns; call submit_theory signed in as the user instead."
        ),
    )
    .with_details(json!({"tool": "submit_theory", "question_id": question_id, "minter": minter}))
    .with_http_status(StatusCode::FORBIDDEN)
}
async_handler!(write CreateTheory, "create_theory", "Create or update a theory; status changes are checked by the status rule.", CREATED, CreateTheoryReq,
    |s, c, i| s.create_theory_as(i, c));
sync_handler!(write SetTheoryBenchmarks, "set_theory_benchmarks", "Deprecated no-op: a theory's benchmarks are its questions' benchmark_ids. Returns the derived relevance; link benchmarks on the question instead.", OK, TheoryOf<SetTheoryBenchmarksReq>,
    |s, i| s.set_theory_benchmarks(&i.theory_id, &i.req.benchmark_ids));
async_handler!(CheckTheoryConfidence, "check_theory_confidence", "Check which of a theory's questions' linked active benchmarks have 90% CI confidence vs NOISE / NEEDS_RUNS, overall and per question. model narrows to one model; omitted, every model the theory has runs for answers under by_model (no default model).", OK, TheoryModelIn,
    |s, i| s.check_theory_confidence(&i.theory_id, i.model.as_deref(), i.question_id.as_deref()));
async_handler!(TheoryRuleAdvice, "theory_rule_advice", "Advice only: per (benchmark, model-family) cell verdicts, pooled Hedges-g, and the status the research status rule implies. Cells report attainable_ceiling, headroom and saturated. Saturated cells are excluded from the pool and REJECT/INCONCLUSIVE counts. Rejection requires two powered REJECT cells, a pooled REJECT with two powered contributors, or significant harm in two powered cells. Significant harm requires a mechanism log citing a cell run. Stage exclusions precede cell formation and appear under excluded_stage. Post-cutoff treatments without an interleaved control appear under no_interleaved_control. Historical reuse is flagged reused-control. Cells with invalid runs carry excluded_invalid; a cell whose treatment runs are all invalid is listed as VOIDED. A cell without a covering passed gate has verdict ungated, counts 0/0, and carries n_control_ungated and n_treatment_ungated (its runs before gating), ungated_reason (which gate is missing) and needed_gates (the record_gate scopes that would cover it).", OK, TheoryIdIn,
    |s, i| s.rule_advice(&i.theory_id));
/// Attaches a theory log. A runner token (allow-owned) may attach one only on a theory its minter submitted or that
/// belongs to / is linked by a question its minter owns (else `RUNNER_TOKEN_FORBIDDEN`, 403). JWT and local callers
/// are unchanged.
pub struct AttachTheoryLog(pub Shared);
impl Handler for AttachTheoryLog {
    type Input = TheoryOf<AttachTheoryLogReq>;
    type Output = Value;
    const NAME: &'static str = "attach_theory_log";
    const DESCRIPTION: &'static str = "Attach a timestamped experiment log, autopsy, or decision to a theory. A runner token may attach a log only on a theory its minter submitted or that a question its minter owns links (else RUNNER_TOKEN_FORBIDDEN).";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::CREATED;
    const REQUIRES_AUTH: bool = true;
    fn rest_status(&self, out: &Value) -> StatusCode {
        if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { StatusCode::CREATED }
    }
    async fn call(&self, ctx: &RequestContext, input: TheoryOf<AttachTheoryLogReq>) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let p = ctx.principal();
        let caller = p.authenticated.then(|| p.subject.clone());
        let token_minter = (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone());
        let named = signed_in_name(ctx);
        let r = tokio::task::spawn_blocking(move || -> Result<LedgerResult<Value>, AppError> {
            remember_caller(&svc, named);
            if let Some(minter) = &token_minter {
                let owned = svc
                    .db
                    .owns_theory_or_linking_question(minter, input.theory_id.trim())
                    .map_err(AppError::internal)?;
                if !owned {
                    return Err(runner_theory_log_refusal(minter, &input.theory_id));
                }
            }
            Ok(svc.attach_theory_log_as(&input.theory_id, input.req, caller.as_deref()))
        })
        .await
        .map_err(AppError::internal)??;
        lift(r)
    }
}

/// The `RUNNER_TOKEN_FORBIDDEN` refusal for a runner token's `attach_theory_log` on work its minter does not own.
fn runner_theory_log_refusal(minter: &str, theory_id: &str) -> AppError {
    AppError::domain(
        emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
        format!(
            "attach_theory_log is refused for an API token on theory {theory_id}: a runner token attaches logs only \
             on a theory its minter ({minter}) submitted or that a question its minter owns links; call \
             attach_theory_log signed in as the user instead."
        ),
    )
    .with_details(json!({"tool": "attach_theory_log", "theory_id": theory_id, "minter": minter}))
    .with_http_status(StatusCode::FORBIDDEN)
}
async_handler!(GetTheoryResults, "get_theory_results", "Get full theory details, attached logs, CI90 confidence on its questions' linked active benchmarks, and runs (history; counted_run_ids count). model narrows to one model; omitted, runs of every model are returned, models lists them and confidence answers per model under by_model (no default model).", OK, TheoryModelIn,
    |s, i| s.get_theory_results(&i.theory_id, i.model.as_deref(), i.question_id.as_deref()));

// ---- experiment planner ----

fn runner_plan_refusal(tool: &str, minter: &str, question_id: &str) -> AppError {
    AppError::domain(
        emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
        format!(
            "{tool} is refused for an API token on question {question_id}: a runner token may mutate experiment plans \
             only on a question its minter ({minter}) owns; call {tool} signed in as the user instead."
        ),
    )
    .with_details(json!({"tool": tool, "question_id": question_id, "minter": minter}))
    .with_http_status(StatusCode::FORBIDDEN)
}

macro_rules! plan_owned_handler {
    ($name:ident, $tool:literal, $desc:literal, $status:ident, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        pub struct $name(pub Shared);
        impl Handler for $name {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $tool;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            const REST_SUCCESS_STATUS: StatusCode = StatusCode::$status;
            const REQUIRES_AUTH: bool = true;
            fn rest_status(&self, out: &Value) -> StatusCode {
                if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { StatusCode::$status }
            }
            async fn call(&self, ctx: &RequestContext, $i: $input) -> AppResult<Value> {
                let $s = self.0.svc()?;
                let p = ctx.principal();
                let caller = p.authenticated.then(|| p.subject.clone());
                let token_minter = (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone());
                let named = signed_in_name(ctx);
                let r = tokio::task::spawn_blocking(move || -> Result<crate::models::LedgerResult<Value>, AppError> {
                    remember_caller(&$s, named);
                    if let Some(minter) = &token_minter {
                        let qid = crate::db::normalize_id_case($i.question_id.trim(), "Q");
                        let owner = $s.db.question_owner(&qid).map_err(AppError::internal)?.flatten();
                        if owner.as_deref() != Some(minter.as_str()) {
                            return Err(runner_plan_refusal($tool, minter, &qid));
                        }
                    }
                    let $c = caller.as_deref();
                    Ok($body)
                })
                .await
                .map_err(AppError::internal)??;
                lift(r)
            }
        }
    };
}

macro_rules! plan_owned_async_handler {
    ($name:ident, $tool:literal, $desc:literal, $status:ident, $input:ty, |$s:ident, $c:ident, $i:ident, $via:ident| $body:expr) => {
        pub struct $name(pub Shared);
        impl Handler for $name {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $tool;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            const REST_SUCCESS_STATUS: StatusCode = StatusCode::$status;
            const REQUIRES_AUTH: bool = true;
            fn rest_status(&self, out: &Value) -> StatusCode {
                if out.get("ok") == Some(&Value::Bool(false)) { StatusCode::OK } else { StatusCode::$status }
            }
            async fn call(&self, ctx: &RequestContext, $i: $input) -> AppResult<Value> {
                let $s = self.0.svc()?;
                let p = ctx.principal();
                let caller = p.authenticated.then(|| p.subject.clone());
                let token_minter = (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone());
                let named = signed_in_name(ctx);
                remember_caller(&$s, named);
                if let Some(minter) = &token_minter {
                    let qid = crate::db::normalize_id_case($i.question_id.trim(), "Q");
                    let owner = $s.db.question_owner(&qid).map_err(AppError::internal)?.flatten();
                    if owner.as_deref() != Some(minter.as_str()) {
                        return Err(runner_plan_refusal($tool, minter, &qid));
                    }
                }
                let $c = caller.as_deref();
                let $via = token_minter.is_some();
                lift($body.await)
            }
        }
    };
}

sync_handler!(ReadExperimentPlan, "read_experiment_plan", "Read a question's experiment plan DAG reconciled live against runs and validity gates. Optional wave filter.", OK, ReadPlanIn,
    |s, i| s.read_experiment_plan(&i.question_id, i.wave.as_deref()));
sync_handler!(NextExperimentSteps, "next_experiment_steps", "Return the ready frontier of a question's experiment plan: nodes ready to start, in-progress nodes ready to complete, open blocking decisions, untested theories, missing links, and warnings.", OK, QuestionIdIn,
    |s, i| s.next_experiment_steps(&i.question_id));
plan_owned_handler!(CreateExperimentPlan, "create_experiment_plan", "Create a question's experiment plan from a built-in playbook (standard-research-loop-v1, calibration-only, wave-only) or custom DAG. Pass arm_theories (object mapping arm name -> registered theory_id, e.g. {\"H1\": \"TH-167\"}) to bind wave arms to theories. Pass replace=true to replace an existing plan (adding force=true with override_reason if completed steps exist). Runner tokens allowed on owned questions.", CREATED, QuestionOf<crate::planner::CreatePlanReq>,
    |s, c, i| s.create_experiment_plan(&i.question_id, i.req, c));
plan_owned_handler!(UpdateExperimentStep, "update_experiment_step", "Update an experiment plan step's status (in_progress, blocked, skipped, failed), spec, instructions, or run targets. Runner tokens allowed on owned questions.", OK, PlanNodeOf<crate::planner::UpdateStepReq>,
    |s, c, i| s.update_experiment_step(&i.question_id, &i.node_id, i.req, c));
plan_owned_async_handler!(CompleteExperimentStep, "complete_experiment_step", "Complete an experiment plan step with outcome_note, structured outcome (passed/failed/inconclusive/imported), and optional verified evidence (run_ids, source_run_ids, approval_ref, reason, code_ref, gate_ids, theory_log_ids, benchmark_updates). Checks live run targets, derived calibration band, and guardrails unless force=true with override_reason. Runner tokens allowed on owned questions (runner-closed PREREG steps still require an owner-answered plan_decision before benchmark_updates are authorized).", OK, PlanNodeOf<crate::planner::CompleteStepReq>,
    |s, c, i, via_runner| s.complete_experiment_step_with_auth(&i.question_id, &i.node_id, i.req, c, via_runner));
plan_owned_handler!(AmendExperimentPlan, "amend_experiment_plan", "Amend an active experiment plan: append a new wave sub-playbook, bind arms to registered theories via arm_theories (object mapping arm name -> theory_id, e.g. {\"H1\": \"TH-167\"}), or add nodes, edges, and run targets with an audit reason. Increments plan revision. Runner tokens allowed on owned questions.", OK, QuestionOf<crate::planner::AmendPlanReq>,
    |s, c, i| s.amend_experiment_plan(&i.question_id, i.req, c));
plan_owned_handler!(RaisePlanDecision, "raise_plan_decision", "Open a human decision checkpoint on an experiment plan node, blocking the node until answered. Runner tokens allowed on owned questions.", CREATED, QuestionOf<crate::planner::RaiseDecisionReq>,
    |s, c, i| s.raise_plan_decision(&i.question_id, i.req, c));
sync_handler!(write AnswerPlanDecision, "answer_plan_decision", "Question owner (JWT session only, not runner tokens): answer an open plan decision checkpoint, unblocking the node and emitting plan.decision_answered.", OK, PlanDecisionOf<crate::planner::AnswerDecisionReq>,
    |s, c, i| s.answer_plan_decision(&i.question_id, &i.decision_id, i.req, c));

// ---- collaboration: discovery, Forgejo paper dump, notable results & contributor attribution ----

async_handler!(SearchQuestions, "search_questions", "Search open research questions, linked benchmarks, and theories by topic or keywords before starting duplicate research.", OK, crate::collab::SearchQuestionsReq,
    |s, i| s.search_questions(i.query.as_deref()));
async_handler!(GetQuestionRepo, "get_question_repo", "Return the public Forgejo repository metadata for a question (auto-initializing default repo metadata if not yet created): repo_url, sso_provider, paper_count, indexed_at, branches, and fork-aware metadata (forks, fork_files, fork_papers_count).", OK, QuestionIdIn,
    |s, i| s.get_question_repo(&i.question_id));
async_handler!(SearchQuestionPapers, "search_question_papers", "Search a question's Forgejo paper dump and unmerged Forgejo forks in hybrid (BM25/TF-IDF keyword) or genealogy (BFS citation walk from seed_paper_ids) mode, tagging main vs fork provenance and showing linked_theory_id.", OK, crate::collab::SearchPapersReq,
    |s, i| s.search_question_papers(&i));
async_handler!(FetchPaper, "fetch_paper", "Fetch full paper metadata, summary, methods, full text, provenance (main or fork), and citation graph (cites / cited_by) from a question's Forgejo paper dump or its unmerged forks.", OK, crate::collab::FetchPaperReq,
    |s, i| s.fetch_paper(&i.question_id, &i.paper_id));
async_handler!(write AddPapersToDump, "add_papers_to_dump", "Add papers to a question's Forgejo paper dump with paper_id deduplication, updating indexed_at and commit_sha.", CREATED, QuestionOf<crate::collab::AddPapersReq>,
    |s, c, i| s.add_papers_to_dump(&i.question_id, i.req, c));
async_handler!(ListNotableResults, "list_notable_results", "List uncertified SIGNIFICANT_GAIN theories (Notable Results) on active benchmarks; owned_only=true filters to benchmarks owned by the caller.", OK, crate::collab::ListNotableResultsReq,
    |s, c, i| s.list_notable_results(&i, c));
async_handler!(ContributorLeaderboard, "contributor_leaderboard", "Rank contributors on a question by certified_wins, winning_theories_owned, reproductions_contributed, and runs_submitted.", OK, QuestionIdIn,
    |s, i| s.contributor_leaderboard(&i.question_id));

// ---- Forgejo per-user push token provisioning ----

fn claim_str(claims: &Value, key: &str) -> Option<String> {
    claims
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

async fn resolve_forgejo_caller(
    ctx: &RequestContext,
    svc: &std::sync::Arc<LedgerService>,
    tool_name: &str,
) -> AppResult<crate::forgejo_push::CallerIdentity> {
    let p = ctx.principal();
    if !p.authenticated {
        return Err(AppError::domain(
            emcp::ErrorCode::new("UNAUTHENTICATED"),
            format!("{tool_name} requires an authenticated caller (OAuth JWT or Theorycraft API token)"),
        )
        .with_http_status(StatusCode::UNAUTHORIZED));
    }

    let named = signed_in_name(ctx);
    let subject = p.subject.trim().to_string();
    let live_oidc_sub = claim_str(&p.claims, "sub");
    let live_email = claim_str(&p.claims, "email");
    let live_email_verified = p.claims.get("email_verified").and_then(Value::as_bool);

    let s2 = svc.clone();
    let subj_for_db = subject.clone();
    let persisted = tokio::task::spawn_blocking(move || -> Result<Option<crate::db::UserIdentityRecord>, AppError> {
        remember_caller(&s2, named);
        s2.db.user_identity(&subj_for_db).map_err(AppError::internal)
    })
    .await
    .map_err(AppError::internal)??;

    let oidc_sub = live_oidc_sub.or_else(|| persisted.as_ref().and_then(|u| u.oidc_sub.clone()));
    let (email, email_verified) = if let Some(e) = live_email {
        (Some(e), live_email_verified.unwrap_or(false))
    } else if let Some(u) = persisted.as_ref() {
        (u.email.clone(), u.email_verified)
    } else {
        (None, false)
    };

    Ok(crate::forgejo_push::CallerIdentity {
        subject,
        oidc_sub,
        email,
        email_verified,
    })
}

fn map_forgejo_err(e: crate::forgejo_push::ForgejoPushError) -> AppError {
    match e {
        crate::forgejo_push::ForgejoPushError::NotConfigured(m) => AppError::unavailable(m),
        crate::forgejo_push::ForgejoPushError::InvalidIdentity(m)
        | crate::forgejo_push::ForgejoPushError::InvalidInput(m) => {
            AppError::domain(emcp::ErrorCode::new("INVALID_INPUT"), m)
                .with_http_status(StatusCode::BAD_REQUEST)
        }
        crate::forgejo_push::ForgejoPushError::AccountNotLinked(m) => {
            AppError::domain(emcp::ErrorCode::new("FORGEJO_ACCOUNT_NOT_LINKED"), m)
                .with_http_status(StatusCode::UNPROCESSABLE_ENTITY)
        }
        crate::forgejo_push::ForgejoPushError::Forbidden(m) => {
            AppError::domain(emcp::ErrorCode::new("FORBIDDEN"), m)
                .with_http_status(StatusCode::FORBIDDEN)
        }
        crate::forgejo_push::ForgejoPushError::NotFound(m) => AppError::not_found(m),
        crate::forgejo_push::ForgejoPushError::Conflict(m) => {
            AppError::domain(emcp::ErrorCode::new("CONFLICT"), m)
                .with_http_status(StatusCode::CONFLICT)
        }
        crate::forgejo_push::ForgejoPushError::UpstreamTimeout { step, message } => {
            AppError::unavailable(message).with_details(json!({ "step": step, "reason": "timeout" }))
        }
        crate::forgejo_push::ForgejoPushError::UpstreamStep { step, message } => {
            AppError::unavailable(message).with_details(json!({ "step": step, "reason": "upstream_error" }))
        }
        crate::forgejo_push::ForgejoPushError::Upstream(m) => {
            AppError::internal(crate::models::LedgerError::Internal(m))
        }
    }
}

/// Collects all Forgejo question & benchmark repositories owned by `subject` (or personal repos matching
/// `forgejo_username` when unowned in the ledger), deduplicated by lowercase `owner/repo`.
async fn collect_owned_forgejo_repos(
    svc: &std::sync::Arc<LedgerService>,
    subject: &str,
    forgejo_username: &str,
    cfg: &crate::forgejo_push::ForgejoPushConfig,
) -> AppResult<Vec<crate::forgejo_push::OwnedRepoTarget>> {
    let s2 = svc.clone();
    let (questions, benchmarks) = tokio::task::spawn_blocking(move || {
        let qs = s2.db.question_repos_with_owners().map_err(AppError::internal)?;
        let bs = s2.db.benchmark_repos_with_owners().map_err(AppError::internal)?;
        Ok::<_, AppError>((qs, bs))
    })
    .await
    .map_err(AppError::internal)??;

    let forgejo_host = cfg.host();
    let mut seen = std::collections::BTreeSet::<String>::new();
    let mut targets = Vec::new();

    for (qid, owner_opt, repo_url_opt) in questions {
        let (repo_owner, repo_name) = match repo_url_opt.as_deref() {
            Some(url) => match crate::forgejo_push::parse_forgejo_repo_url(url, &forgejo_host) {
                Some(pair) => pair,
                None => continue,
            },
            None => (cfg.org.clone(), qid.clone()),
        };
        let is_owner = owner_opt.as_deref() == Some(subject)
            || (owner_opt.is_none() && repo_owner.eq_ignore_ascii_case(forgejo_username));
        if !is_owner {
            continue;
        }
        let key = format!("{}/{}", repo_owner.to_ascii_lowercase(), repo_name.to_ascii_lowercase());
        if seen.insert(key) {
            targets.push(crate::forgejo_push::OwnedRepoTarget {
                owner: repo_owner,
                repo: repo_name,
                repo_kind: "question".to_string(),
                entity_id: qid,
            });
        }
    }

    for (bid, owner_opt, github_repo) in benchmarks {
        let Some((repo_owner, repo_name)) = crate::forgejo_push::parse_forgejo_repo_url(&github_repo, &forgejo_host) else {
            continue;
        };
        let is_owner = owner_opt.as_deref() == Some(subject)
            || (owner_opt.is_none() && repo_owner.eq_ignore_ascii_case(forgejo_username));
        if !is_owner {
            continue;
        }
        let key = format!("{}/{}", repo_owner.to_ascii_lowercase(), repo_name.to_ascii_lowercase());
        if seen.insert(key) {
            targets.push(crate::forgejo_push::OwnedRepoTarget {
                owner: repo_owner,
                repo: repo_name,
                repo_kind: "benchmark".to_string(),
                entity_id: bid,
            });
        }
    }

    Ok(targets)
}

/// Strictly verifies that `subject` (with Forgejo login `forgejo_username`) owns `{target_owner}/{target_repo}`
/// via a question or benchmark in the ledger, or as a personal Forgejo repo not owned by another ledger user.
async fn verify_forgejo_repo_ownership(
    svc: &std::sync::Arc<LedgerService>,
    subject: &str,
    forgejo_username: &str,
    cfg: &crate::forgejo_push::ForgejoPushConfig,
    target_owner: &str,
    target_repo: &str,
) -> AppResult<()> {
    let s2 = svc.clone();
    let (questions, benchmarks) = tokio::task::spawn_blocking(move || {
        let qs = s2.db.question_repos_with_owners().map_err(AppError::internal)?;
        let bs = s2.db.benchmark_repos_with_owners().map_err(AppError::internal)?;
        Ok::<_, AppError>((qs, bs))
    })
    .await
    .map_err(AppError::internal)??;

    let forgejo_host = cfg.host();
    let mut matched_entity = false;
    let mut owned_by_caller = false;

    for (qid, owner_opt, repo_url_opt) in questions {
        let (repo_owner, repo_name) = match repo_url_opt.as_deref() {
            Some(url) => match crate::forgejo_push::parse_forgejo_repo_url(url, &forgejo_host) {
                Some(pair) => pair,
                None => continue,
            },
            None => (cfg.org.clone(), qid.clone()),
        };
        if repo_owner.eq_ignore_ascii_case(target_owner) && repo_name.eq_ignore_ascii_case(target_repo) {
            matched_entity = true;
            if owner_opt.as_deref() == Some(subject) {
                owned_by_caller = true;
            }
        }
    }

    for (_bid, owner_opt, github_repo) in benchmarks {
        let Some((repo_owner, repo_name)) = crate::forgejo_push::parse_forgejo_repo_url(&github_repo, &forgejo_host) else {
            continue;
        };
        if repo_owner.eq_ignore_ascii_case(target_owner) && repo_name.eq_ignore_ascii_case(target_repo) {
            matched_entity = true;
            if owner_opt.as_deref() == Some(subject) {
                owned_by_caller = true;
            }
        }
    }

    if owned_by_caller || (!matched_entity && target_owner.eq_ignore_ascii_case(forgejo_username)) {
        return Ok(());
    }

    Err(AppError::domain(
        emcp::ErrorCode::new("FORBIDDEN"),
        format!("only the owner of {target_owner}/{target_repo} may merge pull requests"),
    )
    .with_http_status(StatusCode::FORBIDDEN))
}

/// Provisions the caller's Forgejo user and personal fork `<username>/research` (never granting write access
/// to upstream `theorycraft/research`) and returns a short-lived `write:repository` push token.
pub struct ForgejoPushToken(pub Shared);
impl Handler for ForgejoPushToken {
    type Input = crate::forgejo_push::ForgejoPushTokenReq;
    type Output = crate::forgejo_push::ForgejoPushTokenResp;
    const NAME: &'static str = "forgejo_push_token";
    const DESCRIPTION: &'static str = "Provision the authenticated caller's Forgejo account and personal fork (<username>/<upstream_repo>, defaulting to theorycraft/research), revoke any previous push token, and mint a short-lived write:repository push token. Accepts optional upstream_repo (\"<owner>/<repo>\" or bare \"<repo>\"). Requires an interactive signed-in OAuth session (API/runner tokens are refused with RUNNER_TOKEN_FORBIDDEN); fails closed if unauthenticated. Never grants write access to upstream repositories.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: Self::Input) -> AppResult<Self::Output> {
        let svc = self.0.svc()?;
        let caller = resolve_forgejo_caller(ctx, &svc, Self::NAME).await?;

        let cfg = crate::forgejo_push::ForgejoPushConfig::from_env().map_err(map_forgejo_err)?;
        let provisioner = crate::forgejo_push::ForgejoPushProvisioner::new(cfg).map_err(map_forgejo_err)?;

        provisioner.mint_push_token(&caller, &input).await.map_err(map_forgejo_err)
    }
}

/// Lists open Forgejo pull requests awaiting review across question and benchmark repos owned by the authenticated caller.
pub struct ListRepoPullRequests(pub Shared);
impl Handler for ListRepoPullRequests {
    type Input = crate::forgejo_push::ListRepoPullRequestsReq;
    type Output = crate::forgejo_push::ListRepoPullRequestsResp;
    const NAME: &'static str = "list_repo_pull_requests";
    const DESCRIPTION: &'static str = "List open Forgejo pull requests awaiting review across question and benchmark repositories owned by the authenticated caller. Excludes draft PRs by default (from both pull_requests and count) unless include_drafts=true is passed; accepts optional repo filter (\"<owner>/<repo>\" or bare \"<repo>\").";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: Self::Input) -> AppResult<Self::Output> {
        let svc = self.0.svc()?;
        let caller = resolve_forgejo_caller(ctx, &svc, Self::NAME).await?;

        let cfg = crate::forgejo_push::ForgejoPushConfig::from_env().map_err(map_forgejo_err)?;
        let repo_filter = match input.repo.as_deref() {
            Some(r) => {
                let (fo, fr, _) = crate::forgejo_push::parse_upstream_repo(Some(r), &cfg.org, &cfg.repo)
                    .map_err(map_forgejo_err)?;
                Some((fo, fr))
            }
            None => None,
        };
        let provisioner = crate::forgejo_push::ForgejoPushProvisioner::new(cfg).map_err(map_forgejo_err)?;
        let username = provisioner.resolve_existing_username(&caller).await.map_err(map_forgejo_err)?;

        let mut targets = collect_owned_forgejo_repos(&svc, &caller.subject, &username, provisioner.config()).await?;
        if let Some((fo, fr)) = repo_filter {
            targets.retain(|t| t.owner.eq_ignore_ascii_case(&fo) && t.repo.eq_ignore_ascii_case(&fr));
        }
        let include_drafts = input.include_drafts.unwrap_or(false);
        provisioner
            .list_open_pull_requests(&username, &targets, include_drafts)
            .await
            .map_err(map_forgejo_err)
    }
}

/// Fetches PR metadata and changed files for a Forgejo pull request so an owner's agent can inspect it before merging.
pub struct GetPullRequest(pub Shared);
impl Handler for GetPullRequest {
    type Input = crate::forgejo_push::GetPullRequestReq;
    type Output = crate::forgejo_push::PullRequestDetailResp;
    const NAME: &'static str = "get_pull_request";
    const DESCRIPTION: &'static str = "Fetch Forgejo pull request metadata (title, body, author, state, draft, mergeable, head/base branches, additions, deletions, changed_files) and the changed file list for {owner}/{repo}#{number}. Requires an authenticated caller.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: Self::Input) -> AppResult<Self::Output> {
        let svc = self.0.svc()?;
        let _caller = resolve_forgejo_caller(ctx, &svc, Self::NAME).await?;

        let cfg = crate::forgejo_push::ForgejoPushConfig::from_env().map_err(map_forgejo_err)?;
        let provisioner = crate::forgejo_push::ForgejoPushProvisioner::new(cfg).map_err(map_forgejo_err)?;
        provisioner.get_pull_request(&input).await.map_err(map_forgejo_err)
    }
}

/// Owner-gated merge of a Forgejo pull request via `Sudo` as the authenticated owner.
pub struct MergePullRequest(pub Shared);
impl Handler for MergePullRequest {
    type Input = crate::forgejo_push::MergePullRequestReq;
    type Output = crate::forgejo_push::MergePullRequestResp;
    const NAME: &'static str = "merge_pull_request";
    const DESCRIPTION: &'static str = "Merge a Forgejo pull request ({owner}/{repo}#{number}) on behalf of the authenticated repository owner via Forgejo Sudo. Strictly gated to the owner of the question or benchmark repository (403 FORBIDDEN otherwise). Supports method ('merge' | 'squash' | 'rebase', default 'merge') and optional delete_branch_after_merge. IMPORTANT: merging a PR does NOT certify any runs — certification is a separate ledger flag set via certify_run.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: Self::Input) -> AppResult<Self::Output> {
        let svc = self.0.svc()?;
        let caller = resolve_forgejo_caller(ctx, &svc, Self::NAME).await?;

        // Validate repo/number/method before checking Forgejo or creating any user.
        let (owner, repo) =
            crate::forgejo_push::validate_repo_owner_name(&input.owner, &input.repo).map_err(map_forgejo_err)?;
        if input.number == 0 {
            return Err(map_forgejo_err(crate::forgejo_push::ForgejoPushError::InvalidInput(
                "pull request number must be >= 1".into(),
            )));
        }
        let method = input.method.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("merge");
        if !matches!(method, "merge" | "squash" | "rebase") {
            return Err(map_forgejo_err(crate::forgejo_push::ForgejoPushError::InvalidInput(format!(
                "invalid merge method {method:?}: expected one of \"merge\", \"squash\", \"rebase\""
            ))));
        }

        let cfg = crate::forgejo_push::ForgejoPushConfig::from_env().map_err(map_forgejo_err)?;
        let provisioner = crate::forgejo_push::ForgejoPushProvisioner::new(cfg).map_err(map_forgejo_err)?;

        // Resolve existing username without side effects, then enforce strict owner gate.
        let existing_username = provisioner.resolve_existing_username(&caller).await.map_err(map_forgejo_err)?;
        verify_forgejo_repo_ownership(&svc, &caller.subject, &existing_username, provisioner.config(), &owner, &repo).await?;

        // Owner confirmed: merge PR under the linked Forgejo user.
        provisioner.merge_pull_request(&existing_username, &input).await.map_err(map_forgejo_err)
    }
}

/// Lists issues on the Theorycraft Forgejo issue tracker (public read; useful for duplicate checks before filing).
pub struct ListIssues(pub Shared);
impl Handler for ListIssues {
    type Input = crate::forgejo_push::ListIssuesReq;
    type Output = crate::forgejo_push::ListIssuesResp;
    const NAME: &'static str = "list_issues";
    const DESCRIPTION: &'static str = "Search and list issues on the public Theorycraft Forgejo issue tracker (default theorycraft/theorycraft, configurable via THEORYCRAFT_FORGEJO_ISSUES_REPO). Public read — use before report_issue to check for duplicates. Accepts optional q search query, state ('open' | 'closed' | 'all', default 'open'), and limit (1..=50, default 20).";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::OK;
    const REQUIRES_AUTH: bool = false;

    async fn call(&self, _ctx: &RequestContext, input: Self::Input) -> AppResult<Self::Output> {
        let cfg = crate::forgejo_push::ForgejoPushConfig::from_env_optional_admin().map_err(map_forgejo_err)?;
        let (owner, repo) = crate::forgejo_push::issues_repo_from_env(&cfg.org).map_err(map_forgejo_err)?;
        let provisioner = crate::forgejo_push::ForgejoPushProvisioner::new(cfg).map_err(map_forgejo_err)?;
        provisioner.list_issues(&owner, &repo, &input).await.map_err(map_forgejo_err)
    }
}

/// Files an issue on the Theorycraft Forgejo issue tracker under the authenticated caller's linked Forgejo identity.
pub struct ReportIssue(pub Shared);
impl Handler for ReportIssue {
    type Input = crate::forgejo_push::ReportIssueReq;
    type Output = crate::forgejo_push::ReportIssueResp;
    const NAME: &'static str = "report_issue";
    const DESCRIPTION: &'static str = "File a bug report or feature request on the Theorycraft Forgejo issue tracker (default theorycraft/theorycraft) under the authenticated caller's linked Forgejo account via Sudo. Requires a signed-in caller (OAuth JWT; runner tokens are refused) linked to a Forgejo account (422 FORGEJO_ACCOUNT_NOT_LINKED otherwise). Appends a safe diagnostics footer and redacts any accidentally included tokens; never include credentials in title or body. Check list_issues first to avoid duplicates.";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = StatusCode::CREATED;
    const REQUIRES_AUTH: bool = true;

    async fn call(&self, ctx: &RequestContext, input: Self::Input) -> AppResult<Self::Output> {
        let svc = self.0.svc()?;
        let caller = resolve_forgejo_caller(ctx, &svc, Self::NAME).await?;

        if input.title.trim().is_empty() {
            return Err(map_forgejo_err(crate::forgejo_push::ForgejoPushError::InvalidInput(
                "issue title must not be empty".into(),
            )));
        }
        if input.body.trim().is_empty() {
            return Err(map_forgejo_err(crate::forgejo_push::ForgejoPushError::InvalidInput(
                "issue body must not be empty".into(),
            )));
        }

        let cfg = crate::forgejo_push::ForgejoPushConfig::from_env().map_err(map_forgejo_err)?;
        let (owner, repo) = crate::forgejo_push::issues_repo_from_env(&cfg.org).map_err(map_forgejo_err)?;
        let provisioner = crate::forgejo_push::ForgejoPushProvisioner::new(cfg).map_err(map_forgejo_err)?;
        let total_timeout = crate::forgejo_push::report_issue_timeout_from_env();

        provisioner
            .report_issue_for_caller(&caller, &owner, &repo, &input, total_timeout)
            .await
            .map_err(map_forgejo_err)
    }
}

async_handler!(write RecordReanalysis, "record_reanalysis", "Record a retrospective re-analysis of existing runs on a question (RA-001, RA-002, ...). Verifies code_ref {repo, commit, path?} on its code host via the same check as submit_run and requires every source_run_id to exist in runs. Allowed for signed-in users and runner tokens (additive-only). Strictly isolated from controlled-wave verdicts, leaderboards, and pooled lift.", CREATED, QuestionOf<RecordReanalysisReq>,
    |s, c, i| s.record_reanalysis_as(&i.question_id, i.req, c));
sync_handler!(ListReanalyses, "list_reanalyses", "List retrospective re-analyses recorded on a question, ordered newest-first (public read). Includes source_run_ids, resolved code_ref.url, cost_usd, submitted_by, and created_at.", OK, QuestionIdIn,
    |s, i| s.list_reanalyses(&i.question_id));

// ---- skills ----

pub struct GetSkill;
impl Handler for GetSkill {
    type Input = GetSkillIn;
    type Output = Value;
    const NAME: &'static str = "get_skill";
    const DESCRIPTION: &'static str = "Load a progressive operational skill document (integrate-runner, build-scorer, configure-benchmark, submitting-runs, question, benchmark-calibration, collaborate or issue).";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, _ctx: &RequestContext, i: GetSkillIn) -> AppResult<Value> {
        let (summary, body) = get_skill_body(&i.name).ok_or_else(|| AppError::not_found(format!("unknown skill: {}", i.name)))?;
        Ok(json!({"name": i.name, "uri": format!("skill://{}/SKILL.md", i.name), "summary": summary, "body": body}))
    }
}

/// The route index: the OpenAPI 3.1 document of every REST route, generated at registration (routes.rs).
pub struct OpenApi(pub Shared);
impl Handler for OpenApi {
    type Input = Empty;
    type Output = Value;
    const NAME: &'static str = "openapi";
    const DESCRIPTION: &'static str = "The route index: an OpenAPI 3.1 document of every REST route this ledger serves, generated from its router, each operation naming its MCP tool (x-mcp-tool). Read it instead of guessing a path.";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, _ctx: &RequestContext, _i: Empty) -> AppResult<Value> {
        Ok(self.0.openapi())
    }
}

/// Registers every handler on the builder: the REST path and verb for each, and an MCP tool for every read
/// (including question_pooled_lift and compare_benchmarks; also health, list_questions, list_scorers, get_run, list_gates, theory_rule_advice, get_controls_by_model) and
/// the 19 that were tools before plus the multi-user ones (create_question, create_benchmark, set_question_links,
/// configure_question, submit_theory, submit_run, certify_run, question_leaderboard, whoami). The create routes answer 201 for an applied result and 200 for a refusal (`rest_status`).
/// Every mutating call is a `write` (`REQUIRES_AUTH`): with auth on (`auth.mode: optional`) an anonymous caller gets
/// 401 and the protected-resource challenge on its REST route and MCP tool; reads, whoami, tools/list, SSE and the
/// static UI stay open. With auth off the flag is a no-op.
/// set_delta_min (PATCH .../delta-min) and set_inference_engine (PATCH .../inference-engine) are tools too: a
/// signed-in owner MCP client needs them without pulling a raw token for REST; one handler, the same owner check,
/// on both (never open to runner tokens).
/// REST-only by decision: the writes create_theory (submit_theory is the tool), update_run_status, set_run_evidence,
/// set_measurement_class and set_control_type (benchmark settings corrected
/// from the viewer or a REST call, not part of an agent's research loop; create_benchmark already takes
/// measurement_class and control_type), and try_scorer (a scorer-author dev aid that runs a plugin
/// subprocess on caller-supplied input; score_runs already previews a scorer over MCP). The events SSE stream stays a
/// hand route.
pub fn register(b: emcp::AppBuilder, sh: &Shared) -> (emcp::AppBuilder, Vec<&'static str>) {
    let s = || sh.clone();
    let b = Reg { b, writes: Vec::new(), routes: Vec::new() }.both(Health(s()), Method::GET, "/api/v1/health")
        .both(Whoami(s()), Method::GET, "/api/v1/whoami")
        .both(StatusGuard(s()), Method::GET, "/api/v1/health/status-guard")
        // benchmarks
        .both(ListBenchmarks(s()), Method::GET, "/api/v1/benchmarks")
        .both(GetBenchmark(s()), Method::GET, "/api/v1/benchmarks/{benchmark_id}")
        .both(CreateBenchmark(s()), Method::POST, "/api/v1/benchmarks")
        .both(SetBenchmarkStatus(s()), Method::PATCH, "/api/v1/benchmarks/{benchmark_id}/status")
        .both(CreateBenchmarkVersion(s()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/versions")
        .both(ListRerunCandidates(s()), Method::GET, "/api/v1/benchmarks/{benchmark_id}/rerun-candidates")
        .both(RegisterScorer(s()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/scorers")
        .both(ScoreRuns(s()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/score")
        .both(SetOfficialScorer(s()), Method::PATCH, "/api/v1/benchmarks/{benchmark_id}/official-scorer")
        .both(SetBenchmarkDeltaMin(s()), Method::PATCH, "/api/v1/benchmarks/{benchmark_id}/delta-min")
        .rest(SetMeasurementClass(s()), Method::PATCH, "/api/v1/benchmarks/{benchmark_id}/class")
        .both(SetInferenceEngine(s()), Method::PATCH, "/api/v1/benchmarks/{benchmark_id}/inference-engine")
        .rest(SetControlType(s()), Method::PATCH, "/api/v1/benchmarks/{benchmark_id}/control-type")
        .both(GetControlsSummary(s()), Method::GET, "/api/v1/benchmarks/{benchmark_id}/controls")
        .both(CompareBenchmarks(s()), Method::GET, "/api/v1/benchmarks/compare")
        .both(GetControlsByModel(s()), Method::GET, "/api/v1/controls")
        .both(ListScorers(s()), Method::GET, "/api/v1/scorers")
        .rest(TryScorer(s()), Method::POST, "/api/v1/scorers/{scorer_id}/try")
        // runs
        .both(GetRun(s()), Method::GET, "/api/v1/runs/{run_id}")
        .both(ListRuns(s()), Method::GET, "/api/v1/runs")
        .both(RecordGate(s()), Method::POST, "/api/v1/gates")
        .both(ListGates(s()), Method::GET, "/api/v1/gates")
        .both(RecordRun(s()), Method::POST, "/api/v1/runs")
        .both(SubmitRun(s()), Method::POST, "/api/v1/runs/submit")
        .both(CertifyRun(s()), Method::POST, "/api/v1/runs/{run_id}/certify")
        .both(InvalidateRuns(s()), Method::POST, "/api/v1/runs/invalidate")
        .both(RescoreRun(s()), Method::POST, "/api/v1/runs/{run_id}/rescore")
        .both(QueryRunOutcomes(s()), Method::GET, "/api/v1/runs/{run_id}/outcomes")
        .both(AppendRunOutcomes(s()), Method::POST, "/api/v1/runs/{run_id}/outcomes")
        .both(CompleteRun(s()), Method::PATCH, "/api/v1/runs/{run_id}/complete")
        .rest(UpdateRunStatus(s()), Method::PATCH, "/api/v1/runs/{run_id}/status")
        .rest(SetRunEvidence(s()), Method::PATCH, "/api/v1/runs/{run_id}/evidence")
        .rest(PatchRun(s()), Method::PATCH, "/api/v1/runs/{run_id}")
        .both(SetRunTheory(s()), Method::POST, "/api/v1/runs/attribute-theory")
        // leaderboard, questions, theories
        .both(TopTheories(s()), Method::GET, "/api/v1/leaderboard/top")
        .both(QuestionLeaderboard(s()), Method::GET, "/api/v1/questions/{question_id}/leaderboard")
        .both(ListQuestions(s()), Method::GET, "/api/v1/questions")
        .both(SearchQuestions(s()), Method::GET, "/api/v1/questions/search")
        .both(QuestionAnswer(s()), Method::GET, "/api/v1/questions/answer")
        .rest(GetQuestionAnswer(s()), Method::GET, "/api/v1/questions/{question_id}/answer")
        .rest(ShareQuestion(s()), Method::GET, "/api/v1/share/questions/{question_id}")
        .rest(ShareTheory(s()), Method::GET, "/api/v1/share/theories/{theory_id}")
        .rest(ShareQuestionTheory(s()), Method::GET, "/api/v1/share/questions/{question_id}/theories/{theory_id}")
        .both(GetQuestion(s()), Method::GET, "/api/v1/questions/{question_id}")
        .both(UpdateQuestion(s()), Method::PATCH, "/api/v1/questions/{question_id}")
        .both(DeleteQuestion(s()), Method::DELETE, "/api/v1/questions/{question_id}")
        .both(QuestionPooledLift(s()), Method::GET, "/api/v1/questions/{question_id}/pooled-lift")
        .both(GetQuestionRepo(s()), Method::GET, "/api/v1/questions/{question_id}/repo")
        .both(SearchQuestionPapers(s()), Method::GET, "/api/v1/questions/{question_id}/papers/search")
        .both(FetchPaper(s()), Method::GET, "/api/v1/questions/{question_id}/papers/{paper_id}")
        .both(AddPapersToDump(s()), Method::POST, "/api/v1/questions/{question_id}/papers")
        .both(ListNotableResults(s()), Method::GET, "/api/v1/notable-results")
        .both(ContributorLeaderboard(s()), Method::GET, "/api/v1/contributors/leaderboard")
        .both(CreateQuestion(s()), Method::POST, "/api/v1/questions")
        .both(SetQuestionLinks(s()), Method::PUT, "/api/v1/questions/{question_id}/links")
        .both(ConfigureQuestion(s()), Method::PUT, "/api/v1/questions/{question_id}/config")
        .both(ListReanalyses(s()), Method::GET, "/api/v1/questions/{question_id}/reanalyses")
        .both(RecordReanalysis(s()), Method::POST, "/api/v1/questions/{question_id}/reanalyses")
        // experiment planner
        .both(CreateExperimentPlan(s()), Method::POST, "/api/v1/questions/{question_id}/plan")
        .both(ReadExperimentPlan(s()), Method::GET, "/api/v1/questions/{question_id}/plan")
        .both(NextExperimentSteps(s()), Method::GET, "/api/v1/questions/{question_id}/plan/next")
        .both(UpdateExperimentStep(s()), Method::PATCH, "/api/v1/questions/{question_id}/plan/nodes/{node_id}")
        .both(CompleteExperimentStep(s()), Method::POST, "/api/v1/questions/{question_id}/plan/nodes/{node_id}/complete")
        .both(AmendExperimentPlan(s()), Method::POST, "/api/v1/questions/{question_id}/plan/amend")
        .both(RaisePlanDecision(s()), Method::POST, "/api/v1/questions/{question_id}/plan/decisions")
        .both(AnswerPlanDecision(s()), Method::POST, "/api/v1/questions/{question_id}/plan/decisions/{decision_id}/answer")
        .both(ListTheories(s()), Method::GET, "/api/v1/theories")
        .rest(CreateTheory(s()), Method::POST, "/api/v1/theories")
        .both(SubmitTheory(s()), Method::POST, "/api/v1/theories/submit")
        .rest(SetTheoryBenchmarks(s()), Method::PUT, "/api/v1/theories/{theory_id}/benchmarks")
        .both(CheckTheoryConfidence(s()), Method::GET, "/api/v1/theories/{theory_id}/confidence")
        .both(AttachTheoryLog(s()), Method::POST, "/api/v1/theories/{theory_id}/logs")
        .both(TheoryRuleAdvice(s()), Method::GET, "/api/v1/theories/{theory_id}/rule-advice")
        .both(GetTheoryResults(s()), Method::GET, "/api/v1/theories/{theory_id}/results")
        .both(GetTokenUsage(s()), Method::GET, "/api/v1/token-usage")
        .both(ForgejoPushToken(s()), Method::POST, "/api/v1/forgejo/push-token")
        .both(ListRepoPullRequests(s()), Method::GET, "/api/v1/profile/pull-requests")
        .both(GetPullRequest(s()), Method::GET, "/api/v1/forgejo/pulls/{owner}/{repo}/{number}")
        .both(MergePullRequest(s()), Method::POST, "/api/v1/forgejo/pulls/{owner}/{repo}/{number}/merge")
        .both(ListIssues(s()), Method::GET, "/api/v1/issues")
        .both(ReportIssue(s()), Method::POST, "/api/v1/issues")
        .both(OpenApi(s()), Method::GET, "/api/v1/openapi")
        .mcp(GetSkill);
    let mut routes = b.routes;
    routes.extend(super::routes::hand_routes());
    sh.set_openapi(super::routes::openapi(&routes));
    sh.set_route_index(super::routes::route_index(&routes));
    (b.b, b.writes)
}

/// The builder during registration: records each write (for the runner-token policy) and each REST route (for the
/// route index) as it registers the handler.
struct Reg {
    b: emcp::AppBuilder,
    /// The writes (REQUIRES_AUTH handlers) by name, for `runner_token_policy`.
    writes: Vec<&'static str>,
    routes: Vec<super::routes::RouteInfo>,
}

impl Reg {
    fn note<H: Handler>(&mut self, rest: Option<(&Method, &'static str)>, tool: bool) {
        if H::REQUIRES_AUTH {
            self.writes.push(H::NAME);
        }
        if let Some((m, p)) = rest {
            self.routes.push(super::routes::RouteInfo::of::<H>(m, p, tool));
        }
    }
    fn both<H: Handler>(mut self, h: H, m: Method, p: &'static str) -> Self {
        self.note::<H>(Some((&m, p)), true);
        self.b = self.b.tool_with_rest(h, m, p);
        self
    }
    fn rest<H: Handler>(mut self, h: H, m: Method, p: &'static str) -> Self {
        self.note::<H>(Some((&m, p)), false);
        self.b = self.b.rest_only(h, m, p);
        self
    }
    fn mcp<H: Handler>(mut self, h: H) -> Self {
        self.note::<H>(None, true);
        self.b = self.b.mcp_only(h);
        self
    }
}

/// The writes an API-token (runner) caller may make (Duane 2026-12-11): submitting runs and recording retrospective re-analyses. Every read is open to it too.
pub const RUNNER_WRITES: &[&str] =
    &["record_run", "submit_run", "append_run_outcomes", "complete_run", "set_run_evidence", "update_run_status", "record_reanalysis"];

/// The writes a runner token may make on its minter's own work only (allow-owned):
/// the authorizer lets them through and the handler refuses `RUNNER_TOKEN_FORBIDDEN` unless the minter owns the
/// target (`RecordGate` / `RescoreRun`: the benchmark or a question linking it; `AttachTheoryLog`: the theory's
/// submitter or an owner of a question owning/linking it; `SubmitTheory`: the target question).
pub const RUNNER_OWNED_WRITES: &[&str] = &[
    "record_gate",
    "rescore_run",
    "patch_run",
    "set_run_theory",
    "attach_theory_log",
    "submit_theory",
    "create_experiment_plan",
    "update_experiment_step",
    "complete_experiment_step",
    "amend_experiment_plan",
    "raise_plan_decision",
];

/// Benchmark-configuration writes a runner token may make ONLY when the exact update is declared in an approved
/// wave's frozen `PREREG` step (`evidence.benchmark_updates`) on a linked question owned by the token's minter.
/// The authorizer lets them through to the handler, which refuses `403 RUNNER_TOKEN_FORBIDDEN` unless matched.
pub const RUNNER_PREREG_WRITES: &[&str] = &[
    "create_benchmark_version",
    "set_delta_min",
    "set_inference_engine",
];

/// The framework's token management writes (`auth.api_tokens`); the framework itself refuses them for a token caller.
pub const TOKEN_MANAGEMENT: &[&str] = &["create_api_token", "revoke_api_token"];

/// The app error code a runner token gets for any other write, on REST (403) and MCP (`isError`) alike.
pub const RUNNER_TOKEN_FORBIDDEN: &str = "RUNNER_TOKEN_FORBIDDEN";

/// The ledger's `AppBuilder::authorizer`: a request authenticated by an API token (`principal.api_token`) may read
/// anything, write `RUNNER_WRITES`, write `RUNNER_OWNED_WRITES` on its minter's own work, and apply
/// `RUNNER_PREREG_WRITES` when matched by an approved `PREREG` step's `evidence.benchmark_updates` (checked by the
/// handler). Every other write (`writes`: the REQUIRES_AUTH handlers, plus token
/// minting and revocation) is denied 403 with code `RUNNER_TOKEN_FORBIDDEN`, a message that names
/// the tool and details `{tool}`, on the REST route and the MCP tool alike, before the handler runs. The token acts as its minter, who may
/// own benchmarks; without this a runner token could certify or invalidate runs. JWT and local callers are untouched.
pub fn runner_token_policy(writes: Vec<&'static str>) -> impl Fn(&emcp::Principal, &emcp::ToolCall) -> emcp::AuthDecision + Send + Sync + 'static {
    move |p, call| {
        if p.api_token.is_none()
            || call.name == "list_repo_pull_requests"
            || call.name == "get_pull_request"
            || RUNNER_WRITES.contains(&call.name)
            || RUNNER_OWNED_WRITES.contains(&call.name)
            || RUNNER_PREREG_WRITES.contains(&call.name)
        {
            return emcp::AuthDecision::Allow;
        }
        if writes.contains(&call.name) || TOKEN_MANAGEMENT.contains(&call.name) || call.name == "marketplace_publish" {
            return emcp::AuthDecision::DenyWithCode {
                code: emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
                message: format!(
                "{} is refused for an API token. A runner token may only submit runs ({}), record gates on its \
                 minter's own benchmarks and questions ({}) and read; call {} signed in as the user instead.",
                call.name,
                RUNNER_WRITES.join(", "),
                RUNNER_OWNED_WRITES.join(", "),
                call.name
                ),
                details: Some(serde_json::json!({"tool": call.name})),
            };
        }
        emcp::AuthDecision::Allow
    }
}
