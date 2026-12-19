//! The route index: an OpenAPI 3.1 document generated from the routes the ledger registers, so it
//! cannot drift from the router. Served at `GET /api/v1/openapi`, as the MCP tool `openapi` and as the resource
//! `emcp://openapi`. Every handler registered in `handlers::register` is recorded here as it is registered; the
//! hand routes mounted through `http_router` (the SSE stream) are added by name.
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
    /// The success status and output schema of a typed JSON handler.
    pub output: Option<(u16, Value)>,
}

impl RouteInfo {
    pub fn of<H: Handler>(method: &Method, path: &str, tool: bool) -> Self {
        let output = schema_of::<H::Output>();
        RouteInfo {
            method: method.as_str().to_string(),
            path: path.to_string(),
            name: H::NAME.to_string(),
            tool: tool.then(|| H::NAME.to_string()),
            description: H::DESCRIPTION.to_string(),
            write: H::REQUIRES_AUTH,
            input: schema_of::<H::Input>(),
            output: output.get("type").is_some().then(|| (H::REST_SUCCESS_STATUS.as_u16(), output)),
        }
    }
}

/// The routes mounted by hand (`v2::build_app`'s `http_router`), not through a handler.
pub fn hand_routes() -> Vec<RouteInfo> {
    vec![RouteInfo {
        method: "GET".into(),
        path: "/api/v1/events".into(),
        name: "events".into(),
        tool: None,
        description: "Live SSE stream of ledger events (run.started, run.completed, benchmark.notable_result, plan.updated, question.deleted, ledger.updated); ?benchmark_id= selects one benchmark's events, Last-Event-ID resumes.".into(),
        write: false,
        input: json!({"type": "object", "properties": {"benchmark_id": {"type": ["string", "null"]}}}),
        output: None,
    }]
}

/// The `{name}` parameters of a path pattern.
pub fn path_params(path: &str) -> Vec<String> {
    path.split('/').filter_map(|s| s.strip_prefix('{').and_then(|s| s.strip_suffix('}'))).map(String::from).collect()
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

/// The OpenAPI 3.1 document for `routes`.
pub fn openapi(routes: &[RouteInfo]) -> Value {
    let mut paths = serde_json::Map::new();
    for r in routes {
        let params = path_params(&r.path);
        let mut op = json!({"operationId": r.name, "summary": r.description});
        if let Some(t) = &r.tool {
            op["x-mcp-tool"] = json!(t);
        }
        if r.write {
            op["security"] = json!([{"bearer": []}]);
        }
        let mut parameters: Vec<Value> = params
            .iter()
            .map(|p| json!({"name": p, "in": "path", "required": true, "schema": {"type": "string"}}))
            .collect();
        let required: Vec<&str> =
            r.input.get("required").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let props = r.input.get("properties").and_then(Value::as_object).cloned().unwrap_or_default();
        let rest: serde_json::Map<String, Value> = props.into_iter().filter(|(k, _)| !params.contains(k)).collect();
        if r.method == "GET" || r.method == "DELETE" {
            for (k, s) in &rest {
                parameters.push(json!({"name": k, "in": "query", "required": required.contains(&k.as_str()), "schema": s}));
            }
        } else {
            let mut body = r.input.clone();
            if let Some(o) = body.as_object_mut() {
                o.insert("properties".into(), Value::Object(rest));
                let req: Vec<&str> = required.iter().copied().filter(|k| !params.iter().any(|p| p == k)).collect();
                o.insert("required".into(), json!(req));
            }
            op["requestBody"] = json!({"required": true, "content": {"application/json": {"schema": body}}});
        }
        op["parameters"] = Value::Array(parameters);
        op["responses"] = json!({"default": {"description": "JSON. A semantic refusal is HTTP 200 {ok: false, applied: false, code, reason}; an unknown id is 404 NOT_FOUND; a path the ledger does not serve is 404 \"no such route\"."}});
        if let Some((status, output)) = &r.output {
            op["responses"][status.to_string()] = json!({
                "description": "Handler result",
                "content": {"application/json": {"schema": output}}
            });
        }
        let entry = paths.entry(r.path.clone()).or_insert_with(|| json!({}));
        entry[r.method.to_ascii_lowercase()] = op;
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Theorycraft experiment ledger",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Every REST route the ledger serves, generated from its router. Each operation's x-mcp-tool names the MCP tool (POST /mcp) that serves the same operation. Probe with GET /api/v1/whoami: it needs no token (multi-user without a token: authenticated false, multi_user true). The framework's own handler list is GET /_emcp/handlers."
        },
        "paths": paths,
        "components": {"securitySchemes": {"bearer": {"type": "http", "scheme": "bearer"}}}
    })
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
        assert!(route_matches("/api/v1/benchmarks/{benchmark_id}", "/api/v1/benchmarks/bm-1"));
        assert!(route_matches("/api/v1/benchmarks/{benchmark_id}", "/api/v1/benchmarks/:id"));
        assert!(route_matches("/api/v1/runs/{run_id}/complete", "/api/v1/runs/{run_id}/complete"));
        assert!(!route_matches("/api/v1/runs/invalidate", "/api/v1/runs/{run_id}"));
        assert!(!route_matches("/api/v1/controls", "/controls"));
        assert!(!route_matches("/api/v1/benchmarks/{benchmark_id}/class", "/api/v1/benchmarks/{benchmark_id}/..."));
    }
}
