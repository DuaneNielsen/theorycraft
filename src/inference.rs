//! Pluggable inference / error-bar engines. Every engine reads the per-run scores of one cell (treatment and
//! control) and answers in the same shape: effect, 90% interval, p-value, Cliff's delta and the method name. The
//! cell verdict (ACCEPT / REJECT / INCONCLUSIVE) is still decided from the interval against delta_min in advice.rs.
//!
//! - `welch_t`: the original parametric engine (stats::compute_ci90); the default.
//! - `hodges_lehmann`: exact Hodges-Lehmann shift, exact interval from the Mann-Whitney U null distribution, exact U p.
//!   No normality assumption; valid at 3 to 5 runs. At very small n the interval is the full range of pairwise
//!   differences (conservative), because no exact 90% interval exists below that size.
//! - `cluster_bootstrap`: resamples whole runs with replacement (percentile 90% interval of the mean difference) and an
//!   exact permutation p on the mean difference. Shows crash-tail risk that a median hides. Needs about 5+ runs a side.
//! - `hodges_lehmann_1sample` / `cluster_bootstrap_1sample`: the same for a deterministic control, where the CONTROL
//!   arm has no variance and is one fixed value c0 (the control median): exact binomial sign interval, and a one-bucket
//!   bootstrap with a sign-flip permutation p.
//!
//! `sign` is +1 for a higher-is-better scorer and -1 for lower-is-better: effects and intervals come back in the
//! "positive is better" direction.
use serde::Serialize;

pub const ENGINES: &[&str] = &[
    "welch_t",
    "hodges_lehmann",
    "cluster_bootstrap",
    "hodges_lehmann_1sample",
    "cluster_bootstrap_1sample",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Inference {
    pub effect: f64,
    pub ci90: [f64; 2],
    pub p_value: Option<f64>,
    pub cliffs_delta: f64,
    pub method: &'static str,
}

const BOOT: usize = 4000;
const PERM_EXACT_MAX: f64 = 20000.0;
const PERM_MC: usize = 20000;

/// Cliff's delta: P(arm > ctrl) - P(arm < ctrl), in [-1, 1].
pub fn cliffs_delta(arm: &[f64], ctrl: &[f64]) -> f64 {
    if arm.is_empty() || ctrl.is_empty() {
        return 0.0;
    }
    let (mut gt, mut lt) = (0.0, 0.0);
    for a in arm {
        for c in ctrl {
            if a > c {
                gt += 1.0;
            } else if a < c {
                lt += 1.0;
            }
        }
    }
    (gt - lt) / (arm.len() * ctrl.len()) as f64
}

fn median_sorted(v: &[f64]) -> f64 {
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

fn sorted(mut v: Vec<f64>) -> Vec<f64> {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

/// Null distribution counts of the Mann-Whitney U statistic (no ties): counts[k] = arrangements with U = k.
fn mw_null_counts(n: usize, m: usize) -> Vec<f64> {
    let max_u = n * m;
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
                c[i][j][k] = a + c[i][j - 1][k];
            }
        }
    }
    c[n][m].clone()
}

/// Largest k with P(U <= k) <= 0.05 under the null (None when even P(U = 0) exceeds it).
fn mw_critical(n: usize, m: usize) -> Option<usize> {
    if n * m <= 2500 {
        let counts = mw_null_counts(n, m);
        let total: f64 = counts.iter().sum();
        let mut cum = 0.0;
        let mut k = None;
        for (u, c) in counts.iter().enumerate() {
            cum += c / total;
            if cum <= 0.05 + 1e-12 { k = Some(u); } else { break; }
        }
        return k;
    }
    // Large samples: normal approximation of the lower 5% point.
    let (nf, mf) = (n as f64, m as f64);
    let mu = nf * mf / 2.0;
    let sd = (nf * mf * (nf + mf + 1.0) / 12.0).sqrt();
    let k = (mu - 1.645 * sd - 0.5).floor();
    (k >= 0.0).then_some(k as usize)
}

