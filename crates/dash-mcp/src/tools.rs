//! Shared dashboard tool core used by both the `q2dash` CLI and the stdio
//! MCP server. Every tool returns JSON-ready `serde_json::Value` results.
//!
//! Data-plane tools report an explicit `status`:
//! - `reachable`: the live database connection was used;
//! - `cached`: the live connection failed and a `.q2dash/schema/*.json`
//!   snapshot was used instead;
//! - `unavailable`: neither the live connection nor a snapshot was usable.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use dash_exec::{ChangeKind, Executor, UriReader, dialect_for_reader};
use dash_ir::{Component, Dashboard, LayoutNode, Source};
use dash_q2_adapter::{
    LspDiagnostic, format_diagnostics, parse_dashboard_file, to_lsp_diagnostics,
};
use dash_render::{RenderOptions, load_brand_file, render_dashboard_with_options};
use dash_runtime::Runtime;
use dash_schema::validate_with_schema;
use dash_semantics::{Diagnostic, ValidationReport};
use ggsql::array_util::value_to_string;
use ggsql::reader::Reader;
use serde_json::{Value, json};

use crate::snapshot::{
    SnapshotSource, SnapshotTable, build_snapshot_reader, capture_snapshot, load_snapshot,
    save_snapshot, snapshot_path,
};

const DEFAULT_SOURCE_URI: &str = "sqlite://:memory:";
const DEFAULT_SOURCE_NAME: &str = "local";

// ---------------------------------------------------------------------------
// Connection URI redaction / secret hygiene
// ---------------------------------------------------------------------------

/// Environment variable names referenced as `${NAME}` in a connection URI.
pub fn env_placeholders(uri: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut rest = uri;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let name = &after[..end];
        if !name.is_empty() {
            names.insert(name.to_string());
        }
        rest = &after[end + 1..];
    }
    names.into_iter().collect()
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("password")
        || lower.contains("pwd")
        || lower.contains("secret")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("access_key")
        || lower.contains("credential")
        || lower.contains("auth")
}

/// Redact credentials from a connection URI, keeping scheme/host/path and
/// non-secret parameters (such as `catalog`/`schema`) so models can reason
/// about the source without ever seeing a secret.
pub fn redact_uri(uri: &str) -> String {
    let Some(scheme_end) = uri.find("://") else {
        return redact_key_value_text(uri);
    };
    let after_scheme = scheme_end + 3;
    let authority_end = uri[after_scheme..]
        .find(['/', '?', '#'])
        .map(|offset| after_scheme + offset)
        .unwrap_or(uri.len());
    let mut out = String::new();
    out.push_str(&uri[..after_scheme]);
    let authority = &uri[after_scheme..authority_end];
    match authority.rfind('@') {
        Some(at) => {
            out.push_str("***@");
            out.push_str(&authority[at + 1..]);
        }
        None => out.push_str(authority),
    }
    let tail = &uri[authority_end..];
    match tail.find('?') {
        Some(query_start) => {
            out.push_str(&tail[..=query_start]);
            let query = &tail[query_start + 1..];
            let (query, fragment) = match query.find('#') {
                Some(hash) => (&query[..hash], Some(&query[hash..])),
                None => (query, None),
            };
            let redacted: Vec<String> = query
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((key, _)) if is_secret_key(key) => format!("{key}=***"),
                    _ => pair.to_string(),
                })
                .collect();
            out.push_str(&redacted.join("&"));
            if let Some(fragment) = fragment {
                out.push_str(fragment);
            }
        }
        None => out.push_str(&redact_key_value_text(tail)),
    }
    out
}

/// Mask `key=value` pairs inside ODBC-style or scheme-less strings.
fn redact_key_value_text(text: &str) -> String {
    let separator = if text.contains(';') { ';' } else { '&' };
    text.split(separator)
        .map(|part| {
            if let Some((key, _)) = part.split_once('=')
                && is_secret_key(key.trim())
            {
                return format!("{}=***", key.trim());
            }
            part.to_string()
        })
        .collect::<Vec<_>>()
        .join(&separator.to_string())
}

/// Remove secret env values (and URI credentials) from a diagnostic/error
/// string before it leaves a tool.
pub fn sanitize_error(message: &str, uri: &str) -> String {
    let mut out = message.to_string();
    for name in env_placeholders(uri) {
        if let Ok(value) = std::env::var(&name)
            && value.len() >= 3
        {
            out = out.replace(&value, "***");
        }
    }
    mask_uris_in_text(&out)
}

