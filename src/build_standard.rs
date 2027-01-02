//! The build standard mvb-v1: the seven steps of a benchmark build and their criteria, where a build stands against them,
//! whose turn it is, and the one task in hand. Everything is worked out from the ledger at each read; the build's own row
//! (src/builds.rs) holds only what cannot be measured. The tools are in src/v2/build.rs.
//!
//! What other tools need of a build: [`LedgerService::touch_build`] (an agent's call that does something is its sign of life),
//! [`LedgerService::build_receipt`] (where the build is now and the next task), [`LedgerService::build_readiness`] and
//! [`LedgerService::below_standard`] (the mark on a scored run), and [`LedgerService::build_on_new_version`].
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::builds::{AppApproval, BenchmarkItem, Build, BuildAgent, BuildAnswer, BuildQuestion, Finding, PilotChoice, Review};
use crate::db::now_iso8601;
use crate::inbox::{CONNECT, Person};
use crate::models::{CodeRef, LedgerError, LedgerResult, RunRecord, ScorerRecord};
use crate::service::{LOCAL_USER, LedgerService, MEASUREMENT_CLASSES};

pub const STANDARD: &str = "mvb-v1";
/// CONTROL runs a pilot needs when two runs can differ, as in the benchmark-calibration skill.
const MIN_CONTROLS: usize = 10;
/// Where the CONTROL mean must lie, as in the benchmark-calibration skill.
const BAND: [f64; 2] = [0.2, 0.75];
/// Outputs a person labels before the judge's agreement is shown.
pub const MIN_JUDGE_LABELS: usize = 30;
/// Outputs offered beyond that, for those the person cannot call.
const JUDGE_SPARES: usize = 4;
/// Outcomes of the first control run the grader check reads: 60 right out of 60 means it is very likely wrong on fewer than 1 in 20.
const MAX_AUDITED: usize = 60;
/// Items the check that every item is fair reads: 100 fair out of 100 means fewer than about 1 in 30 are unfair.
const MAX_ITEMS_CHECKED: usize = 100;
/// Entries of the grader check named for the owner to look over, if they want to.
const SPOT_CHECK: usize = 5;
/// Share of items the baseline must pass sometimes but not always.
const MIN_MOVABLE: f64 = 0.5;
/// Minutes without a call before an agent counts as gone quiet, or a running run as stalled.
const QUIET_AFTER: i64 = 10;
/// The steps that come before any pilot run.
const EARLY: &[&str] = &["writeup", "scoring", "tasks", "grader"];

/// The seven steps, in order, with their titles.
pub const STEPS: &[(&str, &str)] = &[
    ("writeup", "Write-up"),
    ("scoring", "Scoring setup"),
    ("tasks", "Tasks"),
    ("grader", "Grader"),
    ("pilot", "Pilot runs"),
    ("review", "Review"),
    ("sensitivity", "Sensitivity"),
];

/// Who does the work a criterion asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    Builder,
    /// Read off the runs on the ledger; the agent makes them.
    Ledger,
    Owner,
}

/// One check of the standard.
#[derive(Debug)]
pub struct Criterion {
    pub id: &'static str,
    pub step: &'static str,
    /// attested, measured, observed or review.
    pub kind: &'static str,
    pub who: Who,
    pub source: &'static str,
    pub title: &'static str,
    /// The review queue whose verdicts meet it.
    pub queue: Option<&'static str>,
    /// The evidence it asks for; empty when the ledger works it out.
    pub fields: &'static [&'static str],
    /// The fields recorded one task at a time, in order.
    pub parts: &'static [&'static str],
    /// Its evidence counts only for the version it was gathered on.
    pub rev_scoped: bool,
}

pub const CRITERIA: &[Criterion] = &[
    Criterion {
        id: "CONSTRUCT",
        step: "writeup",
        kind: "attested",
        who: Who::Builder,
        source: "BetterBench design criteria; Wallach 2025; Kapoor 2024",
        title: "The capability under test is defined, with two examples, the claimed generality and how a score may be read, and the owner has accepted it",
        queue: None,
        fields: &["definition", "examples", "claimed_generality", "interpretation", "ref"],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "SCORING-SETUP",
        step: "scoring",
        kind: "observed",
        who: Who::Owner,
        source: "BetterBench metric criteria; configure-benchmark skill",
        title: "The official scorer fits the measurement type and declares its bounds, the control type is set, and the model the pilot runs on is chosen",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    // first of its step, because everything after it is counted against the list of items
    Criterion {
        id: "HOLDOUT",
        step: "tasks",
        kind: "observed",
        who: Who::Builder,
        source: "Kapoor 2024; Bean 2025",
        title: "The items are listed, and a hidden split exists and is what the score is computed on",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "REFERENCE-SOLUTIONS",
        step: "tasks",
        kind: "measured",
        who: Who::Builder,
        source: "ABC T.9; Anthropic 2026",
        title: "Every item has a sealed reference solution that passes its grader",
        queue: None,
        fields: &["solutions_written", "items_with_reference", "ref"],
        parts: &["solutions_written", "items_with_reference"],
        rev_scoped: true,
    },
    Criterion {
        id: "ISOLATION",
        step: "tasks",
        kind: "attested",
        who: Who::Builder,
        source: "ABC T.5; BenchJack 2026",
        title: "Ground truth and tests are unreachable from the agent sandbox, and grading reads nothing the agent could forge",
        queue: None,
        fields: &["how_checked", "ref"],
        parts: &[],
        rev_scoped: true,
    },
    Criterion {
        id: "RELEASE-PIN",
        step: "tasks",
        kind: "observed",
        who: Who::Builder,
        source: "BetterBench; Benchmarks as Software 2026",
        title: "The version is pinned to a repo commit and has a named owner",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "ITEM-REVIEW",
        step: "tasks",
        kind: "review",
        who: Who::Builder,
        source: "SWE-bench Verified 2024",
        title: "Check every item is fair",
        queue: Some("item_review"),
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "GRADER-CONTROLS",
        step: "grader",
        kind: "measured",
        who: Who::Builder,
        source: "ABC R.13; Who Grades the Agent 2026",
        title: "Grader controls: the reference solution passes, a do-nothing agent fails, a valid alternative passes, a lazy patch fails",
        queue: None,
        fields: &["oracle_pass_rate", "noop_pass_rate", "valid_alternative_pass_rate", "lazy_patch_pass_rate", "ref"],
        parts: &["oracle_pass_rate", "noop_pass_rate", "valid_alternative_pass_rate", "lazy_patch_pass_rate"],
        rev_scoped: true,
    },
    Criterion {
        id: "CONTROL-N",
        step: "pilot",
        kind: "observed",
        who: Who::Ledger,
        source: "Miller 2024; All the Noises 2025",
        title: "Enough baseline CONTROL runs to estimate run-to-run noise",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "HEADROOM",
        step: "pilot",
        kind: "observed",
        who: Who::Ledger,
        source: "BetterBench; benchmark-calibration skill",
        title: "CONTROL sits inside the operating band, with room to measure a gain and a harm",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "PILOT-AUDIT",
        step: "review",
        kind: "review",
        who: Who::Builder,
        source: "HAL 2025; ABC T.10; Unearned Passes 2026",
        title: "Check the grader: the outcomes of one baseline run, or a random sample of 60 of them, were read and judged right, a grader error or an infrastructure error",
        queue: Some("pilot_audit"),
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "DEAD-ITEMS",
        step: "review",
        kind: "review",
        who: Who::Builder,
        source: "Anthropic 2026; Fluid Benchmarking 2025",
        title: "Never-passed items: an item no CONTROL run passes is treated as broken until someone says otherwise",
        queue: Some("dead_items"),
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "JUDGE-LABELS",
        step: "review",
        kind: "review",
        who: Who::Owner,
        source: "ABC O.c.1; Guerdan 2025",
        title: "Check the judge: sampled outputs are labelled blind and the ledger scores the judge against the labels",
        queue: Some("judge_labels"),
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "ITEM-SPREAD",
        step: "sensitivity",
        kind: "observed",
        who: Who::Ledger,
        source: "Efficient Benchmarking of Agents 2026; item-level releases 2026",
        title: "Enough items can move: the baseline passes them sometimes but not always",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "ENGINE",
        step: "sensitivity",
        kind: "observed",
        who: Who::Owner,
        source: "Miller 2024; benchmark-calibration skill",
        title: "The inference engine is chosen by the owner after seeing the pilot distribution (the ledger default, welch_t, does not count until it is confirmed)",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
    Criterion {
        id: "DELTA-MIN",
        step: "sensitivity",
        kind: "observed",
        who: Who::Owner,
        source: "Miller 2024; Bean 2025",
        title: "The smallest effect worth detecting is pre-registered before any scored wave",
        queue: None,
        fields: &[],
        parts: &[],
        rev_scoped: false,
    },
];

pub fn criterion(id: &str) -> Option<&'static Criterion> {
    CRITERIA.iter().find(|c| c.id == id)
}

impl Criterion {
    /// The ledger works it out; no evidence can be recorded for it.
    pub fn observed(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn applies(&self, b: &Bench) -> bool {
        self.id != "JUDGE-LABELS" || b.judged()
    }
}

/// What the holder of the turn has to know for one criterion, or for one part of it.
#[derive(Debug, Deserialize)]
struct TaskText {
    title: String,
    instructions: String,
    done_when: String,
    /// The calls to make as examples: $B is the benchmark's id, and anything in angle brackets is the caller's to supply.
    calls: Value,
    #[serde(default)]
    parts: Vec<TaskText>,
}

impl Criterion {
    /// How the work of this criterion is done, for whoever opens its review queue.
    pub fn how_to(&self) -> Value {
        let text = &TASKS[self.id];
        json!({"title": text.title, "what_you_need_to_know": text.instructions, "success": text.done_when})
    }
}

static TASKS: LazyLock<BTreeMap<String, TaskText>> = LazyLock::new(|| {
    let mut tasks: BTreeMap<String, TaskText> = serde_json::from_str(include_str!("build_tasks.json")).expect("build_tasks.json");
    let check = tasks.get_mut("ITEM-REVIEW").expect("the check that every item is fair");
    check.instructions = check.instructions.replace("$CRITERIA", &FAIR_ITEM.criteria_text()).replace("$SEVERITIES", &FAIR_ITEM.severities_text());
    let scoring = tasks.get_mut("SCORING-SETUP").expect("the step that chooses the pilot model");
    scoring.instructions = scoring.instructions.replace("$PILOT_NOTICE", PILOT_NOTICE);
    tasks
});

/// What an item is judged on, and how bad a problem can be.
pub static FAIR_ITEM: LazyLock<FairItem> = LazyLock::new(|| serde_json::from_str(include_str!("item_criteria.json")).expect("item_criteria.json"));

#[derive(Deserialize, Serialize)]
pub struct FairItem {
    pub criteria: Vec<ItemCriterion>,
    pub severities: Vec<Severity>,
}

#[derive(Deserialize, Serialize)]
pub struct ItemCriterion {
    pub id: String,
    pub name: String,
    pub passes: String,
    pub fails: String,
}

#[derive(Deserialize, Serialize)]
pub struct Severity {
    pub id: String,
    pub means: String,
    pub must_fix: bool,
}

impl FairItem {
    pub fn criteria_text(&self) -> String {
        let line = |(i, c): (usize, &ItemCriterion)| format!("{}. **{}** (`{}`). Passes: {} Fails: {}", i + 1, c.name, c.id, c.passes, c.fails);
        self.criteria.iter().enumerate().map(line).collect::<Vec<_>>().join("\n")
    }

    pub fn severities_text(&self) -> String {
        self.severities.iter().map(|s| format!("- `{}`: {}", s.id, s.means)).collect::<Vec<_>>().join("\n")
    }

    /// The findings that make an item unfair.
    pub fn must_fix<'a>(&self, findings: &'a [Finding]) -> Vec<&'a Finding> {
        findings.iter().filter(|f| self.severities.iter().any(|s| s.must_fix && s.id == f.severity)).collect()
    }

    /// An item that cannot stay, with what is wrong with it: a line for each finding to fix, or the note of a verdict without.
    fn wrong(&self, item: &str, r: &Review) -> String {
        let name = |id: &str| self.criteria.iter().find(|c| c.id == id).map_or(id.to_string(), |c| c.name.clone());
        let line = |f: &Finding| format!("- `{item}`: {}, \"{}\": {}", f.severity, name(&f.criterion), f.note);
        let lines: Vec<String> = self.must_fix(&r.findings).into_iter().map(line).collect();
        if lines.is_empty() { format!("- `{item}`: {}", r.note.as_deref().unwrap_or_default()) } else { lines.join("\n") }
    }
}

