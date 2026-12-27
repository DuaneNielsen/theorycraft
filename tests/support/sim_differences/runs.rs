//! Differences in runs, gates, submitted theories, a question's paper dump, whoami and health.
use super::Entry;
use crate::sim_world::DifferenceKind::{Differs, OnlyActual, OnlyExpected};

pub const DIFFERENCES: &[Entry] = &[
    ("append_run_outcomes", "state/runs/*/outcomes/*/category", OnlyActual, "stays: the server gives an outcome without a category an empty one"),
    ("record_run", "state/runs/*/outcomes/*/category", OnlyActual, "stays: the server gives an outcome without a category an empty one"),
    ("report_run_progress", "result/last_update", Differs, "stays: the server gives the instant (ISO-8601, UTC); the sim's own clock has only hours and minutes"),
    ("submit_theory", "state/theories/*/hypothesis", OnlyActual, "stays: the server keeps the hypothesis; the sim drops it"),
    ("whoami", "result/session", OnlyExpected, "stays: the test server keeps no MCP sessions; the sim names the client"),
    ("whoami", "result/issuer", Differs, "stays: the test's own issuer has another address"),
];
