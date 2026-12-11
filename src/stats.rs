use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::models::{Ci90Result, ItemPrior, RunRecord, RunWithOutcomes};

const T90_TABLE: &[(usize, f64)] = &[
    (1, 6.3138),
    (2, 2.9200),
    (3, 2.3534),
    (4, 2.1318),
    (5, 2.0150),
    (6, 1.9432),
    (7, 1.8946),
    (8, 1.8595),
    (9, 1.8331),
    (10, 1.8125),
    (12, 1.7823),
    (15, 1.7531),
    (20, 1.7247),
    (30, 1.6973),
];

pub fn t_crit_90(df: f64) -> f64 {
    let k = (df.round() as isize).max(1) as usize;
    for &(key, val) in T90_TABLE {
        if key == k {
            return val;
        }
    }
    for &(key, val) in T90_TABLE {
        if key >= k {
            return val;
        }
    }
    1.6449
}

pub fn r4(x: f64) -> f64 {
    (x * 10000.0).round() / 10000.0
}

pub fn mean(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    xs.iter().sum::<f64>() / (xs.len() as f64)
}

pub fn median(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let mut s = xs.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    }
}

pub fn sample_var(xs: &[f64]) -> f64 {
    if xs.len() < 2 {
        return 0.0;
    }
    let m = mean(xs);
    let sum_sq: f64 = xs.iter().map(|&x| (x - m).powi(2)).sum();
    sum_sq / ((xs.len() - 1) as f64)
}

/// Compute Jeffreys-smoothed per-item priors directly from raw CONTROL outcomes[].
pub fn compute_priors(ctrl_runs: &[RunWithOutcomes]) -> BTreeMap<String, ItemPrior> {
    let mut item_ids = BTreeSet::new();
    for r in ctrl_runs {
        for o in &r.outcomes {
            item_ids.insert(o.item_id.clone());
        }
    }
    let n = ctrl_runs.len();
    let mut priors = BTreeMap::new();
    for id in item_ids {
        let mut k = 0usize;
        for r in ctrl_runs {
            if r.outcomes
                .iter()
                .any(|o| o.item_id == id && o.status == "passed")
            {
                k += 1;
            }
        }
        let p_hat = (k as f64 + 0.5) / (n as f64 + 1.0);
        let pass_bits = r4((1.0 / p_hat).log2());
        let fail_bits = r4(-(1.0 / (1.0 - p_hat)).log2());
        priors.insert(
            id.clone(),
            ItemPrior {
                item_id: id,
                n_controls: n,
                k_passed: k,
                p_hat: r4(p_hat),
                pass_bits,
                fail_bits,
            },
        );
    }
    priors
}

