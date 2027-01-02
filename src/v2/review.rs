//! The review queues of a benchmark build: reading one, sending verdicts, handing one to the agent. What is in a queue and
//! how it counts towards the build are in src/build_standard.rs, the storage in src/builds.rs.
//!
//! The judge's verdicts leave the server only once enough outputs are labelled: the page and an agent read the same answer.
use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, RequestContext, SessionUse, Value, json};
use serde::Deserialize;
use serde_json::Map;

use super::Shared;
use super::build::{Asker, Refused, build_caller, build_handler, state_of, write, write_with};
use super::handlers::{Reg, remember_caller, signed_in_name};
use super::refusal::lift;
use crate::build_standard::{BuildCaller, BuildState, Criterion, FAIR_ITEM, JudgeSample, criterion, fix_or_drop};
use crate::builds::{Finding, Review};
use crate::db::now_iso8601;
use crate::models::{LedgerResult, refused};
use crate::service::LedgerService;

const OK: StatusCode = StatusCode::OK;

/// A review queue: the criterion its verdicts meet, the verdicts it takes, and those that need a note.
struct Queue {
    name: &'static str,
    criterion: &'static str,
    verdicts: &'static [&'static str],
    needs_note: &'static [&'static str],
}

const QUEUES: &[Queue] = &[
    Queue { name: ITEMS, criterion: "ITEM-REVIEW", verdicts: &["fair", "unfair"], needs_note: &[] },
    Queue {
        name: "pilot_audit",
        criterion: "PILOT-AUDIT",
        verdicts: &["outcome_right", "grader_error", "infra_error"],
        needs_note: &["grader_error", "infra_error"],
    },
    Queue {
        name: "dead_items",
        criterion: "DEAD-ITEMS",
        verdicts: &["hard_but_valid", "broken"],
        needs_note: &["hard_but_valid", "broken"],
    },
    Queue { name: JUDGE, criterion: "JUDGE-LABELS", verdicts: &["pass", "fail", "cant_tell"], needs_note: &[] },
];
/// The queue whose verdicts follow from findings.
const ITEMS: &str = "item_review";
/// The queue only a person works.
const JUDGE: &str = "judge_labels";

impl Queue {
    fn named(name: &str) -> Result<&'static Queue, Refused> {
        QUEUES.iter().find(|q| q.name == name).ok_or_else(|| {
            let names: Vec<&str> = QUEUES.iter().map(|q| q.name).collect();
            refused("unknown_queue", format!("queues: {}", names.join(", ")), json!({}))
        })
    }

    fn criterion(&self) -> &'static Criterion {
        criterion(self.criterion).expect("a criterion of the standard")
    }
}

/// What there is to say of each entry before its review, in the order of the queue's entries. `transcripts` says where the
/// record of an outcome is, for the run the grader check reads.
fn about(b: &BuildState, queue: &str, transcripts: Option<(String, String)>) -> Vec<Value> {
    match queue {
        ITEMS => b.items_checked().into_iter().map(|i| json!({"split": i.split})).collect(),
        "pilot_audit" => {
            let of = |(run, (item, status)): (&str, &(String, String))| {
                let mut out = json!({"run_id": run, "item_id": item, "outcome": status});
                if let Some((repo, commit)) = &transcripts {
                    out["transcript"] = json!(format!("logs/pilot/{}/{item}.md, a file in your checkout of {repo} (commit {commit})", run));
                }
                out
            };
            b.audited().into_iter().map(of).collect()
        }
        JUDGE => {
            let of = |s: &JudgeSample| {
                let mut out = json!({"output": s.output});
                for (key, text) in [("task", &s.task), ("rubric", &s.rubric)] {
                    if let Some(text) = text {
                        out[key] = json!(text);
                    }
                }
                out
            };
            b.judge_sample().into_iter().map(of).collect()
        }
        _ => b.queue(queue).entries.iter().map(|_| json!({})).collect(),
    }
}

