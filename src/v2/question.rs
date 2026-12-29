//! Research questions, and theories read across questions. Where each theory of a question stands is worked out in
//! src/question_standing.rs.
//!
//! The web app reads the lists from the same routes, whole: over REST a list is paged only when the call asks for a page.
use std::collections::{BTreeMap, HashMap};

use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, Protocol, RequestContext, SessionUse, Value, json};
use serde::Deserialize;

use super::Shared;
use super::handlers::{CREATED, Empty, OK, QuestionOf, Reg, async_handler, caller_of, remember_caller, signed_in_name, sync_handler};
use super::refusal::lift;
use super::star::{Sort, viewer};
use crate::models::{Ci90Result, CreateQuestionReq, LedgerError, LedgerResult, QuestionChange, QuestionRecord, refused, validate_question_status};
use crate::question_standing::{ESTABLISHED, Rankings, answer, standing_order};
use crate::service::{LedgerService, unknown_benchmarks};
use crate::stars::Kind;

/// How many rows a page has when the call does not say.
pub(super) const PAGE: usize = 10;

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    let s = || sh.clone();
    reg.both(CreateQuestion(s()), Method::POST, "/api/v1/questions")
        .both(ListQuestions(s()), Method::GET, "/api/v1/questions")
        .both(GetQuestion(s()), Method::GET, "/api/v1/questions/{question_id}")
        .both(UpdateQuestion(s()), Method::PATCH, "/api/v1/questions/{question_id}")
        .both(DeleteQuestion(s()), Method::DELETE, "/api/v1/questions/{question_id}")
        .both(ListTheories(s()), Method::GET, "/api/v1/theories")
        .both(GetTheory(s()), Method::GET, "/api/v1/theories/{theory_id}")
        .both(TheoriesWithoutEvidence(s()), Method::GET, "/api/v1/health/status-guard")
}

