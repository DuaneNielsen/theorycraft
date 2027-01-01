//! Runs, gates, submitted theories, a question's paper dump and the caller's own tools. The storage of a run's progress is src/run_progress.rs; the handlers it replaces are in handlers.rs.
use std::sync::Arc;

use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, RequestContext, SessionUse, Value, json};
use serde::Deserialize;

use super::Shared;
use super::build::{build_caller, build_handler};
use super::handlers::{OK, Reg, RunOf, caller_of, remember_caller, signed_in_name, sync_handler};
use super::refusal::lift;
use crate::build_standard::BuildCaller;
use crate::models::{CompleteRunReq, LedgerError, LedgerResult, refused};
use crate::run_progress::RunProgress;
use crate::service::LedgerService;

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    reg.both(GetRun(sh.clone()), Method::GET, "/api/v1/runs/{run_id}")
        .both(ReportRunProgress(sh.clone()), Method::POST, "/api/v1/runs/{run_id}/progress")
        .both(CompleteRun(sh.clone()), Method::PATCH, "/api/v1/runs/{run_id}/complete")
}

#[derive(Deserialize, JsonSchema)]
pub struct GetRunIn {
    pub run_id: String,
    /// Which outcomes to list: failed (default), passed or all.
    pub status: Option<String>,
    pub split: Option<String>,
    pub category: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReportRunProgressIn {
    /// The running run.
    pub run_id: String,
    #[serde(flatten)]
    pub req: ReportRunProgressReq,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReportRunProgressReq {
    /// Where the run is, in a few words.
    pub phase: Option<String>,
    /// Items finished so far.
    pub items_done: Option<i64>,
    /// Outcomes graded since the last report: {item_id, split, status}.
    pub outcomes: Option<Vec<ProgressOutcome>>,
}

// One graded outcome in a progress report. Any further field is kept as sent.
#[derive(Deserialize, serde::Serialize, JsonSchema)]
pub struct ProgressOutcome {
    pub item_id: String,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, Value>,
}

sync_handler!(GetRun, "get_run", "Use this for \"what happened in run R?\", \"which tests failed, and with what error?\" and \"why does nothing move this benchmark?\" (read a control run: tests that fail there too cannot be moved by any theory). One run: its benchmark and version, arm, theory, model, who recorded it and from what code, whether it is certified, how many tests passed and failed, and the failed tests, each with its id and error text. If the run was moved to another theory, theory_history says who did it, when, from which theory and why. status \"passed\" or \"all\" lists other outcomes; split and category narrow them. (REST: GET /api/v1/runs/{run_id})", OK, GetRunIn,
    |s, i| s.get_run_outcomes(&i.run_id, i.status.as_deref(), i.split.as_deref(), i.category.as_deref()));
build_handler!(true, ReportRunProgress, "report_run_progress", "A running run reports where it is: phase, items_done and the outcomes graded so far. Sent every so often and whenever something changes; it is also the run's heartbeat, and the ledger emits it on the SSE feed as run.progress. Outcomes reported this way count towards nothing: the run counts once its outcomes are appended (append_run_outcomes) and it is completed (complete_run). Not the same as PATCH /api/v1/runs/{run_id}/status, which marks a run invalid or timed out. (REST: POST /api/v1/runs/{run_id}/progress)", OK, ReportRunProgressIn,
    |s, c, i| s.report_run_progress(&i.run_id, i.req, c));
build_handler!(true, CompleteRun, "complete_run", "Mark a running experiment complete and emit run.completed (and benchmark.notable_result if an uncertified theory hits SIGNIFICANT_GAIN). (REST: PATCH /api/v1/runs/{run_id}/complete)", OK, RunOf<CompleteRunReq>,
    async |s, c, i| complete(s, c, i));

async fn complete(s: Arc<LedgerService>, c: BuildCaller, i: RunOf<CompleteRunReq>) -> LedgerResult<Value> {
    let out = s.complete_run_async(&i.run_id, i.req).await?;
    if let Some(benchmark_id) = out["benchmark_id"].as_str() {
        s.touch_build(benchmark_id, &c)?;
    }
    Ok(out)
}

/// What a run on a benchmark with a build is labelled with.
pub(crate) struct BuildLabel {
    pub readiness: &'static str,
    /// A run tagged stage=scored on a benchmark that is not scored_ready.
    pub below_standard: bool,
}

impl LedgerService {
    /// The label for a run on `benchmark_id` at `stage` (its tags.stage). None without a build.
    pub(crate) fn build_label(&self, benchmark_id: &str, stage: Option<&str>) -> LedgerResult<Option<BuildLabel>> {
        let readiness = self.build_readiness(benchmark_id)?;
        Ok(readiness.map(|level| BuildLabel { readiness: level, below_standard: Self::below_standard(Some(level), stage) }))
    }

    /// The refusal of a pilot CONTROL run on another model than the owner of the build chose, before it costs anything: such
    /// a run tells nothing about the pilot. None at another stage, and where nobody chose a model.
    pub(crate) fn wrong_pilot_model(&self, benchmark_id: &str, stage: Option<&str>, model: &str) -> LedgerResult<Option<Value>> {
        if stage != Some("pilot") {
            return Ok(None);
        }
        let chosen = self.db.get_build(benchmark_id)?.and_then(|b| b.pilot_model).filter(|chosen| chosen != model);
        Ok(chosen.map(|chosen| {
            let reason = format!("the owner chose `{chosen}` for the pilot runs of {benchmark_id}, not `{model}`: run that one. Nothing was recorded; do not start the runner on `{model}`");
            refused("wrong_pilot_model", reason, json!({"benchmark_id": benchmark_id, "pilot_model": chosen, "model": model}))
        }))
    }

    /// The first progress of a run just recorded on a benchmark with a build.
    pub(crate) fn start_progress(&self, run_id: &str, running: bool, label: &BuildLabel) -> LedgerResult<()> {
        self.db.set_run_progress(run_id, &RunProgress {
            phase: if running { "starting" } else { "done" }.into(),
            items_done: 0,
            partial: Vec::new(),
            last_update: crate::db::now_iso8601(),
            below_standard: Some(label.below_standard),
        })
    }

    /// A completed run is done: what it had graded so far gives way to its outcomes. A run that never reported stays so.
    pub(crate) fn end_progress(&self, run_id: &str) -> LedgerResult<()> {
        let Some(p) = self.db.run_progress(run_id)? else { return Ok(()) };
        self.db.set_run_progress(run_id, &RunProgress { phase: "done".into(), partial: Vec::new(), last_update: crate::db::now_iso8601(), ..p })
    }

    pub fn report_run_progress(&self, run_id: &str, req: ReportRunProgressReq, caller: &BuildCaller) -> LedgerResult<Value> {
        let run = self.db.get_run(run_id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown run_id: {run_id}")))?;
        if run.status != "running" {
            return Ok(refused("run_not_running", format!("{run_id} is {}", run.status), json!({ "status": run.status })));
        }
        let before = self.db.run_progress(run_id)?.unwrap_or_default();
        let phase = [req.phase.unwrap_or_default(), before.phase, "running".into()].into_iter().find(|p| !p.trim().is_empty()).unwrap_or_default();
        let partial = match req.outcomes {
            Some(list) => list.iter().map(serde_json::to_value).collect::<Result<_, _>>()?,
            None => before.partial,
        };
        let now = RunProgress {
            phase,
            items_done: req.items_done.unwrap_or(0),
            partial,
            last_update: crate::db::now_iso8601(),
            below_standard: before.below_standard,
        };
        self.db.set_run_progress(run_id, &now)?;
        self.run_goes_on(&run.benchmark_id, caller)?;
        self.emit("run.progress", &run.benchmark_id, json!({
            "run_id": run_id,
            "benchmark_id": run.benchmark_id,
            "phase": now.phase,
            "items_done": now.items_done,
            "outcomes": now.partial,
            "last_update": now.last_update,
        }));
        Ok(json!({ "ok": true, "applied": true, "run_id": run_id, "phase": now.phase, "items_done": now.items_done, "last_update": now.last_update }))
    }

    /// One run with its counts and the outcomes asked for: the failed ones unless `status` is passed or all.
    pub fn get_run_outcomes(&self, run_id: &str, status: Option<&str>, split: Option<&str>, category: Option<&str>) -> LedgerResult<Value> {
        let mut out = self.get_run(run_id)?;
        let given = |v: Option<&str>| v.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let (split, category) = (given(split), given(category));
        let want = given(status).unwrap_or_else(|| "failed".into());
        let all = self.db.query_outcomes(run_id, None, None, None)?;
        let having = |status: &str| all.iter().filter(|o| o.status == status).count();
        let (passed, failed) = (having("passed"), having("failed"));
        let listed: Vec<_> = all
            .iter()
            .filter(|o| want == "all" || o.status == want)
            .filter(|o| split.as_ref().is_none_or(|s| *s == o.split) && category.as_ref().is_none_or(|c| *c == o.category))
            .collect();
        out["outcome_count"] = json!(all.len());
        out["passed"] = json!(passed);
        out["failed"] = json!(failed);
        out["outcomes_listed"] = json!(want);
        out["total_matching"] = json!(listed.len());
        out["outcomes"] = json!(listed);
        Ok(out)
    }
}