const CALLS_NOTE: &str = "Each call shows its shape. Ids that are real here are filled in. Anything in <angle brackets> is yours to supply, and text after EXAMPLE: shows what a good answer looks like on some other benchmark. Never send either as written. Each call answers with where the build now stands and the next task, so you can carry on from its answer. Optional: set_build_activity { benchmark_id, note } shows the owner a line about what you are doing.";

/// What a judge-scored benchmark needs besides, so that a person can check the judge in step 6.
const JUDGED_ITEMS: &str = "\n\n**A judge scores this benchmark,** so give each item two more fields: `task`, what the agent is asked, and `rubric`, what the judge grades by. The person who checks the judge in step 6 reads both beside each output.";
const JUDGED_RUNS: &str = "\n\n**A judge scores this benchmark,** so each outcome also carries `output`: the text the judge graded, whole. `status` is the judge's verdict, passed or failed. The judge check in step 6 samples these outputs; a run sent without them has nothing to check.";

const READ_THE_DRAFT: &str = "**Goal.** Agree what this benchmark measures before anything is built. Everything later is judged against it.\n\n**Read the draft and ask yourself:**\n- Is the definition the skill you actually care about, and specific enough to decide whether a new item belongs?\n- Do the two examples show you what is being tested? Could you say what a third one would look like?\n- Is the claimed generality the smallest one the items support? (distribution: only items like these; task: this kind of task anywhere; domain: the wider field; general: a broad ability.)\n- Would you read a score the way it says?\n\n**If you are the agent, stop here.** Tell the owner the draft is ready to read and wait: accepting is the owner's decision, and you make the calls below only when the owner has told you, in their own words, to accept or what to change.\n\n**Then** accept it, or say what to change in your own words. The agent revises it and it comes back to you. Take as many rounds as it needs: this is the cheapest point to change your mind.";

/// Where the owner answers what the agent's own app, $APP, wants approved: `now.action`, before what there is to approve.
const ANSWER_IN_THE_APP: &str = "Answer in $APP, where your agent runs, not on this page: $APP wants your approval before this goes on, and a yes here does not reach it.";

/// What the owner does about an agent that stopped and only said why ($WHY) with leave_topic.
const AGENT_STOPPED: &str = "Your agent stopped here and waits for you.$WHY If the app it runs in asks for your approval, answer in that app: a yes on this page does not reach it. Otherwise write to your agent on this page.";

/// What opens the task of an owner's check once the owner answered the agent's question on it: $ASKED and $ANSWER are quotes.
const APPLY_THE_ANSWER: &str = "**The owner answered your question.** You asked:\n\n> $ASKED\n\nThe answer:\n\n> $ANSWER\n\n**Your task is to apply it.** Do exactly what the answer says and nothing more, with the calls below. Where the decision is the owner's to make, the answer is that decision: do not ask them to confirm it, and add no choice of your own. Ask again with ask_build_question only when the answer does not settle what to do, and say what is still open. If what is left is something the owner does, such as a setting they want to choose themselves, call leave_topic { topic: \"benchmark:$B\", reason }: the step is then theirs again.";
const APPLY_TO_WRITEUP: &str = "\n\n**What to do.** If they accept the draft in so many words, call accept_writeup. If they want something changed, edit BENCHMARK.md to do what they said and nothing else, commit it, and file the whole file again with submit_writeup: it goes back to the owner.\n\n";

/// Seen live on 1 January: an app's own check refused to send the tasks, the agent asked on the page, and the yes there did
/// not count for the app.
const APP_REFUSES: &str = "\n\n**If your own app refuses a run.** Some apps check for themselves whether a command may send private data to another company. Such a refusal stands, and a yes on the page does not settle it: the app wants to hear it from the person, in the app. Do not ask it with ask_build_question, and do not look for a way round it. Call set_build_activity with the name of your app in `waits_in_app` and a note that names the model, its provider, what is sent and how many runs; the page then sends the owner to the app. Report the same to your coordinator and stop: it asks the person there, in one message. Without a coordinator, ask them there yourself. Once they said yes there, call set_build_activity without waits_in_app and start the run again.";

/// What choosing the pilot model means, for the page to show where the owner chooses it. A choice keeps the text it was made
/// with, so this can be reworded without changing what an owner agreed to.
pub const PILOT_NOTICE: &str = "The pilot runs send every task of this benchmark, the hidden ones included, to the provider of the model you choose, and they use your account with that provider. Choosing a model here says yes to that.";

/// Who is calling, and whether the call is an agent's sign of life.
#[derive(Debug, Clone)]
pub struct BuildCaller {
    pub who: String,
    /// A person in the web app, not an agent: nothing they do says that an agent is there.
    pub person: bool,
    /// Auth off: the one user owns everything.
    pub single_user: bool,
}

/// What the standard reads of a benchmark.
#[derive(Debug, Clone)]
pub struct Bench {
    pub id: String,
    pub rev: String,
    pub owner: Option<String>,
    pub class: Option<String>,
    pub official_scorer: String,
    scorer: Option<ScorerRecord>,
    /// The official scorer is one of the ledger's own, so it must be one the measurement class allows.
    built_in: bool,
    control_type: String,
    engine: String,
    engine_chosen: bool,
    delta_min: Option<f64>,
    pub code: Option<CodeRef>,
    pub items: Vec<BenchmarkItem>,
}

impl Bench {
    pub fn repo(&self) -> Option<&str> {
        self.code.as_ref().map(|c| c.repo.as_str())
    }

    /// Whether a judge scores it.
    fn judged(&self) -> bool {
        self.class.as_deref() == Some("judge_rubric")
    }
}

/// A finished CONTROL run of the pilot model on the current version.
#[derive(Debug, Clone)]
pub struct ControlRun {
    pub run_id: String,
    /// (item, status), in the benchmark's order of items.
    pub outcomes: Vec<(String, String)>,
}

/// One output the judge graded, for a person to label in the judge check.
#[derive(Debug, Clone)]
pub struct JudgeSample {
    /// The run and the item, as in the grader check: run_id/item_id.
    pub entry_id: String,
    /// What the output was asked to do, and the rubric it is judged by, from the benchmark's item.
    pub task: Option<String>,
    pub rubric: Option<String>,
    pub output: String,
    /// pass or fail.
    pub judge_verdict: &'static str,
}

/// A number for an entry id that puts neighbouring runs and items far apart, the same on every read.
fn mixed(id: &str) -> u32 {
    let h = id.encode_utf16().fold(2_166_136_261_u32, |h, c| (h ^ u32::from(c)).wrapping_mul(16_777_619));
    let h = (h ^ (h >> 13)).wrapping_mul(1_540_483_477);
    h ^ (h >> 15)
}

