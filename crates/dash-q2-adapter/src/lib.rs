//! Frontend adapter: QMD (parsed by q2's `pampa`) -> `dash-ir`.
//!
//! This is the only crate that knows about q2's AST. Keeping the translation
//! here means changes in q2's parser or config types cannot leak into the IR
//! or into later compiler stages.

use std::fs;
use std::path::{Path, PathBuf};

use dash_ir::{
    CardNode, Component, Dashboard, Frontmatter, GgsqlBlock, GroupNode, InputControl, LayoutNode,
    MetricCard, SectionNode, SourceSpan, StringMap, TextBlock,
};
use pampa::wasm_entry_points::qmd_to_pandoc;
use quarto_pandoc_types::config_value::blocks_to_plain_text;
use quarto_pandoc_types::{
    Block, ConfigValue, ConfigValueKind, Inline, Inlines, QuoteType, inlines_to_plain_text,
};
use quarto_source_map::{SourceContext, SourceInfo};
use serde::Deserialize;
use serde_json::{Map, Value};
use yaml_rust2::Yaml;

pub mod diagnostics;
pub use diagnostics::{
    DashCatalog, LspCodeDescription, LspDiagnostic, LspPosition, LspRange, format_diagnostics,
    install_error_catalog, to_lsp_diagnostics, to_quarto_messages,
};

/// Convert q2 metadata to plain JSON without markdown escaping.
///
/// `pampa::config_json` is built for human-readable prose and escapes
/// characters such as `_`, which corrupts identifiers and SQL. Dashboard
/// declarations need the literal text instead.
fn config_value_to_plain_json(value: &ConfigValue) -> serde_json::Value {
    match &value.value {
        ConfigValueKind::Scalar { yaml, .. } => yaml_to_json(yaml),
        ConfigValueKind::Path(s) | ConfigValueKind::Glob(s) | ConfigValueKind::Expr(s) => {
            serde_json::Value::String(s.clone())
        }
        ConfigValueKind::PandocInlines(inlines) => {
            serde_json::Value::String(inlines_literal_text(inlines))
        }
        ConfigValueKind::PandocBlocks(blocks) => {
            serde_json::Value::String(blocks_to_plain_text(blocks))
        }
        ConfigValueKind::Array(items) => {
            serde_json::Value::Array(items.iter().map(config_value_to_plain_json).collect())
        }
        ConfigValueKind::Map(entries) => serde_json::Value::Object(
            entries
                .iter()
                .map(|entry| (entry.key.clone(), config_value_to_plain_json(&entry.value)))
                .collect(),
        ),
    }
}

fn inlines_literal_text(inlines: &[Inline]) -> String {
    use quarto_pandoc_types::Inline as I;
    let mut out = String::new();
    for inline in inlines {
        match inline {
            I::Str(s) => out.push_str(&s.text),
            I::Space(_) => out.push(' '),
            I::SoftBreak(_) | I::LineBreak(_) => out.push(' '),
            I::Code(c) => out.push_str(&c.text),
            I::Quoted(q) => {
                let quote = match q.quote_type {
                    QuoteType::SingleQuote => '\'',
                    QuoteType::DoubleQuote => '"',
                };
                out.push(quote);
                out.push_str(&inlines_literal_text(&q.content));
                out.push(quote);
            }
            I::Emph(e) => out.push_str(&inlines_literal_text(&e.content)),
            I::Underline(u) => out.push_str(&inlines_literal_text(&u.content)),
            I::Strong(s) => out.push_str(&inlines_literal_text(&s.content)),
            I::Strikeout(s) => out.push_str(&inlines_literal_text(&s.content)),
            I::Superscript(s) => out.push_str(&inlines_literal_text(&s.content)),
            I::Subscript(s) => out.push_str(&inlines_literal_text(&s.content)),
            I::SmallCaps(s) => out.push_str(&inlines_literal_text(&s.content)),
            I::Link(l) => out.push_str(&inlines_literal_text(&l.content)),
            I::Image(i) => out.push_str(&inlines_literal_text(&i.content)),
            I::Span(s) => out.push_str(&inlines_literal_text(&s.content)),
            I::Math(m) => out.push_str(&m.text),
            _ => {}
        }
    }
    out
}

