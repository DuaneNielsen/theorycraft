//! The ordinary server binary on a database file seeded from a rehearsal sim world (tests/support/sim_server.rs), driven
//! over MCP by signed-in callers: the scripted calls of two reviewed world-2 paths. An agent run on the same setup
//! starts from what this proves.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

#[path = "support/backend.rs"]
mod backend;
#[path = "support/issuer.rs"]
mod issuer;
#[path = "support/sim_server.rs"]
mod sim_server;
#[allow(dead_code)]
#[path = "support/sim_world.rs"]
mod sim_world;

use issuer::Issuer;

fn world_2() -> Value {
    serde_json::from_str(include_str!("fixtures/spec/2-creating-a-benchmark-and-its-controls.json")).unwrap()
}

/// The server process, on its own seeded file.
struct Server {
    child: Child,
    base: String,
    issuer: Issuer,
    dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start() -> Self {
        let fixture = world_2();
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("ledger.sqlite");
        sim_server::seed_file(&fixture, &db_file).await.unwrap();
        let issuer = sim_server::outside_world(&fixture, tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()).await;
        let bind = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let config = dir.path().join("server.yaml");
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        std::fs::write(&config, sim_server::server_config(&db_file, &bind, &issuer.url, &root)).unwrap();
        let log = std::fs::File::create(dir.path().join("server.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_emcp-ledger-v2"))
            .arg("--config")
            .arg(&config)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut server = Self { child, base: format!("http://{bind}"), issuer, dir };
        server.wait_ready().await;
        server
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("server.log")).unwrap_or_default()
    }

    async fn wait_ready(&mut self) {
        for _ in 0..300 {
            if let Ok(r) = reqwest::get(format!("{}/_emcp/health", self.base)).await {
                if r.status().is_success() {
                    return;
                }
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the server exited with {status}:\n{}", self.log());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the server was not ready in 30 s:\n{}", self.log());
    }

    fn token(&self, subject: &str) -> String {
        sim_server::token(&self.issuer, subject, 30 * 24 * 3600)
    }

    async fn post(&self, tool: &str, args: Value, token: Option<&str>) -> reqwest::Response {
        let mut request = reqwest::Client::new()
            .post(format!("{}/mcp", self.base))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
        if let Some(t) = token {
            request = request.bearer_auth(t);
        }
        request.send().await.unwrap()
    }

    /// A tool's JSON answer to a caller signed in as `subject`.
    async fn call(&self, subject: &str, tool: &str, args: Value) -> Value {
        let response = self.post(tool, args, Some(&self.token(subject))).await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{tool}: {status} {body}\n{}", self.log());
        // one JSON body, or a stream whose last data line is the answer
        let message = body.lines().rev().find_map(|l| l.strip_prefix("data:")).unwrap_or(&body);
        let message: Value = serde_json::from_str(message).unwrap_or_else(|e| panic!("{tool}: {e}: {body}"));
        let text = message["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{tool}: {message}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("{tool}: {e}: {text}"))
    }

    async fn run(&self, run_id: &str) -> Value {
        reqwest::get(format!("{}/api/v1/runs/{run_id}", self.base)).await.unwrap().json().await.unwrap()
    }
}

#[tokio::test]
async fn once_the_benchmark_owner_certifies_it_the_control_counts_in_the_certified_view_too() {
    let s = Server::start().await;
    let board = json!({"question_id": "Q-SPEC", "benchmark_id": "frontier-spec-ab"});
    let before = s.call("rae", "question_leaderboard", board.clone()).await;
    assert_eq!((&before["control_n"], &before["uncertified_controls"]), (&json!(4), &json!(["kim-ctrl-0"])), "{before}");

    let certified = s.call("rae", "certify_run", json!({"run_id": "kim-ctrl-0", "note": "read the harness config"})).await;
    assert_eq!(certified["certified_by"], "rae", "{certified}");

    let mut certified_only = board;
    certified_only["certified_only"] = json!(true);
    let after = s.call("rae", "question_leaderboard", certified_only).await;
    assert_eq!(after["control_n"], 4, "{after}");
    let run = s.run("kim-ctrl-0").await;
    assert!(run.to_string().contains("read the harness config"), "{run}");
}

#[tokio::test]
async fn anyone_submits_a_control_run_and_it_starts_uncertified() {
    let s = Server::start().await;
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
        json!({"run_id": run_id, "control": true, "benchmark_id": "frontier-spec-ab", "model": "gemini-4-hydrogen-medium",
               "code_ref": {"repo": "kim/ctrl", "commit": commit}, "outcomes": outcomes})
    };
    let submitted = s.call("kim", "submit_run", submit("kim-ctrl-1", "c0ffee")).await;
    assert_eq!((&submitted["certification"], &submitted["control"]), (&json!("uncertified"), &json!(true)), "{submitted}");

    // The code check asks the stand-in for GitHub, which has only the fixture's commits.
    let refused = s.call("kim", "submit_run", submit("kim-ctrl-2", "0000000")).await;
    assert_eq!(refused["ok"], false, "{refused}");

    // A write needs a signed-in caller.
    assert_eq!(s.post("submit_run", submit("kim-ctrl-3", "c0ffee"), None).await.status(), 401);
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