#[derive(Deserialize, JsonSchema)]
pub struct ListQuestionsIn {
    // REST only: words to look for, best match first. An agent looks things up with search_research, so the tool's schema
    // leaves this out and the tool ignores it.
    #[schemars(skip)]
    query: Option<String>,
    /// Only questions in this status (`open`, `answered`, `closed`, `archived`).
    status: Option<String>,
    /// Include `archived` questions when `status` is omitted (default: false).
    include_archived: Option<bool>,
    /// Count only the runs and controls a benchmark's owner certified.
    certified_only: Option<bool>,
    /// stars: the most starred first; those with as many stars keep the usual order. Default: the usual order.
    sort: Option<Sort>,
    /// Where the page starts. Default 0.
    offset: Option<i64>,
    /// How many questions. Default 10.
    limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetQuestionIn {
    question_id: String,
    /// Count only the runs and controls a benchmark's owner certified.
    certified_only: Option<bool>,
    /// Where the page of theories starts. Default 0.
    offset: Option<i64>,
    /// How many theories. Default 10.
    limit: Option<i64>,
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
pub struct ListTheoriesIn {
    /// Only this question's theories: linked to it, proposed for it, or with a run recorded for it.
    question_id: Option<String>,
    status: Option<String>,
    owner: Option<String>,
    /// Where the page starts. Default 0.
    offset: Option<i64>,
    /// How many theories. Default 10.
    limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetTheoryIn {
    theory_id: String,
    /// Only this model's runs. Default: the baseline model.
    model: Option<String>,
    /// Count only the runs and controls a benchmark's owner certified.
    certified_only: Option<bool>,
    /// Where the page of runs starts. Default 0.
    offset: Option<i64>,
    /// How many runs. Default 10.
    limit: Option<i64>,
}

/// One page of a list: where it starts and how many rows it takes.
pub(super) struct Page {
    pub offset: usize,
    pub limit: usize,
}

impl Page {
    pub fn of(offset: Option<i64>, limit: Option<i64>) -> Self {
        let positive = |n: Option<i64>| usize::try_from(n.unwrap_or(0)).ok().filter(|n| *n > 0);
        Self { offset: positive(offset).unwrap_or(0), limit: positive(limit).unwrap_or(PAGE) }
    }

    /// [`Page::of`], or every row for a REST caller that asks for no page.
    pub fn or_whole(ctx: &RequestContext, offset: Option<i64>, limit: Option<i64>) -> Self {
        if ctx.protocol == Protocol::Rest && offset.is_none() && limit.is_none() {
            return Self { offset: 0, limit: usize::MAX };
        }
        Self::of(offset, limit)
    }

    /// Whether this is every row, for a REST caller that asked for no page.
    fn whole(&self) -> bool {
        self.limit == usize::MAX
    }

    /// The offset of the next page, if there is one.
    pub fn next(&self, total: usize) -> Option<usize> {
        Some(self.offset.saturating_add(self.limit)).filter(|n| *n < total)
    }

    pub fn cut<T>(&self, rows: Vec<T>) -> Vec<T> {
        rows.into_iter().skip(self.offset).take(self.limit).collect()
    }

    /// The sentence that says which rows these are and how to get the next ones; `call` takes the offset.
    pub fn more(&self, total: usize, what: &str, call: impl FnOnce(usize) -> String) -> Option<String> {
        self.next(total).map(|next| format!("Showing {what}{} to {next} of {total}{}", self.offset + 1, call(next)))
    }
}

/// Where a question's repo is, or will be once something is put in it.
fn repo_url(s: &LedgerService, question_id: &str) -> LedgerResult<String> {
    Ok(s.db.question_repo_url(question_id)?.unwrap_or_else(|| crate::collab::default_question_repo_url(question_id)))
}

/// How many of the words are in a question: its id, title, statement and benchmarks. 1 when there is no word to look for.
fn matches(s: &LedgerService, q: &QuestionRecord, benchmark_ids: &[String], words: &[String]) -> LedgerResult<usize> {
    if words.is_empty() {
        return Ok(1);
    }
    let mut text = format!("{} {} {}", q.question_id, q.title, q.question);
    for id in benchmark_ids {
        text += &format!(" {id}");
        if let Some(b) = s.db.get_benchmark(id)? {
            text += &format!(" {} {}", b.bench_type, b.description);
        }
    }
    let text = text.to_lowercase();
    Ok(words.iter().filter(|w| text.contains(w.as_str())).count())
}

/// A listed question with what it is sorted by.
struct Listed {
    id: String,
    matched: usize,
    standing: usize,
    lift: f64,
    row: Value,
}

async fn list_questions(s: &LedgerService, who: Option<&str>, i: ListQuestionsIn, page: Page) -> LedgerResult<Value> {
    let certified_only = i.certified_only == Some(true);
    let query = i.query.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let words: Vec<String> = query
        .unwrap_or_default()
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 3)
        .map(str::to_string)
        .collect();
    let status = i.status.as_deref().map(str::trim).filter(|x| !x.is_empty());
    let names = s.db.user_names()?;
    let stars = s.db.stars(Kind::Question, who)?;
    let mut read = Rankings::new();
    let mut listed = Vec::new();
    for q in s.db.list_questions(status)? {
        if status.is_none() && i.include_archived != Some(true) && q.status.eq_ignore_ascii_case("archived") {
            continue;
        }
        let id = &q.question_id;
        let head = s.question_head(id)?;
        let matched = matches(s, &q, &head.benchmark_ids, &words)?;
        if matched == 0 {
            continue;
        }
        let mut row = json!({
            "question_id": id,
            "title": q.title,
            "summary": q.question,
            "status": q.status,
            "owner": head.owner,
            "repo_url": repo_url(s, id)?,
            "benchmark_ids": head.benchmark_ids,
            "theory_ids": s.db.ranked_theories(id)?,
            // what the web app reads
            "owner_name": head.owner.as_deref().map(|o| crate::service::display_name(&names, o)),
            "question": q.question,
            "created_at": q.created_at,
        });
        let (mut standing, mut lift) = (None, 0.0);
        // One benchmark that cannot be scored must not take the whole list with it: that question says so.
        let lead = match s.question_standing(&head, certified_only, &mut read).await {
            Ok(at) => at.theories.into_iter().next(),
            Err(e) => {
                row["lead_error"] = lead_error(id, &e);
                None
            }
        };
        if let Some(t) = &lead {
            standing = Some(t.standing);
            lift = t.lift.unwrap_or(0.0).abs();
        }
        row["answered"] = json!(standing == Some(ESTABLISHED));
        row["lead"] = json!(lead.map(|t| json!({
            "theory_id": t.theory_id, "name": t.name, "standing": t.standing, "coverage": t.coverage, "verdict": t.verdict, "lift": t.lift, "ci90": t.ci90,
        })));
        row["more"] = json!(format!(
            "Call get_research_question {{ question_id: \"{id}\" }} for this question's theories in rank order with the standing of each, its \
             baseline and how it is scored."
        ));
        stars.show(id, &mut row);
        listed.push(Listed { id: q.question_id, matched, standing: standing_order(standing), lift, row });
    }
    // stable: ties keep the ledger's order
    listed.sort_by(|a, b| b.matched.cmp(&a.matched).then(a.standing.cmp(&b.standing)).then(b.lift.total_cmp(&a.lift)));
    let by_stars = i.sort == Some(Sort::Stars);
    if by_stars {
        stars.most_first(&mut listed, |l| &l.id);
    }
    let total = listed.len();
    let mut out = json!({
        "sorted_by": format!(
            "{}{}the standing of the leading theory (Established, Promising lead, Mixed, No effect, Harmful, Needs runs), then the size of its lift",
            if by_stars { "the number of stars, then " } else { "" },
            if query.is_some() { "the best match first, then " } else { "" }
        ),
        "certified_only": certified_only,
        "total": total,
        "offset": page.offset,
        "next": page.next(total),
        "questions": page.cut(listed).into_iter().map(|l| l.row).collect::<Vec<_>>(),
    });
    if let Some(q) = query {
        out["query"] = json!(q);
    }
    if let Some(more) = page.more(total, "", |next| format!(". Call list_research_questions {{ {}offset: {next} }} for the next {PAGE}.", Sort::argument(i.sort))) {
        out["more"] = json!(more);
    }
    Ok(out)
}

/// Everyone who has a part in the question, ranked by what they brought; `also` are those who may have brought no run.
async fn contributors(s: &LedgerService, question_id: &str, also: std::collections::BTreeSet<String>) -> LedgerResult<Vec<Value>> {
    let mut rows = s.contributor_leaderboard(question_id).await?["contributors"].as_array().cloned().unwrap_or_default();
    let names = s.db.user_names()?;
    for who in also {
        if !rows.iter().any(|r| r["contributor"] == json!(who)) {
            rows.push(json!({
                "contributor": who, "display_name": crate::service::display_name(&names, &who), "certified_wins": 0, "winning_theories_owned": 0,
                "reproductions_contributed": 0, "runs_submitted": 0,
            }));
        }
    }
    Ok(rows)
}

/// Who is working on the question now: the open steps of its plan. None without a plan.
fn at_work(s: &LedgerService, question_id: &str) -> LedgerResult<Option<Vec<Value>>> {
    let plan = match crate::planner::read_plan(&s.db, question_id, None) {
        Ok(plan) => plan,
        Err(LedgerError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let open = plan.nodes.iter().filter(|n| !matches!(n.status.as_str(), "done" | "skipped" | "failed" | "cancelled"));
    Ok(Some(
        open.map(|n| json!({"contributor": n.contributor, "step": n.title, "freshness": n.freshness, "hours_since_activity": n.hours_since_activity})).collect(),
    ))
}

/// What an answer says when a question's standings cannot be worked out. A server fault names paths on the server, so only
/// the log has it.
fn lead_error(id: &str, e: &LedgerError) -> Value {
    tracing::warn!(question_id = %id, error = ?e, "could not work out where a question stands");
    let why = match e {
        LedgerError::Internal(_) => "the server's log has the error".to_string(),
        e => e.to_string(),
    };
    json!(format!("the ledger could not score this question's benchmarks: {why}"))
}

async fn get_question(s: &LedgerService, who: Option<&str>, i: GetQuestionIn, page: Page) -> LedgerResult<Value> {
    let certified_only = i.certified_only == Some(true);
    let mut out = s.get_question(&i.question_id)?;
    let head = s.question_head(&i.question_id)?;
    let id = &head.question_id;
    s.db.stars(Kind::Question, who)?.show(id, &mut out);
    // One benchmark that cannot be scored must not take the question with it: the answer says so and leaves the standings out.
    let at = match s.question_standing(&head, certified_only, &mut Rankings::new()).await {
        Ok(at) => at,
        Err(e) => {
            out["lead_error"] = lead_error(id, &e);
            return Ok(out);
        }
    };

    let mut people: std::collections::BTreeSet<String> = head.owner.iter().cloned().collect();
    people.extend(at.baselines.iter().filter_map(|b| b.benchmark_owner.clone()));
    for t in &at.theories {
        people.extend(t.theory_owner.clone());
        people.extend(t.benchmarks.iter().flat_map(|x| x.contributors.iter().chain(&x.reproduced_by)).cloned());
    }
    out["summary"] = out["question"].clone();
    out["repo_url"] = json!(repo_url(s, id)?);
    out["contributors"] = json!(contributors(s, id, people).await?);
    out["certified_only"] = json!(certified_only);
    out["answer"] = json!(answer(id, &at.theories));
    let open = s.db.open_challenges()?;
    out["baselines"] = json!(at.baselines);
    for row in out["baselines"].as_array_mut().into_iter().flatten() {
        row["open_challenges"] = json!(row["benchmark_id"].as_str().and_then(|id| open.get(id)).copied().unwrap_or(0));
    }
    if let Some(steps) = at_work(s, id)? {
        out["at_work"] = json!(steps);
        out["experiment_plan"] = json!(format!(
            "at_work is who is running what on this question now, from its experiment plan. Call read_experiment_plan {{ question_id: \"{id}\" }} for \
             your own steps on it, or to test a theory of your own."
        ));
    }
    out["sorted_by"] =
        json!("rank: a clear gain first, then the size of the lift where the theory has been tested. Standing is beside the rank and does not change it");
    let total = at.theories.len();
    out["total"] = json!(total);
    out["offset"] = json!(page.offset);
    out["next"] = json!(page.next(total));
    let mut rows = Vec::new();
    for t in page.cut(at.theories) {
        let mut row = serde_json::to_value(&t)?;
        row["more"] = json!(format!(
            "Call get_theory {{ theory_id: \"{}\" }} for what it claims, every run on it, and the benchmarks outside this question where it still \
             needs runs.",
            t.theory_id
        ));
        rows.push(row);
    }
    out["theories"] = json!(rows);
    let call = |next| format!(" theories. Call get_research_question {{ question_id: \"{id}\", offset: {next} }} for the next {PAGE}.");
    if let Some(more) = page.more(total, "", call) {
        out["more"] = json!(more);
    }
    Ok(out)
}

fn update_question(s: &LedgerService, caller: Option<&str>, question_id: &str, mut c: QuestionChange) -> LedgerResult<Value> {
    let Some(owner) = s.db.question_owner(question_id)? else {
        return Ok(refused("unknown_question", format!("unknown question: {question_id}"), json!({"question_id": question_id})));
    };
    if caller.is_some() && owner.as_deref() != caller {
        return Ok(refused(
            "not_owner",
            format!("{question_id} is owned by {}; only the owner changes its benchmarks, baseline and scoring", owner.as_deref().unwrap_or("nobody")),
            json!({"question_id": question_id, "owner": owner, "caller": caller}),
        ));
    }
    if let Some(ids) = &c.benchmark_ids {
        let unknown = s.db.missing_benchmarks(ids)?;
        if !unknown.is_empty() {
            return Ok(unknown_benchmarks(unknown));
        }
    }
    let linked = match &c.benchmark_ids {
        Some(ids) => ids.clone(),
        None => s.db.list_question_benchmarks(question_id)?,
    };
    for (benchmark_id, scorer_id) in &c.scoring {
        if !linked.contains(benchmark_id) {
            return Ok(refused(
                "unknown_benchmark",
                format!("{benchmark_id} is not a benchmark of {question_id}"),
                json!({"question_id": question_id, "benchmarks": linked}),
            ));
        }
        let registered: Vec<String> = s.db.list_scorers(benchmark_id)?.into_iter().map(|x| x.scorer_id).collect();
        if !registered.contains(scorer_id) {
            let owner = s.db.benchmark_owner(benchmark_id)?.flatten();
            return Ok(refused(
                "scorer_not_registered",
                format!(
                    "{scorer_id} is not registered on {benchmark_id}; its owner, {}, registers it with register_scorer",
                    owner.as_deref().unwrap_or("nobody")
                ),
                json!({"benchmark_id": benchmark_id, "owner": owner, "registered": registered}),
            ));
        }
    }
    let invalid = |field: &str, reason: String| refused("INVALID_QUESTION_UPDATE", reason, json!({"field": field}));
    let empty = |field: &str| invalid(field, format!("{field} must not be empty"));
    if let Some(title) = &mut c.title {
        *title = title.trim().to_string();
        if title.is_empty() {
            return Ok(empty("title"));
        }
    }
    if let Some(b) = &mut c.baseline {
        for (field, v) in [("baseline.arm", &mut b.arm), ("baseline.model", &mut b.model)] {
            *v = v.trim().to_string();
            if v.is_empty() {
                return Ok(empty(field));
            }
        }
    }
    if let Some(status) = &mut c.status {
        *status = match validate_question_status(status) {
            Ok(s) => s.to_string(),
            Err(reason) => return Ok(invalid("status", reason)),
        };
    }
    s.db.change_question(question_id, &c)?;
    s.emit("ledger.updated", "", json!({"entity": "question", "id": question_id}));
    let mut out = s.get_question(question_id)?;
    out["ok"] = json!(true);
    out["applied"] = json!(true);
    out["as"] = json!(caller);
    Ok(out)
}

/// Who put the theory forward.
pub(super) fn theory_owner(s: &LedgerService, theory_id: &str) -> LedgerResult<(Option<String>, Option<String>)> {
    let by = s.db.theory_submitted_by(theory_id)?;
    Ok((s.db.theory_owner(theory_id)?.or_else(|| by.clone()), by))
}

fn list_theories(s: &LedgerService, i: ListTheoriesIn, page: Page) -> LedgerResult<Value> {
    let given = |v: Option<String>| v.map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    let (question_id, owner) = (given(i.question_id), given(i.owner));
    let status = given(i.status).map(|x| crate::models::canonical_theory_status(&x));
    let on_question = question_id.as_deref().map(|q| s.db.ranked_theories(q)).transpose()?;
    let mut all = Vec::new();
    for t in s.db.list_theories(status.as_deref())? {
        if on_question.as_ref().is_some_and(|ids| !ids.contains(&t.theory_id)) {
            continue;
        }
        if owner.is_some() && theory_owner(s, &t.theory_id)?.0 != owner {
            continue;
        }
        all.push(t);
    }
    // the web app reads the whole list and depends on its order, by theory_id
    if !page.whole() {
        all.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.theory_id.cmp(&a.theory_id)));
    }
    let sorted_by = if page.whole() { "theory_id" } else { "newest first" };
    let total = all.len();
    let mut rows = Vec::new();
    for t in page.cut(all) {
        let mut row = s.theory_view(&t)?;
        let (owner, by) = theory_owner(s, &t.theory_id)?;
        row["question_id"] = json!(t.owner_question_id);
        row["owner"] = json!(owner);
        row["submitted_by"] = json!(by);
        row["more"] = json!(format!(
            "Call get_theory {{ theory_id: \"{}\" }} for its result on each benchmark, where it needs runs, and its runs.",
            t.theory_id
        ));
        rows.push(row);
    }
    let mut out = json!({"sorted_by": sorted_by, "total": total, "offset": page.offset, "next": page.next(total), "theories": rows});
    if let Some(more) = page.more(total, "", |next| format!(". Call list_theories {{ offset: {next} }} for the next {PAGE}.")) {
        out["more"] = json!(more);
    }
    Ok(out)
}

/// The model a theory is read on when the call names none: the baseline model of a question it is on, else the one it has
/// the most runs on, else the one with the most control runs.
fn theory_model(s: &LedgerService, t: &crate::models::TheoryRecord, active: &[String]) -> LedgerResult<Option<String>> {
    for q in s.db.questions_of_theory(&t.theory_id, t.owner_question_id.as_deref())? {
        if let Some(b) = s.db.question_config(&q)?.0 {
            return Ok(Some(b.model));
        }
    }
    let mut n: BTreeMap<String, usize> = BTreeMap::new();
    for r in s.db.list_runs(None, None, None, None, Some(&t.theory_id), None, None)? {
        *n.entry(r.model).or_default() += 1;
    }
    match n.into_iter().rev().max_by_key(|(_, n)| *n) {
        Some((model, _)) => Ok(Some(model)),
        None => s.most_controlled_model(active),
    }
}

async fn get_theory(s: &LedgerService, i: GetTheoryIn, page: Page) -> LedgerResult<Value> {
    let t = s.db.get_theory(&i.theory_id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown theory: {}", i.theory_id)))?;
    let id = &t.theory_id;
    let certified_only = i.certified_only == Some(true);
    let mut certified: HashMap<String, HashMap<String, (bool, Option<String>)>> = HashMap::new();
    let mut is_certified = |benchmark_id: &str, run_id: &str| -> LedgerResult<bool> {
        if !certified.contains_key(benchmark_id) {
            certified.insert(benchmark_id.to_string(), s.db.run_certifications(benchmark_id)?);
        }
        Ok(certified[benchmark_id].get(run_id).is_some_and(|c| c.0))
    };

    let active = s.db.list_benchmarks(Some("active"), None)?;
    let model = match i.model.clone() {
        Some(m) => Some(m),
        None => theory_model(s, &t, &active.iter().map(|b| b.benchmark_id.clone()).collect::<Vec<_>>())?,
    };
    let (gates, open) = (s.db.list_gates()?, s.db.open_challenges()?);
    let (mut results, mut settled_on, mut needs_runs_on) = (Vec::new(), Vec::new(), Vec::new());
    for b in &active {
        let bid = &b.benchmark_id;
        let (mut n_control, mut n_treatment) = (0, 0);
        if let Some(m) = &model {
            for r in s.db.list_runs(Some(bid), Some(&b.current_version), Some(m), None, None, Some("ok"), None)? {
                if certified_only && !is_certified(bid, &r.run_id)? {
                    continue;
                }
                n_control += usize::from(r.arm == "CONTROL");
                n_treatment += usize::from(r.theory_id.as_ref() == Some(id));
            }
        }
        // nothing to compare: the runs need no scoring
        let ci = if n_control < 2 || n_treatment < 2 {
            too_few(n_control, n_treatment)
        } else {
            s.official_ci(b, model.as_deref().unwrap_or_default(), id, certified_only).await?
        };
        if ci.has_confidence {
            settled_on.push(json!({"benchmark_id": bid, "verdict": ci.verdict, "delta_signed": ci.delta_signed, "ci90": ci.ci90}));
        } else {
            needs_runs_on.push(json!({
                "benchmark_id": bid, "verdict": ci.verdict, "n_treatment": ci.n_treatment,
                "next_step": format!(
                    "Record more runs of {id} on {bid} (it has {}; an interval needs at least 3 against at least 3 controls): record_run \
                     {{ benchmark_id: \"{bid}\", arm: \"{id}\", theory_id: \"{id}\", model: \"{}\", ... }}.",
                    ci.n_treatment, model.as_deref().unwrap_or("<model>")
                ),
            }));
        }
        let mut row = serde_json::to_value(&ci)?;
        row["benchmark_id"] = json!(bid);
        row["version"] = json!(b.current_version);
        row["open_challenges"] = json!(open.get(bid).copied().unwrap_or(0));
        row["official_scorer"] = json!(b.official_scorer);
        row["model"] = json!(model);
        row["gated"] = json!(gates.iter().any(|g| g.benchmark_id == *bid && g.kind == "smoke" && g.passed));
        results.push(row);
    }

    let mut runs = s.db.list_runs(None, None, i.model.as_deref(), None, Some(id), None, None)?;
    if certified_only {
        let mut kept = Vec::new();
        for r in runs {
            if is_certified(&r.benchmark_id, &r.run_id)? {
                kept.push(r);
            }
        }
        runs = kept;
    }
    let mut questions = Vec::new();
    for q in s.db.list_questions(None)? {
        if s.db.list_question_benchmarks(&q.question_id)?.iter().any(|b| runs.iter().any(|r| r.benchmark_id == *b))
            && s.db.ranked_theories(&q.question_id)?.contains(id)
        {
            questions.push(json!({
                "question_id": q.question_id, "title": q.title,
                "more": format!("Call get_research_question {{ question_id: \"{}\" }} for where {id} stands among that question's theories.", q.question_id),
            }));
        }
    }
    let total = runs.len();
    let more = page.more(total, "runs ", |next| format!(". Call get_theory {{ theory_id: \"{id}\", offset: {next} }} for the next {PAGE}."));
    let next = page.next(total);
    let mut rows = Vec::new();
    for r in page.cut(runs) {
        rows.push(json!({
            "run_id": r.run_id, "benchmark_id": r.benchmark_id, "model": r.model, "status": r.status,
            "certified": is_certified(&r.benchmark_id, &r.run_id)?,
            "more": format!("Call get_run {{ run_id: \"{}\" }} for its outcomes item by item.", r.run_id),
        }));
    }

    let (owner, by) = theory_owner(s, id)?;
    let mut out = serde_json::to_value(&t)?;
    out["question_id"] = json!(t.owner_question_id);
    out["owner"] = json!(owner);
    out["submitted_by"] = json!(by);
    out["logs"] = json!(s.db.list_theory_logs(id)?);
    out["model"] = json!(model);
    out["certified_only"] = json!(certified_only);
    out["results"] = json!(results);
    out["settled_on"] = json!(settled_on);
    out["needs_runs_on"] = json!(needs_runs_on);
    // the status rule's own advice, the same the rule-advice route gives
    out["implied_status"] = s.rule_advice(id).await?["implied_status"].clone();
    out["advice_only"] = json!(true);
    out["questions"] = json!(questions);
    out["runs_total"] = json!(total);
    out["runs_offset"] = json!(page.offset);
    out["runs_next"] = json!(next);
    out["runs"] = json!(rows);
    if let Some(more) = more {
        out["more"] = json!(more);
    }
    Ok(out)
}

fn too_few(n_control: usize, n_treatment: usize) -> Ci90Result {
    Ci90Result {
        n_control,
        n_treatment,
        control_mean: None,
        treatment_mean: None,
        delta_signed: None,
        ci90: None,
        df: None,
        method: None,
        verdict: "NEEDS_RUNS".into(),
        has_confidence: false,
        token_ratio: None,
        mean_agent_time_s: None,
    }
}

/// `status_guard` with the theories it names as `violations`.
async fn without_evidence(s: &LedgerService) -> LedgerResult<Value> {
    let mut out = s.status_guard().await?;
    out["violations"] = out["unbacked"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| json!({"theory_id": t["theory_id"], "status": t["current_status"], "problem": "no backing evidence cell"}))
        .collect();
    Ok(out)
}

/// A read whose page depends on who asks: `Page::or_whole`. `|s, who, i, page|` also binds whose stars are their own.
macro_rules! list_handler {
    ($ty:ident, $name:literal, $desc:literal, $input:ty, |$s:ident, $i:ident, $page:ident| $body:expr) => {
        list_handler!($ty, $name, $desc, $input, |$s, _who, $i, $page| $body);
    };
    ($ty:ident, $name:literal, $desc:literal, $input:ty, |$s:ident, $who:ident, $i:ident, $page:ident| $body:expr) => {
        pub struct $ty(Shared);
        impl Handler for $ty {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            async fn call(&self, ctx: &RequestContext, $i: $input) -> AppResult<Value> {
                let $s = self.0.svc()?;
                let $page = Page::or_whole(ctx, $i.offset, $i.limit);
                let $who = $crate::v2::star::viewer(&self.0, ctx);
                lift($body)
            }
        }
    };
}
pub(super) use list_handler;

list_handler!(ListTheories, "list_theories", "Use this for \"what theories are there?\" and \"what theories are on question Q?\". Theories ten at a time, newest first: what each claims, who put it forward, its status and the benchmarks it has runs on. Each row's more is the call that opens that theory. (REST: GET /api/v1/theories)", ListTheoriesIn,
    |s, i, page| tokio::task::spawn_blocking(move || list_theories(&s, i, page)).await.map_err(AppError::internal)?);
list_handler!(GetQuestion, "get_research_question", "Use this for \"what is the answer to question Q?\", \"which theory leads, and is it confirmed or only a lead?\", \"what should be run next to confirm it?\", \"where does theory X stand in Q?\", \"show me the leaderboard\", \"who has contributed?\", \"what is the team already running?\" (at_work) and \"show only certified results\" (certified_only: true). One question in full: what it asks, its owner, benchmarks, baseline and how each benchmark is scored, then answer, which says in plain words whether the question has an answer, then its theories in rank order, ten at a time: the ones linked to it, proposed for it or with a run recorded for it, never another question's that only shares a benchmark. Rank is the biggest effect where a theory has been tested. Beside it each theory has a standing: Established (clear gain on every benchmark of the question), Promising lead (clear gain where tested, not yet run on all the question's benchmarks), Mixed (gain on some benchmarks, no gain or harm on others), No effect (tested on every benchmark, no clear gain or harm), Harmful (clear harm where tested, no gain anywhere) or Needs runs (too few runs to say). coverage says how many of the question's benchmarks it was tested on and names the ones it was not, and leaves out every benchmark outside the question: get_theory says where a theory still needs runs across the ledger; next_step, on a Promising lead or a theory that needs runs, is what the question owner runs next, with the ids filled in, and what that settles. Each theory also has one lift combined across the benchmarks, and its result on each benchmark (verdict, certified_runs, reproduced_by); baselines says how many control runs each benchmark's baseline has and which are uncertified. contributors is who has added to the question, ranked: certified wins, winning theories owned, reproductions and runs. stars is how many people starred the question. Each theory's more is the call that opens it. Only an Established leader is an answer: report a Promising lead as leading, not confirmed, and pass on its next_step. Standing counts every run; certification is a filter, not a standing. Answers 404 if unknown. (REST: GET /api/v1/questions/{question_id})", GetQuestionIn,
    |s, who, i, page| get_question(&s, who.as_deref(), i, page).await);
sync_handler!(write UpdateQuestion, "update_research_question", "Question owner only (not_owner): change a question. Send only what changes: title, question (the statement), status (open, answered, closed, archived), benchmark_ids (the benchmarks in the question; the list replaces the old one, and every benchmark must exist: unknown_benchmark), theory_ids, baseline {arm, model} (what every theory is compared against), and scoring, which says which metric a benchmark is ranked by in this question, as {\"<benchmark_id>\": \"<scorer_id>\"}. The benchmark must be in the question (unknown_benchmark) and the metric registered on that benchmark by the benchmark's owner (scorer_not_registered). Nothing is changed unless everything sent is valid. The answer is the question as it now stands. (REST: PATCH /api/v1/questions/{question_id})", OK, QuestionOf<QuestionChange>,
    |s, c, i| update_question(s, c, &i.question_id, i.req));
list_handler!(GetTheory, "get_theory", "Use this for \"how is theory X doing?\", \"where does it still need runs?\" and \"show me its runs\". One theory in full: what it claims and who put it forward, its result on every active benchmark (verdict, change against the control, 90% interval, how many runs), the benchmarks where it is settled and the ones where it needs more runs with the next step for each, the status the results imply (advice only: nothing changes the theory's status by itself), the questions it shows on, its logs, and its runs ten at a time. model narrows to one model. certified_only counts only runs and controls a benchmark's owner certified. Answers 404 if unknown. (REST: GET /api/v1/theories/{theory_id})", GetTheoryIn,
    |s, i, page| get_theory(&s, i, page).await);
async_handler!(TheoriesWithoutEvidence, "list_theories_without_evidence", "List accepted or rejected theories without a backing evidence cell. (REST: GET /api/v1/health/status-guard)", OK, Empty,
    |s, _i| without_evidence(s));

pub struct ListQuestions(Shared);
impl Handler for ListQuestions {
    type Input = ListQuestionsIn;
    type Output = Value;
    const NAME: &'static str = "list_research_questions";
    const DESCRIPTION: &'static str = "Use this for \"what questions are there?\", \"which questions have an answer?\" and \"which only have a lead that needs confirming?\". Every research question, most settled first, ten at a time: what it asks, who owns it, its benchmarks, whether it is answered, and its leading theory with that theory's standing (Established, Promising lead, Mixed, No effect, Harmful or Needs runs), coverage (how many of the question's benchmarks it was tested on, and which it was not) and lift, and how many people starred it. sort: stars puts the most starred first. A question is answered only when its leading theory is Established; a Promising lead is leading, not confirmed. Each row's more is the call that opens that question. To find the ones on a topic, use search_research. Archived questions are left out unless include_archived or status: archived is passed. (REST: GET /api/v1/questions)";
    const SESSION: SessionUse = SessionUse::None;
    async fn call(&self, ctx: &RequestContext, mut i: ListQuestionsIn) -> AppResult<Value> {
        let s = self.0.svc()?;
        if ctx.protocol != Protocol::Rest {
            i.query = None;
        }
        let page = Page::or_whole(ctx, i.offset, i.limit);
        lift(list_questions(&s, viewer(&self.0, ctx).as_deref(), i, page).await)
    }
}

pub struct CreateQuestion(pub Shared);
impl Handler for CreateQuestion {
    type Input = CreateQuestionReq;
    type Output = Value;
    const NAME: &'static str = "create_research_question";
    const DESCRIPTION: &'static str = "Create a research question. The caller owns it; an existing question_id is refused with already_owned, and a previously deleted (tombstoned) question_id is refused with 409 QUESTION_ID_TOMBSTONED. The question's public Forgejo repo is made with it: repo_exists says whether it is there, and repo_note what to do when it is not. (REST: POST /api/v1/questions)";
    const SESSION: SessionUse = SessionUse::None;
    const REST_SUCCESS_STATUS: StatusCode = CREATED;
    const REQUIRES_AUTH: bool = true;

    fn rest_status(&self, out: &Value) -> StatusCode {
        if out.get("ok") == Some(&Value::Bool(false)) { OK } else { CREATED }
    }

    async fn call(&self, ctx: &RequestContext, input: CreateQuestionReq) -> AppResult<Value> {
        let svc = self.0.svc()?;
        let caller = caller_of(ctx);
        let named = signed_in_name(ctx);
        let ledger = svc.clone();
        let mut made = tokio::task::spawn_blocking(move || {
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
        .map_err(AppError::internal)??;
        if made["ok"] != json!(false) {
            crate::question_repo::add_to_new_question(ledger, &mut made).await;
        }
        Ok(made)
    }
}

/// Enforces question existence (404) and ownership (403) for a question's deletion.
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

pub struct DeleteQuestion(pub Shared);
impl Handler for DeleteQuestion {
    type Input = DeleteQuestionIn;
    type Output = Value;
    const NAME: &'static str = "delete_research_question";
    const DESCRIPTION: &'static str = "Question owner only (403 not_owner; 403 RUNNER_TOKEN_FORBIDDEN for runner tokens): permanently delete a question and its plan, papers, and DB links while preserving runs (detached in place with tags.question removed and tags.former_question set), reanalyses, theories (owner_question_id cleared), benchmarks, and remote repos. When runs or reanalyses exist, requires confirm=<question_id> (case-insensitive); otherwise returns 409 DELETE_CONFIRM_REQUIRED with counts and a hint. Records a tombstone so the question_id cannot be reused. Answers 404 if unknown. (REST: DELETE /api/v1/questions/{question_id})";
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
                        "applied": true,
                        "deleted": qid,
                        "question_id": qid,
                        "runs_detached": detached_run_count,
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
