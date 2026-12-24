//! JSON view of a draft dashboard for the studio SPA: declarations, tabs and
//! grid items with source paths, plus diagnostics helpers.

use std::collections::BTreeSet;

use dash_ir::grid::{GridLayoutRef, grid_item_kind, grid_layout, node_placement};
use dash_ir::{CardNode, Component, Dashboard, LayoutNode};
use dash_q2_adapter::{LspDiagnostic, to_lsp_diagnostics};
use dash_semantics::{Severity, ValidationReport};
use serde_json::{Value, json};

use crate::sources::{active_source, env_placeholders, safe_reader_display};

fn markdown_text(card: &CardNode) -> String {
    let mut parts = Vec::new();
    fn walk(nodes: &[LayoutNode], parts: &mut Vec<String>) {
        for node in nodes {
            match node {
                LayoutNode::Component(Component::Text(text)) => {
                    if !text.text.trim().is_empty() {
                        parts.push(text.text.trim().to_string());
                    }
                }
                LayoutNode::Section(section) => walk(&section.children, parts),
                LayoutNode::Card(card) => walk(&card.children, parts),
                LayoutNode::Group(group) => walk(&group.children, parts),
                LayoutNode::Component(_) => {}
            }
        }
    }
    walk(&card.children, &mut parts);
    parts.join("\n\n")
}

fn item_view(dashboard: &Dashboard, path: &str, node: &LayoutNode) -> Value {
    let kind = grid_item_kind(node);
    let kind_name = kind.css_name();
    let placement = node_placement(node).ok().flatten();
    let (min_w, min_h) = kind.min_size();
    let (default_w, default_h) = kind.default_size();
    let below_min = placement.is_some_and(|placement| placement.w < min_w || placement.h < min_h);
    let (id, title, metric, query, markdown, format) = match node {
        LayoutNode::Component(Component::Metric(card)) => (
            card.id.clone(),
            card.title.clone().or_else(|| {
                dashboard
                    .frontmatter
                    .metrics
                    .get(&card.metric)
                    .and_then(|metric| metric.label.clone())
            }),
            Some(card.metric.clone()),
            None,
            None,
            dashboard
                .frontmatter
                .metrics
                .get(&card.metric)
                .and_then(|metric| metric.format.clone()),
        ),
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => (
            block.id.clone(),
            block.title.clone(),
            None,
            Some(block.query.clone()),
            None,
            None,
        ),
        LayoutNode::Card(card) => (
            None,
            card.title.clone(),
            None,
            None,
            Some(markdown_text(card)),
            None,
        ),
        LayoutNode::Component(Component::Code(block)) => {
            (None, None, None, Some(block.code.clone()), None, None)
        }
        _ => (None, None, None, None, None, None),
    };
    json!({
        "path": path,
        "kind": kind_name,
        "id": id,
        "title": title,
        "metric": metric,
        "query": query,
        "markdown": markdown,
        "format": format,
        "placement": placement.map(|p| json!({
            "col": p.col,
            "row": p.row,
            "w": p.w,
            "h": p.h,
        })),
        "below_min": below_min,
        "min": { "w": min_w, "h": min_h },
        "default_size": { "w": default_w, "h": default_h },
    })
}

fn tabs_view(dashboard: &Dashboard, layout: &GridLayoutRef<'_>) -> Vec<Value> {
    layout
        .tabs
        .iter()
        .map(|tab| {
            let items: Vec<Value> = tab
                .items
                .iter()
                .map(|item| item_view(dashboard, &item.path, item.node))
                .collect();
            if layout.explicit_tabs {
                json!({
                    "id": tab.id,
                    "title": tab.title,
                    "implicit": false,
                    "items": items,
                })
            } else {
                json!({
                    "id": tab.id,
                    "title": "Page",
                    "implicit": true,
                    "items": items,
                })
            }
        })
        .collect()
}

fn sidebar_input_order(dashboard: &Dashboard) -> Vec<String> {
    fn collect(nodes: &[LayoutNode], out: &mut Vec<String>) {
        for node in nodes {
            match node {
                LayoutNode::Component(Component::Input(input)) => {
                    if !input.param.trim().is_empty() && !out.contains(&input.param) {
                        out.push(input.param.clone());
                    }
                }
                LayoutNode::Section(section) => collect(&section.children, out),
                LayoutNode::Group(group) => collect(&group.children, out),
                LayoutNode::Card(card) => collect(&card.children, out),
                LayoutNode::Component(_) => {}
            }
        }
    }
    let mut out = Vec::new();
    for node in &dashboard.layout {
        let is_sidebar = match node {
            LayoutNode::Section(section) => section.classes.iter().any(|class| class == "sidebar"),
            LayoutNode::Group(group) => group.classes.iter().any(|class| class == "sidebar"),
            _ => false,
        };
        if is_sidebar {
            collect(std::slice::from_ref(node), &mut out);
        }
    }
    for name in dashboard.frontmatter.params.keys() {
        if !out.contains(name) {
            out.push(name.clone());
        }
    }
    out
}