fn read(s: &LedgerService, c: &BuildCaller, i: ReadIn) -> LedgerResult<Value> {
    let id = i.benchmark_id.as_str();
    let b = state_of(s, c, id)?;
    let q = match Queue::named(&i.queue) {
        Ok(q) => q,
        Err(refusal) => return Ok(refusal),
    };
    let mut queues = Vec::new();
    if q.criterion().applies(&b.bench) {
        let audited = b.controls.first().filter(|_| q.name == "pilot_audit");
        let run = audited.map(|r| s.db.run_provenance(&r.run_id)).transpose()?.flatten();
        let state = b.queue(q.name);
        let revealed = if q.name == JUDGE && b.judge_revealed() { b.judge_sample() } else { Vec::new() };
        let entries: Vec<Value> = state
            .entries
            .iter()
            .zip(about(&b, q.name, run.and_then(|r| r.code_repo.zip(r.code_commit))))
            .enumerate()
            .map(|(n, (entry, mut out))| {
                let given = state.reviews.get(entry.as_str());
                out["entry_id"] = json!(entry);
                out["reviewed"] = json!(given.is_some());
                if let Some(r) = given {
                    out["verdict"] = json!(r.verdict);
                    out["note"] = json!(r.note);
                    if q.name == ITEMS {
                        out["findings"] = json!(r.findings);
                    }
                    out["by"] = json!(r.by);
                    out["by_kind"] = json!(r.by_kind);
                    if let Some(s) = revealed.get(n) {
                        out["judge_verdict"] = json!(s.judge_verdict);
                    }
                }
                out
            })
            .collect();
        let mut how = q.criterion().how_to();
        let fix = fix_or_drop(&b.to_fix(q.criterion()));
        if fix.is_none() {
            how["then"] = json!(if q.name == ITEMS {
                "Send each item in a call of its own when you have judged it, with submit_review { benchmark_id, queue: \"item_review\", reviews: [{ entry_id, note, findings: [{ criterion, severity, note }] }] }. The item's own note is one sentence on what you tried or read to judge it, also when nothing is wrong. findings is [] then.".into()
            } else {
                format!("Send verdicts with submit_review {{ benchmark_id, queue: \"{}\", reviews: [{{ entry_id, verdict, note }}] }}, as you go or in batches.", q.name)
            });
        }
        let mut out = json!({
            "queue": q.name,
            "criterion_id": q.criterion,
            "how_to_review": how,
            "verdicts": q.verdicts,
            "pending": state.open().len(),
            "handed_to_agent": !b.owners_turn(q.criterion()),
            "entries": entries,
        });
        out.as_object_mut().unwrap().extend(state.observed());
        if q.name == ITEMS {
            (out["criteria"], out["severities"]) = (json!(FAIR_ITEM.criteria), json!(FAIR_ITEM.severities));
        }
        if let Some(fix) = fix {
            out["next"] = json!(format!(
                "Every item in the queue has its verdict. What is left is not more judging but work: {fix}. Call read_benchmark_build {{ benchmark_id: \"{id}\" }} for your task."
            ));
        }
        queues.push(out);
    }
    Ok(json!({"benchmark_id": id, "benchmark_rev": b.bench.rev, "queues": queues}))
}

/// The verdict on each of these entries, or why they cannot be taken. An agent says of each item what it did to judge it; a
/// person need not.
fn verdicts(b: &BuildState, q: &Queue, person: bool, reviews: &[ReviewIn]) -> Result<Vec<String>, Refused> {
    if reviews.is_empty() {
        return Err(refused("no_reviews", "reviews is empty", json!({})));
    }
    let entries = b.queue(q.name).entries;
    let blank = |text: &str| text.trim().is_empty();
    let one = |r: &ReviewIn| {
        let at = json!({"entry_id": r.entry_id});
        if !entries.contains(&r.entry_id) {
            return Err(refused("unknown_entry", format!("{} is not in the {} queue for {}", r.entry_id, q.name, b.bench.rev), at));
        }
        // On an item an empty list of findings says that nothing is wrong.
        let nothing_wrong = (q.name == ITEMS && r.findings.is_some()).then_some("fair");
        let Some(verdict) = r.verdict.as_deref().or(nothing_wrong).filter(|v| q.verdicts.contains(v)) else {
            return Err(refused("unknown_verdict", format!("{} takes: {}", q.name, q.verdicts.join(", ")), at));
        };
        if q.name == ITEMS {
            let verdict = verdict_on_item(verdict, r.findings.as_deref().unwrap_or_default(), at.clone())?;
            if !person && r.note.as_deref().is_none_or(blank) {
                let reason = format!(
                    "{} needs a note: one sentence on what you tried or read to judge it, for example \"Ran a second right answer, sorted the other way: the grader passed it.\" Send a note with every item, also when findings is []",
                    r.entry_id
                );
                return Err(refused("note_required", reason, at));
            }
            return Ok(verdict);
        }
        if q.needs_note.contains(&verdict) && r.note.as_deref().is_none_or(blank) {
            return Err(refused("note_required", format!("a {verdict} verdict needs a note"), at));
        }
        Ok(verdict.to_string())
    };
    reviews.iter().map(one).collect()
}

