//! JSON-lines worker process used by generated Shiny apps.
//!
//! Protocol (one JSON object per line on stdin/stdout):
//!   {"op":"metadata"}
//!     -> {"ok":true,"title":...,"params":{...},"selections":{...}}
//!   {"op":"event","event":{...StateEvent...}}
//!     -> {"ok":true}
//!   {"op":"render"}
//!     -> {"ok":true,"html":"<div class=\"content\">...</div>"}

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use dash_ir::Dashboard;
use dash_render::{RenderOptions, render_dashboard_fragment};
use dash_serve::{DashboardApp, StateEvent};
use ggsql::reader::{Reader, SqliteReader};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::worker_metadata;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WorkerRequest {
    Metadata,
    Event { event: StateEvent },
    Render,
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut dashboard_path: Option<PathBuf> = None;
    let mut init_sql_path: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dashboard" => dashboard_path = args.next().map(PathBuf::from),
            "--init-sql" => init_sql_path = args.next().map(PathBuf::from),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    let dashboard_path = dashboard_path.ok_or("missing --dashboard <path>")?;
    let dashboard: Dashboard = serde_json::from_str(&fs::read_to_string(&dashboard_path)?)?;

    let reader_uri = dashboard
        .frontmatter
        .sources
        .values()
        .next()
        .map(|source| source.reader.clone())
        .unwrap_or_else(|| "sqlite://:memory:".to_string());
    if !reader_uri.starts_with("sqlite://") {
        return Err(format!(
            "dash-shiny-worker currently supports sqlite:// readers only, got {reader_uri:?}"
        )
        .into());
    }
    let reader = SqliteReader::from_connection_string(&reader_uri)?;
    if let Some(init_sql_path) = init_sql_path {
        let sql = fs::read_to_string(&init_sql_path)?;
        for statement in split_sql(&sql) {
            let statement = statement.trim();
            if !statement.is_empty() {
                reader.execute_sql(statement)?;
            }
        }
    }

    let options = RenderOptions {
        debug_plan: false,
        interactive: false,
        client_assets: None,
    };
    let mut app = DashboardApp::with_options(dashboard, reader, options)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let response = handle_request(&line, &mut app);
        writeln!(out, "{response}")?;
        out.flush()?;
    }
    Ok(())
}

fn handle_request(line: &str, app: &mut DashboardApp<SqliteReader>) -> String {
    let request: WorkerRequest = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(err) => return error_json(format!("invalid request: {err}")),
    };
    let result: Result<Value, String> = match request {
        WorkerRequest::Metadata => worker_metadata(app),
        WorkerRequest::Event { event } => app
            .apply(event)
            .map(|()| json!({ "ok": true }))
            .map_err(|err| err.to_string()),
        WorkerRequest::Render => {
            let options = RenderOptions {
                debug_plan: false,
                interactive: false,
                client_assets: None,
            };
            render_dashboard_fragment(
                app.executor().dashboard(),
                app.runtime(),
                app.executor(),
                &options,
            )
            .map(|html| json!({ "ok": true, "html": html }))
            .map_err(|err| err.to_string())
        }
    };
    match result {
        Ok(mut value) => {
            if let Some(map) = value.as_object_mut() {
                map.insert("ok".into(), Value::Bool(true));
            }
            value.to_string()
        }
        Err(err) => error_json(err),
    }
}

fn error_json(message: impl Into<String>) -> String {
    json!({ "ok": false, "error": message.into() }).to_string()
}

fn split_sql(sql: &str) -> Vec<&str> {
    sql.split(';').collect()
}
