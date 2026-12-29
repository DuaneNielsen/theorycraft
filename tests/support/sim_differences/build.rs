//! Differences in benchmark builds: starting one, its task, the write-up, the owner's questions, evidence and waivers.
use super::Entry;
use crate::sim_world::DifferenceKind::Differs;

pub const DIFFERENCES: &[Entry] = &[
    ("ask_build_question", "result/question/at", Differs, "stays: the server gives the instant (ISO-8601, UTC); the sim's own clock has only hours and minutes"),
    ("read_benchmark_build", "result/question/at", Differs, "stays: the server gives the instant (ISO-8601, UTC); the sim's own clock has only hours and minutes"),
    ("read_benchmark_build", "result/question/answer/at", Differs, "stays: the server gives the instant (ISO-8601, UTC); the sim's own clock has only hours and minutes"),
];
