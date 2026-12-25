//! Context-aware completion for q2dash QMD documents:
//! - frontmatter keys and reference/enum values;
//! - `{{models.x}}`/`{{params.x}}`/`{{dimensions.x}}`/`{{metrics.x}}`/`{{search.x}}`
//!   template expressions;
//! - SQL/ggsql inside `{ggsql}` blocks and SQL frontmatter fields: tables
//!   after `FROM`/`JOIN`, columns (including `alias.` and model outputs), ggsql
//!   clauses, aesthetics and marks.

use std::collections::BTreeSet;

use dash_ir::{Component, Dashboard, LayoutNode};
use serde_json::{Value, json};

use crate::analysis::SchemaInfo;

const KIND_FUNCTION: u32 = 3;
const KIND_FIELD: u32 = 5;
const KIND_MODULE: u32 = 9;
const KIND_PROPERTY: u32 = 10;
const KIND_KEYWORD: u32 = 14;
const KIND_REFERENCE: u32 = 18;
const KIND_ENUM_MEMBER: u32 = 20;
const KIND_STRUCT: u32 = 22;

const PARAM_TYPES: &[&str] = &[
    "select",
    "search_select",
    "multi_select",
    "date_range",
    "slider",
    "search",
    "toggle",
    "text",
];
const FORMATS: &[&str] = &["usd", "int", "percent", "currency"];
const SELECTION_GESTURES: &[&str] = &["click", "brush", "row_click", "column_click", "hover"];
const SELECTION_MODES: &[&str] = &["replace", "toggle", "multi"];
const SELF_MODES: &[&str] = &["keep", "highlight", "filter"];
const EXECUTION_ENGINES: &[&str] = &["warehouse", "cache", "browser"];
const TOP_LEVEL_KEYS: &[&str] = &[
    "title",
    "subtitle",
    "author",
    "sources",
    "dimensions",
    "params",
    "selections",
    "models",
    "metrics",
    "semantic",
];
const SOURCE_FIELDS: &[&str] = &["ggsql_uri", "catalog", "schema"];
const DIMENSION_FIELDS: &[&str] = &["from"];
const PARAM_FIELDS: &[&str] = &[
    "label",
    "type",
    "default",
    "from",
    "choices",
    "min",
    "max",
    "step",
    "min_chars",
    "limit",
];
const SELECTION_FIELDS: &[&str] = &["from", "on", "dimensions", "mode", "self", "reset_on"];
const MODEL_FIELDS: &[&str] = &["sql", "filter_by", "execution"];
const EXECUTION_FIELDS: &[&str] = &["initial", "interactions", "materialize", "ttl", "extract"];
const METRIC_FIELDS: &[&str] = &["model", "expr", "format", "label"];

const SQL_KEYWORDS: &[&str] = &[
    "SELECT",
    "DISTINCT",
    "FROM",
    "WHERE",
    "GROUP BY",
    "ORDER BY",
    "LIMIT",
    "AS",
    "JOIN",
    "LEFT JOIN",
    "INNER JOIN",
    "ON",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "LIKE",
    "BETWEEN",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "HAVING",
    "UNION ALL",
    "ASC",
    "DESC",
    "TRUE",
    "FALSE",
    "VISUALISE",
    "DRAW",
    "TABULATE",
    "FORMAT",
    "LABEL",
    "PROJECT",
    "FACET",
];
const SQL_FUNCTIONS: &[&str] = &[
    "COUNT", "SUM", "AVG", "MIN", "MAX", "ROUND", "COALESCE", "CAST", "LOWER", "UPPER", "LENGTH",
    "SUBSTR", "ABS",
];
const AESTHETICS: &[&str] = &[
    "x",
    "y",
    "fill",
    "color",
    "colour",
    "size",
    "shape",
    "opacity",
    "stroke",
    "linewidth",
    "linetype",
    "panel",
    "row",
    "column",
    "width",
    "height",
    "label",
];
const MARKS: &[&str] = &[
    "bar",
    "line",
    "point",
    "area",
    "path",
    "histogram",
    "density",
    "smooth",
    "boxplot",
    "violin",
    "text",
    "tile",
    "polygon",
    "ribbon",
    "segment",
    "arrow",
    "rule",
    "range",
    "spatial",
];

#[derive(Debug, Clone)]
struct RawItem {
    label: String,
    kind: u32,
    detail: Option<String>,
    new_text: Option<String>,
    filter_text: Option<String>,
    sort_text: Option<String>,
}

fn raw(label: impl Into<String>, kind: u32, detail: impl Into<Option<String>>) -> RawItem {
    RawItem {
        label: label.into(),
        kind,
        detail: detail.into(),
        new_text: None,
        filter_text: None,
        sort_text: None,
    }
}

impl RawItem {
    fn new_text(mut self, text: impl Into<String>) -> Self {
        self.new_text = Some(text.into());
        self
    }

    fn filter_text(mut self, text: impl Into<String>) -> Self {
        self.filter_text = Some(text.into());
        self
    }

    fn sort(mut self, sort: &str) -> Self {
        self.sort_text = Some(sort.to_string());
        self
    }
}

fn position_json(line: u32, character: u32) -> Value {
    json!({ "line": line, "character": character })
}

/// Convert an LSP position (0-based line + UTF-16 character offset) to a byte
/// offset in `text`.
pub fn position_to_offset(text: &str, line: u32, character: u32) -> usize {
    let mut line_start = 0usize;
    for _ in 0..line {
        match text[line_start..].find('\n') {
            Some(offset) => line_start += offset + 1,
            None => return text.len(),
        }
    }
    let line_end = text[line_start..]
        .find('\n')
        .map(|offset| line_start + offset)
        .unwrap_or(text.len());
    let line_text = text[line_start..line_end]
        .strip_suffix('\r')
        .unwrap_or(&text[line_start..line_end]);
    let mut utf16 = 0u32;
    for (byte_index, ch) in line_text.char_indices() {
        if utf16 >= character {
            return line_start + byte_index;
        }
        utf16 += ch.len_utf16() as u32;
        if utf16 > character {
            return line_start + byte_index;
        }
    }
    line_start + line_text.len()
}

/// Convert a byte offset to an LSP position (UTF-16 columns).
pub fn offset_to_position(text: &str, offset: usize) -> (u32, u32) {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() as u32;
    let line_start = before.rfind('\n').map(|index| index + 1).unwrap_or(0);
    let character: u32 = text[line_start..offset]
        .chars()
        .map(|ch| ch.len_utf16() as u32)
        .sum();
    (line, character)
}

fn items_to_lsp(text: &str, start: usize, end: usize, items: Vec<RawItem>) -> Vec<Value> {
    if items.is_empty() {
        return Vec::new();
    }
    let (start_line, start_character) = offset_to_position(text, start);
    let (end_line, end_character) = offset_to_position(text, end);
    let range = json!({
        "start": position_json(start_line, start_character),
        "end": position_json(end_line, end_character),
    });
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        if !seen.insert((item.label.clone(), item.new_text.clone())) {
            continue;
        }
        let new_text = item.new_text.unwrap_or_else(|| item.label.clone());
        let mut value = json!({
            "label": item.label,
            "kind": item.kind,
            "textEdit": { "range": range, "newText": new_text },
        });
        if let Some(detail) = item.detail {
            value["detail"] = Value::String(detail);
        }
        if let Some(filter_text) = item.filter_text {
            value["filterText"] = Value::String(filter_text);
        }
        if let Some(sort_text) = item.sort_text {
            value["sortText"] = Value::String(sort_text);
        }
        out.push(value);
    }
    out
}

