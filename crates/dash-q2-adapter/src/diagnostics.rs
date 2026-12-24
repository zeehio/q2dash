//! q2 diagnostic integration: convert `dash-semantics` diagnostics into
//! `quarto-error-reporting` messages with source spans and a catalog (our own
//! codes plus Quarto's `Q-*` catalog), and into LSP-compatible diagnostics.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use dash_ir::{Dashboard, SourceSpan};
use dash_semantics::{Diagnostic, Severity, ValidationReport};
use quarto_error_reporting::{
    CatalogProvider, DiagnosticMessage, ErrorCodeInfo, MessageContent, install_catalog,
};
use quarto_source_map::{FileId, SourceContext, SourceInfo};
use serde::{Deserialize, Serialize};

/// q2dash diagnostic codes and their catalog titles. Entries point at
/// `docs/errors.md` anchors; Quarto `Q-*` codes fall through to q2's catalog.
const DASH_CODES: &[(&str, &str)] = &[
    ("component_empty_query", "Component query is empty"),
    ("component_ggsql_error", "Component ggsql query is invalid"),
    ("component_ggsql_warning", "Component ggsql query warning"),
    ("component_id_duplicate", "Component id is duplicated"),
    (
        "component_sql_schema_error",
        "Component SQL does not match the database schema",
    ),
    ("dimension_empty_from", "Dimension expression is empty"),
    ("hover_cannot_filter", "Hover selection cannot filter"),
    ("metric_card_missing_metric", "Metric card names no metric"),
    ("metric_empty_expr", "Metric expression is empty"),
    ("metric_missing_model", "Metric has no model"),
    (
        "metric_schema_error",
        "Metric SQL does not match the database schema",
    ),
    ("model_cycle", "Cyclic model dependency"),
    ("model_empty_sql", "Model SQL is empty"),
    (
        "model_schema_error",
        "Model SQL does not match the database schema",
    ),
    (
        "param_choices_schema_error",
        "Parameter choice query is invalid",
    ),
    ("param_missing_choices", "Parameter has no choices"),
    (
        "param_search_missing_query",
        "search_select query lacks {{search.q}}",
    ),
    ("param_slider_range", "Slider min is greater than max"),
    ("plot_missing_visualise", "Plot query lacks VISUALISE"),
    (
        "search_ref_outside_search_select",
        "Search placeholder used outside search_select",
    ),
    (
        "selection_dimension_schema_error",
        "Selection dimension does not match the schema",
    ),
    (
        "selection_empty_dimensions",
        "Selection declares no dimensions",
    ),
    (
        "selection_in_template",
        "Selection referenced directly in a SQL template",
    ),
    (
        "selection_missing_source",
        "Selection names no source component",
    ),
    (
        "selection_unknown_source",
        "Selection source component does not exist",
    ),
    ("selection_unused", "Selection is not consumed by any model"),
    ("source_empty_ggsql_uri", "Source ggsql URI is empty"),
    ("table_missing_tabulate", "Table query lacks TABULATE"),
    (
        "grid_placement_missing",
        "Grid item is missing placement attributes",
    ),
    ("grid_placement_invalid", "Grid placement is invalid"),
    ("grid_overlap", "Grid items overlap"),
    (
        "grid_unsupported_node",
        "Node is not supported inside a grid",
    ),
    ("tab_invalid", "Tab layout is invalid"),
    ("template_error", "Template expression is malformed"),
    ("unknown_dimension", "Unknown semantic dimension"),
    ("unknown_metric", "Unknown metric"),
    ("unknown_model", "Unknown model"),
    ("unknown_param", "Unknown parameter"),
    ("unknown_search_placeholder", "Unknown search placeholder"),
    ("unknown_selection", "Unknown selection"),
];

fn catalog_entries() -> &'static BTreeMap<String, ErrorCodeInfo> {
    static ENTRIES: OnceLock<BTreeMap<String, ErrorCodeInfo>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        DASH_CODES
            .iter()
            .map(|(code, title)| {
                (
                    (*code).to_string(),
                    ErrorCodeInfo {
                        subsystem: "q2dash".to_string(),
                        title: (*title).to_string(),
                        message_template: String::new(),
                        docs_url: Some(format!(
                            "https://github.com/zeehio/q2dash/blob/main/docs/errors.md#{code}"
                        )),
                        since_version: "0.1.0".to_string(),
                    },
                )
            })
            .collect()
    })
}

/// Catalog provider for q2dash codes; Quarto's `Q-*` codes resolve through
/// q2's embedded `quarto-error-catalog`.
pub struct DashCatalog;

