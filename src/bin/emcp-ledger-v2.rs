//! The Theorycraft server: the ledger on Efficient MCP (src/v2).
//!
//! `emcp-ledger-v2 parity-check --a <ledger> --b <ledger>` compares what two ledgers serve (src/parity.rs,
//! docs/postgres.md); `emcp-ledger-v2 backfill-run-code --config <yaml> --csv <file> [--apply]` sets the code of
//! existing runs from a mapping file (src/backfill_run_code.rs, docs/submitting-runs.md); every other invocation is the framework's server CLI.
fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("parity-check") {
        return emcp_ledger::parity::cli(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("backfill-run-code") {
        return emcp_ledger::backfill_run_code::cli(&args[1..]);
    }
    emcp::run(emcp_ledger::v2::build_app())
}
