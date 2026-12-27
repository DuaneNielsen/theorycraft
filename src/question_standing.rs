//! Where each theory of a research question stands: its rank (the biggest effect where it was tested), its standing
//! (what its results add up to over the question's benchmarks), how much of the question it was tested on, and what the
//! question's owner runs next. The verdicts come from the benchmark ranking (service.rs); nothing is scored here.
use std::collections::HashMap;

use serde::Serialize;

use crate::models::{BenchmarkRanking, Ci90Result, LedgerError, LedgerResult, RankedTheoryRow};
use crate::service::LedgerService;
use crate::stats::r4;

/// How settled a verdict is, for the rank: a clear gain first, then a clear harm, then noise, then too few runs.
const VERDICT_ORDER: &[&str] = &["SIGNIFICANT_GAIN", "SIGNIFICANT_HARM", "NOISE", "NEEDS_RUNS"];
/// What a theory's results add up to, most settled first.
const STANDINGS: &[&str] = &[ESTABLISHED, PROMISING, "Mixed", "No effect", "Harmful", NEEDS_RUNS];
pub const ESTABLISHED: &str = "Established";
const PROMISING: &str = "Promising lead";
const NEEDS_RUNS: &str = "Needs runs";
/// Runs of an arm on a benchmark before its result is worth reading.
const RUNS_TO_SAY: usize = 3;
/// Stands for the model of a question that has neither a baseline nor a run.
const NO_MODEL: &str = "<model>";

/// A question as its standing needs it.
pub struct QuestionHead {
    pub question_id: String,
    pub owner: Option<String>,
    pub benchmark_ids: Vec<String>,
    /// The owner's baseline model, else the one with the most control runs on the question's benchmarks.
    pub model: Option<String>,
    pub scoring: std::collections::BTreeMap<String, String>,
}

/// The baseline of one of the question's benchmarks.
#[derive(Debug, Clone, Serialize)]
pub struct Baseline {
    pub benchmark_id: String,
    pub benchmark_owner: Option<String>,
    pub scorer_id: String,
    pub model: Option<String>,
    pub control_n: usize,
    pub uncertified_controls: Vec<String>,
}

/// A theory's result on one benchmark.
#[derive(Debug, Clone, Serialize)]
pub struct OnBenchmark {
    pub benchmark_id: String,
    pub theory_id: String,
    pub name: String,
    pub theory_owner: Option<String>,
    #[serde(flatten)]
    pub ci: Ci90Result,
    pub certified_runs: usize,
    pub notable_result: bool,
    pub badge: Option<String>,
    pub reproduced_by: Vec<String>,
    /// Who submitted the runs.
    pub contributors: Vec<String>,
}

impl OnBenchmark {
    fn of(benchmark_id: &str, r: RankedTheoryRow) -> Self {
        Self {
            benchmark_id: benchmark_id.to_string(),
            theory_id: r.theory_id,
            name: r.name,
            theory_owner: r.theory_owner,
            ci: r.ci,
            certified_runs: r.certified_runs,
            notable_result: r.notable_result,
            badge: r.badge,
            reproduced_by: r.reproduced_by,
            contributors: r.submitters.into_iter().map(|p| p.id).collect(),
        }
    }
}

/// How many of the question's benchmarks a theory has a verdict on.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Coverage {
    pub tested: usize,
    pub of: usize,
    pub untested_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TheoryStanding {
    pub rank: usize,
    pub theory_id: String,
    pub name: String,
    pub theory_owner: Option<String>,
    pub verdict: String,
    /// The mean change against the control over the benchmarks that have one.
    pub lift: Option<f64>,
    /// The interval of the one benchmark, when there is only one.
    pub ci90: Option<[f64; 2]>,
    pub certified_runs: usize,
    pub benchmarks: Vec<OnBenchmark>,
    pub standing: &'static str,
    pub standing_reason: String,
    pub coverage: Coverage,
    pub next_step: Option<String>,
}

pub struct QuestionStanding {
    pub baselines: Vec<Baseline>,
    /// In rank order.
    pub theories: Vec<TheoryStanding>,
}

/// Whether the question has an answer, and the sentence that says so.
#[derive(Debug, Clone, Serialize)]
pub struct Answer {
    pub answered: bool,
    pub theory_id: Option<String>,
    pub standing: Option<&'static str>,
    pub text: String,
}

