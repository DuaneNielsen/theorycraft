//! One cross-benchmark comparison: which benchmark is hardest, and which is most sensitive to a
//! theory, answered in one read (MCP compare_benchmarks, REST GET /api/v1/benchmarks/compare). The definitions are the
//! ones Duane accepted; changing them is a change to the two ranking functions below.
//!
//! - **Hardest**: the lowest CONTROL median as a share of saturation, i.e. on the official scorer's progress scale
//!   (0 at the scorer's floor, 1 at its ceiling, the "progress" block of get_controls_summary). Over several models the
//!   benchmark takes its hardest model (the lowest share), as the pooled-lift benchmark order does. A benchmark whose
//!   scorer declares no floor and ceiling has no saturation bound: it is ranked in a separate list on its raw control
//!   median (in its own scorer's units, grouped by scorer, the hardest end first) and never mixed with the bounded ones.
//! - **Most sensitive**: the median |logit lift| across the benchmark's theories divided by the control run-to-run
//!   spread. A theory's lift on the benchmark is the part-1 pooled logit lift (crate::pooled_lift: study_lift per
//!   model, DerSimonian-Laird pooled over the models) on log_gap_score; the spread is the standard deviation of the
//!   control logits (pooled within model), floored at the same 0.2 (variance 0.04) the lift's own variance is floored at,
//!   so identical controls do not divide by zero.
//!   A theory counts on the benchmarks its questions link (the ledger's ranking rule, as score_runs applies it).
//! - **Not rankable**: a benchmark that is not active, or has fewer than 2 control runs (on any one model), is listed
//!   with the reason instead of ranked; for sensitivity also one with fewer than 2 theories with a lift, or one that is
//!   not scored with log_gap_score (there is no logit lift to rank).
use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::models::LedgerResult;
use crate::pooled_lift::{LIFT_SCORER, Study, VAR_FLOOR, logit_clamped, meta_pool, sample_var, study_lift};
use crate::service::LedgerService;

/// One model's CONTROL runs on a benchmark's official scorer.
#[derive(Debug, Clone)]
pub struct ModelControl {
    pub model: String,
    pub n: usize,
    pub median: f64,
    /// (control median as a share of saturation, floor, ceiling) when the scorer has a saturation bound.
    pub progress: Option<(f64, f64, f64)>,
}

/// What the comparison needs to know about one benchmark.
#[derive(Debug, Clone)]
pub struct BenchFacts {
    pub benchmark_id: String,
    pub status: String,
    pub scorer_id: String,
    /// The official scorer's direction ("higher" or "lower").
    pub direction: String,
    pub controls: Vec<ModelControl>,
    /// log_gap_score is registered on the benchmark (the logit lift is computed on it).
    pub is_log_gap: bool,
    /// (model, log_gap_score ranking as score_runs returns it); None where it could not be computed.
    pub rankings: Vec<(String, Option<Value>)>,
}

fn nums(v: &Value) -> Vec<f64> {
    v.as_array().into_iter().flatten().filter_map(Value::as_f64).collect()
}

fn median(vals: &[f64]) -> Option<f64> {
    if vals.is_empty() {
        return None;
    }
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let m = s.len() / 2;
    Some(if s.len() % 2 == 1 { s[m] } else { 0.5 * (s[m - 1] + s[m]) })
}