/// All of these when there are at most `most`, as they are; else a simple random sample of that many, the same on every read.
/// `key` is what the draw goes by: an entry keeps its place whatever else there is.
fn sample<T>(mut all: Vec<T>, most: usize, key: impl Fn(&T) -> String) -> Vec<T> {
    if all.len() > most {
        all.sort_by_cached_key(|x| {
            let key = key(x);
            (mixed(&key), key)
        });
        all.truncate(most);
    }
    all
}

/// A build with the parts of the ledger it is judged on.
#[derive(Debug, Clone)]
pub struct BuildState {
    pub bench: Bench,
    pub build: Build,
    /// The run the grader check reads is the first.
    pub controls: Vec<ControlRun>,
    /// What the judge graded in the control runs after the first, whose verdicts the grader check shows; in sampling order.
    /// Empty when no judge scores the benchmark.
    outputs: Vec<JudgeSample>,
    running: Vec<Value>,
    pub(crate) now: DateTime<Utc>,
}

/// A criterion and how the build stands on it.
#[derive(Debug)]
pub struct Row {
    pub criterion: &'static Criterion,
    /// met, unmet, stale, waived or n/a.
    pub status: &'static str,
    pub why: Option<String>,
    rest: Map<String, Value>,
}

impl Row {
    /// Whether the build cannot go on without it.
    pub fn blocks(&self) -> bool {
        matches!(self.status, "unmet" | "stale")
    }

    fn json(&self) -> Value {
        let c = self.criterion;
        let mut out = json!({"criterion_id": c.id, "stage": c.step, "kind": c.kind, "title": c.title, "source": c.source, "status": self.status});
        let o = out.as_object_mut().unwrap();
        if let Some(q) = c.queue {
            o.insert("queue".into(), json!(q));
        }
        if self.why.is_some() || self.rest.contains_key("observed") {
            o.insert("why".into(), json!(self.why));
        }
        o.extend(self.rest.clone());
        out
    }
}

/// Puts `value` where the strings of `v` say `mark`.
fn fill_in(v: &mut Value, mark: &str, value: &str) {
    match v {
        Value::String(s) => *s = s.replace(mark, value),
        Value::Array(a) => a.iter_mut().for_each(|x| fill_in(x, mark, value)),
        Value::Object(o) => o.values_mut().for_each(|x| fill_in(x, mark, value)),
        _ => {}
    }
}

/// The verdict of a review of items that an item cannot keep.
fn cannot_stay(c: &Criterion) -> Option<&'static str> {
    match c.id {
        "ITEM-REVIEW" => Some("unfair"),
        "DEAD-ITEMS" => Some("broken"),
        _ => None,
    }
}

/// The work that is left on these items; None when there is none.
pub fn fix_or_drop(items: &[(String, &Review)]) -> Option<String> {
    let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
    let noun = if ids.len() == 1 { "item" } else { "items" };
    (!ids.is_empty()).then(|| format!("{} {noun} to fix or drop: {}", ids.len(), ids.join(", ")))
}

/// How the entries of a review queue stand on the current version.
pub struct QueueState<'a> {
    pub entries: Vec<String>,
    /// The verdicts given on this version, by entry.
    pub reviews: BTreeMap<&'a str, &'a Review>,
    /// How many there are to take a sample of; None for a queue that is no sample.
    in_all: Option<usize>,
}

impl QueueState<'_> {
    /// The entries with no verdict yet.
    pub fn open(&self) -> Vec<&str> {
        self.entries.iter().map(String::as_str).filter(|e| !self.reviews.contains_key(e)).collect()
    }

    pub fn with_verdict(&self, verdict: &str) -> Vec<&str> {
        self.entries.iter().map(String::as_str).filter(|e| self.reviews.get(e).is_some_and(|r| r.verdict == verdict)).collect()
    }

    pub fn reviewed(&self) -> usize {
        self.entries.len() - self.open().len()
    }

    /// How many entries have a verdict, and who gave them; with `in_all` a page can say "60 of 5,000".
    pub fn observed(&self) -> Map<String, Value> {
        let by = |kind: &str| self.reviews.values().filter(|r| r.by_kind == kind).count();
        let mut out = object(json!({"reviewed": self.reviewed(), "total": self.entries.len(), "by_kind": {"human": by("human"), "agent": by("agent")}}));
        if let Some(n) = self.in_all {
            out.insert("in_all".into(), json!(n));
        }
        out
    }

    /// What to add to a count of the entries when they are a sample.
    fn of_all(&self) -> String {
        self.in_all.filter(|n| *n > self.entries.len()).map(|n| format!(", a random sample of the {n}")).unwrap_or_default()
    }
}

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => unreachable!("an object"),
    }
}

/// A number as JSON writes it: 1, not 1.0.
fn num(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9e15 { json!(x as i64) } else { json!(x) }
}

fn r3(x: f64) -> f64 {
    (x * 1000.0 + 0.5).floor() / 1000.0
}

/// Whether evidence has something in a field: not absent, null or blank.
pub fn has(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => a.iter().any(|x| has(Some(x))),
        Some(_) => true,
    }
}

/// The number a field holds, also when it was sent as text.
fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn shown(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), |x| num(x).to_string()),
        v => v.to_string(),
    }
}

fn instant(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|t| t.to_utc())
}

/// Whether nothing has been heard since `at` for longer than this many minutes.
pub(crate) fn quiet(at: &str, now: DateTime<Utc>, minutes: i64) -> bool {
    instant(at).is_none_or(|t| now - t > Duration::minutes(minutes))
}

/// Chance-corrected agreement of (judge, person) verdicts.
fn kappa(pairs: &[(&str, &str, &str)]) -> f64 {
    let n = pairs.len() as f64;
    let share = |f: &dyn Fn(&(&str, &str, &str)) -> bool| pairs.iter().filter(|p| f(p)).count() as f64 / n;
    let (agree, a, b) = (share(&|p| p.1 == p.2), share(&|p| p.1 == "pass"), share(&|p| p.2 == "pass"));
    let chance = a * b + (1.0 - a) * (1.0 - b);
    if chance == 1.0 { 1.0 } else { r3((agree - chance) / (1.0 - chance)) }
}

/// The CONTROL runs taken together.
struct Profile<'a> {
    n: usize,
    mean: f64,
    /// Items no run passed, and items some runs passed and some did not; both empty until there are enough runs.
    dead: Vec<&'a str>,
    movable: usize,
}

/// Records that an agent called: it is the agent on the build, and it is signed in. True when it was not there before. What
/// waits for the person's approval in the app waits on, however long the agent was quiet.
fn touch(build: &mut Build, who: &str) -> bool {
    let now = now_iso8601();
    let waits_in_app = build.agent.as_mut().and_then(|a| a.waits_in_app.take());
    let still = build.agent.take().filter(|a| build.signed_out.is_none() && !quiet(&a.last_seen, crate::clock::now(), QUIET_AFTER));
    let fresh = still.is_none();
    let (since, note) = still.map_or_else(|| (now.clone(), String::new()), |a| (a.since, a.note));
    build.agent = Some(BuildAgent { by: who.to_string(), since, last_seen: now, note, waits_in_app });
    build.signed_out = None;
    fresh
}

impl BuildCaller {
    /// [`touch`], unless a person called.
    pub fn touch(&self, build: &mut Build) -> bool {
        !self.person && touch(build, &self.who)
    }

    /// The refusal for a caller who does not own the benchmark.
    pub fn not_owner(&self, b: &Bench, what: &str) -> Option<Value> {
        if self.single_user || b.owner.as_deref() == Some(&self.who) {
            return None;
        }
        let owner = b.owner.as_deref().unwrap_or("nobody");
        Some(crate::models::refused(
            "not_owner",
            format!("only {owner} {what}"),
            json!({"benchmark_id": b.id, "owner": b.owner, "caller": self.who}),
        ))
    }
}

impl BuildState {
    /// Evidence recorded so far, on this version, for a criterion filled in a part at a time.
    pub fn partial(&self, id: &str) -> Map<String, Value> {
        let mut p = self.build.partial.get(id).and_then(Value::as_object).cloned().unwrap_or_default();
        if p.remove("benchmark_rev") != Some(json!(self.bench.rev)) {
            return Map::new();
        }
        p
    }