fn trailing_prefix<F: Fn(char) -> bool>(text: &str, offset: usize, predicate: F) -> (usize, &str) {
    let mut start = offset;
    for (index, ch) in text[..offset].char_indices().rev() {
        if predicate(ch) {
            start = index;
        } else {
            break;
        }
    }
    (start, &text[start..offset])
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_yaml_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// Compute frontmatter content range `(start, start_of_closing_delimiter)`.
fn frontmatter_bounds(text: &str) -> Option<(usize, usize)> {
    let bom = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let rest = &text[bom..];
    if !rest.starts_with("---") {
        return None;
    }
    let after = &rest[3..];
    let content_start = if after.starts_with("\r\n") {
        bom + 5
    } else if after.starts_with('\n') {
        bom + 4
    } else {
        return None;
    };
    let mut cursor = content_start;
    while cursor <= text.len() {
        let line_end = text[cursor..]
            .find('\n')
            .map(|offset| cursor + offset)
            .unwrap_or(text.len());
        let line = &text[cursor..line_end];
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim_end() == "---" {
            return Some((content_start, cursor));
        }
        if line_end >= text.len() {
            break;
        }
        cursor = line_end + 1;
    }
    None
}

/// Byte offset right after the closing frontmatter delimiter line (or 0).
fn body_start(text: &str) -> usize {
    let Some((_, closing_start)) = frontmatter_bounds(text) else {
        return 0;
    };
    match text[closing_start..].find('\n') {
        Some(offset) => closing_start + offset + 1,
        None => text.len(),
    }
}

// ---------------------------------------------------------------------------
// Template `{{ ... }}` completion
// ---------------------------------------------------------------------------

fn template_completions(
    text: &str,
    offset: usize,
    dashboard: Option<&Dashboard>,
) -> Option<Vec<Value>> {
    let before = &text[..offset];
    let open = before.rfind("{{")?;
    let inside = &before[open + 2..];
    if inside.contains("}}") || inside.contains("{{") {
        return None;
    }
    if !inside
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '.')
    {
        return None;
    }
    let has_dot = inside.contains('.');
    let range_start = if let Some(dot) = inside.rfind('.') {
        open + 2 + dot + 1
    } else {
        open + 2
    };
    let mut items = Vec::new();
    if !has_dot {
        for (namespace, detail) in [
            ("models", "model reference"),
            ("params", "parameter reference"),
            ("dimensions", "dimension reference"),
            ("metrics", "metric reference"),
            ("search", "search_select placeholder"),
        ] {
            items.push(
                raw(namespace, KIND_MODULE, Some(detail.to_string()))
                    .new_text(format!("{namespace}."))
                    .filter_text(namespace)
                    .sort("0"),
            );
        }
        return Some(items_to_lsp(text, range_start, offset, items));
    }
    let dot = inside.rfind('.')?;
    let namespace = &inside[..dot];
    if namespace.contains('.') {
        return Some(Vec::new());
    }
    let values: Vec<(&str, &str)> = match namespace {
        "models" => dashboard
            .map(|dashboard| {
                dashboard
                    .frontmatter
                    .models
                    .keys()
                    .map(|name| (name.as_str(), "model"))
                    .collect()
            })
            .unwrap_or_default(),
        "params" => dashboard
            .map(|dashboard| {
                dashboard
                    .frontmatter
                    .params
                    .keys()
                    .map(|name| (name.as_str(), "param"))
                    .collect()
            })
            .unwrap_or_default(),
        "dimensions" => dashboard
            .map(|dashboard| {
                dashboard
                    .frontmatter
                    .dimensions
                    .keys()
                    .map(|name| (name.as_str(), "dimension"))
                    .collect()
            })
            .unwrap_or_default(),
        "metrics" => dashboard
            .map(|dashboard| {
                dashboard
                    .frontmatter
                    .metrics
                    .keys()
                    .map(|name| (name.as_str(), "metric"))
                    .collect()
            })
            .unwrap_or_default(),
        "search" => vec![("q", "search text"), ("limit", "result limit")],
        _ => return Some(Vec::new()),
    };
    for (value, detail) in values {
        items.push(raw(value, KIND_REFERENCE, Some(detail.to_string())).sort("0"));
    }
    Some(items_to_lsp(text, range_start, offset, items))
}

// ---------------------------------------------------------------------------
// Frontmatter YAML completion
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct YamlLine {
    start: usize,
    end: usize,
    indent: usize,
    key: Option<String>,
    after_colon: String,
    blank: bool,
}

fn parse_yaml_line(text: &str, start: usize, end: usize) -> YamlLine {
    let line = &text[start..end];
    let line = line.strip_suffix('\r').unwrap_or(line);
    let indent = line.chars().take_while(|ch| *ch == ' ').count();
    let trimmed = &line[indent..];
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return YamlLine {
            start,
            end,
            indent,
            key: None,
            after_colon: String::new(),
            blank: trimmed.is_empty(),
        };
    }
    if trimmed == "-" || trimmed.starts_with("- ") {
        return YamlLine {
            start,
            end,
            indent,
            key: None,
            after_colon: String::new(),
            blank: false,
        };
    }
    if let Some(colon) = trimmed.find(':') {
        let key = trimmed[..colon]
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        let after_colon = trimmed[colon + 1..].to_string();
        if !key.is_empty() && !key.contains("://") {
            return YamlLine {
                start,
                end,
                indent,
                key: Some(key),
                after_colon,
                blank: false,
            };
        }
    }
    YamlLine {
        start,
        end,
        indent,
        key: None,
        after_colon: String::new(),
        blank: false,
    }
}

fn yaml_lines(text: &str, content_start: usize, content_end: usize) -> Vec<YamlLine> {
    let mut lines = Vec::new();
    let mut cursor = content_start;
    while cursor < content_end {
        let line_end = text[cursor..content_end]
            .find('\n')
            .map(|offset| cursor + offset)
            .unwrap_or(content_end);
        lines.push(parse_yaml_line(text, cursor, line_end));
        cursor = (line_end + 1).min(content_end);
        if line_end >= content_end {
            break;
        }
    }
    lines
}

#[derive(Debug, Default)]
struct YamlPath {
    path: Vec<String>,
    /// Active block scalar header `(line_index, header_indent)`.
    block_header: Option<(usize, usize)>,
}

fn yaml_path_for(
    lines: &[YamlLine],
    current_index: usize,
    current_indent: usize,
    current_key: Option<&str>,
) -> YamlPath {
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut block_header: Option<(usize, usize)> = None;
    for (index, line) in lines.iter().take(current_index).enumerate() {
        if let Some((_, header_indent)) = block_header {
            if line.blank || line.indent > header_indent {
                continue;
            }
            block_header = None;
        }
        if let Some(key) = &line.key {
            while stack
                .last()
                .is_some_and(|(indent, _)| *indent >= line.indent)
            {
                stack.pop();
            }
            stack.push((line.indent, key.clone()));
            let trimmed = line.after_colon.trim_start();
            if trimmed.starts_with('|') || trimmed.starts_with('>') {
                block_header = Some((index, line.indent));
            }
        }
    }
    if let Some((_, header_indent)) = block_header
        && current_indent <= header_indent
    {
        block_header = None;
    }
    while stack
        .last()
        .is_some_and(|(indent, _)| *indent >= current_indent)
    {
        stack.pop();
    }
    let mut path: Vec<String> = stack.into_iter().map(|(_, key)| key).collect();
    if let Some(key) = current_key {
        path.push(key.to_string());
    }
    YamlPath { path, block_header }
}

fn block_region(lines: &[YamlLine], header_index: usize, header_indent: usize) -> (usize, usize) {
    let mut start = None;
    let mut end = lines[header_index].end;
    for line in lines.iter().skip(header_index + 1) {
        if line.blank {
            if start.is_some() {
                end = line.end;
            }
            continue;
        }
        if line.indent > header_indent {
            if start.is_none() {
                start = Some(line.start);
            }
            end = line.end;
        } else {
            break;
        }
    }
    (start.unwrap_or(lines[header_index].end), end)
}

fn component_ids(dashboard: &Dashboard) -> Vec<String> {
    fn walk(nodes: &[LayoutNode], out: &mut Vec<String>) {
        for node in nodes {
            match node {
                LayoutNode::Section(section) => walk(&section.children, out),
                LayoutNode::Card(card) => walk(&card.children, out),
                LayoutNode::Group(group) => walk(&group.children, out),
                LayoutNode::Component(component) => match component {
                    Component::Plot(block) | Component::Table(block) => {
                        if let Some(id) = &block.id {
                            out.push(id.clone());
                        }
                    }
                    Component::Metric(card) => {
                        if let Some(id) = &card.id {
                            out.push(id.clone());
                        }
                    }
                    _ => {}
                },
            }
        }
    }
    let mut out = Vec::new();
    walk(&dashboard.layout, &mut out);
    out.sort();
    out.dedup();
    out
}

fn enum_items(values: &[&str], detail: &str, sort: &str) -> Vec<RawItem> {
    values
        .iter()
        .map(|value| raw(*value, KIND_ENUM_MEMBER, Some(detail.to_string())).sort(sort))
        .collect()
}

fn reference_items<'a>(
    values: impl Iterator<Item = &'a String>,
    detail: &str,
    kind: u32,
    sort: &str,
) -> Vec<RawItem> {
    values
        .map(|value| raw(value.clone(), kind, Some(detail.to_string())).sort(sort))
        .collect()
}

fn field_keys(path: &[String]) -> &'static [&'static str] {
    let lower: Vec<String> = path.iter().map(|part| part.to_ascii_lowercase()).collect();
    let lower_refs: Vec<&str> = lower.iter().map(String::as_str).collect();
    match lower_refs.as_slice() {
        [] => TOP_LEVEL_KEYS,
        ["sources", _] => SOURCE_FIELDS,
        ["dimensions", _] => DIMENSION_FIELDS,
        ["params", _] => PARAM_FIELDS,
        ["selections", _] => SELECTION_FIELDS,
        ["models", _] => MODEL_FIELDS,
        ["models", _, "execution"] => EXECUTION_FIELDS,
        ["metrics", _] => METRIC_FIELDS,
        _ => &[],
    }
}

