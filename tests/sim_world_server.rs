//! The ordinary server binary on a database file seeded from a rehearsal sim world (tests/support/sim_server.rs), driven
//! over MCP by signed-in callers: the scripted calls of two reviewed world-2 paths. An agent run on the same setup
//! starts from what this proves.
use std::path::Path;

use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_process.rs"]
mod sim_process;
#[path = "support/sim_server.rs"]
mod sim_server;
#[allow(dead_code)]
#[path = "support/sim_world.rs"]
mod sim_world;

use sim_process::Server;

fn world_2() -> Value {
    serde_json::from_str(include_str!("fixtures/spec/2-creating-a-benchmark-and-its-controls.json")).unwrap()
}

#[tokio::test]
async fn once_the_benchmark_owner_certifies_it_the_control_counts_in_the_certified_view_too() {
    let s = Server::start(&world_2()).await;
    let baseline = |q: &Value| q["baselines"].as_array().unwrap().iter().find(|b| b["benchmark_id"] == "frontier-spec-ab").unwrap().clone();
    let before = baseline(&s.call("rae", "get_research_question", json!({"question_id": "Q-SPEC"})).await);
    assert_eq!((&before["control_n"], &before["uncertified_controls"]), (&json!(4), &json!(["kim-ctrl-0"])), "{before}");

    let certified = s.call("rae", "certify_run", json!({"run_id": "kim-ctrl-0", "note": "read the harness config"})).await;
    assert_eq!(certified["certified_by"], "rae", "{certified}");

    let after = baseline(&s.call("rae", "get_research_question", json!({"question_id": "Q-SPEC", "certified_only": true})).await);
    assert_eq!(after["control_n"], 4, "{after}");
    let run = s.run("kim-ctrl-0").await;
    assert!(run.to_string().contains("read the harness config"), "{run}");
}

#[tokio::test]
async fn anyone_submits_a_control_run_and_it_starts_uncertified() {
    let s = Server::start(&world_2()).await;
    let outcomes: Vec<Value> = [
        ("vis_01_parse", "visible", "failed"),
        ("vis_02_lint", "visible", "passed"),
        ("hid_01_dag", "hidden", "failed"),
        ("hid_02_fmt", "hidden", "failed"),
        ("hid_03_r_before_h", "hidden", "passed"),
        ("hid_18_fr202_cycle", "hidden", "passed"),
    ]
    .iter()
    .map(|(item, split, status)| json!({"item_id": item, "split": split, "category": "spec", "status": status, "duration_ms": 1.5}))
    .collect();
    let submit = |run_id: &str, commit: &str| {
        json!({"run_id": run_id, "benchmark_id": "frontier-spec-ab", "model": "gemini-4-hydrogen-medium",
               "code_ref": {"repo": "kim/ctrl", "commit": commit}, "outcomes": outcomes})
    };
    let submitted = s.call("kim", "record_run", submit("kim-ctrl-1", "7d3a91e")).await;
    assert_eq!((&submitted["certification"], &submitted["control"]), (&json!("uncertified"), &json!(true)), "{submitted}");

    // The code check asks the stand-in for GitHub, which has only the fixture's commits.
    let refused = s.call("kim", "record_run", submit("kim-ctrl-2", "0000000")).await;
    assert_eq!(refused["ok"], false, "{refused}");

    // A write needs a signed-in caller.
    assert_eq!(s.post("record_run", submit("kim-ctrl-3", "7d3a91e"), None).await.status(), 401);
}

#[tokio::test]
async fn the_seeder_refuses_a_file_that_exists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    std::fs::write(&path, "someone's ledger").unwrap();
    let refused = sim_server::seed_file(&world_2(), Path::new(&path)).await.unwrap_err();
    assert!(refused.contains("already exists"), "{refused}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "someone's ledger");
}
