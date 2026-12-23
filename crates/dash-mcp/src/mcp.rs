//! Minimal Model Context Protocol server over stdio (newline-delimited
//! JSON-RPC 2.0). Exposes the q2dash authoring tools from [`crate::tools`].

use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::tools;

/// MCP protocol revisions this server understands, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Revision answered when the client asks for an unknown one.
pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";
pub const SERVER_NAME: &str = "q2dash";

const SERVER_INSTRUCTIONS: &str = "Authoring server for q2dash declarative dashboards (Quarto QMD + ggsql). \
Start with describe_dashboard to inspect declarations and components, use describe_source and describe_table to learn the schema, \
edit the QMD, then call validate_dashboard until valid and render_dashboard to produce static HTML (or export_dashboard for one self-contained interactive HTML file). \
Tools return a data-plane status: reachable (live database), cached (schema snapshot after the live source failed), or unavailable (neither). \
When a source is unreachable, capture_schema_snapshot is not possible; run it while connected (or via `q2dash snapshot <file>`) and commit .q2dash/schema. \
Use `q2dash preview <file>` for live reload while editing. Never put credentials in files: use ${ENV_VAR} placeholders in source URIs.";

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn json_rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

/// Tool descriptors returned by `tools/list`.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "describe_dashboard",
            "description": "Parse a q2dash QMD (including multi-file declarations) and return a compact summary: title, sources (credentials redacted), models, metrics, params, selections, dimensions, layout components and static-validation counts. Read-only; no database connection is opened.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "title": "Describe dashboard", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "validate_dashboard",
            "description": "Validate a dashboard: static semantics plus schema probing (zero-row probes) against the live source. If the live source is unreachable, falls back to .q2dash/schema/<source>.json and reports best-effort cached diagnostics. Check `valid`, `complete` and `status` (reachable | cached | unavailable) before claiming a dashboard is fully valid.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before probing (useful for in-memory SQLite demos)" },
                    "source": { "type": "string", "description": "Optional source name from frontmatter `sources` (defaults to the first declared source)" }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "title": "Validate dashboard", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "render_dashboard",
            "description": "Validate and render a dashboard to static HTML with the live source. Defaults to writing <qmd-dir>/.q2dash/renders/<stem>.html unless `output` is given. Returns status `unavailable` when the source cannot be reached; invalid dashboards are not written and return diagnostics instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "output": { "type": "string", "description": "Optional output HTML path" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before validation/render" },
                    "debug_plan": { "type": "boolean", "description": "Include the execution plan debug panel in the HTML (default false)" },
                    "source": { "type": "string", "description": "Optional source name (defaults to the first declared source)" }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "title": "Render dashboard", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "export_dashboard",
            "description": "Validate and export one self-contained interactive HTML file with the embedded q2dash browser runtime and the live source's tables. Filters, parameters, tabs and chart-click cross-filtering work offline when opened from disk (no server). Defaults to writing <qmd-dir>/.q2dash/exports/<stem>.html unless `output` is given. Best for local SQLite/small datasets; returns status `unavailable` when the source cannot be reached.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "output": { "type": "string", "description": "Optional output HTML path" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before validation/export" },
                    "source": { "type": "string", "description": "Optional source name (defaults to the first declared source)" }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "title": "Export standalone interactive dashboard", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "plan_dashboard",
            "description": "Validate a dashboard, run its initial evaluation against the live source, and return the planner explanation, per-model placements (warehouse/cache/browser/heuristic), cache state and the model plans. Returns status `unavailable` when the source cannot be reached.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before planning" },
                    "source": { "type": "string", "description": "Optional source name (defaults to the first declared source)" }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "title": "Explain execution plan", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "describe_source",
            "description": "Inspect a declared source: redacted connection URI, catalog/schema, required environment variable names, and tables. Uses the live connection (`status: reachable`) or falls back to its schema snapshot (`status: cached`); returns `unavailable` when neither works.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "source": { "type": "string", "description": "Optional source name (defaults to the first declared source)" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before listing tables" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of tables to return (default 200)" }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "title": "Describe source", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "describe_table",
            "description": "Describe a table's columns and data types. Searches the live source first (`status: reachable`), then the cached schema snapshot (`status: cached`), otherwise returns `status: unavailable`. Accepts `table`, `schema.table`, or `catalog.schema.table`; optional `catalog`/`schema` narrow live lookups.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "table": { "type": "string", "description": "Table name (optionally schema- or catalog-qualified)" },
                    "source": { "type": "string", "description": "Optional source name (defaults to the first declared source)" },
                    "catalog": { "type": "string", "description": "Optional catalog override" },
                    "schema": { "type": "string", "description": "Optional schema override" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before describing the table" }
                },
                "required": ["path", "table"],
                "additionalProperties": false
            },
            "annotations": { "title": "Describe table", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "capture_schema_snapshot",
            "description": "Capture the live source schema (tables + columns) into .q2dash/schema/<source>.json for offline authoring, validation, remote MCP servers and code review. The snapshot stores a redacted connection URI and no secret values. Fails with status `unavailable` when the source cannot be reached.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "source": { "type": "string", "description": "Optional source name (defaults to the first declared source)" },
                    "output": { "type": "string", "description": "Optional output JSON path (default .q2dash/schema/<source>.json next to the dashboard)" },
                    "catalog": { "type": "string", "description": "Optional catalog override for table discovery" },
                    "schema": { "type": "string", "description": "Optional schema override for table discovery" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before capturing (useful for in-memory SQLite demos)" }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "title": "Capture schema snapshot", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true }
        }),
        json!({
            "name": "search_choices",
            "description": "Run the choices query of a `search_select` parameter against the live source (bounded by the parameter's `limit`) to check what values it would suggest for a search query. Returns status `unavailable` without a live connection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the dashboard .qmd file" },
                    "param": { "type": "string", "description": "Name of a search_select parameter" },
                    "query": { "type": "string", "description": "Search text to filter choices (default empty)" },
                    "source": { "type": "string", "description": "Optional source name (defaults to the first declared source)" },
                    "init_sql": { "type": "string", "description": "Optional SQL file executed before running the choices query" }
                },
                "required": ["path", "param"],
                "additionalProperties": false
            },
            "annotations": { "title": "Search parameter choices", "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true }
        }),
    ]
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("missing required string argument {key:?}"))
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.as_str())),
        Some(Value::String(_)) => Ok(None),
        Some(_) => Err(format!("argument {key:?} must be a string")),
    }
}