/// What the findings on an item make of it, whatever verdict was sent with them. Without one it cannot be unfair.
fn verdict_on_item(sent: &str, findings: &[Finding], at: Value) -> Result<String, Refused> {
    let criteria = || FAIR_ITEM.criteria.iter().map(|c| format!("{} ({})", c.id, c.name)).collect::<Vec<_>>().join(", ");
    let severities = || FAIR_ITEM.severities.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", ");
    if findings.is_empty() && sent == "unfair" {
        let reason = format!("an unfair item needs what is wrong with it: findings [{{criterion, severity, note}}]. criterion: {}. severity: {}", criteria(), severities());
        return Err(refused("finding_required", reason, at));
    }
    for f in findings {
        if !FAIR_ITEM.criteria.iter().any(|c| c.id == f.criterion) {
            return Err(refused("unknown_criterion", format!("a finding names one of these criteria: {}", criteria()), at));
        }
        if !FAIR_ITEM.severities.iter().any(|s| s.id == f.severity) {
            return Err(refused("unknown_severity", format!("a finding has one of these severities: {}", severities()), at));
        }
        if f.note.trim().is_empty() {
            return Err(refused("note_required", "a finding needs a note", at));
        }
    }
    Ok(if FAIR_ITEM.must_fix(findings).is_empty() { "fair" } else { "unfair" }.into())
}

fn submit(s: &LedgerService, c: &BuildCaller, i: SubmitIn) -> LedgerResult<Value> {
    let id = i.benchmark_id.as_str();
    let kind = if c.person { "human" } else { "agent" };
    let change = |b: &mut BuildState| {
        c.touch(&mut b.build);
        let q = Queue::named(&i.queue)?;
        if !q.criterion().applies(&b.bench) {
            let class = b.bench.class.as_deref().unwrap_or("null");
            return Err(refused("not_applicable", format!("{} does not apply to a {class} benchmark", q.name), json!({})));
        }
        if q.name == JUDGE && !c.person {
            let reason = "the judge check compares the judge with a person, so only a person labels it, in the app. Tell the owner it is waiting on them; when 30 are labelled, read the disagreements with read_review_queue";
            return Err(refused("person_only", reason, json!({"queue": q.name})));
        }
        let verdicts = verdicts(b, q, c.person, &i.reviews)?;
        let given = b.build.reviews.entry(q.name.to_string()).or_default();
        for (r, verdict) in i.reviews.iter().zip(&verdicts) {
            let review = Review {
                verdict: verdict.clone(),
                note: r.note.clone().filter(|n| !n.is_empty()),
                findings: r.findings.clone().filter(|_| q.name == ITEMS).unwrap_or_default(),
                by: c.who.clone(),
                by_kind: kind.into(),
                benchmark_rev: b.bench.rev.clone(),
                at: now_iso8601(),
            };
            given.insert(r.entry_id.clone(), review);
        }
        let mut out = json!({"queue": q.name, "recorded": i.reviews.len(), "by_kind": kind});
        if q.name == ITEMS {
            let unfair = i.reviews.iter().zip(&verdicts).filter(|(_, v)| *v == "unfair").map(|(r, _)| json!(r.entry_id));
            out["unfair"] = unfair.collect();
        }
        Ok(out)
    };
    write_with(s, c, id, change, |b| receipt(b, &i.queue))
}

/// A review that is not finished sends the reviewer back to its queue, not on to another task. One that has every verdict
/// goes on, also when items have to be fixed.
fn receipt(b: &BuildState, queue: &str) -> Map<String, Value> {
    let mut out = b.receipt();
    let left = Queue::named(queue).ok().map(|q| b.row(q.criterion())).filter(|r| r.blocks() && b.to_fix(r.criterion).is_empty());
    if let Some(row) = left {
        out.remove("next_task");
        out.insert(
            "next".into(),
            json!(format!(
                "This {} is not finished: {}. Call read_review_queue {{ benchmark_id: \"{}\", queue: \"{queue}\" }} for what is left.",
                if queue == ITEMS { "check" } else { "review" },
                row.why.unwrap_or_default(),
                b.bench.id
            )),
        );
    }
    out
}

fn hand(s: &LedgerService, c: &BuildCaller, i: HandIn) -> LedgerResult<Value> {
    write(s, c, &i.benchmark_id, |b| {
        if let Some(r) = c.not_owner(&b.bench, "hands a review on") {
            return Err(r);
        }
        let q = Queue::named(&i.queue)?;
        if q.name == JUDGE {
            let reason = "the judge check compares the judge with a person, so only a person labels it, in the app: it cannot be handed to an agent";
            return Err(refused("person_only", reason, json!({"queue": q.name})));
        }
        c.touch(&mut b.build);
        b.build.handed.insert(q.name.to_string(), true);
        Ok(json!({"queue": q.name}))
    })
}

