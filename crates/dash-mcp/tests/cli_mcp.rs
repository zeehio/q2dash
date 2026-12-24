//! Process-level tests for the `q2dash` binary: CLI commands and a stdio MCP
//! session.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

const INIT_SQL: &str = "CREATE TABLE fct_orders (week TEXT, region TEXT, revenue REAL);\n\
INSERT INTO fct_orders VALUES ('2026-01-05', 'North', 100), ('2026-01-12', 'South', 75);\n";

const DASHBOARD: &str = r#"---
title: "CLI Test"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  region: { from: "region" }
models:
  sales:
    sql: "SELECT region, revenue FROM fct_orders"
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---

## Row

::: {.kpi metric="revenue" title="Revenue"}
:::
"#;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_q2dash")
}

fn temp_project(label: &str) -> (PathBuf, PathBuf, PathBuf) {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let dir = std::env::temp_dir().join(format!(
        "q2dash-cli-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let init = dir.join("init.sql");
    fs::write(&init, INIT_SQL).unwrap();
    let qmd = dir.join("dashboard.qmd");
    fs::write(&qmd, DASHBOARD).unwrap();
    (dir, init, qmd)
}

fn run_cli(args: &[&str]) -> (i32, String, String) {
    let output = Command::new(binary()).args(args).output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn cli_validate_describe_render_and_skill() {
    let (dir, init, qmd) = temp_project("commands");
    let qmd_str = qmd.display().to_string();
    let init_str = init.display().to_string();

    let (code, stdout, stderr) = run_cli(&["validate", &qmd_str, "--init-sql", &init_str]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stdout.contains("status: reachable; valid: true; complete: true"),
        "{stdout}"
    );

    let (code, stdout, stderr) =
        run_cli(&["validate", &qmd_str, "--init-sql", &init_str, "--json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let value: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["valid"], true);
    assert_eq!(value["status"], "reachable");

    let (code, stdout, _) = run_cli(&["describe", &qmd_str]);
    assert_eq!(code, 0);
    let value: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["title"], "CLI Test");

    let output = dir.join("render.html");
    let output_str = output.display().to_string();
    let (code, stdout, stderr) = run_cli(&[
        "render",
        &qmd_str,
        "--init-sql",
        &init_str,
        "--output",
        &output_str,
    ]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(output.is_file());
    assert!(fs::read_to_string(&output).unwrap().contains("$175"));

    let export = dir.join("standalone.html");
    let export_str = export.display().to_string();
    let (code, stdout, stderr) = run_cli(&[
        "export",
        &qmd_str,
        "--init-sql",
        &init_str,
        "--output",
        &export_str,
    ]);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let exported_html = fs::read_to_string(&export).unwrap();
    assert!(exported_html.contains("q2dash-asset-dash-wasm"));
    assert!(exported_html.contains("id=\"dash-source-tables\""));
    assert!(exported_html.contains("fct_orders"));

    let (code, stdout, _) = run_cli(&["skill"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("name: q2dash-dashboard"), "{stdout}");
    let skill_dir = dir.join("skills");
    let (code, stdout, stderr) = run_cli(&["skill", "--install", skill_dir.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Installed Skill"));
    assert!(skill_dir.join("q2dash-dashboard/SKILL.md").is_file());

    let (code, stdout, _) = run_cli(&["help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("q2dash mcp"));
    assert!(stdout.contains("q2dash studio"), "{stdout}");

    let (code, _, stderr) = run_cli(&["studio"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("studio requires"), "{stderr}");
    let (code, _, stderr) = run_cli(&["studio", dir.join("missing.qmd").to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(stderr.contains("does not exist"), "{stderr}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_invalid_dashboard_exits_nonzero() {
    let (dir, init, _qmd) = temp_project("invalid");
    let broken = dir.join("broken.qmd");
    fs::write(
        &broken,
        DASHBOARD.replace(
            "SELECT region, revenue FROM fct_orders",
            "SELECT nope FROM fct_orders",
        ),
    )
    .unwrap();
    let (code, stdout, stderr) = run_cli(&[
        "validate",
        broken.to_str().unwrap(),
        "--init-sql",
        init.to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("valid: false"), "{stdout}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_stdio_session_lists_and_calls_tools() {
    let (dir, init, qmd) = temp_project("mcp");
    let mut child = Command::new(binary())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        let requests = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"cli-test","version":"1.0"}}}"#.to_string(),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.to_string(),
            format!(
                r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"describe_dashboard","arguments":{{"path":"{}"}}}}}}"#,
                qmd.display()
            ),
            format!(
                r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"validate_dashboard","arguments":{{"path":"{}","init_sql":"{}"}}}}}}"#,
                qmd.display(),
                init.display()
            ),
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"render_dashboard","arguments":{}}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#.to_string(),
        ];
        for request in &requests {
            writeln!(stdin, "{request}").unwrap();
        }
        stdin.flush().unwrap();
    }
    // Closing stdin ends the server loop.
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|err| panic!("bad JSON line {line:?}: {err}"))
        })
        .collect();
    // 7 requests, one is a notification -> 6 responses.
    assert_eq!(responses.len(), 6, "responses: {responses:#?}");
    let by_id = |id: u64| -> &Value {
        responses
            .iter()
            .find(|response| response["id"].as_u64() == Some(id))
            .unwrap_or_else(|| panic!("missing response id {id}: {responses:#?}"))
    };
    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "q2dash");
    let tools = by_id(2)["result"]["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "validate_dashboard")
    );

    let describe = &by_id(3)["result"];
    assert_eq!(describe["isError"], false, "{describe}");
    assert_eq!(describe["structuredContent"]["title"], "CLI Test");
    assert_eq!(
        describe["structuredContent"]["models"]["sales"]["sql"],
        "SELECT region, revenue FROM fct_orders"
    );

    let validate = &by_id(4)["result"];
    assert_eq!(validate["isError"], false, "{validate}");
    assert_eq!(validate["structuredContent"]["status"], "reachable");
    assert_eq!(validate["structuredContent"]["valid"], true);
    let text = validate["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["valid"], true);

    let bad_args = by_id(5)["error"]["code"].as_i64().unwrap();
    assert_eq!(bad_args, -32602);
    assert!(by_id(6)["result"].as_object().unwrap().is_empty());

    // Server must not print anything to stderr during a clean session.
    assert!(String::from_utf8_lossy(&output.stderr).trim().is_empty());
    let _ = fs::remove_dir_all(&dir);
}