fn cmp_f(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

fn too_few_controls(most: usize) -> String {
    format!("fewer than 2 control runs (most on one model: {most})")
}

fn not_active(status: &str) -> String {
    format!("status is {status}: only active benchmarks are compared")
}

/// The hardest ranking: {bounded, unbounded, not_rankable}.
pub fn rank_hardest(benches: &[BenchFacts]) -> Value {
    let mut bounded: Vec<(f64, Value)> = Vec::new();
    let mut unbounded: Vec<(String, f64, Value)> = Vec::new();
    let mut not_rankable = Vec::new();
    for b in benches {
        if b.status != "active" {
            not_rankable.push(json!({"benchmark_id": b.benchmark_id, "reasons": [not_active(&b.status)]}));
            continue;
        }
        let usable: Vec<&ModelControl> = b.controls.iter().filter(|c| c.n >= 2 && c.median.is_finite()).collect();
        if usable.is_empty() {
            let most = b.controls.iter().map(|c| c.n).max().unwrap_or(0);
            not_rankable.push(json!({"benchmark_id": b.benchmark_id, "reasons": [too_few_controls(most)]}));
            continue;
        }
        let with_bound: Vec<(&ModelControl, (f64, f64, f64))> =
            usable.iter().filter_map(|c| c.progress.filter(|p| p.0.is_finite()).map(|p| (*c, p))).collect();
        if let Some((c, (share, floor, ceiling))) =
            with_bound.into_iter().min_by(|a, b| cmp_f(a.1.0, b.1.0).then_with(|| a.0.model.cmp(&b.0.model)))
        {
            bounded.push((share, json!({
                "benchmark_id": b.benchmark_id, "scorer_id": b.scorer_id, "control_share_of_saturation": share,
                "control_median": c.median, "floor": floor, "ceiling": ceiling, "model": c.model, "n_control": c.n,
            })));
        } else {
            // No saturation bound: the hardest model is the one furthest from the good end of the scorer.
            let lower = b.direction == "lower";
            let key = |c: &ModelControl| if lower { -c.median } else { c.median };
            let c = usable.into_iter().min_by(|x, y| cmp_f(key(x), key(y)).then_with(|| x.model.cmp(&y.model))).expect("non-empty");
            unbounded.push((b.scorer_id.clone(), key(c), json!({
                "benchmark_id": b.benchmark_id, "scorer_id": b.scorer_id, "direction": b.direction,
                "control_median": c.median, "model": c.model, "n_control": c.n,
                "reason_unbounded": format!("{} declares no floor and ceiling, so there is no saturation bound", b.scorer_id),
            })));
        }
    }
    bounded.sort_by(|a, b| cmp_f(a.0, b.0).then_with(|| a.1["benchmark_id"].as_str().cmp(&b.1["benchmark_id"].as_str())));
    unbounded.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| cmp_f(a.1, b.1)).then_with(|| a.2["benchmark_id"].as_str().cmp(&b.2["benchmark_id"].as_str()))
    });
    let ranked = |rows: Vec<Value>| -> Vec<Value> {
        rows.into_iter().enumerate().map(|(i, mut r)| { r["rank"] = json!(i + 1); r }).collect()
    };
    let bounded = ranked(bounded.into_iter().map(|x| x.1).collect());
    // Ranked within each scorer: raw medians of different scorers are not comparable.
    let mut by_scorer: BTreeMap<String, usize> = BTreeMap::new();
    let unbounded: Vec<Value> = unbounded
        .into_iter()
        .map(|(sid, _, mut r)| {
            let n = by_scorer.entry(sid).or_default();
            *n += 1;
            r["rank_in_scorer"] = json!(*n);
            r
        })
        .collect();
    json!({
        "hardest": bounded.first().map(|r| r["benchmark_id"].clone()),
        "bounded": bounded,
        "unbounded": unbounded,
        "unbounded_note": "benchmarks without a saturation bound, ranked separately on their raw control median within each scorer (hardest end first); never compare them with the bounded list or across scorers",
        "not_rankable": not_rankable,
    })
}

