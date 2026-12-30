//! Differences in runs, gates, submitted theories, a question's paper dump, whoami and health.
use super::Entry;
use crate::sim_world::DifferenceKind::{Differs, OnlyActual, OnlyExpected};

pub const DIFFERENCES: &[Entry] = &[
    ("whoami", "result/session", OnlyExpected, "stays: the test server keeps no MCP sessions; the sim names the client"),
    ("whoami", "result/issuer", Differs, "stays: the test's own issuer has another address"),
];
