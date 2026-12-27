//! A question's experiment plan: made, read a task at a time, worked, amended and decided.
use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, RequestContext, SessionUse, Value, json};
use serde::Deserialize;

use super::Shared;
use super::handlers::{QuestionIdIn, QuestionOf, RUNNER_TOKEN_FORBIDDEN, Reg, caller_of, remember_caller, signed_in_name};
use super::refusal::lift;
use crate::models::LedgerResult;
use crate::planner::{AmendPlanReq, AnswerDecisionReq, CompleteStepReq, CreatePlanReq, RaiseDecisionReq, UpdateStepReq};
use crate::service::LedgerService;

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
    /// "full" for the whole record: every step, run target, gate and decision, beside everything the default answer has. Default: your steps and your task.
    #[serde(default)]
    pub detail: Option<String>,
    /// With detail full: only the steps of this wave.
    #[serde(default)]
    pub wave: Option<String>,
}

/// A runner token changes a plan only on a question its minter owns.
fn token_guard(svc: &LedgerService, minter: Option<&str>, tool: &str, question_id: &str) -> AppResult<()> {
    let Some(minter) = minter else { return Ok(()) };
    let question_id = crate::db::normalize_id_case(question_id.trim(), "Q");
    let owner = svc.db.question_owner(&question_id).map_err(AppError::internal)?.flatten();
    if owner.as_deref() == Some(minter) {
        return Ok(());
    }
    Err(AppError::domain(
        emcp::ErrorCode::new(RUNNER_TOKEN_FORBIDDEN),
        format!(
            "{tool} is refused for an API token on question {question_id}: a runner token may mutate experiment plans \
             only on a question its minter ({minter}) owns; call {tool} signed in as the user instead."
        ),
    )
    .with_details(json!({"tool": tool, "question_id": question_id, "minter": minter}))
    .with_http_status(StatusCode::FORBIDDEN))
}

/// Who a runner token acts for, or none for a signed-in person.
fn minter_of(ctx: &RequestContext) -> Option<String> {
    let p = ctx.principal();
    (p.authenticated && p.api_token.is_some()).then(|| p.subject.clone())
}

fn status_of(out: &Value, done: StatusCode) -> StatusCode {
    if out["ok"] == json!(false) { StatusCode::OK } else { done }
}

