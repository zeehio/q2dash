//! Document analysis for the LSP server: parse the QMD, validate static
//! semantics + schema (live, or cached schema snapshot) and collect table,
//! column and model-output metadata for completion.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use dash_exec::{UriReader, dialect_for_reader};
use dash_ir::Dashboard;
use dash_mcp::snapshot::{
    SchemaSnapshot, SnapshotSource, build_snapshot_reader, capture_snapshot, load_snapshot,
    snapshot_path,
};
use dash_mcp::tools::{all_sources, redact_uri};
use dash_q2_adapter::{AdapterError, LspDiagnostic, parse_dashboard_with_base, to_lsp_diagnostics};
use dash_runtime::Runtime;
use dash_schema::validate_with_schema;
use dash_semantics::{Diagnostic, ValidationReport};
use ggsql::reader::Reader;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A column in a table or model output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnSchema {
    pub name: String,
    #[serde(default)]
    pub data_type: String,
}

/// A table or view available to the active source.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableSchema {
    pub name: String,
    #[serde(default)]
    pub catalog: String,
    #[serde(default)]
    pub schema: String,
    #[serde(default)]
    pub table_type: String,
    #[serde(default)]
    pub columns: Vec<ColumnSchema>,
}

impl TableSchema {
    /// `schema.name` (or plain `name` when the table has no schema).
    pub fn qualified_name(&self) -> String {
        if self.schema.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }

    /// `catalog.schema.name` when all parts are present.
    pub fn fully_qualified_name(&self) -> String {
        let mut parts = Vec::new();
        if !self.catalog.is_empty() {
            parts.push(self.catalog.as_str());
        }
        if !self.schema.is_empty() {
            parts.push(self.schema.as_str());
        }
        parts.push(self.name.as_str());
        parts.join(".")
    }
}

/// Schema metadata cached for a document, used by completion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchemaInfo {
    /// `reachable`, `cached` or `unavailable`.
    pub status: String,
    #[serde(default)]
    pub tables: Vec<TableSchema>,
    /// Output columns of each model, probed with a zero-row query.
    #[serde(default)]
    pub model_columns: BTreeMap<String, Vec<String>>,
}

impl SchemaInfo {
    fn from_snapshot(
        snapshot: &SchemaSnapshot,
        status: &str,
        model_columns: BTreeMap<String, Vec<String>>,
    ) -> Self {
        let tables = snapshot
            .tables
            .iter()
            .map(|table| TableSchema {
                name: table.name.clone(),
                catalog: table.catalog.clone(),
                schema: table.schema.clone(),
                table_type: table.table_type.clone(),
                columns: table
                    .columns
                    .iter()
                    .map(|column| ColumnSchema {
                        name: column.name.clone(),
                        data_type: column.data_type.clone(),
                    })
                    .collect(),
            })
            .collect();
        Self {
            status: status.to_string(),
            tables,
            model_columns,
        }
    }
}

/// Result of analysing one document version.
pub struct AnalysisResult {
    pub uri: String,
    pub version: i64,
    pub diagnostics: Vec<Value>,
    pub valid: bool,
    pub complete: bool,
    pub status: String,
    pub schema: SchemaInfo,
    pub dashboard: Option<Dashboard>,
}

/// Worker-local cache of schema snapshots keyed by source identity, so typing
/// doesn't relist every table/column on each change.
#[derive(Default)]
pub struct WorkerCache {
    snapshots: HashMap<String, SchemaSnapshot>,
}

impl WorkerCache {
    pub fn new() -> Self {
        Self::default()
    }
}

fn lsp_diagnostic_to_json(diagnostic: &LspDiagnostic) -> Value {
    let mut value = json!({
        "range": {
            "start": {
                "line": diagnostic.range.start.line,
                "character": diagnostic.range.start.character,
            },
            "end": {
                "line": diagnostic.range.end.line,
                "character": diagnostic.range.end.character,
            },
        },
        "severity": diagnostic.severity,
        "code": diagnostic.code,
        "source": diagnostic.source,
        "message": diagnostic.message,
    });
    if let Some(description) = &diagnostic.code_description {
        value["codeDescription"] = json!({ "href": description.href });
    }
    value
}