fn value_items(
    path: &[String],
    dashboard: Option<&Dashboard>,
    schema: &SchemaInfo,
) -> Vec<RawItem> {
    let lower: Vec<String> = path.iter().map(|part| part.to_ascii_lowercase()).collect();
    let lower_refs: Vec<&str> = lower.iter().map(String::as_str).collect();
    match lower_refs.as_slice() {
        ["params", _, "type"] => enum_items(PARAM_TYPES, "param type", "0"),
        ["metrics", _, "format"] => enum_items(FORMATS, "metric format", "0"),
        ["selections", _, "on"] => enum_items(SELECTION_GESTURES, "selection gesture", "0"),
        ["selections", _, "mode"] => enum_items(SELECTION_MODES, "selection mode", "0"),
        ["selections", _, "self"] => enum_items(SELF_MODES, "source behaviour", "0"),
        ["models", _, "execution", field] if matches!(*field, "initial" | "interactions") => {
            enum_items(EXECUTION_ENGINES, "execution engine", "0")
        }
        ["metrics", _, "model"] => match dashboard {
            Some(dashboard) => reference_items(
                dashboard.frontmatter.models.keys(),
                "model",
                KIND_REFERENCE,
                "0",
            ),
            None => Vec::new(),
        },
        ["selections", _, "from"] => match dashboard {
            Some(dashboard) => component_ids(dashboard)
                .into_iter()
                .map(|id| raw(id, KIND_REFERENCE, Some("component id".to_string())).sort("0"))
                .collect(),
            None => Vec::new(),
        },
        ["selections", _, "reset_on"] => match dashboard {
            Some(dashboard) => reference_items(
                dashboard.frontmatter.params.keys(),
                "param",
                KIND_REFERENCE,
                "0",
            ),
            None => Vec::new(),
        },
        ["models", _, "filter_by"] => match dashboard {
            Some(dashboard) => reference_items(
                dashboard.frontmatter.selections.keys(),
                "selection",
                KIND_REFERENCE,
                "0",
            ),
            None => Vec::new(),
        },
        ["params", name, "default"] => {
            let Some(dashboard) = dashboard else {
                return Vec::new();
            };
            let Some(param) = dashboard.frontmatter.params.get(*name) else {
                return Vec::new();
            };
            param
                .choices
                .iter()
                .filter_map(|choice| match choice {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    Value::Bool(flag) => Some(flag.to_string()),
                    _ => None,
                })
                .map(|choice| raw(choice, KIND_ENUM_MEMBER, Some("choice".to_string())).sort("0"))
                .collect()
        }
        ["selections", _, "dimensions"] => {
            let mut items = Vec::new();
            if let Some(dashboard) = dashboard {
                items.extend(reference_items(
                    dashboard.frontmatter.dimensions.keys(),
                    "dimension",
                    KIND_REFERENCE,
                    "0",
                ));
            }
            let mut column_names = BTreeSet::new();
            for table in &schema.tables {
                for column in &table.columns {
                    column_names.insert(column.name.clone());
                }
            }
            for model_columns in schema.model_columns.values() {
                for column in model_columns {
                    column_names.insert(column.clone());
                }
            }
            items.extend(
                column_names
                    .into_iter()
                    .map(|column| raw(column, KIND_FIELD, Some("column".to_string())).sort("1")),
            );
            items
        }
        _ => Vec::new(),
    }
}

fn is_sql_path(path: &[String]) -> bool {
    let lower: Vec<String> = path.iter().map(|part| part.to_ascii_lowercase()).collect();
    let lower_refs: Vec<&str> = lower.iter().map(String::as_str).collect();
    matches!(
        lower_refs.as_slice(),
        ["models", _, "sql"]
            | ["params", _, "from"]
            | ["dimensions", _, "from"]
            | ["metrics", _, "expr"]
    )
}

fn line_end_offset(text: &str, start: usize) -> usize {
    text[start..]
        .find('\n')
        .map(|offset| start + offset)
        .unwrap_or(text.len())
}

/// Content range of an inline YAML scalar (skips whitespace and surrounding
/// quotes) so SQL inside `sql: "SELECT ..."` tokenizes cleanly.
fn yaml_scalar_region(text: &str, value_start: usize, line_end: usize) -> (usize, usize) {
    let mut start = value_start.min(line_end);
    let mut end = line_end.min(text.len());
    while start < end && text.as_bytes()[start].is_ascii_whitespace() {
        start += 1;
    }
    let quote = match text.as_bytes().get(start).copied() {
        Some(b'"') => Some(b'"'),
        Some(b'\'') => Some(b'\''),
        _ => None,
    };
    if quote.is_some() {
        start += 1;
    }
    while end > start && text.as_bytes()[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if let Some(quote) = quote
        && end > start
        && text.as_bytes()[end - 1] == quote
    {
        end -= 1;
    }
    (start, end)
}

fn frontmatter_completions(
    text: &str,
    offset: usize,
    content_start: usize,
    content_end: usize,
    dashboard: Option<&Dashboard>,
    schema: &SchemaInfo,
) -> Vec<Value> {
    let lines = yaml_lines(text, content_start, content_end);
    let line_start = text[..offset]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let Some(current_index) = lines.iter().position(|line| line.start == line_start) else {
        return Vec::new();
    };
    let current_line = &lines[current_index];
    let line_prefix = &text[line_start..offset];
    let trimmed_prefix = line_prefix.trim_start_matches(' ');
    if trimmed_prefix.starts_with('#') {
        return Vec::new();
    }
    let indent = line_prefix.chars().take_while(|ch| *ch == ' ').count();

    if let Some(colon) = line_prefix.find(':')
        && !trimmed_prefix.starts_with('-')
    {
        // Value position for `key: value`.
        let key = trimmed_prefix[..colon - (line_prefix.len() - trimmed_prefix.len())]
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        let value_start = line_start + colon + 1;
        let path = yaml_path_for(&lines, current_index, indent, Some(&key));
        if is_sql_path(&path.path) {
            let block_scalar = matches!(
                lines[current_index].after_colon.trim_start().chars().next(),
                Some('|' | '>')
            );
            if !block_scalar {
                let region =
                    yaml_scalar_region(text, value_start, line_end_offset(text, line_start));
                return sql_completions(text, offset, region, schema, dashboard);
            }
            // Cursor on the `sql: |` header line itself: no SQL completion.
            return Vec::new();
        }
        let items = value_items(&path.path, dashboard, schema);
        let (word_start, _) = trailing_prefix(text, offset, is_yaml_word_char);
        let word_start = word_start.max(value_start);
        return items_to_lsp(text, word_start, offset, items);
    }
    if trimmed_prefix.starts_with('-') {
        // YAML list item value: `- value`.
        let path = yaml_path_for(&lines, current_index, indent, None);
        if is_sql_path(&path.path) {
            let region = (
                current_line.start,
                line_end_offset(text, current_line.start),
            );
            return sql_completions(text, offset, region, schema, dashboard);
        }
        let dash_index = line_start + line_prefix.find('-').unwrap_or(0);
        let value_start = dash_index + 1;
        let items = value_items(&path.path, dashboard, schema);
        let (word_start, _) = trailing_prefix(text, offset, is_yaml_word_char);
        let word_start = word_start.max(value_start);
        return items_to_lsp(text, word_start, offset, items);
    }

    // Line without a key colon: either a new key, a block-scalar content line
    // (SQL), or an empty/blank line.
    let path = yaml_path_for(&lines, current_index, indent, None);
    if let Some((header_index, header_indent)) = path.block_header {
        if is_sql_path(&path.path) {
            let (region_start, region_end) = block_region(&lines, header_index, header_indent);
            let region_start = region_start.min(current_line.start);
            let region_end = region_end.max(current_line.end);
            return sql_completions(text, offset, (region_start, region_end), schema, dashboard);
        }
        // Inside a non-SQL block scalar: no YAML completion.
        return Vec::new();
    }
    // Key completion for the current mapping.
    let keys = field_keys(&path.path);
    let line_after_indent = line_start + indent;
    let (word_start, _) = trailing_prefix(text, offset, is_yaml_word_char);
    let word_start = word_start.max(line_after_indent).min(offset);
    let items: Vec<RawItem> = keys
        .iter()
        .map(|key| raw(*key, KIND_PROPERTY, Some("frontmatter key".to_string())).sort("0"))
        .collect();
    items_to_lsp(text, word_start, offset, items)
}

// ---------------------------------------------------------------------------
// SQL / ggsql completion
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Token {
    Word(String),
    Quoted(String),
    Template(String),
    Dot,
    Comma,
    LParen,
    RParen,
    Other,
}

fn tokenize_sql(sql: &str) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let ch = bytes[index] as char;
        if ch.is_ascii_whitespace() {
            index += 1;
        } else if sql[index..].starts_with("{{") {
            if let Some(end) = sql[index + 2..].find("}}") {
                let inner = sql[index + 2..index + 2 + end].trim().to_string();
                tokens.push(Token::Template(inner));
                index += 2 + end + 2;
            } else {
                index = bytes.len();
            }
        } else if ch == '"' || ch == '`' || ch == '\'' {
            let quote = ch;
            let mut cursor = index + 1;
            let mut text = String::new();
            while cursor < bytes.len() {
                let current = bytes[cursor] as char;
                if current == quote {
                    cursor += 1;
                    break;
                }
                text.push(current);
                cursor += 1;
            }
            if quote == '\'' {
                tokens.push(Token::Other);
            } else {
                tokens.push(Token::Quoted(text));
            }
            index = cursor;
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            let start = index;
            while index < bytes.len() {
                let c = bytes[index] as char;
                if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                    index += 1;
                } else {
                    break;
                }
            }
            tokens.push(Token::Word(sql[start..index].to_string()));
        } else {
            match ch {
                '.' => tokens.push(Token::Dot),
                ',' => tokens.push(Token::Comma),
                '(' => tokens.push(Token::LParen),
                ')' => tokens.push(Token::RParen),
                _ => tokens.push(Token::Other),
            }
            index += 1;
        }
    }
    tokens
}

