//! Theorycraft on EMCP framework-v2 (the port; see src/v2). The standalone `emcp-ledger` binary stays until cutover.
//!
//! `emcp-ledger-v2 parity-check --a <ledger> --b <ledger>` compares what two ledgers serve (src/parity.rs,
//! docs/postgres.md); every other invocation is the framework's server CLI.
fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("parity-check") {
        return emcp_ledger::parity::cli(&args[1..]);
    }
    emcp::run(emcp_ledger::v2::build_app())
}