macro_rules! plan_write {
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
                status_of(out, StatusCode::$status)
            }
            async fn call(&self, ctx: &RequestContext, $i: $input) -> AppResult<Value> {
                let $s = self.0.svc()?;
                let (caller, minter, named) = (caller_of(ctx), minter_of(ctx), signed_in_name(ctx));
                let r = tokio::task::spawn_blocking(move || -> AppResult<LedgerResult<Value>> {
                    remember_caller(&$s, named);
                    token_guard(&$s, minter.as_deref(), $tool, &$i.question_id)?;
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

plan_write!(CreateExperimentPlan, "create_experiment_plan", "Create a question's experiment plan from a built-in playbook (standard-research-loop-v1, calibration-only, wave-only) or custom DAG. Pass arm_theories (object mapping arm name -> registered theory_id, e.g. {\"H1\": \"TH-167\"}) to bind wave arms to theories. Pass replace=true to replace an existing plan (adding force=true with override_reason if completed steps exist). Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan)", CREATED, QuestionOf<CreatePlanReq>,
    |s, c, i| s.create_experiment_plan(&i.question_id, i.req, c));
plan_write!(UpdateExperimentStep, "update_experiment_step", "Update an experiment plan step's status (in_progress, blocked, skipped, failed), spec, instructions, or run targets. Runner tokens allowed on owned questions. (REST: PATCH /api/v1/questions/{question_id}/plan/nodes/{node_id})", OK, PlanNodeOf<UpdateStepReq>,
    |s, c, i| s.update_experiment_step(&i.question_id, &i.node_id, i.req, c));
plan_write!(AmendExperimentPlan, "amend_experiment_plan", "Amend an active experiment plan: append a new wave sub-playbook, bind arms to registered theories via arm_theories (object mapping arm name -> theory_id, e.g. {\"H1\": \"TH-167\"}), or add nodes, edges, and run targets with an audit reason. Increments plan revision. Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan/amend)", OK, QuestionOf<AmendPlanReq>,
    |s, c, i| s.amend_experiment_plan(&i.question_id, i.req, c));
plan_write!(RaisePlanDecision, "raise_plan_decision", "Open a human decision checkpoint on an experiment plan node, blocking the node until answered. The answer refuses the step when the chosen option's key starts with the word no, reject, decline, deny, abort, stop, hold or cancel, or its label is one of those words or starts with reject, decline, deny, abort or do not; any other answer approves it, so use plain keys such as launch and hold. Runner tokens allowed on owned questions. (REST: POST /api/v1/questions/{question_id}/plan/decisions)", CREATED, QuestionOf<RaiseDecisionReq>,
    |s, c, i| s.raise_plan_decision(&i.question_id, i.req, c));
plan_write!(AnswerPlanDecision, "answer_plan_decision", "Question owner (JWT session only, not runner tokens): answer an open plan decision checkpoint, unblocking the node and emitting plan.decision_answered. (REST: POST /api/v1/questions/{question_id}/plan/decisions/{decision_id}/answer)", OK, PlanDecisionOf<AnswerDecisionReq>,
    |s, c, i| s.answer_plan_decision(&i.question_id, &i.decision_id, i.req, c));

/// Not `plan_write!`: checking `evidence.code_ref` asks the code host.
pub struct CompleteExperimentStep(pub Shared);
impl Handler for CompleteExperimentStep {
    type Input = PlanNodeOf<CompleteStepReq>;
    type Output = Value;
    const NAME: &'static str = "complete_experiment_step";
    const DESCRIPTION: &'static str = "Complete an experiment plan step with outcome_note, structured outcome (passed/failed/inconclusive/imported), and optional verified evidence (run_ids, source_run_ids, approval_ref, reason, code_ref, gate_ids, theory_log_ids, benchmark_updates). Checks live run targets, derived calibration band, and guardrails unless force=true with override_reason. Runner tokens allowed on owned questions (runner-closed PREREG steps still require an owner-answered plan_decision before benchmark_updates are authorized). (REST: POST /api/v1/questions/{question_id}/plan/nodes/{node_id}/complete)";
    const SESSION: SessionUse = SessionUse::None;
    const REQUIRES_AUTH: bool = true;
    async fn call(&self, ctx: &RequestContext, i: Self::Input) -> AppResult<Value> {
        let s = self.0.svc()?;
        let (caller, minter) = (caller_of(ctx), minter_of(ctx));
        remember_caller(&s, signed_in_name(ctx));
        token_guard(&s, minter.as_deref(), Self::NAME, &i.question_id)?;
        lift(s.complete_experiment_step_with_auth(&i.question_id, &i.node_id, i.req, caller.as_deref(), minter.is_some()).await)
    }
}

/// The tool answers with the caller's steps and task, or for `detail: "full"` with the whole plan beside them. The web app draws the
/// whole plan, so the REST route always answers with it.
pub struct ReadExperimentPlan(pub Shared);
impl Handler for ReadExperimentPlan {
    type Input = ReadPlanIn;
    type Output = Value;
    const NAME: &'static str = "read_experiment_plan";
    const DESCRIPTION: &'static str = "Use this for \"what do I do next on this question's experiment?\", \"who is already running what?\" and \"how do I test a theory here?\". A question has one experiment plan. By default the answer is yours to act on: your own steps on it, whose turn it is, and the one task in hand with what you need to know and the calls to make; beside it, who else is at work on the question and how long since they last moved, and how to add steps of your own to test a theory. detail: \"full\" is the whole record for the app and for audit: every step of every contributor with its run targets, counted live from the ledger, its gates and decisions, beside everything the default answer has. (REST: GET /api/v1/questions/{question_id}/plan)";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, ctx: &RequestContext, i: ReadPlanIn) -> AppResult<Value> {
        let s = self.0.svc()?;
        let caller = caller_of(ctx);
        let rest = ctx.protocol == emcp::Protocol::Rest;
        let r = tokio::task::spawn_blocking(move || {
            let wave = i.wave.as_deref().filter(|w| !w.trim().is_empty());
            if rest || i.detail.as_deref() == Some("full") {
                s.read_experiment_plan(&i.question_id, wave, caller.as_deref())
            } else {
                s.read_plan_brief(&i.question_id, caller.as_deref())
            }
        })
        .await
        .map_err(AppError::internal)?;
        lift(r)
    }
}

/// REST only, for the web app and the monitor script: `read_experiment_plan` hands an agent its next task.
pub struct NextExperimentSteps(pub Shared);
impl Handler for NextExperimentSteps {
    type Input = QuestionIdIn;
    type Output = Value;
    const NAME: &'static str = "next_experiment_steps";
    const DESCRIPTION: &'static str = "Return the ready frontier of a question's experiment plan: nodes ready to start, in-progress nodes ready to complete, open blocking decisions, untested theories, missing links, and warnings.";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, _ctx: &RequestContext, i: QuestionIdIn) -> AppResult<Value> {
        let s = self.0.svc()?;
        lift(tokio::task::spawn_blocking(move || s.next_experiment_steps(&i.question_id)).await.map_err(AppError::internal)?)
    }
}

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    let s = || sh.clone();
    reg.both(CreateExperimentPlan(s()), Method::POST, "/api/v1/questions/{question_id}/plan")
        .both(ReadExperimentPlan(s()), Method::GET, "/api/v1/questions/{question_id}/plan")
        .rest(NextExperimentSteps(s()), Method::GET, "/api/v1/questions/{question_id}/plan/next")
        .both(UpdateExperimentStep(s()), Method::PATCH, "/api/v1/questions/{question_id}/plan/nodes/{node_id}")
        .both(CompleteExperimentStep(s()), Method::POST, "/api/v1/questions/{question_id}/plan/nodes/{node_id}/complete")
        .both(AmendExperimentPlan(s()), Method::POST, "/api/v1/questions/{question_id}/plan/amend")
        .both(RaisePlanDecision(s()), Method::POST, "/api/v1/questions/{question_id}/plan/decisions")
        .both(AnswerPlanDecision(s()), Method::POST, "/api/v1/questions/{question_id}/plan/decisions/{decision_id}/answer")
}
