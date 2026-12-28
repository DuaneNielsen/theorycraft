//! The ordinary server binary as a child process on a database file seeded from a rehearsal sim world (sim_server.rs),
//! with an MCP client for signed-in callers. The including crate also declares `backend`, `issuer`, `sim_server` and
//! `sim_world`.
#![allow(dead_code)]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::issuer::Issuer;
use crate::sim_server;

/// The server process, on its own seeded file.
pub struct Server {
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
    pub async fn start(fixture: &Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("ledger.sqlite");
        sim_server::seed_file(fixture, &db_file).await.unwrap();
        let issuer = sim_server::outside_world(fixture, tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()).await;
        let config = dir.path().join("server.yaml");
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        std::fs::write(&config, sim_server::server_config(&db_file, "127.0.0.1:0", &issuer.url, &root)).unwrap();
        let log = std::fs::File::create(dir.path().join("server.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_emcp-ledger-v2"))
            .arg("--config")
            .arg(&config)
            .current_dir(dir.path())
            // the questions' Forgejo: the stand-in, never the real one
            .env("THEORYCRAFT_FORGEJO_URL", &issuer.url)
            .env_remove("THEORYCRAFT_FORGEJO_TOKEN")
            .env_remove("THEORYCRAFT_FORGEJO_ADMIN_TOKEN")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut server = Self { child, base: String::new(), issuer, dir };
        server.wait_ready().await;
        server
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("server.log")).unwrap_or_default()
    }

    /// Waits for the server's own "ready" log line and takes its address from it: the server picks the port, so servers
    /// started at the same time cannot be given one port, nor one be taken for another.
    async fn wait_ready(&mut self) {
        for _ in 0..3000 {
            let addr = self.log().lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find_map(|l| {
                (l["fields"]["event"] == json!("ready")).then(|| l["fields"]["addr"].as_str().unwrap().to_string())
            });
            if let Some(addr) = addr {
                self.base = format!("http://{addr}");
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the server exited with {status}:\n{}", self.log());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server was not ready in 30 s:\n{}", self.log());
    }

    /// The ledger file the server runs on.
    pub fn db_file(&self) -> PathBuf {
        self.dir.path().join("ledger.sqlite")
    }

    /// The server's address with a path.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub fn token(&self, subject: &str) -> String {
        sim_server::token(&self.issuer, subject, 30 * 24 * 3600)
    }

    /// A token for `subject` issued to the OAuth client `client`.
    pub fn token_of(&self, subject: &str, client: &str) -> String {
        self.issuer.token_with(subject, json!({"azp": client}))
    }

    pub async fn post(&self, tool: &str, args: Value, token: Option<&str>) -> reqwest::Response {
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

    /// The names of the server's MCP tools.
    pub async fn tools(&self) -> std::collections::BTreeSet<String> {
        self.tool_list().await.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    /// The server's answer to tools/list.
    pub async fn tool_list(&self) -> Vec<Value> {
        let response = reqwest::Client::new()
            .post(format!("{}/mcp", self.base))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
            .send()
            .await
            .unwrap();
        let message = message_of(&response.text().await.unwrap());
        assert!(message["result"].get("nextCursor").is_none_or(Value::is_null), "the tool list has more pages");
        message["result"]["tools"].as_array().unwrap_or_else(|| panic!("tools/list: {message}")).clone()
    }

    /// A tool's JSON answer to a caller signed in as `subject`.
    pub async fn call(&self, subject: &str, tool: &str, args: Value) -> Value {
        self.ask(Some(subject), tool, args).await.unwrap_or_else(|e| panic!("{tool}: {e}\n{}", self.log()))
    }

    /// A tool's JSON answer to `subject` (none: a caller who is not signed in), or the text of its error.
    pub async fn ask(&self, subject: Option<&str>, tool: &str, args: Value) -> Result<Value, String> {
        let token = subject.map(|s| self.token(s));
        let response = self.post(tool, args, token.as_deref()).await;
        let status = response.status();
        let body = response.text().await.unwrap();
        if !status.is_success() {
            return Err(format!("{status}: {body}"));
        }
        let message = message_of(&body);
        let text = message["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{tool}: {message}"));
        if message["result"]["isError"] == json!(true) {
            return Err(text.to_string());
        }
        Ok(serde_json::from_str(text).unwrap_or_else(|e| panic!("{tool}: {e}: {text}")))
    }

    pub async fn run(&self, run_id: &str) -> Value {
        reqwest::get(format!("{}/api/v1/runs/{run_id}", self.base)).await.unwrap().json().await.unwrap()
    }
}

/// The JSON-RPC message of an MCP answer: one JSON body, or a stream whose last data line is the message.
fn message_of(body: &str) -> Value {
    let message = body.lines().rev().find_map(|l| l.strip_prefix("data:")).unwrap_or(body);
    serde_json::from_str(message).unwrap_or_else(|e| panic!("{e}: {body}"))
}