/// The most-sensitive ranking: {ranked, not_rankable}.
pub fn rank_sensitivity(benches: &[BenchFacts]) -> Value {
    let mut ranked: Vec<(f64, Value)> = Vec::new();
    let mut not_rankable = Vec::new();
    for b in benches {
        if b.status != "active" {
            not_rankable.push(json!({"benchmark_id": b.benchmark_id, "reasons": [not_active(&b.status)]}));
            continue;
        }
        if !b.is_log_gap {
            not_rankable.push(json!({"benchmark_id": b.benchmark_id, "reasons": [format!(
                "not scored with {LIFT_SCORER} (official scorer {}): the logit lift is computed on {LIFT_SCORER} only", b.scorer_id)]}));
            continue;
        }
        let (mut ss, mut df, mut most, mut n_control) = (0.0, 0usize, 0usize, 0usize);
        let mut studies: Vec<(String, Vec<Study>)> = Vec::new();
        for (model, r) in &b.rankings {
            let Some(r) = r else { continue };
            let ctrl = nums(&r["control_values"]);
            most = most.max(ctrl.len());
            n_control += ctrl.len();
            if ctrl.len() >= 2 {
                let logits: Vec<f64> = ctrl.iter().map(|v| logit_clamped(*v)).collect();
                ss += sample_var(&logits) * (ctrl.len() - 1) as f64;
                df += ctrl.len() - 1;
            }
            for row in r["rankings"].as_array().into_iter().flatten() {
                let (Some(tid), vals) = (row["theory_id"].as_str(), nums(&row["treatment_values"])) else { continue };
                if vals.is_empty() || ctrl.is_empty() {
                    continue;
                }
                let (delta, variance) = study_lift(&ctrl, &vals);
                let s = Study { benchmark_id: b.benchmark_id.clone(), model: model.clone(), delta, variance, n: vals.len() };
                match studies.iter_mut().find(|(t, _)| t == tid) {
                    Some((_, v)) => v.push(s),
                    None => studies.push((tid.to_string(), vec![s])),
                }
            }
        }
        let mut lifts: Vec<Value> = studies
            .iter()
            .filter_map(|(tid, s)| meta_pool(s).map(|p| json!({"theory_id": tid, "lift": p.delta, "k": p.k, "n_treatment": s.iter().map(|x| x.n).sum::<usize>()})))
            .collect();
        lifts.sort_by(|a, b| {
            cmp_f(b["lift"].as_f64().unwrap_or(0.0).abs(), a["lift"].as_f64().unwrap_or(0.0).abs())
                .then_with(|| a["theory_id"].as_str().cmp(&b["theory_id"].as_str()))
        });
        let mut reasons = Vec::new();
        if df == 0 {
            reasons.push(too_few_controls(most));
        }
        if lifts.len() < 2 {
            let ids: Vec<&str> = lifts.iter().filter_map(|l| l["theory_id"].as_str()).collect();
            reasons.push(format!("fewer than 2 theories with a lift ({}{})", lifts.len(), if ids.is_empty() { String::new() } else { format!(": {}", ids.join(", ")) }));
        }
        if !reasons.is_empty() {
            not_rankable.push(json!({"benchmark_id": b.benchmark_id, "reasons": reasons}));
            continue;
        }
        let abs: Vec<f64> = lifts.iter().filter_map(|l| l["lift"].as_f64()).map(f64::abs).collect();
        let med = median(&abs).expect("two lifts");
        let sd = (ss / df as f64).sqrt();
        let spread = sd.max(VAR_FLOOR.sqrt());
        let sensitivity = med / spread;
        ranked.push((sensitivity, json!({
            "benchmark_id": b.benchmark_id, "sensitivity": sensitivity, "median_abs_lift": med,
            "control_logit_sd": sd, "control_spread_used": spread, "spread_floored": sd < VAR_FLOOR.sqrt(),
            "theories": lifts.len(), "n_control": n_control, "theory_lifts": lifts,
        })));
    }
    ranked.sort_by(|a, b| cmp_f(b.0, a.0).then_with(|| a.1["benchmark_id"].as_str().cmp(&b.1["benchmark_id"].as_str())));
    let ranked: Vec<Value> = ranked.into_iter().enumerate().map(|(i, (_, mut r))| { r["rank"] = json!(i + 1); r }).collect();
    json!({
        "most_sensitive": ranked.first().map(|r| r["benchmark_id"].clone()),
        "ranked": ranked,
        "not_rankable": not_rankable,
    })
}

