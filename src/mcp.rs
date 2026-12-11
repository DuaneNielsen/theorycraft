use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::models::{
    AttachTheoryLogReq, CreateBenchmarkVersionReq, LedgerError, LedgerResult, OutcomeRecord,
    RecordRunReq, RegisterScorerReq, SetBenchmarkStatusReq, SetOfficialScorerReq,
};
use crate::service::LedgerService;
use crate::skills::{get_skill_body, openapi_spec};

pub fn mcp_router() -> Router<Arc<LedgerService>> {
    Router::new().route("/mcp", post(handle_mcp))
}

#[derive(Debug, Deserialize)]
struct JsonRpcReq {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

fn rpc_ok(id: Value, result: Value) -> Response {
    (
        StatusCode::OK,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        })),
    )
        .into_response()
}

fn rpc_err(id: Value, code: i64, message: &str) -> Response {
    (
        StatusCode::OK,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response()
}

async fn handle_mcp(
    State(svc): State<Arc<LedgerService>>,
    Json(req): Json<JsonRpcReq>,
) -> Response {
    // Notifications have no id
    if req.id.is_none() && req.method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = req.id.unwrap_or(Value::Null);

    match req.method.as_str() {
        "initialize" => {
            let proto = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-11-25");
            rpc_ok(
                id,
                json!({
                    "protocolVersion": proto,
                    "capabilities": {
                        "tools": {},
                        "resources": {}
                    },
                    "serverInfo": {
                        "name": "emcp-ledger",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match dispatch_tool(&svc, name, args).await {
                Ok(val) => {
                    let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into());
                    rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "structuredContent": val,
                            "isError": false,
                        }),
                    )
                }
                Err(e) => rpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": e.message() }],
                        "isError": true,
                    }),
                ),
            }
        }
        "resources/list" => rpc_ok(
            id,
            json!({
                "resources": [
                    {
                        "uri": "skill://integrate-runner/SKILL.md",
                        "name": "integrate-runner",
                        "description": "How to integrate a benchmark runner or CLI directly with the Theorycraft HTTP REST API and SSE lifecycle events.",
                        "mimeType": "text/markdown"
                    },
                    {
                        "uri": "skill://build-scorer/SKILL.md",
                        "name": "build-scorer",
                        "description": "How to implement, register, preview, and promote a language-agnostic scorer plugin (JS/Python/Rust) for the Theorycraft server.",
                        "mimeType": "text/markdown"
                    },
                    {
                        "uri": "skill://configure-benchmark/SKILL.md",
                        "name": "configure-benchmark",
                        "description": "How to onboard a benchmark and choose its measurement class, control type, scorer, inference engine, delta_min and N_req tier.",
                        "mimeType": "text/markdown"
                    },
                    {
                        "uri": "emcp://openapi",
                        "name": "openapi",
                        "description": "OpenAPI / endpoint catalog for the EMCP High-Resolution Experiment Ledger REST API.",
                        "mimeType": "application/json"
                    }
                ]
            }),
        ),
        "resources/read" => {
            let uri = req
                .params
                .get("uri")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match uri {
                "skill://integrate-runner/SKILL.md" => {
                    let (_, body) = get_skill_body("integrate-runner").unwrap();
                    rpc_ok(
                        id,
                        json!({
                            "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": body }]
                        }),
                    )
                }
                "skill://build-scorer/SKILL.md" => {
                    let (_, body) = get_skill_body("build-scorer").unwrap();
                    rpc_ok(
                        id,
                        json!({
                            "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": body }]
                        }),
                    )
                }
                "skill://configure-benchmark/SKILL.md" => {
                    let (_, body) = get_skill_body("configure-benchmark").unwrap();
                    rpc_ok(
                        id,
                        json!({
                            "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": body }]
                        }),
                    )
                }
                "emcp://openapi" => {
                    let text = serde_json::to_string_pretty(&openapi_spec()).unwrap();
                    rpc_ok(
                        id,
                        json!({
                            "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }]
                        }),
                    )
                }
                _ => rpc_err(id, -32602, &format!("unknown resource uri: {uri}")),
            }
        }
        other => rpc_err(id, -32601, &format!("method not found: {other}")),
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> LedgerResult<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| LedgerError::BadRequest(format!("{key} is required")))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