fn is_clause_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "where"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "full"
            | "cross"
            | "natural"
            | "on"
            | "using"
            | "group"
            | "order"
            | "having"
            | "limit"
            | "offset"
            | "union"
            | "intersect"
            | "except"
            | "visualise"
            | "draw"
            | "tabulate"
            | "format"
            | "label"
            | "project"
            | "facet"
            | "set"
            | "values"
            | "returning"
    )
}

#[derive(Debug, Clone)]
enum TableRefKind {
    Table(String),
    Model(String),
}

#[derive(Debug, Clone)]
struct TableRef {
    kind: TableRefKind,
    alias: Option<String>,
}

fn parse_identifier(tokens: &[Token], index: usize) -> Option<(String, usize)> {
    fn part(token: &Token) -> Option<&str> {
        match token {
            Token::Word(word) | Token::Quoted(word) => Some(word.as_str()),
            _ => None,
        }
    }
    let first = part(tokens.get(index)?)?;
    let mut name = first.to_string();
    let mut cursor = index + 1;
    while matches!(tokens.get(cursor), Some(Token::Dot)) {
        let Some(next) = tokens.get(cursor + 1).and_then(part) else {
            break;
        };
        name.push('.');
        name.push_str(next);
        cursor += 2;
    }
    Some((name, cursor))
}

fn collect_table_refs(sql: &str) -> Vec<TableRef> {
    let tokens = tokenize_sql(sql);
    let mut refs = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let Token::Word(word) = &tokens[index] else {
            index += 1;
            continue;
        };
        let lower = word.to_ascii_lowercase();
        if lower != "from" && lower != "join" {
            index += 1;
            continue;
        }
        let is_from = lower == "from";
        index += 1;
        while let Some(token) = tokens.get(index) {
            let (kind, mut cursor) = match token {
                Token::Template(inner) => {
                    let inner = inner.trim();
                    if let Some(model) = inner.strip_prefix("models.") {
                        (TableRefKind::Model(model.trim().to_string()), index + 1)
                    } else {
                        break;
                    }
                }
                Token::Word(_) | Token::Quoted(_) => {
                    let Some((name, next)) = parse_identifier(&tokens, index) else {
                        break;
                    };
                    (TableRefKind::Table(name), next)
                }
                _ => break,
            };
            let mut alias = None;
            if let Some(Token::Word(as_word)) = tokens.get(cursor) {
                if as_word.eq_ignore_ascii_case("as") {
                    cursor += 1;
                    if let Some(Token::Word(alias_word) | Token::Quoted(alias_word)) =
                        tokens.get(cursor)
                    {
                        alias = Some(alias_word.clone());
                        cursor += 1;
                    }
                } else if !is_clause_keyword(as_word) {
                    alias = Some(as_word.clone());
                    cursor += 1;
                }
            }
            refs.push(TableRef { kind, alias });
            index = cursor;
            if is_from && matches!(tokens.get(index), Some(Token::Comma)) {
                index += 1;
                continue;
            }
            break;
        }
    }
    refs
}

fn find_table<'a>(
    tables: &'a [crate::analysis::TableSchema],
    identifier: &str,
) -> Option<&'a crate::analysis::TableSchema> {
    let parts: Vec<&str> = identifier.split('.').collect();
    tables.iter().find(|table| match parts.as_slice() {
        [name] => table.name.eq_ignore_ascii_case(name),
        [schema, name] => {
            table.name.eq_ignore_ascii_case(name) && table.schema.eq_ignore_ascii_case(schema)
        }
        [catalog, schema, name] => {
            table.name.eq_ignore_ascii_case(name)
                && table.schema.eq_ignore_ascii_case(schema)
                && table.catalog.eq_ignore_ascii_case(catalog)
        }
        _ => false,
    })
}

fn model_references(sql: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut rest = sql;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            break;
        };
        let inner = after[..end].trim();
        if let Some(model) = inner.strip_prefix("models.") {
            let name = model.trim();
            if !name.is_empty() {
                names.insert(name.to_string());
            }
        }
        rest = &after[end + 2..];
    }
    names
}

fn columns_for_ref(table_ref: &TableRef, schema: &SchemaInfo) -> Vec<(String, String)> {
    match &table_ref.kind {
        TableRefKind::Table(identifier) => match find_table(&schema.tables, identifier) {
            Some(table) => table
                .columns
                .iter()
                .map(|column| (column.name.clone(), column.data_type.clone()))
                .collect(),
            None => Vec::new(),
        },
        TableRefKind::Model(model) => schema
            .model_columns
            .get(model)
            .map(|columns| {
                columns
                    .iter()
                    .map(|name| (name.clone(), String::new()))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn model_columns(schema: &SchemaInfo, model: &str) -> Vec<(String, String)> {
    schema
        .model_columns
        .get(model)
        .map(|columns| {
            columns
                .iter()
                .map(|name| (name.clone(), String::new()))
                .collect()
        })
        .unwrap_or_default()
}

fn qualifier_columns(qualifier: &str, sql: &str, schema: &SchemaInfo) -> Vec<(String, String)> {
    let lower = qualifier.to_ascii_lowercase();
    let mut found = Vec::new();
    for table_ref in collect_table_refs(sql) {
        let alias_matches = table_ref
            .alias
            .as_deref()
            .is_some_and(|alias| alias.eq_ignore_ascii_case(qualifier));
        let table_matches = match &table_ref.kind {
            TableRefKind::Table(identifier) => {
                identifier.eq_ignore_ascii_case(qualifier)
                    || identifier
                        .rsplit('.')
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case(qualifier))
            }
            TableRefKind::Model(model) => model.eq_ignore_ascii_case(qualifier),
        };
        if alias_matches || table_matches {
            found.extend(columns_for_ref(&table_ref, schema));
        }
    }
    if found.is_empty() {
        if let Some(table) = find_table(&schema.tables, qualifier) {
            found.extend(
                table
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), c.data_type.clone())),
            );
        } else if let Some(columns) = schema.model_columns.get(&lower) {
            found.extend(columns.iter().map(|name| (name.clone(), String::new())));
        } else if let Some((_, columns)) = schema
            .model_columns
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(qualifier))
        {
            found.extend(columns.iter().map(|name| (name.clone(), String::new())));
        }
    }
    found
}

fn table_items(schema: &SchemaInfo) -> Vec<RawItem> {
    schema
        .tables
        .iter()
        .map(|table| {
            let detail = if table.qualified_name() != table.name {
                format!(
                    "{} ({})",
                    table.qualified_name(),
                    if table.table_type.is_empty() {
                        "table"
                    } else {
                        table.table_type.as_str()
                    }
                )
            } else if table.table_type.is_empty() {
                "table".to_string()
            } else {
                table.table_type.clone()
            };
            raw(table.name.clone(), KIND_STRUCT, Some(detail)).sort("0")
        })
        .collect()
}

fn column_items(columns: &[(String, String)], sort: &str) -> Vec<RawItem> {
    let mut seen = BTreeSet::new();
    let mut items = Vec::new();
    for (name, data_type) in columns {
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let detail = if data_type.is_empty() {
            "column".to_string()
        } else {
            format!("column ({data_type})")
        };
        items.push(raw(name.clone(), KIND_FIELD, Some(detail)).sort(sort));
    }
    items
}