fn yaml_to_json(yaml: &Yaml) -> serde_json::Value {
    match yaml {
        Yaml::String(s) => serde_json::Value::String(s.clone()),
        Yaml::Integer(i) => serde_json::json!(i),
        Yaml::Real(s) => s
            .parse::<f64>()
            .map(|f| serde_json::json!(f))
            .unwrap_or_else(|_| serde_json::Value::String(s.clone())),
        Yaml::Boolean(b) => serde_json::Value::Bool(*b),
        Yaml::Null => serde_json::Value::Null,
        Yaml::Array(items) => serde_json::Value::Array(items.iter().map(yaml_to_json).collect()),
        Yaml::Hash(hash) => serde_json::Value::Object(
            hash.iter()
                .map(|(key, value)| {
                    let key = match key {
                        Yaml::String(s) => s.clone(),
                        other => format!("{other:?}"),
                    };
                    (key, yaml_to_json(value))
                })
                .collect(),
        ),
        _ => serde_json::Value::Null,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("QMD parse failed: {0:?}")]
    QmdParse(Vec<String>),
    #[error("invalid dashboard frontmatter: {0}")]
    Frontmatter(#[from] serde_json::Error),
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid YAML in {path}: {message}")]
    Yaml { path: PathBuf, message: String },
    #[error("invalid declaration {field:?} in {path}: {message}")]
    InvalidDeclaration {
        field: String,
        path: PathBuf,
        message: String,
    },
    #[error("invalid component at {path}: {message}")]
    InvalidComponent { path: String, message: String },
}

/// Parse a QMD string into a [`Dashboard`]. Paths in frontmatter are resolved
/// relative to the current working directory.
pub fn parse_dashboard(source: &str) -> Result<Dashboard, AdapterError> {
    parse_dashboard_with_base(source, Path::new("."))
}

/// Parse a QMD file, resolving path-valued frontmatter declarations
/// (`sources`, `semantic`, `models`, `params`, `selections`, ...) relative to
/// the file's directory.
pub fn parse_dashboard_file(path: &Path) -> Result<Dashboard, AdapterError> {
    let source = fs::read_to_string(path).map_err(|source| AdapterError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    parse_dashboard_with_base(&source, base_dir)
}

/// Parse a QMD string, resolving multi-file declarations relative to
/// `base_dir`.
/// Literal `{`/`}` in YAML bodies of the new component divs (flow mappings
/// such as `- {metric: visits, label: Visits}` or `action: {type: ...}`) are
/// rejected by the Q2 markdown parser, which reserves braces for attribute
/// syntax. Mask them with same-length ASCII bytes before parsing; component
/// YAML is read back from the original source spans, so offsets stay aligned.
fn mask_component_yaml_braces(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut in_component_body = 0usize;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with(":::") && trimmed != ":::" {
            let is_component = trimmed
                .find('{')
                .and_then(|brace| {
                    trimmed[brace + 1..]
                        .split(|ch: char| ch.is_whitespace() || ch == '}')
                        .find(|token| token.starts_with('.'))
                })
                .is_some_and(|token| {
                    matches!(
                        token.trim_start_matches('.'),
                        "gauge" | "funnel" | "pivot" | "image" | "button"
                    )
                });
            if is_component {
                in_component_body += 1;
            }
            out.push_str(line);
            continue;
        }
        if trimmed == ":::" {
            if in_component_body > 0 {
                in_component_body -= 1;
            }
            out.push_str(line);
            continue;
        }
        if in_component_body > 0 {
            for ch in line.chars() {
                match ch {
                    '{' | '}' | '$' => out.push('x'),
                    other => out.push(other),
                }
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

pub fn parse_dashboard_with_base(source: &str, base_dir: &Path) -> Result<Dashboard, AdapterError> {
    let masked = mask_component_yaml_braces(source);
    let (pandoc, context) = qmd_to_pandoc(masked.as_bytes()).map_err(AdapterError::QmdParse)?;
    let source_context = &context.source_context;
    let mut source_spans = std::collections::BTreeMap::new();
    collect_config_spans(&pandoc.meta, "", source_context, &mut source_spans);
    let meta_json = resolve_frontmatter_meta(config_value_to_plain_json(&pandoc.meta), base_dir)?;
    let mut frontmatter: Frontmatter = serde_json::from_value(meta_json)?;
    let layout =
        parse_layout_with_spans(&pandoc.blocks, source, source_context, &mut source_spans)?;
    frontmatter.source_spans = source_spans;
    Ok(Dashboard {
        frontmatter,
        layout,
    })
}

/// Convert a q2/pampa `SourceInfo` into line/column + byte-offset spans.
fn source_span(info: &SourceInfo, context: &SourceContext) -> Option<SourceSpan> {
    let length = info.length();
    let start = info.map_offset(0, context)?;
    let end = info.map_offset(length, context)?;
    Some(SourceSpan {
        file_id: start.file_id.0,
        start_line: start.location.row as u32,
        start_column: start.location.column as u32,
        end_line: end.location.row as u32,
        end_column: end.location.column as u32,
        start_offset: start.location.offset,
        end_offset: end.location.offset,
    })
}

fn record_span(
    spans: &mut std::collections::BTreeMap<String, SourceSpan>,
    info: &SourceInfo,
    path: &str,
    context: &SourceContext,
) {
    if let Some(span) = source_span(info, context) {
        spans.insert(path.to_string(), span);
    }
}

fn collect_config_spans(
    value: &ConfigValue,
    prefix: &str,
    context: &SourceContext,
    spans: &mut std::collections::BTreeMap<String, SourceSpan>,
) {
    if !prefix.is_empty() {
        record_span(spans, &value.source_info, prefix, context);
    }
    match &value.value {
        ConfigValueKind::Map(entries) => {
            for entry in entries {
                let path = if prefix.is_empty() {
                    entry.key.clone()
                } else {
                    format!("{prefix}.{}", entry.key)
                };
                collect_config_spans(&entry.value, &path, context, spans);
            }
        }
        ConfigValueKind::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let path = format!("{prefix}[{index}]");
                collect_config_spans(item, &path, context, spans);
            }
        }
        _ => {}
    }
}

fn resolve_path(base_dir: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        base_dir.join(path)
    }
}

fn read_yaml(path: &Path) -> Result<Value, AdapterError> {
    let text = fs::read_to_string(path).map_err(|source| AdapterError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_yaml::from_str::<Value>(&text).map_err(|err| AdapterError::Yaml {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

fn require_mapping(
    value: Value,
    field: &str,
    path: &Path,
) -> Result<Map<String, Value>, AdapterError> {
    match value {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        _ => Err(AdapterError::InvalidDeclaration {
            field: field.to_string(),
            path: path.to_path_buf(),
            message: "expected a YAML mapping".to_string(),
        }),
    }
}

fn resolve_frontmatter_meta(mut meta: Value, base_dir: &Path) -> Result<Value, AdapterError> {
    if meta.is_null() {
        meta = Value::Object(Map::new());
    }
    let Value::Object(obj) = &mut meta else {
        return Ok(meta);
    };

    for field in ["sources", "params", "selections", "dimensions", "metrics"] {
        let Some(Value::String(raw)) = obj.get(field).cloned() else {
            continue;
        };
        let path = resolve_path(base_dir, &raw);
        let loaded = read_yaml(&path)?;
        let map = require_mapping(loaded, field, &path)?;
        obj.insert(field.to_string(), Value::Object(map));
    }

    if let Some(Value::String(raw)) = obj.remove("semantic") {
        let path = resolve_path(base_dir, &raw);
        let loaded = read_yaml(&path)?;
        let mut semantic = require_mapping(loaded, "semantic", &path)?;
        for field in [
            "sources",
            "dimensions",
            "params",
            "selections",
            "models",
            "metrics",
        ] {
            let Some(section) = semantic.remove(field) else {
                continue;
            };
            let section_map = require_mapping(section, field, &path)?;
            match obj.get_mut(field) {
                Some(Value::Object(existing)) => {
                    for (key, value) in section_map {
                        existing.entry(key).or_insert(value);
                    }
                }
                Some(_) => {
                    return Err(AdapterError::InvalidDeclaration {
                        field: field.to_string(),
                        path: path.clone(),
                        message: "inline declaration conflicts with semantic file mapping"
                            .to_string(),
                    });
                }
                None => {
                    obj.insert(field.to_string(), Value::Object(section_map));
                }
            }
        }
        if let Some(key) = semantic.keys().next() {
            return Err(AdapterError::InvalidDeclaration {
                field: key.clone(),
                path,
                message: "unsupported key in semantic file".to_string(),
            });
        }
    }

    if let Some(Value::String(raw)) = obj.get("models").cloned() {
        let path = resolve_path(base_dir, &raw);
        let models = if path.is_dir() {
            load_models_dir(&path)?
        } else {
            load_models_file(&path)?
        };
        obj.insert("models".to_string(), Value::Object(models));
    }

    Ok(meta)
}

fn load_models_file(path: &Path) -> Result<Map<String, Value>, AdapterError> {
    let loaded = read_yaml(path)?;
    let map = require_mapping(loaded, "models", path)?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut out = Map::new();
    for (name, value) in map {
        match value {
            Value::String(sql_ref) => {
                let sql_path = resolve_path(base_dir, &sql_ref);
                let sql = fs::read_to_string(&sql_path).map_err(|source| AdapterError::Io {
                    path: sql_path,
                    source,
                })?;
                let mut model = Map::new();
                model.insert("sql".to_string(), Value::String(sql));
                out.insert(name, Value::Object(model));
            }
            Value::Object(model) => {
                out.insert(name, Value::Object(model));
            }
            other => {
                return Err(AdapterError::InvalidDeclaration {
                    field: format!("models.{name}"),
                    path: path.to_path_buf(),
                    message: format!("expected a SQL file path or a model mapping, got {other}"),
                });
            }
        }
    }
    Ok(out)
}

fn load_models_dir(dir: &Path) -> Result<Map<String, Value>, AdapterError> {
    let entries = fs::read_dir(dir).map_err(|source| AdapterError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut sql_files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| AdapterError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("sql") {
            sql_files.push(path);
        }
    }
    sql_files.sort();

    let mut out = Map::new();
    for sql_path in sql_files {
        let name = sql_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| AdapterError::InvalidDeclaration {
                field: "models".to_string(),
                path: sql_path.clone(),
                message: "model filename is not valid UTF-8".to_string(),
            })?
            .to_string();
        let sql = fs::read_to_string(&sql_path).map_err(|source| AdapterError::Io {
            path: sql_path.clone(),
            source,
        })?;
        let mut model = Map::new();
        model.insert("sql".to_string(), Value::String(sql));

        let sidecar = dir.join(format!("{name}.model.yml"));
        if sidecar.is_file() {
            let meta = read_yaml(&sidecar)?;
            let meta_map = require_mapping(meta, "models", &sidecar)?;
            for (key, value) in meta_map {
                if key != "sql" {
                    model.insert(key, value);
                }
            }
        }
        out.insert(name, Value::Object(model));
    }
    Ok(out)
}

/// Parse a block list into a section tree, recording source spans for the
/// same layout paths used by semantic diagnostics.
fn parse_layout_with_spans(
    blocks: &[Block],
    source: &str,
    context: &SourceContext,
    spans: &mut std::collections::BTreeMap<String, SourceSpan>,
) -> Result<Vec<LayoutNode>, AdapterError> {
    let mut index = 0;
    parse_until(blocks, &mut index, 0, "layout", source, context, spans)
}

fn parse_until(
    blocks: &[Block],
    index: &mut usize,
    parent_level: u8,
    prefix: &str,
    source: &str,
    context: &SourceContext,
    spans: &mut std::collections::BTreeMap<String, SourceSpan>,
) -> Result<Vec<LayoutNode>, AdapterError> {
    let mut nodes = Vec::new();
    while *index < blocks.len() {
        match &blocks[*index] {
            Block::Header(header) => {
                let level = header.level as u8;
                if level <= parent_level {
                    break;
                }
                let title = inlines_to_plain_text(&header.content).trim().to_string();
                let classes = header.attr.1.clone();
                let attrs = attrs_to_map(&header.attr.2);
                let section_index = nodes.len();
                let path = format!("{prefix}[{section_index}]");
                record_span(spans, &header.source_info, &path, context);
                *index += 1;
                let children = parse_until(
                    blocks,
                    index,
                    level,
                    &format!("{path}.children"),
                    source,
                    context,
                    spans,
                )?;
                nodes.push(LayoutNode::Section(SectionNode {
                    level,
                    title,
                    classes,
                    attrs,
                    children,
                }));
            }
            block => {
                let path = format!("{prefix}[{}]", nodes.len());
                let mut parsed = parse_block(block, &path, source, context, spans)?;
                nodes.append(&mut parsed);
                *index += 1;
            }
        }
    }
    Ok(nodes)
}

fn attrs_to_map(attrs: &hashlink::LinkedHashMap<String, String>) -> StringMap {
    attrs
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Extract leading Quarto chunk options (`#| key: value`) from a code block.
///
/// The raw `pampa` reader leaves them in the code text; we strip them so the
/// executable query/code stays clean and expose them as block attributes.
fn parse_chunk_options(text: &str) -> (String, StringMap) {
    let mut options = StringMap::new();
    let mut body_lines = Vec::new();
    let mut in_header = true;

    for line in text.lines() {
        if in_header {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("#|") {
                if let Some((key, value)) = rest.split_once(':') {
                    let key = key.trim();
                    let value = value.trim().trim_matches('"').trim_matches('\'');
                    if !key.is_empty() {
                        options.insert(key.to_string(), value.to_string());
                    }
                }
                continue;
            }
            if trimmed.is_empty() {
                continue;
            }
            in_header = false;
        }
        body_lines.push(line);
    }

    (body_lines.join("\n"), options)
}

fn non_empty_id(id: &str) -> Option<String> {
    (!id.is_empty()).then(|| id.to_string())
}

fn has_class(classes: &[String], class: &str) -> bool {
    classes.iter().any(|candidate| candidate == class)
}

#[derive(Debug, Default, Deserialize)]
struct GaugeBody {
    #[serde(default)]
    thresholds: Vec<dash_ir::GaugeThreshold>,
}

#[derive(Debug, Default, Deserialize)]
struct FunnelBody {
    #[serde(default)]
    stages: Vec<dash_ir::FunnelStage>,
}

#[derive(Debug, Default, Deserialize)]
struct ImageBody {
    #[serde(default)]
    areas: Vec<dash_ir::ImageArea>,
    #[serde(default)]
    areas_model: Option<String>,
    #[serde(default)]
    area_shape: Option<dash_ir::AreaShape>,
}

#[derive(Debug, Default, Deserialize)]
struct ButtonBody {
    #[serde(default)]
    action: Option<dash_ir::ComponentAction>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    style: Option<String>,
}

fn attr_f64(attrs: &StringMap, key: &str) -> Option<f64> {
    attrs
        .get(key)
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn raw_div_body(source: &str, info: &SourceInfo, context: &SourceContext) -> String {
    let Some(span) = source_span(info, context) else {
        return String::new();
    };
    let Some(text) = source.get(span.start_offset..span.end_offset) else {
        return String::new();
    };
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    lines.remove(0);
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if lines.last().is_some_and(|line| line.trim() == ":::") {
        lines.pop();
    }
    lines.join("\n")
}

fn parse_yaml_body<T: for<'de> Deserialize<'de> + Default>(
    div: &quarto_pandoc_types::Div,
    source: &str,
    context: &SourceContext,
    path: &str,
) -> Result<T, AdapterError> {
    let body = raw_div_body(source, &div.source_info, context);
    if body.trim().is_empty() {
        return Ok(T::default());
    }
    serde_yaml::from_str::<T>(&body).map_err(|error| AdapterError::InvalidComponent {
        path: path.to_string(),
        message: format!("invalid YAML body: {error}"),
    })
}

fn parse_block(
    block: &Block,
    path: &str,
    source: &str,
    context: &SourceContext,
    spans: &mut std::collections::BTreeMap<String, SourceSpan>,
) -> Result<Vec<LayoutNode>, AdapterError> {
    match block {
        Block::Div(div) => {
            record_span(spans, &div.source_info, path, context);
            let classes = div.attr.1.clone();
            let attrs = attrs_to_map(&div.attr.2);
            let id = non_empty_id(&div.attr.0);
            let child_prefix = format!("{path}.children");

            if has_class(&classes, "gauge") {
                let body: GaugeBody = parse_yaml_body(div, source, context, path)?;
                return Ok(vec![LayoutNode::Component(Component::Gauge(
                    dash_ir::GaugeCard {
                        id,
                        title: attrs.get("title").cloned(),
                        metric: attrs.get("metric").cloned().unwrap_or_default(),
                        min: attr_f64(&attrs, "min"),
                        max: attr_f64(&attrs, "max"),
                        target: attr_f64(&attrs, "target"),
                        thresholds: body.thresholds,
                        attrs,
                    },
                ))]);
            }

            if has_class(&classes, "funnel") {
                let body: FunnelBody = parse_yaml_body(div, source, context, path)?;
                return Ok(vec![LayoutNode::Component(Component::Funnel(
                    dash_ir::FunnelBlock {
                        id,
                        title: attrs.get("title").cloned(),
                        stages: body.stages,
                        selection_dimension: attrs
                            .get("selection_dimension")
                            .map(|value| value.trim().to_string())
                            .filter(|value| !value.is_empty()),
                        attrs,
                    },
                ))]);
            }

            if has_class(&classes, "pivot") {
                let mut body: dash_ir::PivotBlock = parse_yaml_body(div, source, context, path)?;
                body.id = id;
                body.title = attrs.get("title").cloned();
                body.attrs = attrs;
                return Ok(vec![LayoutNode::Component(Component::Pivot(body))]);
            }

            if has_class(&classes, "image") {
                let body: ImageBody = parse_yaml_body(div, source, context, path)?;
                let fit = match attrs
                    .get("fit")
                    .map(|value| value.trim().to_ascii_lowercase())
                {
                    None => dash_ir::ImageFit::Contain,
                    Some(value) if value == "cover" => dash_ir::ImageFit::Cover,
                    Some(_) => dash_ir::ImageFit::Contain,
                };
                let area_shape = match attrs
                    .get("area_shape")
                    .map(|value| value.trim().to_ascii_lowercase())
                {
                    None => body.area_shape.unwrap_or_default(),
                    Some(value) if value == "circle" => dash_ir::AreaShape::Circle,
                    Some(value) if value == "poly" => dash_ir::AreaShape::Poly,
                    Some(_) => dash_ir::AreaShape::Rect,
                };
                return Ok(vec![LayoutNode::Component(Component::Image(
                    dash_ir::ImageBlock {
                        id,
                        title: attrs.get("title").cloned(),
                        src: attrs.get("src").cloned().unwrap_or_default(),
                        alt: attrs.get("alt").cloned().unwrap_or_default(),
                        caption: attrs.get("caption").cloned(),
                        fit,
                        areas: body.areas,
                        areas_model: attrs
                            .get("areas_model")
                            .cloned()
                            .or(body.areas_model)
                            .map(|value| value.trim().to_string())
                            .filter(|value| !value.is_empty()),
                        area_shape,
                        attrs,
                    },
                ))]);
            }

            if has_class(&classes, "button") {
                let body: ButtonBody = parse_yaml_body(div, source, context, path)?;
                let label = attrs
                    .get("label")
                    .cloned()
                    .or(body.label)
                    .unwrap_or_default();
                let style_raw = attrs
                    .get("style")
                    .cloned()
                    .or(body.style)
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let style = match style_raw.as_str() {
                    "primary" => dash_ir::ButtonStyle::Primary,
                    "danger" => dash_ir::ButtonStyle::Danger,
                    _ => dash_ir::ButtonStyle::Secondary,
                };
                return Ok(vec![LayoutNode::Component(Component::Button(
                    dash_ir::ButtonBlock {
                        id,
                        label,
                        title: attrs.get("title").cloned(),
                        style,
                        action: body.action,
                        attrs,
                    },
                ))]);
            }

            if has_class(&classes, "card") {
                let title = attrs.get("title").cloned();
                let mut child_index = 0;
                let children = parse_until(
                    &div.content,
                    &mut child_index,
                    0,
                    &child_prefix,
                    source,
                    context,
                    spans,
                )?;
                return Ok(vec![LayoutNode::Card(CardNode {
                    title,
                    attrs,
                    children,
                })]);
            }

            if has_class(&classes, "kpi")
                || has_class(&classes, "valuebox")
                || has_class(&classes, "metric")
            {
                let metric = attrs.get("metric").cloned().unwrap_or_default();
                let title = attrs.get("title").cloned();
                record_span(spans, &div.source_info, &format!("{path}.metric"), context);
                return Ok(vec![LayoutNode::Component(Component::Metric(MetricCard {
                    id,
                    title,
                    metric,
                    attrs,
                }))]);
            }

            if has_class(&classes, "input") {
                let param = attrs.get("param").cloned().unwrap_or_default();
                record_span(spans, &div.source_info, &format!("{path}.param"), context);
                return Ok(vec![LayoutNode::Component(Component::Input(
                    InputControl { param, attrs },
                ))]);
            }

            let mut child_index = 0;
            let children = parse_until(
                &div.content,
                &mut child_index,
                0,
                &child_prefix,
                source,
                context,
                spans,
            )?;
            Ok(vec![LayoutNode::Group(GroupNode {
                id,
                classes,
                attrs,
                children,
            })])
        }
        Block::CodeBlock(code) => {
            record_span(spans, &code.source_info, path, context);
            let raw_language = code.attr.1.first().cloned().unwrap_or_default();
            let language = raw_language.trim_matches(['{', '}']).to_string();
            let mut attrs = attrs_to_map(&code.attr.2);
            let (text, chunk_options) = parse_chunk_options(&code.text);
            attrs.extend(chunk_options);
            let id = non_empty_id(&code.attr.0)
                .or_else(|| attrs.get("id").cloned().filter(|id| !id.is_empty()));
            let title = attrs.get("title").cloned();
            let query = text.trim().to_string();

            if language == "ggsql" || language == "gsql" {
                let upper = query.to_ascii_uppercase();
                if upper.contains("TABULATE")
                    || upper.contains("VISUALISE")
                    || upper.contains("VISUALIZE")
                {
                    record_span(spans, &code.source_info, &format!("{path}.query"), context);
                    let block = GgsqlBlock {
                        id,
                        title,
                        query,
                        attrs,
                    };
                    let component = if upper.contains("TABULATE") {
                        Component::Table(block)
                    } else {
                        Component::Plot(block)
                    };
                    return Ok(vec![LayoutNode::Component(component)]);
                }
            }

            record_span(spans, &code.source_info, &format!("{path}.code"), context);
            Ok(vec![LayoutNode::Component(Component::Code(
                dash_ir::CodeBlock {
                    language,
                    code: text.trim().to_string(),
                    attrs,
                },
            ))])
        }
        Block::Paragraph(paragraph) => Ok(text_node(
            &paragraph.content,
            path,
            &paragraph.source_info,
            context,
            spans,
        )),
        Block::Plain(plain) => Ok(text_node(
            &plain.content,
            path,
            &plain.source_info,
            context,
            spans,
        )),
        other => {
            let text = blocks_to_plain_text(std::slice::from_ref(other));
            if text.trim().is_empty() {
                Ok(vec![])
            } else {
                record_span(spans, other.source_info(), path, context);
                Ok(vec![LayoutNode::Component(Component::Text(TextBlock {
                    text,
                }))])
            }
        }
    }
}

fn text_node(
    inlines: &Inlines,
    path: &str,
    info: &SourceInfo,
    context: &SourceContext,
    spans: &mut std::collections::BTreeMap<String, SourceSpan>,
) -> Vec<LayoutNode> {
    let text = inlines_to_plain_text(inlines).trim().to_string();
    if text.is_empty() {
        vec![]
    } else {
        record_span(spans, info, path, context);
        vec![LayoutNode::Component(Component::Text(TextBlock { text }))]
    }
}

#[cfg(test)]
mod tests {
    use dash_ir::{Component, LayoutNode, ParamKind, SelectionMode};
    use pretty_assertions::assert_eq;

    use super::*;

    const SAMPLE: &str = r#"---
title: "Retail demo"
sources:
  uc:
    ggsql_uri: "databricks://token:x@host/sql/1.0/warehouses/abc?catalog=main&schema=retail"
dimensions:
  week:
    from: "date_trunc('WEEK', order_date)"
params:
  region:
    type: select
    label: "Region"
    from: "SELECT DISTINCT region FROM main.retail.fct_orders"
    default: "all"
  period:
    type: date_range
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
    mode: toggle
models:
  sales:
    sql: |
      SELECT * FROM main.retail.fct_orders
    filter_by: [region_pick]
metrics:
  revenue:
    expr: "sum(revenue)"
    format: usd
    label: "Revenue"
---

## {.sidebar}

::: {.input param="period"}
:::

::: {.input param="region"}
:::

## Row {height=16%}

::: {.kpi metric="revenue" title="Revenue"}
:::

## Row {height=46%}

### Column {width=64%}

```{ggsql}
#| id: trend
#| title: "Weekly revenue"
SELECT week_start, region, revenue FROM sales
VISUALISE week_start AS x, revenue AS y, region AS color
DRAW line
```

### Column {width=36%}

::: {.card title="Detail"}
```{ggsql}
SELECT region, category, revenue FROM sales
TABULATE region, category, revenue
```
:::
"#;

    #[test]
    fn parses_frontmatter() {
        let dash = parse_dashboard(SAMPLE).expect("parse should succeed");
        let fm = &dash.frontmatter;
        assert_eq!(fm.title.as_deref(), Some("Retail demo"));
        assert!(fm.sources.contains_key("uc"));
        assert_eq!(fm.params["region"].kind, ParamKind::Select);
        assert_eq!(fm.params["period"].kind, ParamKind::DateRange);
        assert_eq!(fm.selections["region_pick"].mode, SelectionMode::Toggle);
        assert_eq!(fm.models["sales"].filter_by, vec!["region_pick"]);
        assert!(
            fm.models["sales"].sql.contains("main.retail.fct_orders"),
            "SQL should be literal, got {:?}",
            fm.models["sales"].sql
        );
        assert_eq!(fm.metrics["revenue"].expr, "sum(revenue)");
    }

    #[test]
    fn parses_layout_tree() {
        let dash = parse_dashboard(SAMPLE).expect("parse should succeed");
        assert_eq!(
            dash.layout.len(),
            3,
            "sidebar + two rows: {:#?}",
            dash.layout
        );

        let sidebar = match &dash.layout[0] {
            LayoutNode::Section(section) => section,
            other => panic!("expected sidebar section, got {other:#?}"),
        };
        assert_eq!(sidebar.title, "");
        assert!(sidebar.classes.iter().any(|c| c == "sidebar"));
        let inputs = sidebar
            .children
            .iter()
            .filter_map(|node| match node {
                LayoutNode::Component(Component::Input(input)) => Some(input.param.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(inputs, vec!["period", "region"]);

        let kpi_row = match &dash.layout[1] {
            LayoutNode::Section(section) => section,
            other => panic!("expected KPI row, got {other:#?}"),
        };
        assert_eq!(kpi_row.level, 2);
        assert_eq!(kpi_row.attrs.get("height").map(String::as_str), Some("16%"));
        match &kpi_row.children[0] {
            LayoutNode::Component(Component::Metric(card)) => {
                assert_eq!(card.metric, "revenue");
                assert_eq!(card.title.as_deref(), Some("Revenue"));
            }
            other => panic!("expected metric card, got {other:#?}"),
        }

        let plots_row = match &dash.layout[2] {
            LayoutNode::Section(section) => section,
            other => panic!("expected plots row, got {other:#?}"),
        };
        assert_eq!(plots_row.children.len(), 2);
        let first_column = match &plots_row.children[0] {
            LayoutNode::Section(section) => section,
            other => panic!("expected first column, got {other:#?}"),
        };
        assert_eq!(first_column.level, 3);
        assert_eq!(
            first_column.attrs.get("width").map(String::as_str),
            Some("64%")
        );
        match &first_column.children[0] {
            LayoutNode::Component(Component::Plot(plot)) => {
                assert!(plot.query.contains("VISUALISE"));
                assert_eq!(plot.id.as_deref(), Some("trend"));
                assert_eq!(plot.title.as_deref(), Some("Weekly revenue"));
                assert!(!plot.query.contains("#|"));
            }
            other => panic!("expected plot, got {other:#?}"),
        }

        let second_column = match &plots_row.children[1] {
            LayoutNode::Section(section) => section,
            other => panic!("expected second column, got {other:#?}"),
        };
        let card = match &second_column.children[0] {
            LayoutNode::Card(card) => card,
            other => panic!("expected card, got {other:#?}"),
        };
        assert_eq!(card.title.as_deref(), Some("Detail"));
        match &card.children[0] {
            LayoutNode::Component(Component::Table(table)) => {
                assert!(table.query.contains("TABULATE"));
            }
            other => panic!("expected table, got {other:#?}"),
        }
    }

    #[test]
    fn parses_tabs_and_grid_placement_attributes() {
        let qmd = r#"---
title: Grid
---
::: {.sidebar}
::: {.input param="region"}
:::
:::

::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.kpi id="kpi" metric="revenue" title="Revenue" col=1 row=1 w=2 h=2}
:::
::: {.card title="Notes" col=3 row=1 w=6 h=2}
Some **markdown** notes.
:::
```{ggsql}
#| id: trend
#| title: "Trend"
#| col: 1
#| row: 3
#| w: 6
#| h: 6
SELECT week, revenue FROM sales VISUALISE week AS x, revenue AS y DRAW line
```
:::
::: {.tab id="detail" title="Detail"}
::: {.kpi metric="revenue" title="Total" col=1 row=1 w=2 h=2}
:::
:::
:::
"#;
        let dash = parse_dashboard(qmd).expect("grid dashboard parses");
        assert_eq!(dash.layout.len(), 2, "sidebar + tabs: {:#?}", dash.layout);
        let sidebar = match &dash.layout[0] {
            LayoutNode::Group(group) => group,
            other => panic!("expected sidebar group, got {other:#?}"),
        };
        assert!(sidebar.classes.iter().any(|class| class == "sidebar"));
        let tabs = match &dash.layout[1] {
            LayoutNode::Group(group) => group,
            other => panic!("expected tabs group, got {other:#?}"),
        };
        assert!(tabs.classes.iter().any(|class| class == "tabs"));
        assert_eq!(tabs.children.len(), 2);
        let overview = match &tabs.children[0] {
            LayoutNode::Group(group) => group,
            other => panic!("expected overview tab, got {other:#?}"),
        };
        assert_eq!(overview.id.as_deref(), Some("overview"));
        assert_eq!(
            overview.attrs.get("title").map(String::as_str),
            Some("Overview")
        );
        assert!(overview.classes.iter().any(|class| class == "tab"));
        assert_eq!(overview.children.len(), 3);
        match &overview.children[0] {
            LayoutNode::Component(Component::Metric(card)) => {
                assert_eq!(card.metric, "revenue");
                assert_eq!(card.attrs.get("col").map(String::as_str), Some("1"));
                assert_eq!(card.attrs.get("h").map(String::as_str), Some("2"));
            }
            other => panic!("expected kpi card, got {other:#?}"),
        }
        match &overview.children[1] {
            LayoutNode::Card(card) => {
                assert_eq!(card.title.as_deref(), Some("Notes"));
                assert_eq!(card.attrs.get("col").map(String::as_str), Some("3"));
                assert_eq!(card.attrs.get("w").map(String::as_str), Some("6"));
                assert!(card.children.iter().any(|child| matches!(
                    child,
                    LayoutNode::Component(Component::Text(text)) if text.text.contains("markdown")
                )));
            }
            other => panic!("expected markdown card, got {other:#?}"),
        }
        match &overview.children[2] {
            LayoutNode::Component(Component::Plot(block)) => {
                assert_eq!(block.id.as_deref(), Some("trend"));
                assert_eq!(block.title.as_deref(), Some("Trend"));
                for (key, value) in [("col", "1"), ("row", "3"), ("w", "6"), ("h", "6")] {
                    assert_eq!(
                        block.attrs.get(key).map(String::as_str),
                        Some(value),
                        "{key}"
                    );
                }
                assert!(!block.query.contains("#| col"));
            }
            other => panic!("expected plot block, got {other:#?}"),
        }
        let detail = match &tabs.children[1] {
            LayoutNode::Group(group) => group,
            other => panic!("expected detail tab, got {other:#?}"),
        };
        assert_eq!(detail.id.as_deref(), Some("detail"));
        assert_eq!(
            detail.attrs.get("title").map(String::as_str),
            Some("Detail")
        );
        assert_eq!(detail.children.len(), 1);
    }

    #[test]
    fn preserves_quotes_in_metadata_strings() {
        let qmd = r#"---
title: "Quotes"
params:
  region:
    type: select
    from: "SELECT 'all' AS region UNION SELECT DISTINCT region FROM fct_orders ORDER BY 1"
---
"#;
        let dashboard = parse_dashboard(qmd).expect("parse should succeed");
        assert_eq!(
            dashboard.frontmatter.params["region"].from.as_deref(),
            Some("SELECT 'all' AS region UNION SELECT DISTINCT region FROM fct_orders ORDER BY 1")
        );
    }

    #[test]
    fn parses_multi_file_retail_example() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/retail_multi/dashboard.qmd");
        let dashboard = parse_dashboard_file(&path).expect("multi-file example parses");
        assert_eq!(
            dashboard.frontmatter.title.as_deref(),
            Some("Retail (multi-file)")
        );
        assert_eq!(
            dashboard.frontmatter.sources["local"].ggsql_uri,
            "sqlite://:memory:"
        );
        assert!(dashboard.frontmatter.dimensions.contains_key("week"));
        assert!(dashboard.frontmatter.dimensions.contains_key("region"));
        assert!(dashboard.frontmatter.dimensions.contains_key("category"));
        assert_eq!(
            dashboard.frontmatter.metrics["revenue"].model.as_deref(),
            Some("sales")
        );
        let sales = &dashboard.frontmatter.models["sales"];
        assert!(sales.sql.contains("FROM fct_orders"));
        assert_eq!(sales.filter_by, vec!["region_pick", "week_brush"]);
        let execution = sales.execution.as_ref().expect("sidecar execution");
        assert_eq!(execution.ttl.as_deref(), Some("15m"));
        assert_eq!(execution.extract.as_ref().unwrap().max_rows, Some(100));
        assert_eq!(
            dashboard.frontmatter.params["region"].kind,
            ParamKind::Select
        );
        assert_eq!(
            dashboard.frontmatter.selections["region_pick"].dimensions,
            vec!["region"]
        );
        assert_eq!(
            dashboard.frontmatter.selections["week_brush"].on,
            dash_ir::SelectionGesture::Brush
        );
        assert_eq!(dashboard.layout.len(), 4);
    }

    #[test]
    fn malformed_frontmatter_is_an_error() {
        let err = parse_dashboard("---\nparams:\n  region:\n    type: not_a_param\n---\n");
        assert!(matches!(err, Err(AdapterError::Frontmatter(_))));
    }

    #[test]
    fn records_source_spans_and_builds_q2_diagnostics() {
        let qmd = r#"---
title: Spans
params:
  region:
    type: select
    choices: [North, South]
models:
  sales:
    sql: "SELECT region FROM t WHERE region = {{params.missing}}"
---
## Row

```{ggsql}
#| id: trend
SELECT * FROM {{models.sales}}
VISUALISE region AS x DRAW bar
```
"#;
        let dashboard = parse_dashboard(qmd).unwrap();
        let spans = &dashboard.frontmatter.source_spans;
        assert!(
            spans.contains_key("params.region.type"),
            "param spans: {:?}",
            spans.keys().collect::<Vec<_>>()
        );
        let query_path = "layout[0].children[0].query";
        let query_span = spans.get(query_path).unwrap_or_else(|| {
            panic!("query span missing: {:?}", spans.keys().collect::<Vec<_>>())
        });
        assert!(query_span.start_line > 10, "span: {query_span:?}");
        assert!(query_span.end_line >= query_span.start_line);

        let report = dash_semantics::validate(&dashboard);
        assert!(!report.is_valid());
        let unknown = report
            .diagnostics
            .iter()
            .find(|d| d.code == "unknown_param")
            .expect("unknown_param diagnostic");
        assert!(
            unknown.span.is_some(),
            "diagnostic should carry a span: {unknown:?}"
        );

        install_error_catalog();
        let messages = to_quarto_messages(&report, &dashboard);
        assert!(messages.iter().any(|m| m.location.is_some()));
        let lsp = to_lsp_diagnostics(&report, &dashboard);
        let lsp_unknown = lsp
            .iter()
            .find(|d| d.code == "unknown_param")
            .expect("lsp unknown_param");
        assert!(lsp_unknown.range.start.line >= 1);
        assert_eq!(lsp_unknown.source, "q2dash");
        assert!(
            lsp_unknown
                .code_description
                .as_ref()
                .is_some_and(|description| description.href.contains("docs/errors.md")),
            "catalog href: {lsp_unknown:?}"
        );
        let text = format_diagnostics(&report, &dashboard, "spans.qmd", qmd);
        assert!(text.contains("Unknown parameter"), "text: {text}");
        assert!(
            text.contains("spans.qmd"),
            "text should include file: {text}"
        );
        let json = serde_json::to_value(lsp_unknown).unwrap();
        assert!(json["range"]["start"]["line"].is_number());
        assert!(json["codeDescription"]["href"].is_string());
    }
}
