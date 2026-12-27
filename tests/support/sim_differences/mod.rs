//! Where the sim and the server disagree in the sim's unit cases (tests/sim_unit_cases.rs), a file per area of the tools so
//! that work on one area does not touch another's list.
//!
//! An entry is open work and says "to do, <area>: ...", or it stays and says why ("stays: ..."). Close an open one by
//! moving the server to the sim, then take the entry out: the test fails on an entry that no longer happens. A tool the
//! server does not have is one entry, at `tool`; when the tool exists, what is left of its cases shows place by place.
use crate::sim_world::DifferenceKind;

mod benchmarks;
mod build;
mod plan;
mod questions;
mod review;
mod runs;

/// The tool (or a case id without its number), where (`tool`, `result/...` or `state/...`, `*` is any one segment), the
/// kind of difference, and why it is listed.
pub type Entry = (&'static str, &'static str, DifferenceKind, &'static str);

/// How the reason of an entry that stays begins.
pub const STAYS: &str = "stays: ";

/// Every list with its area's name.
pub const AREAS: &[(&str, &[Entry])] = &[
    ("build", build::DIFFERENCES),
    ("review", review::DIFFERENCES),
    ("benchmarks", benchmarks::DIFFERENCES),
    ("questions", questions::DIFFERENCES),
    ("plan", plan::DIFFERENCES),
    ("runs", runs::DIFFERENCES),
];
