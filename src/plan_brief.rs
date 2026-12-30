//! What a question's experiment plan says to do next: the steps, whose turn it is, and one task written to be done cold.
//!
//! A step that takes more than one sitting is handed out a task at a time; which task is read from the ledger. The
//! texts are in `plan_tasks.json`, with the plan's own ids as `{placeholders}`.
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::planner::{PlanDecisionView, PlanNodeView, PlanView};

/// The task texts of every kind of step.
#[derive(Deserialize)]
struct Texts {
    calls_note: String,
    to_test_a_theory: String,
    /// The steps of a question's own plan, by kind.
    plan: BTreeMap<String, Step>,
    /// The steps of one theory's wave (`spec.theory_wave`), by kind.
    theory_wave: BTreeMap<String, Step>,
    /// Any other step: its instructions are the task.
    other: Step,
}

#[derive(Deserialize)]
struct Step {
    title: Option<String>,
    tasks: Vec<Task>,
}

#[derive(Deserialize)]
struct Task {
    title: Option<String>,
    know: Option<String>,
    success: String,
    calls: Value,
}

static TEXTS: LazyLock<Texts> = LazyLock::new(|| serde_json::from_str(include_str!("plan_tasks.json")).expect("plan_tasks.json"));

/// The values of a text's placeholders.
type Fill = BTreeMap<&'static str, String>;

/// `text` with each `{name}` that `fill` has replaced. Any other brace is part of the text.
fn filled(text: &str, fill: &Fill) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('{') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        match from[1..].split_once('}').and_then(|(name, after)| Some((fill.get(name)?, after))) {
            Some((value, after)) => {
                out.push_str(value);
                rest = after;
            }
            None => {
                out.push('{');
                rest = &from[1..];
            }
        }
    }
    out + rest
}

fn filled_value(v: &Value, fill: &Fill) -> Value {
    match v {
        Value::String(s) => json!(filled(s, fill)),
        Value::Array(a) => a.iter().map(|x| filled_value(x, fill)).collect(),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), filled_value(x, fill))).collect()),
        _ => v.clone(),
    }
}

/// How to add steps of one's own to the plan.
pub fn to_test_a_theory(question_id: &str) -> String {
    filled(&TEXTS.to_test_a_theory, &Fill::from([("qid", question_id.to_string())]))
}

fn is_open(n: &PlanNodeView) -> bool {
    !matches!(n.status.as_str(), "done" | "skipped" | "failed" | "cancelled")
}

fn is_theory_wave(n: &PlanNodeView) -> bool {
    n.spec["theory_wave"] == json!(true)
}

/// The texts of the step's kind, or none for a step that brings its own.
fn step_texts(n: &PlanNodeView) -> Option<&'static Step> {
    let texts: &'static Texts = &TEXTS;
    is_theory_wave(n).then(|| texts.theory_wave.get(&n.kind)).flatten().or_else(|| texts.plan.get(&n.kind))
}

fn title(n: &PlanNodeView) -> &str {
    step_texts(n).and_then(|s| s.title.as_deref()).unwrap_or(&n.title)
}

