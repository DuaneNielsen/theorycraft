//! Challenges to a benchmark: raising one, the owner's answer, withdrawing it, and the list. The storage is in
//! src/challenges.rs. A challenge is shown beside a benchmark and its results; it changes no score, ranking or status.
use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, RequestContext, SessionUse, Value, json};
use serde::Deserialize;

use super::Shared;
use super::handlers::{CREATED, OK, Reg, caller_of, remember_caller, signed_in_name, sync_handler};
use super::question::Page;
use super::refusal::lift;
use crate::challenges::{About, Challenge, ChallengeBenchmarkReq, Status};
use crate::models::{LedgerResult, refused};
use crate::service::{LOCAL_USER, LedgerService};

#[derive(Deserialize, JsonSchema)]
pub struct AnswerChallengeIn {
    /// The challenge.
    challenge_id: String,
    /// Whether the owner agrees that something is wrong.
    accepted: bool,
    /// What the owner says: why not, or what happens next. Public.
    answer: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct WithdrawChallengeIn {
    /// The challenge.
    challenge_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListChallengesIn {
    /// Only challenges to this benchmark.
    benchmark_id: Option<String>,
    /// Only challenges in this status.
    status: Option<Status>,
    /// Only the open challenges on benchmarks you own: the ones waiting for your answer. Needs a sign-in.
    needs_me: Option<bool>,
    /// Where the page starts. Default 0.
    offset: Option<i64>,
    /// How many challenges. Default 10.
    limit: Option<i64>,
}

fn applied(s: &LedgerService, c: &Challenge) -> LedgerResult<Value> {
    s.benchmark_changed(&c.benchmark_id);
    Ok(json!({"ok": true, "applied": true, "challenge": c.view(&s.db.user_names()?)}))
}

fn required(field: &str) -> Value {
    refused("FIELD_REQUIRED", format!("{field} is required"), json!({"field": field}))
}

fn unknown_benchmark(id: &str) -> Value {
    refused("unknown_benchmark", format!("unknown benchmark: {id}"), json!({"benchmark_id": id}))
}

fn unknown_challenge(id: &str) -> Value {
    refused("unknown_challenge", format!("unknown challenge: {id}"), json!({"challenge_id": id}))
}

fn closed(c: &Challenge) -> Value {
    refused(
        "challenge_closed",
        format!("{} is {}: only an open challenge can be answered or withdrawn", c.challenge_id, c.status),
        json!({"challenge_id": c.challenge_id, "status": c.status}),
    )
}

/// The answer to a change of an open challenge: what it became, or that someone else closed it first.
fn changed(s: &LedgerService, id: &str, now: Option<Challenge>) -> LedgerResult<Result<Challenge, Value>> {
    Ok(match now {
        Some(c) => Ok(c),
        None => Err(s.db.get_challenge(id)?.map_or_else(|| unknown_challenge(id), |c| closed(&c))),
    })
}

fn is_link(url: &str) -> bool {
    let rest = url.split_once("://").filter(|(scheme, _)| ["http", "https"].iter().any(|s| scheme.eq_ignore_ascii_case(s)));
    rest.is_some_and(|(_, rest)| !rest.is_empty() && !rest.contains(char::is_whitespace))
}

fn event(s: &LedgerService, kind: &str, c: &Challenge) -> LedgerResult<()> {
    let owner = s.db.benchmark_owner(&c.benchmark_id)?.flatten();
    let payload = json!({"benchmark_id": c.benchmark_id, "benchmark_owner": owner, "challenge_id": c.challenge_id, "title": c.title,
        "status": c.status, "raised_by": c.raised_by});
    s.emit(kind, &c.benchmark_id, payload);
    Ok(())
}

/// `challenge_benchmark`.
fn raise(s: &LedgerService, caller: Option<&str>, mut i: ChallengeBenchmarkReq) -> LedgerResult<Value> {
    let Some(b) = s.db.get_benchmark(&i.benchmark_id)? else { return Ok(unknown_benchmark(&i.benchmark_id)) };
    let given = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    (i.title, i.text) = (i.title.trim().to_string(), i.text.trim().to_string());
    i.item_id = given(i.item_id).filter(|_| i.about == About::Item);
    i.evidence_url = given(i.evidence_url);
    for (field, missing) in [("title", i.title.is_empty()), ("text", i.text.is_empty()), ("item_id", i.about == About::Item && i.item_id.is_none())] {
        if missing {
            return Ok(required(field));
        }
    }
    let rev = given(i.benchmark_rev.take()).unwrap_or_else(|| b.current_version.clone());
    if rev != b.current_version {
        let versions: Vec<String> = s.db.list_benchmark_versions(&b.benchmark_id)?.into_iter().map(|v| v.version).collect();
        if !versions.contains(&rev) {
            return Ok(refused("REFUSED", format!("{} has no version {rev}", b.benchmark_id), json!({"field": "benchmark_rev", "versions": versions})));
        }
    }
    if let Some(item) = &i.item_id
        && !s.db.has_item(&b.benchmark_id, &rev, item)?
    {
        return Ok(refused(
            "item_unknown",
            format!("{} {rev} has no item {item}", b.benchmark_id),
            json!({"benchmark_id": b.benchmark_id, "benchmark_rev": rev, "item_id": item}),
        ));
    }
    if i.evidence_url.as_deref().is_some_and(|url| !is_link(url)) {
        return Ok(refused("REFUSED", "evidence_url must be an http or https link", json!({"field": "evidence_url"})));
    }
    let c = s.db.add_challenge(&rev, &i, caller.unwrap_or(LOCAL_USER))?;
    event(s, "benchmark.challenge_raised", &c)?;
    applied(s, &c)
}

/// `answer_challenge`.
fn answer(s: &LedgerService, caller: Option<&str>, i: AnswerChallengeIn) -> LedgerResult<Value> {
    let Some(c) = s.db.get_challenge(&i.challenge_id)? else { return Ok(unknown_challenge(&i.challenge_id)) };
    if let Some(who) = caller {
        let (id, owner) = (&c.benchmark_id, s.db.benchmark_owner(&c.benchmark_id)?.flatten());
        if owner.as_deref() != Some(who) {
            return Ok(refused(
                "not_owner",
                format!("{id} is owned by {}; only the owner may answer a challenge to it", owner.as_deref().unwrap_or("nobody")),
                json!({"benchmark_id": id, "owner": owner, "caller": who}),
            ));
        }
    }
    if !c.is_open() {
        return Ok(closed(&c));
    }
    let text = i.answer.trim();
    if text.is_empty() {
        return Ok(required("answer"));
    }
    match changed(s, &c.challenge_id, s.db.answer_challenge(&c.challenge_id, i.accepted, text, caller.unwrap_or(LOCAL_USER))?)? {
        Ok(c) => {
            event(s, "benchmark.challenge_answered", &c)?;
            applied(s, &c)
        }
        Err(refusal) => Ok(refusal),
    }
}

/// `withdraw_challenge`.
fn withdraw(s: &LedgerService, caller: Option<&str>, challenge_id: &str) -> LedgerResult<Value> {
    let Some(c) = s.db.get_challenge(challenge_id)? else { return Ok(unknown_challenge(challenge_id)) };
    if let Some(who) = caller.filter(|who| *who != c.raised_by) {
        return Ok(refused(
            "not_challenger",
            format!("{challenge_id} was raised by {}; only they may withdraw it", c.raised_by),
            json!({"challenge_id": challenge_id, "raised_by": c.raised_by, "caller": who}),
        ));
    }
    if !c.is_open() {
        return Ok(closed(&c));
    }
    match changed(s, challenge_id, s.db.withdraw_challenge(challenge_id)?)? {
        Ok(c) => applied(s, &c),
        Err(refusal) => Ok(refusal),
    }
}

/// `list_challenges`. With sign-in off every open challenge waits for the one user there is.
fn list(s: &LedgerService, caller: Option<&str>, i: &ListChallengesIn, page: &Page) -> LedgerResult<Value> {
    if let Some(id) = i.benchmark_id.as_deref().filter(|id| !id.is_empty())
        && s.db.get_benchmark(id)?.is_none()
    {
        return Ok(unknown_benchmark(id));
    }
    let mut rows = s.db.list_challenges(i.benchmark_id.as_deref().filter(|id| !id.is_empty()), i.status)?;
    if i.needs_me == Some(true) {
        rows.retain(Challenge::is_open);
        if let Some(who) = caller {
            let (_, mine) = s.db.owned_by(who, false)?;
            rows.retain(|c| mine.contains(&c.benchmark_id));
        }
    }
    let (total, names) = (rows.len(), s.db.user_names()?);
    let rows: Vec<Value> = page.cut(rows).iter().map(|c| c.view(&names)).collect();
    Ok(json!({"challenges": rows, "total": total, "next": page.next(total)}))
}

sync_handler!(write ChallengeBenchmark, "challenge_benchmark", "Say that something is wrong with a benchmark: the whole benchmark, one of its items, or its grader. Anyone signed in may challenge any benchmark. The challenge is public on the benchmark's page at once, with your name, and stays there with the owner's answer; you can take it back with withdraw_challenge. It changes no score, ranking or status: an owner who agrees takes the benchmark out of service with update_benchmark, or publishes a fixed version. Read get_benchmark first: it lists the challenges already raised. For a problem with Theorycraft itself use report_issue. (REST: POST /api/v1/benchmarks/{benchmark_id}/challenges)", CREATED, ChallengeBenchmarkReq,
    |s, c, i| raise(s, c, i));
sync_handler!(write AnswerChallenge, "answer_challenge", "Benchmark owner only (not_owner): answer a challenge. accepted says whether the owner agrees that something is wrong, and answer says why, or what happens next. The answer is public beside the challenge, and a challenge is answered once (challenge_closed). An agent answers only with what the owner decided, never on its own judgment. Accepting changes nothing about the benchmark: take it out of service with update_benchmark (status), or publish a fixed version with create_benchmark_version (fixes_challenges). (REST: POST /api/v1/challenges/{challenge_id}/answer)", OK, AnswerChallengeIn,
    |s, c, i| answer(s, c, i));
sync_handler!(write WithdrawChallenge, "withdraw_challenge", "Take back a challenge you raised, while it is still open. Only the person who raised it may (not_challenger). It stays on the benchmark's page, marked withdrawn. (REST: POST /api/v1/challenges/{challenge_id}/withdraw)", OK, WithdrawChallengeIn,
    |s, c, i| withdraw(s, c, &i.challenge_id));

pub struct ListChallenges(Shared);
impl Handler for ListChallenges {
    type Input = ListChallengesIn;
    type Output = Value;
    const NAME: &'static str = "list_challenges";
    const DESCRIPTION: &'static str = "Use this for \"is anyone challenging benchmark B?\" and \"is anything waiting for my answer?\" (needs_me: true: the open challenges on the benchmarks you own). The challenges raised against benchmarks, newest first, ten at a time, each with its status and the owner's answer. next is the offset of the next page. (REST: GET /api/v1/challenges)";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, ctx: &RequestContext, i: ListChallengesIn) -> AppResult<Value> {
        let caller = caller_of(ctx);
        if i.needs_me == Some(true) && self.0.multi_user() && caller.is_none() {
            return Err(AppError::domain(emcp::ErrorCode::new("UNAUTHORIZED"), "not authenticated: sign in first").with_http_status(StatusCode::UNAUTHORIZED));
        }
        let (s, page) = (self.0.svc()?, Page::or_whole(ctx, i.offset, i.limit));
        lift(tokio::task::spawn_blocking(move || list(&s, caller.as_deref(), &i, &page)).await.map_err(AppError::internal)?)
    }
}

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    reg.both(ChallengeBenchmark(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/challenges")
        .both(AnswerChallenge(sh.clone()), Method::POST, "/api/v1/challenges/{challenge_id}/answer")
        .both(WithdrawChallenge(sh.clone()), Method::POST, "/api/v1/challenges/{challenge_id}/withdraw")
        .both(ListChallenges(sh.clone()), Method::GET, "/api/v1/challenges")
}