fn mask_uris_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let after = index + 3;
        out.push_str(&rest[..after]);
        let candidate = &rest[after..];
        let end = candidate
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            })
            .unwrap_or(candidate.len());
        let token = &candidate[..end];
        let authority_end = token.find(['/', '?', '#']).unwrap_or(token.len());
        let authority = &token[..authority_end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***@");
                out.push_str(&token[at + 1..]);
            }
            None => out.push_str(token),
        }
        rest = &candidate[end..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn source_summary(name: &str, source: &Source) -> Value {
    json!({
        "name": name,
        "ggsql_uri": redact_uri(&source.ggsql_uri),
        "catalog": source.catalog,
        "schema": source.schema,
        "required_env": env_placeholders(&source.ggsql_uri),
    })
}

/// Declared sources with the implicit default when the dashboard declares none.
pub fn all_sources(dashboard: &Dashboard) -> Vec<(String, Source)> {
    if dashboard.frontmatter.sources.is_empty() {
        return vec![(
            DEFAULT_SOURCE_NAME.to_string(),
            Source {
                ggsql_uri: DEFAULT_SOURCE_URI.to_string(),
                catalog: None,
                schema: None,
            },
        )];
    }
    dashboard
        .frontmatter
        .sources
        .iter()
        .map(|(name, source)| (name.clone(), source.clone()))
        .collect()
}

/// Resolve the named source, or the first declared source.
pub fn resolve_source(
    dashboard: &Dashboard,
    name: Option<&str>,
) -> Result<(String, Source), String> {
    let sources = all_sources(dashboard);
    match name {
        Some(wanted) => sources
            .into_iter()
            .find(|(source_name, _)| source_name == wanted)
            .ok_or_else(|| {
                let available: Vec<String> =
                    all_sources(dashboard).into_iter().map(|(n, _)| n).collect();
                format!(
                    "unknown source {wanted:?}; declared sources: {}",
                    available.join(", ")
                )
            }),
        None => sources
            .into_iter()
            .next()
            .ok_or_else(|| "dashboard declares no sources".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Parsing / validation helpers
// ---------------------------------------------------------------------------

pub(crate) struct ParsedDashboard {
    pub(crate) dashboard: Dashboard,
    pub(crate) source_text: String,
}

pub(crate) fn parse_dashboard(path: &Path) -> Result<ParsedDashboard, String> {
    let dashboard = parse_dashboard_file(path).map_err(|err| err.to_string())?;
    let source_text = fs::read_to_string(path).unwrap_or_default();
    Ok(ParsedDashboard {
        dashboard,
        source_text,
    })
}

pub(crate) fn read_init_sql(init_sql: Option<&Path>) -> Result<Option<String>, String> {
    match init_sql {
        Some(path) => fs::read_to_string(path)
            .map(Some)
            .map_err(|err| format!("could not read init SQL {}: {err}", path.display())),
        None => Ok(None),
    }
}

pub(crate) fn run_init_sql(reader: &dyn Reader, init_sql: Option<&str>) -> Result<(), String> {
    let Some(sql) = init_sql else {
        return Ok(());
    };
    for statement in sql.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        reader
            .execute_sql(statement)
            .map_err(|err| format!("init SQL failed: {err}"))?;
    }
    Ok(())
}

pub(crate) fn open_source_reader(source: &Source) -> Result<UriReader, String> {
    UriReader::open_with_env(&source.ggsql_uri, &BTreeMap::new())
        .map_err(|err| sanitize_error(&err.to_string(), &source.ggsql_uri))
}

pub(crate) fn diagnostics_payload(
    report: &ValidationReport,
    dashboard: &Dashboard,
    path: &Path,
    source_text: &str,
) -> (Vec<LspDiagnostic>, String) {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("dashboard.qmd");
    let lsp = to_lsp_diagnostics(report, dashboard);
    let text = format_diagnostics(report, dashboard, file_name, source_text);
    (lsp, text)
}

fn schema_diagnostic_is_sqlite_object_error(diagnostic: &Diagnostic) -> bool {
    let message = diagnostic.message.to_ascii_lowercase();
    message.contains("no such table") || message.contains("no such column")
}

/// Result of validating a dashboard against the live source or a snapshot.
struct ValidationRun {
    report: ValidationReport,
    lsp: Vec<LspDiagnostic>,
    text: String,
    status: &'static str,
    complete: bool,
    schema: Value,
}

impl ValidationRun {
    fn valid(&self) -> bool {
        self.report.is_valid()
    }

    fn errors(&self) -> usize {
        self.report.errors().count()
    }

    fn warnings(&self) -> usize {
        self.report.warnings().count()
    }

    fn to_json(&self, path: &Path) -> Value {
        json!({
            "ok": self.valid(),
            "path": path.display().to_string(),
            "valid": self.valid(),
            "complete": self.complete,
            "status": self.status,
            "errors": self.errors(),
            "warnings": self.warnings(),
            "schema": self.schema,
            "diagnostics": self.lsp,
            "text": self.text,
        })
    }
}

/// Validate static semantics plus schema probes. Uses the live source when
/// reachable; otherwise falls back to the `.q2dash/schema/<source>.json`
/// snapshot (best-effort, reporting only missing table/column errors).
fn validate_with_fallback(
    path: &Path,
    init_sql: Option<&Path>,
    source_name: Option<&str>,
) -> Result<ValidationRun, String> {
    let parsed = parse_dashboard(path)?;
    let (name, source) = resolve_source(&parsed.dashboard, source_name)?;
    let init_sql_text = read_init_sql(init_sql)?;
    let mut static_report = dash_semantics::validate(&parsed.dashboard);
    dash_semantics::extend_image_file_checks(
        &mut static_report,
        &parsed.dashboard,
        path.parent().unwrap_or_else(|| Path::new(".")),
    );
    let snap_path = snapshot_path(path, &name);

    match open_source_reader(&source) {
        Ok(reader) => {
            run_init_sql(&reader, init_sql_text.as_deref())?;
            let schema_report = validate_with_schema(&parsed.dashboard, &reader);
            let mut diagnostics = static_report.diagnostics;
            diagnostics.extend(schema_report.diagnostics);
            let report = ValidationReport { diagnostics };
            let (lsp, text) =
                diagnostics_payload(&report, &parsed.dashboard, path, &parsed.source_text);
            Ok(ValidationRun {
                report,
                lsp,
                text,
                status: "reachable",
                complete: true,
                schema: json!({
                    "status": "reachable",
                    "mode": "live",
                    "source": source_summary(&name, &source),
                }),
            })
        }
        Err(open_error) => {
            if snap_path.is_file() {
                match load_snapshot(&snap_path) {
                    Ok(snapshot) => {
                        let built = build_snapshot_reader(&snapshot)?;
                        let schema_report = validate_with_schema(&parsed.dashboard, &built.reader);
                        let mut schema_diagnostics = Vec::new();
                        let mut unverified = 0usize;
                        for diagnostic in schema_report.diagnostics {
                            if schema_diagnostic_is_sqlite_object_error(&diagnostic) {
                                schema_diagnostics.push(diagnostic);
                            } else {
                                unverified += 1;
                            }
                        }
                        let mut diagnostics = static_report.diagnostics;
                        diagnostics.extend(schema_diagnostics);
                        let report = ValidationReport { diagnostics };
                        let (lsp, text) = diagnostics_payload(
                            &report,
                            &parsed.dashboard,
                            path,
                            &parsed.source_text,
                        );
                        Ok(ValidationRun {
                            report,
                            lsp,
                            text,
                            status: "cached",
                            complete: false,
                            schema: json!({
                                "status": "cached",
                                "mode": "snapshot",
                                "source": source_summary(&name, &source),
                                "snapshot": snap_path.display().to_string(),
                                "captured_at": snapshot.captured_at,
                                "snapshot_source": snapshot.source,
                                "tables": snapshot.tables.len(),
                                "loaded_tables": built.loaded_tables,
                                "skipped_tables": built.skipped_tables,
                                "unverified_probes": unverified,
                                "message": "live source unreachable; validated against cached schema snapshot (best effort)",
                                "live_error": open_error,
                            }),
                        })
                    }
                    Err(snapshot_error) => Ok(unavailable_validation(
                        parsed,
                        path,
                        &name,
                        &source,
                        &snap_path,
                        static_report,
                        format!("{open_error}; {snapshot_error}"),
                    )),
                }
            } else {
                Ok(unavailable_validation(
                    parsed,
                    path,
                    &name,
                    &source,
                    &snap_path,
                    static_report,
                    open_error,
                ))
            }
        }
    }
}

fn unavailable_validation(
    parsed: ParsedDashboard,
    path: &Path,
    name: &str,
    source: &Source,
    snap_path: &Path,
    static_report: ValidationReport,
    error: String,
) -> ValidationRun {
    let report = ValidationReport {
        diagnostics: static_report.diagnostics,
    };
    let (lsp, text) = diagnostics_payload(&report, &parsed.dashboard, path, &parsed.source_text);
    ValidationRun {
        report,
        lsp,
        text,
        status: "unavailable",
        complete: false,
        schema: json!({
            "status": "unavailable",
            "mode": "static_only",
            "source": source_summary(name, source),
            "snapshot": snap_path.display().to_string(),
            "snapshot_found": false,
            "message": "live source unreachable and no schema snapshot is available; schema validation was skipped",
            "error": error,
        }),
    }
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

fn component_summary(component: &Component) -> Value {
    match component {
        Component::Plot(block) => json!({
            "kind": "plot",
            "id": block.id,
            "title": block.title,
            "query": block.query,
        }),
        Component::Table(block) => json!({
            "kind": "table",
            "id": block.id,
            "title": block.title,
            "query": block.query,
        }),
        Component::Metric(card) => json!({
            "kind": "metric",
            "id": card.id,
            "title": card.title,
            "metric": card.metric,
        }),
        Component::Input(input) => json!({
            "kind": "input",
            "param": input.param,
        }),
        Component::Text(block) => json!({
            "kind": "text",
            "text": block.text,
        }),
        Component::Code(block) => json!({
            "kind": "code",
            "language": block.language,
            "code": block.code,
        }),
        Component::Gauge(card) => json!({
            "kind": "gauge",
            "id": card.id,
            "title": card.title,
            "metric": card.metric,
        }),
        Component::Funnel(block) => json!({
            "kind": "funnel",
            "id": block.id,
            "title": block.title,
            "stages": block.stages.iter().map(|stage| &stage.metric).collect::<Vec<_>>(),
        }),
        Component::Pivot(block) => json!({
            "kind": "pivot",
            "id": block.id,
            "title": block.title,
            "model": block.model,
        }),
        Component::Image(block) => json!({
            "kind": "image",
            "id": block.id,
            "title": block.title,
            "src": block.src,
            "areas_model": block.areas_model,
            "areas": block.areas.len(),
        }),
        Component::Button(block) => json!({
            "kind": "button",
            "id": block.id,
            "label": block.label,
            "action": block.action.as_ref().map(|action| format!("{:?}", action.kind)),
        }),
    }
}

fn collect_components(nodes: &[LayoutNode], out: &mut Vec<Value>) {
    for node in nodes {
        match node {
            LayoutNode::Section(section) => collect_components(&section.children, out),
            LayoutNode::Card(card) => collect_components(&card.children, out),
            LayoutNode::Group(group) => collect_components(&group.children, out),
            LayoutNode::Component(component) => out.push(component_summary(component)),
        }
    }
}

/// Parse a dashboard and summarize its declarations and components.
pub fn describe_dashboard(path: &Path) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let dashboard = &parsed.dashboard;
    let frontmatter = &dashboard.frontmatter;
    let mut components = Vec::new();
    collect_components(&dashboard.layout, &mut components);
    let sources: Vec<Value> = all_sources(dashboard)
        .iter()
        .map(|(name, source)| {
            let snap = snapshot_path(path, name);
            let mut summary = source_summary(name, source);
            if let Some(object) = summary.as_object_mut() {
                object.insert(
                    "snapshot".to_string(),
                    json!({
                        "path": snap.display().to_string(),
                        "exists": snap.is_file(),
                    }),
                );
            }
            summary
        })
        .collect();
    let models: BTreeMap<String, Value> = frontmatter
        .models
        .iter()
        .map(|(name, model)| {
            (
                name.clone(),
                json!({
                    "sql": model.sql,
                    "filter_by": model.filter_by,
                    "execution": model.execution,
                }),
            )
        })
        .collect();
    let static_report = dash_semantics::validate(dashboard);
    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "title": frontmatter.title,
        "subtitle": frontmatter.subtitle,
        "author": frontmatter.author,
        "sources": sources,
        "dimensions": frontmatter.dimensions,
        "params": frontmatter.params,
        "selections": frontmatter.selections,
        "models": models,
        "metrics": frontmatter.metrics,
        "components": components,
        "static_validation": {
            "valid": static_report.is_valid(),
            "errors": static_report.errors().count(),
            "warnings": static_report.warnings().count(),
        },
    }))
}

