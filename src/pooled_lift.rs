//! The pooled logit lift of a research question: one service function behind both the Questions view
//! of the viewer and the MCP tool `question_answer`, so the two can never disagree on the numbers or on which theory
//! leads.
//!
//! This is a port of the viewer's own pooling (`metaPoolLogitLift` and the study and ordering code of
//! `renderQuestionsView` in ui/app.js as of ab13513354ac), kept arithmetically identical: the same clamps, floors,
//! summation order and constants, so the figures match what the view showed when it computed them in the browser.
//!
//! - **Study**: one (benchmark, model) cell of one theory, on an active benchmark scored with log_gap_score, with at
//!   least one treatment and one control value. Its lift is the difference of the mean logits (each score clamped to
//!   [0.005, 0.995]); its variance is varT/nT + varC/nC with each sample variance floored at 0.04, and a single
//!   treatment run borrowing the control variance.
//! - **Pooling**: DerSimonian-Laird random effects over the studies (w_j = 1 / (v_j + tau²)), CI90 = delta ± 1.6449·se,
//!   I² from Cochran's Q. Verdict SIGNIFICANT_GAIN / SIGNIFICANT_HARM / NOISE from the CI, or NEEDS_RUNS when any active
//!   benchmark linked to the question lacks a powered study (n >= 2 treatment runs).
//! - **Lead ordering**: full-coverage powered theories first by pooled lift, then partial-coverage powered theories
//!   (-250 + delta), then unpowered theories (-500 + delta), then theories with no study (-999); ties break by the
//!   midpoint of the treatment score range, then the question's theory order. The lead is the first theory with a
//!   pooled lift.
//!
//! Benchmarks are taken hardest first (lowest control median over the models), then by id; the models of a benchmark
//! are every model with runs on it, sorted. That order only decides the summation order and the order of the studies.
use std::cmp::Ordering;

use serde_json::{Value, json};

use crate::models::{LedgerError, LedgerResult};
use crate::service::LedgerService;

/// The scorer whose 0..1 progress score the lift is computed on (the viewer pools no other).
pub const LIFT_SCORER: &str = "log_gap_score";
/// The z of a two-sided 90% interval, as the viewer writes it.
const Z90: f64 = 1.6449;
/// The floor of a study arm's logit variance.
pub(crate) const VAR_FLOOR: f64 = 0.04;

/// One benchmark of a question, with its ranking (as `score_runs` returns it) for each model.
#[derive(Debug, Clone)]
pub struct BenchInput {
    pub benchmark_id: String,
    /// Scored with log_gap_score (the benchmark has it registered).
    pub is_log_gap: bool,
    /// status == active (quarantined and saturated benchmarks pool nothing).
    pub active: bool,
    /// (model, ranking) in the order the studies are taken; None where the ranking could not be computed.
    pub rankings: Vec<(String, Option<Value>)>,
}

/// One study (benchmark x model) of one theory.
#[derive(Debug, Clone)]
pub struct Study {
    pub benchmark_id: String,
    pub model: String,
    pub delta: f64,
    pub variance: f64,
    pub n: usize,
}

/// The DerSimonian-Laird pooled result.
#[derive(Debug, Clone)]
pub struct Pooled {
    pub k: usize,
    pub delta: f64,
    pub se: f64,
    pub ci90: [f64; 2],
    pub tau2: f64,
    pub i2_pct: f64,
    pub verdict: &'static str,
    pub weights_pct: Vec<f64>,
}

pub fn logit_clamped(s: f64) -> f64 {
    let p = s.clamp(0.005, 0.995);
    (p / (1.0 - p)).ln()
}

fn sum(xs: impl Iterator<Item = f64>) -> f64 {
    xs.fold(0.0, |a, b| a + b)
}

/// The sample variance (n - 1); 0 under two values.
pub fn sample_var(xs: &[f64]) -> f64 {
    if xs.len() < 2 {
        return 0.0;
    }
    let m = sum(xs.iter().copied()) / xs.len() as f64;
    sum(xs.iter().map(|b| (b - m).powi(2))) / (xs.len() - 1) as f64
}

