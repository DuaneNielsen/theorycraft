//! Advice (not authority) on a theory's status under the research status rule
//! (research README measurement standard item 5): per-cell verdicts and the status the rule implies.
//! Owners still set status through a ledger theory log; nothing here writes.

use serde_json::{json, Value};

use std::collections::BTreeMap;
use crate::models::{Ci90Result, RunRecord};
use crate::stats::{r4, sample_var};

/// Model family = vendor, the first dash-token of the model string ("gemini-4-neon-medium" -> "gemini").
pub fn model_family(model: &str) -> String {
    model.split('-').next().unwrap_or(model).to_ascii_lowercase()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Interleaving {
    Matched,
    Missing,
    LegacyReused,
}

impl Interleaving {
    fn add_to(self, cell: &mut Value) {
        cell["interleaved"] = match self {
            Self::Matched => json!(true),
            Self::Missing => json!(false),
            Self::LegacyReused => json!("legacy-reused"),
        };
    }
}

/// One (benchmark, model family) cell, already scored against its own control.
pub struct CellIn {
    pub benchmark_id: String,
    pub family: String,
    pub benchmark_rev: String,
    pub instrument: String,
    pub task_subset: String,
    pub models: Vec<String>,
    pub question_tags: BTreeMap<String, usize>,
    pub run_ids: Vec<String>,
    /// Resolved delta_min for this cell, in scorer units.
    pub delta_min: Option<f64>,
    /// "absolute", or "relative" (delta_min_spec is then a fraction of this cell's CONTROL median).
    pub delta_min_mode: String,
    pub delta_min_spec: Option<f64>,
    pub attainable_ceiling: Option<f64>,
    pub headroom: Option<f64>,
    pub ctrl_vals: Vec<f64>,
    pub arm_vals: Vec<f64>,
    /// Smallest positive gap between distinct scores seen on this benchmark (one test's worth of score
    /// for pass-rate scorers). Floors the pooled SD so a zero-spread cell cannot dominate the pool.
    pub granularity: Option<f64>,
    pub ci: Ci90Result,
    /// The inference engine that produced `ci` (welch_t unless the benchmark chose another), its full answer when it
    /// is not welch_t, and Cliff's delta of treatment against control (positive is better).
    pub engine: String,
    pub inference: Option<crate::inference::Inference>,
    pub cliffs_delta: Option<f64>,
    /// The theory against the compute-matched TH-116 (BoN-2) runs of the same cell, if any exist.
    pub bon2: Option<Ci90Result>,
    /// Invalid runs left out of this cell (treatment = the theory's, control = CONTROL in the same
    /// benchmark/model family). None when the cell has no invalid runs, so such a cell is unchanged.
    pub excluded: Option<Excluded>,
    pub timed_out: TimeoutCounts,
    /// The theory has invalid treatment runs here and no ok ones: a stat-free VOIDED cell.
    pub voided: bool,
    pub interleaving: Option<Interleaving>,
    pub ungated: bool,
    /// Present on an ungated cell: what gating dropped and the gates that would cover it.
    pub ungated_detail: Option<UngatedDetail>,
    pub legacy: bool,
    pub mechanism: bool,
    /// The scorer's (floor, ceiling) for this cell: progress runs 0 at the floor to 1 at the ceiling.
    pub bounds: Option<(f64, f64)>,
}

impl CellIn {
    fn saturated(&self) -> bool {
        let threshold = self.delta_min.unwrap_or(0.0);
        self.headroom.is_some_and(|h| {
            // Subtracting two scores can round an exactly-at-threshold gap down by an ulp.
            let scale = self.attainable_ceiling.unwrap_or(0.0).abs().max(h.abs()).max(threshold.abs());
            threshold - h > 4.0 * f64::EPSILON * scale
        })
    }

    /// Control and treatment on the scorer's own progress scale (0 = the floor, 1 = the ceiling), with the gain and its
    /// 90% interval in the same units. Absent when the scorer declares no meaningful zero.
    fn progress(&self) -> Option<Value> {
        let bd = self.bounds?;
        let span = (bd.1 - bd.0).abs();
        let mean = |v: &[f64]| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
        let at = |v: f64| r4(crate::scorers::progress_of(v, bd));
        Some(json!({
            "floor": r4(bd.0), "ceiling": r4(bd.1),
            "control": mean(&self.ctrl_vals).map(at),
            "treatment": mean(&self.arm_vals).map(at),
            "gain": self.ci.delta_signed.map(|d| r4(d / span)),
            "gain_ci90": self.ci.ci90.map(|c| [r4(c[0] / span), r4(c[1] / span)]),
            "delta_min": self.delta_min.map(|d| r4(d / span)),
        }))
    }

    fn add_scope_to(&self, cell: &mut Value) {
        if let Some(p) = self.progress() {
            cell["progress"] = p;
        }
        if self.interleaving.is_some() {
            cell["question_tags"] = json!(self.question_tags);
            cell["run_ids"] = json!(self.run_ids);
            cell["attainable_ceiling"] = json!(self.attainable_ceiling);
            cell["headroom"] = json!(self.headroom);
            cell["saturated"] = json!(self.saturated());
            cell["benchmark_rev"] = json!(self.benchmark_rev);
            cell["instrument"] = json!(self.instrument);
            cell["task_subset"] = json!(self.task_subset);
        }
    }
}

/// Why a cell is ungated. The counted n_control/n_treatment of an ungated cell are 0/0; this keeps the
/// ok, stage-eligible runs the cell had before control selection and gating, a plain sentence naming the missing
/// gate(s), and the gate scopes (record_gate inputs, less gate_id/passed/evidence_path/reason) that would cover it.
#[derive(Clone, Debug, Default)]
pub struct UngatedDetail {
    pub n_control: usize,
    pub n_treatment: usize,
    pub reason: String,
    pub needed_gates: Vec<Value>,
}

impl UngatedDetail {
    fn add_to(&self, cell: &mut Value) {
        cell["n_control_ungated"] = json!(self.n_control);
        cell["n_treatment_ungated"] = json!(self.n_treatment);
        cell["ungated_reason"] = json!(self.reason);
        cell["needed_gates"] = json!(self.needed_gates);
    }
}

#[derive(Clone, Copy, Default, serde::Serialize)]
pub struct TimeoutCounts {
    pub treatment: usize,
    pub control: usize,
}

impl TimeoutCounts {
    fn add_to(self, cell: &mut Value) {
        if self.treatment > 0 || self.control > 0 {
            cell["timed_out"] = json!(self);
        }
    }
}

/// Counts of invalid runs behind a cell, with the recorded reasons (both arms pooled).
#[derive(Clone, Debug, Default)]
pub struct Excluded {
    pub treatment: usize,
    pub control: usize,
    by_cause: BTreeMap<String, usize>,
    reasons: BTreeMap<(String, Option<String>, Option<String>), usize>,
}

impl Excluded {
    pub fn from_runs(treatment: &[RunRecord], control: &[RunRecord]) -> Option<Self> {
        if treatment.is_empty() && control.is_empty() {
            return None;
        }
        let mut excluded = Self { treatment: treatment.len(), control: control.len(), ..Self::default() };
        for run in treatment.iter().chain(control) {
            let cause = run.cause.as_deref().unwrap_or("unspecified");
            *excluded.by_cause.entry(cause.into()).or_default() += 1;
            let detail = (cause.into(), run.failure_category.clone(), run.failure_reason.clone());
            *excluded.reasons.entry(detail).or_default() += 1;
        }
        Some(excluded)
    }

    fn to_json(&self) -> Value {
        json!({
            "treatment": self.treatment,
            "control": self.control,
            "by_cause": self.by_cause,
            "reasons": self.reasons.iter().map(|((cause, c, r), n)| json!({"cause": cause, "failure_category": c, "failure_reason": r, "n": n})).collect::<Vec<_>>(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CellVerdict {
    Accept,
    Reject,
    Inconclusive,
    NeedsRuns,
}

impl CellVerdict {
    fn name(self) -> &'static str {
        match self {
            CellVerdict::Accept => "ACCEPT",
            CellVerdict::Reject => "REJECT",
            CellVerdict::Inconclusive => "INCONCLUSIVE",
            CellVerdict::NeedsRuns => "NEEDS_RUNS",
        }
    }
}

fn classify(ci: &Ci90Result, delta_min: f64) -> CellVerdict {
    match ci.ci90 {
        None => CellVerdict::NeedsRuns,
        Some([lo, hi]) => {
            if lo > delta_min {
                CellVerdict::Accept
            } else if hi < delta_min {
                CellVerdict::Reject
            } else {
                CellVerdict::Inconclusive
            }
        }
    }
}

/// Two-sided Mann-Whitney U p-value for treatment vs control. Exact (no ties, n,m <= 30), else normal
/// approximation with tie correction. Returns (p, method).
pub fn mann_whitney_p(arm: &[f64], ctrl: &[f64]) -> Option<(f64, &'static str)> {
    let (n, m) = (arm.len(), ctrl.len());
    if n == 0 || m == 0 {
        return None;
    }
    let mut u = 0.0;
    for a in arm {
        for c in ctrl {
            if a > c {
                u += 1.0;
            } else if (a - c).abs() == 0.0 {
                u += 0.5;
            }
        }
    }
    let mut all: Vec<f64> = arm.iter().chain(ctrl.iter()).copied().collect();
    all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let has_ties = all.windows(2).any(|w| w[0] == w[1]);
    if !has_ties && n <= 30 && m <= 30 {
        let max_u = n * m;
        // c[i][j][k] = arrangements of i treatment and j control values with U = k.
        let mut c = vec![vec![vec![0f64; max_u + 1]; m + 1]; n + 1];
        for j in 0..=m {
            c[0][j][0] = 1.0;
        }
        for i in 0..=n {
            c[i][0][0] = 1.0;
        }
        for i in 1..=n {
            for j in 1..=m {
                for k in 0..=(i * j) {
                    let a = if k >= j { c[i - 1][j][k - j] } else { 0.0 };
                    let b = c[i][j - 1][k];
                    c[i][j][k] = a + b;
                }
            }
        }
        let total: f64 = c[n][m].iter().sum();
        let uk = u as usize;
        let le: f64 = c[n][m][..=uk].iter().sum::<f64>() / total;
        let ge: f64 = c[n][m][uk..].iter().sum::<f64>() / total;
        return Some(((2.0 * le.min(ge)).min(1.0), "exact"));
    }
    if has_ties && n + m <= 22 {
        // Exact permutation test using midranks (all C(n+m, n) assignments of the pooled values).
        let pooled: Vec<f64> = arm.iter().chain(ctrl.iter()).copied().collect();
        let mut ranks = vec![0.0; pooled.len()];
        for (i, v) in pooled.iter().enumerate() {
            let less = pooled.iter().filter(|x| *x < v).count() as f64;
            let eq = pooled.iter().filter(|x| *x == v).count() as f64;
            ranks[i] = less + (eq + 1.0) / 2.0;
        }
        let rank_sum_obs: f64 = ranks[..n].iter().sum();
        let mean_rs = n as f64 * (pooled.len() as f64 + 1.0) / 2.0;
        let dev_obs = (rank_sum_obs - mean_rs).abs();
        let total = pooled.len();
        let (mut count, mut all) = (0u64, 0u64);
        let mut idx: Vec<usize> = (0..n).collect();
        loop {
            let rs: f64 = idx.iter().map(|&i| ranks[i]).sum();
            all += 1;
            if (rs - mean_rs).abs() >= dev_obs - 1e-9 {
                count += 1;
            }
            // next combination
            let mut i = n;
            loop {
                if i == 0 {
                    return Some((count as f64 / all as f64, "exact_ties"));
                }
                i -= 1;
                if idx[i] != i + total - n {
                    break;
                }
                if i == 0 {
                    return Some((count as f64 / all as f64, "exact_ties"));
                }
            }
            idx[i] += 1;
            for j in i + 1..n {
                idx[j] = idx[j - 1] + 1;
            }
        }
    }
    let nn = (n + m) as f64;
    let mu = (n * m) as f64 / 2.0;
    let mut tie_term = 0.0;
    let mut i = 0;
    while i < all.len() {
        let mut j = i;
        while j + 1 < all.len() && all[j + 1] == all[i] {
            j += 1;
        }
        let t = (j - i + 1) as f64;
        tie_term += t * t * t - t;
        i = j + 1;
    }
    let var = (n * m) as f64 / 12.0 * ((nn + 1.0) - tie_term / (nn * (nn - 1.0)));
    if var <= 0.0 {
        return Some((1.0, "normal"));
    }
    let z = ((u - mu).abs() - 0.5).max(0.0) / var.sqrt();
    Some(((2.0 * (1.0 - norm_cdf(z))).clamp(0.0, 1.0), "normal"))
}

fn norm_cdf(z: f64) -> f64 {
    // Abramowitz-Stegun 7.1.26 erf approximation.
    let t = 1.0 / (1.0 + 0.3275911 * (z / std::f64::consts::SQRT_2).abs());
    let poly = t * (0.254829592 + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    let erf = 1.0 - poly * (-(z * z) / 2.0).exp();
    0.5 * (1.0 + if z >= 0.0 { erf } else { -erf })
}

/// Hedges' g (small-sample corrected standardised mean difference) and its variance.
/// The pooled SD is floored at the benchmark's score granularity; returns (g, variance, sd used, floored).
fn hedges(delta: f64, ctrl: &[f64], arm: &[f64], granularity: Option<f64>) -> Option<(f64, f64, f64, bool)> {
    let (nc, nt) = (ctrl.len() as f64, arm.len() as f64);
    if nc < 2.0 || nt < 2.0 {
        return None;
    }
    let sp2 = ((nc - 1.0) * sample_var(ctrl) + (nt - 1.0) * sample_var(arm)) / (nc + nt - 2.0);
    let raw = sp2.max(0.0).sqrt();
    let floor = granularity.filter(|g| *g > 0.0);
    let (sp, floored) = match floor {
        Some(f) if raw < f => (f, true),
        _ if raw > 0.0 => (raw, false),
        _ => return None,
    };
    let j = 1.0 - 3.0 / (4.0 * (nc + nt) - 9.0);
    let g = j * delta / sp;
    let v = (nc + nt) / (nc * nt) + g * g / (2.0 * (nc + nt));
    Some((g, v, sp, floored))
}

struct Pooled {
    k: usize,
    delta: f64,
    lo: f64,
    hi: f64,
    tau2: f64,
}

/// DerSimonian-Laird random-effects pool, CI90.
fn dl_pool(studies: &[(f64, f64)]) -> Option<Pooled> {
    let k = studies.len();
    if k == 0 {
        return None;
    }
    let w: Vec<f64> = studies.iter().map(|(_, v)| 1.0 / v).collect();
    let sw: f64 = w.iter().sum();
    let sw2: f64 = w.iter().map(|x| x * x).sum();
    let fe = studies.iter().zip(&w).map(|((d, _), wi)| d * wi).sum::<f64>() / sw;
    let mut tau2 = 0.0;
    if k >= 2 {
        let q: f64 = studies.iter().zip(&w).map(|((d, _), wi)| wi * (d - fe).powi(2)).sum();
        let c = sw - sw2 / sw;
        if c > 1e-12 {
            tau2 = ((q - (k as f64 - 1.0)) / c).max(0.0);
        }
    }
    let wr: Vec<f64> = studies.iter().map(|(_, v)| 1.0 / (v + tau2)).collect();
    let swr: f64 = wr.iter().sum();
    let re = studies.iter().zip(&wr).map(|((d, _), wi)| d * wi).sum::<f64>() / swr;
    let se = (1.0 / swr).sqrt();
    Some(Pooled { k, delta: re, lo: re - 1.6449 * se, hi: re + 1.6449 * se, tau2 })
}

/// Evaluate the rule. "Powered" = N >= 6 per arm, or N 4..5 per arm with exact MW-U p < 0.05.
pub fn evaluate(
    theory_id: &str,
    current_status: &str,
    is_bon2_baseline: bool,
    scope: &crate::models::TheoryScope,
    all_cells: Vec<CellIn>,
    require_powered_rejection: bool,
) -> Value {
    let in_scope = |c: &CellIn| {
        (scope.benchmarks.is_empty() || scope.benchmarks.contains(&c.benchmark_id))
            && (scope.model_families.is_empty() || scope.model_families.contains(&c.family))
            && scope.instrument.as_ref().is_none_or(|i| i == &c.instrument)
            && scope.task_subset.as_ref().is_none_or(|s| s == &c.task_subset)
    };
    let mut flags: Vec<String> = all_cells.iter()
        .filter(|c| c.excluded.as_ref().is_some_and(|e| e.by_cause.contains_key("leak")))
        .map(|c| format!("{}/{}: leak (protected material reached)", c.benchmark_id, c.family))
        .collect();
    for c in &all_cells {
        if c.interleaving == Some(Interleaving::LegacyReused) {
            flags.push(format!("{}/{}: reused-control", c.benchmark_id, c.family));
        }
        if c.interleaving.is_some() && c.instrument == "unversioned" {
            flags.push(format!("{}/{} ({}): unversioned", c.benchmark_id, c.family, c.task_subset));
        }
        if c.legacy {
            flags.push(format!("{}/{}: legacy-ungated", c.benchmark_id, c.family));
        }
    }
    let (cells, outside): (Vec<CellIn>, Vec<CellIn>) = all_cells.into_iter().partition(|c| in_scope(c));
    let mut out_of_scope = Vec::new();
    let mut out_of_scope_harm: Vec<String> = Vec::new();
    for c in &outside {
        let harm = c.ci.ci90.is_some_and(|[_, hi]| hi < -c.delta_min.unwrap_or(0.0));
        if harm && c.mechanism {
            out_of_scope_harm.push(format!("{}/{}", c.benchmark_id, c.family));
        }
        let mut cell = json!({
            "benchmark_id": c.benchmark_id,
            "model_family": c.family,
            "n_control": c.ctrl_vals.len(),
            "n_treatment": c.arm_vals.len(),
            "delta_signed": c.ci.delta_signed,
            "ci90": c.ci.ci90,
            "significant_harm": harm && c.mechanism,
        });
        if c.ungated {
            cell["verdict"] = json!("ungated");
            if let Some(d) = &c.ungated_detail { d.add_to(&mut cell); }
        }
        if harm && !c.mechanism { cell["harm-unexplained"] = json!(true); }
        if c.legacy { cell["validity"] = json!("legacy-ungated"); }
        if let Some(i) = c.interleaving { i.add_to(&mut cell); }
        c.add_scope_to(&mut cell);
        c.timed_out.add_to(&mut cell);
        if let Some(o) = cell.as_object_mut() {
            if c.voided {
                o.insert("verdict".into(), json!("VOIDED"));
            }
            if let Some(e) = &c.excluded {
                o.insert("excluded_invalid".into(), e.to_json());
            }
        }
        out_of_scope.push(cell);
    }
    let (voided, cells): (Vec<CellIn>, Vec<CellIn>) = cells.into_iter().partition(|c| c.voided);
    let mut out_cells = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut pool_excess: Vec<(f64, f64)> = Vec::new();
    let mut pool_g: Vec<(f64, f64)> = Vec::new();
    let (mut accept_powered, mut reject_powered, mut explained_harm_cells, mut incon_powered) = (0, 0, 0, 0);
    let mut needs_bon2 = false;
    let mut bon2_accept = false;
    let mut bon2_available = false;

    let mut counted_cells = 0;
    let mut powered_pool_cells = 0;
    let mut powered_harm_cells = 0;
    for c in &cells {
        let dmin = c.delta_min.unwrap_or(0.0);
        // Apply the same SD floor to the CI as to g: a zero-spread cell must not get a point-width CI.
        let mut ci = c.ci.clone();
        let mut ci_floored = false;
        let parametric = matches!(ci.method.as_deref(), Some("welch_t" | "paired_t"));
        if let (Some(delta), Some(gran)) = (ci.delta_signed, c.granularity.filter(|g| *g > 0.0).filter(|_| parametric)) {
            let (nc, nt) = (c.ctrl_vals.len() as f64, c.arm_vals.len() as f64);
            if nc >= 2.0 && nt >= 2.0 {
                let sp2 = ((nc - 1.0) * sample_var(&c.ctrl_vals) + (nt - 1.0) * sample_var(&c.arm_vals)) / (nc + nt - 2.0);
                if sp2.max(0.0).sqrt() < gran {
                    let se = gran * (1.0 / nc + 1.0 / nt).sqrt();
                    let tc = crate::stats::t_crit_90((nc + nt - 2.0).max(1.0));
                    ci.ci90 = Some([r4(delta - tc * se), r4(delta + tc * se)]);
                    ci_floored = true;
                }
            }
        }
        let v = classify(&ci, dmin);
        let n_arm = c.arm_vals.len();
        let n_ctrl = c.ctrl_vals.len();
        let n_min = n_arm.min(n_ctrl);
        let mw = mann_whitney_p(&c.arm_vals, &c.ctrl_vals);
        let powered = n_min >= 6
            || ((4..=5).contains(&n_min) && mw.is_some_and(|(p, m)| m.starts_with("exact") && p < 0.05));
        let harm = ci.ci90.is_some_and(|[_, hi]| hi < -dmin);
        let unexplained = harm && !c.mechanism;
        let counts = !c.ungated;
        let counts_for_pool = counts && !c.saturated();
        if counts_for_pool { counted_cells += 1; }
        let token_ratio = ci.token_ratio;
        let mut g_val = None;
        let mut sd_floored = false;
        let mut sd_used = None;
        let mut excluded_zero_spread = false;
        if let Some(delta) = ci.delta_signed {
            let h = hedges(delta, &c.ctrl_vals, &c.arm_vals, c.granularity);
            if h.is_none() && c.ctrl_vals.len() >= 2 && c.arm_vals.len() >= 2 {
                excluded_zero_spread = true;
            }
            if let Some((g, var, sp, floored)) = h {
                g_val = Some(g);
                sd_floored = floored;
                sd_used = Some(sp);
                if counts_for_pool {
                    powered_pool_cells += usize::from(powered);
                    pool_g.push((g, var));
                    let j = 1.0 - 3.0 / (4.0 * ((n_arm + n_ctrl) as f64) - 9.0);
                    pool_excess.push((j * (delta - dmin) / sp, var));
                }
            }
        }
        if sd_floored {
            flags.push(format!(
                "{}/{}: SD floored at one score step ({}) for the pooled bound (arms have ~zero spread)",
                c.benchmark_id,
                c.family,
                r4(sd_used.unwrap_or(0.0))
            ));
        }
        if ci_floored {
            flags.push(format!(
                "{}/{}: CI90 width floored at one score step (arms have ~zero spread)",
                c.benchmark_id, c.family
            ));
        }
        if excluded_zero_spread {
            flags.push(format!(
                "{}/{}: zero spread and no score granularity known: left out of the pooled bound",
                c.benchmark_id, c.family
            ));
        }
        if c.delta_min.is_none() {
            let f = format!("{} delta_min not pre-registered (judged against 0)", c.benchmark_id);
            if !flags.contains(&f) {
                flags.push(f);
            }
        }
        if counts && powered && v == CellVerdict::Accept {
            accept_powered += 1;
        }
        if counts_for_pool && powered && v == CellVerdict::Reject {
            reject_powered += 1;
        }
        if counts_for_pool && powered && v == CellVerdict::Inconclusive {
            incon_powered += 1;
        }
        if counts && harm && c.mechanism {
            explained_harm_cells += 1; // Any explained harm still vetoes acceptance.
            powered_harm_cells += usize::from(powered);
        }
        let mut bon2_json = Value::Null;
        if let Some(b) = &c.bon2 {
            bon2_available |= counts;
            let bv = classify(b, dmin);
            if counts && bv == CellVerdict::Accept && v == CellVerdict::Accept {
                bon2_accept = true;
            }
            bon2_json = json!({"verdict": bv.name(), "delta_signed": b.delta_signed, "ci90": b.ci90, "n_baseline": b.n_control});
        }
        if counts && token_ratio.is_some_and(|t| t >= 1.5) {
            needs_bon2 = true;
        }
        let mut cell_json = json!({
            "benchmark_id": c.benchmark_id,
            "model_family": c.family,
            "models": c.models,
            "n_control": n_ctrl,
            "n_treatment": n_arm,
            "powered": powered,
            "mann_whitney_p": mw.map(|(p, _)| r4(p)),
            "mann_whitney_method": mw.map(|(_, m)| m),
            "delta_signed": ci.delta_signed,
            "ci90": ci.ci90,
            "inference_engine": c.engine,
            "inference_method": ci.method,
            "p_value": c.inference.as_ref().and_then(|i| i.p_value).map(r4),
            "cliffs_delta": c.cliffs_delta.map(r4),
            "ci_sd_floor_applied": ci_floored,
            "delta_min": c.delta_min,
            "delta_min_mode": c.delta_min_mode,
            "delta_min_spec": c.delta_min_spec,
            "delta_min_set": c.delta_min.is_some(),
            "verdict": if c.ungated { "ungated" } else { v.name() },
            "significant_harm": harm && c.mechanism,
            "hedges_g": g_val.map(r4),
            "sd_used": sd_used.map(r4),
            "sd_floor_applied": sd_floored,
            "excluded_from_pool_zero_spread": excluded_zero_spread,
            "token_ratio": token_ratio,
            "vs_bon2_th116": bon2_json,
        });
        if unexplained { cell_json["harm-unexplained"] = json!(true); }
        if let (Some(e), Some(o)) = (&c.excluded, cell_json.as_object_mut()) {
            o.insert("excluded_invalid".into(), e.to_json());
        }
        if c.legacy { cell_json["validity"] = json!("legacy-ungated"); }
        if let Some(d) = c.ungated_detail.as_ref().filter(|_| c.ungated) { d.add_to(&mut cell_json); }
        if let Some(i) = c.interleaving { i.add_to(&mut cell_json); }
        c.add_scope_to(&mut cell_json);
        c.timed_out.add_to(&mut cell_json);
        out_cells.push(cell_json);
    }
    for c in &voided {
        let e = c.excluded.clone().unwrap_or_default();
        flags.push(format!(
            "{}/{}: VOIDED: {} invalid treatment run(s) and no ok treatment runs (cell left out of the rule; {} invalid control run(s))",
            c.benchmark_id, c.family, e.treatment, e.control
        ));
        let mut cell = json!({
            "benchmark_id": c.benchmark_id,
            "model_family": c.family,
            "models": c.models,
            "n_control": c.ctrl_vals.len(),
            "n_treatment": 0,
            "powered": false,
            "mann_whitney_p": null,
            "mann_whitney_method": null,
            "delta_signed": null,
            "ci90": null,
            "ci_sd_floor_applied": false,
            "delta_min": c.delta_min,
            "delta_min_mode": c.delta_min_mode,
            "delta_min_spec": c.delta_min_spec,
            "delta_min_set": c.delta_min.is_some(),
            "verdict": "VOIDED",
            "significant_harm": false,
            "hedges_g": null,
            "sd_used": null,
            "sd_floor_applied": false,
            "excluded_from_pool_zero_spread": false,
            "token_ratio": null,
            "vs_bon2_th116": null,
            "excluded_invalid": e.to_json(),
        });
        if let Some(i) = c.interleaving { i.add_to(&mut cell); }
        c.add_scope_to(&mut cell);
        c.timed_out.add_to(&mut cell);
        out_cells.push(cell);
    }

    let pooled_excess = dl_pool(&pool_excess);
    let pooled_g = dl_pool(&pool_g);
    let pooled_verdict = pooled_excess.as_ref().map(|p| {
        if p.lo > 0.0 {
            "ACCEPT"
        } else if p.hi < 0.0 {
            "REJECT"
        } else {
            "INCONCLUSIVE"
        }
    });

    let bon2_ok = is_bon2_baseline || !needs_bon2 || bon2_accept;
    if needs_bon2 && !is_bon2_baseline && !bon2_accept {
        reasons.push(if bon2_available {
            "spends >= 1.5x control tokens but does not ACCEPT against TH-116 BoN-2 in any cell".into()
        } else {
            "spends >= 1.5x control tokens and has no TH-116 BoN-2 runs to compare against".into()
        });
    }

    let (pool_support, harm_support) = if require_powered_rejection {
        (powered_pool_cells, powered_harm_cells)
    } else {
        (counted_cells, explained_harm_cells)
    };
    let rejection_evidence = format!(
        "REJECT in {reject_powered} powered cells, significant harm in {powered_harm_cells} powered cells, pooled {} with {powered_pool_cells} powered contributors",
        pooled_verdict.unwrap_or("n/a")
    );
    let implied = if accept_powered >= 2 && pooled_verdict == Some("ACCEPT") && explained_harm_cells == 0 && bon2_ok {
        reasons.push(format!("ACCEPT in {accept_powered} powered cells, pooled lower bound above delta_min, no significant harm"));
        "accepted"
    } else if reject_powered >= 2 || pooled_verdict == Some("REJECT") && pool_support >= 2 || harm_support >= 2 {
        if require_powered_rejection {
            reasons.push(rejection_evidence);
        } else {
            reasons.push(format!("REJECT in {reject_powered} powered cells, significant harm in {explained_harm_cells} cells, pooled {}", pooled_verdict.unwrap_or("n/a")));
        }
        "rejected"
    } else if incon_powered >= 2 && pooled_verdict == Some("INCONCLUSIVE") {
        reasons.push(format!("INCONCLUSIVE in {incon_powered} powered cells and pooled"));
        "inconclusive"
    } else if require_powered_rejection {
        reasons.push(format!("short of the rule: {accept_powered} powered ACCEPT cell(s); rejection needs 2 powered cells on one route: {rejection_evidence}"));
        "testing"
    } else {
        reasons.push(format!(
            "short of the rule: {accept_powered} powered ACCEPT cell(s), {} cell(s) run, pooled {}, harm in {explained_harm_cells}",
            counted_cells,
            pooled_verdict.unwrap_or("n/a")
        ));
        "testing"
    };
    if !voided.is_empty() {
        let list: Vec<String> = voided
            .iter()
            .map(|c| format!("{}/{} ({} invalid)", c.benchmark_id, c.family, c.excluded.as_ref().map_or(0, |e| e.treatment)))
            .collect();
        reasons.push(format!(
            "{} cell(s) VOIDED by invalid treatment runs and left out of the rule: {}",
            voided.len(),
            list.join(", ")
        ));
    }
    if !out_of_scope_harm.is_empty() {
        flags.insert(
            0,
            format!(
                "HARM OUTSIDE DECLARED SCOPE (does not block): {}",
                out_of_scope_harm.join(", ")
            ),
        );
    }
    let cur = crate::models::canonical_theory_status(current_status);
    if cur == "retired" {
        flags.push("theory is retired: the rule does not apply".into());
    }

    json!({
        "advisory": true,
        "note": "advice only: owners set status through a ledger theory log citing run ids",
        "theory_id": theory_id,
        "current_status": cur,
        "implied_status": implied,
        "matches_current": cur == implied,
        "reasons": reasons,
        "flags": flags,
        "scope": scope,
        "scope_declared": scope != &crate::models::TheoryScope::default(),
        "cells": out_cells,
        "out_of_scope_cells": out_of_scope,
        "out_of_scope_harm": out_of_scope_harm,
        "pooled": {
            "scale": "Hedges g (DerSimonian-Laird random effects, CI90)",
            "k": pool_excess.len(),
            "g": pooled_g.as_ref().map(|p| r4(p.delta)),
            "g_ci90": pooled_g.as_ref().map(|p| [r4(p.lo), r4(p.hi)]),
            "excess_over_delta_min": pooled_excess.as_ref().map(|p| r4(p.delta)),
            "excess_ci90": pooled_excess.as_ref().map(|p| [r4(p.lo), r4(p.hi)]),
            "tau2": pooled_excess.as_ref().map(|p| r4(p.tau2)),
            "verdict": pooled_verdict,
            "studies": pooled_excess.as_ref().map(|p| p.k),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evaluate(id: &str, status: &str, baseline: bool, scope: &crate::models::TheoryScope, cells: Vec<CellIn>) -> Value {
        super::evaluate(id, status, baseline, scope, cells, true)
    }

    fn ci(delta: f64, lo: f64, hi: f64, n_c: usize, n_t: usize, tok: f64) -> Ci90Result {
        Ci90Result {
            n_control: n_c,
            n_treatment: n_t,
            control_mean: Some(0.0),
            treatment_mean: Some(delta),
            delta_signed: Some(delta),
            ci90: Some([lo, hi]),
            df: Some(10.0),
            method: Some("welch_t".into()),
            verdict: "SIGNIFICANT_GAIN".into(),
            has_confidence: true,
            token_ratio: Some(tok),
            mean_agent_time_s: Some(1.0),
        }
    }

    fn cell(b: &str, fam: &str, lo: f64, hi: f64, dmin: Option<f64>, tok: f64) -> CellIn {
        CellIn {
            benchmark_id: b.into(),
            family: fam.into(),
            benchmark_rev: "v1".into(),
            instrument: "unversioned".into(),
            task_subset: "all".into(),
            question_tags: BTreeMap::new(), run_ids: Vec::new(),
            models: vec![format!("{fam}-x")],
            attainable_ceiling: None, headroom: None,
            delta_min: dmin,
            delta_min_mode: "absolute".into(),
            delta_min_spec: dmin,
            ctrl_vals: vec![0.1, 0.2, 0.15, 0.12, 0.18, 0.16],
            arm_vals: vec![0.5, 0.6, 0.55, 0.52, 0.58, 0.56],
            granularity: None,
            ci: ci((lo + hi) / 2.0, lo, hi, 6, 6, tok),
            engine: "welch_t".into(), inference: None, cliffs_delta: None,
            bon2: None,
            excluded: None,
            timed_out: TimeoutCounts::default(),
            interleaving: None,
            voided: false,
            ungated: false, ungated_detail: None, legacy: false, mechanism: true,
            bounds: None,
        }
    }

    #[test]
    fn progress_is_measured_from_the_scorers_floor_in_its_own_units() {
        // bits: the floor is -40, the ceiling +60 (span 100); controls average 0.1428 raw, so sit at 40% of the way up
        let mut c = cell("b", "gemini", 5.0, 15.0, Some(2.0), 1.0);
        c.ctrl_vals = vec![0.0, 0.0];
        c.arm_vals = vec![10.0, 10.0];
        c.bounds = Some((-40.0, 60.0));
        let p = c.progress().unwrap();
        assert_eq!(p["control"], 0.4, "{p}");
        assert_eq!(p["treatment"], 0.5, "{p}");
        assert_eq!(p["gain"], 0.1, "gain 10 bits over a span of 100: {p}");
        assert_eq!(p["gain_ci90"], json!([0.05, 0.15]), "{p}");
        assert_eq!(p["delta_min"], 0.02, "{p}");
        // lower-is-better scale (bits per base: 2.0 down to 0.0): a drop from 1.5 to 1.0 is a gain of 0.25 of the span
        c.ctrl_vals = vec![1.5];
        c.arm_vals = vec![1.0];
        c.bounds = Some((2.0, 0.0));
        c.ci.delta_signed = Some(0.5);
        c.ci.ci90 = Some([0.25, 0.75]);
        let p = c.progress().unwrap();
        assert_eq!((p["control"].clone(), p["treatment"].clone(), p["gain"].clone()), (json!(0.25), json!(0.5), json!(0.25)), "{p}");
        // a scorer with no meaningful zero has no progress
        c.bounds = None;
        assert!(c.progress().is_none());
    }

    #[test]
    fn family_is_first_dash_token() {
        assert_eq!(model_family("gemini-4-neon-medium"), "gemini");
        assert_eq!(model_family("Claude-sonnet-5-5"), "claude");
        assert_eq!(model_family("gpt-6-luna"), "gpt");
    }

    #[test]
    fn exact_mwu_four_v_four_and_four_v_three() {
        let (p, m) = mann_whitney_p(&[5.0, 6.0, 7.0, 8.0], &[1.0, 2.0, 3.0, 4.0]).unwrap();
        assert_eq!(m, "exact");
        assert!((p - 2.0 / 70.0).abs() < 1e-9, "{p}");
        let (p, _) = mann_whitney_p(&[5.0, 6.0, 7.0, 8.0], &[1.0, 2.0, 3.0]).unwrap();
        assert!((p - 2.0 / 35.0).abs() < 1e-9, "{p}");
    }

    #[test]
    fn two_clear_cells_are_accepted_and_one_cell_is_testing() {
        let a = evaluate("TH-X", "testing", false, &crate::models::TheoryScope::default(), vec![cell("b1", "gemini", 0.2, 0.5, Some(0.1), 1.0), cell("b2", "claude", 0.2, 0.5, Some(0.1), 1.0)]);
        assert_eq!(a["implied_status"], "accepted", "{a}");
        let one = evaluate("TH-X", "accepted", false, &crate::models::TheoryScope::default(), vec![cell("b1", "gemini", 0.2, 0.5, Some(0.1), 1.0)]);
        assert_eq!(one["implied_status"], "testing", "{one}");
        assert_eq!(one["matches_current"], false);
    }

    #[test]
    fn unset_delta_min_is_flagged_and_expensive_theory_needs_bon2() {
        let r = evaluate("TH-X", "testing", false, &crate::models::TheoryScope::default(), vec![cell("b1", "gemini", 0.2, 0.5, None, 2.0), cell("b2", "claude", 0.2, 0.5, None, 2.0)]);
        assert_eq!(r["implied_status"], "testing", "{r}");
        assert!(r["flags"].as_array().unwrap().iter().any(|f| f.as_str().unwrap().contains("not pre-registered")));
    }

    #[test]
    fn zero_spread_cell_gets_sd_floor_or_is_excluded_and_flagged() {
        let mut flat = cell("b1", "gemini", 0.1, 0.2, Some(0.05), 1.0);
        flat.ctrl_vals = vec![0.8235, 0.8235, 0.8235, 0.8235, 0.8235, 0.8235];
        flat.arm_vals = vec![0.9706; 6];
        flat.granularity = Some(1.0 / 34.0);
        let r = evaluate("TH-X", "testing", false, &crate::models::TheoryScope::default(), vec![flat]);
        assert_eq!(r["cells"][0]["sd_floor_applied"], true, "{r}");
        assert!((r["cells"][0]["sd_used"].as_f64().unwrap() - 0.0294).abs() < 1e-3, "{r}");
        assert!(r["flags"].as_array().unwrap().iter().any(|f| f.as_str().unwrap().contains("SD floored")));
        let mut flat2 = cell("b1", "gemini", 0.1, 0.2, Some(0.05), 1.0);
        flat2.ctrl_vals = vec![0.5; 6];
        flat2.arm_vals = vec![0.9; 6];
        let r2 = evaluate("TH-X", "testing", false, &crate::models::TheoryScope::default(), vec![flat2]);
        assert_eq!(r2["cells"][0]["excluded_from_pool_zero_spread"], true, "{r2}");
        assert_eq!(r2["pooled"]["k"], 0);
    }

    #[test]
    fn tiny_loss_with_zero_spread_is_noise_not_harm() {
        // bitemp-policy/claude shape: delta -0.005, zero spread in both arms, delta_min 0.05.
        let mut c = cell("b1", "claude", -0.005, -0.005, Some(0.05), 1.0);
        c.ctrl_vals = vec![0.5; 4];
        c.arm_vals = vec![0.495; 4];
        c.granularity = Some(1.0 / 240.0);
        c.ci = ci(-0.005, -0.005, -0.005, 4, 4, 1.0);
        let r = evaluate("TH-X", "testing", false, &crate::models::TheoryScope::default(), vec![c]);
        assert_eq!(r["cells"][0]["significant_harm"], false, "{r}");
        assert_eq!(r["cells"][0]["ci_sd_floor_applied"], true, "{r}");
        // README item 1: U < delta_min is REJECT (cannot reach the smallest effect that matters), but not harm.
        assert_eq!(r["cells"][0]["verdict"], "REJECT", "{r}");
    }

    #[test]
    fn exact_mwu_with_ties_small_n() {
        let (p, m) = mann_whitney_p(&[0.5; 4], &[0.495, 0.495, 0.495, 0.5]).unwrap();
        assert_eq!(m, "exact_ties");
        assert!(p > 0.05, "{p}");
        let (p, m) = mann_whitney_p(&[1.0, 1.0, 1.0, 1.0], &[0.0, 0.0, 0.0, 0.0]).unwrap();
        assert_eq!(m, "exact_ties");
        assert!((p - 2.0 / 70.0).abs() < 1e-9, "{p}");
    }

    #[test]
    fn out_of_scope_harm_is_listed_but_does_not_block() {
        let scope = crate::models::TheoryScope { benchmarks: vec!["b1".into(), "b2".into()], ..Default::default() };
        let cells = vec![
            cell("b1", "gemini", 0.2, 0.5, Some(0.1), 1.0),
            cell("b2", "claude", 0.2, 0.5, Some(0.1), 1.0),
            cell("b3", "claude", -0.6, -0.2, Some(0.1), 1.0),
        ];
        let r = evaluate("TH-X", "testing", false, &scope, cells);
        assert_eq!(r["implied_status"], "accepted", "{r}");
        assert_eq!(r["out_of_scope_harm"][0], "b3/claude");
        assert!(r["flags"][0].as_str().unwrap().starts_with("HARM OUTSIDE DECLARED SCOPE"));
        let unscoped = evaluate("TH-X", "testing", false, &crate::models::TheoryScope::default(), vec![
            cell("b1", "gemini", 0.2, 0.5, Some(0.1), 1.0),
            cell("b2", "claude", 0.2, 0.5, Some(0.1), 1.0),
            cell("b3", "claude", -0.6, -0.2, Some(0.1), 1.0),
        ]);
        assert_ne!(unscoped["implied_status"], "accepted", "{unscoped}");
    }

    #[test]
    fn saturated_reject_and_inconclusive_leave_one_eligible_cell() {
        for (lo, hi, verdict) in [(-0.01, 0.01, "REJECT"), (0.09, 0.11, "INCONCLUSIVE")] {
            let make_cell = |name| cell(name, "m", lo, hi, Some(0.1), 1.0);
            let mut saturated = make_cell("saturated");
            saturated.headroom = Some(0.01);
            let run = |cells| evaluate("TH-X", "testing", false, &Default::default(), cells);
            let baseline = run(vec![make_cell("open")]);
            let both = run(vec![make_cell("open"), saturated]);
            assert_eq!(both["cells"][1]["verdict"], verdict);
            assert_eq!(both["pooled"], baseline["pooled"]);
            assert_eq!(both["implied_status"], "testing");
            let eligible = run(vec![make_cell("open"), make_cell("also-open")]);
            assert_eq!(eligible["implied_status"], if verdict == "REJECT" { "rejected" } else { "inconclusive" });
        }
    }

    #[test]
    fn unexplained_harm_retains_powered_reject_and_pool_but_cannot_veto_acceptance() {
        let harmed = || {
            let mut c = cell("loss", "claude", -0.6, -0.2, Some(0.1), 1.0);
            c.mechanism = false;
            c
        };
        let run = |cells| evaluate("theory", "testing", false, &Default::default(), cells);
        let rejects = run(vec![harmed(), harmed()]);
        assert_eq!(rejects["pooled"]["k"], 2);
        assert_eq!(rejects["implied_status"], "rejected");
        assert!(rejects["reasons"][0].as_str().unwrap().contains("REJECT in 2 powered cells, significant harm in 0 powered cells"));

        let mut loss = harmed();
        loss.headroom = Some(0.0);
        let win = || cell("gain", "gemini", 0.2, 0.5, Some(0.1), 1.0);
        assert_eq!(run(vec![win(), win(), loss])["implied_status"], "accepted");
    }

    #[test]
    fn two_powered_rejects_suffice_even_without_pool_or_mechanism() {
        let losses = ["a", "b"].map(|name| {
            let mut c = cell(name, "gemini", -0.5, -0.5, Some(0.1), 1.0);
            c.ctrl_vals = vec![0.75; 6];
            c.arm_vals = vec![0.25; 6];
            c.mechanism = false;
            c
        });
        let r = evaluate("TH-X", "testing", false, &Default::default(), losses.into());
        assert_eq!(r["pooled"]["k"], 0);
        assert_eq!(r["implied_status"], "rejected");
    }

    #[test]
    fn pooled_reject_needs_two_powered_contributors() {
        let make = |name| cell(name, "gemini", -0.06, 0.14, Some(0.1), 1.0);
        for n in [3, 6] {
            let mut second = make("b");
            second.arm_vals.truncate(n);
            second.ci.n_treatment = n;
            // A powered cell with zero spread and no SD floor supplies no study.
            let mut omitted = make("omitted");
            omitted.ctrl_vals = vec![0.5; 6];
            omitted.arm_vals = vec![0.5; 6];
            omitted.ci.delta_signed = Some(0.0);
            let r = evaluate("TH-X", "testing", false, &Default::default(), vec![make("a"), second, omitted]);
            assert!(r["cells"].as_array().unwrap().iter().all(|c| c["verdict"] == "INCONCLUSIVE"));
            assert_eq!(r["pooled"]["k"], 2);
            assert_eq!(r["pooled"]["verdict"], "REJECT");
            assert_eq!(r["implied_status"], if n == 6 { "rejected" } else { "testing" });
        }
    }

    #[test]
    fn explained_harm_requires_two_powered_cells_for_rejection() {
        let loss = |name| {
            let mut c = cell(name, "gemini", -0.6, -0.2, Some(0.1), 1.0);
            c.headroom = Some(0.0); // Saturation isolates the harm route.
            c
        };
        for n in [3, 6] {
            let mut second = loss("b");
            second.arm_vals.truncate(n);
            second.ci.n_treatment = n;
            let r = evaluate("TH-X", "testing", false, &Default::default(), vec![loss("a"), second]);
            assert!(r["cells"].as_array().unwrap().iter().all(|c| c["significant_harm"] == true));
            assert_eq!(r["pooled"]["k"], 0);
            assert_eq!(r["implied_status"], if n == 6 { "rejected" } else { "testing" });
        }

        let win = |name| cell(name, "gemini", 0.2, 0.5, Some(0.1), 1.0);
        let mut unpowered = loss("c");
        unpowered.arm_vals.truncate(3);
        unpowered.ci.n_treatment = 3;
        let r = evaluate("TH-X", "testing", false, &Default::default(), vec![win("a"), win("b"), unpowered]);
        assert_eq!(r["pooled"]["verdict"], "ACCEPT");
        assert_eq!(r["implied_status"], "testing");
    }
}