fn optional_bool(args: &Value, key: &str) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("argument {key:?} must be a boolean")),
    }
}

fn optional_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(|number| Some(number as usize))
            .ok_or_else(|| format!("argument {key:?} must be a non-negative integer")),
    }
}

/// Execute one tool call with argument validation. Returns `Err((code, message))`
/// for protocol-level errors (unknown tool / bad arguments), and `Ok(Err(msg))`
/// for tool execution failures that should be reported as `isError: true`.
fn dispatch_tool(name: &str, args: &Value) -> Result<Result<Value, String>, (i64, String)> {
    let invalid = |message: String| (-32602, message);
    match name {
        "describe_dashboard" => {
            let path = required_str(args, "path").map_err(invalid)?;
            Ok(tools::describe_dashboard(Path::new(path)))
        }
        "validate_dashboard" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            Ok(tools::validate_dashboard(
                Path::new(path),
                init_sql.map(Path::new),
                source,
            ))
        }
        "render_dashboard" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let output = optional_str(args, "output").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            let debug_plan = optional_bool(args, "debug_plan").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            Ok(tools::render_dashboard(
                Path::new(path),
                output.map(Path::new),
                init_sql.map(Path::new),
                debug_plan,
                source,
            ))
        }
        "export_dashboard" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let output = optional_str(args, "output").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            Ok(crate::standalone::export_dashboard(
                Path::new(path),
                output.map(Path::new),
                init_sql.map(Path::new),
                source,
            ))
        }
        "plan_dashboard" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            Ok(tools::plan_dashboard(
                Path::new(path),
                init_sql.map(Path::new),
                source,
            ))
        }
        "describe_source" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            let limit = optional_usize(args, "limit").map_err(invalid)?;
            Ok(tools::describe_source(
                Path::new(path),
                source,
                init_sql.map(Path::new),
                limit,
            ))
        }
        "describe_table" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let table = required_str(args, "table").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            let catalog = optional_str(args, "catalog").map_err(invalid)?;
            let schema = optional_str(args, "schema").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            Ok(tools::describe_table(
                Path::new(path),
                table,
                source,
                catalog,
                schema,
                init_sql.map(Path::new),
            ))
        }
        "capture_schema_snapshot" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            let output = optional_str(args, "output").map_err(invalid)?;
            let catalog = optional_str(args, "catalog").map_err(invalid)?;
            let schema = optional_str(args, "schema").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            Ok(tools::capture_schema_snapshot(
                Path::new(path),
                source,
                output.map(Path::new),
                catalog,
                schema,
                init_sql.map(Path::new),
            ))
        }
        "search_choices" => {
            let path = required_str(args, "path").map_err(invalid)?;
            let param = required_str(args, "param").map_err(invalid)?;
            let query = optional_str(args, "query").map_err(invalid)?;
            let source = optional_str(args, "source").map_err(invalid)?;
            let init_sql = optional_str(args, "init_sql").map_err(invalid)?;
            Ok(tools::search_choices(
                Path::new(path),
                param,
                query,
                source,
                init_sql.map(Path::new),
            ))
        }
        other => Err((-32602, format!("unknown tool: {other}"))),
    }
}

