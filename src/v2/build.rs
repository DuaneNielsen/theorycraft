//! Benchmark builds: starting and configuring a build, reading its task, the write-up, evidence and waivers. The standard
//! and how a build stands against it are in src/build_standard.rs, the write-up's lint in src/build_writeup.rs, the storage
//! in src/builds.rs.
//!
//! An agent's call that does something is its sign of life on the build. A read is not, whoever reads, and neither is anything
//! a person does; the two are told apart by how they signed in.
use std::sync::Arc;

use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, Protocol, RequestContext, SessionUse, Value, json};
use serde::Deserialize;
use serde_json::Map;

use super::Shared;
use super::handlers::{Reg, remember_caller, signed_in_name};
use super::refusal::lift;
use crate::build_standard::{BuildCaller, BuildState, Criterion, PILOT_NOTICE, STANDARD, criterion, has};
use crate::builds::{AppApproval, Build, BuildAnswer, BuildQuestion, EvidenceRevision, OptionSets, PilotChoice, Purpose, Waiver, Writeup, WriteupChange};
use crate::db::now_iso8601;
use crate::models::{LedgerError, LedgerResult, refused};
use crate::service::LedgerService;

const OK: StatusCode = StatusCode::OK;
const CREATED: StatusCode = StatusCode::CREATED;

const AHEAD: &str = "A build is seven steps, done one at a time. A step can hold several tasks (about twenty across the build), and you are given one task at a time. This answer is your first task. Do it, make the calls it lists, then call read_benchmark_build for the next one. Do not work ahead from memory: each task says what to run and what to record.";

/// Who is calling. A person is someone in the web app: a browser session, a page read over REST without signing in, or a
/// REST call with a token of a web app in `app.person_clients`. An agent calls over MCP or with any other bearer token.
pub(super) fn build_caller(ctx: &RequestContext, sh: &Shared) -> BuildCaller {
    let p = ctx.principal();
    let browser = !p.authenticated || is_person(sh, p);
    BuildCaller { who: p.subject.clone(), person: ctx.protocol == Protocol::Rest && browser, single_user: !sh.multi_user() }
}

/// Whether a sign-in is a person's in a web app, not an agent's.
pub(super) fn is_person(sh: &Shared, p: &emcp::Principal) -> bool {
    p.claims.get(crate::web_auth::WEB_IS_NEW_USER_CLAIM).is_some() || sh.is_person_client(&p.claims)
}

pub(super) type Refused = Value;

fn applied(extra: Value, rest: Map<String, Value>) -> Value {
    let mut out = json!({"ok": true, "applied": true});
    let o = out.as_object_mut().unwrap();
    if let Value::Object(extra) = extra {
        o.extend(extra);
    }
    o.extend(rest);
    out
}