/// The values the texts of a step name. A step of a wave names that wave's arms, runs and benchmark; a step before any
/// wave names the first wave's.
fn fill_for(plan: &PlanView, n: &PlanNodeView) -> Fill {
    let text = |key: &str| n.spec[key].as_str().unwrap_or_default().to_string();
    let mut fill = Fill::from([("qid", plan.question_id.clone()), ("node", n.node_id.clone())]);
    let model = if is_theory_wave(n) {
        let runner = plan.runner_repo.clone().unwrap_or_else(|| "the question's runner repository".into());
        fill.extend([
            ("wave", n.wave.clone().unwrap_or_default()),
            ("theory", text("theory_id")),
            ("bench", text("benchmark_id")),
            ("n", n.spec["n"].to_string()),
            ("repo", runner),
        ]);
        text("model")
    } else {
        let of_wave = |x: &&PlanNodeView| match &n.wave {
            Some(w) => x.wave.as_ref() == Some(w),
            None => !is_theory_wave(x),
        };
        let scored = plan.nodes.iter().filter(of_wave).find(|x| x.kind == "scored_wave");
        let targets: Vec<_> = match scored {
            Some(s) if !s.run_targets.is_empty() => s.run_targets.iter().collect(),
            _ => plan.nodes.iter().filter(of_wave).flat_map(|x| &x.run_targets).collect(),
        };
        let mut arms: Vec<&str> = Vec::new();
        for t in &targets {
            if !arms.contains(&t.arm.as_str()) {
                arms.push(&t.arm);
            }
        }
        let treatments: Vec<&str> = arms.iter().copied().filter(|a| *a != "CONTROL").collect();
        let treatment = targets.iter().find(|t| t.arm != "CONTROL");
        let runs_per_arm = scored.and_then(|s| s.spec["n"].as_i64()).unwrap_or(3);
        let calibration = plan.nodes.iter().find(|x| x.kind == "calibration").and_then(|c| c.spec["calibration_n"].as_i64()).unwrap_or(10);
        let runs = arms.len() as i64 * runs_per_arm;
        // a step's own targets first: a calibration may run on another benchmark than the wave
        let first = n.run_targets.first().or(targets.first().copied());
        let wave = scored.and_then(|s| s.wave.clone()).or_else(|| n.wave.clone()).unwrap_or_else(|| "w1".into());
        fill.extend([
            ("WAVE", wave.to_uppercase()),
            ("wave", wave),
            ("bench", first.map_or("the benchmark".into(), |t| t.benchmark_id.clone())),
            ("arms", arms.join(", ")),
            ("arms_and", arms.join(" and ")),
            ("arms_vs", arms.join(" vs ")),
            ("arm_count", arms.len().to_string()),
            ("treatments", treatments.join(", ")),
            ("treatment", treatment.map_or("<theory id>".into(), |t| t.arm.clone())),
            ("treatment_theory", treatment.map_or("<theory id>".into(), |t| t.theory_id.clone().unwrap_or_else(|| t.arm.clone()))),
            ("n", runs_per_arm.to_string()),
            ("calib_n", calibration.to_string()),
            ("runs", runs.to_string()),
            ("tokens_k", (runs * 100).to_string()),
        ]);
        first.map_or("the baseline model".into(), |t| t.model.clone())
    };
    let version = plan.benchmark_versions.get(&fill["bench"]).cloned().unwrap_or_else(|| "<benchmark version>".into());
    fill.insert("rev", version);
    fill.insert("family", crate::advice::model_family(&model));
    fill.insert("model", model);
    fill
}

/// Which of a step's tasks is in hand: the first whose runs are not in.
fn task_index(n: &PlanNodeView, tasks: usize) -> usize {
    let ok: i64 = n.run_targets.iter().map(|t| t.observed.ok).sum();
    let needed: i64 = n.run_targets.iter().map(|t| t.target_n).sum();
    let every_arm = n.run_targets.iter().map(|t| t.observed.ok).min().unwrap_or(0) >= 1;
    let done: &[bool] = match n.kind.as_str() {
        "calibration" => &[ok >= 1, ok >= needed],
        "scored_wave" if !is_theory_wave(n) => &[every_arm, ok >= needed],
        _ => &[ok >= needed],
    };
    done.iter().position(|d| !d).unwrap_or(done.len()).min(tasks - 1)
}

