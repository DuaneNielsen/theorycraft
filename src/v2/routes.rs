//! Compact REST route inventory for `GET /api/v1` plus compatibility metadata for the hand-mounted SSE route.
//! The OpenAPI document itself comes from Efficient MCP's `App::openapi_document()` and is exposed through
//! Theorycraft's compatibility endpoints and MCP tool.
use emcp::{Handler, Method, Value, json, schema_of};

/// One REST route the ledger serves.
#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub method: String,
    pub path: String,
    /// The handler name (OpenAPI operationId).
    pub name: String,
    /// The MCP tool serving the same operation, when there is one.
    pub tool: Option<String>,
    pub description: String,
    /// A write (`REQUIRES_AUTH`): with multi-user on, it needs a bearer token.
    pub write: bool,
    /// The handler's input schema (path parameters, query or body fields).
    pub input: Value,
}

impl RouteInfo {
    pub fn of<H: Handler>(method: &Method, path: &str, tool: bool) -> Self {
        RouteInfo {
            method: method.as_str().to_string(),
            path: path.to_string(),
            name: H::NAME.to_string(),
            tool: tool.then(|| H::NAME.to_string()),
            description: H::DESCRIPTION.to_string(),
            write: H::REQUIRES_AUTH,
            input: schema_of::<H::Input>(),
        }
    }
}

/// The routes mounted by hand (`v2::build_app`'s `http_router`), not through a handler.
pub fn hand_routes() -> Vec<RouteInfo> {
    let mine = RouteInfo {
        method: "GET".into(),
        path: "/api/v1/me/events".into(),
        name: "my_events".into(),
        tool: None,
        description: "SSE stream of what needs the signed-in person's agent, and nothing of anyone else's: agent.needed {for, topic, kind} when something starts to wait. While an agent holds it open the app shows the agent as connected. limit ends it after that many events. An agent's waiting command sends the listen_key of read_my_inbox as X-Listen-Key instead of a sign-in; the key opens this stream and nothing else.".into(),
        write: true,
        input: json!({"type": "object", "properties": {"limit": {"type": ["integer", "null"]}}}),
    };
    vec![mine, RouteInfo {
        method: "GET".into(),
        path: "/api/v1/events".into(),
        name: "events".into(),
        tool: None,
        description: "Live SSE stream of ledger events (run.started, run.completed, benchmark.notable_result, benchmark.challenge_raised, benchmark.challenge_answered, build.owner_acted, plan.updated, question.deleted, ledger.updated). Everything by default; benchmark_id, question_id and experiment (a plan's wave or step) each take a comma-separated list and select events about any of those named, and event keeps only those types (run.completed, or plan.* for all plan events). limit=1 ends the stream after the next event, so a plain HTTP call can wait for it. Last-Event-ID resumes.".into(),
        write: false,
        input: json!({"type": "object", "properties": {
            "benchmark_id": {"type": ["string", "null"]},
            "question_id": {"type": ["string", "null"]},
            "experiment": {"type": ["string", "null"]},
            "event": {"type": ["string", "null"]},
            "limit": {"type": ["integer", "null"]},
        }}),
    }]
}