fn keyword_items() -> Vec<RawItem> {
    let mut items: Vec<RawItem> = SQL_KEYWORDS
        .iter()
        .map(|keyword| raw(*keyword, KIND_KEYWORD, Some("keyword".to_string())).sort("5"))
        .collect();
    items.extend(
        SQL_FUNCTIONS
            .iter()
            .map(|function| raw(*function, KIND_FUNCTION, Some("function".to_string())).sort("4")),
    );
    items
}

fn mark_items() -> Vec<RawItem> {
    MARKS
        .iter()
        .map(|mark| raw(*mark, KIND_ENUM_MEMBER, Some("ggsql mark".to_string())).sort("0"))
        .collect()
}

fn aesthetic_items() -> Vec<RawItem> {
    AESTHETICS
        .iter()
        .map(|aesthetic| raw(*aesthetic, KIND_ENUM_MEMBER, Some("aesthetic".to_string())).sort("1"))
        .collect()
}

fn ends_with_from_or_join(before_word: &str) -> bool {
    let trimmed = before_word.trim_end();
    let had_trailing_space = trimmed.len() < before_word.len();
    let candidate = if had_trailing_space {
        trimmed
    } else {
        trimmed.trim_end_matches(|ch: char| {
            ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '"' | '`' | ']' | '[')
        })
    };
    let candidate = candidate.trim_end();
    let last_word = candidate
        .split_whitespace()
        .last()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(last_word.as_str(), "from" | "join") {
        return true;
    }
    // `FROM first_table, ` (comma-separated FROM list).
    if trimmed.ends_with(',') {
        let has_from = trimmed
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("from"));
        let mut after_from = false;
        let mut blocked = false;
        for word in trimmed.split_whitespace() {
            let word = word.trim_end_matches(',').to_ascii_lowercase();
            if word == "from" {
                after_from = true;
                blocked = false;
            } else if after_from
                && matches!(
                    word.as_str(),
                    "where" | "group" | "order" | "having" | "limit" | "on" | "join"
                )
            {
                blocked = true;
            }
        }
        return has_from && !blocked;
    }
    false
}

fn sql_completions(
    text: &str,
    offset: usize,
    region: (usize, usize),
    schema: &SchemaInfo,
    dashboard: Option<&Dashboard>,
) -> Vec<Value> {
    let (region_start, region_end) = region;
    if offset < region_start {
        return Vec::new();
    }
    let line_start = text[..offset]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0)
        .max(region_start);
    let (word_start, _) = trailing_prefix(text, offset, is_ident_char);
    let word_start = word_start.max(line_start);
    let before_word = &text[line_start..word_start];
    let trimmed_before = before_word.trim_end();
    let slice_start = region_start.min(region_end).min(text.len());
    let slice_end = region_end.min(text.len());
    let sql_slice = &text[slice_start..slice_end];

    // 1. Table/model position after FROM / JOIN.
    if ends_with_from_or_join(before_word) {
        let mut items = table_items(schema);
        if !trimmed_before.ends_with('.') {
            let mut models: BTreeSet<String> = schema.model_columns.keys().cloned().collect();
            if let Some(dashboard) = dashboard {
                models.extend(dashboard.frontmatter.models.keys().cloned());
            }
            for model in models {
                items.push(
                    raw(
                        model.clone(),
                        KIND_REFERENCE,
                        Some("model (inserts template)".to_string()),
                    )
                    .new_text(format!("{{{{models.{model}}}}}"))
                    .filter_text(model)
                    .sort("1"),
                );
            }
        }
        return items_to_lsp(text, word_start, offset, items);
    }

    // 2. Qualified column completion after `alias.` or `table.`.
    if let Some(stripped) = trimmed_before.strip_suffix('.') {
        let (qualifier_start, _) = trailing_prefix(stripped, stripped.len(), is_ident_char);
        let qualifier = &stripped[qualifier_start..];
        if !qualifier.is_empty() {
            let columns = qualifier_columns(qualifier, sql_slice, schema);
            let items = column_items(&columns, "0");
            return items_to_lsp(text, word_start, offset, items);
        }
    }

    let mut items = Vec::new();
    let line_lower = before_word.to_ascii_lowercase();
    let last_word = trimmed_before
        .split_whitespace()
        .last()
        .unwrap_or("")
        .to_ascii_lowercase();

    // 3. `DRAW <mark>`: only marks.
    if last_word == "draw" {
        return items_to_lsp(text, word_start, offset, mark_items());
    }

    // 4. Columns from referenced tables and models.
    let mut columns: Vec<(String, String)> = Vec::new();
    let refs = collect_table_refs(sql_slice);
    for table_ref in &refs {
        columns.extend(columns_for_ref(table_ref, schema));
    }
    for model in model_references(sql_slice) {
        columns.extend(model_columns(schema, &model));
    }
    items.extend(column_items(&columns, "0"));

    // 5. Aesthetics after `VISUALISE ... AS ` (before DRAW).
    if last_word == "as" && line_lower.contains("visualise") && !line_lower.contains("draw") {
        items.extend(aesthetic_items());
    }

    items.extend(keyword_items());
    items_to_lsp(text, word_start, offset, items)
}

// ---------------------------------------------------------------------------
// ggsql fenced blocks
// ---------------------------------------------------------------------------

/// Find the `{ggsql}` fenced block containing `offset`; returns its content
/// range (excluding fence lines).
fn ggsql_block_at(text: &str, offset: usize) -> Option<(usize, usize)> {
    let scan_start = body_start(text);
    let mut line_starts = Vec::new();
    let mut cursor = scan_start;
    while cursor <= text.len() {
        line_starts.push(cursor);
        let Some(relative) = text[cursor..].find('\n') else {
            break;
        };
        cursor += relative + 1;
        if cursor > text.len() {
            break;
        }
    }
    let mut index = 0;
    while index < line_starts.len() {
        let start = line_starts[index];
        let end = line_end_offset(text, start);
        let line = text[start..end].trim_end_matches('\r');
        let trimmed = line.trim_start();
        let Some(fence_char) = trimmed.chars().next().filter(|ch| *ch == '`' || *ch == '~') else {
            index += 1;
            continue;
        };
        let fence_len = trimmed.chars().take_while(|ch| *ch == fence_char).count();
        if fence_len < 3 {
            index += 1;
            continue;
        }
        let info = trimmed[fence_len..].trim();
        let is_ggsql = info.to_ascii_lowercase().contains("ggsql");
        if !is_ggsql {
            // Skip the whole non-ggsql block.
            index += 1;
            while index < line_starts.len() {
                let inner_start = line_starts[index];
                let inner_end = line_end_offset(text, inner_start);
                let inner = text[inner_start..inner_end].trim();
                if inner.starts_with(&fence_char.to_string().repeat(fence_len)) {
                    break;
                }
                index += 1;
            }
            index += 1;
            continue;
        }
        let content_start = if index + 1 < line_starts.len() {
            line_starts[index + 1]
        } else {
            end
        };
        let mut close_index = index + 1;
        while close_index < line_starts.len() {
            let inner_start = line_starts[close_index];
            let inner_end = line_end_offset(text, inner_start);
            let inner = text[inner_start..inner_end].trim();
            let this_fence_len = inner.chars().take_while(|ch| *ch == fence_char).count();
            if this_fence_len >= fence_len && inner[this_fence_len..].trim().is_empty() {
                break;
            }
            close_index += 1;
        }
        let content_end = if close_index < line_starts.len() {
            line_starts[close_index]
        } else {
            text.len()
        };
        if offset >= content_start && offset <= content_end {
            return Some((content_start, content_end));
        }
        index = close_index + 1;
    }
    None
}

// ---------------------------------------------------------------------------
// New first-class component div / YAML body completion
// ---------------------------------------------------------------------------

const KIND_CLASS: u32 = 7;
const COMPONENT_DIV_CLASSES: &[(&str, &str)] = &[
    ("card", "titled container"),
    ("kpi", "KPI metric card"),
    ("gauge", "radial gauge for one metric"),
    ("funnel", "ordered metric funnel"),
    ("pivot", "aggregated cross-tab from a model"),
    ("image", "image with static or SQL active areas"),
    ("button", "native button with a declarative action"),
    ("tabs", "grid tab container"),
    ("tab", "grid tab panel"),
];
const COMMON_DIV_ATTRS: &[&str] = &["id", "title", "col", "row", "w", "h"];
const GAUGE_DIV_ATTRS: &[&str] = &["metric", "min", "max", "target"];
const FUNNEL_DIV_ATTRS: &[&str] = &["selection_dimension"];
const IMAGE_DIV_ATTRS: &[&str] = &["src", "alt", "caption", "fit", "areas_model", "area_shape"];
const BUTTON_DIV_ATTRS: &[&str] = &["label", "style"];