pub fn hodges_lehmann(arm: &[f64], ctrl: &[f64], sign: f64) -> Option<Inference> {
    let (n, m) = (arm.len(), ctrl.len());
    if n < 2 || m < 2 {
        return None;
    }
    let mut diffs = Vec::with_capacity(n * m);
    for a in arm {
        for c in ctrl {
            diffs.push(sign * (a - c));
        }
    }
    let d = sorted(diffs);
    let k = mw_critical(n, m).unwrap_or(0);
    let (lo, hi) = (d[k.min(d.len() - 1)], d[d.len() - 1 - k.min(d.len() - 1)]);
    let (a, c) = if sign < 0.0 { (ctrl, arm) } else { (arm, ctrl) };
    let p = crate::advice::mann_whitney_p(a, c).map(|(p, _)| p);
    Some(Inference { effect: median_sorted(&d), ci90: [lo, hi], p_value: p, cliffs_delta: sign * cliffs_delta(arm, ctrl), method: "hodges_lehmann" })
}

/// Deterministic xorshift64* so a given cell always yields the same interval.
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self { Self(seed | 1) }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
}

fn seed_of(vals: &[&[f64]]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for v in vals {
        h = (h ^ v.len() as u64).wrapping_mul(0x100000001b3);
        for x in *v {
            h = (h ^ x.to_bits()).wrapping_mul(0x100000001b3);
        }
    }
    h
}

fn percentile(sorted_v: &[f64], q: f64) -> f64 {
    let idx = ((sorted_v.len() as f64 - 1.0) * q).round() as usize;
    sorted_v[idx]
}

pub fn cluster_bootstrap(arm: &[f64], ctrl: &[f64], sign: f64) -> Option<Inference> {
    let (n, m) = (arm.len(), ctrl.len());
    if n < 2 || m < 2 {
        return None;
    }
    let mut rng = Rng::new(seed_of(&[arm, ctrl]));
    let mut stats = Vec::with_capacity(BOOT);
    for _ in 0..BOOT {
        let a: f64 = (0..n).map(|_| arm[rng.below(n)]).sum::<f64>() / n as f64;
        let c: f64 = (0..m).map(|_| ctrl[rng.below(m)]).sum::<f64>() / m as f64;
        stats.push(sign * (a - c));
    }
    let stats = sorted(stats);
    let observed = sign * (mean(arm) - mean(ctrl));
    // permutation p on the mean difference
    let pooled: Vec<f64> = arm.iter().chain(ctrl.iter()).copied().collect();
    let total = pooled.len();
    let combos = (0..n).fold(1.0f64, |acc, i| acc * (total - i) as f64 / (i + 1) as f64);
    let mut count = 0u64;
    let mut all = 0u64;
    let obs = observed.abs();
    let pooled_sum: f64 = pooled.iter().sum();
    let stat_of = |idx: &[usize]| {
        let s: f64 = idx.iter().map(|&i| pooled[i]).sum();
        ((s / n as f64) - ((pooled_sum - s) / m as f64)).abs()
    };
    if combos <= PERM_EXACT_MAX {
        let mut idx: Vec<usize> = (0..n).collect();
        loop {
            all += 1;
            if stat_of(&idx) >= obs - 1e-12 { count += 1; }
            let mut i = n;
            let mut done = true;
            while i > 0 {
                i -= 1;
                if idx[i] != i + total - n { done = false; break; }
            }
            if done { break; }
            idx[i] += 1;
            for j in i + 1..n { idx[j] = idx[j - 1] + 1; }
        }
    } else {
        let mut perm: Vec<usize> = (0..total).collect();
        for _ in 0..PERM_MC {
            for i in (1..total).rev() { perm.swap(i, rng.below(i + 1)); }
            all += 1;
            if stat_of(&perm[..n]) >= obs - 1e-12 { count += 1; }
        }
    }
    Some(Inference {
        effect: observed,
        ci90: [percentile(&stats, 0.05), percentile(&stats, 0.95)],
        p_value: Some(count as f64 / all as f64),
        cliffs_delta: sign * cliffs_delta(arm, ctrl),
        method: "cluster_bootstrap",
    })
}

/// log C(n, k) summed exactly in f64 for small n (binomial cdf for the sign interval).
fn binom_cdf_half(n: usize, k: i64) -> f64 {
    if k < 0 { return 0.0; }
    let mut term = 0.5f64.powi(n as i32);
    let mut cum = term;
    for i in 1..=(k as usize).min(n) {
        term *= (n + 1 - i) as f64 / i as f64;
        cum += term;
    }
    cum.min(1.0)
}

