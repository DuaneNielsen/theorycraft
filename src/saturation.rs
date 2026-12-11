//! Attainable score in the official scorer's units for a single advice cell.
use std::collections::{BTreeMap, HashMap};

use crate::models::{CachedScore, ItemPrior, RunWithOutcomes};

#[derive(Default)]
pub(crate) struct CellOutcomes {
    cases: BTreeMap<String, bool>,
    // These scorers are calibrated separately for each model in a family.
    bit_priors: Vec<BTreeMap<String, ItemPrior>>,
    log_floors: Vec<f64>,
    // A suite with a hidden split is scored on that split only (jeffreys_net_bits), so the ceiling is too.
    hidden_only: bool,
}

impl CellOutcomes {
    pub fn observe_batch(
        &mut self,
        scorer: &str,
        runs: &[RunWithOutcomes],
        scores: &HashMap<String, CachedScore>,
        priors: BTreeMap<String, ItemPrior>,
    ) {
        let mut floor = None;
        let hidden_suite = scorer == "jeffreys_net_bits"
            && runs.iter().any(|r| r.outcomes.iter().any(|o| o.split == "hidden"));
        self.hidden_only |= hidden_suite;
        for run in runs {
            let Some(score) = scores.get(&run.run.run_id) else {
                continue;
            };
            match scorer {
                "log_gap_score" if score.details["mode"] == "pass_rate" => {
                    floor = score.details["noise_floor_f"].as_f64();
                }
                "overall_pass_rate" | "oracle_pass_rate" | "hidden_s_test"
                | "jeffreys_net_bits" => {}
                _ => continue,
            }
            for o in &run.outcomes {
                if scorer == "hidden_s_test" && o.split != "hidden"
                    || scorer == "jeffreys_net_bits"
                        && (!priors.contains_key(&o.item_id) || hidden_suite && o.split != "hidden")
                {
                    continue;
                }
                *self.cases.entry(o.item_id.clone()).or_default() |= o.status == "passed";
            }
        }
        if scorer == "jeffreys_net_bits" {
            self.bit_priors.push(priors);
        }
        if let Some(f) = floor {
            self.log_floors.push(f);
        }
    }

    pub fn ceiling(&self, scorer: &str) -> Option<f64> {
        let rate = if self.cases.is_empty() {
            1.0
        } else {
            self.cases.values().filter(|&&passed| passed).count() as f64 / self.cases.len() as f64
        };
        match scorer {
            "overall_pass_rate" | "oracle_pass_rate" | "hidden_s_test" => Some(rate),
            "lit_discovery_eval" => Some(1.0),
            // For a pass-rate input apply the plugin's log-gap transform to the attainable rate.
            // A numeric log-gap input can reach one and has no pass/fail cases.
            "log_gap_score" => Some(
                self.log_floors
                    .iter()
                    .map(|&f| ((1.0 + f) / (1.0 - rate + f)).ln() / ((1.0 + f) / f).ln())
                    .reduce(f64::max)
                    .unwrap_or(1.0),
            ),
            "jeffreys_net_bits" => self
                .bit_priors
                .iter()
                .map(|priors| {
                    priors
                        .values()
                        .filter(|p| !self.hidden_only || self.cases.contains_key(&p.item_id))
                        .map(|p| {
                            if self.cases.get(&p.item_id) == Some(&true) {
                                p.pass_bits
                            } else {
                                p.fail_bits
                            }
                        })
                        .sum::<f64>()
                })
                .reduce(f64::max),
            // Best raw value for a lower-is-better bits-per-base score.
            "bpb_weighted_eval" => Some(0.0),
            // Raw speedup is unbounded. External plugins need a known bound to infer saturation.
            _ => None,
        }
    }
}