const GAUGE_BODY_KEYS: &[&str] = &["thresholds"];
const FUNNEL_BODY_KEYS: &[&str] = &["stages"];
const PIVOT_BODY_KEYS: &[&str] = &[
    "model",
    "rows",
    "columns",
    "values",
    "totals",
    "subtotals",
    "page_size",
];
const IMAGE_BODY_KEYS: &[&str] = &["areas", "areas_model", "area_shape"];
const BUTTON_BODY_KEYS: &[&str] = &["action"];
const ACTION_FIELDS: &[&str] = &["type", "name", "value", "mode", "tab", "url"];
const PIVOT_VALUE_FIELDS: &[&str] = &[
    "column",
    "agg",
    "label",
    "format",
    "separator",
    "distinct",
    "order",
];
const FUNNEL_STAGE_FIELDS: &[&str] = &["metric", "label", "value"];
const THRESHOLD_FIELDS: &[&str] = &["to", "color"];
const IMAGE_AREA_FIELDS: &[&str] = &[
    "shape",
    "x",
    "y",
    "w",
    "h",
    "cx",
    "cy",
    "r",
    "points",
    "label",
    "selection",
    "values",
    "action",
];
const ACTION_TYPES: &[&str] = &[
    "reset_selections",
    "reset_params",
    "set_param",
    "switch_tab",
    "open_url",
];
const PARAM_SET_MODES: &[&str] = &["replace", "add", "remove", "toggle"];
const PIVOT_AGGS: &[&str] = &["sum", "avg", "count", "min", "max", "concat"];
const PIVOT_TOTALS: &[&str] = &["none", "rows", "columns", "both"];
const CONCAT_ORDERS: &[&str] = &["asc", "desc", "none"];
const THRESHOLD_COLORS: &[&str] = &["ok", "warning", "danger", "accent", "neutral"];
const IMAGE_FITS: &[&str] = &["contain", "cover"];
const AREA_SHAPES: &[&str] = &["rect", "circle", "poly"];
const IMAGE_MODEL_SHAPES: &[&str] = &["rect", "circle"];
const BUTTON_STYLES: &[&str] = &["secondary", "primary", "danger"];

fn is_new_component_class(class: &str) -> bool {
    matches!(class, "gauge" | "funnel" | "pivot" | "image" | "button")
}

fn component_div_attrs(class: &str) -> Vec<&'static str> {
    let mut attrs = COMMON_DIV_ATTRS.to_vec();
    attrs.extend(match class {
        "gauge" => GAUGE_DIV_ATTRS,
        "funnel" => FUNNEL_DIV_ATTRS,
        "image" => IMAGE_DIV_ATTRS,
        "button" => BUTTON_DIV_ATTRS,
        _ => &[],
    });
    attrs
}

fn component_body_keys(class: &str) -> &'static [&'static str] {
    match class {
        "gauge" => GAUGE_BODY_KEYS,
        "funnel" => FUNNEL_BODY_KEYS,
        "pivot" => PIVOT_BODY_KEYS,
        "image" => IMAGE_BODY_KEYS,
        "button" => BUTTON_BODY_KEYS,
        _ => &[],
    }
}

#[derive(Debug)]
struct DivContext {
    class: String,
    body_start: usize,
}

fn enclosing_div(text: &str, offset: usize) -> Option<DivContext> {
    let mut stack: Vec<DivContext> = Vec::new();
    let mut cursor = 0usize;
    for line in text.split_inclusive('\n') {
        let line_start = cursor;
        cursor += line.len();
        if line_start >= offset {
            break;
        }
        let trimmed = line.trim();
        if trimmed.starts_with(":::") {
            if trimmed == ":::" || trimmed.trim_end() == ":::" {
                stack.pop();
                continue;
            }
            if let Some(brace) = trimmed.find('{') {
                let inside = &trimmed[brace + 1..];
                let class = inside
                    .split(|ch: char| ch.is_whitespace() || ch == '}')
                    .find(|token| token.starts_with('.'))
                    .unwrap_or("")
                    .trim_start_matches('.')
                    .to_string();
                stack.push(DivContext {
                    class,
                    body_start: cursor,
                });
            }
        }
    }
    stack.pop()
}

fn yaml_key_on_line(trimmed: &str) -> Option<String> {
    let stripped = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim_start();
    if stripped.starts_with('{') || stripped.starts_with('[') || stripped.starts_with('#') {
        return None;
    }
    let (key, _) = stripped.split_once(':')?;
    let key = key.trim().trim_matches('"').trim_matches('\'');
    if key.is_empty()
        || key.contains(' ') && !key.contains("__") && key.split_whitespace().count() > 1
    {
        return None;
    }
    Some(key.to_string())
}

/// Last container key (`action`, `values`, `stages`, ...) in the indentation
/// stack above the current line inside the div body.
fn yaml_container_above(
    text: &str,
    body_start: usize,
    line_start: usize,
    indent: usize,
) -> Option<String> {
    let mut stack: Vec<(usize, String)> = Vec::new();
    for line in text[body_start..line_start].split_inclusive('\n') {
        let raw = line.trim_end_matches(['\n', '\r']);
        if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
            continue;
        }
        let line_indent = raw.chars().take_while(|ch| *ch == ' ').count();
        while stack.last().is_some_and(|(level, _)| *level >= line_indent) {
            stack.pop();
        }
        if let Some(key) = yaml_key_on_line(raw.trim()) {
            stack.push((line_indent, key));
        }
    }
    while stack.last().is_some_and(|(level, _)| *level >= indent) {
        stack.pop();
    }
    let container_keys = ["action", "values", "stages", "thresholds", "areas"];
    stack
        .iter()
        .rev()
        .find(|(_, key)| container_keys.contains(&key.as_str()))
        .map(|(_, key)| key.clone())
}

fn completion_fields_for(class: &str, container: Option<&str>) -> Vec<&'static str> {
    match container {
        Some("action") => ACTION_FIELDS.to_vec(),
        Some("values") => PIVOT_VALUE_FIELDS.to_vec(),
        Some("stages") => FUNNEL_STAGE_FIELDS.to_vec(),
        Some("thresholds") => THRESHOLD_FIELDS.to_vec(),
        Some("areas") => IMAGE_AREA_FIELDS.to_vec(),
        _ => component_body_keys(class).to_vec(),
    }
}

fn component_value_items(
    key: &str,
    class: &str,
    dashboard: Option<&Dashboard>,
    schema: &SchemaInfo,
) -> Vec<RawItem> {
    let enum_values =
        |values: &[&str], detail: &str| -> Vec<RawItem> { enum_items(values, detail, "0") };
    match key {
        "type" => enum_values(ACTION_TYPES, "action type"),
        "mode" => enum_values(PARAM_SET_MODES, "set_param mode"),
        "agg" => enum_values(PIVOT_AGGS, "pivot aggregation"),
        "totals" => enum_values(PIVOT_TOTALS, "pivot totals"),
        "order" => enum_values(CONCAT_ORDERS, "concat order"),
        "color" => enum_values(THRESHOLD_COLORS, "threshold colour"),
        "fit" => enum_values(IMAGE_FITS, "image fit"),
        "shape" => enum_values(AREA_SHAPES, "area shape"),
        "area_shape" => {
            if class == "image" {
                enum_values(IMAGE_MODEL_SHAPES, "SQL area shape")
            } else {
                enum_values(AREA_SHAPES, "area shape")
            }
        }
        "style" => enum_values(BUTTON_STYLES, "button style"),
        "model" => dashboard
            .map(|d| reference_items(d.frontmatter.models.keys(), "model", KIND_REFERENCE, "0"))
            .unwrap_or_default(),
        "metric" => dashboard
            .map(|d| reference_items(d.frontmatter.metrics.keys(), "metric", KIND_REFERENCE, "0"))
            .unwrap_or_default(),
        "selection" => dashboard
            .map(|d| {
                reference_items(
                    d.frontmatter.selections.keys(),
                    "selection",
                    KIND_REFERENCE,
                    "0",
                )
            })
            .unwrap_or_default(),
        "name" => dashboard
            .map(|d| reference_items(d.frontmatter.params.keys(), "param", KIND_REFERENCE, "0"))
            .unwrap_or_default(),
        "format" => enum_values(FORMATS, "format preset"),
        "column" => {
            let mut columns = BTreeSet::new();
            for model_columns in schema.model_columns.values() {
                for column in model_columns {
                    columns.insert(column.clone());
                }
            }
            for table in &schema.tables {
                for column in &table.columns {
                    columns.insert(column.name.clone());
                }
            }
            columns
                .into_iter()
                .map(|column| raw(column, KIND_FIELD, Some("column".to_string())).sort("0"))
                .collect()
        }
        _ => Vec::new(),
    }
}