/// The `{name}` parameters of a path pattern.
pub fn path_params(path: &str) -> Vec<String> {
    path.split('/')
        .filter_map(|s| s.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
        .map(String::from)
        .collect()
}

/// True when `path` (a concrete path, or a pattern with `{x}` / `:x` parameters) is served by `pattern`.
pub fn route_matches(pattern: &str, path: &str) -> bool {
    let p: Vec<&str> = pattern.trim_end_matches('/').split('/').collect();
    let q: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    p.len() == q.len()
        && p.iter().zip(&q).all(|(a, b)| {
            let a_param = a.starts_with('{');
            let b_param = b.starts_with('{') || b.starts_with(':');
            if b_param { a_param } else { a_param || a == b }
        })
}

/// Adds the one legacy hand-mounted REST route to the framework-generated OpenAPI document.
/// Registered handler routes and schemas always come from Efficient MCP.
pub fn add_hand_routes(doc: &mut Value) {
    doc["info"]["title"] = json!("Theorycraft experiment ledger");
    doc["info"]["description"] = json!("Every registered REST handler is described from the Efficient MCP registry. Each operation's x-mcp-tool names the corresponding MCP tool when one exists. The hand-mounted SSE stream is listed separately.");
    // Keep the existing document's omission convention for REST-only routes. The framework emits
    // `x-mcp-tool: null` for those, which is semantically equivalent but noisy for consumers.
    if let Some(paths) = doc.get_mut("paths").and_then(Value::as_object_mut) {
        for path in paths.values_mut() {
            if let Some(operations) = path.as_object_mut() {
                for operation in operations.values_mut() {
                    if operation.get("x-mcp-tool").is_some_and(Value::is_null) {
                        operation.as_object_mut().unwrap().remove("x-mcp-tool");
                    }
                }
            }
        }
    }
    // This tool and its route are two handlers (handlers.rs, SearchQuestionPapersTool), so the framework does not pair them.
    let search = &mut doc["paths"]["/api/v1/questions/{question_id}/papers/search"]["get"];
    search["x-mcp-tool"] = search["operationId"].clone();
    for route in hand_routes() {
        let mut parameters = Vec::new();
        let props = route.input.get("properties").and_then(Value::as_object);
        if let Some(props) = props {
            for (name, schema) in props {
                parameters.push(json!({
                    "name": name,
                    "in": if path_params(&route.path).iter().any(|p| p == name) { "path" } else { "query" },
                    "required": false,
                    "schema": schema
                }));
            }
        }
        doc["paths"][&route.path][route.method.to_ascii_lowercase()] = json!({
            "operationId": route.name,
            "summary": route.description,
            "parameters": parameters,
            "responses": {"200": {"description": "Server-sent event stream"}}
        });
    }
}

/// Compact JSON route index (~3-4 KB) served at `GET /api/v1` so callers can discover every
/// route, method, operationId, and required fields in one response without truncating the full
/// OpenAPI document.
pub fn route_index(routes: &[RouteInfo]) -> Value {
    let entries: Vec<Value> = routes
        .iter()
        .map(|r| {
            let params = path_params(&r.path);
            let required: Vec<String> = r
                .input
                .get("required")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter(|k| !params.iter().any(|p| p == k))
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let mut row = json!({
                "method": r.method,
                "path": r.path,
                "op": r.name,
            });
            if !required.is_empty() {
                row["required"] = json!(required);
            }
            if r.write {
                row["auth"] = json!("bearer");
            }
            row
        })
        .collect();
    json!({
        "service": "theorycraft",
        "version": env!("CARGO_PKG_VERSION"),
        "openapi": "/api/v1/openapi",
        "openapi_alias": "/openapi.json",
        "mcp": "/mcp",
        "skills": "/api/v1/skills",
        "whoami": "/api/v1/whoami",
        "hint": "Call GET /api/v1/openapi (or /openapi.json) for full JSON schemas and GET /api/v1/skills for workflow guides.",
        "routes": entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_concrete_paths_and_skill_placeholders() {
        assert!(route_matches(
            "/api/v1/benchmarks/{benchmark_id}",
            "/api/v1/benchmarks/bm-1"
        ));
        assert!(route_matches(
            "/api/v1/benchmarks/{benchmark_id}",
            "/api/v1/benchmarks/:id"
        ));
        assert!(route_matches(
            "/api/v1/runs/{run_id}/complete",
            "/api/v1/runs/{run_id}/complete"
        ));
        assert!(!route_matches(
            "/api/v1/runs/invalidate",
            "/api/v1/runs/{run_id}"
        ));
        assert!(!route_matches("/api/v1/controls", "/controls"));
        assert!(!route_matches(
            "/api/v1/benchmarks/{benchmark_id}/class",
            "/api/v1/benchmarks/{benchmark_id}/..."
        ));
    }
}