/// Where a standing comes in the order of questions; a question with no theory yet comes last.
pub fn standing_order(standing: Option<&str>) -> usize {
    standing.and_then(|s| STANDINGS.iter().position(|x| *x == s)).unwrap_or(STANDINGS.len())
}

fn verdict_order(v: &str) -> usize {
    VERDICT_ORDER.iter().position(|x| *x == v).unwrap_or(VERDICT_ORDER.len())
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// One theory from its results; its rank is given when all are sorted. A benchmark counts as tested once the theory has a
/// verdict there; too few runs, of it or of the baseline, is not tested.
fn stand(q: &QuestionHead, baselines: &[Baseline], on: Vec<OnBenchmark>) -> TheoryStanding {
    let theory_id = on[0].theory_id.clone();
    let deltas: Vec<f64> = on.iter().filter_map(|x| x.ci.delta_signed).collect();
    let lift = (!deltas.is_empty()).then(|| r4(deltas.iter().sum::<f64>() / deltas.len() as f64));
    let verdict = on.iter().map(|x| x.ci.verdict.as_str()).min_by_key(|v| verdict_order(v)).unwrap_or_default().to_string();

    let row = |id: &str| on.iter().find(|x| x.benchmark_id == id);
    let ids: Vec<&str> = baselines.iter().map(|b| b.benchmark_id.as_str()).collect();
    let (tested, untested): (Vec<&str>, Vec<&str>) = ids.iter().partition(|id| row(id).is_some_and(|x| x.ci.verdict != "NEEDS_RUNS"));
    let having = |v: &str| tested.iter().copied().filter(|id| row(id).is_some_and(|x| x.ci.verdict == v)).collect::<Vec<_>>();
    let (gain, harm, flat) = (having("SIGNIFICANT_GAIN"), having("SIGNIFICANT_HARM"), having("NOISE"));
    let standing = if tested.is_empty() {
        NEEDS_RUNS
    } else if !gain.is_empty() && !(harm.is_empty() && flat.is_empty()) {
        "Mixed"
    } else if !gain.is_empty() {
        if untested.is_empty() { ESTABLISHED } else { PROMISING }
    } else if !harm.is_empty() {
        "Harmful"
    } else if untested.is_empty() {
        "No effect"
    } else {
        NEEDS_RUNS
    };

    let (short, unrun): (Vec<&str>, Vec<&str>) = untested.iter().partition(|id| row(id).is_some());
    let parts = [
        ("Clear gain on", &gain),
        ("Clear harm on", &harm),
        ("No clear effect on", &flat),
        ("Too few runs to say on", &short),
        ("Not yet run on", &unrun),
    ];
    let mut standing_reason = String::new();
    for (label, list) in parts.into_iter().filter(|(_, list)| !list.is_empty()) {
        if standing_reason.is_empty() {
            standing_reason = format!("{label} {}", list.join(", "));
        } else {
            standing_reason += &format!("; {} {}", label.to_lowercase(), list.join(", "));
        }
    }
    standing_reason.push('.');

    let next_step = match untested.split_first() {
        Some((id, rest)) if standing == PROMISING || standing == NEEDS_RUNS => {
            let controls = row(id).map_or_else(|| baselines.iter().find(|b| b.benchmark_id == *id).map_or(0, |b| b.control_n), |x| x.ci.n_control);
            let runs = row(id).map_or(0, |x| x.ci.n_treatment);
            Some(next_step(q, &theory_id, id, rest, standing, runs, controls))
        }
        _ => None,
    };
    let coverage = Coverage { tested: tested.len(), of: ids.len(), untested_on: untested.iter().map(|s| s.to_string()).collect() };
    TheoryStanding {
        rank: 0,
        name: on[0].name.clone(),
        theory_owner: on[0].theory_owner.clone(),
        verdict,
        lift,
        ci90: if on.len() == 1 { on[0].ci.ci90 } else { None },
        certified_runs: on.iter().map(|x| x.certified_runs).sum(),
        standing,
        standing_reason,
        coverage,
        next_step,
        theory_id,
        benchmarks: on,
    }
}

/// What the question's owner runs next on benchmark `id`, where the theory has `runs` runs and the baseline `controls`.
fn next_step(q: &QuestionHead, theory: &str, id: &str, rest: &[&str], standing: &str, runs: usize, controls: usize) -> String {
    let (question, model) = (&q.question_id, q.model.as_deref().unwrap_or(NO_MODEL));
    let mut out = match &q.owner {
        Some(owner) => format!("For {owner}, who owns {question}: "),
        None => format!("For whoever owns {question}: "),
    };
    let more = RUNS_TO_SAY.saturating_sub(runs);
    if more > 0 {
        out += &format!(
            "run {theory} on {id}, {more} more run{} on {model}, and record each with record_run {{ benchmark_id: \"{id}\", arm: \"{theory}\", \
             theory_id: \"{theory}\", model: \"{model}\", question: \"{question}\", status: \"ok\", outcomes: [...], code_ref: {{ repo, commit }} }}.",
            plural(more)
        );
    } else {
        out += &format!("{theory} has its runs on {id}.");
    }
    let more_controls = RUNS_TO_SAY.saturating_sub(controls);
    if more_controls > 0 {
        out += &format!(
            " The baseline on {id} has {controls} control run{} and needs {RUNS_TO_SAY}: record {more_controls} more the same way with \
             arm: \"CONTROL\" and no theory_id.",
            plural(controls)
        );
    }
    let others = rest.join(", ");
    out += &match (standing == PROMISING, rest.is_empty()) {
        (true, false) => format!(" That says whether the gain holds on {id}; {others} still to run before it can be Established."),
        (true, true) => {
            format!(" A clear gain there too makes {theory} Established on {question}: an answer, not a lead. Anything else makes it Mixed.")
        }
        (false, false) => format!(" That gives {theory} a result on {id}; {others} still to run after it."),
        (false, true) => format!(" That gives {theory} a result on {id}."),
    };
    out
}

/// The question's theories in rank order, from the ranking of each of its benchmarks.
fn combine(q: &QuestionHead, baselines: Vec<Baseline>, rankings: Vec<(String, Vec<RankedTheoryRow>)>) -> QuestionStanding {
    let mut by_theory: Vec<Vec<OnBenchmark>> = Vec::new();
    for (benchmark_id, rows) in rankings {
        for r in rows {
            let x = OnBenchmark::of(&benchmark_id, r);
            match by_theory.iter_mut().find(|t| t[0].theory_id == x.theory_id) {
                Some(t) => t.push(x),
                None => by_theory.push(vec![x]),
            }
        }
    }
    let mut theories: Vec<TheoryStanding> = by_theory.into_iter().map(|on| stand(q, &baselines, on)).collect();
    let lift = |t: &TheoryStanding| t.lift.unwrap_or(-999.0);
    // a theory that only does harm comes last, so it never leads
    let place = |t: &TheoryStanding| if t.verdict == "SIGNIFICANT_HARM" { usize::MAX } else { verdict_order(&t.verdict) };
    theories.sort_by(|a, b| place(a).cmp(&place(b)).then_with(|| lift(b).total_cmp(&lift(a))));
    for (i, t) in theories.iter_mut().enumerate() {
        t.rank = i + 1;
    }
    QuestionStanding { baselines, theories }
}

/// A question has an answer only when the theory at the top of its ranking is Established.
pub fn answer(question_id: &str, theories: &[TheoryStanding]) -> Answer {
    let Some(lead) = theories.first() else {
        return Answer {
            answered: false,
            theory_id: None,
            standing: None,
            text: format!("No answer yet: no theory of {question_id} has a run on its benchmarks."),
        };
    };
    let who = format!("{} ({})", lead.theory_id, lead.name);
    let cover = format!("tested on {} of {} benchmark{}", lead.coverage.tested, lead.coverage.of, plural(lead.coverage.of));
    let next = lead.next_step.as_deref().map(|n| format!(" {n}")).unwrap_or_default();
    let mut text = match lead.standing {
        ESTABLISHED => format!("Answered: {who} is Established, a clear gain on every benchmark of the question ({cover})."),
        PROMISING => format!("No answer yet. {who} is leading, not confirmed: a promising lead, {cover}. {}{next}", lead.standing_reason),
        other => format!("No answer yet. {who} ranks first, and its standing is {other} ({cover}). {}{next}", lead.standing_reason),
    };
    let also: Vec<&str> = theories[1..].iter().filter(|t| t.standing == ESTABLISHED).map(|t| t.theory_id.as_str()).collect();
    if !also.is_empty() && lead.standing != ESTABLISHED {
        text += &format!(" Established lower in the ranking: {}.", also.join(", "));
    }
    Answer { answered: lead.standing == ESTABLISHED, theory_id: Some(lead.theory_id.clone()), standing: Some(lead.standing), text }
}

/// Benchmark rankings already read in this call, by benchmark, scorer and model: questions share benchmarks.
pub type Rankings = HashMap<(String, Option<String>, String), BenchmarkRanking>;

impl LedgerService {
    pub fn question_head(&self, question_id: &str) -> LedgerResult<QuestionHead> {
        let owner = self.db.question_owner(question_id)?.ok_or_else(|| LedgerError::NotFound(format!("unknown question: {question_id}")))?;
        let benchmark_ids = self.db.list_question_benchmarks(question_id)?;
        let (baseline, scoring) = self.db.question_config(question_id)?;
        let model = match baseline {
            Some(b) => Some(b.model),
            None => self.most_controlled_model(&benchmark_ids)?,
        };
        Ok(QuestionHead { question_id: question_id.to_string(), owner, benchmark_ids, model, scoring })
    }

    /// The model with the most ok control runs on the current versions of these benchmarks; None without a control run.
    pub fn most_controlled_model(&self, benchmark_ids: &[String]) -> LedgerResult<Option<String>> {
        let mut n: std::collections::BTreeMap<String, usize> = Default::default();
        for id in benchmark_ids {
            let Some(b) = self.db.get_benchmark(id)? else { continue };
            for r in self.db.list_runs(Some(id), Some(&b.current_version), None, Some("CONTROL"), None, Some("ok"), None)? {
                *n.entry(r.model).or_default() += 1;
            }
        }
        // the first by name of those that have the most
        Ok(n.into_iter().rev().max_by_key(|(_, n)| *n).map(|(m, _)| m))
    }

    pub async fn question_standing(&self, q: &QuestionHead, certified_only: bool, read: &mut Rankings) -> LedgerResult<QuestionStanding> {
        let own = self.db.ranked_theories(&q.question_id)?;
        let mut baselines = Vec::new();
        let mut rankings = Vec::new();
        for id in &q.benchmark_ids {
            if self.db.get_benchmark(id)?.is_none() {
                continue;
            }
            let scorer = q.scoring.get(id).cloned();
            let model = q.model.clone().unwrap_or_default();
            let key = (id.clone(), scorer.clone(), model.clone());
            if !read.contains_key(&key) {
                let ranking = self.rank_benchmark_filtered(id, scorer.as_deref(), &model, None, certified_only).await?;
                read.insert(key.clone(), ranking);
            }
            let ranking = &read[&key];
            baselines.push(Baseline {
                benchmark_id: id.clone(),
                benchmark_owner: self.db.benchmark_owner(id)?.flatten(),
                scorer_id: ranking.scorer_id.clone(),
                model: q.model.clone(),
                control_n: ranking.control_n,
                uncertified_controls: if certified_only { Vec::new() } else { ranking.uncertified_controls.clone() },
            });
            // the benchmark ranks every theory run on it; the question only its own
            rankings.push((id.clone(), ranking.rankings.iter().filter(|r| own.contains(&r.theory_id)).cloned().collect()));
        }
        Ok(combine(q, baselines, rankings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A question on the benchmarks a, b and c, each with `controls` controls.
    fn question(benchmarks: &[&str], controls: usize) -> (QuestionHead, Vec<Baseline>) {
        let q = QuestionHead {
            question_id: "Q-X".into(),
            owner: Some("rae".into()),
            benchmark_ids: benchmarks.iter().map(|b| b.to_string()).collect(),
            model: Some("m1".into()),
            scoring: Default::default(),
        };
        let baselines = benchmarks
            .iter()
            .map(|b| Baseline {
                benchmark_id: b.to_string(),
                benchmark_owner: None,
                scorer_id: "s".into(),
                model: Some("m1".into()),
                control_n: controls,
                uncertified_controls: vec![],
            })
            .collect();
        (q, baselines)
    }

    fn row(theory: &str, verdict: &str, delta: Option<f64>, runs: usize) -> RankedTheoryRow {
        serde_json::from_value(serde_json::json!({
            "rank": 1, "theory_id": theory, "name": theory, "n_control": 4, "n_treatment": runs, "delta_signed": delta, "ci90": null,
            "verdict": verdict, "has_confidence": false, "token_ratio": null
        }))
        .unwrap()
    }

    /// The standing of a theory with these verdicts on a, b, c ("" is no run there).
    fn standing(verdicts: &[&str]) -> TheoryStanding {
        let ids = &["a", "b", "c"][..verdicts.len()];
        let (q, baselines) = question(ids, 4);
        let rows = ids.iter().zip(verdicts).filter(|(_, v)| !v.is_empty()).map(|(id, v)| (id.to_string(), vec![row("TH-1", v, Some(0.1), 1)])).collect();
        combine(&q, baselines, rows).theories.remove(0)
    }

    const GAIN: &str = "SIGNIFICANT_GAIN";
    const HARM: &str = "SIGNIFICANT_HARM";
    const FLAT: &str = "NOISE";
    const FEW: &str = "NEEDS_RUNS";

    #[test]
    fn a_standing_is_what_the_results_add_up_to() {
        for (verdicts, expected) in [
            (vec![GAIN, GAIN], ESTABLISHED),
            (vec![GAIN, ""], PROMISING),
            (vec![GAIN, FEW], PROMISING),
            (vec![GAIN, FLAT], "Mixed"),
            (vec![GAIN, HARM, ""], "Mixed"),
            (vec![HARM, ""], "Harmful"),
            (vec![HARM, FLAT], "Harmful"),
            (vec![FLAT, FLAT], "No effect"),
            (vec![FLAT, ""], NEEDS_RUNS),
            (vec![FEW], NEEDS_RUNS),
        ] {
            let t = standing(&verdicts);
            assert_eq!(t.standing, expected, "{verdicts:?}");
            assert_eq!(t.next_step.is_some(), matches!(expected, PROMISING | NEEDS_RUNS), "{verdicts:?}");
        }
        let t = standing(&[GAIN, FEW, ""]);
        assert_eq!(t.standing_reason, "Clear gain on a; too few runs to say on b; not yet run on c.");
        assert_eq!(t.coverage, Coverage { tested: 1, of: 3, untested_on: vec!["b".into(), "c".into()] });
        assert!(t.next_step.unwrap().ends_with("c still to run before it can be Established."));
    }

    #[test]
    fn the_next_step_asks_for_the_runs_and_the_controls_that_are_missing() {
        let (q, baselines) = question(&["a", "b"], 1);
        let t = combine(&q, baselines, vec![("a".into(), vec![row("TH-1", GAIN, Some(0.2), 3)])]).theories.remove(0);
        let next = t.next_step.unwrap();
        assert!(next.starts_with("For rae, who owns Q-X: run TH-1 on b, 3 more runs on m1, and record each with record_run"), "{next}");
        assert!(next.contains("The baseline on b has 1 control run and needs 3: record 2 more the same way"), "{next}");
    }

    #[test]
    fn a_clear_gain_ranks_first_and_only_an_established_leader_is_an_answer() {
        let (q, baselines) = question(&["a", "b"], 4);
        let both = |v: &str, d: f64| row(v, GAIN, Some(d), 3);
        let s = combine(
            &q,
            baselines,
            vec![
                ("a".into(), vec![row("TH-HARM", HARM, Some(-0.5), 3), both("TH-LEAD", 0.4), both("TH-BOTH", 0.2)]),
                ("b".into(), vec![both("TH-BOTH", 0.2)]),
            ],
        );
        let order: Vec<(usize, &str, &str)> = s.theories.iter().map(|t| (t.rank, t.theory_id.as_str(), t.standing)).collect();
        assert_eq!(order, [(1, "TH-LEAD", PROMISING), (2, "TH-BOTH", ESTABLISHED), (3, "TH-HARM", "Harmful")]);
        let a = answer("Q-X", &s.theories);
        assert!(!a.answered && a.text.contains("is leading, not confirmed") && a.text.ends_with("Established lower in the ranking: TH-BOTH."), "{a:?}");
        let a = answer("Q-X", &s.theories[1..]);
        assert!(a.answered && a.text.starts_with("Answered: TH-BOTH"), "{a:?}");
        assert_eq!(answer("Q-X", &[]).text, "No answer yet: no theory of Q-X has a run on its benchmarks.");
    }
}