fn new_component_completions(
    text: &str,
    offset: usize,
    dashboard: Option<&Dashboard>,
    schema: &SchemaInfo,
) -> Option<Vec<Value>> {
    let line_start = text[..offset]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let line_end = line_end_offset(text, line_start);
    let line = &text[line_start..line_end];
    let prefix = &text[line_start..offset];
    let trimmed_prefix = prefix.trim_start();

    // Opening fenced-div line: class names and component attributes.
    if trimmed_prefix.starts_with(":::") && !trimmed_prefix.contains('}') {
        if let Some(brace) = prefix.rfind('{') {
            let inside = &prefix[brace + 1..];
            let (word_start, _) = trailing_prefix(text, offset, |ch| {
                ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.'
            });
            let token = &text[word_start..offset];
            let first_token_done = inside.trim().contains(char::is_whitespace);
            if !first_token_done {
                let typed = token.trim_start_matches('.');
                let items: Vec<RawItem> = COMPONENT_DIV_CLASSES
                    .iter()
                    .filter(|(name, _)| name.starts_with(typed))
                    .map(|(name, detail)| {
                        raw(format!(".{name}"), KIND_CLASS, Some(detail.to_string())).sort("0")
                    })
                    .collect();
                return Some(items_to_lsp(text, word_start, offset, items));
            }
            let class = inside
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('.');
            if is_new_component_class(class) {
                let ident_start = trailing_prefix(text, offset, |ch| {
                    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
                })
                .0;
                let typed = &text[ident_start..offset];
                let items: Vec<RawItem> = component_div_attrs(class)
                    .into_iter()
                    .filter(|name| name.starts_with(typed))
                    .map(|name| {
                        raw(name, KIND_PROPERTY, Some("component attribute".to_string()))
                            .new_text(format!("{name}="))
                            .sort("0")
                    })
                    .collect();
                return Some(items_to_lsp(text, ident_start, offset, items));
            }
        }
        return None;
    }

    let div = enclosing_div(text, offset)?;
    if !is_new_component_class(&div.class) || offset < div.body_start {
        return None;
    }
    let class = div.class.as_str();
    if trimmed_prefix.starts_with('#') {
        return None;
    }
    let indent = prefix.chars().take_while(|ch| *ch == ' ').count();
    let container = yaml_container_above(text, div.body_start, line_start, indent);
    let (word_start, _) = trailing_prefix(text, offset, is_yaml_word_char);

    // Value completion after `key:` (including inside list items `- key: val`).
    let line_without_prefix = line.trim_start();
    let stripped = line_without_prefix
        .strip_prefix("- ")
        .unwrap_or(line_without_prefix);
    let dash_offset = line.len() - line_without_prefix.len()
        + if line_without_prefix.starts_with("- ") {
            2
        } else {
            0
        };
    let colon_in_stripped = stripped.find(':');
    let colon_in_line = colon_in_stripped.map(|index| dash_offset + index);
    if let Some(colon) = colon_in_line
        && offset > line_start + colon
    {
        let key = stripped[..colon_in_stripped.unwrap_or(0)]
            .trim()
            .trim_matches('"')
            .trim_matches('\'');
        let value_start = line_start + colon + 1;
        let items = component_value_items(key, class, dashboard, schema);
        if items.is_empty() {
            return None;
        }
        let start = word_start.max(value_start);
        return Some(items_to_lsp(text, start, offset, items));
    }

    // Key completion: after `- ` in a list item, or at the start of a line.
    let after_dash = line_without_prefix.starts_with("- ") && offset >= line_start + dash_offset;
    let key_typed_from = if after_dash {
        line_start + dash_offset
    } else {
        line_start + indent
    };
    if offset < key_typed_from {
        return None;
    }
    let typed = text[key_typed_from..offset].trim();
    if typed.contains(':') {
        return None;
    }
    let fields = completion_fields_for(class, container.as_deref());
    let items: Vec<RawItem> = fields
        .into_iter()
        .filter(|field| field.starts_with(typed))
        .map(|field| raw(field, KIND_PROPERTY, Some("component body key".to_string())).sort("0"))
        .collect();
    let start = word_start.max(key_typed_from);
    Some(items_to_lsp(text, start, offset, items))
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Compute completion items (LSP JSON) at `(line, character)` for the given
/// document text, optional parsed dashboard (fresh or last good) and schema.
pub fn completions(
    text: &str,
    line: u32,
    character: u32,
    dashboard: Option<&Dashboard>,
    schema: &SchemaInfo,
) -> Vec<Value> {
    let offset = position_to_offset(text, line, character);
    if let Some(items) = template_completions(text, offset, dashboard) {
        return items;
    }
    if let Some((content_start, content_end)) = frontmatter_bounds(text)
        && offset >= content_start
        && offset <= content_end
    {
        return frontmatter_completions(
            text,
            offset,
            content_start,
            content_end,
            dashboard,
            schema,
        );
    }
    if let Some((block_start, block_end)) = ggsql_block_at(text, offset) {
        return sql_completions(text, offset, (block_start, block_end), schema, dashboard);
    }
    if let Some(items) = new_component_completions(text, offset, dashboard, schema) {
        return items;
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::analysis::{ColumnSchema, TableSchema};

    fn schema() -> SchemaInfo {
        let mut model_columns = BTreeMap::new();
        model_columns.insert(
            "sales".to_string(),
            vec![
                "week".to_string(),
                "region".to_string(),
                "revenue".to_string(),
            ],
        );
        SchemaInfo {
            status: "reachable".to_string(),
            tables: vec![TableSchema {
                name: "fct_orders".to_string(),
                catalog: "main".to_string(),
                schema: "retail".to_string(),
                table_type: "BASE TABLE".to_string(),
                columns: vec![
                    ColumnSchema {
                        name: "week".to_string(),
                        data_type: "TEXT".to_string(),
                    },
                    ColumnSchema {
                        name: "region".to_string(),
                        data_type: "TEXT".to_string(),
                    },
                    ColumnSchema {
                        name: "revenue".to_string(),
                        data_type: "REAL".to_string(),
                    },
                ],
            }],
            model_columns,
        }
    }

    const DASHBOARD: &str = r#"---
title: "Completion Test"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  region: { from: "region" }
params:
  region:
    type: select
    choices: [all, North, South]
    default: all
  region_search:
    type: search_select
    from: "SELECT DISTINCT region FROM fct_orders"
    limit: 5
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
  unused_pick:
    from: trend
    on: click
    dimensions: [region]
models:
  sales:
    sql: "SELECT week, region, revenue FROM fct_orders"
    filter_by: [region_pick]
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
SELECT region, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY region
VISUALISE region AS x, revenue AS y DRAW bar
```
"#;

    /// Compute completions with the cursor marked by `‸` in `text`.
    fn complete(text: &str, dashboard: Option<&Dashboard>, schema: &SchemaInfo) -> Vec<Value> {
        let marker = '‸';
        let offset = text.find(marker).expect("cursor marker");
        let clean = format!("{}{}", &text[..offset], &text[offset + marker.len_utf8()..]);
        let (line, character) = offset_to_position(&clean, offset);
        completions(&clean, line, character, dashboard, schema)
    }

    fn labels(items: &[Value]) -> Vec<String> {
        items
            .iter()
            .filter_map(|item| item["label"].as_str().map(str::to_string))
            .collect()
    }

    fn parsed_dashboard() -> Dashboard {
        dash_q2_adapter::parse_dashboard(DASHBOARD).expect("test dashboard parses")
    }

    #[test]
    fn completes_template_namespaces_and_references() {
        let dashboard = parsed_dashboard();
        let schema = schema();
        let namespaces = labels(&complete("SELECT {{‸", Some(&dashboard), &schema));
        for expected in ["models", "params", "dimensions", "metrics", "search"] {
            assert!(namespaces.contains(&expected.to_string()), "{namespaces:?}");
        }
        let models = complete("SELECT * FROM {{models.‸}}", Some(&dashboard), &schema);
        assert_eq!(labels(&models), vec!["sales"]);
        let namespace_item = complete("SELECT {{mod‸", Some(&dashboard), &schema)
            .into_iter()
            .find(|item| item["label"] == "models")
            .unwrap();
        assert_eq!(namespace_item["textEdit"]["newText"], "models.");

        let params = labels(&complete(
            "WHERE x = {{params.‸}}",
            Some(&dashboard),
            &schema,
        ));
        assert_eq!(params, vec!["region", "region_search"]);
        let dims = labels(&complete("{{dimensions.‸}}", Some(&dashboard), &schema));
        assert_eq!(dims, vec!["region"]);
        let metrics = labels(&complete("{{metrics.‸}}", Some(&dashboard), &schema));
        assert_eq!(metrics, vec!["revenue"]);
        let search = labels(&complete(
            "from: \"SELECT * FROM t WHERE x LIKE '%' || {{search.‸}}",
            Some(&dashboard),
            &schema,
        ));
        assert_eq!(search, vec!["q", "limit"]);
    }

    #[test]
    fn completes_sql_tables_columns_aliases_and_models() {
        let dashboard = parsed_dashboard();
        let schema = schema();
        let tables = complete(
            "```{ggsql}\nSELECT * FROM ‸\n```",
            Some(&dashboard),
            &schema,
        );
        let labels_tables = labels(&tables);
        assert!(
            labels_tables.contains(&"fct_orders".to_string()),
            "{labels_tables:?}"
        );
        assert!(
            labels_tables.contains(&"sales".to_string()),
            "{labels_tables:?}"
        );
        let model_item = tables.iter().find(|item| item["label"] == "sales").unwrap();
        assert_eq!(model_item["textEdit"]["newText"], "{{models.sales}}");

        let unqualified = labels(&complete(
            "```{ggsql}\nSELECT ‸ FROM fct_orders\n```",
            Some(&dashboard),
            &schema,
        ));
        for column in ["week", "region", "revenue"] {
            assert!(unqualified.contains(&column.to_string()), "{unqualified:?}");
        }
        let from_model = labels(&complete(
            "```{ggsql}\nSELECT ‸ FROM {{models.sales}}\n```",
            Some(&dashboard),
            &schema,
        ));
        for column in ["week", "region", "revenue"] {
            assert!(from_model.contains(&column.to_string()), "{from_model:?}");
        }
        let alias_columns = labels(&complete(
            "```{ggsql}\nSELECT o.‸ FROM fct_orders AS o\n```",
            Some(&dashboard),
            &schema,
        ));
        assert_eq!(alias_columns, vec!["week", "region", "revenue"]);
        let model_alias = labels(&complete(
            "```{ggsql}\nSELECT s.‸ FROM {{models.sales}} s\n```",
            Some(&dashboard),
            &schema,
        ));
        assert_eq!(model_alias, vec!["week", "region", "revenue"]);
    }

    #[test]
    fn completes_ggsql_marks_aesthetics_and_keywords() {
        let dashboard = parsed_dashboard();
        let schema = schema();
        let marks = labels(&complete(
            "```{ggsql}\nSELECT region, revenue FROM t VISUALISE region AS x, revenue AS y DRAW ‸\n```",
            Some(&dashboard),
            &schema,
        ));
        for mark in ["bar", "line", "point"] {
            assert!(marks.contains(&mark.to_string()), "{marks:?}");
        }
        let aesthetics = labels(&complete(
            "```{ggsql}\nVISUALISE region AS ‸\n```",
            Some(&dashboard),
            &schema,
        ));
        for aesthetic in ["x", "y", "fill", "color"] {
            assert!(
                aesthetics.contains(&aesthetic.to_string()),
                "{aesthetics:?}"
            );
        }
        let keywords = labels(&complete(
            "```{ggsql}\nSELECT * ‸\n```",
            Some(&dashboard),
            &schema,
        ));
        assert!(keywords.contains(&"FROM".to_string()), "{keywords:?}");
        assert!(keywords.contains(&"SUM".to_string()), "{keywords:?}");
    }

    #[test]
    fn completes_frontmatter_keys_and_references() {
        let dashboard = parsed_dashboard();
        let schema = schema();
        let top = labels(&complete("---\nti‸\n---\n", Some(&dashboard), &schema));
        assert!(top.contains(&"title".to_string()), "{top:?}");
        let param_fields = labels(&complete(
            "---\nparams:\n  region:\n    ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        for field in ["type", "default", "choices", "label"] {
            assert!(
                param_fields.contains(&field.to_string()),
                "{param_fields:?}"
            );
        }
        let types = labels(&complete(
            "---\nparams:\n  region:\n    type: ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert!(types.contains(&"select".to_string()), "{types:?}");
        assert!(types.contains(&"search_select".to_string()), "{types:?}");
        let model_refs = labels(&complete(
            "---\nmetrics:\n  revenue:\n    model: ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert_eq!(model_refs, vec!["sales"]);
        let component_refs = labels(&complete(
            "---\nselections:\n  region_pick:\n    from: ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert!(
            component_refs.contains(&"trend".to_string()),
            "{component_refs:?}"
        );
        let gestures = labels(&complete(
            "---\nselections:\n  region_pick:\n    on: ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert!(gestures.contains(&"click".to_string()), "{gestures:?}");
        let selections = labels(&complete(
            "---\nmodels:\n  sales:\n    filter_by: [‸]\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert!(
            selections.contains(&"region_pick".to_string()),
            "{selections:?}"
        );
        let choices = labels(&complete(
            "---\nparams:\n  region:\n    default: ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert_eq!(choices, vec!["all", "North", "South"]);
    }

    #[test]
    fn completes_sql_inside_frontmatter_and_block_scalars() {
        let dashboard = parsed_dashboard();
        let schema = schema();
        let inline = labels(&complete(
            "---\nmodels:\n  sales:\n    sql: \"SELECT ‸ FROM fct_orders\"\n---\n",
            Some(&dashboard),
            &schema,
        ));
        for column in ["week", "region", "revenue"] {
            assert!(inline.contains(&column.to_string()), "{inline:?}");
        }
        let block = labels(&complete(
            "---\nmodels:\n  sales:\n    sql: |\n      SELECT ‸\n      FROM fct_orders\n---\n",
            Some(&dashboard),
            &schema,
        ));
        for column in ["week", "region", "revenue"] {
            assert!(block.contains(&column.to_string()), "{block:?}");
        }
        let from_block = labels(&complete(
            "---\nmodels:\n  sales:\n    sql: |\n      SELECT *\n      FROM ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert!(
            from_block.contains(&"fct_orders".to_string()),
            "{from_block:?}"
        );
    }

    #[test]
    fn positions_round_trip_with_unicode_text() {
        let text = "a\nbé\nçx";
        let offset = text.find('x').unwrap();
        let (line, character) = offset_to_position(text, offset);
        assert_eq!((line, character), (2, 1));
        assert_eq!(
            position_to_offset(text, 1, 2),
            text.find('\n').unwrap() + 1 + "bé".len()
        );
    }
    #[test]
    fn completes_new_component_classes_attrs_bodies_and_actions() {
        let dashboard = parsed_dashboard();
        let schema = schema();
        let classes = labels(&complete("::: {.‸\n:::\n", Some(&dashboard), &schema));
        for class in [".gauge", ".funnel", ".pivot", ".image", ".button"] {
            assert!(classes.contains(&class.to_string()), "{classes:?}");
        }
        let attrs = labels(&complete(
            "::: {.image alt=\"Map\" ‸}\n:::\n",
            Some(&dashboard),
            &schema,
        ));
        assert!(attrs.contains(&"src".to_string()), "{attrs:?}");
        assert!(attrs.contains(&"areas_model".to_string()), "{attrs:?}");
        let pivot_keys = labels(&complete(
            "::: {.pivot id=\"p\"\n‸\n:::\n",
            Some(&dashboard),
            &schema,
        ));
        for key in ["model", "rows", "columns", "values", "totals", "page_size"] {
            assert!(pivot_keys.contains(&key.to_string()), "{pivot_keys:?}");
        }
        let image_keys = labels(&complete(
            "::: {.image id=\"i\" src=\"https://example.com/x.png\" alt=\"X\"\n‸\n:::\n",
            Some(&dashboard),
            &schema,
        ));
        for key in ["areas", "areas_model", "area_shape"] {
            assert!(image_keys.contains(&key.to_string()), "{image_keys:?}");
        }
        let aggs = labels(&complete(
            "::: {.pivot id=\"p\"\nmodel: sales\nvalues:\n  - column: revenue\n    agg: ‸\n:::\n",
            Some(&dashboard),
            &schema,
        ));
        for agg in ["sum", "avg", "count", "min", "max", "concat"] {
            assert!(aggs.contains(&agg.to_string()), "{aggs:?}");
        }
        let action_types = labels(&complete(
            "::: {.button id=\"b\" label=\"Go\"}\naction:\n  type: ‸\n:::\n",
            Some(&dashboard),
            &schema,
        ));
        for action in [
            "reset_selections",
            "reset_params",
            "set_param",
            "switch_tab",
            "open_url",
        ] {
            assert!(
                action_types.contains(&action.to_string()),
                "{action_types:?}"
            );
        }
        let gestures = labels(&complete(
            "---\nselections:\n  pick:\n    on: ‸\n---\n",
            Some(&dashboard),
            &schema,
        ));
        assert!(
            gestures.contains(&"column_click".to_string()),
            "{gestures:?}"
        );
    }
}