fn diagnostics_to_json(diagnostics: &[LspDiagnostic]) -> Vec<Value> {
    diagnostics.iter().map(lsp_diagnostic_to_json).collect()
}

fn parse_error_result(uri: &str, version: i64, error: &AdapterError) -> AnalysisResult {
    let (code, message) = match error {
        AdapterError::QmdParse(messages) => ("qmd_parse_error", messages.join("\n")),
        AdapterError::Frontmatter(err) => (
            "frontmatter_error",
            format!("invalid dashboard frontmatter: {err}"),
        ),
        AdapterError::Io { path, source } => (
            "io_error",
            format!("could not read {}: {source}", path.display()),
        ),
        AdapterError::Yaml { path, message } => (
            "yaml_error",
            format!("invalid YAML in {}: {message}", path.display()),
        ),
        AdapterError::InvalidDeclaration {
            field,
            path,
            message,
        } => (
            "declaration_error",
            format!(
                "invalid declaration {field:?} in {}: {message}",
                path.display()
            ),
        ),
        AdapterError::InvalidComponent { path, message } => (
            "component_error",
            format!("invalid component at {path}: {message}"),
        ),
    };
    let diagnostic = json!({
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": 1 },
        },
        "severity": 1,
        "code": code,
        "source": "q2dash",
        "message": message,
    });
    AnalysisResult {
        uri: uri.to_string(),
        version,
        diagnostics: vec![diagnostic],
        valid: false,
        complete: false,
        status: "unavailable".to_string(),
        schema: SchemaInfo::default(),
        dashboard: None,
    }
}