/// Pure statistical CI90 engine:
/// - Exact 1-sample paired-t when all treatment runs carry a matching `paired_control_run_id`.
/// - Exact Welch's Student-t with Satterthwaite df otherwise.
/// - Pure verdicts ONLY: SIGNIFICANT_GAIN (L > 0), SIGNIFICANT_HARM (U < 0), NOISE (L <= 0 <= U), or NEEDS_RUNS (n < 2).
pub fn compute_ci90(
    direction: &str,
    ctrl_runs: &[(&RunRecord, f64)],
    arm_runs: &[(&RunRecord, f64)],
) -> Ci90Result {
    if ctrl_runs.len() < 2 || arm_runs.len() < 2 {
        let mean_time = if !arm_runs.is_empty() {
            Some(r4(mean(
                &arm_runs.iter().map(|(r, _)| r.agent_time_s).collect::<Vec<_>>(),
            )))
        } else {
            None
        };
        return Ci90Result {
            n_control: ctrl_runs.len(),
            n_treatment: arm_runs.len(),
            control_mean: if !ctrl_runs.is_empty() {
                Some(r4(mean(&ctrl_runs.iter().map(|(_, v)| *v).collect::<Vec<_>>())))
            } else {
                None
            },
            treatment_mean: if !arm_runs.is_empty() {
                Some(r4(mean(&arm_runs.iter().map(|(_, v)| *v).collect::<Vec<_>>())))
            } else {
                None
            },
            delta_signed: None,
            ci90: None,
            df: None,
            method: None,
            verdict: "NEEDS_RUNS".to_string(),
            has_confidence: false,
            token_ratio: None,
            mean_agent_time_s: mean_time,
        };
    }

    let sign = if direction == "lower" { -1.0 } else { 1.0 };
    let c_vals: Vec<f64> = ctrl_runs.iter().map(|(_, v)| *v).collect();
    let t_vals: Vec<f64> = arm_runs.iter().map(|(_, v)| *v).collect();
    let c_tok = mean(
        &ctrl_runs
            .iter()
            .map(|(r, _)| r.tokens as f64)
            .collect::<Vec<_>>(),
    );
    let t_tok = mean(
        &arm_runs
            .iter()
            .map(|(r, _)| r.tokens as f64)
            .collect::<Vec<_>>(),
    );
    let ctrl_by_id: HashMap<&str, f64> = ctrl_runs
        .iter()
        .map(|(r, v)| (r.run_id.as_str(), *v))
        .collect();

    let is_paired = arm_runs.iter().all(|(r, _)| {
        r.paired_control_run_id
            .as_deref()
            .is_some_and(|cid| ctrl_by_id.contains_key(cid))
    });

    let (delta, se, df, method) = if is_paired {
        let diffs: Vec<f64> = arm_runs
            .iter()
            .map(|(r, t_val)| {
                let cid = r.paired_control_run_id.as_deref().unwrap();
                let c_val = ctrl_by_id[cid];
                sign * (t_val - c_val)
            })
            .collect();
        let d = mean(&diffs);
        let se = (sample_var(&diffs) / (diffs.len() as f64)).sqrt();
        let df = (diffs.len() - 1) as f64;
        (d, se, df, "paired_t")
    } else {
        let d = sign * (mean(&t_vals) - mean(&c_vals));
        let sec2 = sample_var(&c_vals) / (c_vals.len() as f64);
        let set2 = sample_var(&t_vals) / (t_vals.len() as f64);
        let se = (sec2 + set2).sqrt();
        let df = if sec2 + set2 == 0.0 {
            (c_vals.len() + t_vals.len() - 2).max(1) as f64
        } else {
            let den = (if sec2 > 0.0 {
                sec2.powi(2) / ((c_vals.len() - 1) as f64)
            } else {
                0.0
            }) + (if set2 > 0.0 {
                set2.powi(2) / ((t_vals.len() - 1) as f64)
            } else {
                0.0
            });
            if den > 0.0 {
                (sec2 + set2).powi(2) / den
            } else {
                (c_vals.len() + t_vals.len() - 2).max(1) as f64
            }
        };
        (d, se, df, "welch_t")
    };

    let tc = t_crit_90(df);
    let lo = delta - tc * se;
    let hi = delta + tc * se;
    let verdict = if lo > 0.0 {
        "SIGNIFICANT_GAIN"
    } else if hi < 0.0 {
        "SIGNIFICANT_HARM"
    } else {
        "NOISE"
    };
    let has_confidence = verdict == "SIGNIFICANT_GAIN" || verdict == "SIGNIFICANT_HARM";
    let token_ratio = r4(if c_tok > 0.0 { t_tok / c_tok } else { 1.0 });
    let mean_agent_time_s = r4(mean(
        &arm_runs
            .iter()
            .map(|(r, _)| r.agent_time_s)
            .collect::<Vec<_>>(),
    ));

    Ci90Result {
        n_control: ctrl_runs.len(),
        n_treatment: arm_runs.len(),
        control_mean: Some(r4(mean(&c_vals))),
        treatment_mean: Some(r4(mean(&t_vals))),
        delta_signed: Some(r4(delta)),
        ci90: Some([r4(lo), r4(hi)]),
        df: Some(r4(df)),
        method: Some(method.to_string()),
        verdict: verdict.to_string(),
        has_confidence,
        token_ratio: Some(token_ratio),
        mean_agent_time_s: Some(mean_agent_time_s),
    }
}

pub fn variance_band(n_ok: usize, cv_pct: Option<f64>) -> &'static str {
    if n_ok == 0 {
        "missing"
    } else if n_ok < 2 {
        "insufficient"
    } else {
        match cv_pct {
            Some(cv) if cv < 5.0 => "low",
            Some(cv) if cv <= 15.0 => "moderate",
            Some(_) => "high",
            None => "low",
        }
    }
}
