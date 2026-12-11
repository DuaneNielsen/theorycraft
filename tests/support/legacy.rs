//! A ledger file from before the port, shared by the suites that upgrade or copy one. Included by each test crate with
//! `#[path]`.
#![allow(dead_code)]

use std::path::Path;

use serde_json::json;

/// Seeds a ledger file with today's server code and makes it a file from before the port: the standalone server then
/// kept no migration journal and no one-time backfill keys (the framework's start ran those). Then opens it through
/// the framework's app database handle.
pub async fn seed_legacy_ledger(path: &Path) {
    use emcp_ledger::db::LedgerDb;
    use emcp_ledger::scorers::ScorerEngine;
    use emcp_ledger::service::LedgerService;
    use std::sync::Arc;
    let svc = LedgerService::new(Arc::new(LedgerDb::open(path).unwrap()), Arc::new(ScorerEngine::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers"))));
    let b = json!({"benchmark_id": "bm-live", "type": "spec_fidelity", "version": "v1", "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"});
    svc.create_benchmark(serde_json::from_value(b).unwrap()).await.unwrap();
    let t = svc.create_theory(serde_json::from_value(json!({"name": "live theory"})).unwrap()).await.unwrap();
    assert_eq!(t["theory_id"], "TH-001");
    for i in 0..2 {
        let r = json!({"run_id": format!("live-{i}"), "benchmark_id": "bm-live", "arm": "CONTROL", "model": "gemini-x", "status": "ok",
            "outcomes": [{"item_id": "a", "status": "passed"}, {"item_id": "b", "status": "failed"}]});
        svc.record_run(serde_json::from_value(r).unwrap()).unwrap();
    }
    drop(svc);
    rusqlite::Connection::open(path).unwrap().execute_batch("DROP TABLE emcp_migrations; DROP TABLE ledger_migrations;").unwrap();
}

