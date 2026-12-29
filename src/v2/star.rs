//! Stars on benchmarks and questions: giving one and taking it back. The storage is in src/stars.rs; the lists and the single
//! reads show the counts (src/v2/benchmark.rs, src/v2/question.rs). A star changes no score, ranking or answer.
use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, RequestContext, SessionUse, Value, json};
use serde::Deserialize;

use super::Shared;
use super::handlers::{OK, Reg, caller_of, remember_caller, signed_in_name, sync_handler};
use super::refusal::lift;
use crate::models::{LedgerResult, refused};
use crate::service::{LOCAL_USER, LedgerService};
use crate::stars::Kind;

// What a list may be sorted by when it is asked for. (Not a doc comment: it would be the parameter's text.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Sort {
    Stars,
}

impl Sort {
    /// What the call for the next page repeats, so that it is a page of the same list.
    pub fn argument(sort: Option<Self>) -> &'static str {
        match sort {
            Some(Self::Stars) => "sort: \"stars\", ",
            None => "",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct StarIn {
    /// The benchmark to star. Leave out for a question.
    benchmark_id: Option<String>,
    /// The question to star. Leave out for a benchmark.
    question_id: Option<String>,
    /// true to star it, false to take your star back.
    starred: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct StarBenchmarkIn {
    /// The benchmark.
    benchmark_id: String,
    /// true to star it, false to take your star back.
    starred: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct StarQuestionIn {
    /// The question.
    question_id: String,
    /// true to star it, false to take your star back.
    starred: bool,
}

/// Whose stars a read marks as their own: the caller's, or with sign-in off those of the one user there is.
pub(super) fn viewer(sh: &Shared, ctx: &RequestContext) -> Option<String> {
    caller_of(ctx).or_else(|| (!sh.multi_user()).then(|| LOCAL_USER.to_string()))
}

fn set(s: &LedgerService, caller: Option<&str>, kind: Kind, id: &str, starred: bool) -> LedgerResult<Value> {
    let (who, name) = (caller.unwrap_or(LOCAL_USER), kind.as_str());
    let Some(changed) = s.db.set_star(kind, id, who, starred)? else {
        return Ok(refused(&format!("unknown_{name}"), format!("unknown {name}: {id}"), json!({format!("{name}_id"): id})));
    };
    if changed {
        match kind {
            Kind::Benchmark => s.benchmark_changed(id),
            Kind::Question => s.emit("ledger.updated", "", json!({"entity": "question", "id": id})),
        }
    }
    let mut out = json!({"ok": true, "applied": true});
    s.db.stars(kind, Some(who))?.show(id, &mut out);
    Ok(out)
}

/// `star`: the tool names a benchmark or a question, and each of the two has a route of its own.
fn star(s: &LedgerService, caller: Option<&str>, i: &StarIn) -> LedgerResult<Value> {
    let given = |id: &Option<String>| id.clone().filter(|id| !id.trim().is_empty());
    match (given(&i.benchmark_id), given(&i.question_id)) {
        (Some(id), None) => set(s, caller, Kind::Benchmark, &id, i.starred),
        (None, Some(id)) => set(s, caller, Kind::Question, &id, i.starred),
        (None, None) => Ok(refused("FIELD_REQUIRED", "benchmark_id or question_id is required", json!({"field": "benchmark_id"}))),
        (Some(_), Some(_)) => Ok(refused("REFUSED", "name a benchmark_id or a question_id, not both", json!({"field": "question_id"}))),
    }
}

sync_handler!(write Star, "star", "Star a benchmark or a research question you find useful, or take your star back (starred: false). Name one of benchmark_id and question_id. Anyone signed in may star anything, their own work included, once each: sending the same thing twice changes nothing. The answer is how many stars it has now and whether one is yours. Everyone sees the counts, and list_benchmarks and list_research_questions take sort: stars. A star says that someone finds it useful and is no evidence: it changes no score, ranking or answer. An agent stars only what its user asked it to. For something wrong with a benchmark use challenge_benchmark. (REST: PUT /api/v1/benchmarks/{benchmark_id}/star and PUT /api/v1/questions/{question_id}/star)", OK, StarIn,
    |s, c, i| star(s, c, &i));
sync_handler!(write StarBenchmark, "star_benchmark", "Star a benchmark, or take your star back (starred: false). Sending the same thing twice changes nothing.", OK, StarBenchmarkIn,
    |s, c, i| set(s, c, Kind::Benchmark, &i.benchmark_id, i.starred));
sync_handler!(write StarQuestion, "star_question", "Star a question, or take your star back (starred: false). Sending the same thing twice changes nothing.", OK, StarQuestionIn,
    |s, c, i| set(s, c, Kind::Question, &i.question_id, i.starred));

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    reg.mcp(Star(sh.clone()))
        .rest(StarBenchmark(sh.clone()), Method::PUT, "/api/v1/benchmarks/{benchmark_id}/star")
        .rest(StarQuestion(sh.clone()), Method::PUT, "/api/v1/questions/{question_id}/star")
}
