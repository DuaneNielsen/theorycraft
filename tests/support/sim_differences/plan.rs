//! Differences in a question's experiment plan.
use super::Entry;
use crate::sim_world::DifferenceKind::{Differs, OnlyActual};

pub const DIFFERENCES: &[Entry] = &[
    ("amend_experiment_plan", "state/plans/*/updated_at", Differs, "stays: the server stamps when the plan last changed; the sim leaves the time of its seed"),
    ("complete_experiment_step", "state/plans/*/updated_at", Differs, "stays: the server stamps when the plan last changed; the sim leaves the time of its seed"),
    ("complete_experiment_step", "state/plans/*/nodes/*/spec/outcome", OnlyActual, "stays: the server repeats the outcome in the step's spec"),
    ("complete_experiment_step", "state/plans/*/nodes/*/spec/band_ok", OnlyActual, "stays: the server also notes in the step's spec that the calibration is inside the band"),
];