impl CatalogProvider for DashCatalog {
    fn lookup(&self, code: &str) -> Option<&ErrorCodeInfo> {
        if let Some(info) = catalog_entries().get(code) {
            return Some(info);
        }
        quarto_error_catalog::ERROR_CATALOG.get(code)
    }
}

/// Install the q2dash + Quarto `Q-*` catalog (first install wins, as in q2).
pub fn install_error_catalog() {
    install_catalog(Box::new(DashCatalog));
}

/// Convert a source span into a q2 `SourceInfo` for `DiagnosticMessage`.
pub fn source_info_for_span(span: &SourceSpan) -> SourceInfo {
    SourceInfo::original(FileId(span.file_id), span.start_offset, span.end_offset)
}

fn message_for(diagnostic: &Diagnostic, dashboard: &Dashboard) -> DiagnosticMessage {
    let title = catalog_entries()
        .get(&diagnostic.code)
        .map(|info| info.title.clone())
        .unwrap_or_else(|| diagnostic.code.clone());
    let mut message = match diagnostic.severity {
        Severity::Error => DiagnosticMessage::error(title),
        Severity::Warning => DiagnosticMessage::warning(title),
    };
    message.code = Some(diagnostic.code.clone());
    message.problem = Some(MessageContent::Plain(diagnostic.message.clone()));
    message
        .hints
        .push(MessageContent::Plain(format!("at {}", diagnostic.path)));
    if let Some(span) = diagnostic
        .span
        .or_else(|| dash_semantics::span_for_path(dashboard, &diagnostic.path))
    {
        message.location = Some(source_info_for_span(&span));
    }
    message
}

/// Convert validation diagnostics into q2 `DiagnosticMessage`s with source
/// locations and catalog codes.
pub fn to_quarto_messages(
    report: &ValidationReport,
    dashboard: &Dashboard,
) -> Vec<DiagnosticMessage> {
    report
        .diagnostics
        .iter()
        .map(|diagnostic| message_for(diagnostic, dashboard))
        .collect()
}

/// Render diagnostics as q2-style text with source snippets.
pub fn format_diagnostics(
    report: &ValidationReport,
    dashboard: &Dashboard,
    file_name: &str,
    source_text: &str,
) -> String {
    install_error_catalog();
    let mut context = SourceContext::default();
    context.add_file(file_name.to_string(), Some(source_text.to_string()));
    let mut out = String::new();
    for diagnostic in &report.diagnostics {
        let mut message = message_for(diagnostic, dashboard);
        if let Some(location) = message.location.clone() {
            // Re-root generated/foreign file ids onto this single-file context.
            if location.resolve_byte_range().is_some() {
                message.location = Some(location);
            }
        }
        out.push_str(&message.to_text(Some(&context)));
        out.push('\n');
    }
    out
}

/// LSP-compatible position (0-based line and UTF-16/character offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspCodeDescription {
    pub href: String,
}

/// Subset of the LSP `Diagnostic` shape accepted by editors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspDiagnostic {
    pub range: LspRange,
    /// LSP DiagnosticSeverity: 1 = Error, 2 = Warning.
    pub severity: u32,
    pub code: String,
    pub source: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_description: Option<LspCodeDescription>,
}

/// Convert diagnostics into LSP-compatible records with source ranges.
pub fn to_lsp_diagnostics(report: &ValidationReport, dashboard: &Dashboard) -> Vec<LspDiagnostic> {
    install_error_catalog();
    report
        .diagnostics
        .iter()
        .map(|diagnostic| {
            let span = diagnostic
                .span
                .or_else(|| dash_semantics::span_for_path(dashboard, &diagnostic.path));
            let range = match span {
                Some(span) => LspRange {
                    start: LspPosition {
                        line: span.start_line,
                        character: span.start_column,
                    },
                    end: LspPosition {
                        line: span.end_line,
                        character: span.end_column,
                    },
                },
                None => LspRange {
                    start: LspPosition {
                        line: 0,
                        character: 0,
                    },
                    end: LspPosition {
                        line: 0,
                        character: 0,
                    },
                },
            };
            let code_description = catalog_entries()
                .get(&diagnostic.code)
                .and_then(|info| info.docs_url.clone())
                .map(|href| LspCodeDescription { href });
            LspDiagnostic {
                range,
                severity: match diagnostic.severity {
                    Severity::Error => 1,
                    Severity::Warning => 2,
                },
                code: diagnostic.code.clone(),
                source: "q2dash".to_string(),
                message: format!("{}: {}", diagnostic.path, diagnostic.message),
                code_description,
            }
        })
        .collect()
}
