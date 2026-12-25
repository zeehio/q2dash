//! `q2dash studio`: local single-user backend + browser SPA for visually
//! authoring QMD dashboards. See `docs/studio.md`.
//!
//! The QMD text is the single source of truth. The backend applies visual
//! operations to the current draft, renders drafts through the same
//! `dash-render`/`DashApp` stack as published dashboards, and keeps secrets
//! only in process memory (or reads them from the server environment).

pub mod csv;
pub mod qmd;
pub mod sources;
pub mod view;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dash_exec::UriReader;
use dash_ir::Dashboard;
use dash_q2_adapter::{LspDiagnostic, parse_dashboard_with_base};
use dash_render::{RenderOptions, dashboard_css, load_brand_file};
use dash_serve::{DashboardApp, StateEvent};
use serde_json::{Value, json};

use crate::csv::{CsvCommitError, CsvFileInput, CsvTableChoice};
use crate::sources::{
    BuiltSource, DEFAULT_SOURCE_NAME, SourceForm, TableSchema, active_source, build_source,
    credential_status, env_placeholders, live_schema, open_dashboard_reader, required_credentials,
    safe_reader_display, sanitize_error, snapshot_schema, test_source,
};
use crate::view::{dashboard_view, diagnostics_json, parse_error_diagnostics};

const INDEX_HTML: &str = include_str!("assets/index.html");
const STUDIO_CSS: &str = include_str!("assets/studio.css");
const STUDIO_JS: &str = include_str!("assets/studio.js");

const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum StudioError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Message(String),
}

/// Studio launch configuration.
#[derive(Debug, Clone)]
pub struct StudioConfig {
    pub target: PathBuf,
    pub bind: String,
}

impl StudioConfig {
    pub fn new(target: impl Into<PathBuf>) -> Self {
        Self {
            target: target.into(),
            bind: "127.0.0.1:8765".to_string(),
        }
    }

    pub fn with_bind(mut self, bind: impl Into<String>) -> Self {
        self.bind = bind.into();
        self
    }
}

/// Resolve a launch target (QMD file or project directory) into the project
/// root and the initial dashboard filename. Root `.qmd` files are the only
/// dashboards listed; subdirectories are ignored.
pub fn resolve_project(target: &Path) -> Result<(PathBuf, Option<String>), StudioError> {
    if !target.exists() {
        return Err(StudioError::Message(format!(
            "studio target does not exist: {}",
            target.display()
        )));
    }
    if target.is_dir() {
        let root = fs::canonicalize(target)?;
        let active = list_qmd_files(&root).into_iter().next();
        return Ok((root, active));
    }
    if target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_none_or(|ext| !ext.eq_ignore_ascii_case("qmd"))
    {
        return Err(StudioError::Message(format!(
            "studio opens a `.qmd` dashboard or a project directory, got {}",
            target.display()
        )));
    }
    let root = fs::canonicalize(
        target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| StudioError::Message("dashboard filename is not valid UTF-8".to_string()))?
        .to_string();
    let file = root.join(&name);
    if !file.is_file() {
        return Err(StudioError::Message(format!(
            "dashboard file not found: {}",
            file.display()
        )));
    }
    Ok((root, Some(name)))
}

fn list_qmd_files(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            Path::new(name)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("qmd"))
        })
        .collect();
    names.sort();
    names
}

fn root_qmd_path(
    root: &Path,
    raw: &str,
    append_extension: bool,
) -> Result<(String, PathBuf), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("dashboard filename is required".to_string());
    }
    let mut name = trimmed.to_string();
    if append_extension
        && !Path::new(&name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("qmd"))
    {
        name.push_str(".qmd");
    }
    let path = Path::new(&name);
    let mut components = path.components();
    let Some(std::path::Component::Normal(file)) = components.next() else {
        return Err(format!("invalid dashboard filename {raw:?}"));
    };
    if components.next().is_some() {
        return Err(
            "dashboards must live at the project root; subdirectories are not allowed".to_string(),
        );
    }
    if !file
        .to_str()
        .is_some_and(|file| file.to_ascii_lowercase().ends_with(".qmd"))
    {
        return Err("dashboard filename must end with `.qmd`".to_string());
    }
    Ok((name.clone(), root.join(name)))
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "dashboard".to_string()
    } else {
        out
    }
}