    fn profile(&self) -> Profile<'_> {
        let n = self.controls.len();
        let passed: Vec<HashSet<&str>> =
            self.controls.iter().map(|r| r.outcomes.iter().filter(|(_, s)| s == "passed").map(|(i, _)| i.as_str()).collect()).collect();
        let shares = self.controls.iter().zip(&passed).map(|(r, _)| {
            r.outcomes.iter().filter(|(_, s)| s == "passed").count() as f64 / r.outcomes.len().max(1) as f64
        });
        let mean = r3(shares.sum::<f64>() / n.max(1) as f64);
        let (mut dead, mut movable) = (Vec::new(), 0);
        if n >= MIN_CONTROLS {
            for item in &self.bench.items {
                match passed.iter().filter(|p| p.contains(item.item_id.as_str())).count() {
                    0 => dead.push(item.item_id.as_str()),
                    k if k < n => movable += 1,
                    _ => {}
                }
            }
        }
        Profile { n, mean, dead, movable }
    }

    /// A review queue on the current version: what there is to review, by id, and the verdicts so far.
    pub fn queue(&self, queue: &str) -> QueueState<'_> {
        let entries = match queue {
            "item_review" => self.items_checked().iter().map(|i| i.item_id.clone()).collect(),
            "pilot_audit" => self.audited().iter().map(|(run, (item, _))| format!("{run}/{item}")).collect(),
            "dead_items" => self.profile().dead.into_iter().map(str::to_owned).collect(),
            "judge_labels" => self.judge_sample().into_iter().map(|s| s.entry_id.clone()).collect(),
            _ => Vec::new(),
        };
        let in_all = match queue {
            "item_review" => Some(self.bench.items.len()),
            "pilot_audit" => Some(self.controls.first().map_or(0, |r| r.outcomes.len())),
            _ => None,
        };
        QueueState { entries, reviews: self.reviews_on(queue), in_all }
    }

    /// The items the check that every item is fair reads. A new version has a draw of its own.
    pub fn items_checked(&self) -> Vec<&BenchmarkItem> {
        sample(self.bench.items.iter().collect(), MAX_ITEMS_CHECKED, |i| format!("{}/{}", self.bench.rev, i.item_id))
    }

    /// The outcomes the grader check reads, each (run, (item, status)).
    pub fn audited(&self) -> Vec<(&str, &(String, String))> {
        let all = self.controls.first().map(|r| r.outcomes.iter().map(|o| (r.run_id.as_str(), o)).collect()).unwrap_or_default();
        sample(all, MAX_AUDITED, |(run, (item, _))| format!("{run}/{item}"))
    }

    /// A few entries of the grader check for the owner to look over if they want to: what was judged wrong first, then others
    /// from all over the queue.
    fn spot_check(&self, q: &QueueState) -> Vec<String> {
        let mut out: Vec<String> = ["grader_error", "infra_error"].into_iter().flat_map(|v| q.with_verdict(v)).map(str::to_owned).collect();
        let others = q.entries.iter().filter(|e| !out.contains(e)).cloned().collect();
        let others = sample(others, SPOT_CHECK.saturating_sub(out.len()), String::clone);
        out.extend(others);
        out.truncate(SPOT_CHECK);
        out
    }

    /// The items that cannot stay as they are, each with the note that says why, once a review of items has every verdict:
    /// from then on they are work for the agent. Empty while the review goes on, and for every other check.
    pub fn to_fix(&self, c: &Criterion) -> Vec<(String, &Review)> {
        let (Some(verdict), Some(queue)) = (cannot_stay(c), c.queue) else { return Vec::new() };
        let q = self.queue(queue);
        if !q.open().is_empty() {
            return Vec::new();
        }
        q.with_verdict(verdict).into_iter().map(|id| (id.to_string(), q.reviews[id])).collect()
    }

    /// The verdicts given in a queue on the current version, by entry.
    fn reviews_on(&self, queue: &str) -> BTreeMap<&str, &Review> {
        let given = self.build.reviews.get(queue).into_iter().flatten();
        given.filter(|(_, r)| r.benchmark_rev == self.bench.rev).map(|(e, r)| (e.as_str(), r)).collect()
    }

    /// The outputs a person labels to check the judge: a few spares are offered, and one more for each output the person
    /// could not call. An output that has its label stays in the sample when more runs come in.
    pub fn judge_sample(&self) -> Vec<&JudgeSample> {
        let labels = self.reviews_on("judge_labels");
        let labelled = |s: &JudgeSample| labels.contains_key(s.entry_id.as_str());
        let skipped = labels.values().filter(|r| r.verdict == "cant_tell").count();
        let have = self.outputs.iter().filter(|s| labelled(s)).count();
        let mut room = (MIN_JUDGE_LABELS + JUDGE_SPARES + skipped).saturating_sub(have);
        let mut offered = |s: &&JudgeSample| {
            labelled(s) || {
                let fits = room > 0;
                room = room.saturating_sub(1);
                fits
            }
        };
        self.outputs.iter().filter(|s| offered(s)).collect()
    }

    /// Whether anything on this version was measured on the items it has, runs aside: evidence about the tasks or the
    /// grader, or a check that an item is fair.
    pub fn rests_on_items(&self) -> bool {
        let scoped = || CRITERIA.iter().filter(|c| c.rev_scoped);
        let evidence = |id: &str| self.build.evidence.get(id).is_some_and(|e| e["benchmark_rev"] == json!(self.bench.rev));
        scoped().any(|c| evidence(c.id) || !self.partial(c.id).is_empty()) || !self.reviews_on("item_review").is_empty()
    }

    /// (output, the judge's verdict, the person's) for each labelled output, without those the person could not call.
    fn judge_pairs<'a>(&'a self, labels: &QueueState<'a>) -> Vec<(&'a str, &'a str, &'a str)> {
        let labelled = |s: &'a JudgeSample| {
            let label: &'a Review = labels.reviews.get(s.entry_id.as_str())?;
            Some((s.entry_id.as_str(), s.judge_verdict, label.verdict.as_str()))
        };
        self.judge_sample().into_iter().filter_map(labelled).filter(|p| p.2 != "cant_tell").collect()
    }

    /// Whether enough outputs are labelled for the judge's own verdicts to be shown.
    pub fn judge_revealed(&self) -> bool {
        self.judge_pairs(&self.queue("judge_labels")).len() >= MIN_JUDGE_LABELS
    }

    /// What the ledger sees for a criterion it works out itself, and why that is not enough (None: it is met).
    fn observe(&self, c: &Criterion) -> (Value, Option<String>) {
        let b = &self.bench;
        let model = self.build.pilot_model.as_deref();
        let p = self.profile();
        match c.id {
            "SCORING-SETUP" => {
                let bounded = b.scorer.as_ref().is_some_and(|s| !s.floor_kind.is_empty() && s.floor_kind != "none");
                let allowed = MEASUREMENT_CLASSES.iter().find(|(c, _)| Some(*c) == b.class.as_deref()).map_or(&[][..], |(_, s)| *s);
                let mut gaps = Vec::new();
                if b.class.is_none() {
                    gaps.push("measurement type is not set".to_string());
                }
                if b.official_scorer.is_empty() {
                    gaps.push("official scorer is not set".to_string());
                } else if b.built_in && !allowed.contains(&b.official_scorer.as_str()) {
                    gaps.push(format!("scorer {} does not fit {}", b.official_scorer, b.class.as_deref().unwrap_or("null")));
                } else if !bounded {
                    gaps.push(format!("scorer {} declares no floor and ceiling", b.official_scorer));
                }
                if model.is_none() {
                    gaps.push("the pilot model is not chosen".to_string());
                }
                let bounds = b.scorer.as_ref().map(|s| json!({"floor_kind": s.floor_kind, "floor": s.floor.map(num), "ceiling": s.ceiling.map(num)}));
                let observed = json!({"measurement_class": b.class, "official_scorer": b.official_scorer, "scorer_bounds": bounds,
                    "control_type": b.control_type, "pilot_model": model});
                (observed, (!gaps.is_empty()).then(|| gaps.join("; ")))
            }
            "HOLDOUT" => {
                let hidden = b.items.iter().filter(|i| i.split == "hidden").count();
                let why = if b.items.is_empty() { "the benchmark has no items yet" } else { "no item is labelled split=hidden" };
                (json!({"hidden_items": hidden, "items": b.items.len()}), (hidden == 0).then(|| why.into()))
            }
            "RELEASE-PIN" => {
                let code = b.code.as_ref().filter(|c| !c.commit.is_empty());
                let observed = json!({"benchmark_rev": b.rev, "code_ref": code.map(|c| json!({"repo": c.repo, "commit": c.commit, "path": c.path})), "owner": b.owner});
                (observed, (code.is_none() || b.owner.is_none()).then(|| format!("no repo commit or owner on {}", b.rev)))
            }
            "ITEM-REVIEW" => {
                let q = self.queue("item_review");
                let why = if q.entries.is_empty() || !q.open().is_empty() {
                    Some(format!("{} of {} items checked{}", q.reviewed(), q.entries.len(), q.of_all()))
                } else {
                    fix_or_drop(&self.to_fix(c))
                };
                (Value::Object(q.observed()), why)
            }
            "CONTROL-N" => {
                let observed = json!({"controls": p.n, "needed": MIN_CONTROLS, "pilot_model": model, "running": self.running});
                (observed, (p.n < MIN_CONTROLS).then(|| format!("{} of {MIN_CONTROLS} CONTROL runs on {}", p.n, b.rev)))
            }
            "HEADROOM" if p.n == 0 => (json!({"controls": 0}), Some(format!("no CONTROL runs on {}", b.rev))),
            "HEADROOM" => {
                let inside = (BAND[0]..=BAND[1]).contains(&p.mean);
                (json!({"control_mean": num(p.mean), "band": BAND}), (!inside).then(|| format!("CONTROL mean {} is outside {}-{}", p.mean, BAND[0], BAND[1])))
            }
            "PILOT-AUDIT" => {
                let q = self.queue("pilot_audit");
                let mut observed = q.observed();
                if q.entries.is_empty() {
                    return (Value::Object(observed), Some("no baseline run to audit yet".into()));
                }
                let wrong = q.with_verdict("grader_error");
                let why = match wrong.len() {
                    0 => (!q.open().is_empty()).then(|| format!("{} of {} outcomes reviewed{}", q.reviewed(), q.entries.len(), q.of_all())),
                    n => Some(format!(
                        "{n} outcome{} ({}): fix the grader and publish a version",
                        if n == 1 { " was a grader error" } else { "s were grader errors" },
                        wrong.join(", ")
                    )),
                };
                observed.insert("grader_right".into(), json!(q.with_verdict("outcome_right").len()));
                observed.insert("grader_errors".into(), json!(wrong));
                observed.insert("infra_errors".into(), json!(q.with_verdict("infra_error")));
                observed.insert("spot_check".into(), json!(self.spot_check(&q)));
                (Value::Object(observed), why)
            }
            "DEAD-ITEMS" | "ITEM-SPREAD" if p.n < MIN_CONTROLS => {
                let what = if c.id == "DEAD-ITEMS" { " to tell a hard item from a broken one" } else { "" };
                (json!({"controls": p.n}), Some(format!("needs {MIN_CONTROLS} CONTROL runs{what}")))
            }
            "DEAD-ITEMS" => {
                let q = self.queue("dead_items");
                let open = q.open();
                let why = if open.is_empty() { fix_or_drop(&self.to_fix(c)) } else { Some(format!("untriaged: {}", open.join(", "))) };
                let mut observed = q.observed();
                observed.insert("never_passed".into(), json!(p.dead));
                observed.insert("untriaged".into(), json!(open));
                (Value::Object(observed), why)
            }
            "JUDGE-LABELS" => {
                let q = self.queue("judge_labels");
                let pairs = self.judge_pairs(&q);
                let enough = pairs.len() >= MIN_JUDGE_LABELS;
                let mut observed = q.observed();
                observed.insert("labelled".into(), json!(pairs.len()));
                observed.insert("needed".into(), json!(MIN_JUDGE_LABELS));
                let skipped = q.with_verdict("cant_tell").len();
                observed.insert("skipped".into(), json!(skipped));
                // Agreement is withheld until the labelling is finished, so early results cannot sway later labels.
                let disagreements: Vec<&str> = pairs.iter().filter(|p| p.1 != p.2).map(|p| p.0).collect();
                observed.insert("agree".into(), json!(enough.then(|| pairs.len() - disagreements.len())));
                observed.insert("kappa".into(), json!(enough.then(|| num(kappa(&pairs)))));
                observed.insert("disagreements".into(), json!(enough.then_some(disagreements)));
                let why = || {
                    let mut why = format!("{} of {MIN_JUDGE_LABELS} outputs labelled", pairs.len());
                    let to_label = q.entries.len() - skipped;
                    if to_label < MIN_JUDGE_LABELS {
                        why += &format!("; the baseline runs after the first hold only {to_label} to label: their outcomes carry the output the judge graded");
                    }
                    why
                };
                (Value::Object(observed), (!enough).then(why))
            }
            "ITEM-SPREAD" => {
                let share = r3(p.movable as f64 / b.items.len().max(1) as f64);
                let observed = json!({"movable_items": p.movable, "items": b.items.len(), "share": num(share)});
                (observed, (share < MIN_MOVABLE).then(|| format!("only {} of {} items can move", p.movable, b.items.len())))
            }
            "ENGINE" => {
                let why = (!b.engine_chosen).then(|| "inference_engine is still the default; the owner has not chosen it".to_string());
                (json!({"inference_engine": b.engine, "chosen_by_owner": b.engine_chosen}), why)
            }
            "DELTA-MIN" => (json!({"delta_min": b.delta_min.map(num)}), b.delta_min.is_none().then(|| "delta_min is not set".into())),
            id => unreachable!("{id} is met by evidence"),
        }
    }

    /// Why a criterion the ledger works out is not met yet; None when it is met.
    pub fn observed_gap(&self, c: &Criterion) -> Option<String> {
        self.observe(c).1
    }

    /// What is wrong with evidence for a measured criterion; None when it holds as far as it goes.
    pub fn evidence_problem(&self, c: &Criterion, evidence: &Map<String, Value>) -> Option<String> {
        let items = self.bench.items.len();
        let given = |f: &str| evidence.get(f).filter(|v| has(Some(v)));
        match c.id {
            "REFERENCE-SOLUTIONS" if items == 0 => Some("the benchmark has no items yet: send them with update_benchmark (items)".into()),
            "REFERENCE-SOLUTIONS" => [("solutions_written", "have a reference solution written"), ("items_with_reference", "have a passing reference solution")]
                .iter()
                .find_map(|(f, what)| given(f).filter(|v| number(v) != Some(items as f64)).map(|v| format!("{} of {items} items {what}", shown(v)))),
            "GRADER-CONTROLS" => {
                let bars = [("oracle_pass_rate", "reference solution", 1), ("noop_pass_rate", "do-nothing agent", 0),
                    ("valid_alternative_pass_rate", "valid alternative", 1), ("lazy_patch_pass_rate", "lazy patch", 0)];
                let bad: Vec<String> = bars
                    .iter()
                    .filter_map(|(f, what, bar)| given(f).filter(|v| number(v) != Some(f64::from(*bar))).map(|v| format!("{what} scores {}, must be {bar}", shown(v))))
                    .collect();
                (!bad.is_empty()).then(|| bad.join("; "))
            }
            _ => None,
        }
    }

    /// Every criterion and how the build stands on it, in the order they are worked.
    pub fn rows(&self) -> Vec<Row> {
        CRITERIA.iter().map(|c| self.row(c)).collect()
    }

    /// One criterion and how the build stands on it.
    pub fn row(&self, criterion: &'static Criterion) -> Row {
        let row = |status, why: Option<String>, rest: Value| Row { criterion, status, why, rest: object(rest) };
        if !criterion.applies(&self.bench) {
            return row("n/a", Some("does not apply to this measurement type".into()), json!({}));
        }
        if let Some(w) = self.build.waivers.get(criterion.id) {
            return row("waived", Some(w.reason.clone()), json!({"waived_by": w.by}));
        }
        if criterion.observed() {
            let (observed, why) = self.observe(criterion);
            return row(if why.is_none() { "met" } else { "unmet" }, why, json!({"observed": observed}));
        }
        let Some(evidence) = self.build.evidence.get(criterion.id) else {
            return row("unmet", Some("no evidence recorded".into()), json!({"needs": criterion.fields}));
        };
        let recorded_on = evidence["benchmark_rev"].as_str().unwrap_or_default();
        let with = json!({"evidence": evidence});
        if criterion.rev_scoped && recorded_on != self.bench.rev {
            return row("stale", Some(format!("evidence is for {recorded_on}, the benchmark is at {}", self.bench.rev)), with);
        }
        if criterion.id == "CONSTRUCT" && !self.build.writeup.accepted {
            let why = if self.build.writeup.pending.is_some() { "the owner asked for a change" } else { "the draft awaits the owner" };
            return row("unmet", Some(why.into()), with);
        }
        row("met", None, with)
    }

    fn drafted(&self) -> bool {
        self.build.evidence.contains_key("CONSTRUCT")
    }

    /// Which part of a criterion done in parts is in hand, from 0.
    fn part_at(&self, c: &Criterion) -> usize {
        match c.id {
            "CONTROL-N" => usize::from(!self.controls.is_empty()),
            _ if c.parts.is_empty() => 0,
            _ => {
                let p = self.partial(c.id);
                c.parts.iter().position(|f| !has(p.get(*f))).unwrap_or(c.parts.len() - 1)
            }
        }
    }

    /// How a check stands, to tell whether anything was done about it since.
    pub fn standing(&self, c: &Criterion) -> Value {
        if c.id == "CONSTRUCT" {
            let w = &self.build.writeup;
            return json!([self.build.evidence.get(c.id).map(|e| &e["revision"]), w.accepted, w.pending]);
        }
        if c.observed() { self.observe(c).0 } else { json!(self.build.evidence.get(c.id)) }
    }

    /// The agent's question on an owner's check that the owner answered and nobody acted on yet. Applying the answer changes
    /// how the check stands; what is open after that is the owner's again.
    fn answered(&self, current: Option<&Row>) -> Option<(&BuildQuestion, &BuildAnswer)> {
        let c = current?.criterion;
        let q = self.question(current)?;
        let owners = self.owners_turn(c) || c.id == "CONSTRUCT" && self.drafted() && self.build.writeup.pending.is_none();
        let open = owners && self.to_fix(c).is_empty() && q.stood.as_ref() == Some(&self.standing(c));
        q.answer.as_ref().filter(|_| open).map(|a| (q, a))
    }

    /// [`BuildState::answered`], while it is the agent's to apply.
    fn to_apply(&self, current: Option<&Row>) -> Option<(&BuildQuestion, &BuildAnswer)> {
        self.answered(current).filter(|(q, _)| !q.left)
    }

    /// Whose turn it is, or that nobody is there: agent_working, your_turn, no_agent or done. Each says what is unmet: with
    /// no agent there, `action` is what waits for one.
    fn now(&self, current: Option<&Row>) -> Value {
        let Some(r) = current else { return json!({"state": "done", "text": "All seven steps are done."}) };
        let (c, build) = (r.criterion, &self.build);
        let mut owners = self.owners_turn(c) && self.to_fix(c).is_empty();
        let mut action = r.why.clone();
        if c.id == "CONSTRUCT" {
            action = Some(if let Some(p) = &build.writeup.pending {
                format!("Apply the owner's change: {}", p.text)
            } else if self.drafted() {
                owners = true;
                "Read the draft write-up: ask for a change, or accept it.".into()
            } else {
                "Draft the write-up from the repo.".into()
            });
        }
        if let Some((_, answer)) = self.to_apply(current) {
            owners = false;
            action = Some(format!("Apply the owner's answer: {}", answer.text));
        }
        let step = step_no(c.step);
        let mut out = json!({"step": c.step, "step_no": step, "criterion_id": c.id});
        let more = if let Some(w) = self.waits_in_app(current) {
            json!({"state": "your_turn", "waits_in_app": w.app, "action": format!("{} {}", ANSWER_IN_THE_APP.replace("$APP", &w.app), w.what).trim_end(), "can_hand_to_agent": false})
        } else if let Some(q) = self.question(current).filter(|q| q.answer.is_none()) {
            json!({"state": "your_turn", "action": q.text, "can_hand_to_agent": false})
        } else if owners {
            json!({"state": "your_turn", "action": action, "can_hand_to_agent": false})
        } else {
            match (&build.signed_out, &build.agent) {
                (Some(s), _) => json!({"state": "no_agent", "reason": "signed_out", "since": s.at, "refused_calls": s.refused, "action": action, "paste": CONNECT}),
                (None, None) => json!({"state": "no_agent", "reason": "never", "action": action, "paste": CONNECT}),
                (None, Some(a)) if quiet(&a.last_seen, self.now, QUIET_AFTER) => {
                    json!({"state": "no_agent", "reason": "quiet", "last_seen": a.last_seen, "was_doing": a.note, "action": action, "paste": CONNECT})
                }
                (None, Some(a)) => json!({"state": "agent_working", "by": a.by, "since": a.since, "note": a.note, "doing": action}),
            }
        };
        out.as_object_mut().unwrap().extend(object(more));
        out
    }

    /// Whose turn it is on the step in hand.
    pub fn turn_now(&self) -> Value {
        self.now(self.rows().iter().find(|r| r.blocks()))
    }

    /// Whether the step in hand is the owner's.
    pub fn waits_for_owner(&self) -> bool {
        self.turn_now()["state"] == "your_turn"
    }

    /// Whether the pilot has the control runs it needs. Who recorded them may be anyone.
    pub fn pilot_runs_in(&self) -> bool {
        !self.row(criterion("CONTROL-N").expect("a criterion of the standard")).blocks()
    }

    /// The agent's last question to the owner, while the check it was asked about is still the one in hand.
    pub fn question(&self, current: Option<&Row>) -> Option<&BuildQuestion> {
        self.build.questions.last().filter(|q| current.is_some_and(|r| r.criterion.id == q.criterion_id))
    }

    /// What the agent's own app wants the person to approve there, while the check it was about is still the one in hand.
    fn waits_in_app(&self, current: Option<&Row>) -> Option<&AppApproval> {
        self.build.agent.as_ref()?.waits_in_app.as_ref().filter(|w| current.is_some_and(|r| r.criterion.id == w.criterion_id))
    }

    /// Whether a criterion is the owner's to work, the write-up's rounds aside.
    pub fn owners_turn(&self, c: &Criterion) -> bool {
        c.who == Who::Owner
    }

    /// The owner's choice of the pilot model, when it was made with PILOT_NOTICE in view and is still the model in use.
    fn pilot_choice(&self) -> Option<&PilotChoice> {
        self.build.pilot_model_choice.as_ref().filter(|c| self.build.pilot_model.as_ref() == Some(&c.model))
    }

    /// Whether the tasks may be sent to the pilot model's provider: what the owner chose, or that the agent has to ask. Once
    /// a run is in there is nothing left to ask. The agent's own app may still refuse a run.
    fn may_send_tasks(&self) -> String {
        let asked = match (self.pilot_choice(), self.build.pilot_model.as_deref()) {
            (Some(c), _) => format!(
                "\n\n**The owner chose the pilot model, and knew what the runs send.** `{}`, the owner, chose `{}` at {} on a page that says: \"{}\" So do not ask the owner whether the tasks may be sent there. If your own app asks for approval before a run, that check stands: you may quote this choice to it, and its answer decides.",
                c.by, c.model, c.at, c.notice
            ),
            (None, Some(model)) if self.controls.is_empty() => format!(
                "\n\n**Ask before the first run.** The runs send every task of this benchmark, the hidden ones included, to the provider of `{model}`, and they use the owner's account with that provider. Nothing here shows that the owner knew this when the model was chosen. Ask once with ask_build_question whether it is all right, and wait for the answer. If `question` already holds the owner's answer to this, go by it and do not ask again."
            ),
            _ => String::new(),
        };
        asked + APP_REFUSES
    }

    /// The task in hand, written so that it can be done cold.
    fn task(&self, r: &Row) -> Map<String, Value> {
        let (b, build, c) = (&self.bench, &self.build, r.criterion);
        let fix = self.to_fix(c);
        let whole = &TASKS[if fix.is_empty() { c.id } else { "FIX-ITEMS" }];
        let text = whole.parts.get(self.part_at(c)).unwrap_or(whole);
        let mut title = text.title.clone();
        let mut instructions = text.instructions.clone();
        let mut calls: Value =
            serde_json::from_str(&text.calls.to_string().replace("$B", &b.id)).expect("a benchmark id needs no escape in JSON");
        // the agent runs the model it reads here, so it is the owner's and never an example
        let model = build.pilot_model.as_deref().unwrap_or("<the pilot model the owner chose>");
        fill_in(&mut calls, "$MODEL", model);
        instructions = instructions.replace("$MODEL", model);
        let mut note = Some(CALLS_NOTE);
        if let Some(verdict) = cannot_stay(c).filter(|_| !fix.is_empty()) {
            let items: Vec<String> = fix.iter().map(|(id, r)| FAIR_ITEM.wrong(id, r)).collect();
            title = title.replace("$VERDICT", verdict);
            instructions = instructions.replace("$ITEMS", &items.join("\n"));
        }
        if c.id == "CONSTRUCT" {
            let from = |mark: &str| instructions.find(mark).expect("the write-up task has this heading");
            let (what_to_do, the_file) = (from("**What to do.**"), from("**The file.**"));
            if let Some(p) = &build.writeup.pending {
                title = "Apply the owner's change to the write-up".into();
                instructions = format!(
                    "**The owner read your draft and asked for this change:**\n\n> {}\n\nEdit BENCHMARK.md to do what they asked and nothing else, commit it, and file the whole file again with submit_writeup. It goes back to the owner.\n\n{}",
                    p.text,
                    &instructions[the_file..]
                );
            } else if self.drafted() {
                title = "Read the draft write-up".into();
                instructions = READ_THE_DRAFT.into();
                calls = json!([
                    {"tool": "accept_writeup", "args": {"benchmark_id": b.id}},
                    {"tool": "request_writeup_change", "args": {"benchmark_id": b.id, "text": "Use an alerting rule for one of the examples."}, "note": "Instead of accepting."},
                ]);
                note = None;
            } else if b.repo().is_none() {
                let purpose = build.purpose.as_ref();
                let question = purpose.and_then(|p| p.question_id.as_ref()).map(|q| format!(" (get_research_question {q})")).unwrap_or_default();
                let theory = purpose.and_then(|p| p.theory_id.as_ref()).map(|t| format!(", the theory that prompted it (get_theory {t})")).unwrap_or_default();
                instructions = format!(
                    "{}**What to do.**\n1. This benchmark has no code yet, so there is no repo to read. Write from what it is for: read the question{question}{theory} and the owner's one line on what it should measure.\n2. Write the five sections below as the definition the tasks will later be built to. Under Sources, list the question and the theory instead of files.\n3. File it with submit_writeup, passing the whole text and no commit. The ledger lints it. If it is refused, the answer lists each problem with its line: fix it and submit again.\n4. Once it passes it goes to the owner, who accepts it or asks for a change in plain words. The repo comes later: when the tasks are written, push them and attach the repo with update_benchmark (code_ref).\n\n{}",
                    &instructions[..what_to_do],
                    &instructions[the_file..]
                );
                for call in calls.as_array_mut().unwrap() {
                    call["args"].as_object_mut().unwrap().retain(|k, _| k != "commit" && k != "path");
                }
            }
        }
        if let Some((q, answer)) = self.to_apply(Some(r)) {
            title = "Apply the owner's answer".into();
            let quote = |t: &str| t.trim().replace('\n', "\n> ");
            let first = APPLY_THE_ANSWER.replace("$B", &b.id).replace("$ASKED", &quote(&q.text)).replace("$ANSWER", &quote(&answer.text));
            if c.id == "CONSTRUCT" {
                let file = &whole.instructions[whole.instructions.find("**The file.**").expect("the write-up task has this heading")..];
                instructions = format!("{first}{APPLY_TO_WRITEUP}{file}");
                let filing: Value = serde_json::from_str(&whole.calls.to_string().replace("$B", &b.id)).expect("a benchmark id needs no escape in JSON");
                calls = json!([{"tool": "accept_writeup", "args": {"benchmark_id": b.id}, "note": "Only if they accepted it."}]);
                calls.as_array_mut().unwrap().extend(filing.as_array().unwrap().clone());
                note = Some(CALLS_NOTE);
            } else {
                instructions = format!("{first}\n\n**About this step.**\n\n{instructions}");
            }
        }
        if b.judged() {
            instructions += match c.id {
                "HOLDOUT" => JUDGED_ITEMS,
                "CONTROL-N" => JUDGED_RUNS,
                _ => "",
            };
        }
        if c.id == "CONTROL-N" {
            instructions += &self.may_send_tasks();
        }
        if let Some(repo) = b.repo().filter(|_| c.who != Who::Owner && note.is_some()) {
            instructions += &format!(
                "\n\n**Where the code is.** The benchmark's repo is `{repo}`. Work in your checkout of it: look for the folder `{repo}` under your working folder first, and clone it only if it is not there."
            );
        }
        let mut out = object(json!({"title": title, "what_you_need_to_know": instructions, "success": text.done_when, "calls_to_make": calls}));
        if let Some(why) = r.why.as_ref().filter(|w| *w != "no evidence recorded" && c.id != "CONSTRUCT") {
            out.insert("so_far".into(), json!(why));
        }
        if let Some(note) = note {
            out.insert("calls_note".into(), json!(note));
        }
        if !fix.is_empty() {
            let of = |(id, r): &(String, &Review)| json!({"item_id": id, "note": r.note, "findings": FAIR_ITEM.must_fix(&r.findings)});
            out.insert("items_to_fix".into(), fix.iter().map(of).collect());
        }
        if c.id == "ITEM-REVIEW" || !fix.is_empty() {
            out.extend(object(json!(*FAIR_ITEM)));
        }
        out
    }

    /// Where the build is, whose turn it is (agent, owner or nobody), and the task with its place in the build.
    fn place(&self, rows: &[Row], now: &Value) -> (String, &'static str, Option<Value>) {
        let turn = match now["state"].as_str() {
            Some("done") => "nobody",
            Some("your_turn") => "owner",
            _ => "agent",
        };
        let Some(at) = rows.iter().position(Row::blocks) else { return ("All 7 steps are done.".into(), turn, None) };
        let (current, step) = (&rows[at], rows[at].criterion.step);
        let tasks = |rows: &[Row]| -> usize {
            let here = rows.iter().filter(|r| r.criterion.step == step && r.status != "n/a");
            here.map(|r| TASKS[r.criterion.id].parts.len().max(1)).sum()
        };
        let mut place = format!("Step {} of 7: {}", step_no(step), STEPS[step_no(step) - 1].1);
        let of = tasks(rows);
        if of > 1 {
            place += &format!(", task {} of {of}", tasks(&rows[..at]) + self.part_at(current.criterion) + 1);
        }
        let mut task = self.task(current);
        task.insert("step".into(), json!(place));
        (place, turn, Some(Value::Object(task)))
    }

    /// The answer to "what do I do on this build": the steps, whose turn it is, and the task. `full` adds who is on the
    /// build, the write-up's history, readiness and every check with its evidence, for the app and for an audit.
    pub fn view(&self, full: bool, one: Option<&str>) -> Map<String, Value> {
        let (rows, build) = (self.rows(), &self.build);
        let current = rows.iter().find(|r| r.blocks());
        let now = self.now(current);
        let (_, turn, task) = self.place(&rows, &now);
        let steps: Vec<Value> = STEPS
            .iter()
            .map(|(step, title)| {
                let open = rows.iter().any(|r| r.criterion.step == *step && r.blocks());
                let status = if !open {
                    "done"
                } else if current.is_some_and(|r| r.criterion.step == *step) {
                    "current"
                } else {
                    "todo"
                };
                json!({"step": step, "title": title, "status": status})
            })
            .collect();
        let short: Vec<String> = steps
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let mark = match s["status"].as_str() {
                    Some("done") => " (done)",
                    Some("current") => " (now)",
                    _ => "",
                };
                format!("{}. {}{mark}", i + 1, STEPS[i].1)
            })
            .collect();
        let mut out = object(json!({"benchmark_id": self.bench.id, "steps": short, "turn": turn, "task": task}));
        if let Some(q) = self.question(current) {
            out.insert("question".into(), q.shown());
        }
        if let Some(id) = one {
            out.insert("criterion".into(), json!(rows.iter().find(|r| r.criterion.id == id).map(Row::json)));
        }
        if full {
            let revision = build.evidence.get("CONSTRUCT").and_then(|e| e["revision"].as_i64()).unwrap_or(0);
            let names = |status: &str| rows.iter().filter(|r| r.status == status).map(|r| r.criterion.id).collect::<Vec<_>>();
            out.extend(object(json!({
                "benchmark_rev": self.bench.rev,
                "owner": self.bench.owner,
                "measures": build.measures,
                "pilot_model": build.pilot_model,
                "pilot_model_choice": self.pilot_choice(),
                "pilot_model_notice": PILOT_NOTICE,
                "standard": build.standard,
                "now": now,
                "steps": steps,
                "readiness": readiness(&rows),
                "waived": names("waived"),
                "blocking": rows.iter().filter(|r| r.blocks()).map(|r| r.criterion.id).collect::<Vec<_>>(),
                "next": current.map(|r| json!({"criterion_id": r.criterion.id, "step": r.criterion.step, "why": r.why})),
                "writeup": {"revision": revision, "rounds_of_changes": (revision - 1).max(0), "accepted": build.writeup.accepted, "pending": build.writeup.pending},
                "criteria": rows.iter().map(Row::json).collect::<Vec<_>>(),
            })));
        }
        out
    }

    /// What a call that records work answers with: where the build is now and the next task, so that nobody has to read
    /// the build again to carry on.
    pub fn receipt(&self) -> Map<String, Value> {
        let rows = self.rows();
        let current = rows.iter().find(|r| r.blocks());
        let (now, question) = (self.now(current), self.question(current));
        let (place, turn, task) = self.place(&rows, &now);
        let next = match turn {
            "nobody" => "Nothing left to do on this build.",
            _ if question.is_some_and(|q| q.answer.is_none()) => {
                "The owner has your question on the build page. Wait for build.owner_acted, then read the build: the answer is in question."
            }
            "owner" => "The next task is the owner's; it is in next_task. Tell them, or do it if they ask you to.",
            _ => "Your next task is in next_task.",
        };
        let mut out = object(json!({"benchmark_id": self.bench.id, "now_at": place, "turn": turn, "next": next}));
        if let Some(q) = question {
            out.insert("question".into(), q.shown());
        }
        if let Some(task) = task {
            out.insert("next_task".into(), task);
        }
        out
    }
}

