use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use emcp_ledger::db::LedgerDb;
use emcp_ledger::scorers::ScorerEngine;
use emcp_ledger::service::LedgerService;
use futures::StreamExt;

#[path = "support/backend.rs"]
mod backend;
use reqwest::Client;
use serde_json::{json, Value};

struct TestServer {
    base_url: String,
    service: Arc<LedgerService>,
    client: Client,
    _server: emcp_testkit::TestServer,
}

static WARNINGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

async fn start_server() -> TestServer {
    use tracing_subscriber::fmt::MakeWriter;

    // Install once before any test server can emit a rollout warning.
    static INSTALL_CAPTURE: Once = Once::new();
    INSTALL_CAPTURE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(|| WARNINGS.make_writer())
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("install integration warning capture");
    });

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let yaml = format!(
        "server: {{mcp: {{session_mode: stateless}}}}\napp: {{scorers_dir: \"{}\", ui_dir: \"{}\", require_run_question: false}}\n",
        root.join("scorers").display(),
        root.join("ui").display()
    );
    backend::select_testkit_backend();
    let shared = emcp_ledger::v2::Shared::default();
    let server = emcp_testkit::TestServer::start(emcp_ledger::v2::build_app_with(shared.clone()), emcp_testkit::TestConfig::default().yaml(&yaml)).await;
    // The server's ledger and scorer engine, without the validity rules: the service-level reads and fixtures here
    // exercise the ledger's arithmetic; the wire suite and the HTTP reads below cover the rules as served.
    let started = shared.svc().expect("the ledger is started");
    let service = Arc::new(LedgerService::new(started.db.clone(), started.scorers.clone()));
    let base_url = server.mcp_url.trim_end_matches("/mcp").to_string();
    let client = Client::new();

    TestServer { base_url, service, client, _server: server }
}

/// A theory body with its owner question unless it names one: Q1, which the fixtures never register, so every benchmark
/// stays relevant to the theory.
fn theory(mut body: Value) -> Value {
    if body.get("owner_question_id").is_none() {
        body["owner_question_id"] = json!("Q1");
    }
    body
}

/// A semantic refusal: a normal 200 result {ok:false, applied:false, code, reason}. Returns the body.
async fn refused(resp: reqwest::Response) -> Value {
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    assert_eq!((status, &body["ok"], &body["applied"]), (200, &json!(false), &json!(false)), "expected a refusal: {body}");
    body
}

/// `refused` for a (status, body) pair.
#[track_caller]
fn assert_refused(st: u16, body: &Value) {
    assert_eq!((st, &body["ok"], &body["applied"]), (200, &json!(false), &json!(false)), "expected a refusal: {body}");
}

fn outcome(item_id: &str, split: &str, category: &str, status: &str, err: Option<&str>) -> Value {
    json!({
        "item_id": item_id,
        "split": split,
        "category": category,
        "status": status,
        "duration_ms": 1.5,
        "error": err,
    })
}

fn dna_outcomes(bpb_a: f64, bpb_b: f64) -> Value {
    json!([
        { "item_id": "ecoli_k12.fa", "split": "eval", "category": "bacteria", "status": "passed", "numeric_value": bpb_a, "weight": 900000.0 },
        { "item_id": "human_chr22_slice.fa", "split": "eval", "category": "eukaryote", "status": "passed", "numeric_value": bpb_b, "weight": 819534.0 }
    ])
}

