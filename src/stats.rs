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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(id: &str, tokens: i64, agent_time_s: f64, paired: Option<&str>) -> RunRecord {
        serde_json::from_value(json!({
            "run_id": id,
            "benchmark_id": "b",
            "benchmark_rev": "v1",
            "arm": "A",
            "model": "m",
            "status": "ok",
            "tokens": tokens,
            "agent_time_s": agent_time_s,
            "paired_control_run_id": paired,
            "tags": {},
            "created_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    fn scored<'a>(runs: &'a [RunRecord], vals: &[f64]) -> Vec<(&'a RunRecord, f64)> {
        runs.iter().zip(vals.iter().copied()).collect()
    }

    fn runs(prefix: &str, tokens: &[i64]) -> Vec<RunRecord> {
        tokens
            .iter()
            .enumerate()
            .map(|(i, t)| run(&format!("{prefix}{}", i + 1), *t, 10.0, None))
            .collect()
    }

    #[test]
    fn ci90_needs_two_runs_on_each_side() {
        let c = runs("c", &[100, 100]);
        let t = runs("t", &[100]);
        let ci = compute_ci90("higher", &scored(&c, &[1.0, 3.0]), &scored(&t, &[5.0]));
        assert_eq!(ci.verdict, "NEEDS_RUNS");
        assert!(!ci.has_confidence);
        assert_eq!((ci.n_control, ci.n_treatment), (2, 1));
        assert_eq!(ci.control_mean, Some(2.0));
        assert_eq!(ci.treatment_mean, Some(5.0));
        assert_eq!(ci.delta_signed, None);
        assert_eq!(ci.ci90, None);
        assert_eq!(ci.method, None);
        assert_eq!(ci.token_ratio, None);
        assert_eq!(ci.mean_agent_time_s, Some(10.0));

        let none = compute_ci90("higher", &[], &[]);
        assert_eq!(none.verdict, "NEEDS_RUNS");
        assert_eq!(none.control_mean, None);
        assert_eq!(none.treatment_mean, None);
        assert_eq!(none.mean_agent_time_s, None);
    }

    // Control 1,2,3 and treatment 4,5,6: both variances are 1, so the standard error is sqrt(2/3),
    // Satterthwaite gives 4 degrees of freedom (t = 2.1318), and the interval is 3 -/+ 1.7406.
    #[test]
    fn ci90_welch_by_hand() {
        let c = runs("c", &[100, 100, 100]);
        let t = runs("t", &[100, 100, 100]);
        let ci = compute_ci90(
            "higher",
            &scored(&c, &[1.0, 2.0, 3.0]),
            &scored(&t, &[4.0, 5.0, 6.0]),
        );
        assert_eq!(ci.method.as_deref(), Some("welch_t"));
        assert_eq!(ci.df, Some(4.0));
        assert_eq!(ci.delta_signed, Some(3.0));
        assert_eq!(ci.ci90, Some([1.2594, 4.7406]));
        assert_eq!(ci.verdict, "SIGNIFICANT_GAIN");
        assert!(ci.has_confidence);
    }

    // The same numbers on a scorer where lower is better: the sign flips and it is a harm.
    #[test]
    fn ci90_lower_is_better_flips_the_sign() {
        let c = runs("c", &[100, 100, 100]);
        let t = runs("t", &[100, 100, 100]);
        let ci = compute_ci90(
            "lower",
            &scored(&c, &[1.0, 2.0, 3.0]),
            &scored(&t, &[4.0, 5.0, 6.0]),
        );
        assert_eq!(ci.delta_signed, Some(-3.0));
        assert_eq!(ci.ci90, Some([-4.7406, -1.2594]));
        assert_eq!(ci.verdict, "SIGNIFICANT_HARM");
        assert!(ci.has_confidence);
    }

    // Every treatment run names its control: differences 1, 2, 0 have mean 1 and variance 1, so the
    // standard error is 1/sqrt(3), df is 2 (t = 2.92), and the interval 1 -/+ 1.6859 spans zero.
    #[test]
    fn ci90_paired_by_hand() {
        let c = runs("c", &[100, 100, 100]);
        let t = vec![
            run("t1", 100, 10.0, Some("c1")),
            run("t2", 100, 10.0, Some("c2")),
            run("t3", 100, 10.0, Some("c3")),
        ];
        let ci = compute_ci90(
            "higher",
            &scored(&c, &[1.0, 2.0, 3.0]),
            &scored(&t, &[2.0, 4.0, 3.0]),
        );
        assert_eq!(ci.method.as_deref(), Some("paired_t"));
        assert_eq!(ci.df, Some(2.0));
        assert_eq!(ci.delta_signed, Some(1.0));
        assert_eq!(ci.ci90, Some([-0.6859, 2.6859]));
        assert_eq!(ci.verdict, "NOISE");
        assert!(!ci.has_confidence);
    }

    // One treatment run names a control that is not in the set, so the whole comparison is unpaired.
    #[test]
    fn ci90_falls_back_to_welch_when_a_pair_is_missing() {
        let c = runs("c", &[100, 100, 100]);
        let t = vec![
            run("t1", 100, 10.0, Some("c1")),
            run("t2", 100, 10.0, Some("gone")),
            run("t3", 100, 10.0, Some("c3")),
        ];
        let ci = compute_ci90(
            "higher",
            &scored(&c, &[1.0, 2.0, 3.0]),
            &scored(&t, &[2.0, 4.0, 3.0]),
        );
        assert_eq!(ci.method.as_deref(), Some("welch_t"));
    }

    // No spread on either side: the interval is the single point, with pooled degrees of freedom.
    #[test]
    fn ci90_with_no_variance() {
        let c = runs("c", &[100, 100]);
        let t = runs("t", &[100, 100]);
        let ci = compute_ci90("higher", &scored(&c, &[1.0, 1.0]), &scored(&t, &[2.0, 2.0]));
        assert_eq!(ci.df, Some(2.0));
        assert_eq!(ci.ci90, Some([1.0, 1.0]));
        assert_eq!(ci.verdict, "SIGNIFICANT_GAIN");

        let same = compute_ci90("higher", &scored(&c, &[1.0, 1.0]), &scored(&t, &[1.0, 1.0]));
        assert_eq!(same.ci90, Some([0.0, 0.0]));
        assert_eq!(same.verdict, "NOISE");
    }

    #[test]
    fn token_ratio_is_mean_treatment_tokens_over_mean_control_tokens() {
        let vals = [1.0, 2.0];
        let ratio = |c: &[i64], t: &[i64]| {
            let (c, t) = (runs("c", c), runs("t", t));
            compute_ci90("higher", &scored(&c, &vals), &scored(&t, &vals)).token_ratio
        };
        assert_eq!(ratio(&[100, 300], &[300, 500]), Some(2.0));
        assert_eq!(ratio(&[300, 300], &[100, 100]), Some(0.3333));
        // No control tokens recorded: the ratio is reported as 1, not a division by zero.
        assert_eq!(ratio(&[0, 0], &[300, 500]), Some(1.0));
        assert_eq!(ratio(&[100, 300], &[0, 0]), Some(0.0));
    }

    #[test]
    fn mean_agent_time_is_the_treatment_arm_only() {
        let c = vec![run("c1", 1, 100.0, None), run("c2", 1, 200.0, None)];
        let t = vec![run("t1", 1, 10.0, None), run("t2", 1, 15.0, None)];
        let ci = compute_ci90("higher", &scored(&c, &[1.0, 2.0]), &scored(&t, &[1.0, 2.0]));
        assert_eq!(ci.mean_agent_time_s, Some(12.5));
    }
}