/// The place of a step among the seven, from 1.
fn step_no(step: &str) -> usize {
    STEPS.iter().position(|(s, _)| *s == step).expect("a step of the standard") + 1
}

/// draft until the pilot can start, then pilot_ready, and scored_ready when nothing blocks.
pub fn readiness(rows: &[Row]) -> &'static str {
    let mut blocking = rows.iter().filter(|r| r.blocks()).peekable();
    if blocking.peek().is_none() {
        "scored_ready"
    } else if blocking.any(|r| EARLY.contains(&r.criterion.step)) {
        "draft"
    } else {
        "pilot_ready"
    }
}

/// Which of these runs the grader check reads, so that it stays the same when more come in: the one that has verdicts, else
/// the one that was in first.
fn first_in(build: &Build, rev: &str, runs: &[RunRecord]) -> Option<usize> {
    let given: Vec<&String> = build.reviews.get("pilot_audit").into_iter().flatten().filter(|(_, r)| r.benchmark_rev == rev).map(|(e, _)| e).collect();
    let read = |r: &RunRecord| given.iter().any(|e| e.strip_prefix(&r.run_id).is_some_and(|rest| rest.starts_with('/')));
    runs.iter().position(read).or_else(|| (0..runs.len()).min_by_key(|n| runs[*n].completed_at.as_ref().unwrap_or(&runs[*n].created_at)))
}