/// The whole comparison of `benches` (pure).
pub fn compare(benches: &[BenchFacts], model: Option<&str>) -> Value {
    let hardest = rank_hardest(benches);
    let sensitive = rank_sensitivity(benches);
    json!({
        "model": model,
        "benchmarks_compared": benches.len(),
        "hardest_benchmark": hardest["hardest"],
        "most_sensitive_benchmark": sensitive["most_sensitive"],
        "hardest": hardest,
        "most_sensitive": sensitive,
        "definitions": {
            "hardest": "lowest CONTROL median as a share of saturation (the official scorer's progress scale: 0 at its floor, 1 at its ceiling); over several models a benchmark takes its hardest model. Benchmarks whose scorer has no floor and ceiling are ranked separately (unbounded), on the raw control median within each scorer",
            "most_sensitive": "median |pooled logit lift| across the benchmark's theories (the lift get_research_question reports, on log_gap_score, pooled over models) divided by the control run-to-run spread (SD of the control logits pooled within model, floored at 0.2)",
            "not_rankable": "not active, fewer than 2 control runs on any one model, or (sensitivity) fewer than 2 theories with a lift or no log_gap_score scorer",
        },
    })
}

/// One benchmark's place in a comparison: {hardness, sensitivity}, each its ranked row (with rank) or its not-rankable
/// reasons. The question's answer attaches it to each of its benchmarks.
pub fn benchmark_view(cmp: &Value, benchmark_id: &str) -> Value {
    let find = |v: &Value| v.as_array().and_then(|a| a.iter().find(|r| r["benchmark_id"] == benchmark_id)).cloned();
    let h = &cmp["hardest"];
    let hardness = find(&h["bounded"])
        .map(|mut r| { r["list"] = json!("bounded"); r })
        .or_else(|| find(&h["unbounded"]).map(|mut r| { r["list"] = json!("unbounded"); r }))
        .or_else(|| find(&h["not_rankable"]).map(|mut r| { r["list"] = json!("not_rankable"); r }));
    let s = &cmp["most_sensitive"];
    let sensitivity = find(&s["ranked"])
        .map(|mut r| { r["list"] = json!("ranked"); r })
        .or_else(|| find(&s["not_rankable"]).map(|mut r| { r["list"] = json!("not_rankable"); r }));
    json!({"hardness": hardness, "sensitivity": sensitivity})
}

impl LedgerService {
    /// Which benchmark is hardest and which most sensitive (module doc). `model` narrows to one model's runs.
    pub async fn compare_benchmarks(&self, model: Option<&str>) -> LedgerResult<Value> {
        self.compare_benchmarks_of(None, model).await
    }