fn text(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

fn no_build(benchmark_id: &str) -> LedgerError {
    LedgerError::NotFound(format!("no build for {benchmark_id}: call create_benchmark_build"))
}

/// The build as it stands; NotFound for an unknown benchmark or one without a build.
pub(super) fn state_of(s: &LedgerService, c: &BuildCaller, benchmark_id: &str) -> LedgerResult<BuildState> {
    let bench = s.build_bench(benchmark_id, c.single_user.then_some(c.who.as_str()))?;
    s.build_state(bench)?.ok_or_else(|| no_build(benchmark_id))
}

/// Changes a build. `change` gets the build as it is in the transaction, with the rest of the state read just before, and
/// answers with what to put in front of the receipt, or with a refusal. A refusal keeps what was changed before it: an agent
/// that was refused was there all the same.
pub(super) fn write(
    s: &LedgerService,
    c: &BuildCaller,
    benchmark_id: &str,
    change: impl FnMut(&mut BuildState) -> Result<Value, Refused>,
) -> LedgerResult<Value> {
    write_with(s, c, benchmark_id, change, BuildState::receipt)
}

/// [`write`], with a receipt of the caller's own.
pub(super) fn write_with(
    s: &LedgerService,
    c: &BuildCaller,
    benchmark_id: &str,
    mut change: impl FnMut(&mut BuildState) -> Result<Value, Refused>,
    receipt: impl FnOnce(&BuildState) -> Map<String, Value>,
) -> LedgerResult<Value> {
    let mut state = state_of(s, c, benchmark_id)?;
    let (out, arrived) = s.db.update_build(benchmark_id, |build| {
        let there = build.agent.as_ref().map(|a| a.since.clone());
        state.build = build.clone();
        let out = change(&mut state);
        *build = state.build.clone();
        Ok((out, build.agent.as_ref().map(|a| a.since.clone()) != there))
    })?;
    if out.is_ok() || arrived {
        s.build_changed(benchmark_id);
    }
    Ok(match out {
        Ok(extra) => {
            // read again: a new pilot model has other runs
            let state = state_of(s, c, benchmark_id)?;
            s.note_turn(&state)?;
            if c.person {
                s.owner_acted(&state);
            }
            applied(extra, receipt(&state))
        }
        Err(refusal) => refusal,
    })
}

/// Files evidence as the next revision for a criterion.
fn file(state: &mut BuildState, id: &str, mut evidence: Map<String, Value>, by: &str) -> i64 {
    let b = &mut state.build;
    let revision = b.evidence.get(id).and_then(|e| e["revision"].as_i64()).unwrap_or(0) + 1;
    evidence.insert("benchmark_rev".into(), json!(state.bench.rev));
    evidence.insert("recorded_by".into(), json!(by));
    evidence.insert("revision".into(), json!(revision));
    b.evidence.insert(id.to_string(), Value::Object(evidence));
    b.history.push(EvidenceRevision { criterion_id: id.to_string(), revision, by: by.to_string(), at: now_iso8601() });
    revision
}

fn create(s: &LedgerService, c: &BuildCaller, i: CreateIn) -> LedgerResult<Value> {
    let id = i.benchmark_id.as_str();
    let bench = s.build_bench(id, c.single_user.then_some(c.who.as_str()))?;
    if let Some(r) = c.not_owner(&bench, &format!("starts a build for {id}")) {
        return Ok(r);
    }
    let exists = || refused("already_exists", format!("{id} already has a build"), json!({}));
    if s.db.get_build(id)?.is_some() {
        return Ok(exists());
    }
    if i.standard.is_some_and(|x| !x.is_empty() && x != STANDARD) {
        return Ok(refused("unknown_standard", format!("known standards: {STANDARD}"), json!({})));
    }
    let (question_id, theory_id) = (i.question_id.as_deref().and_then(text), i.theory_id.as_deref().and_then(text));
    let mut linked = None;
    if let Some(q) = &question_id {
        let Some(owner) = s.db.question_owner(q)? else {
            return Ok(refused("unknown_question", format!("no question {q}"), json!({"question_id": q})));
        };
        linked = Some(c.single_user || owner.as_deref() == Some(&c.who));
    }
    if let Some(t) = &theory_id
        && s.db.get_theory(t)?.is_none()
    {
        return Ok(refused("unknown_theory", format!("no theory {t}"), json!({"theory_id": t})));
    }
    let purpose = (question_id.is_some() || theory_id.is_some()).then(|| Purpose { question_id: question_id.clone(), theory_id, linked });
    let mut build = Build {
        standard: STANDARD.into(),
        measures: i.measures.as_deref().and_then(text),
        pilot_model: i.pilot_model.as_deref().and_then(text),
        purpose: purpose.clone(),
        ..Build::default()
    };
    c.touch(&mut build);
    if !s.db.create_build(id, &build)? {
        return Ok(exists());
    }
    // The owner of both does not have to link them by hand: a build started for a question puts the benchmark in it.
    if let (Some(q), Some(true)) = (&question_id, linked) {
        let mut ids = s.db.list_question_benchmarks(q)?;
        if !ids.iter().any(|b| b == id) {
            ids.push(id.to_string());
            s.db.set_question_benchmarks(q, &ids)?;
            s.emit("ledger.updated", "", json!({"entity": "question", "id": q}));
        }
    }
    s.build_changed(id);
    let mut extra = json!({"ahead": AHEAD});
    if let Some(p) = purpose {
        extra["purpose"] = json!(p);
    }
    Ok(applied(extra, state_of(s, c, id)?.view(false, None)))
}

fn configure(s: &LedgerService, c: &BuildCaller, i: ConfigureIn) -> LedgerResult<Value> {
    let (model, measures) = (i.pilot_model.as_deref().and_then(text), i.measures.as_deref().and_then(text));
    write(s, c, &i.benchmark_id, |b| {
        if let Some(r) = c.not_owner(&b.bench, &format!("configures the build for {}", b.bench.id)) {
            return Err(r);
        }
        if model.is_none() && measures.is_none() {
            return Err(refused("FIELD_REQUIRED", "pilot_model or measures is required", json!({"field": "pilot_model"})));
        }
        c.touch(&mut b.build);
        if let Some(chosen) = &model {
            // only a person who was shown the notice says yes to it; the same model sent again takes nothing back
            if c.person && i.pilot_model_notice_shown == Some(true) {
                b.build.pilot_model_choice =
                    Some(PilotChoice { model: chosen.clone(), by: c.who.clone(), at: now_iso8601(), notice: PILOT_NOTICE.into() });
            } else {
                b.build.pilot_model_choice = b.build.pilot_model_choice.take().filter(|c| c.model == *chosen);
            }
            b.build.pilot_model = model.clone();
        }
        if measures.is_some() {
            b.build.measures = measures.clone();
        }
        Ok(json!({}))
    })
}

fn read(s: &LedgerService, c: &BuildCaller, i: ReadIn) -> LedgerResult<Value> {
    let id = i.benchmark_id.as_str();
    let state = state_of(s, c, id)?;
    s.note_turn(&state)?;
    let one = i.criterion_id.as_deref().filter(|x| !x.is_empty());
    if let Some(x) = one.filter(|x| criterion(x).is_none()) {
        return Ok(refused("unknown_criterion", format!("no criterion {x} in {STANDARD}"), json!({})));
    }
    let full = i.detail.as_deref() == Some("full");
    let mut view = state.view(full, one);
    if full
        && let (Some(now), Some(Value::Object(listening))) = (view.get_mut("now").and_then(Value::as_object_mut), s.listening(&state, c.single_user)?)
    {
        if listening["agent_listening"] == true {
            now.remove("paste");
        }
        now.extend(listening);
    }
    if let Some(left) = s.agent_stopped(&state, c)? {
        view.insert("turn".into(), json!("owner"));
        if let Some(now) = view.get_mut("now") {
            *now = left;
        }
    } else if let Some(action) = s.left_to_owner(&state, c)?
        && let Some(now) = view.get_mut("now")
    {
        now["action"] = json!(action);
    }
    Ok(Value::Object(view))
}

fn activity(s: &LedgerService, c: &BuildCaller, i: ActivityIn) -> LedgerResult<Value> {
    let (id, note) = (i.benchmark_id.as_str(), i.note.unwrap_or_default());
    let state = state_of(s, c, id)?;
    let wanted = i.waits_in_app.as_deref().and_then(text).and_then(|app| {
        let criterion_id = state.rows().iter().find(|r| r.blocks())?.criterion.id.to_string();
        Some(AppApproval { criterion_id, app, what: note.trim().to_string(), by: c.who.clone() })
    });
    // a person has no activity of their own to show; what they say goes on the agent that is there, if one is
    let shown = s.db.update_build(id, |b| {
        c.touch(b);
        if !c.person {
            if wanted.is_some() {
                // an answer on the page would settle nothing
                b.questions.pop_if(|q| q.answer.is_none());
            }
            b.agent.as_mut().expect("the agent that calls").waits_in_app = wanted.clone();
        }
        Ok(b.agent.as_mut().map(|a| a.note = note.clone()).is_some())
    })?;
    if !c.person {
        s.goes_on_with(id, c)?;
    }
    s.build_changed(id);
    Ok(json!({"ok": true, "applied": shown, "benchmark_id": id, "note": note}))
}

async fn submit_writeup(s: Arc<LedgerService>, c: BuildCaller, i: WriteupIn) -> LedgerResult<Value> {
    let id = i.benchmark_id.clone();
    let commit = i.commit.as_deref().and_then(text);
    let code = s.build_bench(&id, None)?.code;
    // asked before the transaction: a code host answers in its own time
    let commit_known = match (&code, &commit) {
        (Some(code), Some(commit)) => s.commit_exists(&code.repo, commit, code.host.as_deref()).await?,
        _ => true,
    };
    write(&s, &c, &id, |b| {
        c.touch(&mut b.build);
        if text(&i.markdown).is_none() {
            return Err(refused("missing_markdown", "markdown is the whole write-up file", json!({})));
        }
        // A benchmark with no repo yet keeps its write-up on the ledger; once it has one, the write-up is a file at a commit.
        let repo = b.bench.repo().map(str::to_owned);
        if let Some(repo) = &repo {
            let Some(commit) = &commit else {
                let reason = format!("commit is the commit of {repo} that holds the file: commit it first, then file it");
                return Err(refused("missing_commit", reason, json!({})));
            };
            if !commit_known {
                return Err(refused("unknown_commit", format!("{repo} has no commit {commit}"), json!({"repo": repo, "commit": commit})));
            }
        }
        let mut fields = crate::build_writeup::lint(&i.markdown, &b.bench.id).map_err(|problems| {
            let (n, s) = (problems.len(), if problems.len() > 1 { "s" } else { "" });
            refused("lint_failed", format!("The write-up has {n} problem{s}. Fix the file and submit it again."), json!({"problems": problems}))
        })?;
        fields.insert("repo".into(), json!(repo));
        fields.insert("commit".into(), json!(commit));
        fields.insert("path".into(), json!(i.path.as_deref().and_then(text).unwrap_or_else(|| "BENCHMARK.md".into())));
        fields.insert("markdown".into(), json!(i.markdown));
        let revision = file(b, "CONSTRUCT", fields, &c.who);
        b.build.writeup = Writeup::default();
        Ok(json!({"lint": "passed", "revision": revision}))
    })
}

fn record_evidence(s: &LedgerService, c: &BuildCaller, i: EvidenceIn) -> LedgerResult<Value> {
    let Some(crit) = criterion(&i.criterion_id) else {
        state_of(s, c, &i.benchmark_id)?;
        s.touch_build(&i.benchmark_id, c)?;
        return Err(LedgerError::NotFound(format!("unknown criterion: {}", i.criterion_id)));
    };
    let given = &i.evidence;
    write(s, c, &i.benchmark_id, |b| {
        c.touch(&mut b.build);
        let id = crit.id;
        if !crit.applies(&b.bench) {
            let class = b.bench.class.as_deref().unwrap_or("null");
            return Err(refused("not_applicable", format!("{id} does not apply to a {class} benchmark"), json!({})));
        }
        if id == "CONSTRUCT" {
            let reason = "The write-up is a markdown file: call submit_writeup with the whole file";
            return Err(refused("writeup_criterion", reason, json!({})));
        }
        if let Some(q) = crit.queue {
            let reason = format!("{id} is met by verdicts in the {q} queue: call submit_review");
            return Err(refused("review_criterion", reason, json!({"queue": q})));
        }
        if crit.observed() {
            let gap = b.observed_gap(crit).unwrap_or_else(|| "it is already met".into());
            return Err(refused("observed_criterion", format!("{id} is measured from the ledger and cannot be attested: {gap}"), json!({})));
        }
        if b.bench.repo().is_none() {
            let reason = format!(
                "{} has no code yet, and evidence points at files in its repo: push the repo and attach it with update_benchmark (code_ref), then record this",
                b.bench.id
            );
            return Err(refused("no_code", reason, json!({"benchmark_id": b.bench.id})));
        }
        let lacks = |missing: Vec<&str>| refused("missing_evidence_fields", format!("{id} needs: {}", missing.join(", ")), json!({"missing": missing}));
        if !has(given.get("ref")) {
            return Err(lacks(vec!["ref"]));
        }
        if let Some(problem) = b.evidence_problem(crit, given) {
            return Err(refused("evidence_fails_criterion", format!("{id}: {problem}"), json!({"criterion_id": id})));
        }
        let mut evidence = b.partial(id);
        let earlier = evidence.get("ref").cloned();
        evidence.extend(given.clone());
        if let Some(earlier) = earlier.filter(|r| !crit.parts.is_empty() && has(Some(r)) && *r != given["ref"]) {
            // the parts were recorded from different files: keep every one
            let mut refs: Vec<Value> = Vec::new();
            for r in [earlier, given["ref"].clone()].into_iter().flat_map(|r| if let Value::Array(a) = r { a } else { vec![r] }) {
                if !refs.contains(&r) {
                    refs.push(r);
                }
            }
            evidence.insert("ref".into(), Value::Array(refs));
        }
        let missing: Vec<&str> = crit.fields.iter().copied().filter(|f| !has(evidence.get(*f))).collect();
        if missing.is_empty() {
            b.build.partial.remove(id);
            file(b, id, evidence, &c.who);
            return Ok(json!({}));
        }
        if crit.parts.is_empty() {
            return Err(lacks(missing));
        }
        // One task records one part; the check is met when the last part is in.
        evidence.insert("benchmark_rev".into(), json!(b.bench.rev));
        b.build.partial.insert(id.to_string(), Value::Object(evidence));
        let recorded: Vec<&String> = given.keys().filter(|f| *f != "ref").collect();
        Ok(json!({"recorded": recorded, "still_needed": missing}))
    })
}

fn request_change(s: &LedgerService, c: &BuildCaller, i: ChangeIn) -> LedgerResult<Value> {
    write(s, c, &i.benchmark_id, |b| {
        if let Some(r) = c.not_owner(&b.bench, "asks for changes to this write-up") {
            return Err(r);
        }
        if !b.build.evidence.contains_key("CONSTRUCT") {
            return Err(no_draft());
        }
        if text(&i.text).is_none() {
            return Err(refused("missing_text", "say what to change", json!({})));
        }
        c.touch(&mut b.build);
        b.build.writeup = Writeup { accepted: false, pending: Some(WriteupChange { text: i.text.clone(), by: c.who.clone(), at: now_iso8601() }) };
        Ok(json!({}))
    })
}

fn no_draft() -> Refused {
    refused("no_draft", "there is no draft write-up yet", json!({}))
}

fn ask(s: &LedgerService, c: &BuildCaller, i: AskIn) -> LedgerResult<Value> {
    write(s, c, &i.benchmark_id, |b| {
        c.touch(&mut b.build);
        let Some(text) = text(&i.question) else {
            return Err(refused("missing_text", "say what the owner has to decide", json!({})));
        };
        let Some(criterion_id) = b.rows().iter().find(|r| r.blocks()).map(|r| r.criterion.id.to_string()) else {
            return Err(refused("build_done", "nothing is left to decide: all seven steps are done", json!({})));
        };
        let options: Vec<String> = i.options.iter().flatten().filter_map(|o| self::text(o)).collect();
        let sets = i.sets.clone().unwrap_or_default();
        if let Some(problem) = sets_problem(criterion(&criterion_id).expect("a criterion of the standard"), &options, &sets) {
            return Err(refused("option_sets_invalid", problem, json!({"field": "sets"})));
        }
        // the page asks for one thing at a time, the last
        if let Some(a) = &mut b.build.agent {
            a.waits_in_app = None;
        }
        let asked = &mut b.build.questions;
        asked.pop_if(|q| q.answer.is_none());
        asked.push(BuildQuestion {
            criterion_id,
            text: if sets.iter().any(|s| s.pilot_model.is_some()) { format!("{text}\n\n{PILOT_NOTICE}") } else { text },
            options: options.clone(),
            sets: sets.clone(),
            by: c.who.clone(),
            at: now_iso8601(),
            answer: None,
            stood: None,
            left: false,
        });
        Ok(json!({}))
    })
}

/// What is wrong with what the options of a question set: the page shows the option, so it has to say what it sets.
fn sets_problem(c: &Criterion, options: &[String], sets: &[OptionSets]) -> Option<String> {
    if sets.is_empty() {
        return None;
    }
    if sets.len() != options.len() {
        return Some(format!("sets needs one entry for each option, {{}} for one that sets nothing: {} options, {} entries", options.len(), sets.len()));
    }
    let allowed: &[&str] = match c.id {
        "CONSTRUCT" => &["accept_writeup"],
        "SCORING-SETUP" => &["pilot_model"],
        "ENGINE" => &["inference_engine", "delta_min", "delta_min_mode"],
        "DELTA-MIN" => &["delta_min", "delta_min_mode"],
        "PILOT-AUDIT" | "DEAD-ITEMS" => &["hand_review"],
        _ => &[],
    };
    for (option, set) in options.iter().zip(sets) {
        for (field, value) in json!(set).as_object().unwrap() {
            if !allowed.contains(&field.as_str()) {
                return Some(format!("{field} is not what the owner decides at {}; there it is {}", c.id, if allowed.is_empty() { "nothing".into() } else { allowed.join(", ") }));
            }
            let said = match (field.as_str(), value) {
                ("pilot_model" | "inference_engine", Value::String(name)) => !name.trim().is_empty() && option.contains(name.as_str()),
                ("delta_min", _) => set.delta_min.is_some_and(|d| option.contains(&d.to_string()) || option.contains(&format!("{}%", d * 100.0))),
                _ => true,
            };
            if !said {
                return Some(format!("the option \"{option}\" sets {field} to {value} and does not say so: the owner sees only the option"));
            }
        }
        if set.inference_engine.as_deref().is_some_and(|e| !crate::inference::ENGINES.contains(&e)) {
            return Some(format!("inference_engine must be one of {}", crate::inference::ENGINES.join(", ")));
        }
        if set.delta_min_mode.as_deref().is_some_and(|m| !["absolute", "relative"].contains(&m)) || (set.delta_min_mode.is_some() && set.delta_min.is_none()) {
            return Some("delta_min_mode is absolute or relative, and goes with delta_min".into());
        }
    }
    None
}

/// Carries out what the option the owner picked sets: their click on the page, so it is theirs and no agent's call. None when
/// it was done, or the refusal that stopped it.
async fn carry_out(s: &LedgerService, c: &BuildCaller, id: &str, queue: Option<&str>, set: &OptionSets) -> LedgerResult<Option<Refused>> {
    let benchmark_id = id.to_string();
    let done = if set.accept_writeup == Some(true) {
        accept(s, c, BenchmarkIn { benchmark_id })?
    } else if let Some(model) = &set.pilot_model {
        let notice = Some(true); // the question ends with it
        configure(s, c, ConfigureIn { benchmark_id, pilot_model: Some(model.clone()), pilot_model_notice_shown: notice, measures: None, asker: None })?
    } else if let (Some(true), Some(queue)) = (set.hand_review, queue) {
        super::review::hand_to_agent(s, c, id, queue)?
    } else if set.inference_engine.is_some() || set.delta_min.is_some() {
        super::benchmark::set_sensitivity(s, c, id, set).await?
    } else {
        json!({})
    };
    Ok((done["ok"] == false).then_some(done))
}

async fn answer(s: &LedgerService, c: &BuildCaller, i: AnswerIn) -> LedgerResult<Value> {
    let mut extra = json!({});
    let state = state_of(s, c, &i.benchmark_id)?;
    let rows = state.rows();
    let asked = state.question(rows.iter().find(|r| r.blocks())).filter(|q| q.answer.is_none());
    if let Some(q) = asked.filter(|_| c.person && c.not_owner(&state.bench, "answers").is_none())
        && let Some(set) = q.options.iter().position(|o| o.trim() == i.text.trim()).and_then(|n| q.sets.get(n)).filter(|s| !s.is_empty())
    {
        let queue = criterion(&q.criterion_id).and_then(|c| c.queue);
        match carry_out(s, c, &i.benchmark_id, queue, set).await? {
            None => extra["set"] = json!(set),
            // the answer stands all the same, and is the agent's to apply
            Some(refusal) => extra["not_set"] = refusal,
        }
    }
    let carried_out = extra.get("set").is_some();
    write(s, c, &i.benchmark_id, |b| {
        if let Some(r) = c.not_owner(&b.bench, "answers a question about this build") {
            return Err(r);
        }
        let open = |q: &BuildQuestion| q.answer.is_none();
        // with the decision carried out, another check may be in hand
        if !b.question(b.rows().iter().find(|r| r.blocks())).is_some_and(open) && !(carried_out && b.build.questions.last().is_some_and(open)) {
            return Err(refused("no_question", "no question is waiting for an answer on this build", json!({})));
        }
        let Some(text) = text(&i.text) else {
            return Err(refused("missing_text", "say what the answer is", json!({})));
        };
        c.touch(&mut b.build);
        let by_kind = if c.person { "human" } else { "agent" }.to_string();
        let given = BuildAnswer { text, by: c.who.clone(), by_kind, at: now_iso8601() };
        let question = b.build.questions.last().expect("the question found above");
        let stood = b.standing(criterion(&question.criterion_id).expect("a criterion of the standard"));
        let question = b.build.questions.last_mut().expect("the question found above");
        (question.answer, question.stood) = (Some(given), (!carried_out).then_some(stood));
        Ok(extra.clone())
    })
}

fn accept(s: &LedgerService, c: &BuildCaller, i: BenchmarkIn) -> LedgerResult<Value> {
    write(s, c, &i.benchmark_id, |b| {
        if let Some(r) = c.not_owner(&b.bench, "accepts this write-up") {
            return Err(r);
        }
        if !b.build.evidence.contains_key("CONSTRUCT") {
            return Err(no_draft());
        }
        if let Some(p) = &b.build.writeup.pending {
            return Err(refused("change_pending", "a change was asked for and has not been applied yet", json!({"pending": p})));
        }
        c.touch(&mut b.build);
        b.build.writeup.accepted = true;
        Ok(json!({}))
    })
}

fn waive(s: &LedgerService, c: &BuildCaller, i: WaiveIn) -> LedgerResult<Value> {
    let bench = state_of(s, c, &i.benchmark_id)?.bench;
    if let Some(r) = c.not_owner(&bench, "waives a criterion on") {
        return Ok(r);
    }
    if criterion(&i.criterion_id).is_none() {
        return Err(LedgerError::NotFound(format!("unknown criterion: {}", i.criterion_id)));
    }
    if text(&i.reason).is_none() {
        return Ok(refused("missing_reason", "a waiver needs a reason", json!({})));
    }
    write(s, c, &i.benchmark_id, |b| {
        c.touch(&mut b.build);
        b.build.waivers.insert(i.criterion_id.clone(), Waiver { by: c.who.clone(), reason: i.reason.clone() });
        Ok(json!({}))
    })
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateIn {
    /// The benchmark.
    benchmark_id: String,
    /// The owner's one line on what the benchmark should measure. The agent writes the write-up from it.
    measures: Option<String>,
    /// The model the trial runs use. Can be set later.
    pilot_model: Option<String>,
    /// The build standard. Default mvb-v1.
    standard: Option<String>,
    /// The research question this benchmark is being built to answer, when there is one.
    question_id: Option<String>,
    /// The theory that prompted it, when there is one.
    theory_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ConfigureIn {
    /// The benchmark.
    benchmark_id: String,
    /// The model the trial runs use.
    pilot_model: Option<String>,
    /// The app sends true with pilot_model when the page showed the owner pilot_model_notice (read_benchmark_build, detail "full") where they chose. The pilot task then says that the owner knew what the runs send. From an agent it counts for nothing.
    pilot_model_notice_shown: Option<bool>,
    /// The owner's one line on what the benchmark should measure.
    measures: Option<String>,
    /// Who is choosing. Default agent; the app sends human.
    #[serde(rename = "as")]
    asker: Option<Asker>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReadIn {
    /// The benchmark.
    benchmark_id: String,
    /// Leave out for the task in hand. "full" adds who is on the build, the write-up's history, readiness and every check.
    #[schemars(extend("enum" = ["full", null]))]
    detail: Option<String>,
    /// Add one check with its evidence to the answer.
    criterion_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ActivityIn {
    /// The benchmark.
    benchmark_id: String,
    /// One line on what you are doing now. Shown to the owner in the app.
    note: Option<String>,
    /// The name of the app you run in, such as Codex, when that app refused what you were about to do and wants the person's approval there. The build is then the owner's turn, and the page sends them to that app; note says what there is to approve. It ends with your next note without it, or when a run starts or reports.
    waits_in_app: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct AskIn {
    /// The benchmark.
    benchmark_id: String,
    /// The question, written for someone who has seen nothing else: what has to be decided, why, and what you recommend.
    question: String,
    /// The answers to choose from. Leave out for a question to be answered in words.
    options: Option<Vec<String>>,
    /// What picking each option decides, one entry for each option, {} for one that decides nothing. The owner's click then carries it out at once, as their own decision, and there is nothing for you to apply. Use it whenever the question is for a decision of the owner's: accept_writeup, pilot_model, hand_review, inference_engine, delta_min. The option must name the model, the engine or the number it sets.
    sets: Option<Vec<OptionSets>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct AnswerIn {
    /// The benchmark.
    benchmark_id: String,
    /// The answer: one of the options, or the owner's own words.
    text: String,
    /// Who is answering. Default agent; the app sends human.
    #[serde(rename = "as")]
    asker: Option<Asker>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WriteupIn {
    benchmark_id: String,
    /// The whole file.
    markdown: String,
    /// The commit of the benchmark's repo that holds this file. Leave out when the benchmark has no repo yet.
    commit: Option<String>,
    /// Path in the benchmark repo. Default BENCHMARK.md.
    path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct EvidenceIn {
    /// The benchmark.
    benchmark_id: String,
    /// The check this is evidence for.
    #[schemars(extend("enum" = ["REFERENCE-SOLUTIONS", "ISOLATION", "GRADER-CONTROLS"]))]
    criterion_id: String,
    /// The fields the check asks for; the task for that check lists them with an example. Always includes ref: where the artifact is, as a repo path and commit.
    evidence: Map<String, Value>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum Asker {
    Human,
    Agent,
}

#[derive(Deserialize, JsonSchema)]
pub struct ChangeIn {
    /// The benchmark.
    benchmark_id: String,
    /// What to change, in the owner's own words.
    text: String,
    /// Who is asking. Default agent; the app sends human.
    #[serde(rename = "as")]
    asker: Option<Asker>,
}

#[derive(Deserialize, JsonSchema)]
pub struct BenchmarkIn {
    /// The benchmark.
    benchmark_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaiveIn {
    /// The benchmark.
    benchmark_id: String,
    /// The check to waive.
    criterion_id: String,
    /// Why this benchmark can do without it. Shown wherever its readiness is shown.
    reason: String,
}

impl BuildCaller {
    /// This caller, or a person when the call says it was made for one: the app sends `as: human`.
    pub(super) fn acting_as(&self, asker: Option<&Asker>) -> BuildCaller {
        BuildCaller { person: self.person || matches!(asker, Some(Asker::Human)), ..self.clone() }
    }
}

/// A build operation. `|s, c, i|` binds the service, the caller (see `build_caller`) and the input; `async` is for a body
/// that awaits.
macro_rules! build_handler {
    ($auth:literal, $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        build_handler!(@impl $auth, $ty, $name, $desc, $status, $input, |$s, $c, $i| {
            tokio::task::spawn_blocking(move || {
                let ($s, $c): (&LedgerService, &BuildCaller) = (&$s, &$c);
                $body
            })
            .await
            .map_err(AppError::internal)?
        });
    };
    ($auth:literal, $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, async |$s:ident, $c:ident, $i:ident| $body:expr) => {
        build_handler!(@impl $auth, $ty, $name, $desc, $status, $input, |$s, $c, $i| $body.await);
    };
    (@impl $auth:literal, $ty:ident, $name:literal, $desc:literal, $status:expr, $input:ty, |$s:ident, $c:ident, $i:ident| $body:expr) => {
        struct $ty(Shared);
        impl Handler for $ty {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            const REST_SUCCESS_STATUS: StatusCode = $status;
            const REQUIRES_AUTH: bool = $auth;
            fn rest_status(&self, out: &Value) -> StatusCode {
                if out.get("ok") == Some(&Value::Bool(false)) { OK } else { $status }
            }
            async fn call(&self, ctx: &RequestContext, $i: $input) -> AppResult<Value> {
                let $c = build_caller(ctx, &self.0);
                if !$c.single_user && !ctx.principal().authenticated && !$c.person {
                    // the page reads without signing in; an agent has to say who it is, or nobody could see that it is there
                    return Err(AppError::domain(emcp::ErrorCode::new("UNAUTHORIZED"), "not authenticated: sign in first")
                        .with_http_status(StatusCode::UNAUTHORIZED));
                }
                let $s = self.0.svc()?;
                if $auth {
                    let (svc, named) = ($s.clone(), signed_in_name(ctx));
                    tokio::task::spawn_blocking(move || remember_caller(&svc, named)).await.map_err(AppError::internal)?;
                }
                lift($body)
            }
        }
    };
}

// For the run tools (runs.rs), whose calls are a sign of life on the build as well.
pub(super) use build_handler;

build_handler!(true, CreateBuild, "create_benchmark_build", "Owner only: start a build for a benchmark that exists (create_benchmark), against a standard (default mvb-v1). Say what it is for when it is built to test something: question_id, and theory_id when one theory prompted it; the build keeps them as its purpose, and when you also own the question the benchmark is linked to it (purpose.linked). Optional: measures, one sentence on what the benchmark should measure, which the agent drafting the write-up starts from; pilot_model, the model the pilot CONTROL runs use. Answers like read_benchmark_build: the task for the first step and the seven steps. (REST: POST /api/v1/benchmarks/{benchmark_id}/build)", CREATED, CreateIn,
    |s, c, i| create(s, c, i));
build_handler!(true, ConfigureBuild, "configure_benchmark_build", "Owner only: choose the model the pilot CONTROL runs use (pilot_model), and optionally restate what the benchmark should measure (measures). Everything else in the scoring step is the benchmark's own configuration and is set with the existing tools: update_benchmark (official_scorer), update_benchmark (inference_engine), update_benchmark (delta_min), and the REST routes PATCH /api/v1/benchmarks/{benchmark_id}/class and /control-type. (REST: PATCH /api/v1/benchmarks/{benchmark_id}/build)", OK, ConfigureIn,
    |s, c, i| configure(s, &c.acting_as(i.asker.as_ref()), i));
build_handler!(false, ReadBuild, "read_benchmark_build", "Read a build and get the task to do now. Three things come back: steps (the seven step titles, marked done or now), turn (agent or owner) and task, for the step in hand only. task has what_you_need_to_know (the goal and why it matters, what to do, what every field means with examples, what a bad one looks like), success (what done looks like) and calls_to_make (the calls expected, filled in with a worked example). Calls that record work answer with a short receipt and no task: call this again for the next one. Optional: criterion_id for one check with its evidence; detail: \"full\" for everything the app's screen shows (who is on the build, the write-up's history, readiness and every check). (REST: GET /api/v1/benchmarks/{benchmark_id}/build)", OK, ReadIn,
    |s, c, i| read(s, c, i));
build_handler!(true, SetActivity, "set_build_activity", "Say in a few words what you are doing on the current step. The app shows it in the agent-working box. (REST: PUT /api/v1/benchmarks/{benchmark_id}/build/activity)", OK, ActivityIn,
    |s, c, i| activity(s, c, i));
build_handler!(true, SubmitWriteup, "submit_writeup", "File the benchmark's write-up: the markdown file in its repo that says what the benchmark measures. Required: benchmark_id and markdown (the whole file). commit (the commit of the benchmark's repo that holds this file, so each revision of the write-up points at one exact version of it) is required once the benchmark has a repo; a benchmark with no code yet files the text alone. Optional: path (where it lives in the repo; default BENCHMARK.md). A commit the benchmark's repo does not have is refused. The file is linted before it is accepted: a title, then five sections in order (What it measures, Two examples, How far the claim goes, How to read a score, Sources), none empty, no placeholders, exactly two examples each under its own \"### \" heading, sources as a list, and a \"Generality:\" line naming one of distribution, task, domain, general. A file that fails is refused with every problem and its line number; nothing is stored. A file that passes becomes the next revision of the write-up and goes to the owner, and the app shows it as written. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/writeup)", OK, WriteupIn,
    async |s, c, i| submit_writeup(s, c, i));
build_handler!(true, RecordEvidence, "record_build_evidence", "Record the evidence for one attested or measured criterion against the current benchmark version. Measured evidence is checked against the bar. Recording the write-up (CONSTRUCT) again makes a new draft for the owner to accept. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/criteria/{criterion_id}/evidence)", OK, EvidenceIn,
    |s, c, i| record_evidence(s, c, i));
build_handler!(true, RequestChange, "request_writeup_change", "Owner only: ask for a change to the draft write-up, in words. The turn goes back to the agent with the instruction attached. The app sends this when the owner presses Send. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/writeup/change-request)", OK, ChangeIn,
    |s, c, i| request_change(s, &c.acting_as(i.asker.as_ref()), i));
build_handler!(true, AskQuestion, "ask_build_question", "Ask the owner to decide something you cannot, about the step in hand: one question in plain words, with options when there are a few clear answers. The build becomes the owner's turn and shows them your question; the answer is in question when you read the build. Ask here, not only in the chat or in a plan of your own. Asking again before the answer replaces the question. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/question)", OK, AskIn,
    |s, c, i| ask(s, c, i));
build_handler!(true, AnswerQuestion, "answer_build_question", "Owner only: answer the question an agent asked on the build. The app sends this when the owner answers there. An agent calls it only to pass on what the owner said in the chat, in the owner's own words, never with an answer of its own. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/question/answer)", OK, AnswerIn,
    async |s, c, i| answer(&s, &c.acting_as(i.asker.as_ref()), i));
build_handler!(true, AcceptWriteup, "accept_writeup", "Owner only: accept the current draft write-up. The write-up step is then done. Call it only when the owner has read the draft and said it is right, in their own words (\"looks right\", \"accept it\"). \"Go ahead\" or silence is not an acceptance, and an agent never accepts a draft on its own judgment: after submit_writeup, stop and show the owner the draft. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/writeup/accept)", OK, BenchmarkIn,
    |s, c, i| accept(s, c, i));
build_handler!(true, WaiveCriterion, "waive_build_criterion", "Owner only: waive one criterion with a reason. It stops blocking and reads as waived. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/criteria/{criterion_id}/waive)", OK, WaiveIn,
    |s, c, i| waive(s, c, i));

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    const BUILD: &str = "/api/v1/benchmarks/{benchmark_id}/build";
    reg.both(CreateBuild(sh.clone()), Method::POST, BUILD)
        .both(ConfigureBuild(sh.clone()), Method::PATCH, BUILD)
        .both(ReadBuild(sh.clone()), Method::GET, BUILD)
        .both(SetActivity(sh.clone()), Method::PUT, "/api/v1/benchmarks/{benchmark_id}/build/activity")
        .both(SubmitWriteup(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/writeup")
        .both(RecordEvidence(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/criteria/{criterion_id}/evidence")
        .both(RequestChange(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/writeup/change-request")
        .both(AskQuestion(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/question")
        .both(AnswerQuestion(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/question/answer")
        .both(AcceptWriteup(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/writeup/accept")
        .both(WaiveCriterion(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/criteria/{criterion_id}/waive")
}