impl LedgerService {
    /// A benchmark as the standard sees it; NotFound for an unknown one. `one_user` is who owns a benchmark that has no
    /// owner on record, with auth off.
    pub fn build_bench(&self, benchmark_id: &str, one_user: Option<&str>) -> LedgerResult<Bench> {
        let db = &self.db;
        let b = db.get_benchmark(benchmark_id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown benchmark: {benchmark_id}")))?;
        let scorer = db.get_scorer(benchmark_id, &b.official_scorer)?;
        let dir = self.scorers.scorers_dir();
        Ok(Bench {
            owner: db.benchmark_owner(benchmark_id)?.flatten().or_else(|| one_user.map(str::to_owned)),
            class: db.get_measurement_class(benchmark_id)?.filter(|c| !c.is_empty()),
            built_in: scorer.as_ref().is_some_and(|s| self.scorers.resolve_plugin_path(s).is_ok_and(|p| p.starts_with(dir))),
            scorer,
            control_type: db.get_control_type(benchmark_id)?,
            engine: db.get_inference_engine(benchmark_id)?,
            engine_chosen: db.inference_engine_chosen(benchmark_id)?,
            delta_min: db.get_delta_min(benchmark_id)?,
            code: db.benchmark_code_ref(benchmark_id)?,
            items: db.benchmark_items(benchmark_id)?,
            id: b.benchmark_id,
            rev: b.current_version,
            official_scorer: b.official_scorer,
        })
    }

    /// The build of `bench` as it stands now; None when it has none.
    pub fn build_state(&self, bench: Bench) -> LedgerResult<Option<BuildState>> {
        let Some(build) = self.db.get_build(&bench.id)? else { return Ok(None) };
        let now = crate::clock::now();
        let (mut controls, mut outputs, mut running) = (Vec::<ControlRun>::new(), Vec::new(), Vec::new());
        if let Some(model) = build.pilot_model.as_deref() {
            let place: BTreeMap<&str, usize> = bench.items.iter().enumerate().map(|(n, i)| (i.item_id.as_str(), n)).collect();
            let runs = |status| self.db.list_runs(Some(&bench.id), Some(&bench.rev), Some(model), Some("CONTROL"), None, Some(status), None);
            let mut finished = runs("ok")?;
            if let Some(n) = first_in(&build, &bench.rev, &finished) {
                finished[..=n].rotate_right(1);
            }
            for r in finished {
                let mut outcomes = Vec::new();
                for o in self.db.query_outcomes(&r.run_id, None, None, None)? {
                    let verdict = match o.status.as_str() {
                        "passed" => Some("pass"),
                        "failed" => Some("fail"),
                        _ => None,
                    };
                    if let (true, false, Some(judge_verdict), Some(output)) =
                        (bench.judged(), controls.is_empty(), verdict, o.output.filter(|t| !t.trim().is_empty()))
                    {
                        let item = place.get(o.item_id.as_str()).map(|n| &bench.items[*n]);
                        outputs.push(JudgeSample {
                            entry_id: format!("{}/{}", r.run_id, o.item_id),
                            task: item.and_then(|i| i.task.clone()),
                            rubric: item.and_then(|i| i.rubric.clone()),
                            output,
                            judge_verdict,
                        });
                    }
                    outcomes.push((o.item_id, o.status));
                }
                outcomes.sort_by_key(|(item, _)| place.get(item.as_str()).copied().unwrap_or(usize::MAX));
                controls.push(ControlRun { run_id: r.run_id, outcomes });
            }
            for r in runs("running")? {
                let p = self.db.run_progress(&r.run_id)?.unwrap_or_else(|| crate::run_progress::RunProgress {
                    phase: "running".into(),
                    last_update: r.created_at.clone(),
                    ..Default::default()
                });
                running.push(json!({
                    "run_id": r.run_id,
                    "phase": p.phase,
                    "items_done": p.items_done,
                    "items_total": bench.items.len(),
                    "passed_so_far": p.partial.iter().filter(|o| o["status"] == "passed").count(),
                    "last_update": p.last_update,
                    "stalled": quiet(&p.last_update, now, QUIET_AFTER),
                }));
            }
        }
        outputs.sort_by_cached_key(|s| (mixed(&s.entry_id), s.entry_id.clone()));
        Ok(Some(BuildState { bench, build, controls, outputs, running, now }))
    }

    /// Tells the pages that show this build to read it again.
    pub fn build_changed(&self, benchmark_id: &str) {
        self.emit("ledger.updated", benchmark_id, json!({"entity": "benchmark_build", "id": benchmark_id}));
    }

    /// Tells a waiting agent that a person did something on the build in the web app, and whose turn it is now.
    pub fn owner_acted(&self, state: &BuildState) {
        let receipt = state.receipt();
        let what = json!({"benchmark_id": state.bench.id, "now_at": receipt["now_at"], "turn": receipt["turn"], "next_task": receipt.get("next_task").map(|t| &t["title"])});
        self.emit("build.owner_acted", &state.bench.id, what);
    }

    /// [`LedgerService::owner_acted`] for a call on the benchmark itself that a build reads (its scorer, its sensitivity
    /// settings): `answer` is what the call answered. Nothing for an agent, a refusal or a benchmark without a build.
    pub fn owner_set(&self, benchmark_id: &str, caller: &BuildCaller, answer: &Value) -> LedgerResult<()> {
        if caller.person
            && answer["ok"] != false
            && let Some(state) = self.build_state(self.build_bench(benchmark_id, None)?)?
        {
            self.note_turn(&state)?;
            self.owner_acted(&state);
        }
        Ok(())
    }

    /// Marks an agent's call on a benchmark as its sign of life on the build, for a call that does something: reading is none.
    /// A person's call is not one, and a benchmark without a build has nothing to mark.
    pub fn touch_build(&self, benchmark_id: &str, caller: &BuildCaller) -> LedgerResult<()> {
        self.touch_build_with(benchmark_id, caller, |_| false)
    }

    /// [`LedgerService::touch_build`] for a run that starts or reports: what the same person's app had refused goes on.
    pub fn run_goes_on(&self, benchmark_id: &str, caller: &BuildCaller) -> LedgerResult<()> {
        self.touch_build_with(benchmark_id, caller, |b| {
            b.agent.as_mut().is_some_and(|a| a.waits_in_app.take_if(|w| w.by == caller.who).is_some())
        })?;
        if caller.person { Ok(()) } else { self.goes_on_with(benchmark_id, caller) }
    }

    /// The owner as the one whose agent may leave the build as it is; None for a benchmark nobody owns.
    fn build_person(&self, owner: Option<&str>, single_user: bool) -> Option<Person> {
        let id = if single_user { Some(LOCAL_USER) } else { owner };
        id.map(|id| Person { id: id.to_string(), single_user })
    }

    /// The owner's agent works on a build again that it had left as it is.
    pub fn goes_on_with(&self, benchmark_id: &str, caller: &BuildCaller) -> LedgerResult<()> {
        let who = if caller.single_user { LOCAL_USER } else { &caller.who };
        if self.db.no_longer_left(who, &format!("benchmark:{benchmark_id}"))? {
            self.build_changed(benchmark_id);
        }
        Ok(())
    }

    /// `now` of a build whose agent stopped and said so with leave_topic: it is not at work, whatever it read since, and the
    /// owner has to do something. The reason is the owner's to read, as on the topic's page.
    pub fn agent_stopped(&self, state: &BuildState, caller: &BuildCaller) -> LedgerResult<Option<Value>> {
        let now = state.turn_now();
        if now["state"] != "agent_working" && (now["state"] != "no_agent" || now["reason"] == "signed_out") {
            return Ok(None);
        }
        let Some(p) = self.build_person(state.bench.owner.as_deref(), caller.single_user) else { return Ok(None) };
        let Some(left) = self.topic_left(&p, &format!("benchmark:{}", state.bench.id))? else { return Ok(None) };
        let mut out = json!({"step": now["step"], "step_no": now["step_no"], "criterion_id": now["criterion_id"], "state": "your_turn", "can_hand_to_agent": false});
        if p.single_user || caller.who == p.id {
            let why = left.reason.trim_end_matches('.');
            out["action"] = json!(AGENT_STOPPED.replace("$WHY", &format!(" It says: {why}.")));
            out["left"] = json!(left);
        } else {
            out["action"] = json!(AGENT_STOPPED.replace("$WHY", ""));
        }
        Ok(Some(out))
    }

    /// The agent leaves an answer it was to apply: the step is the owner's again. True when there was one.
    pub fn leave_answer(&self, benchmark_id: &str) -> LedgerResult<bool> {
        let state = || LedgerResult::Ok(self.build_state(self.build_bench(benchmark_id, None)?)?);
        let Some(before) = state()? else { return Ok(false) };
        if before.to_apply(before.rows().iter().find(|r| r.blocks())).is_none() {
            return Ok(false);
        }
        self.db.update_build(benchmark_id, |b| Ok(if let Some(q) = b.questions.last_mut() { q.left = true }))?;
        if let Some(after) = state()? {
            self.note_turn(&after)?;
        }
        Ok(true)
    }

    /// What the owner has to do on a step the agent left to them after their answer, with the agent's reason. The reason is
    /// theirs to read, so None for anybody else.
    pub fn left_to_owner(&self, state: &BuildState, caller: &BuildCaller) -> LedgerResult<Option<String>> {
        let (rows, now) = (state.rows(), state.turn_now());
        if now["state"] != "your_turn" || !state.answered(rows.iter().find(|r| r.blocks())).is_some_and(|(q, _)| q.left) {
            return Ok(None);
        }
        let Some(p) = self.build_person(state.bench.owner.as_deref(), caller.single_user).filter(|p| p.single_user || caller.who == p.id) else {
            return Ok(None);
        };
        let left = self.db.topics_left(&p.id)?.remove(&format!("benchmark:{}", state.bench.id));
        let action = now["action"].as_str().unwrap_or_default().trim_end_matches('.');
        Ok(left.map(|l| format!("{action}. Your agent says: {}", l.reason)))
    }

    fn touch_build_with(&self, benchmark_id: &str, caller: &BuildCaller, more: impl Fn(&mut Build) -> bool) -> LedgerResult<()> {
        if caller.person || self.db.get_build(benchmark_id)?.is_none() {
            return Ok(());
        }
        // only an agent that was not there, or that no longer waits, changes what the page says
        if self.db.update_build(benchmark_id, |b| Ok(caller.touch(b) | more(b)))? {
            self.build_changed(benchmark_id);
        }
        Ok(())
    }

    /// Where the benchmark's build is and its next task, for the `build` field of an answer; None without a build.
    pub fn build_receipt(&self, benchmark_id: &str) -> LedgerResult<Option<Map<String, Value>>> {
        let Some(state) = self.build_state(self.build_bench(benchmark_id, None)?)? else { return Ok(None) };
        self.note_turn(&state)?;
        let mut receipt = state.receipt();
        receipt.remove("benchmark_id");
        Ok(Some(receipt))
    }

    /// What `list_benchmarks` and `get_benchmark` say of a benchmark whose build is not finished: its status alone reads
    /// as ready to use. None once nothing blocks, and for a benchmark without a build.
    pub fn still_being_built(&self, benchmark_id: &str) -> LedgerResult<Option<String>> {
        let Some(state) = self.build_state(self.build_bench(benchmark_id, None)?)? else { return Ok(None) };
        let receipt = state.receipt();
        Ok((readiness(&state.rows()) != "scored_ready").then(|| {
            let place = receipt["now_at"].as_str().unwrap_or_default();
            format!("Still being built: not ready for scored runs. Now at {place}. Call read_benchmark_build for what is left.")
        }))
    }

    /// draft, pilot_ready or scored_ready; None for a benchmark without a build.
    pub fn build_readiness(&self, benchmark_id: &str) -> LedgerResult<Option<&'static str>> {
        Ok(self.build_state(self.build_bench(benchmark_id, None)?)?.map(|s| readiness(&s.rows())))
    }