fn starter_qmd(title: &str) -> String {
    let escaped = title.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "---\ntitle: \"{escaped}\"\n---\n\n::: {{.tabs}}\n::: {{.tab id=\"page\" title=\"Page\"}}\n::: {{.card title=\"Start building\" col=1 row=1 w=6 h=2}}\n\nUse the palette to add a KPI, plot, table, or Markdown card, or connect a source / import a CSV to bind data.\n\n:::\n:::\n:::\n"
    )
}

enum CanvasState {
    Empty,
    Placeholder(String),
    App(Box<DashboardApp<UriReader>>),
}

/// Mutable single-user studio state.
pub struct StudioState {
    root: PathBuf,
    active: Option<String>,
    canvas: CanvasState,
    /// Session-memory credentials. Never serialized or persisted.
    credentials: BTreeMap<String, String>,
    render_seq: u64,
}

impl StudioState {
    pub fn new(root: PathBuf, active: Option<String>) -> Self {
        Self {
            root,
            active,
            canvas: CanvasState::Empty,
            credentials: BTreeMap::new(),
            render_seq: 0,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn dashboards_json(&self) -> Vec<Value> {
        list_qmd_files(&self.root)
            .into_iter()
            .map(|name| {
                let path = self.root.join(&name);
                let title = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| parse_dashboard_with_base(&text, &self.root).ok())
                    .and_then(|dashboard| dashboard.frontmatter.title);
                json!({
                    "path": name,
                    "name": Path::new(&name).file_stem().and_then(|stem| stem.to_str()).unwrap_or(&name),
                    "title": title,
                })
            })
            .collect()
    }

    fn active_text(&self) -> Option<String> {
        let active = self.active.as_ref()?;
        fs::read_to_string(self.root.join(active)).ok()
    }

    /// Project state for the SPA: dashboard picker, active draft text, and
    /// non-secret credential status for the active dashboard.
    pub fn state_json(&self) -> Value {
        let text = self.active_text();
        let active = self.active.as_ref().map(|name| {
            json!({
                "path": name,
                "name": Path::new(name).file_stem().and_then(|stem| stem.to_str()).unwrap_or(name),
                "title": text.as_deref().and_then(|text| parse_dashboard_with_base(text, &self.root).ok()).and_then(|d| d.frontmatter.title),
            })
        });
        let credentials = self.active_credential_status(text.as_deref());
        json!({
            "ok": true,
            "root": self.root.display().to_string(),
            "dashboards": self.dashboards_json(),
            "active": active,
            "text": text.unwrap_or_default(),
            "credentials": credentials.credentials,
            "required_credentials": credentials.required,
        })
    }

    fn active_credential_status(&self, text: Option<&str>) -> CredentialSummary {
        let required = text
            .and_then(|text| parse_dashboard_with_base(text, &self.root).ok())
            .map(|dashboard| required_credentials(&dashboard))
            .unwrap_or_default();
        let credentials = credential_status(&required, &self.credentials);
        CredentialSummary {
            required,
            credentials,
        }
    }

    fn open(&mut self, path: &str) -> Result<Value, String> {
        let (name, full) = root_qmd_path(&self.root, path, false)?;
        if !full.is_file() {
            return Err(format!("dashboard {name:?} does not exist"));
        }
        // Read once so an unreadable/invalid UTF-8 file fails before switching.
        fs::read_to_string(&full).map_err(|err| format!("could not read {name}: {err}"))?;
        self.active = Some(name);
        self.canvas = CanvasState::Empty;
        Ok(self.state_json())
    }

    fn new_dashboard(&mut self, name: &str) -> Result<Value, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("dashboard name is required".to_string());
        }
        let slug = slugify(trimmed);
        let file = format!("{slug}.qmd");
        let path = self.root.join(&file);
        if path.exists() {
            return Err(format!("dashboard {file:?} already exists"));
        }
        let title = if trimmed.is_empty() {
            slug.clone()
        } else {
            trimmed.to_string()
        };
        fs::write(&path, starter_qmd(&title))
            .map_err(|err| format!("could not write {file}: {err}"))?;
        self.active = Some(file);
        self.canvas = CanvasState::Empty;
        Ok(self.state_json())
    }

    fn save(&mut self, text: &str, path: Option<&str>, overwrite: bool) -> Result<Value, String> {
        let raw = match path.map(str::trim).filter(|path| !path.is_empty()) {
            Some(path) => path.to_string(),
            None => self
                .active
                .clone()
                .ok_or_else(|| "no dashboard is open; provide a Save As filename".to_string())?,
        };
        let (name, full) = root_qmd_path(&self.root, &raw, true)?;
        let is_current = self.active.as_deref() == Some(name.as_str());
        if full.exists() && !is_current && !overwrite {
            return Ok(json!({
                "ok": false,
                "exists": true,
                "path": name,
                "message": format!("{name} already exists"),
            }));
        }
        fs::write(&full, text).map_err(|err| format!("could not write {name}: {err}"))?;
        self.active = Some(name.clone());
        let title = parse_dashboard_with_base(text, &self.root)
            .ok()
            .and_then(|dashboard| dashboard.frontmatter.title);
        Ok(json!({
            "ok": true,
            "saved": true,
            "path": name,
            "active": { "path": name, "name": Path::new(&name).file_stem().and_then(|stem| stem.to_str()), "title": title },
            "dashboards": self.dashboards_json(),
        }))
    }

    /// Render a draft QMD with the current session credentials and update the
    /// canvas state served at `/api/canvas`.
    pub fn render_draft(&mut self, text: &str) -> Value {
        self.render_seq += 1;
        let seq = self.render_seq;
        let dashboard = match parse_dashboard_with_base(text, &self.root) {
            Ok(dashboard) => dashboard,
            Err(err) => {
                let message = err.to_string();
                let diagnostics = parse_error_diagnostics(&message);
                let html = placeholder_page(
                    "Preview unavailable",
                    "The dashboard could not be parsed. Fix the diagnostics and try again.",
                    &[message],
                );
                self.canvas = CanvasState::Placeholder(html);
                return json!({
                    "ok": true,
                    "parse_ok": false,
                    "valid": false,
                    "status": "parse_error",
                    "connection_required": false,
                    "diagnostics": diagnostics,
                    "lsp_diagnostics": [],
                    "dashboard": Value::Null,
                    "schema": [],
                    "credentials": [],
                    "required_credentials": [],
                    "render_seq": seq,
                });
            }
        };
        let view = dashboard_view(&dashboard);
        let required = required_credentials(&dashboard);
        let credentials_status = credential_status(&required, &self.credentials);
        let source_json = source_summary(&dashboard);
        let fallback_schema = || -> Vec<TableSchema> {
            active_source(&dashboard)
                .map(|(name, _)| snapshot_schema(&self.root, &name))
                .unwrap_or_default()
        };
        let source_uri = active_source(&dashboard)
            .map(|(_, source)| source.ggsql_uri)
            .unwrap_or_else(|| sources::DEFAULT_SOURCE_URI.to_string());
        let missing: Vec<String> = required
            .iter()
            .filter(|name| !self.credentials.contains_key(*name) && std::env::var(*name).is_err())
            .cloned()
            .collect();
        if !missing.is_empty() {
            let mut report = dash_semantics::validate(&dashboard);
            dash_semantics::extend_image_file_checks(&mut report, &dashboard, &self.root);
            let (mut diagnostics, mut lsp) = diagnostics_json(&report, &dashboard);
            sanitize_diagnostics(&mut diagnostics, &mut lsp, &source_uri, &self.credentials);
            diagnostics.push(json!({
                "code": "source_connection_required",
                "severity": "warning",
                "message": format!("Connection required: missing credentials {}", missing.join(", ")),
                "path": "sources",
                "line": 0,
                "character": 0,
            }));
            let html = placeholder_page(
                "Connection required",
                "Charts need a live source connection. Enter the missing credentials in the studio or set the environment variables, then try again.",
                &[format!("Missing credentials: {}", missing.join(", "))],
            );
            self.canvas = CanvasState::Placeholder(html);
            let _ = &mut report;
            return json!({
                "ok": true,
                "parse_ok": true,
                "valid": false,
                "status": "connection_required",
                "connection_required": true,
                "missing_credentials": missing,
                "diagnostics": diagnostics,
                "lsp_diagnostics": lsp,
                "dashboard": view,
                "schema": fallback_schema(),
                "credentials": credentials_status,
                "required_credentials": required,
                "source": source_json,
                "render_seq": seq,
            });
        }
        let reader = match open_dashboard_reader(&dashboard, &self.root, &self.credentials) {
            Ok(reader) => reader,
            Err(error) => {
                let message = sanitize_error(&error, &source_uri, &self.credentials, &[]);
                let mut report = dash_semantics::validate(&dashboard);
                let (mut diagnostics, mut lsp) = diagnostics_json(&report, &dashboard);
                sanitize_diagnostics(&mut diagnostics, &mut lsp, &source_uri, &self.credentials);
                let _ = &mut report;
                let html = placeholder_page(
                    "Connection required",
                    "The active source could not be reached. Charts are disabled until the connection is available.",
                    std::slice::from_ref(&message),
                );
                self.canvas = CanvasState::Placeholder(html);
                return json!({
                    "ok": true,
                    "parse_ok": true,
                    "valid": false,
                    "status": "unreachable",
                    "connection_required": true,
                    "missing_credentials": [],
                    "diagnostics": diagnostics,
                    "lsp_diagnostics": lsp,
                    "dashboard": view,
                    "schema": fallback_schema(),
                    "credentials": credentials_status,
                    "required_credentials": required,
                    "source": source_json,
                    "error": message,
                    "render_seq": seq,
                });
            }
        };
        let schema = live_schema(&reader);
        let mut static_report = dash_semantics::validate(&dashboard);
        dash_semantics::extend_image_file_checks(&mut static_report, &dashboard, &self.root);
        let schema_report = dash_schema::validate_with_schema(&dashboard, &reader);
        let mut report = static_report;
        report.diagnostics.extend(schema_report.diagnostics);
        let (mut diagnostics, mut lsp) = diagnostics_json(&report, &dashboard);
        sanitize_diagnostics(&mut diagnostics, &mut lsp, &source_uri, &self.credentials);
        if !report.is_valid() {
            let errors: Vec<String> = report
                .errors()
                .map(|diagnostic| {
                    format!(
                        "{}: {}",
                        diagnostic.path,
                        sanitize_error(&diagnostic.message, &source_uri, &self.credentials, &[])
                    )
                })
                .collect();
            let html = placeholder_page(
                "Preview unavailable",
                "Fix the diagnostics to render the dashboard.",
                &errors,
            );
            self.canvas = CanvasState::Placeholder(html);
            return json!({
                "ok": true,
                "parse_ok": true,
                "valid": false,
                "status": "invalid",
                "connection_required": false,
                "missing_credentials": [],
                "diagnostics": diagnostics,
                "lsp_diagnostics": lsp,
                "dashboard": view,
                "schema": schema,
                "credentials": credentials_status,
                "required_credentials": required,
                "source": source_json,
                "render_seq": seq,
            });
        }
        let brand = load_brand_file(&self.root.join("_brand.yml"))
            .ok()
            .flatten();
        let options = RenderOptions {
            debug_plan: false,
            interactive: true,
            client_assets: None,
            brand,
            base_dir: Some(self.root.clone()),
        };
        match DashboardApp::with_options(dashboard.clone(), reader, options) {
            Ok(app) => {
                self.canvas = CanvasState::App(Box::new(app));
                json!({
                    "ok": true,
                    "parse_ok": true,
                    "valid": true,
                    "status": "ok",
                    "connection_required": false,
                    "missing_credentials": [],
                    "diagnostics": diagnostics,
                    "lsp_diagnostics": lsp,
                    "dashboard": view,
                    "schema": schema,
                    "credentials": credentials_status,
                    "required_credentials": required,
                    "source": source_json,
                    "render_seq": seq,
                })
            }
            Err(error) => {
                let message =
                    sanitize_error(&error.to_string(), &source_uri, &self.credentials, &[]);
                let html = placeholder_page(
                    "Preview unavailable",
                    "The dashboard could not be rendered.",
                    std::slice::from_ref(&message),
                );
                self.canvas = CanvasState::Placeholder(html);
                json!({
                    "ok": true,
                    "parse_ok": true,
                    "valid": false,
                    "status": "invalid",
                    "connection_required": false,
                    "missing_credentials": [],
                    "diagnostics": diagnostics,
                    "lsp_diagnostics": lsp,
                    "dashboard": view,
                    "schema": schema,
                    "credentials": credentials_status,
                    "required_credentials": required,
                    "source": source_json,
                    "error": message,
                    "render_seq": seq,
                })
            }
        }
    }

    /// HTML served to the studio canvas iframe (and its interactive scripts).
    pub fn canvas_html(&self) -> String {
        match &self.canvas {
            CanvasState::Empty => placeholder_page(
                "No dashboard open",
                "Create a new dashboard or pick one from the project.",
                &[],
            ),
            CanvasState::Placeholder(html) => html.clone(),
            CanvasState::App(app) => app.render_page().unwrap_or_else(|err| {
                placeholder_page(
                    "Preview unavailable",
                    "The dashboard could not be rendered.",
                    &[err.to_string()],
                )
            }),
        }
    }

    fn canvas_event(&mut self, event: StateEvent) -> Result<(), String> {
        match &mut self.canvas {
            CanvasState::App(app) => app.apply(event).map_err(|err| err.to_string()),
            _ => Err("no live canvas is available for this draft".to_string()),
        }
    }

    fn canvas_choices(&self, param: &str, query: &str) -> Result<Vec<String>, String> {
        match &self.canvas {
            CanvasState::App(app) => app.choices(param, query).map_err(|err| err.to_string()),
            _ => Err("no live canvas is available for this draft".to_string()),
        }
    }

    fn set_credentials(&mut self, values: &serde_json::Map<String, Value>) -> Value {
        for (name, value) in values {
            match value {
                Value::Null => {
                    self.credentials.remove(name);
                }
                Value::String(text) if text.is_empty() => {
                    self.credentials.remove(name);
                }
                Value::String(text) => {
                    self.credentials.insert(name.clone(), text.clone());
                }
                _ => {}
            }
        }
        let text = self.active_text();
        let summary = self.active_credential_status(text.as_deref());
        json!({
            "ok": true,
            "session_keys": self.credentials.keys().collect::<Vec<_>>(),
            "required_credentials": summary.required,
            "credentials": summary.credentials,
        })
    }

    fn credentials_json(&self) -> Value {
        let text = self.active_text();
        let summary = self.active_credential_status(text.as_deref());
        json!({
            "ok": true,
            "session_keys": self.credentials.keys().collect::<Vec<_>>(),
            "required_credentials": summary.required,
            "credentials": summary.credentials,
        })
    }
}