/// Validate a dashboard (static + schema, live or cached snapshot).
pub fn validate_dashboard(
    path: &Path,
    init_sql: Option<&Path>,
    source: Option<&str>,
) -> Result<Value, String> {
    let run = validate_with_fallback(path, init_sql, source)?;
    Ok(run.to_json(path))
}

/// Render a dashboard to static HTML. Requires a live source; prints nothing
/// and returns `status: "unavailable"` when the source cannot be reached.
pub fn render_dashboard(
    path: &Path,
    output: Option<&Path>,
    init_sql: Option<&Path>,
    debug_plan: bool,
    source: Option<&str>,
) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let (name, resolved_source) = resolve_source(&parsed.dashboard, source)?;
    let init_sql_text = read_init_sql(init_sql)?;
    let reader = match open_source_reader(&resolved_source) {
        Ok(reader) => reader,
        Err(error) => {
            return Ok(json!({
                "ok": false,
                "status": "unavailable",
                "message": "live source unreachable; rendering requires data access (use the CLI preview or run where the database is reachable)",
                "error": error,
                "source": source_summary(&name, &resolved_source),
            }));
        }
    };
    run_init_sql(&reader, init_sql_text.as_deref())?;
    let mut static_report = dash_semantics::validate(&parsed.dashboard);
    dash_semantics::extend_image_file_checks(
        &mut static_report,
        &parsed.dashboard,
        path.parent().unwrap_or_else(|| Path::new(".")),
    );
    let schema_report = validate_with_schema(&parsed.dashboard, &reader);
    let mut diagnostics = static_report.diagnostics;
    diagnostics.extend(schema_report.diagnostics);
    let report = ValidationReport { diagnostics };
    if !report.is_valid() {
        let (lsp, text) =
            diagnostics_payload(&report, &parsed.dashboard, path, &parsed.source_text);
        return Ok(json!({
            "ok": false,
            "status": "reachable",
            "valid": false,
            "errors": report.errors().count(),
            "warnings": report.warnings().count(),
            "source": source_summary(&name, &resolved_source),
            "diagnostics": lsp,
            "text": text,
            "message": "dashboard validation failed; nothing was rendered",
        }));
    }
    let runtime = Runtime::new(parsed.dashboard.clone()).with_dialect(dialect_for_reader(&reader));
    let brand = load_brand_file(
        &path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("_brand.yml"),
    )
    .ok()
    .flatten();
    let options = RenderOptions {
        debug_plan,
        interactive: false,
        client_assets: None,
        brand,
        base_dir: Some(
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
        ),
    };
    let html = render_dashboard_with_options(&parsed.dashboard, &runtime, &reader, &options)
        .map_err(|err| format!("render failed: {err}"))?;
    let output_path = match output {
        Some(output) => output.to_path_buf(),
        None => {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("dashboard");
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .join(".q2dash/renders")
                .join(format!("{stem}.html"))
        }
    };
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
    }
    fs::write(&output_path, &html)
        .map_err(|err| format!("could not write {}: {err}", output_path.display()))?;
    Ok(json!({
        "ok": true,
        "status": "reachable",
        "valid": true,
        "output": output_path.display().to_string(),
        "bytes": html.len(),
        "source": source_summary(&name, &resolved_source),
    }))
}