    /// Whether a run at `stage` (its tags.stage) is recorded below the standard: a scored run on a benchmark whose build is
    /// not ready for one. It is a label, never a refusal. `readiness` is [`LedgerService::build_readiness`]'s.
    pub fn below_standard(readiness: Option<&str>, stage: Option<&str>) -> bool {
        stage == Some("scored") && readiness.is_some_and(|r| r != "scored_ready")
    }

    /// The `build` field of the answer to a new version, read after it is published: the write-up and the scoring setup carry
    /// over, and what was recorded on `prior` has to be met again. None for a benchmark without a build.
    pub fn build_on_new_version(&self, benchmark_id: &str, prior: &str) -> LedgerResult<Option<Value>> {
        let Some(state) = self.build_state(self.build_bench(benchmark_id, None)?)? else { return Ok(None) };
        let redo: Vec<Value> = state
            .rows()
            .iter()
            .filter(|r| r.blocks())
            .map(|r| json!({"criterion_id": r.criterion.id, "title": r.criterion.title, "status": r.status}))
            .collect();
        let mut out = state.receipt();
        out.remove("benchmark_id");
        out.insert("to_redo".into(), json!(redo));
        out.insert(
            "note".into(),
            json!(format!(
                "This benchmark has a build. Evidence and reviews recorded on {prior} do not count for {}: the checks listed in to_redo have to be met again. Tell the owner.",
                state.bench.rev
            )),
        );
        Ok(Some(Value::Object(out)))
    }
}