    /// The comparison over `only` (every benchmark when None); question_answer compares a question's benchmarks.
    pub(crate) async fn compare_benchmarks_of(&self, only: Option<&[String]>, model: Option<&str>) -> LedgerResult<Value> {
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        let mut facts = Vec::new();
        for b in self.db.list_benchmarks(None, None)? {
            if only.is_some_and(|o| !o.contains(&b.benchmark_id)) {
                continue;
            }
            let direction = self.db.get_scorer(&b.benchmark_id, &b.official_scorer)?.map_or_else(|| "higher".to_string(), |s| s.direction);
            let mut f = BenchFacts {
                benchmark_id: b.benchmark_id.clone(),
                status: b.status.clone(),
                scorer_id: b.official_scorer.clone(),
                direction,
                controls: Vec::new(),
                is_log_gap: false,
                rankings: Vec::new(),
            };
            if b.status == "active" {
                let c = self.benchmark_controls(&b.benchmark_id, model, None, None, false).await?;
                for m in c["models"].as_array().into_iter().flatten() {
                    let n = m["n_ok"].as_u64().unwrap_or(0) as usize;
                    let Some(median) = m["median"].as_f64().filter(|_| n > 0) else { continue };
                    let p = &m["progress"];
                    let progress = match (p["control_median"].as_f64(), p["floor"].as_f64(), p["ceiling"].as_f64()) {
                        (Some(s), Some(lo), Some(hi)) => Some((s, lo, hi)),
                        _ => None,
                    };
                    f.controls.push(ModelControl { model: m["model"].as_str().unwrap_or_default().to_string(), n, median, progress });
                }
                f.is_log_gap = self.db.get_scorer(&b.benchmark_id, LIFT_SCORER)?.is_some();
                if f.is_log_gap {
                    let models = match model {
                        Some(m) => vec![m.to_string()],
                        None => self.models_with_data(std::slice::from_ref(&b.benchmark_id))?,
                    };
                    for m in models {
                        let r = self.rank_benchmark_filtered(&b.benchmark_id, Some(LIFT_SCORER), &m, None, false).await.ok();
                        f.rankings.push((m, r.and_then(|r| serde_json::to_value(&r).ok())));
                    }
                }
            }
            facts.push(f);
        }
        Ok(compare(&facts, model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctl(model: &str, n: usize, median: f64, share: Option<f64>) -> ModelControl {
        ModelControl { model: model.into(), n, median, progress: share.map(|s| (s, 0.0, 1.0)) }
    }

    fn bench(id: &str, controls: Vec<ModelControl>) -> BenchFacts {
        BenchFacts { benchmark_id: id.into(), status: "active".into(), scorer_id: "overall_pass_rate".into(), direction: "higher".into(), controls, is_log_gap: false, rankings: vec![] }
    }

    /// A log_gap_score ranking on one model: control scores and each theory's treatment scores.
    fn ranking(ctrl: &[f64], theories: &[(&str, &[f64])]) -> Option<Value> {
        Some(json!({
            "control_n": ctrl.len(), "control_values": ctrl,
            "rankings": theories.iter().map(|(t, v)| json!({"theory_id": t, "treatment_values": v})).collect::<Vec<_>>(),
        }))
    }

    fn gap(id: &str, rankings: Vec<(&str, Option<Value>)>) -> BenchFacts {
        let mut b = bench(id, vec![]);
        b.scorer_id = LIFT_SCORER.into();
        b.is_log_gap = true;
        b.rankings = rankings.into_iter().map(|(m, r)| (m.to_string(), r)).collect();
        b
    }

    fn ids(rows: &Value) -> Vec<&str> {
        rows.as_array().unwrap().iter().map(|r| r["benchmark_id"].as_str().unwrap()).collect()
    }

    #[test]
    fn hardest_orders_by_share_of_saturation_and_keeps_unbounded_apart() {
        let mut speed = bench("bm-speed", vec![ctl("m", 3, 1.2, None)]);
        speed.scorer_id = "speedup".into();
        let mut bpb = bench("bm-bpb", vec![ctl("m", 3, 2.5, None)]);
        bpb.scorer_id = "bpb_raw".into();
        bpb.direction = "lower".into();
        let mut bpb2 = bench("bm-bpb2", vec![ctl("m", 3, 3.5, None)]);
        bpb2.scorer_id = "bpb_raw".into();
        bpb2.direction = "lower".into();
        let mut gone = bench("bm-gone", vec![ctl("m", 5, 0.1, Some(0.1))]);
        gone.status = "quarantined".into();
        let benches = vec![
            bench("bm-easy", vec![ctl("m1", 4, 0.9, Some(0.9))]),
            // the hardest model decides: m2's 0.2 beats m1's 0.7
            bench("bm-hard", vec![ctl("m1", 4, 0.7, Some(0.7)), ctl("m2", 3, 0.2, Some(0.2))]),
            bench("bm-mid", vec![ctl("m1", 2, 0.5, Some(0.5)), ctl("m2", 1, 0.01, Some(0.01))]),
            speed, bpb, bpb2,
            bench("bm-one", vec![ctl("m1", 1, 0.0, Some(0.0))]),
            gone,
        ];
        let h = rank_hardest(&benches);
        assert_eq!(ids(&h["bounded"]), ["bm-hard", "bm-mid", "bm-easy"], "{h}");
        assert_eq!(h["hardest"], "bm-hard");
        assert_eq!(h["bounded"][0]["model"], "m2");
        assert_eq!(h["bounded"][0]["rank"], 1);
        // a single-run model (m2 on bm-mid) does not count toward the median
        assert_eq!(h["bounded"][1]["model"], "m1", "{h}");
        // unbounded: by scorer, then the hardest end (higher bpb is harder for a lower-is-better scorer)
        assert_eq!(ids(&h["unbounded"]), ["bm-bpb2", "bm-bpb", "bm-speed"], "{h}");
        assert_eq!(h["unbounded"][2]["rank_in_scorer"], 1);
        assert!(h["bounded"].as_array().unwrap().iter().all(|r| r["benchmark_id"] != "bm-speed"));
        let nr = &h["not_rankable"];
        assert_eq!(ids(nr), ["bm-one", "bm-gone"], "{h}");
        assert_eq!(nr[0]["reasons"], json!(["fewer than 2 control runs (most on one model: 1)"]));
        assert_eq!(nr[1]["reasons"], json!(["status is quarantined: only active benchmarks are compared"]));
    }

    #[test]
    fn sensitivity_is_median_abs_lift_over_control_spread() {
        let wide = [0.2, 0.8, 0.3, 0.7];
        let tight = [0.48, 0.5, 0.52, 0.5];
        let benches = vec![
            // same theories, same lifts in score terms, but noisy controls: less sensitive
            gap("bm-noisy", vec![("m", ranking(&wide, &[("TH-A", &[0.8, 0.9]), ("TH-B", &[0.6, 0.7]), ("TH-C", &[0.5, 0.5])]))]),
            gap("bm-tight", vec![("m", ranking(&tight, &[("TH-A", &[0.8, 0.9]), ("TH-B", &[0.6, 0.7]), ("TH-C", &[0.5, 0.5])]))]),
            gap("bm-lonely", vec![("m", ranking(&tight, &[("TH-A", &[0.9, 0.9])]))]),
            gap("bm-thin", vec![("m", ranking(&[0.5], &[("TH-A", &[0.9]), ("TH-B", &[0.1])])), ("m2", ranking(&[0.4], &[]))]),
            bench("bm-pass", vec![ctl("m", 4, 0.5, Some(0.5))]),
        ];
        let s = rank_sensitivity(&benches);
        assert_eq!(ids(&s["ranked"]), ["bm-tight", "bm-noisy"], "{s}");
        assert_eq!(s["most_sensitive"], "bm-tight");
        let noisy = &s["ranked"][1];
        assert_eq!(noisy["theories"], 3);
        let lifts: Vec<f64> = noisy["theory_lifts"].as_array().unwrap().iter().map(|l| l["lift"].as_f64().unwrap().abs()).collect();
        let med = noisy["median_abs_lift"].as_f64().unwrap();
        assert!((med - lifts[1]).abs() < 1e-12, "median of three is the middle one: {noisy}");
        let ratio = med / noisy["control_spread_used"].as_f64().unwrap();
        assert!((noisy["sensitivity"].as_f64().unwrap() - ratio).abs() < 1e-12);
        // tight controls have a logit SD under 0.2: the spread is floored, and says so
        assert_eq!(s["ranked"][0]["spread_floored"], true, "{s}");
        assert_eq!(noisy["spread_floored"], false, "{s}");
        let nr = &s["not_rankable"];
        assert_eq!(ids(nr), ["bm-lonely", "bm-thin", "bm-pass"], "{s}");
        assert_eq!(nr[0]["reasons"], json!(["fewer than 2 theories with a lift (1: TH-A)"]));
        assert_eq!(nr[1]["reasons"], json!(["fewer than 2 control runs (most on one model: 1)"]), "two models with one control each is still too few");
        assert_eq!(nr[2]["reasons"][0], "not scored with log_gap_score (official scorer overall_pass_rate): the logit lift is computed on log_gap_score only");
    }

    #[test]
    fn a_benchmark_can_fail_both_tests_and_says_so() {
        let s = rank_sensitivity(&[gap("bm-empty", vec![("m", ranking(&[0.4], &[]))])]);
        assert_eq!(s["not_rankable"][0]["reasons"], json!(["fewer than 2 control runs (most on one model: 1)", "fewer than 2 theories with a lift (0)"]));
        assert!(s["most_sensitive"].is_null());
    }
}