/// The logit lift and its variance of treatment `t` over control `c` (both non-empty, 0..1 scores).
pub fn study_lift(c: &[f64], t: &[f64]) -> (f64, f64) {
    let c_logits: Vec<f64> = c.iter().map(|v| logit_clamped(*v)).collect();
    let t_logits: Vec<f64> = t.iter().map(|v| logit_clamped(*v)).collect();
    let c_mean = sum(c_logits.iter().copied()) / c_logits.len() as f64;
    let t_mean = sum(t_logits.iter().copied()) / t_logits.len() as f64;
    let var_c = sample_var(&c_logits).max(VAR_FLOOR);
    let var_t = if t_logits.len() >= 2 { sample_var(&t_logits).max(VAR_FLOOR) } else { var_c };
    (t_mean - c_mean, var_t / t_logits.len() as f64 + var_c / c_logits.len() as f64)
}

/// DerSimonian-Laird random-effects pooling of `studies` (None when there are none).
pub fn meta_pool(studies: &[Study]) -> Option<Pooled> {
    if studies.is_empty() {
        return None;
    }
    let k = studies.len();
    let w_fe: Vec<f64> = studies.iter().map(|s| 1.0 / s.variance).collect();
    let sum_w = sum(w_fe.iter().copied());
    let sum_w2 = sum(w_fe.iter().map(|w| w * w));
    let delta_fe = sum(studies.iter().zip(&w_fe).map(|(s, w)| w * s.delta)) / sum_w;
    let (mut tau2, mut i2_pct) = (0.0, 0.0);
    if k >= 2 {
        let q = sum(studies.iter().zip(&w_fe).map(|(s, w)| w * (s.delta - delta_fe).powi(2)));
        let df = (k - 1) as f64;
        let c_denom = sum_w - sum_w2 / sum_w;
        tau2 = if c_denom > 1e-12 { ((q - df) / c_denom).max(0.0) } else { 0.0 };
        i2_pct = if q > 1e-9 { (((q - df) / q) * 100.0).max(0.0) } else { 0.0 };
    }
    let w_re: Vec<f64> = studies.iter().map(|s| 1.0 / (s.variance + tau2)).collect();
    let sum_w_re = sum(w_re.iter().copied());
    let delta = sum(studies.iter().zip(&w_re).map(|(s, w)| w * s.delta)) / sum_w_re;
    let se = (1.0 / sum_w_re).sqrt();
    let (lo, hi) = (delta - Z90 * se, delta + Z90 * se);
    let verdict = if lo > 0.0 { "SIGNIFICANT_GAIN" } else if hi < 0.0 { "SIGNIFICANT_HARM" } else { "NOISE" };
    let weights_pct = w_re.iter().map(|w| (w / sum_w_re) * 100.0).collect();
    Some(Pooled { k, delta, se, ci90: [lo, hi], tau2, i2_pct, verdict, weights_pct })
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

fn nums(v: &Value) -> Vec<f64> {
    v.as_array().into_iter().flatten().filter_map(Value::as_f64).collect()
}

/// A benchmark's difficulty: the lowest control median over its models (infinite with no controls).
fn hardest_control(b: &BenchInput) -> f64 {
    let mut hardest = f64::INFINITY;
    for (_, r) in &b.rankings {
        let Some(r) = r else { continue };
        if r["control_n"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let c_med = r["control_median"].as_f64().or_else(|| median(&nums(&r["control_values"])));
        if let Some(m) = c_med.filter(|m| m.is_finite())
            && m < hardest
        {
            hardest = m;
        }
    }
    hardest
}

/// The pooled lift of every theory of one question, in lead order. Pure: `benches` carries the rankings.
pub fn pool_question(benches: &[BenchInput], theory_ids: &[String]) -> Value {
    let mut order: Vec<(f64, &BenchInput)> = benches.iter().map(|b| (hardest_control(b), b)).collect();
    order.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal).then_with(|| a.1.benchmark_id.cmp(&b.1.benchmark_id)));

    let active_benchmarks_total: usize = benches
        .iter()
        .filter(|b| b.active && b.is_log_gap)
        .map(|b| b.benchmark_id.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();

    struct Row {
        tid: String,
        studies: Vec<Study>,
        pooled: Option<Pooled>,
        powered: bool,
        active_benchmarks_covered: usize,
        full_coverage: bool,
        sort_score: f64,
        agg: Option<(f64, f64)>,
        mid: f64,
    }
    let mut rows: Vec<Row> = theory_ids
        .iter()
        .map(|tid| {
            let mut studies = Vec::new();
            let (mut mins, mut maxs) = (Vec::new(), Vec::new());
            for (_, b) in &order {
                for (model, r) in &b.rankings {
                    let Some(r) = r else { continue };
                    let Some(row) = r["rankings"].as_array().and_then(|a| a.iter().find(|x| x["theory_id"] == tid.as_str())) else {
                        continue;
                    };
                    let vals = nums(&row["treatment_values"]);
                    let ctrl = nums(&r["control_values"]);
                    if b.is_log_gap && !vals.is_empty() && !ctrl.is_empty() && b.active {
                        mins.push(vals.iter().copied().fold(f64::INFINITY, f64::min));
                        maxs.push(vals.iter().copied().fold(f64::NEG_INFINITY, f64::max));
                        let (delta, variance) = study_lift(&ctrl, &vals);
                        studies.push(Study { benchmark_id: b.benchmark_id.clone(), model: model.clone(), delta, variance, n: vals.len() });
                    }
                }
            }
            let mut pooled = meta_pool(&studies);
            let powered = studies.iter().any(|s| s.n >= 2);
            let active_benchmarks_covered: usize = studies
                .iter()
                .filter(|s| s.n >= 2)
                .map(|s| s.benchmark_id.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len();
            let full_coverage = active_benchmarks_total > 0 && active_benchmarks_covered >= active_benchmarks_total;
            if let Some(p) = pooled.as_mut()
                && (!powered || !full_coverage)
            {
                p.verdict = "NEEDS_RUNS";
            }
            let sort_score = match &pooled {
                Some(p) if full_coverage && powered => p.delta,
                Some(p) if powered => -250.0 + p.delta,
                Some(p) => -500.0 + p.delta,
                None => -999.0,
            };
            let agg = (!mins.is_empty()).then(|| {
                (mins.iter().copied().fold(f64::INFINITY, f64::min), maxs.iter().copied().fold(f64::NEG_INFINITY, f64::max))
            });
            let mid = agg.map_or(-1.0, |(lo, hi)| 0.5 * (lo + hi));
            Row { tid: tid.clone(), studies, pooled, powered, active_benchmarks_covered, full_coverage, sort_score, agg, mid }
        })
        .collect();
    // Stable, like Array.prototype.sort: ties keep the question's theory order.
    rows.sort_by(|a, b| {
        b.sort_score.partial_cmp(&a.sort_score).unwrap_or(Ordering::Equal).then_with(|| b.mid.partial_cmp(&a.mid).unwrap_or(Ordering::Equal))
    });

    let lead = rows.iter().find(|r| r.pooled.is_some()).map(|r| r.tid.clone());
    let theories: Vec<Value> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let studies: Vec<Value> = r
                .studies
                .iter()
                .enumerate()
                .map(|(j, s)| {
                    json!({
                        "benchmark_id": s.benchmark_id, "model": s.model, "delta": s.delta, "variance": s.variance, "n": s.n,
                        "weight_pct": r.pooled.as_ref().map(|p| p.weights_pct[j]),
                    })
                })
                .collect();
            json!({
                "theory_id": r.tid,
                "rank": i + 1,
                "pooled": r.pooled.as_ref().map(|p| json!({
                    "k": p.k, "delta": p.delta, "se": p.se, "ci90": p.ci90, "tau2": p.tau2, "i2_pct": p.i2_pct, "verdict": p.verdict,
                })),
                "has_powered_study": r.powered,
                "coverage": {
                    "covered": r.active_benchmarks_covered,
                    "total": active_benchmarks_total,
                    "full": r.full_coverage,
                },
                "sort_score": r.sort_score,
                "treatment_min": r.agg.map(|a| a.0),
                "treatment_max": r.agg.map(|a| a.1),
                "treatment_mid": r.mid,
                "studies": studies,
            })
        })
        .collect();
    let bench_ids: Vec<String> = order.iter().map(|(_, b)| b.benchmark_id.clone()).collect();
    let mut by_tm: std::collections::BTreeMap<(String, String), std::collections::BTreeMap<String, f64>> =
        std::collections::BTreeMap::new();
    for r in &rows {
        for s in &r.studies {
            if s.n >= 2 && s.delta.is_finite() {
                by_tm
                    .entry((r.tid.clone(), s.model.clone()))
                    .or_default()
                    .insert(s.benchmark_id.clone(), s.delta);
            }
        }
    }
    let benchmark_correlations = compute_benchmark_correlations(&bench_ids, &by_tm);

    json!({
        "benchmark_order": order.iter().map(|(d, b)| json!({"benchmark_id": b.benchmark_id, "control_median_hardest": d.is_finite().then_some(*d)})).collect::<Vec<_>>(),
        "lead": lead,
        "theories": theories,
        "benchmark_correlations": benchmark_correlations,
    })
}