/// Execute the initial load and return the planner's explanation and plan.
pub fn plan_dashboard(
    path: &Path,
    init_sql: Option<&Path>,
    source: Option<&str>,
) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let (name, resolved_source) = resolve_source(&parsed.dashboard, source)?;
    let init_sql_text = read_init_sql(init_sql)?;
    let reader = match open_source_reader(&resolved_source) {
        Ok(reader) => reader,
        Err(error) => {
            return Ok(json!({
                "ok": false,
                "status": "unavailable",
                "message": "live source unreachable; planning requires model statistics from the database",
                "error": error,
                "source": source_summary(&name, &resolved_source),
            }));
        }
    };
    run_init_sql(&reader, init_sql_text.as_deref())?;
    let mut static_report = dash_semantics::validate(&parsed.dashboard);
    dash_semantics::extend_image_file_checks(
        &mut static_report,
        &parsed.dashboard,
        path.parent().unwrap_or_else(|| Path::new(".")),
    );
    let schema_report = validate_with_schema(&parsed.dashboard, &reader);
    let mut diagnostics = static_report.diagnostics;
    diagnostics.extend(schema_report.diagnostics);
    let report = ValidationReport { diagnostics };
    if !report.is_valid() {
        let (lsp, text) =
            diagnostics_payload(&report, &parsed.dashboard, path, &parsed.source_text);
        return Ok(json!({
            "ok": false,
            "status": "reachable",
            "valid": false,
            "errors": report.errors().count(),
            "warnings": report.warnings().count(),
            "source": source_summary(&name, &resolved_source),
            "diagnostics": lsp,
            "text": text,
            "message": "dashboard validation failed; no plan was produced",
        }));
    }
    let runtime = Runtime::new(parsed.dashboard.clone()).with_dialect(dialect_for_reader(&reader));
    let mut executor = Executor::from_owned(parsed.dashboard.clone(), reader)
        .map_err(|err| format!("could not build executor: {err}"))?;
    executor
        .evaluate(&runtime, ChangeKind::Initial)
        .map_err(|err| format!("initial evaluation failed: {err}"))?;
    let explain = executor.explain();
    let placements: BTreeMap<String, &'static str> = executor
        .placements()
        .iter()
        .map(|(model, placement)| {
            let label = match placement {
                dash_exec::Placement::Warehouse => "warehouse",
                dash_exec::Placement::Cache => "cache",
                dash_exec::Placement::Browser => "browser",
            };
            (model.clone(), label)
        })
        .collect();
    let models: Vec<Value> = executor
        .last_plan()
        .map(|plan| {
            plan.models
                .iter()
                .map(|model| {
                    json!({
                        "model": model.model,
                        "placement": match model.placement {
                            dash_exec::Placement::Warehouse => "warehouse",
                            dash_exec::Placement::Cache => "cache",
                            dash_exec::Placement::Browser => "browser",
                        },
                        "reason": model.reason,
                        "query_warehouse": model.query_warehouse,
                        "materialize_cache": model.materialize_cache,
                        "publish_extract": model.publish_extract,
                        "escalated": model.escalated,
                        "extract_columns": model.extract_columns,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let cache_models: Vec<Value> = parsed
        .dashboard
        .frontmatter
        .models
        .keys()
        .map(|model| {
            let stats = executor.cache().stats(model);
            json!({
                "model": model,
                "stored": executor.cache().has(model),
                "rows": stats.as_ref().map(|s| s.rows),
                "bytes": stats.as_ref().map(|s| s.bytes),
            })
        })
        .collect();
    Ok(json!({
        "ok": true,
        "status": "reachable",
        "explain": explain,
        "placements": placements,
        "models": models,
        "cache": cache_models,
        "source": source_summary(&name, &resolved_source),
    }))
}

/// Discovery of tables for a live reader when catalog/schema filters are not
/// pinned. Mirrors [`capture_snapshot`]'s catalog/schema enumeration.
pub(crate) fn discover_tables(
    reader: &dyn Reader,
    catalog_filter: Option<&str>,
    schema_filter: Option<&str>,
) -> Vec<SnapshotTable> {
    let mut catalogs = match catalog_filter {
        Some(catalog) if !catalog.is_empty() => vec![catalog.to_string()],
        _ => reader.list_catalogs().unwrap_or_default(),
    };
    if catalogs.is_empty() {
        catalogs.push(String::new());
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for catalog in &catalogs {
        let mut schemas = match schema_filter {
            Some(schema) if !schema.is_empty() => vec![schema.to_string()],
            _ => reader.list_schemas(catalog).unwrap_or_default(),
        };
        if schemas.is_empty() {
            schemas.push(String::new());
        }
        for schema in &schemas {
            let Ok(found) = reader.list_tables(catalog, schema) else {
                continue;
            };
            for table in found {
                let key = (catalog.clone(), schema.clone(), table.name.clone());
                if seen.insert(key) {
                    out.push(SnapshotTable {
                        catalog: catalog.clone(),
                        schema: schema.clone(),
                        name: table.name,
                        table_type: table.table_type,
                        columns: Vec::new(),
                    });
                }
            }
        }
    }
    out.sort_by(|left, right| {
        (&left.catalog, &left.schema, &left.name).cmp(&(&right.catalog, &right.schema, &right.name))
    });
    out
}

fn table_entry(table: &SnapshotTable) -> Value {
    let qualified = match (table.catalog.is_empty(), table.schema.is_empty()) {
        (true, true) => table.name.clone(),
        (true, false) => format!("{}.{}", table.schema, table.name),
        (false, true) => format!("{}.{}", table.catalog, table.name),
        (false, false) => format!("{}.{}.{}", table.catalog, table.schema, table.name),
    };
    json!({
        "name": table.name,
        "qualified_name": qualified,
        "catalog": table.catalog,
        "schema": table.schema,
        "table_type": table.table_type,
    })
}

/// List tables of a source, live when reachable or from its snapshot.
pub fn describe_source(
    path: &Path,
    source: Option<&str>,
    init_sql: Option<&Path>,
    limit: Option<usize>,
) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let (name, resolved) = resolve_source(&parsed.dashboard, source)?;
    let limit = limit.unwrap_or(200).max(1);
    let init_sql_text = read_init_sql(init_sql)?;
    let snap_path = snapshot_path(path, &name);
    match open_source_reader(&resolved) {
        Ok(reader) => {
            run_init_sql(&reader, init_sql_text.as_deref())?;
            let tables = discover_tables(
                &reader,
                resolved.catalog.as_deref(),
                resolved.schema.as_deref(),
            );
            let total = tables.len();
            let entries: Vec<Value> = tables.iter().take(limit).map(table_entry).collect();
            Ok(json!({
                "ok": true,
                "status": "reachable",
                "source": source_summary(&name, &resolved),
                "tables": entries,
                "total": total,
                "truncated": total > limit,
                "limit": limit,
            }))
        }
        Err(open_error) => {
            if snap_path.is_file() {
                let snapshot = load_snapshot(&snap_path)?;
                let total = snapshot.tables.len();
                let entries: Vec<Value> = snapshot
                    .tables
                    .iter()
                    .take(limit)
                    .map(table_entry)
                    .collect();
                return Ok(json!({
                    "ok": true,
                    "status": "cached",
                    "source": source_summary(&name, &resolved),
                    "snapshot": snap_path.display().to_string(),
                    "captured_at": snapshot.captured_at,
                    "snapshot_source": snapshot.source,
                    "tables": entries,
                    "total": total,
                    "truncated": total > limit,
                    "limit": limit,
                    "message": "live source unreachable; listing tables from cached schema snapshot",
                    "live_error": open_error,
                }));
            }
            Ok(json!({
                "ok": false,
                "status": "unavailable",
                "source": source_summary(&name, &resolved),
                "tables": [],
                "total": 0,
                "truncated": false,
                "snapshot": snap_path.display().to_string(),
                "message": "live source unreachable and no schema snapshot is available; run the snapshot tool while connected to create one",
                "error": open_error,
            }))
        }
    }
}

/// Resolve a table request to (catalog, schema, table) using qualified names
/// or live discovery. Returns None when the table cannot be located.
fn locate_table_live(
    reader: &dyn Reader,
    source: &Source,
    table: &str,
    catalog: Option<&str>,
    schema: Option<&str>,
) -> Option<(String, String, String)> {
    let parts: Vec<&str> = table.split('.').collect();
    let (mut catalog, mut schema, table_name) = match parts.as_slice() {
        [name] => (
            catalog.map(str::to_string),
            schema.map(str::to_string),
            (*name).to_string(),
        ),
        [schema_part, name] => (
            catalog.map(str::to_string),
            schema
                .map(str::to_string)
                .or_else(|| Some((*schema_part).to_string())),
            (*name).to_string(),
        ),
        [catalog_part, schema_part, name] => (
            catalog
                .map(str::to_string)
                .or_else(|| Some((*catalog_part).to_string())),
            schema
                .map(str::to_string)
                .or_else(|| Some((*schema_part).to_string())),
            (*name).to_string(),
        ),
        _ => return None,
    };
    catalog = catalog.or_else(|| source.catalog.clone());
    schema = schema.or_else(|| source.schema.clone());
    if catalog.is_some() && schema.is_some() {
        return Some((
            catalog.unwrap_or_default(),
            schema.unwrap_or_default(),
            table_name,
        ));
    }
    let found = discover_tables(
        reader,
        catalog.as_deref().or(source.catalog.as_deref()),
        schema.as_deref().or(source.schema.as_deref()),
    );
    for candidate in &found {
        let matches_plain = candidate.name.eq_ignore_ascii_case(&table_name)
            && schema
                .as_deref()
                .is_none_or(|wanted| candidate.schema.eq_ignore_ascii_case(wanted));
        let qualified = if candidate.schema.is_empty() {
            candidate.name.clone()
        } else {
            format!("{}.{}", candidate.schema, candidate.name)
        };
        if matches_plain || qualified.eq_ignore_ascii_case(table) {
            return Some((
                candidate.catalog.clone(),
                candidate.schema.clone(),
                candidate.name.clone(),
            ));
        }
    }
    None
}

/// Describe a table's columns, live when reachable or from its snapshot.
pub fn describe_table(
    path: &Path,
    table: &str,
    source: Option<&str>,
    catalog: Option<&str>,
    schema: Option<&str>,
    init_sql: Option<&Path>,
) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let (name, resolved) = resolve_source(&parsed.dashboard, source)?;
    let init_sql_text = read_init_sql(init_sql)?;
    let snap_path = snapshot_path(path, &name);
    match open_source_reader(&resolved) {
        Ok(reader) => {
            run_init_sql(&reader, init_sql_text.as_deref())?;
            let Some((catalog, schema, table_name)) =
                locate_table_live(&reader, &resolved, table, catalog, schema)
            else {
                return Ok(json!({
                    "ok": false,
                    "status": "reachable",
                    "found": false,
                    "source": source_summary(&name, &resolved),
                    "table": table,
                    "columns": [],
                    "message": format!("table {table:?} was not found in source {name:?}"),
                }));
            };
            let columns = reader
                .list_columns(&catalog, &schema, &table_name)
                .map_err(|err| format!("could not list columns for {table:?}: {err}"))?;
            let found = !columns.is_empty();
            Ok(json!({
                "ok": found,
                "status": "reachable",
                "found": found,
                "source": source_summary(&name, &resolved),
                "table": {"catalog": catalog, "schema": schema, "name": table_name},
                "columns": columns.iter().map(|column| json!({
                    "name": column.name,
                    "data_type": column.data_type,
                })).collect::<Vec<_>>(),
                "message": if found { Value::Null } else { json!(format!("table {table:?} has no columns or was not found")) },
            }))
        }
        Err(open_error) => {
            if snap_path.is_file() {
                let snapshot = load_snapshot(&snap_path)?;
                if let Some(found) = snapshot.find_table(table) {
                    return Ok(json!({
                        "ok": true,
                        "status": "cached",
                        "found": true,
                        "source": source_summary(&name, &resolved),
                        "snapshot": snap_path.display().to_string(),
                        "captured_at": snapshot.captured_at,
                        "table": {
                            "catalog": found.catalog,
                            "schema": found.schema,
                            "name": found.name,
                            "table_type": found.table_type,
                        },
                        "columns": found.columns.iter().map(|column| json!({
                            "name": column.name,
                            "data_type": column.data_type,
                        })).collect::<Vec<_>>(),
                        "message": "live source unreachable; columns are from the cached schema snapshot",
                        "live_error": open_error,
                    }));
                }
                let available: Vec<String> = snapshot.table_names().into_iter().take(50).collect();
                return Ok(json!({
                    "ok": false,
                    "status": "cached",
                    "found": false,
                    "source": source_summary(&name, &resolved),
                    "snapshot": snap_path.display().to_string(),
                    "captured_at": snapshot.captured_at,
                    "table": table,
                    "columns": [],
                    "available_tables": available,
                    "message": format!("table {table:?} is not in the cached schema snapshot; refresh it with the snapshot tool while connected"),
                    "live_error": open_error,
                }));
            }
            Ok(json!({
                "ok": false,
                "status": "unavailable",
                "found": false,
                "source": source_summary(&name, &resolved),
                "table": table,
                "columns": [],
                "snapshot": snap_path.display().to_string(),
                "message": "live source unreachable and no schema snapshot is available; run the snapshot tool while connected to create one",
                "error": open_error,
            }))
        }
    }
}

/// Capture the live source schema into `.q2dash/schema/<source>.json`.
pub fn capture_schema_snapshot(
    path: &Path,
    source: Option<&str>,
    output: Option<&Path>,
    catalog: Option<&str>,
    schema: Option<&str>,
    init_sql: Option<&Path>,
) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let (name, resolved) = resolve_source(&parsed.dashboard, source)?;
    let init_sql_text = read_init_sql(init_sql)?;
    let reader = match open_source_reader(&resolved) {
        Ok(reader) => reader,
        Err(error) => {
            return Ok(json!({
                "ok": false,
                "status": "unavailable",
                "message": "live source unreachable; cannot capture a schema snapshot",
                "error": error,
                "source": source_summary(&name, &resolved),
            }));
        }
    };
    run_init_sql(&reader, init_sql_text.as_deref())?;
    let snapshot_source = SnapshotSource {
        name: name.clone(),
        ggsql_uri: redact_uri(&resolved.ggsql_uri),
        catalog: catalog
            .map(str::to_string)
            .or_else(|| resolved.catalog.clone()),
        schema: schema
            .map(str::to_string)
            .or_else(|| resolved.schema.clone()),
    };
    let snapshot = capture_snapshot(&reader, snapshot_source);
    let output_path = match output {
        Some(output) => output.to_path_buf(),
        None => snapshot_path(path, &name),
    };
    save_snapshot(&output_path, &snapshot)?;
    let column_count: usize = snapshot
        .tables
        .iter()
        .map(|table| table.columns.len())
        .sum();
    Ok(json!({
        "ok": true,
        "status": "reachable",
        "path": output_path.display().to_string(),
        "tables": snapshot.tables.len(),
        "columns": column_count,
        "captured_at": snapshot.captured_at,
        "source": snapshot.source,
    }))
}

/// Evaluate a `search_select` parameter's choices query against the live source.
pub fn search_choices(
    path: &Path,
    param: &str,
    query: Option<&str>,
    source: Option<&str>,
    init_sql: Option<&Path>,
) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let (name, resolved) = resolve_source(&parsed.dashboard, source)?;
    let init_sql_text = read_init_sql(init_sql)?;
    let reader = match open_source_reader(&resolved) {
        Ok(reader) => reader,
        Err(error) => {
            return Ok(json!({
                "ok": false,
                "status": "unavailable",
                "param": param,
                "choices": [],
                "message": "live source unreachable; search choices require a database connection",
                "error": error,
                "source": source_summary(&name, &resolved),
            }));
        }
    };
    run_init_sql(&reader, init_sql_text.as_deref())?;
    let runtime = Runtime::new(parsed.dashboard.clone()).with_dialect(dialect_for_reader(&reader));
    let limit = runtime
        .search_choices_limit(param)
        .map_err(|err| format!("parameter {param:?}: {err}"))?;
    let sql = runtime
        .render_search_choices_sql(param, query.unwrap_or(""))
        .map_err(|err| format!("parameter {param:?}: {err}"))?;
    let executor = Executor::from_owned(parsed.dashboard.clone(), reader)
        .map_err(|err| format!("could not build executor: {err}"))?;
    let frame = executor
        .execute_warehouse_sql(&sql)
        .map_err(|err| format!("choices query failed: {err}"))?;
    let mut choices = Vec::new();
    if frame.width() > 0 {
        let column_name = frame.get_column_names()[0].clone();
        let column = frame
            .column(&column_name)
            .map_err(|err| format!("choices query result: {err}"))?;
        for row in 0..frame.height().min(limit) {
            choices.push(value_to_string(column, row));
        }
    }
    Ok(json!({
        "ok": true,
        "status": "reachable",
        "param": param,
        "query": query.unwrap_or(""),
        "limit": limit,
        "choices": choices,
        "count": choices.len(),
        "source": source_summary(&name, &resolved),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_userinfo_and_secret_query_parameters() {
        let uri = "databricks://token:supersecret@host.cloud.databricks.com/sql/1.0/warehouses/abc?catalog=main&schema=retail&token=abc&password=pw";
        let redacted = redact_uri(uri);
        assert!(!redacted.contains("supersecret"), "{redacted}");
        assert!(!redacted.contains("abc&"), "{redacted}");
        assert!(!redacted.contains("password=pw"), "{redacted}");
        assert!(
            redacted.contains("***@host.cloud.databricks.com"),
            "{redacted}"
        );
        assert!(redacted.contains("catalog=main"), "{redacted}");
        assert!(redacted.contains("schema=retail"), "{redacted}");
    }

    #[test]
    fn redacts_placeholders_and_odbc_style_strings() {
        let uri = "postgresql://user:${PGPASSWORD}@db.example.com/retail?sslmode=require";
        let redacted = redact_uri(uri);
        assert!(redacted.contains("***@db.example.com"), "{redacted}");
        assert!(redacted.contains("sslmode=require"), "{redacted}");
        assert_eq!(
            redact_uri("Driver=ODBC;Server=host;PWD=secret;UID=user"),
            "Driver=ODBC;Server=host;PWD=***;UID=user"
        );
        assert_eq!(env_placeholders(uri), vec!["PGPASSWORD".to_string()]);
    }

    #[test]
    fn masks_secret_env_values_in_error_text() {
        // SAFETY: test-only env mutation with a unique variable name.
        unsafe { std::env::set_var("Q2_DASH_TEST_SECRET_TOKEN", "very-secret-value") };
        let uri = "databricks://token:${Q2_DASH_TEST_SECRET_TOKEN}@host/sql";
        let sanitized = sanitize_error(
            "connection failed for databricks://token:very-secret-value@host/sql: unauthorized",
            uri,
        );
        assert!(!sanitized.contains("very-secret-value"), "{sanitized}");
        assert!(sanitized.contains("***@host"), "{sanitized}");
        unsafe { std::env::remove_var("Q2_DASH_TEST_SECRET_TOKEN") };
    }
}
