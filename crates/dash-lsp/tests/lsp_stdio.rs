//! Process-level LSP test: spawn `q2dash-lsp`, open a dashboard, check
//! diagnostics and completion over real Content-Length framed stdio.

use std::fs;
use std::io::BufReader;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use dash_lsp::{offset_to_position, read_message, write_message};
use serde_json::{Value, json};

const INIT_SQL: &str = "CREATE TABLE fct_orders (week TEXT, region TEXT, revenue REAL);\n\
INSERT INTO fct_orders VALUES ('2026-01-05', 'North', 100), ('2026-01-12', 'South', 75);\n";

const DASHBOARD: &str = r#"---
title: "LSP Test"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  region: { from: "region" }
params:
  region:
    type: select
    choices: [all, North, South]
    default: all
models:
  sales:
    sql: "SELECT week, region, revenue FROM fct_orders"
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---

## Row

```{ggsql}
#| id: trend
SELECT * FROM  fct_orders
VISUALISE region AS x, revenue AS y DRAW bar
```

```{ggsql}
#| id: detail
SELECT  FROM {{models.sales}}
```
"#;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "q2dash-lsp-{label}-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
}

impl Client {
    fn spawn(init_sql: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_q2dash-lsp"))
            .arg("--init-sql")
            .arg(init_sql)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn q2dash-lsp");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(message)) = read_message(&mut reader) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            rx,
        }
    }

    fn send(&mut self, message: &Value) {
        write_message(self.stdin.as_mut().unwrap(), message).unwrap();
    }

    fn recv(&self) -> Value {
        self.rx
            .recv_timeout(Duration::from_secs(20))
            .expect("timed out waiting for LSP message")
    }

    fn response(&self, id: u64) -> Value {
        loop {
            let message = self.recv();
            if message.get("id").and_then(Value::as_u64) == Some(id)
                && message.get("method").is_none()
            {
                return message;
            }
        }
    }

    fn diagnostics_for(&self, uri: &str, version: i64) -> Value {
        loop {
            let message = self.recv();
            if message.get("method").and_then(Value::as_str)
                == Some("textDocument/publishDiagnostics")
                && message["params"]["uri"].as_str() == Some(uri)
                && message["params"]["version"].as_i64() == Some(version)
            {
                return message["params"].clone();
            }
        }
    }

    fn shutdown(mut self) {
        self.send(&json!({
            "jsonrpc": "2.0", "id": 900, "method": "shutdown", "params": null
        }));
        let response = self.response(900);
        assert!(response["result"].is_null(), "shutdown: {response}");
        self.send(&json!({"jsonrpc": "2.0", "method": "exit"}));
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait for server");
        assert!(status.success(), "server exit status: {status}");
    }
}

fn position_of(text: &str, needle: &str, extra: usize) -> (u32, u32) {
    let offset = text.find(needle).expect("needle in dashboard") + needle.len() + extra;
    offset_to_position(text, offset)
}

#[test]
fn lsp_session_publishes_diagnostics_and_completes_schema() {
    let dir = temp_dir("session");
    let init_sql = dir.join("init.sql");
    fs::write(&init_sql, INIT_SQL).unwrap();
    let qmd_path = dir.join("dashboard.qmd");
    fs::write(&qmd_path, DASHBOARD).unwrap();
    let uri = format!("file://{}", qmd_path.display());
    let root_uri = format!("file://{}", dir.display());

    let mut client = Client::spawn(&init_sql);
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {},
        }
    }));
    let init = client.response(1);
    assert_eq!(init["result"]["serverInfo"]["name"], "q2dash-lsp");
    assert_eq!(
        init["result"]["capabilities"]["textDocumentSync"]["change"],
        1
    );
    assert!(
        init["result"]["capabilities"]["completionProvider"]["triggerCharacters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|trigger| trigger == ".")
    );
    client.send(&json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": uri,
                "languageId": "quarto",
                "version": 1,
                "text": DASHBOARD,
            }
        }
    }));
    let diagnostics = client.diagnostics_for(&uri, 1);
    assert_eq!(
        diagnostics["diagnostics"].as_array().unwrap().len(),
        0,
        "{diagnostics}"
    );

    // SQL table completion after FROM.
    let (line, character) = position_of(DASHBOARD, "SELECT * FROM ", 0);
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "context": { "triggerKind": 1 },
        }
    }));
    let completion = client.response(2);
    let items = completion["result"].as_array().unwrap();
    let labels: Vec<&str> = items
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(labels.contains(&"fct_orders"), "{labels:?}");
    assert!(labels.contains(&"sales"), "{labels:?}");
    let model_item = items.iter().find(|item| item["label"] == "sales").unwrap();
    assert_eq!(model_item["textEdit"]["newText"], "{{models.sales}}");

    // Model-output column completion in a component query.
    let detail_offset = DASHBOARD.find("SELECT  FROM {{models.sales}}").unwrap();
    let (line, character) = offset_to_position(DASHBOARD, detail_offset + "SELECT ".len());
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "textDocument/completion",
        "params": {
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
        }
    }));
    let completion = client.response(3);
    let labels: Vec<&str> = completion["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    for column in ["week", "region", "revenue"] {
        assert!(labels.contains(&column), "column completion: {labels:?}");
    }

    // Invalid edit: schema diagnostic with code and span on version 2.
    let broken = DASHBOARD.replace(
        "SELECT week, region, revenue FROM fct_orders",
        "SELECT week, region, missing_column AS revenue FROM fct_orders",
    );
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": broken }],
        }
    }));
    let diagnostics = client.diagnostics_for(&uri, 2);
    let list = diagnostics["diagnostics"].as_array().unwrap();
    assert!(
        !list.is_empty(),
        "expected schema diagnostics: {diagnostics}"
    );
    let diagnostic = list
        .iter()
        .find(|diagnostic| diagnostic["code"] == "model_schema_error")
        .unwrap_or_else(|| panic!("missing model_schema_error: {diagnostics}"));
    assert_eq!(diagnostic["severity"], 1);
    assert_eq!(diagnostic["source"], "q2dash");
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("missing_column"),
        "{diagnostic}"
    );
    assert!(
        diagnostic["range"]["start"]["line"].as_u64().unwrap() > 0,
        "{diagnostic}"
    );

    // Fixing the edit clears diagnostics on version 3.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": uri, "version": 3 },
            "contentChanges": [{ "text": DASHBOARD }],
        }
    }));
    let diagnostics = client.diagnostics_for(&uri, 3);
    assert_eq!(
        diagnostics["diagnostics"].as_array().unwrap().len(),
        0,
        "{diagnostics}"
    );

    // Closing clears diagnostics.
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": uri } }
    }));
    let cleared = client.recv();
    assert_eq!(cleared["method"], "textDocument/publishDiagnostics");
    assert_eq!(cleared["params"]["uri"], uri);
    assert_eq!(
        cleared["params"]["diagnostics"].as_array().unwrap().len(),
        0
    );

    client.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lsp_binary_help_and_bad_args() {
    let help = Command::new(env!("CARGO_BIN_EXE_q2dash-lsp"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--init-sql"));

    let bad = Command::new(env!("CARGO_BIN_EXE_q2dash-lsp"))
        .arg("--nope")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}