struct CredentialSummary {
    required: Vec<String>,
    credentials: Vec<Value>,
}

fn sanitize_diagnostics(
    diagnostics: &mut [Value],
    lsp: &mut [LspDiagnostic],
    source_uri: &str,
    credentials: &BTreeMap<String, String>,
) {
    for diagnostic in diagnostics {
        if let Some(message) = diagnostic.get("message").and_then(Value::as_str) {
            let clean = sanitize_error(message, source_uri, credentials, &[]);
            if clean != message {
                diagnostic["message"] = Value::String(clean);
            }
        }
    }
    for diagnostic in lsp {
        diagnostic.message = sanitize_error(&diagnostic.message, source_uri, credentials, &[]);
    }
}

fn source_summary(dashboard: &Dashboard) -> Value {
    match active_source(dashboard) {
        Some((name, source)) => json!({
            "name": name,
            "ggsql_uri": safe_reader_display(&source.ggsql_uri),
            "catalog": source.catalog,
            "schema": source.schema,
            "placeholders": env_placeholders(&source.ggsql_uri),
        }),
        None => Value::Null,
    }
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn placeholder_page(title: &str, message: &str, details: &[String]) -> String {
    let detail_html = if details.is_empty() {
        String::new()
    } else {
        let items = details
            .iter()
            .take(12)
            .map(|detail| format!("<li>{}</li>", html_escape(detail)))
            .collect::<Vec<_>>()
            .join("");
        format!("<ul class=\"studio-placeholder-details\">{items}</ul>")
    };
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>q2dash studio canvas</title>\n<style>{css}\n.studio-placeholder {{ max-width: 720px; margin: 48px auto; background: #fff; border: 1px solid #dde2e7; border-radius: 12px; padding: 24px 28px; box-shadow: 0 1px 2px rgba(15,23,42,.04); }}\n.studio-placeholder h2 {{ margin: 0 0 8px; font-size: 1.15rem; }}\n.studio-placeholder p {{ margin: 0 0 10px; color: #5b6773; line-height: 1.5; }}\n.studio-placeholder-details {{ margin: 8px 0 0; padding-left: 20px; color: #7a2e1d; font-size: 0.9rem; }}\n.studio-placeholder-details li {{ margin-bottom: 4px; }}\n</style>\n</head>\n<body>\n<header class=\"dash-header\"><h1>q2dash studio</h1></header>\n<main id=\"main-content\" class=\"content main\"><section class=\"studio-placeholder\"><h2>{title}</h2><p>{message}</p>{detail_html}</section></main>\n</body>\n</html>\n",
        css = dashboard_css(),
        title = html_escape(title),
        message = html_escape(message),
        detail_html = detail_html,
    )
}

// ---------------------------------------------------------------------------
// HTTP server
// ---------------------------------------------------------------------------

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn json_response(stream: &mut TcpStream, status: u16, value: &Value) {
    let body = serde_json::to_vec(value)
        .unwrap_or_else(|_| b"{\"ok\":false,\"error\":\"serialization failed\"}".to_vec());
    write_response(stream, status, "application/json; charset=utf-8", &body);
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let decode = |text: &str| {
            let bytes = text.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut index = 0;
            while index < bytes.len() {
                if bytes[index] == b'%'
                    && index + 2 < bytes.len()
                    && let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3])
                    && let Ok(byte) = u8::from_str_radix(hex, 16)
                {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(if bytes[index] == b'+' {
                    b' '
                } else {
                    bytes[index]
                });
                index += 1;
            }
            String::from_utf8_lossy(&out).to_string()
        };
        out.insert(decode(key), decode(value));
    }
    out
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

struct Request {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Option<Request>, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end;
    loop {
        let read = stream.read(&mut chunk).map_err(|err| err.to_string())?;
        if read == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err("connection closed before request headers completed".to_string());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_header_end(&buffer) {
            header_end = position;
            break;
        }
        if buffer.len() > 128 * 1024 {
            return Err("request headers too large".to_string());
        }
    }
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err("request body too large".to_string());
    }
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let read = stream.read(&mut chunk).map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_end = (body_start + content_length).min(buffer.len());
    Ok(Some(Request {
        method,
        path: path.to_string(),
        query: query.to_string(),
        body: buffer[body_start..body_end].to_vec(),
    }))
}