/// One-sample twin of Hodges-Lehmann: exact binomial sign interval on the median of (arm - c0).
pub fn hodges_lehmann_1sample(arm: &[f64], c0: f64, sign: f64) -> Option<Inference> {
    let n = arm.len();
    if n < 2 {
        return None;
    }
    let d = sorted(arm.iter().map(|a| sign * (a - c0)).collect());
    // largest k with P(Bin(n, 1/2) <= k - 1) <= 0.05 -> interval [d_(k), d_(n+1-k)] (1-indexed); k=1 is the full range
    let mut k = 1usize;
    while k < n && binom_cdf_half(n, k as i64) <= 0.05 + 1e-12 { k += 1; }
    let (lo, hi) = (d[k - 1], d[n - k]);
    let (pos, neg) = (d.iter().filter(|x| **x > 0.0).count(), d.iter().filter(|x| **x < 0.0).count());
    let used = pos + neg;
    let p = (used > 0).then(|| (2.0 * binom_cdf_half(used, pos.min(neg) as i64)).min(1.0));
    Some(Inference { effect: median_sorted(&d), ci90: [lo, hi], p_value: p, cliffs_delta: (pos as f64 - neg as f64) / n as f64, method: "hodges_lehmann_1sample" })
}

/// One-sample twin of the cluster bootstrap: one bucket (the arm's runs) resampled against the fixed c0, with a
/// sign-flip permutation p on the mean.
pub fn cluster_bootstrap_1sample(arm: &[f64], c0: f64, sign: f64) -> Option<Inference> {
    let n = arm.len();
    if n < 2 {
        return None;
    }
    let d: Vec<f64> = arm.iter().map(|a| sign * (a - c0)).collect();
    let mut rng = Rng::new(seed_of(&[arm, &[c0]]));
    let mut stats = Vec::with_capacity(BOOT);
    for _ in 0..BOOT {
        stats.push((0..n).map(|_| d[rng.below(n)]).sum::<f64>() / n as f64);
    }
    let stats = sorted(stats);
    let observed = mean(&d);
    let (mut count, mut all) = (0u64, 0u64);
    if n <= 16 {
        for mask in 0u32..(1 << n) {
            let s: f64 = d.iter().enumerate().map(|(i, x)| if mask >> i & 1 == 1 { -x } else { *x }).sum();
            all += 1;
            if (s / n as f64).abs() >= observed.abs() - 1e-12 { count += 1; }
        }
    } else {
        for _ in 0..PERM_MC {
            let s: f64 = d.iter().map(|x| if rng.next() & 1 == 1 { -x } else { *x }).sum();
            all += 1;
            if (s / n as f64).abs() >= observed.abs() - 1e-12 { count += 1; }
        }
    }
    let (pos, neg) = (d.iter().filter(|x| **x > 0.0).count(), d.iter().filter(|x| **x < 0.0).count());
    Some(Inference {
        effect: observed,
        ci90: [percentile(&stats, 0.05), percentile(&stats, 0.95)],
        p_value: Some(count as f64 / all as f64),
        cliffs_delta: (pos as f64 - neg as f64) / n as f64,
        method: "cluster_bootstrap_1sample",
    })
}