fn run_init_sql(reader: &dyn Reader, init_sql: Option<&str>) -> Result<(), String> {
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

fn snapshot_error_is_trustworthy(diagnostic: &Diagnostic) -> bool {
    let message = diagnostic.message.to_ascii_lowercase();
    message.contains("no such table") || message.contains("no such column")
}

fn probe_model_columns<R: Reader>(
    dashboard: &Dashboard,
    reader: &R,
) -> BTreeMap<String, Vec<String>> {
    let runtime = Runtime::new(dashboard.clone()).with_dialect(dialect_for_reader(reader));
    let alias = reader.dialect().quote_ident("q2dash_lsp_probe");
    let mut columns = BTreeMap::new();
    for name in dashboard.frontmatter.models.keys() {
        let Ok(sql) = runtime.render_model_base_sql(name) else {
            continue;
        };
        let base = sql.trim().trim_end_matches(';').trim();
        if base.is_empty() {
            continue;
        }
        let wrapped = format!("SELECT * FROM ({base}) {alias} WHERE 1 = 0");
        let Ok(frame) = reader.execute_sql(&wrapped) else {
            continue;
        };
        let names = frame.get_column_names();
        if !names.is_empty() {
            columns.insert(name.clone(), names);
        }
    }
    columns
}

fn report_and_diagnostics(report: &ValidationReport, dashboard: &Dashboard) -> (Vec<Value>, bool) {
    let lsp = to_lsp_diagnostics(report, dashboard);
    (diagnostics_to_json(&lsp), report.is_valid())
}

/// Analyse a document version. `refresh_schema` forces re-listing tables and
/// columns from the live source (or snapshot) instead of using the worker
/// cache (set on open/save).
pub fn analyze(
    uri: &str,
    path: &Path,
    version: i64,
    source_text: &str,
    init_sql: Option<&str>,
    refresh_schema: bool,
    cache: &mut WorkerCache,
) -> AnalysisResult {
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let dashboard = match parse_dashboard_with_base(source_text, base_dir) {
        Ok(dashboard) => dashboard,
        Err(error) => return parse_error_result(uri, version, &error),
    };
    let (source_name, source) = all_sources(&dashboard)
        .into_iter()
        .next()
        .unwrap_or_else(|| {
            (
                "local".to_string(),
                dash_ir::Source {
                    ggsql_uri: "sqlite://:memory:".to_string(),
                    catalog: None,
                    schema: None,
                },
            )
        });
    let cache_key = format!(
        "{}|{}|{}|{}",
        redact_uri(&source.ggsql_uri),
        source.catalog.as_deref().unwrap_or(""),
        source.schema.as_deref().unwrap_or(""),
        init_sql.unwrap_or(""),
    );
    let mut static_report = dash_semantics::validate(&dashboard);
    dash_semantics::extend_image_file_checks(&mut static_report, &dashboard, base_dir);

    let live = UriReader::open_with_env(&source.ggsql_uri, &BTreeMap::new()).and_then(|reader| {
        run_init_sql(&reader, init_sql).map_err(dash_exec::ExecError::Reader)?;
        Ok(reader)
    });
    match live {
        Ok(reader) => {
            let cached_snapshot = if refresh_schema {
                None
            } else {
                cache.snapshots.get(&cache_key).cloned()
            };
            let snapshot = match cached_snapshot {
                Some(snapshot) => snapshot,
                None => {
                    let snapshot_source = SnapshotSource {
                        name: source_name.clone(),
                        ggsql_uri: redact_uri(&source.ggsql_uri),
                        catalog: source.catalog.clone(),
                        schema: source.schema.clone(),
                    };
                    let snapshot = capture_snapshot(&reader, snapshot_source);
                    cache.snapshots.insert(cache_key, snapshot.clone());
                    snapshot
                }
            };
            let schema_report = validate_with_schema(&dashboard, &reader);
            let mut diagnostics = static_report.diagnostics;
            diagnostics.extend(schema_report.diagnostics);
            let report = ValidationReport { diagnostics };
            let (lsp, valid) = report_and_diagnostics(&report, &dashboard);
            let model_columns = probe_model_columns(&dashboard, &reader);
            AnalysisResult {
                uri: uri.to_string(),
                version,
                diagnostics: lsp,
                valid,
                complete: true,
                status: "reachable".to_string(),
                schema: SchemaInfo::from_snapshot(&snapshot, "reachable", model_columns),
                dashboard: Some(dashboard),
            }
        }
        Err(_live_error) => {
            let snap_path = snapshot_path(path, &source_name);
            if snap_path.is_file()
                && let Ok(snapshot) = load_snapshot(&snap_path)
                && let Ok(built) = build_snapshot_reader(&snapshot)
            {
                let schema_report = validate_with_schema(&dashboard, &built.reader);
                let mut diagnostics = static_report.diagnostics;
                for diagnostic in schema_report.diagnostics {
                    if snapshot_error_is_trustworthy(&diagnostic) {
                        diagnostics.push(diagnostic);
                    }
                }
                let report = ValidationReport { diagnostics };
                let (lsp, valid) = report_and_diagnostics(&report, &dashboard);
                let model_columns = probe_model_columns(&dashboard, &built.reader);
                return AnalysisResult {
                    uri: uri.to_string(),
                    version,
                    diagnostics: lsp,
                    valid,
                    complete: false,
                    status: "cached".to_string(),
                    schema: SchemaInfo::from_snapshot(&snapshot, "cached", model_columns),
                    dashboard: Some(dashboard),
                };
            }
            let report = ValidationReport {
                diagnostics: static_report.diagnostics,
            };
            let (lsp, valid) = report_and_diagnostics(&report, &dashboard);
            AnalysisResult {
                uri: uri.to_string(),
                version,
                diagnostics: lsp,
                valid,
                complete: false,
                status: "unavailable".to_string(),
                schema: SchemaInfo {
                    status: "unavailable".to_string(),
                    ..SchemaInfo::default()
                },
                dashboard: Some(dashboard),
            }
        }
    }
}

/// Resolve the filesystem path for a `file://` URI (percent-decoded).
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                decoded.push(value);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    let text = String::from_utf8(decoded).ok()?;
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_file_uris() {
        assert_eq!(
            uri_to_path("file:///tmp/my%20dash/dashboard.qmd"),
            Some(PathBuf::from("/tmp/my dash/dashboard.qmd"))
        );
        assert_eq!(uri_to_path("untitled:Untitled-1"), None);
    }
}