fn pearson_corr(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let n = xs.len();
    if n < 3 || ys.len() != n {
        return None;
    }
    let mx = xs.iter().sum::<f64>() / n as f64;
    let my = ys.iter().sum::<f64>() / n as f64;
    let vx: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum();
    let vy: f64 = ys.iter().map(|y| (y - my).powi(2)).sum();
    if vx <= 1e-12 || vy <= 1e-12 {
        return None;
    }
    let cov: f64 = xs.iter().zip(ys).map(|(x, y)| (x - mx) * (y - my)).sum();
    let r = (cov / (vx * vy).sqrt()).clamp(-1.0, 1.0);
    r.is_finite().then_some(r)
}

fn average_ranks(vs: &[f64]) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..vs.len()).collect();
    idx.sort_by(|&a, &b| vs[a].partial_cmp(&vs[b]).unwrap_or(Ordering::Equal));
    let mut out = vec![0.0; vs.len()];
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && (vs[idx[j + 1]] - vs[idx[i]]).abs() <= 1e-12 {
            j += 1;
        }
        let avg = (i + j) as f64 / 2.0 + 1.0;
        for &k in &idx[i..=j] {
            out[k] = avg;
        }
        i = j + 1;
    }
    out
}

fn spearman_corr(xs: &[f64], ys: &[f64]) -> Option<f64> {
    if xs.len() < 3 || ys.len() != xs.len() {
        return None;
    }
    pearson_corr(&average_ranks(xs), &average_ranks(ys))
}