/// The owner's task while a decision is open.
fn decide_task(plan: &PlanView, at: &str, d: &PlanDecisionView) -> Value {
    let options: Vec<String> = d
        .options
        .iter()
        .map(|o| if o.text.is_empty() { format!("- `{}` ({})", o.key, o.label) } else { format!("- `{}` ({}): {}", o.key, o.label, o.text) })
        .collect();
    let recommended = d.recommended.as_ref().map(|r| format!("\n\nThe agent recommends `{r}`.")).unwrap_or_default();
    json!({
        "step": at,
        "title": format!("Decide: {}", d.decision_id),
        "what_you_need_to_know": format!(
            "**The agent has stopped here and needs your decision.**\n\n{}\n\n**Options.**\n{}{recommended}\n\nOnly the owner of {} can answer. Nothing further happens on this plan until you do.",
            d.question_text, options.join("\n"), plan.question_id
        ),
        "success": "The decision is answered.",
        "calls_to_make": [{
            "tool": "answer_plan_decision",
            "args": {
                "question_id": plan.question_id,
                "decision_id": d.decision_id,
                "answer_key": d.recommended.as_deref().or(d.options.first().map(|o| o.key.as_str())),
                "answer_note": "Smoke is clean. Go."
            },
            "note": "The note is optional."
        }]
    })
}

/// The agent's task on a step with no open decision.
fn step_task(plan: &PlanView, at: &str, n: &PlanNodeView) -> Value {
    let texts = step_texts(n).unwrap_or(&TEXTS.other);
    let fill = fill_for(plan, n);
    let i = task_index(n, texts.tasks.len());
    let part = if texts.tasks.len() > 1 { format!(", task {} of {}", i + 1, texts.tasks.len()) } else { String::new() };
    let task = &texts.tasks[i];
    let own_text = || n.instructions.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| n.title.clone());
    let mut know = task.know.as_deref().map_or_else(own_text, |t| filled(t, &fill));
    let mut calls = filled_value(&task.calls, &fill);

    let mut so_far: Vec<String> = n
        .run_targets
        .iter()
        .map(|t| {
            let mut line = format!("{}: {} of {} ok runs", t.arm, t.observed.ok, t.target_n);
            if t.observed.running > 0 {
                line += &format!(", {} running", t.observed.running);
            }
            if t.observed.failed > 0 {
                line += &format!(", {} failed", t.observed.failed);
            }
            if t.gates.smoke != "not_required" {
                line += &format!("; smoke gate {}", t.gates.smoke);
            }
            line
        })
        .collect();
    if let Some(d) = plan.decisions.iter().rfind(|d| d.node_id == n.node_id && d.status == "answered") {
        let note = d.answer_note.as_ref().filter(|t| !t.is_empty()).map(|t| format!(" (\"{t}\")")).unwrap_or_default();
        so_far.push(format!("The owner answered {}: {}{note}", d.decision_id, d.answer_key.as_deref().unwrap_or_default()));
        if n.approval_state == "approved" {
            know = "**The owner has approved.** Mark this step done, citing the decision. The next step opens once you do.".into();
            calls = json!([{
                "tool": "complete_experiment_step",
                "args": {
                    "question_id": plan.question_id,
                    "node_id": n.node_id,
                    "outcome": "passed",
                    "outcome_note": format!("EXAMPLE: Owner approved ({}).", d.decision_id),
                    "evidence": {"approval_ref": d.decision_id}
                }
            }]);
        }
    }

    let mut out = json!({
        "step": format!("{at}{part}"),
        "title": filled(task.title.as_deref().unwrap_or(title(n)), &fill),
        "what_you_need_to_know": know,
        "success": filled(&task.success, &fill),
        "calls_to_make": calls,
        "calls_note": TEXTS.calls_note,
    });
    if !so_far.is_empty() {
        out["so_far"] = json!(so_far);
    }
    out
}