/// Build the dashboard's JSON view (no secrets: ggsql URIs are passed
/// through `safe_reader_display`).
pub fn dashboard_view(dashboard: &Dashboard) -> Value {
    let layout = grid_layout(dashboard);
    let tabs = tabs_view(dashboard, &layout);
    let items: Vec<Value> = layout
        .tabs
        .iter()
        .flat_map(|tab| {
            tab.items
                .iter()
                .map(|item| item_view(dashboard, &item.path, item.node))
        })
        .collect();
    let source = active_source(dashboard).map(|(name, source)| {
        json!({
            "name": name,
            "ggsql_uri": safe_reader_display(&source.ggsql_uri),
            "ggsql_uri_template": redact_source_for_form(&source.ggsql_uri),
            "catalog": source.catalog,
            "schema": source.schema,
            "placeholders": env_placeholders(&source.ggsql_uri),
        })
    });
    let inputs: Vec<Value> = sidebar_input_order(dashboard)
        .into_iter()
        .filter_map(|name| {
            let param = dashboard.frontmatter.params.get(&name)?;
            Some(json!({
                "name": name,
                "param": param,
            }))
        })
        .collect();
    let mut component_ids = BTreeSet::new();
    for tab in &layout.tabs {
        for item in &tab.items {
            if let Some(id) = item_view(dashboard, &item.path, item.node)
                .get("id")
                .and_then(Value::as_str)
            {
                component_ids.insert(id.to_string());
            }
        }
    }
    let dimensions: Value =
        serde_json::to_value(&dashboard.frontmatter.dimensions).unwrap_or(Value::Null);
    let metrics: Value =
        serde_json::to_value(&dashboard.frontmatter.metrics).unwrap_or(Value::Null);
    let models: Value = serde_json::to_value(&dashboard.frontmatter.models).unwrap_or(Value::Null);
    let params: Value = serde_json::to_value(&dashboard.frontmatter.params).unwrap_or(Value::Null);
    let selections: Value =
        serde_json::to_value(&dashboard.frontmatter.selections).unwrap_or(Value::Null);
    json!({
        "title": dashboard.frontmatter.title,
        "subtitle": dashboard.frontmatter.subtitle,
        "grid_mode": dash_ir::grid::dashboard_uses_grid(dashboard),
        "explicit_tabs": layout.explicit_tabs,
        "tabs": tabs,
        "items": items,
        "component_ids": component_ids,
        "dimensions": dimensions,
        "params": params,
        "inputs": inputs,
        "models": models,
        "metrics": metrics,
        "selections": selections,
        "source": source,
    })
}

/// Reader template for the source form: placeholders stay intact, literal
/// credentials are masked.
fn redact_source_for_form(reader: &str) -> String {
    safe_reader_display(reader)
}

fn diagnostic_json(diagnostic: &dash_semantics::Diagnostic) -> Value {
    let severity = match diagnostic.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    let (line, character) = diagnostic
        .span
        .map(|span| (span.start_line, span.start_column))
        .unwrap_or((0, 0));
    json!({
        "code": diagnostic.code,
        "severity": severity,
        "message": diagnostic.message,
        "path": diagnostic.path,
        "line": line,
        "character": character,
    })
}

/// Diagnostics payload for API responses: custom list + LSP-compatible list.
pub fn diagnostics_json(
    report: &ValidationReport,
    dashboard: &Dashboard,
) -> (Vec<Value>, Vec<LspDiagnostic>) {
    (
        report.diagnostics.iter().map(diagnostic_json).collect(),
        to_lsp_diagnostics(report, dashboard),
    )
}

pub fn parse_error_diagnostics(message: &str) -> Vec<Value> {
    vec![json!({
        "code": "qmd_parse_error",
        "severity": "error",
        "message": message,
        "path": "",
        "line": 0,
        "character": 0,
    })]
}

/// Count errors and warnings for the SPA badge.
pub fn diagnostic_counts(diagnostics: &[Value]) -> (usize, usize) {
    let errors = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.get("severity").and_then(Value::as_str) == Some("error"))
        .count();
    let warnings = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.get("severity").and_then(Value::as_str) == Some("warning"))
        .count();
    (errors, warnings)
}

/// Grid item kind helper for tests.
pub fn kind_label(node: &LayoutNode) -> &'static str {
    grid_item_kind(node).css_name()
}