async fn seed_wave10_world(srv: &TestServer) {
    let c = &srv.client;
    let b = &srv.base_url;

    // 1. Benchmarks
    for payload in [
        json!({
            "benchmark_id": "frontier-spec-ab",
            "type": "spec_fidelity",
            "version": "v1",
            "status": "active",
            "reason": "Reference 50/50; zero spec bugs.",
            "official_scorer": "overall_pass_rate",
            "official_scorer_direction": "higher"
        }),
        json!({
            "benchmark_id": "lossy-dna",
            "type": "continuous_opt",
            "version": "v1",
            "status": "active",
            "reason": "8/8 valid on held-out NCBI RefSeq DNA; 1.6% CV.",
            "official_scorer": "bpb_weighted_eval",
            "official_scorer_direction": "lower"
        }),
        json!({
            "benchmark_id": "promql",
            "type": "oracle_conformance",
            "version": "v1",
            "status": "active",
            "reason": "739 Prometheus cases (v1 spec has unverified 3/3 failure wall).",
            "official_scorer": "oracle_pass_rate",
            "official_scorer_direction": "higher"
        }),
    ] {
        let resp = c
            .post(format!("{b}/api/v1/benchmarks"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
    }

    // 2. Theories
    for (tid, name, status) in [
        ("TH-093", "Typed Schema + Invariants TOML", "testing"),
        ("TH-094", "Visible Unit Tests Only", "testing"),
        ("TH-097", "Clean-Slate Distilled Restart w/ Public argmin", "testing"),
        ("TH-098", "Profile-Guided Iterative Search", "testing"),
        ("TH-104", "Readable Rehearsal Simulation Code (.sim.js)", "testing"),
    ] {
        let resp = c
            .post(format!("{b}/api/v1/theories"))
            .json(&theory(json!({ "theory_id": tid, "name": name, "status": status })))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
    }

    // 3. frontier-spec-ab runs
    let fs_ctrl1 = json!([
        outcome("vis_01_parse", "visible", "parser", "passed", None),
        outcome("vis_02_lint", "visible", "linter", "passed", None),
        outcome("hid_01_dag", "hidden", "graph", "passed", None),
        outcome("hid_02_fmt", "hidden", "fmt", "passed", None),
        outcome("hid_03_r_before_h", "hidden", "parser", "failed", Some("Expected R before H to parse; threw SyntaxError")),
        outcome("hid_18_fr202_cycle", "hidden", "linter", "failed", Some("Expected FR202 diagnostic; leaked missing_t")),
    ]);
    let fs_ctrl2 = json!([
        outcome("vis_01_parse", "visible", "parser", "passed", None),
        outcome("vis_02_lint", "visible", "linter", "passed", None),
        outcome("hid_01_dag", "hidden", "graph", "passed", None),
        outcome("hid_02_fmt", "hidden", "fmt", "failed", Some("Empty column padding mismatch")),
        outcome("hid_03_r_before_h", "hidden", "parser", "failed", Some("Expected R before H to parse; threw SyntaxError")),
        outcome("hid_18_fr202_cycle", "hidden", "linter", "failed", Some("Expected FR202 diagnostic; leaked missing_t")),
    ]);
    let fs_ctrl3 = fs_ctrl1.clone();

    let fs_th093 = json!([
        outcome("vis_01_parse", "visible", "parser", "passed", None),
        outcome("vis_02_lint", "visible", "linter", "passed", None),
        outcome("hid_01_dag", "hidden", "graph", "passed", None),
        outcome("hid_02_fmt", "hidden", "fmt", "passed", None),
        outcome("hid_03_r_before_h", "hidden", "parser", "passed", None),
        outcome("hid_18_fr202_cycle", "hidden", "linter", "passed", None),
    ]);
    let fs_th104 = json!([
        outcome("vis_01_parse", "visible", "parser", "passed", None),
        outcome("vis_02_lint", "visible", "linter", "passed", None),
        outcome("hid_01_dag", "hidden", "graph", "passed", None),
        outcome("hid_02_fmt", "hidden", "fmt", "failed", Some("Minor trailing space in fmt")),
        outcome("hid_03_r_before_h", "hidden", "parser", "passed", None),
        outcome("hid_18_fr202_cycle", "hidden", "linter", "passed", None),
    ]);
    let fs_th094 = json!([
        outcome("vis_01_parse", "visible", "parser", "passed", None),
        outcome("vis_02_lint", "visible", "linter", "passed", None),
        outcome("hid_01_dag", "hidden", "graph", "failed", Some("Cycle BFS infinite loop")),
        outcome("hid_02_fmt", "hidden", "fmt", "failed", Some("Not implemented")),
        outcome("hid_03_r_before_h", "hidden", "parser", "failed", Some("Not implemented")),
        outcome("hid_18_fr202_cycle", "hidden", "linter", "failed", Some("Not implemented")),
    ]);

    let pql_outcomes = json!([
        outcome("pql_rate_5m", "eval", "rate", "passed", None),
        outcome("pql_sum_by", "eval", "agg", "passed", None),
        outcome("pql_last_over_time_1m", "eval", "over_time", "failed", Some("Expected __name__ preserved; spec.md L180 said drop __name__")),
        outcome("pql_count_over_time_1h", "eval", "over_time", "failed", Some("1h range window mismatch vs Prometheus v3.13.5")),
    ]);

    let runs = vec![
        // frontier-spec-ab
        json!({ "run_id": "fs-ctrl-s1", "benchmark_id": "frontier-spec-ab", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 90263, "agent_time_s": 146.5, "outcomes": fs_ctrl1 }),
        json!({ "run_id": "fs-ctrl-s2", "benchmark_id": "frontier-spec-ab", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 104624, "agent_time_s": 169.4, "outcomes": fs_ctrl2 }),
        json!({ "run_id": "fs-ctrl-s3", "benchmark_id": "frontier-spec-ab", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 88520, "agent_time_s": 150.3, "outcomes": fs_ctrl3 }),
        json!({ "run_id": "fs-th093-s1", "benchmark_id": "frontier-spec-ab", "arm": "TH-093", "theory_id": "TH-093", "model": "gemini-4-hydrogen-medium", "tokens": 138666, "agent_time_s": 150.4, "outcomes": fs_th093 }),
        json!({ "run_id": "fs-th093-s2", "benchmark_id": "frontier-spec-ab", "arm": "TH-093", "theory_id": "TH-093", "model": "gemini-4-hydrogen-medium", "tokens": 95510, "agent_time_s": 155.3, "outcomes": fs_th093 }),
        json!({ "run_id": "fs-th093-s3", "benchmark_id": "frontier-spec-ab", "arm": "TH-093", "theory_id": "TH-093", "model": "gemini-4-hydrogen-medium", "tokens": 83531, "agent_time_s": 138.9, "outcomes": fs_th093 }),
        json!({ "run_id": "fs-th104-s1", "benchmark_id": "frontier-spec-ab", "arm": "TH-104", "theory_id": "TH-104", "model": "gemini-4-hydrogen-medium", "tokens": 104000, "agent_time_s": 152.0, "outcomes": fs_th104 }),
        json!({ "run_id": "fs-th104-s2", "benchmark_id": "frontier-spec-ab", "arm": "TH-104", "theory_id": "TH-104", "model": "gemini-4-hydrogen-medium", "tokens": 108500, "agent_time_s": 158.0, "outcomes": fs_th093 }),
        json!({ "run_id": "fs-th104-s3", "benchmark_id": "frontier-spec-ab", "arm": "TH-104", "theory_id": "TH-104", "model": "gemini-4-hydrogen-medium", "tokens": 102000, "agent_time_s": 149.0, "outcomes": fs_th104 }),
        json!({ "run_id": "fs-th094-s1", "benchmark_id": "frontier-spec-ab", "arm": "TH-094", "theory_id": "TH-094", "model": "gemini-4-hydrogen-medium", "tokens": 55030, "agent_time_s": 74.3, "outcomes": fs_th094 }),
        json!({ "run_id": "fs-th094-s2", "benchmark_id": "frontier-spec-ab", "arm": "TH-094", "theory_id": "TH-094", "model": "gemini-4-hydrogen-medium", "tokens": 63737, "agent_time_s": 92.2, "outcomes": fs_th094 }),
        json!({ "run_id": "fs-th094-s3", "benchmark_id": "frontier-spec-ab", "arm": "TH-094", "theory_id": "TH-094", "model": "gemini-4-hydrogen-medium", "tokens": 63467, "agent_time_s": 89.1, "outcomes": fs_th094 }),
        // lossy-dna
        json!({ "run_id": "dna-ctrl-s1", "benchmark_id": "lossy-dna", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 280000, "agent_time_s": 600.0, "outcomes": dna_outcomes(1.41, 1.46) }),
        json!({ "run_id": "dna-ctrl-s2", "benchmark_id": "lossy-dna", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 168787, "agent_time_s": 601.2, "outcomes": dna_outcomes(1.42, 1.47) }),
        json!({ "run_id": "dna-ctrl-s3", "benchmark_id": "lossy-dna", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 351636, "agent_time_s": 601.2, "outcomes": dna_outcomes(1.40, 1.45) }),
        json!({ "run_id": "dna-neon-s1", "benchmark_id": "lossy-dna", "arm": "CONTROL", "model": "gemini-4-neon-medium", "tokens": 160111, "agent_time_s": 602.4, "outcomes": dna_outcomes(1.47, 1.51) }),
        json!({ "run_id": "dna-neon-s2", "benchmark_id": "lossy-dna", "arm": "CONTROL", "model": "gemini-4-neon-medium", "tokens": 178135, "agent_time_s": 601.2, "outcomes": dna_outcomes(1.41, 1.44) }),
        json!({ "run_id": "dna-neon-s3", "benchmark_id": "lossy-dna", "arm": "CONTROL", "model": "gemini-4-neon-medium", "tokens": 138999, "agent_time_s": 601.9, "outcomes": dna_outcomes(1.45, 1.48) }),
        json!({ "run_id": "dna-th097-s1", "benchmark_id": "lossy-dna", "arm": "TH-097", "theory_id": "TH-097", "model": "gemini-4-hydrogen-medium", "tokens": 510000, "agent_time_s": 980.0, "paired_control_run_id": "dna-ctrl-s1", "outcomes": dna_outcomes(1.31, 1.35) }),
        json!({ "run_id": "dna-th097-s2", "benchmark_id": "lossy-dna", "arm": "TH-097", "theory_id": "TH-097", "model": "gemini-4-hydrogen-medium", "tokens": 430000, "agent_time_s": 950.0, "paired_control_run_id": "dna-ctrl-s2", "outcomes": dna_outcomes(1.33, 1.37) }),
        json!({ "run_id": "dna-th097-s3", "benchmark_id": "lossy-dna", "arm": "TH-097", "theory_id": "TH-097", "model": "gemini-4-hydrogen-medium", "tokens": 580000, "agent_time_s": 1010.0, "paired_control_run_id": "dna-ctrl-s3", "outcomes": dna_outcomes(1.30, 1.36) }),
        // promql v1
        json!({ "run_id": "pql-ctrl-s1", "benchmark_id": "promql", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 180217, "agent_time_s": 362.9, "outcomes": pql_outcomes }),
        json!({ "run_id": "pql-ctrl-s2", "benchmark_id": "promql", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 181699, "agent_time_s": 397.1, "outcomes": pql_outcomes }),
        json!({ "run_id": "pql-ctrl-s3", "benchmark_id": "promql", "arm": "CONTROL", "model": "gemini-4-hydrogen-medium", "tokens": 181278, "agent_time_s": 402.5, "outcomes": pql_outcomes }),
        json!({ "run_id": "pql-th098-s1", "benchmark_id": "promql", "arm": "TH-098", "theory_id": "TH-098", "model": "gemini-4-hydrogen-medium", "tokens": 215000, "agent_time_s": 420.0, "outcomes": pql_outcomes }),
        json!({ "run_id": "pql-th098-s2", "benchmark_id": "promql", "arm": "TH-098", "theory_id": "TH-098", "model": "gemini-4-hydrogen-medium", "tokens": 212000, "agent_time_s": 415.0, "outcomes": pql_outcomes }),
        json!({ "run_id": "pql-th098-s3", "benchmark_id": "promql", "arm": "TH-098", "theory_id": "TH-098", "model": "gemini-4-hydrogen-medium", "tokens": 218000, "agent_time_s": 425.0, "outcomes": pql_outcomes }),
    ];

    for r in runs {
        let resp = c
            .post(format!("{b}/api/v1/runs"))
            .json(&r)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
    }
}

#[tokio::test]
async fn rest_runner_lifecycle_and_live_sse() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;

    // Health check
    let health: Value = c
        .get(format!("{b}/api/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["service"], "emcp-ledger");

    // Register benchmark
    let resp = c
        .post(format!("{b}/api/v1/benchmarks"))
        .json(&json!({
            "benchmark_id": "frontier-spec-ab",
            "type": "spec_fidelity",
            "version": "v1",
            "official_scorer": "overall_pass_rate",
            "official_scorer_direction": "higher"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);

    // Connect live SSE listener BEFORE starting the run
    let sse_resp = c
        .get(format!("{b}/api/v1/events?benchmark_id=frontier-spec-ab"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), 200);
    let mut sse_stream = sse_resp.bytes_stream();

    // Runner kicks off run with status=running
    let start_resp = c
        .post(format!("{b}/api/v1/runs"))
        .json(&json!({
            "run_id": "fs-th104-s4",
            "benchmark_id": "frontier-spec-ab",
            "arm": "TH-104",
            "theory_id": "TH-104",
            "model": "gemini-4-hydrogen-medium",
            "status": "running",
            "tokens": 0,
            "agent_time_s": 0.0,
            "outcomes": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), 201);
    let start_body: Value = start_resp.json().await.unwrap();
    assert_eq!(start_body["event_emitted"], "run.started");

    // Verify run.started arrived over SSE
    let chunk1 = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
        .await
        .expect("sse timeout waiting for run.started")
        .expect("sse stream ended")
        .expect("sse bytes");
    let ev1 = String::from_utf8_lossy(&chunk1);
    assert!(ev1.contains("event: run.started"), "got: {ev1}");
    assert!(ev1.contains("fs-th104-s4"), "got: {ev1}");

    // Stream chunk 1 of outcomes
    let app1: Value = c
        .post(format!("{b}/api/v1/runs/fs-th104-s4/outcomes"))
        .json(&json!({
            "outcomes": [
                outcome("vis_01_parse", "visible", "parser", "passed", None),
                outcome("hid_03_r_before_h", "hidden", "parser", "passed", None),
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(app1["appended"], 2);
    assert_eq!(app1["total_outcomes"], 2);

    // Stream chunk 2 of outcomes
    let app2: Value = c
        .post(format!("{b}/api/v1/runs/fs-th104-s4/outcomes"))
        .json(&json!({
            "outcomes": [
                outcome("hid_18_fr202_cycle", "hidden", "linter", "failed", Some("FR202 leaked missing_t")),
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(app2["appended"], 1);
    assert_eq!(app2["total_outcomes"], 3);

    // Complete run -> emits run.completed
    let comp: Value = c
        .patch(format!("{b}/api/v1/runs/fs-th104-s4/complete"))
        .json(&json!({
            "status": "ok",
            "tokens": 103000,
            "agent_time_s": 150.0
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(comp["status"], "ok");
    assert_eq!(comp["total_outcomes"], 3);
    assert_eq!(comp["event_emitted"], "run.completed");

    // Verify run.outcomes (from append_outcomes) and run.completed arrived over SSE
    let mut saw_outcomes = false;
    let mut saw_completed = false;
    for _ in 0..4 {
        let chunk = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
            .await
            .expect("sse timeout waiting for run events")
            .expect("sse stream ended")
            .expect("sse bytes");
        let ev = String::from_utf8_lossy(&chunk);
        if ev.contains("event: run.outcomes") && ev.contains("fs-th104-s4") {
            saw_outcomes = true;
        }
        if ev.contains("event: run.completed")
            && ev.contains("fs-th104-s4")
            && ev.contains("\"total_outcomes\":3")
        {
            saw_completed = true;
            break;
        }
    }
    assert!(saw_outcomes, "expected run.outcomes SSE event");
    assert!(saw_completed, "expected run.completed SSE event");

    // Query failed outcomes with traceback
    let failed: Value = c
        .get(format!("{b}/api/v1/runs/fs-th104-s4/outcomes?status=failed"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(failed["total_matching"], 1);
    assert_eq!(failed["outcomes"][0]["item_id"], "hid_18_fr202_cycle");
    assert_eq!(failed["outcomes"][0]["error"], "FR202 leaked missing_t");

    // PATCH /api/v1/runs/:id/status rejects empty reason
    let bad = c
        .patch(format!("{b}/api/v1/runs/fs-th104-s4/status"))
        .json(&json!({ "status": "invalid", "reason": "   " }))
        .send()
        .await
        .unwrap();
    refused(bad).await;
}

#[tokio::test]
async fn jeffreys_plugin_rerank_and_sha256_cache_hit() {
    let srv = start_server().await;
    seed_wave10_world(&srv).await;
    let c = &srv.client;
    let b = &srv.base_url;

    // 3. Register jeffreys_net_bits scorer plugin
    let reg = c
        .post(format!("{b}/api/v1/benchmarks/frontier-spec-ab/scorers"))
        .json(&json!({
            "scorer_id": "jeffreys_net_bits",
            "direction": "higher",
            "description": "Jeffreys signed Bernoulli surprisal bits over raw outcomes[]"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), 201);

    // 4. Preview score_runs via batch plugin execution (spawns plugin ONCE for all 12 runs)
    let spawns_before = srv.service.scorers.plugin_spawn_count();
    let preview: Value = c
        .post(format!("{b}/api/v1/benchmarks/frontier-spec-ab/score"))
        .json(&json!({ "scorer_id": "jeffreys_net_bits", "model": "gemini-4-hydrogen-medium" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let spawns_after_preview = srv.service.scorers.plugin_spawn_count();
    assert_eq!(
        spawns_after_preview,
        spawns_before + 1,
        "expected exactly 1 batch spawn for all 12 runs"
    );
    assert_eq!(preview["is_official_scorer"], false);
    let rankings = preview["rankings"].as_array().unwrap();
    assert_eq!(rankings[0]["theory_id"], "TH-093");
    assert_eq!(rankings[0]["verdict"], "SIGNIFICANT_GAIN");
    assert_eq!(rankings[1]["theory_id"], "TH-104");
    assert_eq!(rankings[1]["verdict"], "SIGNIFICANT_GAIN");
    assert_eq!(rankings[2]["theory_id"], "TH-094");
    assert_eq!(rankings[2]["verdict"], "SIGNIFICANT_HARM");

    // 5. Promote to official scorer -> re-ranks with 100% SHA-256 cache hit (0 additional spawns!)
    let promoted: Value = c
        .patch(format!(
            "{b}/api/v1/benchmarks/frontier-spec-ab/official-scorer"
        ))
        .json(&json!({
            "scorer_id": "jeffreys_net_bits",
            "model": "gemini-4-hydrogen-medium",
            "reason": "Information-theoretic weighting of hard flips and regressions."
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(promoted["previous_official_scorer"], "overall_pass_rate");
    assert_eq!(promoted["is_official_scorer"], true);
    assert_eq!(
        srv.service.scorers.plugin_spawn_count(),
        spawns_after_preview,
        "expected SHA-256 cache hit with zero plugin respawns"
    );
}

#[tokio::test]
async fn controls_variance_top_theories_and_ci90_welch_and_paired() {
    let srv = start_server().await;
    seed_wave10_world(&srv).await;
    let c = &srv.client;
    let b = &srv.base_url;

    // 1. Controls & variance: Neon has low-variance controls on lossy-dna, missing elsewhere
    let neon: Value = c
        .get(format!("{b}/api/v1/controls?model=gemini-4-neon-medium"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let neon_dna = neon["controls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["benchmark_id"] == "lossy-dna")
        .unwrap();
    assert_eq!(neon_dna["n_ok"], 3);
    assert_eq!(neon_dna["variance_band"], "low");

    // Luna has missing controls across all active benchmarks
    let luna: Value = c
        .get(format!("{b}/api/v1/controls?model=gpt-6-luna"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        luna["controls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["variance_band"] == "missing")
    );

    // 2. Top theories leaderboard (Welch-t on frontier-spec-ab, paired-t on lossy-dna)
    let top: Value = c
        .get(format!(
            "{b}/api/v1/leaderboard/top?model=gemini-4-hydrogen-medium&limit=5&only_significant=true"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let by_bench = top["by_benchmark"].as_array().unwrap();
    let fs = by_bench
        .iter()
        .find(|x| x["benchmark_id"] == "frontier-spec-ab")
        .unwrap();
    assert_eq!(fs["top"].as_array().unwrap().len(), 2);
    assert_eq!(fs["top"][0]["theory_id"], "TH-093");
    assert_eq!(fs["top"][0]["method"], "welch_t");
    assert!(fs["top"][0]["token_ratio"].as_f64().is_some());
    assert!(fs["top"][0]["mean_agent_time_s"].as_f64().is_some());

    let dna = by_bench
        .iter()
        .find(|x| x["benchmark_id"] == "lossy-dna")
        .unwrap();
    assert_eq!(dna["top"][0]["theory_id"], "TH-097");
    assert_eq!(dna["top"][0]["method"], "paired_t");
    assert_eq!(dna["top"][0]["verdict"], "SIGNIFICANT_GAIN");
    assert!(dna["top"][0]["delta_signed"].as_f64().unwrap() > 0.08);

    // 3. Theory confidence coverage for TH-097
    let conf: Value = c
        .get(format!("{b}/api/v1/theories/TH-097/confidence?model=gemini-4-hydrogen-medium"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(conf["confident_benchmarks"][0]["benchmark_id"], "lossy-dna");
    assert_eq!(
        conf["needs_confidence_benchmarks"].as_array().unwrap().len(),
        2
    );

    // 4. Attach theory log & fetch full theory results
    let log_resp = c
        .post(format!("{b}/api/v1/theories/TH-097/logs"))
        .json(&json!({
            "kind": "note",
            "author": "analyst",
            "run_ids": ["dna-th097-s1", "dna-th097-s2", "dna-th097-s3"],
            "body": "Strong paired gain on lossy-dna (-0.09 bpb)."
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(log_resp.status(), 201);

    let results: Value = c
        .get(format!("{b}/api/v1/theories/TH-097/results"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(results["theory"]["theory_id"], "TH-097");
    assert_eq!(results["logs"].as_array().unwrap().len(), 1);
    assert_eq!(results["runs"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn quarantine_v1_publish_v2_and_rerun_candidates() {
    let srv = start_server().await;
    seed_wave10_world(&srv).await;
    let c = &srv.client;
    let b = &srv.base_url;

    // 1. Inspect failing per-test tracebacks on promql v1
    let failed: Value = c
        .get(format!("{b}/api/v1/runs/pql-ctrl-s1/outcomes?status=failed"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(failed["total_matching"], 2);
    assert!(
        failed["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["item_id"] == "pql_last_over_time_1m"
                && o["error"].as_str().unwrap().contains("spec.md L180"))
    );

    // 3. Quarantine rejects empty reason (400)
    let bad = c
        .patch(format!("{b}/api/v1/benchmarks/promql/status"))
        .json(&json!({ "status": "quarantined", "reason": "" }))
        .send()
        .await
        .unwrap();
    refused(bad).await;

    // 4. Quarantine v1 with mandatory reason
    let q: Value = c
        .patch(format!("{b}/api/v1/benchmarks/promql/status"))
        .json(&json!({
            "status": "quarantined",
            "reason": "spec.md L180 contradicts Prometheus v3.13.5 on last_over_time."
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(q["status"], "quarantined");
    assert_eq!(q["version"], "v1");

    // 5. Publish v2
    let v2_resp = c
        .post(format!("{b}/api/v1/benchmarks/promql/versions"))
        .json(&json!({
            "version": "v2",
            "reason": "Fixed last_over_time __name__ preservation in spec.md."
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(v2_resp.status(), 201);
    let v2: Value = v2_resp.json().await.unwrap();
    assert_eq!(v2["current_version"], "v2");
    assert_eq!(v2["prior_version"], "v1");

    // 6. List rerun candidates from flawed v1
    let reruns: Value = c
        .get(format!("{b}/api/v1/benchmarks/promql/rerun-candidates"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reruns["from_version"], "v1");
    assert_eq!(reruns["target_version"], "v2");
    // No model: every model with runs on the benchmark answers; here only one has runs.
    assert_eq!(reruns["models"], json!(["gemini-4-hydrogen-medium"]), "{reruns}");
    assert_eq!(reruns["by_model"][0]["model"], "gemini-4-hydrogen-medium", "{reruns}");
    assert!(
        reruns["by_model"][0]["rerun_candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["theory_id"] == "TH-098" && r["old_verdict"] == "NOISE")
    );
}

#[tokio::test]
async fn mcp_streamable_http_tools_and_skills() {
    let srv = start_server().await;
    seed_wave10_world(&srv).await;
    let mcp = emcp_testkit::McpClient::connect_url(&format!("{}/mcp", srv.base_url), None).await;

    // 1. initialize (the client's handshake)
    assert_eq!(mcp.server_info["serverInfo"]["name"], "emcp-ledger");
    assert_eq!(mcp.server_info["protocolVersion"], "2025-11-25");

    // 2. tools/list
    let tools_list = mcp.rpc("tools/list", json!({})).await;
    let tools = tools_list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "get_theory"));
    assert!(tools.iter().any(|t| t["name"] == "get_skill"));

    // 3. tools/call get_theory
    let call = mcp.rpc("tools/call", json!({"name": "get_theory",
        "arguments": { "theory_id": "TH-097", "model": "gemini-4-hydrogen-medium" }})).await;
    assert_eq!(call["result"]["isError"], false);
    let settled = &call["result"]["structuredContent"]["settled_on"];
    assert!(settled.as_array().unwrap().iter().any(|x| x["benchmark_id"] == "lossy-dna" && x["verdict"] == "SIGNIFICANT_GAIN"), "{call}");

    // 4. tools/call get_skill for integrate-runner and build-scorer
    for (skill_name, needle) in [("integrate-runner", "POST /api/v1/runs"), ("build-scorer", "--describe")] {
        let resp = mcp.rpc("tools/call", json!({"name": "get_skill", "arguments": { "name": skill_name }})).await;
        assert_eq!(resp["result"]["isError"], false);
        let body = resp["result"]["structuredContent"]["body"]
            .as_str()
            .unwrap();
        assert!(body.contains(needle), "skill {skill_name} missing {needle}");
    }

    // 5. resources/list and resources/read
    let res_list = mcp.rpc("resources/list", json!({})).await;
    let uris: Vec<&str> = res_list["result"]["resources"].as_array().unwrap().iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert!(uris.contains(&"emcp://openapi"), "{uris:?}");

    let res_read = mcp.rpc("resources/read", json!({ "uri": "emcp://openapi" })).await;
    let openapi_text = res_read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(openapi_text.contains("/api/v1/runs"));
}

#[tokio::test]
async fn static_ui_assets_served_with_expected_content_types() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;

    // GET / -> 200 HTML
    let index_resp = c.get(format!("{b}/")).send().await.unwrap();
    assert_eq!(index_resp.status(), 200);
    let index_ct = index_resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        index_ct.contains("text/html"),
        "expected text/html, got {index_ct}"
    );
    let index_body = index_resp.text().await.unwrap();
    assert!(index_body.contains("Theorycraft"));
    assert!(index_body.contains("/app.js"));
    assert!(index_body.contains("/styles.css"));

    // GET /app.js -> 200 JS
    let js_resp = c.get(format!("{b}/app.js")).send().await.unwrap();
    assert_eq!(js_resp.status(), 200);
    let js_ct = js_resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        js_ct.contains("application/javascript"),
        "expected application/javascript, got {js_ct}"
    );
    let js_body = js_resp.text().await.unwrap();
    assert!(js_body.contains("EventSource('/api/v1/events')"));

    // GET /styles.css -> 200 CSS
    let css_resp = c.get(format!("{b}/styles.css")).send().await.unwrap();
    assert_eq!(css_resp.status(), 200);
    let css_ct = css_resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        css_ct.contains("text/css"),
        "expected text/css, got {css_ct}"
    );
    let css_body = css_resp.text().await.unwrap();
    assert!(css_body.contains(".topbar"));
}

#[tokio::test]
async fn theory_benchmark_mapping_raw_points_and_speedup_scorer() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;

    // 1. Register continuous_opt benchmark using speedup_eval.mjs
    let res = c
        .post(format!("{b}/api/v1/benchmarks"))
        .json(&json!({
            "benchmark_id": "algotune-demo",
            "type": "continuous_opt",
            "official_scorer": "speedup_eval",
            "status": "active",
            "reason": "High-variance continuous optimization test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);

    // 2. A theory's benchmarks come from its question; the per-theory PUT is a deprecated no-op
    let q = c
        .post(format!("{b}/api/v1/questions"))
        .json(&json!({ "question_id": "Q5", "title": "Speedup", "benchmark_ids": ["algotune-demo"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(q.status(), 201);
    let th = c
        .post(format!("{b}/api/v1/theories"))
        .json(&theory(json!({
            "theory_id": "TH-999",
            "owner_question_id": "Q5",
            "name": "Demo Continuous Theory",
            "hypothesis": "Improves speedup distribution.",
            "status": "testing"
        })))
        .send()
        .await
        .unwrap();
    assert_eq!(th.status(), 201);
    let th_json: Value = th.json().await.unwrap();
    assert_eq!(th_json["relevant_benchmarks"], json!(["algotune-demo"]));

    let put_res = c
        .put(format!("{b}/api/v1/theories/TH-999/benchmarks"))
        .json(&json!({ "benchmark_ids": ["algotune-demo", "lossy-dna"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_res.status(), 200);
    let put_json: Value = put_res.json().await.unwrap();
    assert_eq!(put_json["applied"], json!(false));
    assert_eq!(put_json["relevant_benchmarks"], json!(["algotune-demo"]));

    // 3. Ingest 3 CONTROL runs and 3 TH-999 runs, including a timeout scored at zero
    for (rid, arm, tid, status, val, tok, sec) in [
        ("c1", "CONTROL", None, "ok", 100.0, 10000, 30.0),
        ("c2", "CONTROL", None, "ok", 200.0, 12000, 35.0),
        ("c3", "CONTROL", None, "ok", 300.0, 11000, 32.0),
        ("t1", "TH-999", Some("TH-999"), "ok", 450.0, 15000, 45.0),
        ("t2", "TH-999", Some("TH-999"), "ok", 900.0, 16000, 50.0),
        ("t3", "TH-999", Some("TH-999"), "timeout", 0.0, 20000, 600.0),
    ] {
        let r = c
            .post(format!("{b}/api/v1/runs"))
            .json(&json!({
                "run_id": rid,
                "benchmark_id": "algotune-demo",
                "arm": arm,
                "theory_id": tid,
                "model": "gemini-4-hydrogen-medium",
                "status": "running",
                "outcomes": []
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);

        c.post(format!("{b}/api/v1/runs/{rid}/outcomes"))
            .json(&json!({
                "outcomes": [{
                    "item_id": "suite",
                    "split": "eval",
                    "category": "speedup",
                    "status": if status == "ok" { "passed" } else { "failed" },
                    "numeric_value": val
                }]
            }))
            .send()
            .await
            .unwrap();

        c.patch(format!("{b}/api/v1/runs/{rid}/complete"))
            .json(&json!({
                "status": status,
                "tokens": tok,
                "agent_time_s": sec
            }))
            .send()
            .await
            .unwrap();
    }

    // 4. Verify POST /score returns control_values[], treatment_values[], n_failed, and points[]
    let scored: Value = c
        .post(format!("{b}/api/v1/benchmarks/algotune-demo/score"))
        .json(&json!({
            "scorer_id": "speedup_eval",
            "model": "gemini-4-hydrogen-medium"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(scored["control_values"], json!([100.0, 200.0, 300.0]));
    assert_eq!(scored["control_median"], json!(200.0));
    assert_eq!(scored["points"].as_array().unwrap().len(), 6);
    let row = &scored["rankings"][0];
    assert_eq!(row["theory_id"], "TH-999");
    assert_eq!(row["treatment_values"], json!([0.0, 450.0, 900.0]));
    assert_eq!(row["n_failed"], 0);

    // 5. Verify GET /controls returns raw values[] + median
    let ctrls: Value = c
        .get(format!(
            "{b}/api/v1/controls?model=gemini-4-hydrogen-medium&benchmark_id=algotune-demo"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ctrls["controls"][0]["values"], json!([100.0, 200.0, 300.0]));
    assert_eq!(ctrls["controls"][0]["median"], json!(200.0));
}

#[tokio::test]
async fn atomic_id_allocation_and_collision_guards() {
    let srv = start_server().await;
    let base = &srv.base_url;
    let c = reqwest::Client::new();

    // Create a benchmark first
    let b_resp = c
        .post(format!("{base}/api/v1/benchmarks"))
        .json(&json!({
            "benchmark_id": "share-bench",
            "type": "spec_fidelity",
            "official_scorer": "overall_pass_rate"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(b_resp.status(), 201);

    // 1. Auto-allocate theory IDs when omitted or "auto"
    let t1: Value = c
        .post(format!("{base}/api/v1/theories"))
        .json(&theory(json!({ "name": "Alpha Theory" })))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t1["theory_id"], "TH-001");

    let t2: Value = c
        .post(format!("{base}/api/v1/theories"))
        .json(&theory(json!({ "theory_id": "auto", "name": "Beta Theory" })))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t2["theory_id"], "TH-002");

    // Explicit jump advances the sequence so subsequent auto-allocations never collide
    let t10: Value = c
        .post(format!("{base}/api/v1/theories"))
        .json(&theory(json!({ "theory_id": "TH-010", "name": "Jump Theory" })))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t10["theory_id"], "TH-010");

    let t11: Value = c
        .post(format!("{base}/api/v1/theories"))
        .json(&theory(json!({ "name": "Next Auto Theory" })))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t11["theory_id"], "TH-011");

    // 2. Collision guard: reusing TH-010 with a DIFFERENT name returns 409 Conflict
    let clash = c
        .post(format!("{base}/api/v1/theories"))
        .json(&theory(json!({ "theory_id": "TH-010", "name": "Different Agent Theory" })))
        .send()
        .await
        .unwrap();
    assert_eq!(clash.status(), 409);

    // A status change without a status_log citing run ids is refused (status rule)
    let no_log = c
        .post(format!("{base}/api/v1/theories"))
        .json(&theory(json!({ "theory_id": "TH-010", "name": "Jump Theory", "status": "confirmed" })))
        .send()
        .await
        .unwrap();
    refused(no_log).await;

    // Same name re-post (no status change) succeeds without overwrite
    let same_name = c
        .post(format!("{base}/api/v1/theories"))
        .json(&theory(json!({ "theory_id": "TH-010", "name": "Jump Theory" })))
        .send()
        .await
        .unwrap();
    assert_eq!(same_name.status(), 201);

    // 3. Auto-allocate question IDs & collision guard
    let q1: Value = c
        .post(format!("{base}/api/v1/questions"))
        .json(&json!({ "title": "First Question" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(q1["question_id"], "Q1");

    let q_clash = c
        .post(format!("{base}/api/v1/questions"))
        .json(&json!({ "question_id": "Q1", "title": "Clashing Title" }))
        .send()
        .await
        .unwrap();
    assert_eq!(q_clash.status(), 409);

    // 4. Auto-allocate run IDs & collision guard
    let r1: Value = c
        .post(format!("{base}/api/v1/runs"))
        .json(&json!({
            "benchmark_id": "share-bench",
            "arm": "TH-001",
            "theory_id": "TH-001",
            "status": "ok"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r2: Value = c
        .post(format!("{base}/api/v1/runs"))
        .json(&json!({
            "benchmark_id": "share-bench",
            "arm": "TH-001",
            "theory_id": "TH-001",
            "status": "ok"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(r1["run_id"], r2["run_id"]);
    assert!(r1["run_id"].as_str().unwrap().starts_with("run-000001-"));
    assert!(r2["run_id"].as_str().unwrap().starts_with("run-000002-"));

    // Explicit run_id collision for a different arm returns 409 Conflict
    let r_clash = c
        .post(format!("{base}/api/v1/runs"))
        .json(&json!({
            "run_id": r1["run_id"],
            "benchmark_id": "share-bench",
            "arm": "TH-002",
            "theory_id": "TH-002",
            "status": "ok"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_clash.status(), 409);
}

#[tokio::test]
async fn run_evidence_path_roundtrip() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;
    let r = c
        .post(format!("{b}/api/v1/benchmarks"))
        .json(&json!({"benchmark_id": "ev-bench", "type": "spec_fidelity", "version": "v1",
            "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    // posted without evidence_path: null
    let r = c
        .post(format!("{b}/api/v1/runs"))
        .json(&json!({"run_id": "ev-run-1", "benchmark_id": "ev-bench", "arm": "CONTROL",
            "model": "m", "status": "running", "outcomes": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let runs: Value = c.get(format!("{b}/api/v1/runs?fields=all")).send().await.unwrap().json().await.unwrap();
    assert!(runs["runs"][0]["evidence_path"].is_null());
    // archive step attaches the path after the run
    let path = "/srv/research-evidence/ev-bench/ev-run-1/";
    let r = c
        .patch(format!("{b}/api/v1/runs/ev-run-1/evidence"))
        .json(&json!({"evidence_path": path}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    // completing without a path keeps it
    let r = c
        .patch(format!("{b}/api/v1/runs/ev-run-1/complete"))
        .json(&json!({"status": "ok", "tokens": 10, "agent_time_s": 1.0}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let runs: Value = c.get(format!("{b}/api/v1/runs?fields=evidence_path")).send().await.unwrap().json().await.unwrap();
    assert_eq!(runs["runs"][0]["evidence_path"], path);
    // unknown run -> 404, empty path -> 4xx
    let r = c
        .patch(format!("{b}/api/v1/runs/nope/evidence"))
        .json(&json!({"evidence_path": path}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = c
        .patch(format!("{b}/api/v1/runs/ev-run-1/evidence"))
        .json(&json!({"evidence_path": "  "}))
        .send()
        .await
        .unwrap();
    refused(r).await;
}

#[tokio::test]
async fn emcp_ids_case_fold_and_lower_explicit_ids() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;
    let mk = |body: Value| {
        let c = c.clone();
        let url = format!("{b}/api/v1/theories");
        async move {
            let r = c.post(url).json(&theory(body)).send().await.unwrap();
            let st = r.status().as_u16();
            let v: Value = r.json().await.unwrap_or(json!({}));
            (st, v)
        }
    };
    // lowercase explicit id folds to canonical case and moves the cursor
    let (st, v) = mk(json!({"theory_id": "th-200", "name": "alpha"})).await;
    assert!(st == 200 || st == 201, "{st} {v}");
    assert_eq!(v["theory_id"], "TH-200", "{v}");
    let (_, v) = mk(json!({"name": "beta"})).await;
    assert_eq!(v["theory_id"], "TH-201", "{v}");
    // explicit id below the cursor that does not exist yet is created, cursor unchanged
    let (st, v) = mk(json!({"theory_id": "TH-005", "name": "gamma"})).await;
    assert!(st == 200 || st == 201, "{st} {v}");
    let (_, v) = mk(json!({"name": "delta"})).await;
    assert_eq!(v["theory_id"], "TH-202", "{v}");
    // existing id, same name: idempotent; different name: 409; overwrite: ok
    let (st, _) = mk(json!({"theory_id": "TH-005", "name": "Gamma "})).await;
    assert!(st == 200 || st == 201);
    let (st, _) = mk(json!({"theory_id": "TH-005", "name": "other"})).await;
    assert_eq!(st, 409);
    let (st, _) = mk(json!({"theory_id": "TH-005", "name": "other", "overwrite": true})).await;
    assert!(st == 200 || st == 201);
}

#[tokio::test]
async fn theory_status_rule_enforcement_delta_min_and_advice() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;
    let post = |path: &str, body: Value| {
        let c = c.clone();
        let url = format!("{b}{path}");
        // The status rule's evidence must be gated: every run is in wave "sr", which has a passed smoke gate.
        let body = match path {
            "/api/v1/theories" => theory(body),
            "/api/v1/runs" => { let mut b = body; b["wave"] = json!("sr"); b }
            _ => body,
        };
        async move {
            let r = c.post(url).json(&body).send().await.unwrap();
            let st = r.status().as_u16();
            (st, r.json::<Value>().await.unwrap_or(json!({})))
        }
    };
    // benchmark with delta_min; PATCH sets/clears it
    let (st, _) = post("/api/v1/benchmarks", json!({"benchmark_id": "sr-bench", "type": "spec_fidelity", "version": "v1",
        "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher", "delta_min": 0.05})).await;
    assert_eq!(st, 201);
    let (st, v) = post("/api/v1/gates", json!({"gate_id": "sr-smoke", "benchmark_id": "sr-bench", "wave": "sr", "kind": "smoke",
        "passed": true, "run_ids": [], "reason": "fixture", "evidence_path": "tests/ledger_integration.rs"})).await;
    assert_eq!(st, 201, "{v}");
    let list: Value = c.get(format!("{b}/api/v1/benchmarks")).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["benchmarks"][0]["delta_min"], 0.05);
    let r = c.patch(format!("{b}/api/v1/benchmarks/sr-bench/delta-min")).json(&json!({"delta_min": null})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let r = c.patch(format!("{b}/api/v1/benchmarks/sr-bench/delta-min")).json(&json!({"delta_min": -1})).send().await.unwrap();
    refused(r).await;
    // new theory must start at testing; unknown status rejected; confirmed folds to accepted
    let (st, v) = post("/api/v1/theories", json!({"name": "t1", "status": "accepted"})).await;
    assert_refused(st, &v);
    let (st, v) = post("/api/v1/theories", json!({"name": "t1", "status": "bogus"})).await;
    assert_refused(st, &v);
    let (st, v) = post("/api/v1/theories", json!({"name": "t1"})).await;
    assert!(st == 200 || st == 201, "{st} {v}");
    let tid = v["theory_id"].as_str().unwrap().to_string();
    assert_eq!(v["status"], "testing");
    // a run to cite
    let (st, _) = post("/api/v1/runs", json!({"run_id": "sr-run-1", "benchmark_id": "sr-bench", "arm": "CONTROL", "model": "m-x", "status": "ok",
        "outcomes": [outcome("a", "public", "c", "passed", None), outcome("b", "public", "c", "failed", None)]})).await;
    assert_eq!(st, 201);
    // status change needs status_log with existing run ids
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "confirmed"})).await;
    assert_refused(st, &v);
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "confirmed",
        "status_log": {"author": "t", "run_ids": ["nope"], "body": "x"}})).await;
    assert_refused(st, &v);
    // light hygiene: no results of the theory yet -> accepted/rejected refused with a reason
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "accepted",
        "status_log": {"author": "t", "run_ids": ["sr-run-1"], "body": "x"}})).await;
    assert_refused(st, &v);
    assert!(v.to_string().contains("scored treatment"), "{v}");
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "rejected",
        "status_log": {"author": "t", "run_ids": ["sr-run-1"], "body": "x"}})).await;
    assert_refused(st, &v);
    let (st, _) = post("/api/v1/runs", json!({"run_id": "sr-run-1b", "benchmark_id": "sr-bench", "arm": "CONTROL", "model": "m-x", "status": "ok",
        "outcomes": [outcome("a", "public", "c", "passed", None), outcome("b", "public", "c", "failed", None)]})).await;
    assert_eq!(st, 201);
    // a theory run that does not beat the control is refused for accepted
    let (st, _) = post("/api/v1/runs", json!({"run_id": "sr-run-2", "benchmark_id": "sr-bench", "arm": &tid, "theory_id": tid, "model": "m-x", "status": "ok",
        "outcomes": [outcome("a", "public", "c", "failed", None), outcome("b", "public", "c", "failed", None)]})).await;
    assert_eq!(st, 201);
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "accepted",
        "status_log": {"author": "t", "run_ids": ["sr-run-1", "sr-run-2"], "body": "x"}})).await;
    assert_refused(st, &v);
    assert!(v.to_string().contains("beats its control"), "{v}");
    // a cited run of some other theory is refused
    let (st, _) = post("/api/v1/runs", json!({"run_id": "sr-other", "benchmark_id": "sr-bench", "arm": "TH-999", "theory_id": "TH-999", "model": "m-x", "status": "ok", "outcomes": []})).await;
    assert_eq!(st, 201);
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "accepted",
        "status_log": {"author": "t", "run_ids": ["sr-other"], "body": "x"}})).await;
    assert_refused(st, &v);
    // a winning scored treatment against the scored control is accepted
    let (st, _) = post("/api/v1/runs", json!({"run_id": "sr-run-3", "benchmark_id": "sr-bench", "arm": &tid, "theory_id": tid, "model": "m-x", "status": "ok",
        "outcomes": [outcome("a", "public", "c", "passed", None), outcome("b", "public", "c", "passed", None)]})).await;
    assert_eq!(st, 201);
    let (st, _) = post("/api/v1/runs", json!({"run_id": "sr-run-4", "benchmark_id": "sr-bench", "arm": &tid, "theory_id": tid, "model": "m-x", "status": "ok",
        "outcomes": [outcome("a", "public", "c", "passed", None), outcome("b", "public", "c", "passed", None)]})).await;
    assert_eq!(st, 201);
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "confirmed",
        "status_log": {"author": "t", "run_ids": ["sr-run-1", "sr-run-3"], "body": "beats control"}})).await;
    assert!(st == 200 || st == 201, "{st} {v}");
    assert_eq!(v["status"], "accepted");
    // re-registering without status keeps it; the change was logged
    let (_, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1"})).await;
    assert_eq!(v["status"], "accepted");
    let logs: Value = c.get(format!("{b}/api/v1/theories/{tid}/results")).send().await.unwrap().json().await.unwrap();
    assert_eq!(logs["logs"][0]["kind"], "status_change");
    assert_eq!(logs["logs"][0]["run_ids"][0], "sr-run-1");
    // retired needs a reason but not run ids
    let (st, v) = post("/api/v1/theories", json!({"theory_id": tid, "name": "t1", "status": "retired",
        "status_log": {"author": "t", "body": "superseded"}})).await;
    assert!(st == 200 || st == 201, "{st} {v}");
    // advice endpoint: advisory, testing with no cells
    let a: Value = c.get(format!("{b}/api/v1/theories/{tid}/rule-advice")).send().await.unwrap().json().await.unwrap();
    assert_eq!(a["advisory"], true);
    assert_eq!(a["implied_status"], "testing");
}

#[tokio::test]
async fn theory_scope_roundtrip_and_logged() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;
    let post = |body: Value| {
        let c = c.clone();
        let url = format!("{b}/api/v1/theories");
        async move {
            let r = c.post(url).json(&theory(body)).send().await.unwrap();
            let st = r.status().as_u16();
            (st, r.json::<Value>().await.unwrap_or(json!({})))
        }
    };
    let (_, v) = post(json!({"name": "scoped"})).await;
    let tid = v["theory_id"].as_str().unwrap().to_string();
    assert_eq!(v["scope"]["benchmarks"].as_array().unwrap().len(), 0);
    let (st, v) = post(json!({"theory_id": tid, "name": "scoped",
        "scope": {"benchmarks": ["frontier-spec-ab"], "model_families": ["Gemini"]}})).await;
    assert!(st == 200 || st == 201, "{st} {v}");
    assert_eq!(v["scope"]["model_families"][0], "gemini");
    // omitting scope leaves it; {} clears; both changes are logged
    let (_, v) = post(json!({"theory_id": tid, "name": "scoped"})).await;
    assert_eq!(v["scope"]["benchmarks"][0], "frontier-spec-ab");
    let (_, v) = post(json!({"theory_id": tid, "name": "scoped", "scope": {}})).await;
    assert_eq!(v["scope"]["benchmarks"].as_array().unwrap().len(), 0);
    let res: Value = c.get(format!("{b}/api/v1/theories/{tid}/results")).send().await.unwrap().json().await.unwrap();
    let kinds: Vec<&str> = res["logs"].as_array().unwrap().iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.iter().filter(|k| **k == "scope_change").count(), 2, "{kinds:?}");
    let a: Value = c.get(format!("{b}/api/v1/theories/{tid}/rule-advice")).send().await.unwrap().json().await.unwrap();
    assert_eq!(a["scope_declared"], false);
}

#[tokio::test]
async fn failed_runs_become_invalid_and_bad_experiments_invalidate_in_bulk() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;
    let send = |method: &str, path: &str, body: Value| {
        let c = c.clone();
        let url = format!("{b}{path}");
        let m = method.to_string();
        async move {
            let rb = if m == "POST" { c.post(url) } else { c.patch(url) };
            let r = rb.json(&body).send().await.unwrap();
            let st = r.status().as_u16();
            (st, r.json::<Value>().await.unwrap_or(json!({})))
        }
    };
    let (st, _) = send("POST", "/api/v1/benchmarks", json!({"benchmark_id": "inv-bench", "type": "spec_fidelity", "version": "v1",
        "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"})).await;
    assert_eq!(st, 201);
    for (id, arm, wave) in [("inv-1", "CONTROL", "w-bad"), ("inv-2", "TH-X", "w-bad"), ("inv-3", "TH-X", "w-bad"), ("inv-4", "TH-X", "w-good")] {
        let (st, _) = send("POST", "/api/v1/runs", json!({"run_id": id, "benchmark_id": "inv-bench", "arm": arm,
            "theory_id": (arm != "CONTROL").then_some(arm), "model": "m", "status": "running", "wave": wave, "outcomes": []})).await;
        assert_eq!(st, 201);
    }
    // completing as failed stores invalid, with a default reason when none is given
    let (st, v) = send("PATCH", "/api/v1/runs/inv-1/complete", json!({"status": "failed"})).await;
    assert_eq!(st, 200, "{v}");
    let runs: Value = c.get(format!("{b}/api/v1/runs?benchmark_id=inv-bench&fields=all")).send().await.unwrap().json().await.unwrap();
    let get = |id: &str| runs["runs"].as_array().unwrap().iter().find(|r| r["run_id"] == id).unwrap().clone();
    assert_eq!(get("inv-1")["cause"], "infra_failure");
    assert_eq!(get("inv-1")["status"], "invalid");
    assert!(get("inv-1")["failure_reason"].as_str().unwrap().contains("failed"));
    // unknown statuses are refused
    let (st, v) = send("PATCH", "/api/v1/runs/inv-2/status", json!({"status": "bogus", "reason": "x"})).await;
    assert_refused(st, &v);
    // bulk: needs a reason and a selector
    let (st, _) = send("POST", "/api/v1/runs/invalidate", json!({"wave": "w-bad"})).await;
    assert!(st == 400 || st == 422, "{st}");
    let (st, v) = send("POST", "/api/v1/runs/invalidate", json!({"wave": "w-bad", "reason": "  "})).await;
    assert_refused(st, &v);
    let (st, v) = send("POST", "/api/v1/runs/invalidate", json!({"reason": "r"})).await;
    assert_refused(st, &v);
    let (st, v) = send("POST", "/api/v1/runs/invalidate", json!({"wave": "w-bad", "reason": "harness crashed", "cause": "infra_failure", "status": "running"})).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["count"], 2, "{v}");
    let (st, v) = send("POST", "/api/v1/runs/invalidate", json!({"run_ids": ["inv-1", "inv-4"], "reason": "stray", "cause": "protocol_violation"})).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["already_invalid"][0], "inv-1");
    assert_eq!(v["invalidated"][0], "inv-4");
    let (st, _) = send("POST", "/api/v1/runs/invalidate", json!({"run_ids": ["nope"], "reason": "r", "cause": "leak"})).await;
    assert_eq!(st, 404);
    let runs: Value = c.get(format!("{b}/api/v1/runs?benchmark_id=inv-bench&status=invalid")).send().await.unwrap().json().await.unwrap();
    assert_eq!(runs["runs"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn relative_delta_min_mode_and_note_roundtrip() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;
    let r = c.post(format!("{b}/api/v1/benchmarks")).json(&json!({"benchmark_id": "rel-bench", "type": "speedup_eval", "version": "v1",
        "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher"})).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 201);
    let patch = |body: Value| {
        let c = c.clone();
        let url = format!("{b}/api/v1/benchmarks/rel-bench/delta-min");
        async move {
            let r = c.patch(url).json(&body).send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap_or(json!({})))
        }
    };
    let (st, v) = patch(json!({"delta_min": 0.1, "mode": "percent"})).await;
    assert_refused(st, &v);
    let (st, v) = patch(json!({"delta_min": 50.0, "mode": "relative"})).await;
    assert_refused(st, &v);
    let (st, v) = patch(json!({"delta_min": 0.1, "mode": "relative", "note": "set after the fact; binding for future waves"})).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["mode"], "relative");
    let list: Value = c.get(format!("{b}/api/v1/benchmarks")).send().await.unwrap().json().await.unwrap();
    let bm = list["benchmarks"].as_array().unwrap().iter().find(|x| x["benchmark_id"] == "rel-bench").unwrap().clone();
    assert_eq!(bm["delta_min_mode"], "relative", "{bm}");
    assert!(bm["delta_min_note"].as_str().unwrap().contains("binding"));
    assert!(bm["delta_min_set_at"].is_string());
}

#[tokio::test]
async fn rule_advice_excluded_invalid_counts_and_voided_cell() {
    let srv = start_server().await;
    let c = &srv.client;
    let b = &srv.base_url;
    let post = |path: &str, body: Value| {
        let c = c.clone();
        let url = format!("{b}{path}");
        let body = if path == "/api/v1/theories" { theory(body) } else { body };
        async move {
            let r = c.post(url).json(&body).send().await.unwrap();
            let st = r.status().as_u16();
            (st, r.json::<Value>().await.unwrap_or(json!({})))
        }
    };
    for bm in ["ex-bench", "ex-void", "ex-clean"] {
        let (st, _) = post("/api/v1/benchmarks", json!({"benchmark_id": bm, "type": "spec_fidelity", "version": "v1",
            "official_scorer": "overall_pass_rate", "official_scorer_direction": "higher", "delta_min": 0.05})).await;
        assert_eq!(st, 201);
    }
    let (_, v) = post("/api/v1/theories", json!({"name": "excl"})).await;
    let tid = v["theory_id"].as_str().unwrap().to_string();
    let ok_run = |id: String, bm: &str, arm: &str, theory: Option<String>, passed: usize| {
        let outs: Vec<Value> = (0..10)
            .map(|i| if i < passed { outcome(&format!("t{i}"), "public", "c", "passed", None) } else { outcome(&format!("t{i}"), "public", "c", "failed", Some("x")) })
            .collect();
        json!({"run_id": id, "benchmark_id": bm, "arm": arm, "theory_id": theory, "model": "gemini-x", "status": "ok", "outcomes": outs})
    };
    let bad_run = |id: String, bm: &str, arm: &str, theory: Option<String>, cat: &str, why: &str| {
        json!({"run_id": id, "benchmark_id": bm, "arm": arm, "theory_id": theory, "model": "gemini-x", "status": "failed",
            "failure_category": cat, "failure_reason": why, "outcomes": []})
    };
    for bm in ["ex-bench", "ex-clean"] {
        for (i, p) in [4usize, 5, 4, 5].iter().enumerate() {
            let (st, _) = post("/api/v1/runs", ok_run(format!("{bm}-c{i}"), bm, "CONTROL", None, *p)).await;
            assert_eq!(st, 201);
        }
        for (i, p) in [8usize, 9, 8, 9].iter().enumerate() {
            let (st, _) = post("/api/v1/runs", ok_run(format!("{bm}-t{i}"), bm, &tid, Some(tid.clone()), *p)).await;
            assert_eq!(st, 201);
        }
    }
    // ex-bench: invalid treatment + control runs next to the ok ones
    for (id, arm, th, cat, why) in [
        ("ex-bench-ti0", tid.as_str(), Some(tid.clone()), "infra", "oom"),
        ("ex-bench-ti1", tid.as_str(), Some(tid.clone()), "infra", "oom"),
        ("ex-bench-ci0", "CONTROL", None, "harness", "crash"),
    ] {
        let (st, _) = post("/api/v1/runs", bad_run(id.to_string(), "ex-bench", arm, th, cat, why)).await;
        assert_eq!(st, 201);
    }
    // ex-void: ok controls, every treatment run invalid
    for i in 0..3 {
        let (st, _) = post("/api/v1/runs", ok_run(format!("ex-void-c{i}"), "ex-void", "CONTROL", None, 4)).await;
        assert_eq!(st, 201);
        let (st, _) = post("/api/v1/runs", bad_run(format!("ex-void-t{i}"), "ex-void", &tid, Some(tid.clone()), "harness", "bad wave")).await;
        assert_eq!(st, 201);
    }
    // The advice without the validity rules (these runs name no wave); the wire suite reads it as served.
    let a = srv.service.rule_advice(&tid).await.unwrap();
    let cell = |bm: &str| a["cells"].as_array().unwrap().iter().find(|x| x["benchmark_id"] == bm).unwrap_or_else(|| panic!("no cell {bm}: {a}")).clone();

    let e = cell("ex-bench");
    assert_eq!(e["verdict"], "ACCEPT");
    assert_eq!(e["n_treatment"], 4);
    assert_eq!(e["excluded_invalid"]["treatment"], 2);
    assert_eq!(e["excluded_invalid"]["control"], 1);
    assert_eq!(
        e["excluded_invalid"]["reasons"],
        json!([{"cause": "infra_failure", "failure_category": "harness", "failure_reason": "crash", "n": 1}, {"cause": "infra_failure", "failure_category": "infra", "failure_reason": "oom", "n": 2}])
    );
    assert!(cell("ex-clean").get("timed_out").is_none());
    assert!(cell("ex-clean").get("excluded_invalid").is_none(), "unaffected cell must be unchanged");

    let v = cell("ex-void");
    assert_eq!(v["verdict"], "VOIDED");
    assert_eq!(v["n_treatment"], 0);
    assert_eq!(v["n_control"], 3);
    assert!(v["ci90"].is_null() && v["delta_signed"].is_null());
    assert_eq!(v["excluded_invalid"]["treatment"], 3);
    assert!(a["flags"].to_string().contains("ex-void/gemini: VOIDED: 3 invalid treatment"), "{}", a["flags"]);
    assert!(a["reasons"].to_string().contains("1 cell(s) VOIDED"), "{}", a["reasons"]);
    assert_eq!(a["pooled"]["k"], 2);

    // a voided cell is not something a status can rest on: accepting on it alone is still refused
    let (_, v2) = post("/api/v1/theories", json!({"name": "all-void"})).await;
    let t2 = v2["theory_id"].as_str().unwrap().to_string();
    let (st, _) = post("/api/v1/runs", bad_run("ex-void2-t0".into(), "ex-void", &t2, Some(t2.clone()), "harness", "x")).await;
    assert_eq!(st, 201);
    let (st, body) = post("/api/v1/theories", json!({"theory_id": t2, "name": "all-void", "status": "accepted",
        "status_log": {"author": "t", "run_ids": ["ex-void-c0"], "body": "x"}})).await;
    assert_refused(st, &body);
}

/// The suite runs where it says: PostgreSQL under the nextest pg profile, SQLite otherwise.
#[test]
fn the_ledger_runs_on_the_selected_backend() {
    let temp = tempfile::tempdir().unwrap();
    let db = backend::ledger(&temp.path().join("ledger.sqlite"));
    eprintln!("ledger backend: {}", db.backend());
    assert_eq!(db.backend(), backend::name());
    assert_eq!(backend::name() == "postgres", std::env::var("THEORYCRAFT_TEST_BACKEND").as_deref() == Ok("postgres"));
}

/// SQLite only: it upgrades a ledger file written before the cause column and before the migration journal (a
/// PostgreSQL ledger starts at the journal).
#[test]
fn pre_cause_database_migrates_and_reads_invalid_as_unspecified() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ledger.sqlite");
    drop(LedgerDb::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("DROP TABLE emcp_migrations;
        ALTER TABLE runs DROP COLUMN cause;
        ALTER TABLE runs DROP COLUMN analysis_ref;
        INSERT INTO runs (run_id, benchmark_id, benchmark_rev, arm, model, status, created_at)
        VALUES ('legacy', 'bench', 'v1', 'CONTROL', 'm', 'invalid', '2026-12-01')").unwrap();
    drop(conn);

    let db = LedgerDb::open(&path).unwrap();
    let run = db.get_run("legacy").unwrap().unwrap();
    assert_eq!(run.cause.as_deref(), Some("unspecified"));
    let listed = db.list_runs(None, None, None, None, None, Some("invalid"), None).unwrap();
    assert_eq!(listed[0].cause, run.cause);
}

#[tokio::test]
async fn empty_timeout_replaces_cached_official_score_and_partial_output_is_scored() {
    let srv = start_server().await;
    let post = |path: &str, body: Value| {
        let req = srv.client.post(format!("{}{path}", srv.base_url)).json(&body);
        async move { req.send().await.unwrap().error_for_status().unwrap().json::<Value>().await.unwrap() }
    };
    post("/api/v1/benchmarks", json!({"benchmark_id": "timeout", "type": "continuous_opt",
        "official_scorer": "bpb_weighted_eval", "official_scorer_direction": "lower"})).await;
    post("/api/v1/runs", json!({"run_id": "sample", "arm": "CONTROL", "benchmark_id": "timeout", "model": "m"})).await;
    let score = || post("/api/v1/benchmarks/timeout/score", json!({"model": "m", "scorer_id": "bpb_weighted_eval"}));
    assert_eq!(score().await["control_values"], json!([99.0]));

    let response: Value = srv.client.patch(format!("{}/api/v1/runs/sample/complete", srv.base_url))
        .json(&json!({"status": "timeout", "timed_out": false})).send().await.unwrap().json().await.unwrap();
    assert_eq!(response["status"], "ok");
    assert_eq!(response["timed_out"], true);
    assert_eq!(score().await["control_values"], json!([0.0]));
    let saved: f64 = srv.service.db.db()
        .query_one("SELECT value FROM run_scores WHERE run_id = 'sample' AND scorer_id = 'bpb_weighted_eval'", &[])
        .unwrap().get(0).unwrap();
    assert_eq!(saved, 0.0);

    post("/api/v1/runs/sample/outcomes", json!({"outcomes": [{"item_id":"partial", "split":"eval",
        "status":"passed", "numeric_value":3.5}]})).await;
    assert_eq!(score().await["control_values"], json!([3.5]));
}

#[tokio::test]
async fn validity_cutoff_preserves_old_waves_and_filters_mixed_cells() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"cutoff","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let t = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"cutoff"})).unwrap()).await.unwrap();
    let tid = t["theory_id"].as_str().unwrap();
    for (id, wave, arm) in [("old-control", Some("old"), "CONTROL"), ("later-treatment", Some("old"), tid),
                            ("other-control", Some("prior"), "CONTROL"),
                            ("old-treatment", Some("old"), tid), ("new-treatment", None, tid)] {
        service.record_run(serde_json::from_value(json!({"run_id":id,"benchmark_id":"cutoff","wave":wave,
            "arm":arm,"theory_id":(arm != "CONTROL").then_some(tid),"model":"gemini-test","status":"ok",
            "outcomes":[{"item_id":"a","status":"passed"}]})).unwrap()).unwrap();
    }
    srv.service.db.db().execute("UPDATE runs SET created_at = CASE WHEN run_id IN ('old-control','old-treatment')
        THEN '2026-12-07T23:59:59Z' ELSE '2026-12-08T00:00:00Z' END", &[]).unwrap();
    let a = service.rule_advice(tid).await.unwrap();
    let c = &a["cells"][0];
    assert_eq!((c["n_control"].as_u64(), c["n_treatment"].as_u64()), (Some(2), Some(2)), "{a}");
    assert_eq!(c["interleaved"], "legacy-reused");
    assert_eq!(a["no_interleaved_control"][0]["treatment_run_ids"], json!(["new-treatment"]));
    assert!(a["flags"].as_array().unwrap().contains(&json!("cutoff/gemini: reused-control")));
    assert_eq!(c["validity"], "legacy-ungated");
    assert!(a["flags"].to_string().contains("legacy-ungated"));
}

#[tokio::test]
async fn historical_reused_claude_controls_preserve_verdict_and_status() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    let conn = srv.service.db.db();
    for (bench, theories) in [
        ("frontier-spec-ab", &["TH-122", "TH-096", "TH-103"][..]),
        ("wave17-xmodel", &["TH-106", "TH-116"][..]),
    ] {
        service.create_benchmark(serde_json::from_value(json!({"benchmark_id":bench, "type":"spec_fidelity",
            "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher",
            "delta_min":0.05})).unwrap()).await.unwrap();
        for &tid in theories {
            service.create_theory(serde_json::from_value(json!({"theory_id":tid,"owner_question_id":"Q1","name":tid})).unwrap()).await.unwrap();
        }
        for arm in std::iter::once("CONTROL").chain(theories.iter().copied()) {
            for i in 0..4 {
                let control = arm == "CONTROL";
                let passed = if control { 2 } else { 8 } + i % 2;
                let outcomes: Vec<_> = (0..10).map(|n| json!({"item_id":format!("i{n}"),
                    "status":if n < passed {"passed"} else {"failed"}})).collect();
                let id = format!("{bench}-{arm}-{i}");
                service.record_run(serde_json::from_value(json!({"run_id":id,"benchmark_id":bench,
                    "wave":if control {"prior-launch"} else {bench}, "arm":arm,
                    "theory_id":(!control).then_some(arm),"model":"claude-test","outcomes":outcomes})).unwrap()).unwrap();
                conn.execute("UPDATE runs SET created_at = ? WHERE run_id = ?",
                    &[(if control {"2026-12-05T12:00:00Z"} else {"2026-12-07T23:59:59Z"}).into(), id.as_str().into()]).unwrap();
            }
        }
        for &tid in theories {
            service.create_theory(serde_json::from_value(json!({"theory_id":tid,"name":tid,"status":"accepted",
                "status_log":{"author":"fixture","run_ids":[format!("{bench}-{tid}-0")],"body":"historical gain"}})).unwrap()).await.unwrap();
            let a = service.rule_advice(tid).await.unwrap();
            assert_eq!(a["current_status"], "accepted");
            assert_eq!(a["cells"][0]["verdict"], "ACCEPT", "{a}");
            assert_eq!(a["cells"][0]["interleaved"], "legacy-reused");
            assert_eq!(a["cells"][0]["instrument"], "unversioned");
            assert_eq!(a["cells"][0]["task_subset"], "all");
            assert!(a["flags"].as_array().unwrap().iter().any(|f| f.as_str().unwrap().ends_with(": unversioned")));
            assert!(a["flags"].as_array().unwrap().contains(&json!(format!("{bench}/claude: reused-control"))));
            assert_eq!(a["pooled"]["k"], 1);
        }
    }
    assert_eq!(service.status_guard().await.unwrap()["unbacked"], json!([]));
}

#[tokio::test]
async fn pairing_overrides_wave_and_includes_exactly_six_hours() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"pairs","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let t = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"pairs"})).unwrap()).await.unwrap();
    let tid = t["theory_id"].as_str().unwrap();
    let conn = srv.service.db.db();
    for (id, wave, paired, created) in [
        ("control", "prior", None, "2026-12-07T18:00:00Z"),
        ("stale", "launch", None, "2026-12-07T17:59:59Z"),
        ("paired", "launch", Some("control"), "2026-12-08T00:00:00Z"),
        ("too-late", "launch", Some("stale"), "2026-12-08T00:00:00Z"),
        ("wrong-id", "launch", Some("missing"), "2026-12-08T00:00:00Z"),
        ("unpaired", "other", None, "2026-12-08T00:00:00Z"),
    ] {
        let control = ["control","stale"].contains(&id);
        service.record_run(serde_json::from_value(json!({"run_id":id,"benchmark_id":"pairs","wave":wave,
            "arm":if control {"CONTROL"} else {tid},"theory_id":(!control).then_some(tid),"model":if control {"claude-control"} else {"claude-treatment"},
            "paired_control_run_id":paired,"outcomes":[{"item_id":"a","status":"passed"}]})).unwrap()).unwrap();
        conn.execute("UPDATE runs SET created_at = ? WHERE run_id = ?", &[created.into(), id.into()]).unwrap();
    }
    let a = service.rule_advice(tid).await.unwrap();
    assert_eq!(a["cells"][0]["interleaved"], true);
    assert_eq!(a["cells"][0]["n_treatment"], 1, "{a}");
    assert_eq!(a["cells"][0]["n_control"], 1);
    assert_eq!(a["no_interleaved_control"][0]["n_treatment"], 3);
}

#[tokio::test]
async fn paired_controls_and_invalid_counts_stay_in_their_tagged_cell() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"split","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let t = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"split"})).unwrap()).await.unwrap();
    let tid = t["theory_id"].as_str().unwrap();
    for (id, instrument, subset, control, invalid) in [
        ("baseline","i1","all",true,false), ("valid","i1","all",false,false),
        ("other-instrument","i2","all",false,false), ("other-subset","i1","short",false,false),
        ("voided","i2","void",false,true), ("invalid-control","i2","void",true,true),
    ] {
        let req = json!({"run_id":id,"benchmark_id":"split","wave":"trial","model":"claude-a",
            "arm":if control {"CONTROL"} else {tid},"theory_id":(!control).then_some(tid),
            "tags":{"instrument":instrument,"task_subset":subset},"paired_control_run_id":(!control).then_some("baseline"),
            "status":if invalid {"invalid"} else {"ok"},"timed_out":invalid,"cause":invalid.then_some("infra_failure"),
            "outcomes":[{"item_id":"a","status":"passed"}]});
        service.record_run(serde_json::from_value(req).unwrap()).unwrap();
    }
    service.record_gate(serde_json::from_value(json!({"gate_id":"g","benchmark_id":"split","wave":"trial",
        "kind":"smoke","passed":true,"run_ids":["baseline"],"reason":"smoke","evidence_path":"report"})).unwrap()).unwrap();
    let a = service.rule_advice(tid).await.unwrap();
    let cells = a["cells"].as_array().unwrap();
    assert_eq!(cells.len(), 2, "{a}");
    let matched = cells.iter().find(|c| c["instrument"] == "i1").unwrap();
    assert_eq!(matched["n_control"], 1);
    assert_eq!(matched["n_treatment"], 1);
    assert!(matched.get("excluded_invalid").is_none());
    let voided = cells.iter().find(|c| c["task_subset"] == "void").unwrap();
    assert_eq!(voided["verdict"], "VOIDED");
    assert_eq!(voided["n_control"], 0);
    assert_eq!(voided["timed_out"], json!({"control":1,"treatment":1}));
    assert_eq!(voided["excluded_invalid"]["control"], 1);
    assert_eq!(voided["excluded_invalid"]["treatment"], 1);
    let notes = a["no_interleaved_control"].as_array().unwrap();
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|n| n["n_control"] == 0));
}

#[tokio::test]
async fn a_second_instrument_cannot_change_a_control_dependent_score() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"gap","type":"spec_fidelity",
        "version":"v1","official_scorer":"log_gap_score","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let t = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"gap"})).unwrap()).await.unwrap();
    let tid = t["theory_id"].as_str().unwrap();
    let record = |id: &str, instrument: &str, arm: &str, passed: usize| {
        let outcomes: Vec<_> = (0..10).map(|i| json!({"item_id":format!("t{i}"),
            "status":if i < passed {"passed"} else {"failed"}})).collect();
        service.record_run(serde_json::from_value(json!({"run_id":id,"benchmark_id":"gap","wave":"w",
            "model":"claude-a","arm":arm,"theory_id":(arm != "CONTROL").then_some(tid),
            "tags":{"instrument":instrument,"task_subset":"all"},"outcomes":outcomes})).unwrap()).unwrap();
    };
    for i in 0..4 {
        record(&format!("c{i}"), "first", "CONTROL", 2);
        record(&format!("t{i}"), "first", tid, 8);
    }
    service.record_gate(serde_json::from_value(json!({"gate_id":"g","benchmark_id":"gap","wave":"w",
        "kind":"smoke","passed":true,"run_ids":["c0"],"reason":"smoke","evidence_path":"report"})).unwrap()).unwrap();
    let before = service.rule_advice(tid).await.unwrap();
    let delta = before["cells"][0]["delta_signed"].as_f64().unwrap();
    assert!(delta > 0.0);
    record("noisy", "second", "CONTROL", 10);
    let after = service.rule_advice(tid).await.unwrap();
    assert_eq!(after["cells"][0]["delta_signed"], delta);
}

#[tokio::test]
async fn hidden_pass_rate_ceiling_uses_every_ok_arm_in_the_cell() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"queries","type":"spec_fidelity",
        "version":"v2","official_scorer":"hidden_s_test","delta_min":0.01})).unwrap()).await.unwrap();
    let theory = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"queries"})).unwrap()).await.unwrap();
    let tid = theory["theory_id"].as_str().unwrap();
    for (arm, model, subset, passed, status) in [
        ("CONTROL","gemini-a","all",714,"ok"), (tid,"gemini-a","all",714,"ok"),
        ("other","gemini-b","all",715,"ok"), ("excluded","gemini-a","all",739,"invalid"),
        ("different","gemini-a","short",739,"ok"), ("pilot","gemini-b","all",739,"ok"),
    ] {
        let mut outcomes: Vec<_> = (0..739).map(|i| json!({"item_id":i.to_string(),"split":"hidden",
            "status":if i < passed {"passed"} else {"failed"}})).collect();
        outcomes.push(json!({"item_id":"public","split":"public","status":"passed"}));
        service.record_run(serde_json::from_value(json!({"run_id":arm,"benchmark_id":"queries","wave":"trial",
            "model":model,"arm":arm,"theory_id":(arm != "CONTROL").then_some(arm),"tags":{"task_subset":subset,"stage":if arm == "pilot" {"pilot"} else {"scored"}},
            "status":status,"cause":(status == "invalid").then_some("infra_failure"),"outcomes":outcomes})).unwrap()).unwrap();
    }
    service.record_gate(serde_json::from_value(json!({"gate_id":"g","benchmark_id":"queries","wave":"trial",
        "kind":"smoke","passed":true,"run_ids":["CONTROL"],"reason":"smoke","evidence_path":"report"})).unwrap()).unwrap();
    let advice = service.rule_advice(tid).await.unwrap();
    let cell = &advice["cells"][0];
    assert_eq!(cell["attainable_ceiling"], 715.0/739.0);
    assert!((cell["headroom"].as_f64().unwrap() - 0.0013).abs() < 0.0001);
    assert_eq!(cell["saturated"], true);
    assert_eq!(cell["models"], json!(["gemini-a"]));
    // A stored rejection resting solely on this saturated, unharmed cell needs review.
    srv.service.db.db().execute("UPDATE theories SET status = 'rejected' WHERE theory_id = ?", &[tid.into()]).unwrap();
    assert_eq!(service.status_guard().await.unwrap()["unbacked"][0]["theory_id"], tid);
}

#[tokio::test]
async fn continuous_composite_uses_its_maximum_and_strict_threshold() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"literature","type":"continuous_opt",
        "official_scorer":"lit_discovery_eval","delta_min":0.2})).unwrap()).await.unwrap();
    let theory = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"literature"})).unwrap()).await.unwrap();
    let tid = theory["theory_id"].as_str().unwrap();
    for arm in ["CONTROL", tid] {
        service.record_run(serde_json::from_value(json!({"run_id":arm,"benchmark_id":"literature","wave":"trial",
            "model":"gemini-a","arm":arm,"theory_id":(arm == tid).then_some(tid),
            "outcomes":[{"item_id":"task","status":"failed","numeric_value":0.8}]})).unwrap()).unwrap();
    }
    service.record_gate(serde_json::from_value(json!({"gate_id":"g","benchmark_id":"literature","wave":"trial",
        "kind":"smoke","passed":true,"run_ids":["CONTROL"],"reason":"smoke","evidence_path":"report"})).unwrap()).unwrap();
    let advice = service.rule_advice(tid).await.unwrap();
    let cell = &advice["cells"][0];
    assert_eq!(cell["attainable_ceiling"], 1.0);
    assert!((cell["headroom"].as_f64().unwrap() - 0.2).abs() < 1e-14);
    assert_eq!(cell["saturated"], false);
}

/// an ungated cell keeps its pre-gate counts, says which gate is missing, and names a gate scope that, once
/// recorded exactly as given, makes the cell counted. Shaped like TH-116's promql wave21 cell: six controls and six
/// treatments after the cutoff in one wave, a smoke run in a separate -smoke wave, and no gate record.
#[tokio::test]
async fn ungated_promql_wave_names_its_missing_gate_and_recording_it_counts_the_cell() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"promql","type":"spec_fidelity",
        "version":"v2","official_scorer":"overall_pass_rate","official_scorer_direction":"higher","delta_min":0.05})).unwrap()).await.unwrap();
    service.create_theory(serde_json::from_value(json!({"theory_id":"TH-116","owner_question_id":"Q1","name":"bon2",
        "scope":{"smoke_counts":false}})).unwrap()).await.unwrap();
    let conn = srv.service.db.db();
    let record = |id: String, arm: &str, wave: &str, stage: &str, passed: usize, minute: usize| {
        let outcomes: Vec<_> = (0..10).map(|n| json!({"item_id":format!("q{n}"),
            "status":if n < passed {"passed"} else {"failed"}})).collect();
        service.record_run(serde_json::from_value(json!({"run_id":id,"benchmark_id":"promql","wave":wave,"arm":arm,
            "theory_id":(arm != "CONTROL").then_some(arm),"model":"gemini-2.5-pro","tags":{"stage":stage},
            "outcomes":outcomes})).unwrap()).unwrap();
        conn.execute("UPDATE runs SET created_at = ? WHERE run_id = ?",
            &[format!("2026-12-08T07:{minute:02}:00Z").into(), id.as_str().into()]).unwrap();
    };
    record("run-001092".into(), "TH-116", "wave21-smoke", "smoke", 7, 10);
    for i in 0..6 {
        record(format!("run-00110{i}"), "CONTROL", "wave21-promql-v2", "scored", 4 + i % 2, 49 + i);
        record(format!("run-00111{}", i + 1), "TH-116", "wave21-promql-v2", "scored", 7 + i % 2, 49 + i);
    }
    let advice = service.rule_advice("TH-116").await.unwrap();
    let cell = &advice["cells"][0];
    assert_eq!(cell["verdict"], "ungated", "{advice}");
    assert_eq!((cell["n_control"].as_u64(), cell["n_treatment"].as_u64()), (Some(0), Some(0)), "{cell}");
    assert_eq!((cell["n_control_ungated"].as_u64(), cell["n_treatment_ungated"].as_u64()), (Some(6), Some(6)), "{cell}");
    assert_eq!(cell["run_ids"].as_array().unwrap().len(), 12, "{cell}");
    assert_eq!(cell["ungated_reason"], "no passed smoke gate for wave wave21-promql-v2 (benchmark promql, rev v2, family gemini, \
        instrument unversioned, subset all)");
    let wanted = json!({"kind":"smoke","wave":"wave21-promql-v2","benchmark_id":"promql","benchmark_rev":"v2",
        "model_family":"gemini","instrument":"unversioned","task_subset":"all"});
    assert_eq!(cell["needed_gates"], json!([wanted]), "the smoke-wave run is not a gate and does not cover the cell");
    assert_eq!(advice["excluded_stage"]["smoke"], 1);

    // Record exactly the named scope: the cell is counted, and the ungated fields are gone.
    let mut gate = wanted.clone();
    for (k, v) in [("gate_id", json!("wave21-promql-v2-smoke")), ("passed", json!(true)), ("run_ids", json!([])),
                   ("evidence_path", json!("experiments/wave21")), ("reason", json!("smoke passed"))] {
        gate[k] = v;
    }
    service.record_gate(serde_json::from_value(gate).unwrap()).unwrap();
    let advice = service.rule_advice("TH-116").await.unwrap();
    let cell = &advice["cells"][0];
    assert_ne!(cell["verdict"], "ungated", "{advice}");
    assert_eq!((cell["n_control"].as_u64(), cell["n_treatment"].as_u64()), (Some(6), Some(6)), "{cell}");
    for key in ["n_control_ungated", "n_treatment_ungated", "ungated_reason", "needed_gates"] {
        assert!(cell.get(key).is_none(), "{key} on a counted cell: {cell}");
    }
}

/// a tool_mediated theory whose wave has a passed smoke gate but no canary names the canary as missing, and
/// asks only for the canary; a failed gate in scope is named too. Recording the canary counts the cell.
#[tokio::test]
async fn ungated_tool_mediated_cell_names_the_missing_canary() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"tools","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let t = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"tools","tool_mediated":true})).unwrap()).await.unwrap();
    let tid = t["theory_id"].as_str().unwrap();
    for i in 0..3 {
        for arm in ["CONTROL", tid] {
            service.record_run(serde_json::from_value(json!({"run_id":format!("{arm}-{i}"),"benchmark_id":"tools","wave":"w",
                "arm":arm,"theory_id":(arm != "CONTROL").then_some(tid),"model":"claude-x","tags":{"instrument":"i1"},
                "outcomes":[{"item_id":"a","status":if arm == "CONTROL" {"failed"} else {"passed"}}]})).unwrap()).unwrap();
        }
    }
    let gate = |id: &str, kind: &str, passed: bool| serde_json::from_value(json!({"gate_id":id,"benchmark_id":"tools","wave":"w",
        "kind":kind,"passed":passed,"run_ids":["CONTROL-0"],"reason":"checked","evidence_path":"report"})).unwrap();
    service.record_gate(gate("smoke", "smoke", true)).unwrap();
    service.record_gate(gate("bad-canary", "canary", false)).unwrap();
    let advice = service.rule_advice(tid).await.unwrap();
    let cell = &advice["cells"][0];
    assert_eq!(cell["verdict"], "ungated", "{advice}");
    assert_eq!((cell["n_control_ungated"].as_u64(), cell["n_treatment_ungated"].as_u64()), (Some(3), Some(3)), "{cell}");
    assert_eq!(cell["ungated_reason"], "no passed canary gate (the theory is tool_mediated: a passed smoke gate covers it, \
        the canary is missing) for wave w (benchmark tools, rev v1, family claude, instrument i1, subset all); recorded but not passed: bad-canary");
    assert_eq!(cell["needed_gates"], json!([{"kind":"canary","wave":"w","benchmark_id":"tools","benchmark_rev":"v1",
        "model_family":"claude","instrument":"i1","task_subset":"all"}]));
    service.record_gate(gate("canary", "canary", true)).unwrap();
    let cell = &service.rule_advice(tid).await.unwrap()["cells"][0];
    assert_eq!((cell["n_control"].as_u64(), cell["n_treatment"].as_u64()), (Some(3), Some(3)), "{cell}");
    assert!(cell.get("ungated_reason").is_none(), "{cell}");
}

/// runs without a wave need a gate citing them with the theory; the needed gate lists the treatments and their
/// paired control, and recording it as given counts the cell.
#[tokio::test]
async fn ungated_cell_without_a_wave_names_a_run_scoped_gate() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"nowave","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let t = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"nowave"})).unwrap()).await.unwrap();
    let tid = t["theory_id"].as_str().unwrap();
    for (id, control) in [("base", true), ("t1", false), ("t2", false)] {
        service.record_run(serde_json::from_value(json!({"run_id":id,"benchmark_id":"nowave","model":"gpt-5",
            "arm":if control {"CONTROL"} else {tid},"theory_id":(!control).then_some(tid),
            "paired_control_run_id":(!control).then_some("base"),"outcomes":[{"item_id":"a","status":"passed"}]})).unwrap()).unwrap();
    }
    let cell = service.rule_advice(tid).await.unwrap()["cells"][0].clone();
    assert_eq!(cell["verdict"], "ungated", "{cell}");
    assert_eq!((cell["n_control_ungated"].as_u64(), cell["n_treatment_ungated"].as_u64()), (Some(1), Some(2)), "{cell}");
    assert_eq!(cell["ungated_reason"], format!("no passed smoke gate for runs base, t1, t2 of theory {tid} (benchmark nowave, \
        rev v1, family gpt, instrument unversioned, subset all)"));
    let wanted = json!({"kind":"smoke","run_ids":["base","t1","t2"],"theory_id":tid,"benchmark_id":"nowave",
        "benchmark_rev":"v1","model_family":"gpt","instrument":"unversioned","task_subset":"all"});
    assert_eq!(cell["needed_gates"], json!([wanted.clone()]));
    let mut gate = wanted;
    for (k, v) in [("gate_id", json!("g")), ("passed", json!(true)), ("evidence_path", json!("r")), ("reason", json!("ok"))] {
        gate[k] = v;
    }
    service.record_gate(serde_json::from_value(gate).unwrap()).unwrap();
    let cell = &service.rule_advice(tid).await.unwrap()["cells"][0];
    assert_eq!((cell["n_control"].as_u64(), cell["n_treatment"].as_u64()), (Some(1), Some(2)), "{cell}");
    assert!(cell.get("needed_gates").is_none(), "{cell}");
}

#[test]
fn theory_view_renders_advice_and_coded_refusals() {
    let output = std::process::Command::new("node")
        .arg("tests/advice_view.cjs")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output().expect("run viewer fixture");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[tokio::test]
async fn question_rollout_logs_the_allocated_run_and_still_rejects_unknown_ids() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_validity_rules(false);
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"rollout","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let mut req = json!({"benchmark_id":"rollout","arm":"CONTROL"});
    let saved = service.record_run(serde_json::from_value(req.clone()).unwrap()).unwrap();
    let run_field = format!("run_id={}", saved["run_id"].as_str().unwrap());
    let warnings = WARNINGS.lock().unwrap();
    let log = std::str::from_utf8(&warnings).unwrap();
    let warning = log.lines().find(|line| line.split_whitespace().any(|field| field == "benchmark_id=rollout"))
        .unwrap_or_else(|| panic!("missing rollout benchmark warning in {log:?}"));
    for field in ["WARN", "code=\"question_required\"", &run_field] {
        assert!(warning.split_whitespace().any(|word| word == field), "{warning}");
    }
    drop(warnings);
    req["tags"] = json!({"question":"Q7"});
    assert!(service.record_run(serde_json::from_value(req).unwrap()).unwrap_err().to_string().contains("unknown tags.question"));
}

fn class_bench(id: &str, scorer: &str, class: Option<&str>) -> serde_json::Value {
    let mut v = json!({"benchmark_id": id, "type": "spec_fidelity", "version": "v1", "official_scorer": scorer, "official_scorer_direction": "higher"});
    if let Some(c) = class { v["measurement_class"] = json!(c); }
    v
}

#[tokio::test]
async fn measurement_class_decides_which_scorer_may_be_official() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    // a class and a fitting scorer are accepted and listed
    service.create_benchmark(serde_json::from_value(class_bench("cls-bin", "jeffreys_net_bits", Some("binary_battery"))).unwrap()).await.unwrap();
    let list = service.list_benchmarks(None, None).unwrap();
    let b = list["benchmarks"].as_array().unwrap().iter().find(|b| b["benchmark_id"] == "cls-bin").unwrap();
    assert_eq!(b["measurement_class"], "binary_battery");
    // a scorer that does not fit the class is refused at creation, and an unknown class too
    let e = service.create_benchmark(serde_json::from_value(class_bench("cls-bad", "overall_pass_rate", Some("binary_battery"))).unwrap()).await.unwrap_err();
    assert!(e.to_string().contains("cannot be the official scorer of a binary_battery benchmark"), "{e}");
    let e = service.create_benchmark(serde_json::from_value(class_bench("cls-bad", "jeffreys_net_bits", Some("fancy"))).unwrap()).await.unwrap_err();
    assert!(e.to_string().contains("measurement_class must be one of"), "{e}");
    // an unclassified benchmark keeps working with any scorer, and is reported by the guard until classified
    service.create_benchmark(serde_json::from_value(class_bench("cls-none", "overall_pass_rate", None)).unwrap()).await.unwrap();
    assert_eq!(service.status_guard().await.unwrap()["unclassified"], json!(["cls-none"]));
    // classifying needs the current official scorer to fit
    let e = service.set_measurement_class("cls-none", serde_json::from_value(json!({"measurement_class": "binary_battery"})).unwrap()).unwrap_err();
    assert!(e.to_string().contains("cannot be the official scorer of"), "{e}");
    service.register_scorer("cls-none", serde_json::from_value(json!({"scorer_id": "jeffreys_net_bits"})).unwrap()).await.unwrap();
    service.set_official_scorer("cls-none", serde_json::from_value(json!({"scorer_id": "jeffreys_net_bits"})).unwrap()).await.unwrap();
    service.set_measurement_class("cls-none", serde_json::from_value(json!({"measurement_class": "binary_battery"})).unwrap()).unwrap();
    assert_eq!(service.status_guard().await.unwrap()["unclassified"], json!([]));
    // once classified, promoting a scorer that does not fit is refused
    service.register_scorer("cls-none", serde_json::from_value(json!({"scorer_id": "overall_pass_rate"})).unwrap()).await.unwrap();
    let e = service.set_official_scorer("cls-none", serde_json::from_value(json!({"scorer_id": "overall_pass_rate"})).unwrap()).await.unwrap_err();
    assert!(e.to_string().contains("cannot be the official scorer of a binary_battery benchmark"), "{e}");
}

#[tokio::test]
async fn benchmark_class_is_required_on_create_when_the_switch_is_on() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone()).with_require_benchmark_class(true);
    let e = service.create_benchmark(serde_json::from_value(class_bench("cls-req", "jeffreys_net_bits", None)).unwrap()).await.unwrap_err();
    assert_eq!(e.to_string().trim_start_matches("bad request: "), "measurement_class is required: binary_battery, continuous or judge_rubric", "{e}");
    service.create_benchmark(serde_json::from_value(class_bench("cls-req", "jeffreys_net_bits", Some("binary_battery"))).unwrap()).await.unwrap();
}

#[tokio::test]
async fn inference_engine_changes_how_a_cell_interval_is_made() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"eng","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    let t = service.create_theory(serde_json::from_value(json!({"owner_question_id":"Q1","name":"eng"})).unwrap()).await.unwrap();
    let tid = t["theory_id"].as_str().unwrap();
    // five controls pass 2-4 of 10 items, five treatment runs pass 7-9 of 10
    for (i, (arm, passed)) in [("CONTROL", 2), ("CONTROL", 3), ("CONTROL", 3), ("CONTROL", 4), ("CONTROL", 2),
                               (tid, 7), (tid, 8), (tid, 8), (tid, 9), (tid, 7)].into_iter().enumerate() {
        let outcomes: Vec<_> = (0..10).map(|k| json!({"item_id": format!("i{k}"), "status": if k < passed { "passed" } else { "failed" }})).collect();
        service.record_run(serde_json::from_value(json!({"run_id": format!("e{i}"), "benchmark_id": "eng", "arm": arm,
            "theory_id": (arm != "CONTROL").then_some(tid), "model": "gemini-test", "status": "ok", "outcomes": outcomes})).unwrap()).unwrap();
    }
    let cell = |a: &serde_json::Value| a["cells"][0].clone();
    let welch = cell(&service.rule_advice(tid).await.unwrap());
    assert_eq!((welch["inference_engine"].as_str(), welch["inference_method"].as_str()), (Some("welch_t"), Some("welch_t")), "{welch}");
    assert_eq!(welch["cliffs_delta"], 1.0);
    assert!(service.set_inference_engine("eng", serde_json::from_value(json!({"inference_engine": "nope"})).unwrap()).unwrap_err().to_string().contains("must be one of"));
    for (engine, p_max) in [("hodges_lehmann", 0.05), ("cluster_bootstrap", 0.05)] {
        service.set_inference_engine("eng", serde_json::from_value(json!({"inference_engine": engine})).unwrap()).unwrap();
        let c = cell(&service.rule_advice(tid).await.unwrap());
        assert_eq!(c["inference_method"], engine, "{c}");
        assert!(c["p_value"].as_f64().unwrap() < p_max, "{c}");
        assert_eq!(c["cliffs_delta"], 1.0, "{c}");
        let [lo, hi] = [c["ci90"][0].as_f64().unwrap(), c["ci90"][1].as_f64().unwrap()];
        assert!(0.3 < lo && lo < hi && hi < 0.7, "{c}");
    }
    let list = service.list_benchmarks(None, None).unwrap();
    assert_eq!(list["benchmarks"][0]["inference_engine"], "cluster_bootstrap");
}

#[tokio::test]
async fn control_profile_reports_spread_crash_tail_and_headroom_and_control_type_is_settable() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"prof","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    // six controls: five cluster at 8-9 of 10 items, one collapses to 1
    for (i, passed) in [8, 8, 9, 8, 9, 1].into_iter().enumerate() {
        let outcomes: Vec<_> = (0..10).map(|k| json!({"item_id": format!("i{k}"), "status": if k < passed { "passed" } else { "failed" }})).collect();
        service.record_run(serde_json::from_value(json!({"run_id": format!("p{i}"), "benchmark_id": "prof", "arm": "CONTROL",
            "model": "gemini-test", "status": "ok", "outcomes": outcomes})).unwrap()).unwrap();
    }
    let summary = service.get_controls_summary(Some("gemini-test"), Some("prof"), None, None).await.unwrap();
    let c = &summary["controls"][0];
    assert_eq!(c["control_type"], "stochastic", "{c}");
    let p = &c["control_profile"];
    assert_eq!(p["n"], 6, "{p}");
    assert_eq!(p["crash_tail_n"], 1, "{p}");
    assert!(p["crash_tail_rate"].as_f64().unwrap() > 0.16 && p["crash_tail_rate"].as_f64().unwrap() < 0.17, "{p}");
    assert_eq!(p["multimodal_hint"], true, "{p}");
    // headroom is the pass-rate ceiling (1.0) minus the control mean (0.7166...)
    assert!((p["headroom"].as_f64().unwrap() - (1.0 - 43.0 / 60.0)).abs() < 1e-3, "{p}");
    assert!(service.set_control_type("prof", serde_json::from_value(json!({"control_type": "sometimes"})).unwrap()).unwrap_err().to_string().contains("must be stochastic or deterministic"));
    service.set_control_type("prof", serde_json::from_value(json!({"control_type": "deterministic"})).unwrap()).unwrap();
    let list = service.list_benchmarks(None, None).unwrap();
    assert_eq!(list["benchmarks"][0]["control_type"], "deterministic");
}

#[tokio::test]
async fn n_req_estimates_trials_and_tiers_the_benchmark() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"nreq","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher","delta_min":0.1})).unwrap()).await.unwrap();
    // ten tight controls (SD about 0.03 on the pass rate): a small effect is resolvable with few runs
    for (i, passed) in [50, 51, 49, 50, 52, 48, 50, 51, 49, 50].into_iter().enumerate() {
        let outcomes: Vec<_> = (0..100).map(|k| json!({"item_id": format!("i{k}"), "status": if k < passed { "passed" } else { "failed" }})).collect();
        service.record_run(serde_json::from_value(json!({"run_id": format!("n{i}"), "benchmark_id": "nreq", "arm": "CONTROL",
            "model": "gemini-test", "status": "ok", "outcomes": outcomes})).unwrap()).unwrap();
    }
    let summary = service.get_controls_summary(Some("gemini-test"), Some("nreq"), None, None).await.unwrap();
    let n = &summary["controls"][0]["control_profile"]["n_req"];
    assert_eq!(n["tier"], "quick_screening", "{n}");
    let need = n["n_treatment_required"].as_u64().unwrap();
    assert!((2..=5).contains(&need), "{n}");
    // without delta_min there is nothing to size against
    service.set_benchmark_delta_min("nreq", serde_json::from_value(json!({"delta_min": null})).unwrap()).unwrap();
    let summary = service.get_controls_summary(Some("gemini-test"), Some("nreq"), None, None).await.unwrap();
    assert_eq!(summary["controls"][0]["control_profile"]["n_req"]["n_treatment_required"], serde_json::Value::Null);
    // a large spread against a small delta_min needs more controls than exist
    service.set_benchmark_delta_min("nreq", serde_json::from_value(json!({"delta_min": 0.002})).unwrap()).unwrap();
    let summary = service.get_controls_summary(Some("gemini-test"), Some("nreq"), None, None).await.unwrap();
    let n = &summary["controls"][0]["control_profile"]["n_req"];
    assert_eq!((n["tier"].as_str(), n["n_treatment_required"].is_null()), (Some("exhaustive_proof"), true), "{n}");
}

#[tokio::test]
async fn a_bounded_deterministic_score_may_be_continuous_with_the_literature_scorer() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    service.create_benchmark(serde_json::from_value(class_bench("cls-lit", "lit_discovery_eval", Some("continuous"))).unwrap()).await.unwrap();
    service.create_benchmark(serde_json::from_value(class_bench("cls-lit2", "lit_discovery_eval", Some("judge_rubric"))).unwrap()).await.unwrap();
    let e = service.create_benchmark(serde_json::from_value(class_bench("cls-lit3", "lit_discovery_eval", Some("binary_battery"))).unwrap()).await.unwrap_err();
    assert!(e.to_string().contains("cannot be the official scorer of"), "{e}");
}

#[tokio::test]
async fn a_pool_theory_count_may_be_a_continuous_benchmark_with_a_per_run_ceiling() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    service.create_benchmark(serde_json::from_value(class_bench("cls-yield", "theories_extracted", Some("continuous"))).unwrap()).await.unwrap();
    let s = srv.service.db.get_scorer("cls-yield", "theories_extracted").unwrap().unwrap();
    assert_eq!(s.floor_kind, "data_dependent", "{s:?}");
    let e = service.create_benchmark(serde_json::from_value(class_bench("cls-yield2", "theories_extracted", Some("binary_battery"))).unwrap()).await.unwrap_err();
    assert!(e.to_string().contains("cannot be the official scorer of"), "{e}");
}

#[tokio::test]
async fn a_pool_theory_count_ranks_with_each_runs_own_ceiling() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    service.create_benchmark(serde_json::from_value(class_bench("yield-rank", "theories_extracted", Some("continuous"))).unwrap()).await.unwrap();
    for (i, passed) in [3, 5].into_iter().enumerate() {
        let outcomes: Vec<_> = (0..8).map(|k| json!({"item_id": format!("th{k}"), "status": if k < passed { "passed" } else { "failed" }})).collect();
        service.record_run(serde_json::from_value(json!({"run_id": format!("y{i}"), "benchmark_id": "yield-rank", "arm": "CONTROL",
            "model": "gemini-test", "status": "ok", "outcomes": outcomes})).unwrap()).unwrap();
    }
    let summary = service.get_controls_summary(Some("gemini-test"), Some("yield-rank"), None, None).await.unwrap();
    let c = &summary["controls"][0];
    assert_eq!(c["floor_kind"], "data_dependent", "{c}");
    let p = &c["progress"];
    assert_eq!((p["floor"].as_f64(), p["ceiling"].as_f64()), (Some(0.0), Some(8.0)), "{p}");
}

#[tokio::test]
async fn a_scorer_declares_its_meaningful_zero_and_controls_and_cells_report_progress_on_it() {
    let srv = start_server().await;
    let service = LedgerService::new(srv.service.db.clone(), srv.service.scorers.clone());
    // jeffreys_net_bits is data_dependent: its floor is the all-fail bit total, which is NOT zero
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"zero","type":"spec_fidelity",
        "version":"v1","official_scorer":"jeffreys_net_bits","official_scorer_direction":"higher","measurement_class":"binary_battery"})).unwrap()).await.unwrap();
    let s = srv.service.db.get_scorer("zero", "jeffreys_net_bits").unwrap().unwrap();
    assert_eq!(s.floor_kind, "data_dependent", "{s:?}");
    for (i, passed) in [4, 5, 5, 6, 5, 4].into_iter().enumerate() {
        let outcomes: Vec<_> = (0..10).map(|k| json!({"item_id": format!("t{k}"), "status": if k < passed { "passed" } else { "failed" }})).collect();
        service.record_run(serde_json::from_value(json!({"run_id": format!("z{i}"), "benchmark_id": "zero", "arm": "CONTROL",
            "model": "gemini-test", "status": "ok", "outcomes": outcomes})).unwrap()).unwrap();
    }
    let summary = service.get_controls_summary(Some("gemini-test"), Some("zero"), None, None).await.unwrap();
    let c = &summary["controls"][0];
    assert_eq!(c["floor_kind"], "data_dependent", "{c}");
    let p = &c["progress"];
    assert!(p["floor"].as_f64().unwrap() < 0.0 && p["ceiling"].as_f64().unwrap() > 0.0, "{p}");
    let (m, lo, hi) = (p["control_median"].as_f64().unwrap(), p["control_min"].as_f64().unwrap(), p["control_max"].as_f64().unwrap());
    assert!(lo <= m && m <= hi && lo > 0.0 && hi < 1.0, "{p}");

    // a fixed 0..1 scorer reports progress equal to its own value
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"rate","type":"spec_fidelity",
        "version":"v1","official_scorer":"overall_pass_rate","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    for (i, passed) in [5, 6].into_iter().enumerate() {
        let outcomes: Vec<_> = (0..10).map(|k| json!({"item_id": format!("t{k}"), "status": if k < passed { "passed" } else { "failed" }})).collect();
        service.record_run(serde_json::from_value(json!({"run_id": format!("r{i}"), "benchmark_id": "rate", "arm": "CONTROL",
            "model": "gemini-test", "status": "ok", "outcomes": outcomes})).unwrap()).unwrap();
    }
    let summary = service.get_controls_summary(Some("gemini-test"), Some("rate"), None, None).await.unwrap();
    assert_eq!(summary["controls"][0]["floor_kind"], "fixed");
    assert_eq!(summary["controls"][0]["progress"]["control_median"], summary["controls"][0]["median"]);

    // speedup_eval has no meaningful zero: no progress
    service.create_benchmark(serde_json::from_value(json!({"benchmark_id":"fast","type":"continuous_opt",
        "version":"v1","official_scorer":"speedup_eval","official_scorer_direction":"higher"})).unwrap()).await.unwrap();
    service.record_run(serde_json::from_value(json!({"run_id": "f0", "benchmark_id": "fast", "arm": "CONTROL", "model": "gemini-test", "status": "ok",
        "outcomes": [{"item_id": "a", "status": "passed", "numeric_value": 3.0}]})).unwrap()).unwrap();
    let summary = service.get_controls_summary(Some("gemini-test"), Some("fast"), None, None).await.unwrap();
    assert_eq!(summary["controls"][0]["floor_kind"], "none");
    assert!(summary["controls"][0]["progress"].is_null(), "{}", summary["controls"][0]);
}

#[tokio::test]
async fn an_inconsistent_scorer_contract_is_refused() {
    use emcp_ledger::scorers::check_bounds_contract;
    assert!(check_bounds_contract("s", "fixed", Some(0.0), Some(1.0)).is_ok());
    assert!(check_bounds_contract("s", "fixed", Some(2.0), Some(0.0)).is_ok(), "a lower-is-better scale runs high to low");
    assert!(check_bounds_contract("s", "data_dependent", None, None).is_ok());
    assert!(check_bounds_contract("s", "none", None, None).is_ok());
    for bad in [("fixed", None, Some(1.0)), ("fixed", Some(1.0), Some(1.0)), ("fixed", Some(f64::NAN), Some(1.0)), ("zero-ish", None, None)] {
        assert!(check_bounds_contract("s", bad.0, bad.1, bad.2).is_err(), "{bad:?}");
    }
}


// a theory's benchmarks are its questions' current benchmark_ids, nothing else.
fn pass_run(run_id: &str, bench: &str, theory: Option<&str>, passed: usize, status: &str) -> Value {
    let outcomes: Vec<_> = (0..10).map(|k| json!({"item_id": format!("t{k}"), "status": if k < passed { "passed" } else { "failed" }})).collect();
    let mut v = json!({"run_id": run_id, "benchmark_id": bench, "arm": theory.unwrap_or("CONTROL"), "theory_id": theory,
        "model": "gemini-4-hydrogen-medium", "status": status, "outcomes": outcomes});
    if status == "invalid" { v["cause"] = json!("leak"); }
    v
}

#[tokio::test]
async fn question_benchmarks_are_the_only_relevance_and_unlinking_drops_scoring() {
    let srv = start_server().await;
    let s = &srv.service;
    for id in ["rel-a", "rel-b", "rel-c", "rel-x"] {
        s.create_benchmark(serde_json::from_value(class_bench(id, "overall_pass_rate", None)).unwrap()).await.unwrap();
    }
    s.create_question(serde_json::from_value(json!({"question_id": "Q7", "title": "seven", "benchmark_ids": ["rel-a", "rel-b"]})).unwrap()).unwrap();
    s.create_question(serde_json::from_value(json!({"question_id": "Q8", "title": "eight", "benchmark_ids": ["rel-c"]})).unwrap()).unwrap();
    s.create_question(serde_json::from_value(json!({"question_id": "Q9", "title": "other", "benchmark_ids": ["rel-x"]})).unwrap()).unwrap();
    // The retired per-theory list is accepted, ignored and warned about.
    let created = s.create_theory(serde_json::from_value(json!({"theory_id": "TH-501", "owner_question_id": "Q7", "name": "rel",
        "relevant_benchmarks": ["rel-x"]})).unwrap()).await.unwrap();
    assert_eq!(created["relevant_benchmarks"], json!(["rel-a", "rel-b"]));
    assert!(created["warnings"][0].as_str().unwrap().contains("retired"), "{created}");
    s.set_question_links("Q8", serde_json::from_value(json!({"theory_ids": ["TH-501"]})).unwrap()).unwrap();
    for bench in ["rel-a", "rel-b", "rel-c", "rel-x"] {
        for i in 0..3 {
            s.record_run(serde_json::from_value(pass_run(&format!("{bench}-c{i}"), bench, None, 4 + i % 2, "ok")).unwrap()).unwrap();
            s.record_run(serde_json::from_value(pass_run(&format!("{bench}-t{i}"), bench, Some("TH-501"), 9, "ok")).unwrap()).unwrap();
        }
    }
    s.record_run(serde_json::from_value(pass_run("rel-a-bad", "rel-a", Some("TH-501"), 10, "invalid")).unwrap()).unwrap();

    let theory = |l: Value| l["theories"].as_array().unwrap().iter().find(|t| t["theory_id"] == "TH-501").cloned().unwrap();
    let t = theory(s.list_theories(None).unwrap());
    assert_eq!(t["relevant_benchmarks"], json!(["rel-a", "rel-b", "rel-c"]), "rel-x has runs but no question links it");
    assert_eq!(t["question_benchmarks"], json!({"Q7": ["rel-a", "rel-b"], "Q8": ["rel-c"]}));
    assert_eq!(t["benchmarks_tested"], json!(["rel-a", "rel-b", "rel-c", "rel-x"]));

    let ids = |v: &Value| -> Vec<String> { v.as_array().unwrap().iter().map(|d| d["benchmark_id"].as_str().unwrap().to_owned()).collect() };
    let conf = s.check_theory_confidence("TH-501", Some("gemini-4-hydrogen-medium"), None).await.unwrap();
    assert_eq!(ids(&conf["details"]), ["rel-a", "rel-b", "rel-c"]);
    let by_q = conf["by_question"].as_array().unwrap();
    assert_eq!(by_q.iter().map(|q| q["question_id"].as_str().unwrap()).collect::<Vec<_>>(), ["Q7", "Q8"]);
    let q7: Vec<String> = ["confident_benchmarks", "needs_confidence_benchmarks"].iter().flat_map(|k| ids(&by_q[0][*k])).collect();
    assert_eq!(q7.len(), 2, "{}", by_q[0]);
    assert!(!q7.contains(&"rel-c".to_string()));
    let on_q8 = s.check_theory_confidence("TH-501", Some("gemini-4-hydrogen-medium"), Some("Q8")).await.unwrap();
    assert_eq!(ids(&on_q8["details"]), ["rel-c"]);
    assert!(s.check_theory_confidence("TH-501", Some("gemini-4-hydrogen-medium"), Some("Q9")).await.is_err(), "TH-501 does not compete on Q9");

    let top = s.top_theories(Some("gemini-4-hydrogen-medium"), None, Some(false), Some("Q7")).await.unwrap();
    assert_eq!(top["question_id"], "Q7");
    assert_eq!(ids(&top["by_benchmark"]), ["rel-a", "rel-b"]);
    assert_eq!(top["by_benchmark"][0]["top"][0]["theory_id"], "TH-501");
    let ranked_x = s.rank_benchmark("rel-x", None, "gemini-4-hydrogen-medium", None).await.unwrap();
    assert!(ranked_x.rankings.is_empty(), "runs on an unlinked benchmark are history, not a ranking");
    assert_eq!(ranked_x.points.len(), 6);

    // Unlink rel-b from Q7: every surface drops it at once, with no per-theory edit.
    s.set_question_links("Q7", serde_json::from_value(json!({"benchmark_ids": ["rel-a"]})).unwrap()).unwrap();
    let t = theory(s.list_theories(None).unwrap());
    assert_eq!(t["relevant_benchmarks"], json!(["rel-a", "rel-c"]));
    assert_eq!(t["benchmarks_tested"], json!(["rel-a", "rel-b", "rel-c", "rel-x"]), "history stays");
    let conf = s.check_theory_confidence("TH-501", Some("gemini-4-hydrogen-medium"), None).await.unwrap();
    assert_eq!(ids(&conf["details"]), ["rel-a", "rel-c"]);
    let top = s.top_theories(Some("gemini-4-hydrogen-medium"), None, Some(false), None).await.unwrap();
    let rel_b = top["by_benchmark"].as_array().unwrap().iter().find(|b| b["benchmark_id"] == "rel-b").unwrap();
    assert!(rel_b["top"].as_array().unwrap().is_empty(), "{rel_b}");
    let advice = s.rule_advice("TH-501").await.unwrap();
    let cell_benches: BTreeSet<String> = advice["cells"].as_array().unwrap().iter().map(|c| c["benchmark_id"].as_str().unwrap().to_owned()).collect();
    assert_eq!(cell_benches, BTreeSet::from(["rel-a".to_owned(), "rel-c".to_owned()]));
    assert_eq!(advice["unlinked_benchmarks"], json!(["rel-b", "rel-x"]));
    let results = s.get_theory_results("TH-501", None, None).await.unwrap();
    let counted: BTreeSet<String> = results["counted_run_ids"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_owned()).collect();
    assert_eq!(counted, ["rel-a-t0", "rel-a-t1", "rel-a-t2", "rel-c-t0", "rel-c-t1", "rel-c-t2"].map(str::to_owned).into_iter().collect());
    assert_eq!(results["runs"].as_array().unwrap().len(), 13, "the full history, invalid run included");

    // The retired setter changes nothing.
    let noop = s.set_theory_benchmarks("TH-501", &["rel-b".to_owned()]).unwrap();
    assert_eq!((noop["applied"].clone(), noop["relevant_benchmarks"].clone()), (json!(false), json!(["rel-a", "rel-c"])));

    // Status hygiene refuses evidence from a benchmark no question links any more.
    let err = s.create_theory(serde_json::from_value(json!({"theory_id": "TH-501", "name": "rel", "status": "accepted",
        "status_log": {"author": "t", "run_ids": ["rel-b-t0", "rel-b-c0"], "body": "b"}})).unwrap()).await.unwrap_err();
    assert!(err.to_string().contains("none of the theory's questions links"), "{err}");
}

/// SQLite only: the per-theory list exists only in ledger files from before questions owned benchmarks, which also predate the migration
/// journal (dropped here to make one).
#[test]
fn retired_theory_benchmarks_table_is_kept_unread() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ledger.sqlite");
    drop(LedgerDb::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("DROP TABLE emcp_migrations;
        CREATE TABLE theory_benchmarks (theory_id TEXT NOT NULL, benchmark_id TEXT NOT NULL, PRIMARY KEY (theory_id, benchmark_id));
        INSERT INTO theory_benchmarks VALUES ('TH-1', 'old-bench');").unwrap();
    drop(conn);
    drop(LedgerDb::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let tables: Vec<String> = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'theory_benchmarks%' ORDER BY name").unwrap()
        .query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(tables, ["theory_benchmarks_retired"]);
    let kept: String = conn.query_row("SELECT benchmark_id FROM theory_benchmarks_retired WHERE theory_id = 'TH-1'", [], |r| r.get(0)).unwrap();
    assert_eq!(kept, "old-bench");
}

/// SQLite only: migration 5 (theory_benchmarks_retired for every ledger, so `db copy` finds it on PostgreSQL) is a
/// no-op on a journaled file that already holds the table and its rows.
#[test]
fn the_retired_table_migration_leaves_an_existing_sqlite_table_alone() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ledger.sqlite");
    drop(LedgerDb::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("INSERT INTO theory_benchmarks_retired VALUES ('TH-1', 'old-bench');
        DELETE FROM emcp_migrations WHERE version >= 5;").unwrap();
    let schema = |c: &rusqlite::Connection| -> String {
        c.query_row("SELECT sql FROM sqlite_master WHERE name = 'theory_benchmarks_retired'", [], |r| r.get(0)).unwrap()
    };
    let before = schema(&conn);
    drop(conn);
    drop(LedgerDb::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(schema(&conn), before);
    let rows: Vec<(String, String)> = conn.prepare("SELECT theory_id, benchmark_id FROM theory_benchmarks_retired").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(rows, [("TH-1".to_string(), "old-bench".to_string())]);
    let applied: i64 = conn.query_row("SELECT COUNT(*) FROM emcp_migrations WHERE version = 5", [], |r| r.get(0)).unwrap();
    assert_eq!(applied, 1);
}