fn tool_result_content(value: &Value) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": value,
        "isError": false,
    })
}

fn tool_error_content(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": format!("Error: {message}") }],
        "structuredContent": { "ok": false, "error": message },
        "isError": true,
    })
}

/// Handle one JSON-RPC message line. Returns the response line to write, or
/// `None` for notifications/blank input.
pub fn handle_message_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let message: Value = match serde_json::from_str(trimmed) {
        Ok(message) => message,
        Err(err) => {
            return Some(
                json_rpc_error(Value::Null, -32700, format!("Parse error: {err}")).to_string(),
            );
        }
    };
    let response = handle_message(&message)?;
    Some(response.to_string())
}

fn handle_message(message: &Value) -> Option<Value> {
    let Some(object) = message.as_object() else {
        return Some(json_rpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected a JSON object",
        ));
    };
    let id = object.get("id").cloned();
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return id.map(|id| json_rpc_error(id, -32600, "Invalid Request: jsonrpc must be \"2.0\""));
    }
    let method = match object.get("method").and_then(Value::as_str) {
        Some(method) => method,
        None => {
            return id.map(|id| json_rpc_error(id, -32600, "Invalid Request: missing method"));
        }
    };
    // Notifications (no id) never get a response.
    let id = id?;
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(LATEST_PROTOCOL_VERSION);
            let protocol_version = if PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                LATEST_PROTOCOL_VERSION
            };
            Ok(json!({
                "protocolVersion": protocol_version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
                "instructions": SERVER_INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(json_rpc_error(
                    id,
                    -32602,
                    "Invalid params: tools/call requires a tool name",
                ));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match dispatch_tool(name, &arguments) {
                Ok(Ok(value)) => Ok(tool_result_content(&value)),
                Ok(Err(message)) => Ok(tool_error_content(&message)),
                Err((code, message)) => Err((code, message)),
            }
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };
    Some(match result {
        Ok(result) => json_rpc_result(id, result),
        Err((code, message)) => json_rpc_error(id, code, message),
    })
}

/// Serve MCP over stdin/stdout until EOF. Logs only to stderr.
pub fn serve_stdio() -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line.map_err(|err| format!("failed to read stdin: {err}"))?;
        if let Some(response) = handle_message_line(&line) {
            writeln!(out, "{response}").map_err(|err| format!("failed to write stdout: {err}"))?;
            out.flush()
                .map_err(|err| format!("failed to flush stdout: {err}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: Option<String>) -> Value {
        serde_json::from_str(&line.expect("response")).expect("valid JSON response")
    }

    #[test]
    fn initialize_negotiates_supported_protocol_version() {
        let response = parse(handle_message_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        ));
        assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(response["result"]["serverInfo"]["name"], "q2dash");
        assert!(response["result"]["capabilities"]["tools"].is_object());

        let fallback = parse(handle_message_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        ));
        assert_eq!(
            fallback["result"]["protocolVersion"],
            LATEST_PROTOCOL_VERSION
        );
    }

    #[test]
    fn notifications_have_no_response_and_bad_json_is_an_error() {
        assert!(
            handle_message_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
        let response = parse(handle_message_line("{not json"));
        assert_eq!(response["error"]["code"], -32700);
    }

    #[test]
    fn tools_list_exposes_authoring_tools() {
        let response = parse(handle_message_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        ));
        let names: Vec<&str> = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        for expected in [
            "describe_dashboard",
            "validate_dashboard",
            "render_dashboard",
            "export_dashboard",
            "plan_dashboard",
            "describe_source",
            "describe_table",
            "capture_schema_snapshot",
            "search_choices",
        ] {
            assert!(
                names.contains(&expected),
                "missing tool {expected}: {names:?}"
            );
        }
        for tool in response["result"]["tools"].as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(tool["inputSchema"]["properties"]["path"].is_object());
        }
    }

    #[test]
    fn unknown_method_and_unknown_tool_are_json_rpc_errors() {
        let method = parse(handle_message_line(
            r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#,
        ));
        assert_eq!(method["error"]["code"], -32601);
        let tool = parse(handle_message_line(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"does_not_exist","arguments":{}}}"#,
        ));
        assert_eq!(tool["error"]["code"], -32602);
    }

    #[test]
    fn tool_argument_validation_reports_invalid_params() {
        let missing = parse(handle_message_line(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"describe_dashboard","arguments":{}}}"#,
        ));
        assert_eq!(missing["error"]["code"], -32602);
        let wrong_type = parse(handle_message_line(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"render_dashboard","arguments":{"path":"x.qmd","debug_plan":"yes"}}}"#,
        ));
        assert_eq!(wrong_type["error"]["code"], -32602);
    }
}