fn parse_body<T: serde::de::DeserializeOwned>(request: &Request) -> Result<T, String> {
    serde_json::from_slice(&request.body).map_err(|err| format!("invalid JSON request body: {err}"))
}

/// Handle one HTTP connection against the shared studio state.
pub fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<StudioState>>) {
    let request = match read_request(&mut stream) {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(error) => {
            json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
            return;
        }
    };
    let method = request.method.as_str();
    let path = request.path.as_str();
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
            );
        }
        ("GET", "/studio.css") => {
            write_response(
                &mut stream,
                200,
                "text/css; charset=utf-8",
                STUDIO_CSS.as_bytes(),
            );
        }
        ("GET", "/studio.js") => {
            write_response(
                &mut stream,
                200,
                "text/javascript; charset=utf-8",
                STUDIO_JS.as_bytes(),
            );
        }
        ("GET", "/api/state") => {
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            json_response(&mut stream, 200, &guard.state_json());
        }
        ("POST", "/api/open") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.open(path) {
                Ok(value) => json_response(&mut stream, 200, &value),
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }))
                }
            }
        }
        ("POST", "/api/new") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.new_dashboard(name) {
                Ok(value) => json_response(&mut stream, 200, &value),
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }))
                }
            }
        }
        ("POST", "/api/save") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let text = body.get("text").and_then(Value::as_str).unwrap_or("");
            let path = body.get("path").and_then(Value::as_str);
            let overwrite = body
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.save(text, path, overwrite) {
                Ok(value) => {
                    let status = if value.get("ok").and_then(Value::as_bool) == Some(false) {
                        409
                    } else {
                        200
                    };
                    json_response(&mut stream, status, &value);
                }
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }))
                }
            }
        }
        ("POST", "/api/render") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let text = body.get("text").and_then(Value::as_str).unwrap_or("");
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let response = guard.render_draft(text);
            json_response(&mut stream, 200, &response);
        }
        ("POST", "/api/op") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let text = body.get("text").and_then(Value::as_str).unwrap_or("");
            let Some(op) = body.get("op") else {
                json_response(
                    &mut stream,
                    400,
                    &json!({ "ok": false, "error": "missing `op`" }),
                );
                return;
            };
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match qmd::apply_operation(text, &guard.root, op) {
                Ok(new_text) => {
                    json_response(&mut stream, 200, &json!({ "ok": true, "text": new_text }))
                }
                Err(error) => {
                    json_response(&mut stream, 200, &json!({ "ok": false, "error": error }))
                }
            }
        }
        ("GET", "/api/canvas") => {
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let html = guard.canvas_html();
            write_response(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                html.as_bytes(),
            );
        }
        ("POST", "/api/state") => {
            let event: StateEvent = match parse_body(&request) {
                Ok(event) => event,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.canvas_event(event) {
                Ok(()) => json_response(&mut stream, 200, &json!({ "ok": true })),
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }))
                }
            }
        }
        ("GET", "/api/choices") => {
            let params = parse_query(&request.query);
            let param = params.get("param").map(String::as_str).unwrap_or("");
            let query = params.get("q").map(String::as_str).unwrap_or("");
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.canvas_choices(param, query) {
                Ok(choices) => {
                    json_response(&mut stream, 200, &json!({ "ok": true, "choices": choices }))
                }
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }))
                }
            }
        }
        ("GET", "/api/credentials") => {
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            json_response(&mut stream, 200, &guard.credentials_json());
        }
        ("POST", "/api/credentials") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let values = body.get("values").and_then(Value::as_object);
            let Some(values) = values else {
                json_response(
                    &mut stream,
                    400,
                    &json!({ "ok": false, "error": "missing credentials `values` object" }),
                );
                return;
            };
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let response = guard.set_credentials(values);
            json_response(&mut stream, 200, &response);
        }
        ("POST", "/api/source/build") | ("POST", "/api/source/test") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let form: SourceForm = match serde_json::from_value(body.clone()) {
                Ok(form) => form,
                Err(error) => {
                    json_response(
                        &mut stream,
                        400,
                        &json!({ "ok": false, "error": format!("invalid source form: {error}") }),
                    );
                    return;
                }
            };
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let built: Result<BuiltSource, String> = build_source(&form);
            let built = match built {
                Ok(built) => built,
                Err(error) => {
                    json_response(&mut stream, 200, &json!({ "ok": false, "message": error }));
                    return;
                }
            };
            if path == "/api/source/build" {
                json_response(
                    &mut stream,
                    200,
                    &json!({
                        "ok": true,
                        "ggsql_uri": safe_reader_display(&built.ggsql_uri),
                        "env_var": built.env_var,
                        "catalog": built.catalog,
                        "schema": built.schema,
                        "placeholders": built.placeholders,
                    }),
                );
            } else {
                let secret = body.get("secret").and_then(Value::as_str);
                let result = test_source(&form, secret, &guard.credentials, &guard.root);
                json_response(&mut stream, 200, &result);
            }
        }
        ("POST", "/api/csv/preview") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let files: Vec<CsvFileInput> = match serde_json::from_value(
                body.get("files")
                    .cloned()
                    .unwrap_or(Value::Array(Vec::new())),
            ) {
                Ok(files) => files,
                Err(error) => {
                    json_response(
                        &mut stream,
                        400,
                        &json!({ "ok": false, "error": format!("invalid CSV files payload: {error}") }),
                    );
                    return;
                }
            };
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match csv::preview_upload(&guard.root, &files) {
                Ok(value) => json_response(&mut stream, 200, &value),
                Err(error) => {
                    json_response(&mut stream, 200, &json!({ "ok": false, "error": error }))
                }
            }
        }
        ("POST", "/api/csv/commit") => {
            let body: Value = match parse_body(&request) {
                Ok(body) => body,
                Err(error) => {
                    json_response(&mut stream, 400, &json!({ "ok": false, "error": error }));
                    return;
                }
            };
            let text = body.get("text").and_then(Value::as_str).unwrap_or("");
            let files: Vec<CsvFileInput> = match serde_json::from_value(
                body.get("files")
                    .cloned()
                    .unwrap_or(Value::Array(Vec::new())),
            ) {
                Ok(files) => files,
                Err(error) => {
                    json_response(
                        &mut stream,
                        400,
                        &json!({ "ok": false, "error": format!("invalid CSV files payload: {error}") }),
                    );
                    return;
                }
            };
            let choices: Vec<CsvTableChoice> = match serde_json::from_value(
                body.get("tables")
                    .cloned()
                    .unwrap_or(Value::Array(Vec::new())),
            ) {
                Ok(choices) => choices,
                Err(error) => {
                    json_response(
                        &mut stream,
                        400,
                        &json!({ "ok": false, "error": format!("invalid table choices: {error}") }),
                    );
                    return;
                }
            };
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match csv::commit_upload(&guard.root, &files, &choices) {
                Ok(outcome) => {
                    let op = json!({
                        "op": "set_source",
                        "name": DEFAULT_SOURCE_NAME,
                        "ggsql_uri": outcome.source_uri,
                    });
                    match qmd::apply_operation(text, &guard.root, &op) {
                        Ok(new_text) => json_response(
                            &mut stream,
                            200,
                            &json!({
                                "ok": true,
                                "text": new_text,
                                "imported": outcome.imported,
                                "source": { "name": DEFAULT_SOURCE_NAME, "ggsql_uri": outcome.source_uri },
                            }),
                        ),
                        Err(error) => {
                            json_response(&mut stream, 200, &json!({ "ok": false, "error": error }))
                        }
                    }
                }
                Err(CsvCommitError::NeedsConfirmation(tables)) => json_response(
                    &mut stream,
                    409,
                    &json!({
                        "ok": false,
                        "needs_confirmation": tables,
                        "error": format!("confirm replacement of existing table(s): {}", tables.join(", ")),
                    }),
                ),
                Err(CsvCommitError::Message(error)) => {
                    json_response(&mut stream, 200, &json!({ "ok": false, "error": error }))
                }
            }
        }
        _ => {
            json_response(
                &mut stream,
                404,
                &json!({ "ok": false, "error": "not found" }),
            );
        }
    }
}

/// Bind a studio server. Returns the listener and bound address; callers can
/// serve it on a thread (tests) or via [`serve_studio`] (CLI).
pub fn bind_studio(
    config: &StudioConfig,
) -> Result<(TcpListener, std::net::SocketAddr, Arc<Mutex<StudioState>>), StudioError> {
    let (root, active) = resolve_project(&config.target)?;
    let listener = TcpListener::bind(&config.bind)
        .map_err(|err| StudioError::Message(format!("could not bind {}: {err}", config.bind)))?;
    let addr = listener.local_addr()?;
    let state = Arc::new(Mutex::new(StudioState::new(root, active)));
    Ok((listener, addr, state))
}

/// Serve the studio until the listener fails (CLI entry point).
pub fn serve_studio(config: StudioConfig) -> Result<(), StudioError> {
    let (listener, addr, state) = bind_studio(&config)?;
    println!("q2dash studio: http://{addr}/");
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => handle_connection(stream, state.clone()),
            Err(error) => eprintln!("studio connection error: {error}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