async fn dispatch_tool(svc: &LedgerService, name: &str, args: Value) -> LedgerResult<Value> {
    match name {
        "list_benchmarks" => svc.list_benchmarks(opt_str(&args, "status"), opt_str(&args, "type")),
        "list_theories" => svc.list_theories(opt_str(&args, "status")),
        "top_theories" => {
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let only_sig = args.get("only_significant").and_then(|v| v.as_bool());
            svc.top_theories(opt_str(&args, "model"), limit, only_sig, opt_str(&args, "question_id"))
                .await
        }
        "check_theory_confidence" => {
            let tid = req_str(&args, "theory_id")?;
            svc.check_theory_confidence(tid, opt_str(&args, "model"), opt_str(&args, "question_id"))
                .await
        }
        "get_controls_summary" => {
            svc.get_controls_summary(
                opt_str(&args, "model"),
                opt_str(&args, "benchmark_id"),
                opt_str(&args, "version"),
                opt_str(&args, "scorer_id"),
            )
            .await
        }
        "complete_run" => {
            let run_id = req_str(&args, "run_id")?;
            svc.complete_run(run_id, serde_json::from_value(args.clone())?)
        }
        "record_run" => {
            let req: RecordRunReq = serde_json::from_value(args)?;
            svc.record_run(req)
        }
        "append_run_outcomes" => {
            let run_id = req_str(&args, "run_id")?;
            let outcomes: Vec<OutcomeRecord> =
                serde_json::from_value(args.get("outcomes").cloned().unwrap_or_else(|| json!([])))?;
            svc.append_run_outcomes(run_id, &outcomes)
        }
        "query_run_outcomes" => {
            let run_id = req_str(&args, "run_id")?;
            svc.query_run_outcomes(
                run_id,
                opt_str(&args, "status"),
                opt_str(&args, "split"),
                opt_str(&args, "category"),
            )
        }
        "register_scorer" => {
            let bid = req_str(&args, "benchmark_id")?.to_string();
            let req: RegisterScorerReq = serde_json::from_value(args)?;
            svc.register_scorer(&bid, req).await
        }
        "score_runs" => {
            let bid = req_str(&args, "benchmark_id")?.to_string();
            req_str(&args, "scorer_id")?;
            let req: crate::models::ScoreRunsReq = serde_json::from_value(args)?;
            svc.score_runs(&bid, &req).await
        }
        "set_official_scorer" => {
            let bid = req_str(&args, "benchmark_id")?.to_string();
            let req: SetOfficialScorerReq = serde_json::from_value(args)?;
            svc.set_official_scorer(&bid, req).await
        }
        "set_benchmark_status" => {
            let bid = req_str(&args, "benchmark_id")?.to_string();
            let req: SetBenchmarkStatusReq = serde_json::from_value(args)?;
            svc.set_benchmark_status(&bid, req)
        }
        "create_benchmark_version" => {
            let bid = req_str(&args, "benchmark_id")?.to_string();
            let req: CreateBenchmarkVersionReq = serde_json::from_value(args)?;
            svc.create_benchmark_version(&bid, req)
        }
        "list_rerun_candidates" => {
            let bid = req_str(&args, "benchmark_id")?;
            svc.list_rerun_candidates(bid, opt_str(&args, "from_version"), opt_str(&args, "model"))
                .await
        }
        "set_theory_benchmarks" => {
            let tid = req_str(&args, "theory_id")?.to_string();
            let req: crate::models::SetTheoryBenchmarksReq = serde_json::from_value(args)?;
            svc.set_theory_benchmarks(&tid, &req.benchmark_ids)
        }
        "attach_theory_log" => {
            let tid = req_str(&args, "theory_id")?.to_string();
            let req: AttachTheoryLogReq = serde_json::from_value(args)?;
            svc.attach_theory_log(&tid, req)
        }
        "get_theory_results" => {
            let tid = req_str(&args, "theory_id")?;
            svc.get_theory_results(tid, opt_str(&args, "model"), opt_str(&args, "question_id")).await
        }
        "get_skill" => {
            let skill_name = req_str(&args, "name")?;
            let (summary, body) = get_skill_body(skill_name)
                .ok_or_else(|| LedgerError::NotFound(format!("unknown skill: {skill_name}")))?;
            Ok(json!({
                "name": skill_name,
                "uri": format!("skill://{skill_name}/SKILL.md"),
                "summary": summary,
                "body": body,
            }))
        }
        other => Err(LedgerError::NotFound(format!("unknown tool: {other}"))),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_benchmarks",
            "description": "List benchmarks with version history, status, official scorer, and run counts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string" },
                    "type": { "type": "string" }
                }
            }
        },
        {
            "name": "list_theories",
            "description": "List all theories with coverage and log counts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string" }
                }
            }
        },
        {
            "name": "top_theories",
            "description": "Return top N theories improving performance for each active benchmark (pure CI90). A theory is ranked only on benchmarks its questions link; question_id narrows to one question's benchmarks and theories. model narrows to one model; omitted, every model with runs on those benchmarks answers under by_model (no default model). Each benchmark lists, beside top, the theories it left out under excluded with a reason (e.g. needs runs: n_control 1, n_treatment 1).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model": { "type": "string" },
                    "question_id": { "type": "string" },
                    "limit": { "type": "integer" },
                    "only_significant": { "type": "boolean" }
                }
            }
        },
        {
            "name": "check_theory_confidence",
            "description": "Check which of a theory's questions' linked active benchmarks have 90% CI confidence vs NOISE / NEEDS_RUNS, overall and per question (by_question); question_id narrows to one question. model narrows to one model; omitted, every model the theory has runs for answers under by_model (no default model).",
            "inputSchema": {
                "type": "object",
                "required": ["theory_id"],
                "properties": {
                    "theory_id": { "type": "string" },
                    "model": { "type": "string" },
                    "question_id": { "type": "string" }
                }
            }
        },
        {
            "name": "get_controls_summary",
            "description": "Inspect per-model baseline controls & variance (N, mean, SD, CV%, min/max, variance_band). model narrows to one model; omitted, every model with runs on the benchmark(s) answers under by_model (no default model).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model": { "type": "string" },
                    "benchmark_id": { "type": "string" },
                    "version": { "type": "string" },
                    "scorer_id": { "type": "string" }
                }
            }
        },
        {
            "name": "complete_run",
            "description": "Complete a run, preserving whether it timed out.",
            "inputSchema": schemars::schema_for!(crate::v2::handlers::RunOf<crate::models::CompleteRunReq>)
        },
        {
            "name": "record_run",
            "description": "Record a raw run with full per-test / per-file outcomes[]. Omit run_id (or pass 'auto') for atomic server-side allocation.",
            "inputSchema": {
                "type": "object",
                "required": ["benchmark_id", "arm"],
                "properties": {
                    "run_id": { "type": "string", "description": "Optional. Omit or pass 'auto' for collision-free server allocation." },
                    "benchmark_id": { "type": "string" },
                    "benchmark_rev": { "type": "string" },
                    "arm": { "type": "string" },
                    "theory_id": { "type": "string" },
                    "model": { "type": "string" },
                    "status": { "type": "string" },
                    "tokens": { "type": "integer" },
                    "agent_time_s": { "type": "number" },
                    "timed_out": { "type": "boolean" },
                    "paired_control_run_id": { "type": "string" },
                    "outcomes": { "type": "array" }
                }
            }
        },
        {
            "name": "append_run_outcomes",
            "description": "Stream/append chunked per-test outcomes to a run for 600+ test suites.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id", "outcomes"],
                "properties": {
                    "run_id": { "type": "string" },
                    "outcomes": { "type": "array" }
                }
            }
        },
        {
            "name": "query_run_outcomes",
            "description": "Query individual test/instance outcomes for a run filtered by status, split, or category.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": {
                    "run_id": { "type": "string" },
                    "status": { "type": "string" },
                    "split": { "type": "string" },
                    "category": { "type": "string" }
                }
            }
        },
        {
            "name": "register_scorer",
            "description": "Register an alternate pluggable scorer plugin on a benchmark.",
            "inputSchema": {
                "type": "object",
                "required": ["benchmark_id", "scorer_id"],
                "properties": {
                    "benchmark_id": { "type": "string" },
                    "scorer_id": { "type": "string" },
                    "direction": { "type": "string" },
                    "unit": { "type": "string" },
                    "description": { "type": "string" },
                    "plugin_path": { "type": "string" }
                }
            }
        },
        {
            "name": "score_runs",
            "description": "Evaluate saved raw outcomes[] through any registered scorer plugin to preview one model's rankings. model is required: without it the answer is a model_required refusal whose details.models lists the models with data on the benchmark.",
            "inputSchema": {
                "type": "object",
                "required": ["benchmark_id", "scorer_id"],
                "properties": {
                    "benchmark_id": { "type": "string" },
                    "scorer_id": { "type": "string" },
                    "model": { "type": "string" },
                    "version": { "type": "string" }
                }
            }
        },
        {
            "name": "set_official_scorer",
            "description": "Promote a registered scorer to official for a benchmark and immediately re-rank all theories, for model or, when it is omitted, for every model with runs on the benchmark (by_model).",
            "inputSchema": {
                "type": "object",
                "required": ["benchmark_id", "scorer_id"],
                "properties": {
                    "benchmark_id": { "type": "string" },
                    "scorer_id": { "type": "string" },
                    "reason": { "type": "string" },
                    "model": { "type": "string" }
                }
            }
        },
        {
            "name": "set_benchmark_status",
            "description": "Quarantine, invalidate, or mark a benchmark version saturated (mandatory reason).",
            "inputSchema": {
                "type": "object",
                "required": ["benchmark_id", "status", "reason"],
                "properties": {
                    "benchmark_id": { "type": "string" },
                    "status": { "type": "string" },
                    "reason": { "type": "string" }
                }
            }
        },
        {
            "name": "create_benchmark_version",
            "description": "Publish a redesigned benchmark version (v2) isolated from flawed v1 runs.",
            "inputSchema": {
                "type": "object",
                "required": ["benchmark_id", "version"],
                "properties": {
                    "benchmark_id": { "type": "string" },
                    "version": { "type": "string" },
                    "reason": { "type": "string" }
                }
            }
        },
        {
            "name": "list_rerun_candidates",
            "description": "List theories previously showing NOISE or SIGNIFICANT_HARM on a flawed version to rerun on current version. model narrows to one model; omitted, every model with runs on the benchmark answers under by_model.",
            "inputSchema": {
                "type": "object",
                "required": ["benchmark_id"],
                "properties": {
                    "benchmark_id": { "type": "string" },
                    "from_version": { "type": "string" },
                    "model": { "type": "string" }
                }
            }
        },
        {
            "name": "attach_theory_log",
            "description": "Attach a timestamped experiment log, autopsy, or decision to a theory.",
            "inputSchema": {
                "type": "object",
                "required": ["theory_id", "body"],
                "properties": {
                    "theory_id": { "type": "string" },
                    "kind": { "type": "string" },
                    "author": { "type": "string" },
                    "run_ids": { "type": "array", "items": { "type": "string" } },
                    "body": { "type": "string" }
                }
            }
        },
        {
            "name": "get_theory_results",
            "description": "Get full theory details, attached logs, CI90 confidence on its questions' linked active benchmarks, and runs (all runs as history; counted_run_ids are the ones that count). model narrows to one model; omitted, runs of every model are returned, models lists them and confidence answers per model under by_model (no default model).",
            "inputSchema": {
                "type": "object",
                "required": ["theory_id"],
                "properties": {
                    "theory_id": { "type": "string" },
                    "model": { "type": "string" },
                    "question_id": { "type": "string" }
                }
            }
        },
        {
            "name": "set_theory_benchmarks",
            "description": "Deprecated no-op: a theory's benchmarks are its questions' benchmark_ids. Returns the derived relevance; link benchmarks on the question instead.",
            "inputSchema": {
                "type": "object",
                "required": ["theory_id", "benchmark_ids"],
                "properties": {
                    "theory_id": { "type": "string" },
                    "benchmark_ids": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "get_skill",
            "description": "Load a progressive operational skill document (integrate-runner, build-scorer or configure-benchmark).",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "enum": ["integrate-runner", "build-scorer", "configure-benchmark"] }
                }
            }
        }
    ])
}