/// How many runs a new plan asks for, as a sentence to add to the answer; empty when it plans none.
pub fn runs_planned(plan: &PlanView) -> String {
    let step = |kind: &str| plan.nodes.iter().find(|n| n.kind == kind && !n.run_targets.is_empty());
    let count = |n: i64, what: &str| format!("{n} {what} run{}", if n == 1 { "" } else { "s" });
    let mut parts = Vec::new();
    if let Some(n) = step("calibration") {
        parts.push(format!("{} in calibration", count(n.run_targets[0].target_n, "baseline")));
    }
    if let (Some(smoke), Some(scored)) = (step("smoke"), step("scored_wave")) {
        let arms: Vec<&str> = scored.spec["arms"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        parts.push(format!(
            "in the wave {} and {} for each arm ({})",
            count(smoke.run_targets[0].target_n, "smoke"),
            count(scored.run_targets[0].target_n, "scored"),
            arms.join(", ")
        ));
    }
    let Some(first) = plan.nodes.iter().find(|n| !n.run_targets.is_empty()).filter(|_| !parts.is_empty()) else { return String::new() };
    let mut benches: Vec<&str> = Vec::new();
    for t in &first.run_targets {
        if !benches.contains(&t.benchmark_id.as_str()) {
            benches.push(&t.benchmark_id);
        }
    }
    let each = if benches.len() > 1 { "each of " } else { "" };
    format!(" Runs planned on {each}{}: {}.", benches.join(", "), parts.join("; "))
}

/// Where a reader is on the plan. On a plan several people work, each sees their own steps, with the others' beside them.
struct Place<'a> {
    own: Vec<&'a PlanNodeView>,
    others: Vec<Value>,
    /// The step in hand, by its place in `own`.
    now: Option<usize>,
}

fn place<'a>(plan: &'a PlanView, who: Option<&str>) -> Place<'a> {
    let shared = plan.nodes.iter().map(|n| n.contributor.as_deref()).collect::<HashSet<_>>().len() > 1;
    let is_own = |n: &&PlanNodeView| !shared || who.is_none() || n.contributor.as_deref() == who;
    let own: Vec<_> = plan.nodes.iter().filter(is_own).collect();
    let others = plan
        .nodes
        .iter()
        .filter(|n| shared && n.contributor.as_deref() != who && is_open(n))
        .map(|n| json!({"contributor": n.contributor, "step": n.title, "freshness": n.freshness, "hours_since_activity": n.hours_since_activity}))
        .collect();
    let now = own.iter().position(|n| is_open(n));
    Place { own, others, now }
}

/// The step in hand, with whose turn it is and its task.
fn in_hand(plan: &PlanView, at: &Place, i: usize) -> (String, &'static str, Value) {
    let n = at.own[i];
    let step = format!("Step {} of {}: {}", i + 1, at.own.len(), title(n));
    match plan.decisions.iter().find(|d| d.node_id == n.node_id && d.status == "open") {
        Some(d) => (step.clone(), "owner", decide_task(plan, &step, d)),
        None => (step.clone(), "agent", step_task(plan, &step, n)),
    }
}

/// The step that waits for the agent of `who`, as the brief names it. None when it is the owner's turn, when the step is
/// another's, or when an agent is running it right now.
pub fn waits_for_agent(plan: &PlanView, who: Option<&str>) -> Option<String> {
    let at = place(plan, who);
    let i = at.now?;
    let n = at.own[i];
    if who.is_some() && n.contributor.as_deref() != who || n.status == "running" && n.freshness == "active" {
        return None;
    }
    let (_, turn, task) = in_hand(plan, &at, i);
    (turn == "agent").then(|| task["step"].as_str().unwrap_or_default().to_string())
}

