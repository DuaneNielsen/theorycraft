//! Differences in benchmarks and scorers.
use super::Entry;
use crate::sim_world::DifferenceKind::{Differs, OnlyActual};

const HIDDEN_ONLY: &str = "stays: scoring: jeffreys_net_bits scores the hidden items only, the sim every item; the change against the control and its interval agree";
const LOG_GAP: &str = "stays: scoring: the server registers log_gap_score on every compatible benchmark";
const FROM_PLUGIN: &str = "stays: the server describes a scorer from its plugin; the sim has its own sentence, or repeats the id";
const REPO_ALONE: &str = "stays: harmless extra: these benchmarks name their repo and no commit, and the server says so; create_benchmark answers the same way in both";

pub const DIFFERENCES: &[Entry] = &[
    ("create_benchmark", "state/benchmarks/*/scorers/*/description", Differs, FROM_PLUGIN),
    ("create_benchmark", "state/benchmarks/*/scorers/log_gap_score", OnlyActual, LOG_GAP),
    ("get_benchmark", "result/baseline/*/cv_pct", Differs, HIDDEN_ONLY),
    ("get_benchmark", "result/baseline/*/mean", Differs, HIDDEN_ONLY),
    ("get_benchmark", "result/code_ref", OnlyActual, REPO_ALONE),
    ("get_benchmark", "result/other_scorers/*/what_it_does", Differs, FROM_PLUGIN),
    ("get_benchmark", "result/other_scorers/log_gap_score", OnlyActual, LOG_GAP),
    ("get_benchmark", "result/scorers/log_gap_score", OnlyActual, LOG_GAP),
    ("get_benchmark", "result/theories/*/control_mean", Differs, HIDDEN_ONLY),
    ("get_benchmark", "result/theories/*/treatment_mean", Differs, HIDDEN_ONLY),
    ("list_scorers", "result/scorers/*/explanation", Differs, FROM_PLUGIN),
    ("list_scorers", "result/scorers/log_gap_score", OnlyActual, LOG_GAP),
    ("register_scorer", "result/scorers/log_gap_score", OnlyActual, LOG_GAP),
    ("update_benchmark", "result/code_ref", OnlyActual, REPO_ALONE),
    ("update_benchmark", "result/control_mean", Differs, HIDDEN_ONLY),
    ("update_benchmark", "result/rankings/*/control_mean", Differs, HIDDEN_ONLY),
    ("update_benchmark", "result/rankings/*/treatment_mean", Differs, HIDDEN_ONLY),
    ("update_benchmark", "state/benchmarks/*/scorers/jeffreys_net_bits/description", Differs, FROM_PLUGIN),
];