/// Runs the named engine on a cell. None for `welch_t` (handled by stats::compute_ci90), an unknown engine, or too few runs.
pub fn run(engine: &str, arm: &[f64], ctrl: &[f64], sign: f64) -> Option<Inference> {
    let mut sorted_ctrl = ctrl.to_vec();
    sorted_ctrl.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let c0 = if sorted_ctrl.is_empty() { 0.0 } else { median_sorted(&sorted_ctrl) };
    match engine {
        "hodges_lehmann" => hodges_lehmann(arm, ctrl, sign),
        "cluster_bootstrap" => cluster_bootstrap(arm, ctrl, sign),
        "hodges_lehmann_1sample" if !ctrl.is_empty() => hodges_lehmann_1sample(arm, c0, sign),
        "cluster_bootstrap_1sample" if !ctrl.is_empty() => cluster_bootstrap_1sample(arm, c0, sign),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cliffs_delta_extremes() {
        assert_eq!(cliffs_delta(&[5.0, 6.0], &[1.0, 2.0]), 1.0);
        assert_eq!(cliffs_delta(&[1.0, 2.0], &[5.0, 6.0]), -1.0);
        assert_eq!(cliffs_delta(&[1.0, 2.0], &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn mw_null_for_two_by_two_is_the_six_arrangements() {
        assert_eq!(mw_null_counts(2, 2), vec![1.0, 1.0, 2.0, 1.0, 1.0]);
        // P(U=0) = 1/6 > 0.05: no exact 90% interval, so the full range is used
        assert_eq!(mw_critical(2, 2), None);
        // 4 vs 4: P(U<=1) = 2/70 = 0.029 <= 0.05, P(U<=2) = 5/70 = 0.071 > 0.05
        assert_eq!(mw_critical(4, 4), Some(1));
    }

    #[test]
    fn hodges_lehmann_is_exact_and_robust_to_one_outlier() {
        let ctrl = [1.0, 2.0, 3.0, 4.0];
        let arm = [11.0, 12.0, 13.0, 100.0];
        let r = hodges_lehmann(&arm, &ctrl, 1.0).unwrap();
        // pairwise differences sorted: k=1 drops the single smallest and largest
        assert_eq!(r.method, "hodges_lehmann");
        assert!((r.effect - 10.0).abs() < 1.0, "{r:?}");
        assert!(r.ci90[0] > 0.0 && r.ci90[0] < r.effect && r.effect < r.ci90[1], "{r:?}");
        assert_eq!(r.cliffs_delta, 1.0);
        assert!((r.p_value.unwrap() - 2.0 / 70.0).abs() < 1e-9, "{r:?}");
        // lower-is-better flips the direction
        let l = hodges_lehmann(&arm, &ctrl, -1.0).unwrap();
        assert!(l.effect < 0.0 && l.cliffs_delta == -1.0 && l.ci90[1] < 0.0, "{l:?}");
    }

    #[test]
    fn cluster_bootstrap_is_deterministic_and_sees_a_crash_tail() {
        let ctrl = [10.0, 11.0, 12.0, 10.5, 11.5];
        let arm = [14.0, 15.0, 14.5, 15.5, -50.0]; // one collapse in five
        let a = cluster_bootstrap(&arm, &ctrl, 1.0).unwrap();
        let b = cluster_bootstrap(&arm, &ctrl, 1.0).unwrap();
        assert_eq!(a, b);
        assert!(a.effect < 0.0, "the mean carries the collapse: {a:?}");
        assert!(a.ci90[0] < 0.0, "interval reaches below zero: {a:?}");
        let hl = hodges_lehmann(&arm, &ctrl, 1.0).unwrap();
        assert!(hl.effect > 0.0, "the median hides it: {hl:?}");
    }

    #[test]
    fn one_sample_sign_interval_and_p() {
        let arm = [3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let r = hodges_lehmann_1sample(&arm, 1.0, 1.0).unwrap();
        // all six differences positive: exact two-sided sign p = 2 * 0.5^6
        assert!((r.p_value.unwrap() - 2.0 / 64.0).abs() < 1e-12, "{r:?}");
        // k=1: P(Bin(6,.5)<=1)=7/64=0.109>0.05 so the full range [2, 7]
        assert_eq!(r.ci90, [2.0, 7.0]);
        assert_eq!(r.cliffs_delta, 1.0);
        let b = cluster_bootstrap_1sample(&arm, 1.0, 1.0).unwrap();
        assert!(b.ci90[0] > 0.0 && (b.p_value.unwrap() - 2.0 / 64.0).abs() < 1e-12, "{b:?}");
    }

    #[test]
    fn engines_need_two_runs() {
        assert!(hodges_lehmann(&[1.0], &[1.0, 2.0], 1.0).is_none());
        assert!(run("welch_t", &[1.0, 2.0], &[1.0, 2.0], 1.0).is_none());
        assert!(run("nope", &[1.0, 2.0], &[1.0, 2.0], 1.0).is_none());
    }
}