#[derive(Deserialize, JsonSchema)]
pub struct ReadIn {
    /// The benchmark.
    benchmark_id: String,
    /// Which review.
    #[schemars(extend("enum" = ["item_review", "pilot_audit", "dead_items", "judge_labels"]))]
    queue: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReviewIn {
    /// The entry, as read_review_queue names it.
    entry_id: String,
    /// pilot_audit: outcome_right, grader_error, infra_error. dead_items: hard_but_valid, broken. judge_labels: pass, fail, cant_tell. On item_review leave it out: it follows from findings.
    verdict: Option<String>,
    /// Why. Required for grader_error, infra_error, hard_but_valid and broken. On item_review an agent sends it with every item: one sentence on what it tried or read to judge the item, also when nothing is wrong.
    note: Option<String>,
    /// item_review only: what is wrong with the item, [] when nothing is. A severe or major finding makes it unfair; with only minor or nit it is fair.
    findings: Option<Vec<Finding>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SubmitIn {
    /// The benchmark.
    benchmark_id: String,
    /// Which review.
    #[schemars(extend("enum" = ["item_review", "pilot_audit", "dead_items", "judge_labels"]))]
    queue: String,
    /// One per entry reviewed.
    reviews: Vec<ReviewIn>,
    /// Who is reviewing. Default agent; the app sends human.
    #[serde(rename = "as")]
    asker: Option<Asker>,
}

/// The review handed over by the owner's answer to a question.
pub(super) fn hand_to_agent(s: &LedgerService, c: &BuildCaller, benchmark_id: &str, queue: &str) -> LedgerResult<Value> {
    hand(s, c, HandIn { benchmark_id: benchmark_id.into(), queue: queue.into(), asker: None })
}

#[derive(Deserialize, JsonSchema)]
pub struct HandIn {
    /// The benchmark.
    benchmark_id: String,
    /// The review to hand over.
    #[schemars(extend("enum" = ["item_review", "pilot_audit", "dead_items", "judge_labels"]))]
    queue: String,
    // Who is handing it over. Default agent; the app sends human. The sim takes it but does not list it as a parameter.
    #[serde(rename = "as")]
    #[schemars(skip)]
    asker: Option<Asker>,
}

build_handler!(false, ReadQueue, "read_review_queue", "List what there is to review on the current version, per queue (item_review, pilot_audit, dead_items, judge_labels), with the verdicts allowed and what is already reviewed. item_review holds at most 100 items and pilot_audit at most 60 outcomes of one baseline run: when there are more, a random sample that stays the same, with in_all saying how many there are. For judge_labels the judge's verdicts stay hidden until 30 outputs are labelled. (REST: GET /api/v1/benchmarks/{benchmark_id}/build/reviews/{queue})", OK, ReadIn,
    |s, c, i| read(s, c, i));
build_handler!(true, SubmitReview, "submit_review", "Give verdicts on entries of one review queue: reviews [{entry_id, verdict, note}]. On item_review (is every item fair?) send for each item a note, one sentence on what you tried or read to judge it, and findings [{criterion, severity, note}] instead of a verdict: the verdict follows from the findings, and the answer lists the items that are unfair. as is agent (the default over MCP) or human (the app sends this when a person clicks). A verdict that blocks needs a note. Reviewing an entry again replaces the verdict. The judge_labels queue takes a person's labels only: an agent never labels it. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/reviews/{queue})", OK, SubmitIn,
    |s, c, i| submit(s, &c.acting_as(i.asker.as_ref()), i));
build_handler!(true, HandReview, "hand_review_to_agent", "Kept for older apps. Owner only: hand one review queue to an agent. item_review, pilot_audit and dead_items are the agent's own work already, so this changes nobody's turn; the owner can still review any entry. (REST: POST /api/v1/benchmarks/{benchmark_id}/build/reviews/{queue}/hand-to-agent)", OK, HandIn,
    |s, c, i| hand(s, &c.acting_as(i.asker.as_ref()), i));

/// Adds this module's handlers, each with `Reg::both`, `Reg::rest` or `Reg::mcp`.
pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    const QUEUE: &str = "/api/v1/benchmarks/{benchmark_id}/build/reviews/{queue}";
    reg.both(ReadQueue(sh.clone()), Method::GET, QUEUE)
        .both(SubmitReview(sh.clone()), Method::POST, QUEUE)
        .both(HandReview(sh.clone()), Method::POST, "/api/v1/benchmarks/{benchmark_id}/build/reviews/{queue}/hand-to-agent")
}