/// What a read of the plan answers: the reader's steps, whose turn it is and the one task in hand.
pub fn brief(plan: &PlanView, who: Option<&str>) -> Map<String, Value> {
    let at = place(plan, who);
    let steps: Vec<String> = at
        .own
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let state = if !is_open(n) { " (done)" } else if at.now == Some(i) { " (now)" } else { "" };
            format!("{}. {}{state}", i + 1, title(n))
        })
        .collect();
    let (turn, task) = match at.now {
        Some(i) => {
            let (_, turn, task) = in_hand(plan, &at, i);
            (turn, task)
        }
        None => ("nobody", Value::Null),
    };
    let mut out = json!({"question_id": plan.question_id, "steps": steps, "turn": turn, "task": task});
    if at.own.is_empty() {
        out["others_at_work"] = json!(at.others);
        out["to_test_a_theory"] = json!(to_test_a_theory(&plan.question_id));
    } else if at.now.is_some() && !at.others.is_empty() {
        out["others_at_work"] = json!(at.others);
    }
    object(out)
}

/// What a write on the plan answers with: where the plan is now and the next task itself.
pub fn receipt(plan: &PlanView, who: Option<&str>) -> Map<String, Value> {
    let q = &plan.question_id;
    let at = place(plan, who);
    let (now_at, turn, next, task) = match at.now {
        None if at.own.is_empty() => ("You have no steps on this plan.".into(), "nobody", to_test_a_theory(q), None),
        None => (format!("All {} steps are done.", at.own.len()), "nobody", "Nothing left to do on this plan.".into(), None),
        Some(i) => match in_hand(plan, &at, i) {
            (step, "owner", _) => {
                let next = format!("Waiting on the question owner. Call read_experiment_plan {{ question_id: \"{q}\" }} once they have answered.");
                (step, "owner", next, None)
            }
            (step, turn, task) => (step, turn, "Your next task is in next_task.".into(), Some(task)),
        },
    };
    let mut out = json!({"question_id": q, "now_at": now_at, "turn": turn, "next": next});
    if let Some(task) = task {
        out["next_task"] = task;
    }
    object(out)
}

/// `head` with the fields of a brief or receipt.
pub fn joined(mut head: Value, rest: Map<String, Value>) -> Value {
    if let Some(o) = head.as_object_mut() {
        o.extend(rest);
    }
    head
}

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(o) => o,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_brace_that_is_not_a_placeholder_stays() {
        let fill = Fill::from([("qid", "Q1".to_string())]);
        assert_eq!(filled("call x { question_id: \"{qid}\" } {other} {", &fill), "call x { question_id: \"Q1\" } {other} {");
    }

    /// Every placeholder of the texts has a value where it is used.
    #[test]
    fn every_text_is_filled() {
        let db = crate::db::LedgerDb::open_in_memory().unwrap();
        let mut plan = crate::planner::tests::wave_plan(&db);
        plan.nodes.iter_mut().for_each(|n| n.contributor = None);
        let names = ["qid", "node", "wave", "WAVE", "bench", "rev", "model", "family", "arms", "arms_and", "arms_vs", "arm_count", "treatments", "treatment",
            "treatment_theory", "n", "calib_n", "runs", "tokens_k", "theory", "repo"];
        let check = |plan: &PlanView, n: &PlanNodeView, step: &Step| {
            let fill = fill_for(plan, n);
            for t in &step.tasks {
                let text = json!([t.title.as_deref().map(|k| filled(k, &fill)), t.know.as_deref().map(|k| filled(k, &fill)), filled(&t.success, &fill), filled_value(&t.calls, &fill)]).to_string();
                for name in names {
                    assert!(!text.contains(&format!("{{{name}}}")), "{{{name}}} is left in {} {}: {text}", n.kind, n.node_id);
                }
            }
        };
        for n in &plan.nodes {
            check(&plan, n, &TEXTS.plan[&n.kind]);
        }
        assert_eq!(plan.nodes.len(), TEXTS.plan.len(), "the standard plan has every kind of step");
        for (kind, step) in &TEXTS.theory_wave {
            let mut n = plan.nodes[3].clone();
            n.kind = kind.clone();
            n.spec = json!({"theory_wave": true, "theory_id": "TH-1", "n": 3, "benchmark_id": "b", "model": "m-1"});
            check(&plan, &n, step);
        }
    }
}