fn compute_benchmark_correlations(
    bench_ids: &[String],
    by_tm: &std::collections::BTreeMap<(String, String), std::collections::BTreeMap<String, f64>>,
) -> Value {
    const MIN_SHARED: usize = 3;
    struct PairRow {
        a: String,
        b: String,
        shared_n: usize,
        spearman: Option<f64>,
        pearson: Option<f64>,
        relation: &'static str,
    }
    let mut pairs: Vec<PairRow> = Vec::new();
    for i in 0..bench_ids.len() {
        for j in (i + 1)..bench_ids.len() {
            let (b1, b2) = (&bench_ids[i], &bench_ids[j]);
            let (mut xs, mut ys) = (Vec::new(), Vec::new());
            for bmap in by_tm.values() {
                if let (Some(&v1), Some(&v2)) = (bmap.get(b1), bmap.get(b2)) {
                    xs.push(v1);
                    ys.push(v2);
                }
            }
            if xs.len() < MIN_SHARED {
                continue;
            }
            let sp = spearman_corr(&xs, &ys);
            let pr = pearson_corr(&xs, &ys);
            let relation = match sp {
                Some(s) if s >= 0.4 => "aligned",
                Some(s) if s <= -0.4 => "inverted",
                Some(_) => "weak",
                None => "flat",
            };
            pairs.push(PairRow {
                a: b1.clone(),
                b: b2.clone(),
                shared_n: xs.len(),
                spearman: sp,
                pearson: pr,
                relation,
            });
        }
    }
    pairs.sort_by(|x, y| {
        y.shared_n
            .cmp(&x.shared_n)
            .then_with(|| {
                y.spearman
                    .map(f64::abs)
                    .unwrap_or(-1.0)
                    .partial_cmp(&x.spearman.map(f64::abs).unwrap_or(-1.0))
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| x.a.cmp(&y.a))
            .then_with(|| x.b.cmp(&y.b))
    });

    let mut per_bench: Vec<Value> = Vec::new();
    for bid in bench_ids {
        let mut sps: Vec<f64> = Vec::new();
        let (mut aligned, mut weak, mut inverted) = (0usize, 0usize, 0usize);
        for p in &pairs {
            if &p.a != bid && &p.b != bid {
                continue;
            }
            if let Some(s) = p.spearman {
                sps.push(s);
            }
            match p.relation {
                "aligned" => aligned += 1,
                "inverted" => inverted += 1,
                _ => weak += 1,
            }
        }
        let pair_count = aligned + weak + inverted;
        if pair_count == 0 {
            continue;
        }
        let mean_sp = (!sps.is_empty()).then(|| ((sps.iter().sum::<f64>() / sps.len() as f64) * 100.0).round() / 100.0);
        let status = match mean_sp {
            Some(m) if m <= -0.25 || (inverted > aligned && inverted >= 2) => "inverted",
            Some(m) if m >= 0.4 => "aligned",
            _ => "mixed",
        };
        per_bench.push(json!({
            "benchmark_id": bid,
            "pair_count": pair_count,
            "mean_spearman": mean_sp,
            "aligned_count": aligned,
            "weak_count": weak,
            "inverted_count": inverted,
            "status": status,
        }));
    }

    let pairs_json: Vec<Value> = pairs
        .into_iter()
        .map(|p| {
            json!({
                "benchmark_a": p.a,
                "benchmark_b": p.b,
                "shared_n": p.shared_n,
                "spearman": p.spearman.map(|v| (v * 100.0).round() / 100.0),
                "pearson": p.pearson.map(|v| (v * 100.0).round() / 100.0),
                "relation": p.relation,
            })
        })
        .collect();

    json!({
        "min_shared_n": MIN_SHARED,
        "pairs": pairs_json,
        "per_benchmark": per_bench,
    })
}

impl LedgerService {
    /// Normalize a benchmark ranking's raw scores onto `[0, 1]` progress using the scorer's fixed or per-run
    /// (`data_dependent`) bounds, so bounded non-`log_gap_score` benchmarks (such as `theories_extracted`) can be
    /// pooled with the same logit-of-progress formula when a question has no `log_gap_score` benchmarks.
    fn normalize_ranking_progress(&self, scorer: &crate::models::ScorerRecord, ranking: &crate::models::BenchmarkRanking) -> Option<Value> {
        let mut val = serde_json::to_value(ranking).ok()?;
        if scorer.floor_kind == "fixed" {
            let bounds = (scorer.floor?, scorer.ceiling?);
            let norm_vec = |xs: &[f64]| -> Vec<f64> {
                xs.iter().copied().map(|v| crate::scorers::progress_of(v, bounds)).collect()
            };
            let ctrl = norm_vec(&ranking.control_values);
            val["control_values"] = json!(ctrl);
            val["control_median"] = json!(median(&ctrl));
            if let Some(arr) = val["rankings"].as_array_mut() {
                for (row_val, row) in arr.iter_mut().zip(&ranking.rankings) {
                    let tv = norm_vec(&row.treatment_values);
                    row_val["treatment_values"] = json!(tv);
                    row_val["treatment_median"] = json!(median(&tv));
                }
            }
            return Some(val);
        }
        if scorer.floor_kind == "data_dependent" {
            let path = self.scorers.resolve_plugin_path(scorer).ok()?;
            let sha = crate::scorers::ScorerEngine::hash_file(&path).ok()?;
            let run_ids: Vec<String> = ranking.points.iter().map(|p| p.run_id.clone()).collect();
            let cached = self.db.get_cached_scores(&scorer.scorer_id, &sha, &run_ids).ok()?;
            let mut ctrl = Vec::new();
            let mut by_theory: std::collections::HashMap<String, Vec<f64>> = std::collections::HashMap::new();
            for pt in &ranking.points {
                if pt.status != "ok" {
                    continue;
                }
                let Some(cs) = cached.get(&pt.run_id) else { continue };
                let Some(bounds) = crate::scorers::score_bounds(scorer, cs) else { continue };
                let p = crate::scorers::progress_of(cs.value, bounds);
                if !p.is_finite() {
                    continue;
                }
                if pt.arm == "CONTROL" {
                    ctrl.push(p);
                } else if let Some(tid) = &pt.theory_id {
                    by_theory.entry(tid.clone()).or_default().push(p);
                }
            }
            val["control_n"] = json!(ctrl.len());
            val["control_values"] = json!(ctrl);
            val["control_median"] = json!(median(&ctrl));
            if let Some(arr) = val["rankings"].as_array_mut() {
                for row_val in arr.iter_mut() {
                    let tid = row_val["theory_id"].as_str().unwrap_or_default();
                    let tv = by_theory.remove(tid).unwrap_or_default();
                    row_val["treatment_values"] = json!(tv);
                    row_val["treatment_median"] = json!(median(&tv));
                }
            }
            return Some(val);
        }
        None
    }

    /// The pooled logit lift of every theory of one question, in lead order (module doc). `certified_only` narrows the runs and
    /// controls to the certified ones, as the viewer's certified-only toggle does.
    pub async fn question_pooled_lift(&self, question_id: &str, certified_only: bool) -> LedgerResult<Value> {
        let qid = crate::db::normalize_id_case(question_id.trim(), "Q");
        if !self.db.list_questions(None)?.iter().any(|q| q.question_id == qid) {
            return Err(LedgerError::NotFound(format!("unknown question: {qid}")));
        }
        let theory_ids = self.db.theories_of_question(&qid)?;
        let q_benchmarks = self.db.list_question_benchmarks(&qid)?;
        let baseline_model = self.db.question_config(&qid)?.0.map(|b| b.model);
        let mut benches = Vec::new();
        for bid in &q_benchmarks {
            let Some(b) = self.db.get_benchmark(bid)? else { continue };
            let is_log_gap = self.db.get_scorer(bid, LIFT_SCORER)?.is_some();
            let active = b.status == "active";
            // Prefer active log-gap benchmarks (keeps mixed questions consistent and unchanged).
            if !(is_log_gap && active) {
                continue;
            }
            let mut rankings = Vec::new();
            for model in self.models_with_data(std::slice::from_ref(bid))? {
                let r = self.rank_benchmark_filtered(bid, Some(LIFT_SCORER), &model, None, certified_only).await.ok();
                rankings.push((model, r.and_then(|r| serde_json::to_value(&r).ok())));
            }
            // When the question declares a baseline_model, every theory run on any model compares against
            // that question's baseline_model CONTROL (enabling cross-model theories like Opus vs Sonnet).
            if let Some(ref bm) = baseline_model
                && let Some((_, Some(base_r))) = rankings.iter().find(|(m, _)| m == bm)
                && base_r["control_n"].as_u64().unwrap_or(0) > 0
            {
                let base_vals = base_r["control_values"].clone();
                let base_med = base_r["control_median"].clone();
                let base_n = base_r["control_n"].clone();
                for (m, r_opt) in &mut rankings {
                    if m != bm
                        && let Some(r) = r_opt.as_mut()
                    {
                        r["control_values"] = base_vals.clone();
                        r["control_median"] = base_med.clone();
                        r["control_n"] = base_n.clone();
                    }
                }
            }
            benches.push(BenchInput { benchmark_id: bid.clone(), is_log_gap, active, rankings });
        }

        let mut used_fallback_scorers: Vec<String> = Vec::new();
        if benches.is_empty() {
            // No active log_gap_score benchmarks on this question: fall back to active benchmarks whose official
            // scorer defines a bounded or data_dependent progress scale (e.g. theories_extracted).
            for bid in &q_benchmarks {
                let Some(b) = self.db.get_benchmark(bid)? else { continue };
                if b.status != "active" {
                    continue;
                }
                let Some(scorer) = self.db.get_scorer(bid, &b.official_scorer)? else { continue };
                if !matches!(scorer.floor_kind.as_str(), "fixed" | "data_dependent") {
                    continue;
                }
                let mut rankings = Vec::new();
                for model in self.models_with_data(std::slice::from_ref(bid))? {
                    let r = self
                        .rank_benchmark_filtered(bid, Some(&scorer.scorer_id), &model, None, certified_only)
                        .await
                        .ok();
                    let norm = r.and_then(|r| self.normalize_ranking_progress(&scorer, &r));
                    rankings.push((model, norm));
                }
                if let Some(ref bm) = baseline_model
                    && let Some((_, Some(base_r))) = rankings.iter().find(|(m, _)| m == bm)
                    && base_r["control_n"].as_u64().unwrap_or(0) > 0
                {
                    let base_vals = base_r["control_values"].clone();
                    let base_med = base_r["control_median"].clone();
                    let base_n = base_r["control_n"].clone();
                    for (m, r_opt) in &mut rankings {
                        if m != bm
                            && let Some(r) = r_opt.as_mut()
                        {
                            r["control_values"] = base_vals.clone();
                            r["control_median"] = base_med.clone();
                            r["control_n"] = base_n.clone();
                        }
                    }
                }
                if !used_fallback_scorers.contains(&scorer.scorer_id) {
                    used_fallback_scorers.push(scorer.scorer_id.clone());
                }
                benches.push(BenchInput { benchmark_id: bid.clone(), is_log_gap: true, active: true, rankings });
            }
        }

        let mut out = pool_question(&benches, &theory_ids);
        out["question_id"] = json!(qid);
        out["certified_only"] = json!(certified_only);
        out["baseline_model"] = json!(baseline_model);
        if used_fallback_scorers.is_empty() {
            out["scorer_id"] = json!(LIFT_SCORER);
            out["method"] = json!("DerSimonian-Laird random-effects pooled logit lift vs same-model CONTROL over (benchmark x model) studies on active log_gap_score benchmarks; CI90 = delta +/- 1.6449 se; I2 from Cochran's Q; NEEDS_RUNS when any active benchmark lacks a powered study (n >= 2 treatment runs).");
        } else {
            let sid = if used_fallback_scorers.len() == 1 {
                used_fallback_scorers[0].as_str()
            } else {
                "official_progress"
            };
            out["scorer_id"] = json!(sid);
            out["method"] = json!("DerSimonian-Laird random-effects pooled logit lift vs same-model CONTROL over (benchmark x model) studies on active benchmarks normalized to [0, 1] progress via each official scorer's floor/ceiling bounds; CI90 = delta +/- 1.6449 se; I2 from Cochran's Q; NEEDS_RUNS when any active benchmark lacks a powered study (n >= 2 treatment runs).");
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_correlations_flag_aligned_and_inverted_pairs() {
        let bench_ids = vec!["bm-a".to_string(), "bm-b".to_string(), "bm-inv".to_string()];
        let mut by_tm = std::collections::BTreeMap::new();
        for (tid, a, b, inv) in [
            ("TH-1", -0.5, -0.4, 0.6),
            ("TH-2", 0.0, 0.1, 0.1),
            ("TH-3", 0.5, 0.6, -0.4),
            ("TH-4", 1.2, 1.1, -1.0),
        ] {
            let mut m = std::collections::BTreeMap::new();
            m.insert("bm-a".to_string(), a);
            m.insert("bm-b".to_string(), b);
            m.insert("bm-inv".to_string(), inv);
            by_tm.insert((tid.to_string(), "m1".to_string()), m);
        }
        let c = compute_benchmark_correlations(&bench_ids, &by_tm);
        let pairs = c["pairs"].as_array().unwrap();
        assert_eq!(pairs.len(), 3);
        let ab = pairs.iter().find(|p| p["benchmark_a"] == "bm-a" && p["benchmark_b"] == "bm-b").unwrap();
        assert_eq!(ab["relation"], "aligned");
        assert_eq!(ab["spearman"], 1.0);
        let a_inv = pairs.iter().find(|p| p["benchmark_a"] == "bm-a" && p["benchmark_b"] == "bm-inv").unwrap();
        assert_eq!(a_inv["relation"], "inverted");
        assert_eq!(a_inv["spearman"], -1.0);
        let per = c["per_benchmark"].as_array().unwrap();
        let inv_row = per.iter().find(|x| x["benchmark_id"] == "bm-inv").unwrap();
        assert_eq!(inv_row["status"], "inverted");
    }

    fn bench_with(id: &str, ctrl: &[f64], treatments: &[(&str, &[f64])]) -> BenchInput {
        let rankings: Vec<Value> = treatments
            .iter()
            .map(|(tid, vals)| json!({"theory_id": tid, "treatment_values": vals}))
            .collect();
        BenchInput {
            benchmark_id: id.to_string(),
            is_log_gap: true,
            active: true,
            rankings: vec![(
                "m1".to_string(),
                Some(json!({
                    "control_n": ctrl.len(),
                    "control_values": ctrl,
                    "rankings": rankings,
                })),
            )],
        }
    }

    #[test]
    fn pool_question_enforces_full_active_benchmark_coverage() {
        // 2 active benchmarks:
        // - TH-A has n>=2 solid gain on BOTH benchmarks (full_coverage = true, SIGNIFICANT_GAIN)
        // - TH-B has n>=2 MUCH larger gain on ONLY 1 benchmark (full_coverage = false, NEEDS_RUNS, ranks BELOW TH-A)
        // - TH-C has 0 runs (full_coverage = false, pooled = null, ranks last)
        let b1 = bench_with(
            "bm-1",
            &[0.2, 0.22, 0.25],
            &[("TH-A", &[0.55, 0.60, 0.58]), ("TH-B", &[0.92, 0.95, 0.94])],
        );
        let b2 = bench_with(
            "bm-2",
            &[0.3, 0.32, 0.35],
            &[("TH-A", &[0.65, 0.70, 0.68])],
        );
        let out = pool_question(
            &[b1, b2],
            &["TH-B".to_string(), "TH-C".to_string(), "TH-A".to_string()],
        );
        assert_eq!(out["lead"], "TH-A", "full-coverage theory leads over larger partial-coverage gain: {out}");
        let theories = out["theories"].as_array().unwrap();
        let order: Vec<&str> = theories.iter().map(|t| t["theory_id"].as_str().unwrap()).collect();
        assert_eq!(order, vec!["TH-A", "TH-B", "TH-C"], "{out}");

        let a = &theories[0];
        assert_eq!(a["coverage"], json!({"covered": 2, "total": 2, "full": true}));
        assert_eq!(a["pooled"]["verdict"], "SIGNIFICANT_GAIN");
        assert!(a["sort_score"].as_f64().unwrap() > 0.0);

        let b = &theories[1];
        assert_eq!(b["coverage"], json!({"covered": 1, "total": 2, "full": false}));
        assert_eq!(b["pooled"]["verdict"], "NEEDS_RUNS");
        assert!(b["pooled"]["delta"].as_f64().unwrap() > a["pooled"]["delta"].as_f64().unwrap(), "TH-B has larger single-benchmark delta");
        assert!(b["sort_score"].as_f64().unwrap() < -200.0 && b["sort_score"].as_f64().unwrap() > -300.0, "partial-coverage band: {b}");

        let c = &theories[2];
        assert_eq!(c["coverage"], json!({"covered": 0, "total": 2, "full": false}));
        assert!(c["pooled"].is_null());
        assert_eq!(c["sort_score"], -999.0);
    }

    #[test]
    fn pool_question_single_active_benchmark_full_coverage() {
        let b1 = bench_with("bm-only", &[0.2, 0.25, 0.22], &[("TH-1", &[0.7, 0.75, 0.72])]);
        let out = pool_question(&[b1], &["TH-1".to_string()]);
        assert_eq!(out["lead"], "TH-1");
        let t = &out["theories"][0];
        assert_eq!(t["coverage"], json!({"covered": 1, "total": 1, "full": true}));
        assert_eq!(t["pooled"]["verdict"], "SIGNIFICANT_GAIN");
        assert!(t["sort_score"].as_f64().unwrap() > 0.0);
    }
}
