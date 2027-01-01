//! Differences in benchmark builds: starting one, its task, the write-up, the owner's questions, evidence and waivers.
use super::Entry;
use crate::sim_world::DifferenceKind::Differs;

pub const DIFFERENCES: &[Entry] = &[
    ("read_benchmark_build-b3b66f8c", "result/pilot_model_choice/at", Differs, "stays: the sim's clock has no date for what happens while the user is away"),
    ("read_benchmark_build-b3b66f8c", "result/task/what_you_need_to_know", Differs, "stays: the text says when the owner chose the pilot model, see pilot_model_choice/at"),
];
