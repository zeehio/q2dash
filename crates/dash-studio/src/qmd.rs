//! QMD-first visual editing operations for the studio.
//!
//! The QMD text is the single source of truth. Frontmatter edits mutate the YAML
//! mapping and reserialize it; body edits use the adapter's source spans to
//! replace individual chart/tab blocks while leaving the rest of the Markdown
//! untouched. Every operation takes the current QMD text and returns the new
//! text, so the browser can keep undo/redo and a two-way source editor.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use dash_ir::grid::{
    GRID_COLUMNS, GridItemKind, GridPlacement, grid_item_kind, grid_layout, node_placement,
};
use dash_ir::{CardNode, Component, Dashboard, LayoutNode, StringMap, TextBlock};
use dash_q2_adapter::parse_dashboard_with_base;
use serde_yaml::{Mapping, Value as Yaml};

use crate::sources::DEFAULT_SOURCE_NAME;

/// Apply one visual editing operation to `text`.
pub fn apply_operation(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let name = op
        .get("op")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "operation is missing `op`".to_string())?;
    match name {
        "set_title" => set_title(text, op),
        "set_source" => set_source(text, op),
        "upsert_param" => upsert_param(text, root, op),
        "delete_param" => delete_param(text, root, op),
        "upsert_model" => upsert_model(text, op),
        "delete_model" => delete_model(text, op),
        "upsert_metric" => upsert_metric(text, op),
        "delete_metric" => delete_metric(text, op),
        "upsert_selection" => upsert_selection(text, op),
        "delete_selection" => delete_selection(text, op),
        "add_item" => add_item(text, root, op),
        "update_item" => update_item(text, root, op),
        "clone_item" => clone_item(text, root, op),
        "delete_item" => delete_item(text, root, op),
        "move_item" => move_item(text, root, op),
        "add_tab" => add_tab(text, root, op),
        "rename_tab" => rename_tab(text, root, op),
        "delete_tab" => delete_tab(text, root, op),
        "reorder_tab" => reorder_tab(text, root, op),
        other => Err(format!("unknown studio operation {other:?}")),
    }
}

fn parse(text: &str, root: &Path) -> Result<Dashboard, String> {
    parse_dashboard_with_base(text, root).map_err(|err| err.to_string())
}

// ---------------------------------------------------------------------------
// Frontmatter helpers
// ---------------------------------------------------------------------------

fn is_frontmatter_line(line: &str, marker: &[&str]) -> bool {
    let trimmed = line.trim_end_matches(['\r', '\n']).trim_end();
    marker.contains(&trimmed)
}

/// Byte bounds `(yaml_start, yaml_end, body_start)` for an existing frontmatter block.
fn frontmatter_bounds(text: &str) -> Result<Option<(usize, usize, usize)>, String> {
    let first_end = text.find('\n').map(|index| index + 1).unwrap_or(text.len());
    let first_line = &text[..first_end];
    if !is_frontmatter_line(first_line, &["---"]) {
        return Ok(None);
    }
    let yaml_start = first_end;
    let mut offset = yaml_start;
    for line in text[yaml_start..].split_inclusive('\n') {
        if is_frontmatter_line(line, &["---", "..."]) {
            let line_start = offset;
            let body_start = offset + line.len();
            return Ok(Some((yaml_start, line_start, body_start)));
        }
        offset += line.len();
    }
    Err("frontmatter starts with `---` but has no closing delimiter".to_string())
}

fn split_frontmatter(text: &str) -> Result<Option<(&str, &str)>, String> {
    Ok(
        frontmatter_bounds(text)?.map(|(yaml_start, yaml_end, body_start)| {
            (&text[yaml_start..yaml_end], &text[body_start..])
        }),
    )
}

fn mutate_frontmatter<F>(text: &str, mutate: F) -> Result<String, String>
where
    F: FnOnce(&mut Mapping) -> Result<(), String>,
{
    let bounds = frontmatter_bounds(text)?;
    let (existing_yaml, body) = match bounds {
        Some((yaml_start, yaml_end, body_start)) => {
            (&text[yaml_start..yaml_end], &text[body_start..])
        }
        None => ("", text),
    };
    let mut value: Yaml = if existing_yaml.trim().is_empty() {
        Yaml::Mapping(Mapping::new())
    } else {
        serde_yaml::from_str(existing_yaml)
            .map_err(|err| format!("frontmatter YAML is invalid: {err}"))?
    };
    let mapping = value
        .as_mapping_mut()
        .ok_or_else(|| "frontmatter must be a YAML mapping".to_string())?;
    mutate(mapping)?;
    let mut yaml = serde_yaml::to_string(&value)
        .map_err(|err| format!("could not serialize frontmatter: {err}"))?;
    if let Some(stripped) = yaml.strip_prefix("---\n") {
        yaml = stripped.to_string();
    }
    if !yaml.ends_with('\n') {
        yaml.push('\n');
    }
    Ok(format!("---\n{yaml}---\n{body}"))
}

fn key(name: &str) -> Yaml {
    Yaml::String(name.to_string())
}

fn json_to_yaml(value: &serde_json::Value) -> Result<Yaml, String> {
    serde_yaml::to_value(value).map_err(|err| format!("invalid value: {err}"))
}

fn non_empty_str(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn insert_opt_string(map: &mut Mapping, name: &str, value: Option<&serde_json::Value>) {
    if let Some(text) = non_empty_str(value) {
        map.insert(key(name), Yaml::String(text));
    }
}

fn insert_value(
    map: &mut Mapping,
    name: &str,
    value: Option<&serde_json::Value>,
) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    if let Some(text) = value.as_str()
        && text.trim().is_empty()
    {
        return Ok(());
    }
    if value.as_array().is_some_and(Vec::is_empty) {
        return Ok(());
    }
    map.insert(key(name), json_to_yaml(value)?);
    Ok(())
}

fn insert_string_array(
    map: &mut Mapping,
    name: &str,
    value: Option<&serde_json::Value>,
) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let Some(items) = value.as_array() else {
        return Ok(());
    };
    let strings: Vec<Yaml> = items
        .iter()
        .filter_map(|item| item.as_str())
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| Yaml::String(item.to_string()))
        .collect();
    if !strings.is_empty() {
        map.insert(key(name), Yaml::Sequence(strings));
    }
    Ok(())
}

fn object<'a>(op: &'a serde_json::Value, name: &str) -> Result<&'a serde_json::Value, String> {
    op.get(name)
        .ok_or_else(|| format!("operation is missing `{name}`"))
}

fn required_string(op: &serde_json::Value, name: &str) -> Result<String, String> {
    op.get(name)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("operation requires a non-empty `{name}`"))
}

fn set_title(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let title = op
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    mutate_frontmatter(text, |map| {
        if title.is_empty() {
            map.remove(key("title"));
        } else {
            map.insert(key("title"), Yaml::String(title.to_string()));
        }
        Ok(())
    })
}

fn set_source(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let reader = required_string(op, "ggsql_uri")?;
    let name = op
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_SOURCE_NAME)
        .to_string();
    let mut source = Mapping::new();
    source.insert(key("ggsql_uri"), Yaml::String(reader));
    insert_opt_string(&mut source, "catalog", op.get("catalog"));
    insert_opt_string(&mut source, "schema", op.get("schema"));
    mutate_frontmatter(text, |map| {
        let mut sources = Mapping::new();
        sources.insert(key(&name), Yaml::Mapping(source));
        map.insert(key("sources"), Yaml::Mapping(sources));
        Ok(())
    })
}

fn upsert_entity(text: &str, section: &str, name: &str, entity: Mapping) -> Result<String, String> {
    mutate_frontmatter(text, |map| {
        let entry = map
            .entry(key(section))
            .or_insert_with(|| Yaml::Mapping(Mapping::new()));
        let section_map = entry.as_mapping_mut().ok_or_else(|| {
            format!("frontmatter `{section}` must be a mapping to edit it in the studio")
        })?;
        section_map.insert(key(name), Yaml::Mapping(entity));
        Ok(())
    })
}

fn delete_entity(text: &str, section: &str, name: &str) -> Result<String, String> {
    mutate_frontmatter(text, |map| {
        if let Some(entry) = map.get_mut(key(section))
            && let Some(section_map) = entry.as_mapping_mut()
        {
            section_map.remove(key(name));
            if section_map.is_empty() {
                map.remove(key(section));
            }
        }
        Ok(())
    })
}

fn param_mapping(param: &serde_json::Value) -> Result<Mapping, String> {
    let kind =
        non_empty_str(param.get("type")).ok_or_else(|| "parameter type is required".to_string())?;
    let mut out = Mapping::new();
    out.insert(key("type"), Yaml::String(kind));
    insert_opt_string(&mut out, "label", param.get("label"));
    insert_value(&mut out, "default", param.get("default"))?;
    insert_opt_string(&mut out, "from", param.get("from"));
    insert_string_array(&mut out, "choices", param.get("choices"))?;
    for numeric in ["min", "max", "step"] {
        if let Some(value) = param.get(numeric).and_then(serde_json::Value::as_f64)
            && value.is_finite()
        {
            out.insert(key(numeric), json_to_yaml(&serde_json::json!(value))?);
        }
    }
    for integer in ["min_chars", "limit"] {
        if let Some(value) = param.get(integer).and_then(serde_json::Value::as_u64) {
            out.insert(key(integer), Yaml::Number(value.into()));
        }
    }
    Ok(out)
}

fn upsert_param(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    let param = object(op, "param")?;
    let mapping = param_mapping(param)?;
    let text = upsert_entity(text, "params", &name, mapping)?;
    let dashboard = parse(&text, root)?;
    if has_input_placeholder(&dashboard, &name) {
        return Ok(text);
    }
    insert_input_placeholder(&text, root, &name)
}

fn delete_param(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    let text = delete_entity(text, "params", &name)?;
    remove_input_placeholders(&text, root, &name)
}

fn upsert_model(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    let model = object(op, "model")?;
    let mut out = Mapping::new();
    let sql = model
        .get("sql")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    out.insert(key("sql"), Yaml::String(sql.to_string()));
    insert_string_array(&mut out, "filter_by", model.get("filter_by"))?;
    if let Some(execution) = model.get("execution").filter(|value| !value.is_null()) {
        out.insert(key("execution"), json_to_yaml(execution)?);
    }
    // Preserve an existing `execution` block when the visual editor does not
    // expose it.
    let text = if model.get("execution").is_some_and(|value| !value.is_null()) {
        upsert_entity(text, "models", &name, out)?
    } else {
        let existing_execution = extract_existing_yaml(text, "models", &name, "execution")?;
        if let Some(execution) = existing_execution {
            out.insert(key("execution"), execution);
        }
        upsert_entity(text, "models", &name, out)?
    };
    Ok(text)
}

fn extract_existing_yaml(
    text: &str,
    section: &str,
    name: &str,
    field: &str,
) -> Result<Option<Yaml>, String> {
    let Some((yaml, _)) = split_frontmatter(text)? else {
        return Ok(None);
    };
    let value: Yaml = match serde_yaml::from_str(yaml) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    Ok(value
        .as_mapping()
        .and_then(|map| map.get(key(section)))
        .and_then(Yaml::as_mapping)
        .and_then(|section| section.get(key(name)))
        .and_then(Yaml::as_mapping)
        .and_then(|entity| entity.get(key(field)))
        .cloned())
}

fn delete_model(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    delete_entity(text, "models", &name)
}

fn upsert_metric(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    let metric = object(op, "metric")?;
    let mut out = Mapping::new();
    insert_opt_string(&mut out, "model", metric.get("model"));
    let expr = metric
        .get("expr")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    out.insert(key("expr"), Yaml::String(expr.to_string()));
    insert_opt_string(&mut out, "format", metric.get("format"));
    insert_opt_string(&mut out, "label", metric.get("label"));
    upsert_entity(text, "metrics", &name, out)
}

fn delete_metric(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    delete_entity(text, "metrics", &name)
}

fn upsert_selection(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    let selection = object(op, "selection")?;
    let mut out = Mapping::new();
    insert_opt_string(&mut out, "from", selection.get("from"));
    let gesture = selection
        .get("on")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("click");
    out.insert(key("on"), Yaml::String(gesture.to_string()));
    insert_string_array(&mut out, "dimensions", selection.get("dimensions"))?;
    let mode = selection
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("replace");
    out.insert(key("mode"), Yaml::String(mode.to_string()));
    let self_mode = selection
        .get("self")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("keep");
    out.insert(key("self"), Yaml::String(self_mode.to_string()));
    insert_string_array(&mut out, "reset_on", selection.get("reset_on"))?;
    upsert_entity(text, "selections", &name, out)
}

fn delete_selection(text: &str, op: &serde_json::Value) -> Result<String, String> {
    let name = required_string(op, "name")?;
    delete_entity(text, "selections", &name)
}

// ---------------------------------------------------------------------------
// Body helpers
// ---------------------------------------------------------------------------

fn apply_edits(text: &str, mut edits: Vec<(Range<usize>, String)>) -> Result<String, String> {
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0.start));
    for pair in edits.windows(2) {
        if pair[1].0.end > pair[0].0.start {
            return Err("overlapping source edits".to_string());
        }
    }
    let mut out = text.to_string();
    for (range, replacement) in edits {
        if range.end > out.len() || range.start > range.end {
            return Err("source edit is outside the document".to_string());
        }
        out.replace_range(range, &replacement);
    }
    Ok(out)
}

fn node_span(dashboard: &Dashboard, path: &str, text_len: usize) -> Result<Range<usize>, String> {
    let span = dashboard
        .frontmatter
        .source_spans
        .get(path)
        .ok_or_else(|| format!("no source span recorded for {path}"))?;
    if span.file_id != 0 {
        return Err(format!(
            "{path} is declared in an external file and cannot be edited here"
        ));
    }
    if span.start_offset > span.end_offset || span.end_offset > text_len {
        return Err(format!("invalid source span for {path}"));
    }
    Ok(span.start_offset..span.end_offset)
}

fn find_node<'a>(dashboard: &'a Dashboard, path: &str) -> Option<&'a LayoutNode> {
    let rest = path.strip_prefix("layout[")?;
    let mut parts = Vec::new();
    let (first, mut rest) = rest.split_once(']')?;
    parts.push(first.parse::<usize>().ok()?);
    while !rest.is_empty() {
        let after = rest.strip_prefix(".children[")?;
        let (index, remainder) = after.split_once(']')?;
        parts.push(index.parse::<usize>().ok()?);
        rest = remainder;
    }
    let mut nodes = &dashboard.layout;
    let last = parts.len() - 1;
    for (position, index) in parts.into_iter().enumerate() {
        let node = nodes.get(index)?;
        if position == last {
            return Some(node);
        }
        nodes = match node {
            LayoutNode::Section(section) => &section.children,
            LayoutNode::Card(card) => &card.children,
            LayoutNode::Group(group) => &group.children,
            LayoutNode::Component(_) => return None,
        };
    }
    None
}

fn walk_layout<'a>(
    nodes: &'a [LayoutNode],
    prefix: &str,
    visit: &mut impl FnMut(&'a LayoutNode, String),
) {
    for (index, node) in nodes.iter().enumerate() {
        let path = format!("{prefix}[{index}]");
        visit(node, path.clone());
        match node {
            LayoutNode::Section(section) => {
                walk_layout(&section.children, &format!("{path}.children"), visit)
            }
            LayoutNode::Card(card) => {
                walk_layout(&card.children, &format!("{path}.children"), visit)
            }
            LayoutNode::Group(group) => {
                walk_layout(&group.children, &format!("{path}.children"), visit)
            }
            LayoutNode::Component(_) => {}
        }
    }
}

fn has_input_placeholder(dashboard: &Dashboard, param: &str) -> bool {
    let mut found = false;
    walk_layout(&dashboard.layout, "layout", &mut |node, _| {
        if let LayoutNode::Component(Component::Input(input)) = node
            && input.param == param
        {
            found = true;
        }
    });
    found
}

fn remove_input_placeholders(text: &str, root: &Path, param: &str) -> Result<String, String> {
    let dashboard = parse(text, root)?;
    let mut spans = Vec::new();
    walk_layout(&dashboard.layout, "layout", &mut |node, path| {
        if let LayoutNode::Component(Component::Input(input)) = node
            && input.param == param
            && let Some(span) = dashboard.frontmatter.source_spans.get(&path)
            && span.file_id == 0
        {
            spans.push(span.start_offset..span.end_offset);
        }
    });
    let edits = spans
        .into_iter()
        .map(|range| (range, String::new()))
        .collect();
    apply_edits(text, edits)
}

fn is_sidebar_node(node: &LayoutNode) -> bool {
    match node {
        LayoutNode::Section(section) => section.classes.iter().any(|class| class == "sidebar"),
        LayoutNode::Group(group) => group.classes.iter().any(|class| class == "sidebar"),
        _ => false,
    }
}

fn quote_qmd(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn placement_attrs(placement: GridPlacement) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("col".to_string(), placement.col.to_string()),
        ("row".to_string(), placement.row.to_string()),
        ("w".to_string(), placement.w.to_string()),
        ("h".to_string(), placement.h.to_string()),
    ])
}

fn set_placement_attrs(attrs: &mut StringMap, placement: GridPlacement) {
    for (key, value) in placement_attrs(placement) {
        attrs.insert(key, value);
    }
}

fn set_optional_attr(attrs: &mut StringMap, name: &str, value: Option<&str>) {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            attrs.insert(name.to_string(), value.to_string());
        }
        None => {
            attrs.remove(name);
        }
    }
}

fn div_opening(classes: &[&str], id: Option<&str>, attrs: &StringMap) -> String {
    let mut tokens: Vec<String> = classes.iter().map(|class| format!(".{class}")).collect();
    if let Some(id) = id.map(str::trim).filter(|id| !id.is_empty()) {
        tokens.push(format!("id={}", quote_qmd(id)));
    }
    for (key, value) in attrs {
        if key == "id" {
            continue;
        }
        if matches!(key.as_str(), "col" | "row" | "w" | "h") && value.trim().parse::<u32>().is_ok()
        {
            tokens.push(format!("{key}={}", value.trim()));
        } else {
            tokens.push(format!("{key}={}", quote_qmd(value)));
        }
    }
    format!("::: {{{}}}", tokens.join(" "))
}

fn rewrite_div_opening(block: &str, opening: &str) -> Result<String, String> {
    let first_end = block.find('\n');
    let first_line = match first_end {
        Some(index) => &block[..index],
        None => block,
    };
    if !first_line.trim_start().starts_with(":::") {
        return Err("expected a fenced div block".to_string());
    }
    match first_end {
        Some(index) => Ok(format!("{opening}\n{}", &block[index + 1..])),
        None => Ok(format!("{opening}\n")),
    }
}

fn chunk_option_value(key: &str, value: &str) -> String {
    if matches!(key, "col" | "row" | "w" | "h") && value.trim().parse::<u32>().is_ok() {
        value.trim().to_string()
    } else if value.contains('"') && !value.contains('\'') {
        format!("'{value}'")
    } else {
        quote_qmd(value)
    }
}

fn ggsql_block(id: Option<&str>, title: Option<&str>, query: &str, attrs: &StringMap) -> String {
    let mut options: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in attrs {
        if key == "id" || key == "title" {
            continue;
        }
        options.insert(key.clone(), value.clone());
    }
    let mut out = String::from("```{ggsql}\n");
    if let Some(id) = id.map(str::trim).filter(|id| !id.is_empty()) {
        out.push_str(&format!("#| id: {}\n", chunk_option_value("id", id)));
    }
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        out.push_str(&format!(
            "#| title: {}\n",
            chunk_option_value("title", title)
        ));
    }
    for (key, value) in options {
        out.push_str(&format!("#| {key}: {}\n", chunk_option_value(&key, &value)));
    }
    out.push_str(query.trim());
    out.push_str("\n```\n");
    out
}

fn canonical_card(card: &CardNode, markdown_override: Option<&str>) -> String {
    let opening = div_opening(&["card"], None, &card.attrs);
    if let Some(markdown) = markdown_override {
        return format!("{opening}\n\n{}\n:::\n", markdown.trim());
    }
    let body = card
        .children
        .iter()
        .filter_map(|child| match child {
            LayoutNode::Component(Component::Text(text)) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    format!("{opening}\n\n{}\n:::\n", body.trim())
}

fn canonical_metric(card: &dash_ir::MetricCard) -> String {
    let opening = div_opening(&["kpi"], card.id.as_deref(), &card.attrs);
    format!("{opening}\n:::\n")
}

fn new_component_block(
    classes: &[&str],
    id: Option<&str>,
    attrs: &StringMap,
    body: Option<serde_json::Value>,
) -> String {
    let opening = div_opening(classes, id, attrs);
    let Some(value) = body else {
        return format!("{opening}\n:::\n");
    };
    let yaml = serde_yaml::to_string(&value).unwrap_or_default();
    let yaml = yaml.trim_start_matches("---\n").trim_end();
    if yaml.trim().is_empty() || yaml.trim() == "{}" {
        format!("{opening}\n:::\n")
    } else {
        format!("{opening}\n{yaml}\n:::\n")
    }
}

fn pivot_totals_name(totals: dash_ir::PivotTotals) -> &'static str {
    match totals {
        dash_ir::PivotTotals::None => "none",
        dash_ir::PivotTotals::Rows => "rows",
        dash_ir::PivotTotals::Columns => "columns",
        dash_ir::PivotTotals::Both => "both",
    }
}

fn new_component_source(component: &Component) -> Option<String> {
    match component {
        Component::Gauge(card) => {
            let body = if card.thresholds.is_empty() {
                None
            } else {
                Some(serde_json::json!({
                    "thresholds": card.thresholds.iter().map(|t| serde_json::json!({"to": t.to, "color": t.color})).collect::<Vec<_>>()
                }))
            };
            Some(new_component_block(
                &["gauge"],
                card.id.as_deref(),
                &card.attrs,
                body,
            ))
        }
        Component::Funnel(block) => {
            let stages: Vec<serde_json::Value> = block
                .stages
                .iter()
                .map(|stage| {
                    let mut item = serde_json::Map::new();
                    item.insert("metric".into(), serde_json::json!(stage.metric));
                    if let Some(label) = &stage.label {
                        item.insert("label".into(), serde_json::json!(label));
                    }
                    if let Some(value) = &stage.value {
                        item.insert("value".into(), value.clone());
                    }
                    serde_json::Value::Object(item)
                })
                .collect();
            Some(new_component_block(
                &["funnel"],
                block.id.as_deref(),
                &block.attrs,
                Some(serde_json::json!({ "stages": stages })),
            ))
        }
        Component::Pivot(block) => {
            let values: Vec<serde_json::Value> = block
                .values
                .iter()
                .map(|value| {
                    let mut item = serde_json::Map::new();
                    item.insert("column".into(), serde_json::json!(value.column));
                    item.insert(
                        "agg".into(),
                        serde_json::to_value(value.agg).unwrap_or(serde_json::Value::Null),
                    );
                    if let Some(label) = &value.label {
                        item.insert("label".into(), serde_json::json!(label));
                    }
                    if let Some(format) = &value.format {
                        item.insert("format".into(), serde_json::json!(format));
                    }
                    if let Some(separator) = &value.separator {
                        item.insert("separator".into(), serde_json::json!(separator));
                    }
                    if value.distinct {
                        item.insert("distinct".into(), serde_json::json!(true));
                    }
                    let order =
                        serde_json::to_value(value.order).unwrap_or(serde_json::Value::Null);
                    if order != serde_json::json!("asc") {
                        item.insert("order".into(), order);
                    }
                    serde_json::Value::Object(item)
                })
                .collect();
            let body = serde_json::json!({
                "model": block.model,
                "rows": block.rows,
                "columns": block.columns,
                "values": values,
                "totals": pivot_totals_name(block.totals),
                "subtotals": block.subtotals,
                "page_size": block.page_size,
            });
            Some(new_component_block(
                &["pivot"],
                block.id.as_deref(),
                &block.attrs,
                Some(body),
            ))
        }
        Component::Image(block) => {
            let mut body = serde_json::Map::new();
            if !block.areas.is_empty() {
                body.insert(
                    "areas".into(),
                    serde_json::to_value(&block.areas).unwrap_or(serde_json::Value::Null),
                );
            }
            if let Some(model) = &block.areas_model {
                body.insert("areas_model".into(), serde_json::json!(model));
            }
            if block.area_shape != dash_ir::AreaShape::Rect {
                body.insert(
                    "area_shape".into(),
                    serde_json::to_value(block.area_shape).unwrap_or(serde_json::Value::Null),
                );
            }
            let body = if body.is_empty() {
                None
            } else {
                Some(serde_json::Value::Object(body))
            };
            Some(new_component_block(
                &["image"],
                block.id.as_deref(),
                &block.attrs,
                body,
            ))
        }
        Component::Button(block) => {
            let body = block
                .action
                .as_ref()
                .map(|action| serde_json::json!({ "action": action }));
            Some(new_component_block(
                &["button"],
                block.id.as_deref(),
                &block.attrs,
                body,
            ))
        }
        _ => None,
    }
}

fn canonical_block(node: &LayoutNode) -> Result<String, String> {
    match node {
        LayoutNode::Card(card) => Ok(canonical_card(card, None)),
        LayoutNode::Component(Component::Metric(card)) => Ok(canonical_metric(card)),
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => Ok(ggsql_block(
            block.id.as_deref(),
            block.title.as_deref(),
            &block.query,
            &block.attrs,
        )),
        LayoutNode::Component(
            Component::Gauge(_)
            | Component::Funnel(_)
            | Component::Pivot(_)
            | Component::Image(_)
            | Component::Button(_),
        ) => match node {
            LayoutNode::Component(component) => new_component_source(component)
                .ok_or_else(|| "node cannot be serialized as a grid item".to_string()),
            _ => unreachable!(),
        },
        LayoutNode::Component(Component::Code(block)) => {
            let mut out = format!("```{{{}}}\n", block.language);
            for (key, value) in &block.attrs {
                out.push_str(&format!("#| {key}: {}\n", chunk_option_value(key, value)));
            }
            out.push_str(block.code.trim());
            out.push_str("\n```\n");
            Ok(out)
        }
        _ => Err("node cannot be serialized as a grid item".to_string()),
    }
}

fn serialize_open_only(original: &str, opening: &str) -> Result<String, String> {
    rewrite_div_opening(original, opening)
}

/// Rewrite only the opening line of a div/code item so unrelated formatting
/// and comments inside the block survive placement/title edits.
fn rewrite_node_preserving_body(original: &str, node: &LayoutNode) -> Result<String, String> {
    match node {
        LayoutNode::Card(card) => {
            let opening = div_opening(&["card"], None, &card.attrs);
            serialize_open_only(original, &opening)
        }
        LayoutNode::Component(Component::Metric(card)) => {
            let opening = div_opening(&["kpi"], card.id.as_deref(), &card.attrs);
            serialize_open_only(original, &opening)
        }
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => Ok(ggsql_block(
            block.id.as_deref(),
            block.title.as_deref(),
            &block.query,
            &block.attrs,
        )),
        LayoutNode::Component(
            Component::Gauge(_)
            | Component::Funnel(_)
            | Component::Pivot(_)
            | Component::Image(_)
            | Component::Button(_),
        ) => canonical_block(node),
        _ => canonical_block(node),
    }
}

fn read_placement(
    op: &serde_json::Value,
    existing: Option<GridPlacement>,
    kind: GridItemKind,
) -> Result<(GridPlacement, bool), String> {
    let keys = ["col", "row", "w", "h"];
    let has_any = keys.iter().any(|key| op.get(*key).is_some());
    if !has_any {
        return match existing {
            Some(placement) => Ok((placement, false)),
            None => {
                let (w, h) = kind.default_size();
                Ok((
                    GridPlacement {
                        col: 1,
                        row: 1,
                        w,
                        h,
                    },
                    false,
                ))
            }
        };
    }
    let base = existing.unwrap_or_else(|| {
        let (w, h) = kind.default_size();
        GridPlacement {
            col: 1,
            row: 1,
            w,
            h,
        }
    });
    let read = |name: &str, fallback: u32| -> Result<u32, String> {
        match op.get(name) {
            None => Ok(fallback),
            Some(value) => value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value >= 1)
                .ok_or_else(|| format!("grid attribute `{name}` must be a positive integer")),
        }
    };
    let placement = GridPlacement {
        col: read("col", base.col)?,
        row: read("row", base.row)?,
        w: read("w", base.w)?,
        h: read("h", base.h)?,
    };
    let mut attrs = StringMap::new();
    set_placement_attrs(&mut attrs, placement);
    GridPlacement::from_attrs(&attrs)?;
    Ok((placement, true))
}

fn resolve_push_down(
    moved_path: Option<&str>,
    moved: GridPlacement,
    others: &[(String, GridPlacement)],
) -> BTreeMap<String, GridPlacement> {
    let mut placed = vec![moved];
    let mut resolved = BTreeMap::new();
    let mut sorted = others.to_vec();
    sorted.sort_by(|left, right| {
        (left.1.row, left.1.col, &left.0).cmp(&(right.1.row, right.1.col, &right.0))
    });
    for (path, mut placement) in sorted {
        if Some(path.as_str()) == moved_path {
            continue;
        }
        loop {
            let next_row = placed
                .iter()
                .filter(|other| placement.overlaps(other))
                .map(|other| other.row + other.h)
                .max();
            match next_row {
                Some(row) => placement.row = row,
                None => break,
            }
        }
        placed.push(placement);
        resolved.insert(path, placement);
    }
    resolved
}

fn apply_placement_edits(
    text: &str,
    dashboard: &Dashboard,
    tab_items: &[dash_ir::grid::GridItemRef<'_>],
    resolved: &BTreeMap<String, GridPlacement>,
) -> Result<String, String> {
    let mut edits = Vec::new();
    for item in tab_items {
        let Some(new_placement) = resolved.get(&item.path) else {
            continue;
        };
        let old_placement = node_placement(item.node).ok().flatten();
        if old_placement == Some(*new_placement) {
            continue;
        }
        let range = node_span(dashboard, &item.path, text.len())?;
        let original = &text[range.clone()];
        let mut updated = item.node.clone();
        match &mut updated {
            LayoutNode::Card(card) => set_placement_attrs(&mut card.attrs, *new_placement),
            LayoutNode::Component(Component::Metric(card)) => {
                set_placement_attrs(&mut card.attrs, *new_placement)
            }
            LayoutNode::Component(Component::Plot(block))
            | LayoutNode::Component(Component::Table(block)) => {
                set_placement_attrs(&mut block.attrs, *new_placement)
            }
            LayoutNode::Component(Component::Code(block)) => {
                set_placement_attrs(&mut block.attrs, *new_placement)
            }
            LayoutNode::Component(Component::Gauge(card)) => {
                set_placement_attrs(&mut card.attrs, *new_placement)
            }
            LayoutNode::Component(Component::Funnel(block)) => {
                set_placement_attrs(&mut block.attrs, *new_placement)
            }
            LayoutNode::Component(Component::Pivot(block)) => {
                set_placement_attrs(&mut block.attrs, *new_placement)
            }
            LayoutNode::Component(Component::Image(block)) => {
                set_placement_attrs(&mut block.attrs, *new_placement)
            }
            LayoutNode::Component(Component::Button(block)) => {
                set_placement_attrs(&mut block.attrs, *new_placement)
            }
            _ => continue,
        }
        let replacement = rewrite_node_preserving_body(original, &updated)?;
        edits.push((range, replacement));
    }
    apply_edits(text, edits)
}

fn set_node_fields(
    node: &mut LayoutNode,
    op: &serde_json::Value,
) -> Result<Option<String>, String> {
    let has = |name: &str| op.get(name).is_some();
    let string_field = |name: &str| {
        op.get(name)
            .and_then(serde_json::Value::as_str)
            .map(|value| value.to_string())
    };
    let number_field = |name: &str| op.get(name).and_then(serde_json::Value::as_f64);
    let bool_field = |name: &str| op.get(name).and_then(serde_json::Value::as_bool);
    match node {
        LayoutNode::Card(card) => {
            if has("title") {
                card.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut card.attrs, "title", card.title.as_deref());
            }
            if has("markdown") {
                let markdown = string_field("markdown").unwrap_or_default();
                card.children = if markdown.trim().is_empty() {
                    vec![]
                } else {
                    vec![LayoutNode::Component(Component::Text(TextBlock {
                        text: markdown.clone(),
                    }))]
                };
                return Ok(Some(markdown));
            }
        }
        LayoutNode::Component(Component::Metric(card)) => {
            if has("id") {
                card.id = non_empty_str(op.get("id"));
            }
            if has("title") {
                card.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut card.attrs, "title", card.title.as_deref());
            }
            if has("metric") {
                card.metric = string_field("metric")
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                set_optional_attr(&mut card.attrs, "metric", Some(card.metric.as_str()));
            }
        }
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => {
            if has("id") {
                block.id = non_empty_str(op.get("id"));
            }
            if has("title") {
                block.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut block.attrs, "title", block.title.as_deref());
            }
            if has("query") {
                block.query = string_field("query").unwrap_or_default();
            }
        }
        LayoutNode::Component(Component::Gauge(card)) => {
            if has("id") {
                card.id = non_empty_str(op.get("id"));
            }
            if has("title") {
                card.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut card.attrs, "title", card.title.as_deref());
            }
            if has("metric") {
                card.metric = string_field("metric")
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                set_optional_attr(&mut card.attrs, "metric", Some(card.metric.as_str()));
            }
            if has("min") {
                card.min = number_field("min");
                let text = card.min.map(|value| value.to_string());
                set_optional_attr(&mut card.attrs, "min", text.as_deref());
            }
            if has("max") {
                card.max = number_field("max");
                let text = card.max.map(|value| value.to_string());
                set_optional_attr(&mut card.attrs, "max", text.as_deref());
            }
            if has("target") {
                card.target = number_field("target");
                let text = card.target.map(|value| value.to_string());
                set_optional_attr(&mut card.attrs, "target", text.as_deref());
            }
            if let Some(thresholds) = op.get("thresholds") {
                card.thresholds = serde_json::from_value(thresholds.clone())
                    .map_err(|err| format!("invalid gauge thresholds: {err}"))?;
            }
        }
        LayoutNode::Component(Component::Funnel(block)) => {
            if has("id") {
                block.id = non_empty_str(op.get("id"));
            }
            if has("title") {
                block.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut block.attrs, "title", block.title.as_deref());
            }
            if has("selection_dimension") {
                block.selection_dimension = non_empty_str(op.get("selection_dimension"));
                set_optional_attr(
                    &mut block.attrs,
                    "selection_dimension",
                    block.selection_dimension.as_deref(),
                );
            }
            if let Some(stages) = op.get("stages") {
                block.stages = serde_json::from_value(stages.clone())
                    .map_err(|err| format!("invalid funnel stages: {err}"))?;
            }
        }
        LayoutNode::Component(Component::Pivot(block)) => {
            if has("id") {
                block.id = non_empty_str(op.get("id"));
            }
            if has("title") {
                block.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut block.attrs, "title", block.title.as_deref());
            }
            if has("model") {
                block.model = string_field("model").unwrap_or_default().trim().to_string();
            }
            if let Some(rows) = op.get("rows") {
                block.rows = serde_json::from_value(rows.clone())
                    .map_err(|err| format!("invalid pivot rows: {err}"))?;
            }
            if let Some(columns) = op.get("columns") {
                block.columns = match columns {
                    serde_json::Value::String(name) => vec![name.clone()],
                    other => serde_json::from_value(other.clone())
                        .map_err(|err| format!("invalid pivot columns: {err}"))?,
                };
            }
            if let Some(values) = op.get("values") {
                block.values = serde_json::from_value(values.clone())
                    .map_err(|err| format!("invalid pivot values: {err}"))?;
            }
            if let Some(totals) = op.get("totals") {
                block.totals = serde_json::from_value(totals.clone())
                    .map_err(|err| format!("invalid pivot totals: {err}"))?;
            }
            if let Some(subtotals) = bool_field("subtotals") {
                block.subtotals = subtotals;
            }
            if has("page_size") {
                block.page_size = match op.get("page_size") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_u64()
                            .and_then(|value| u32::try_from(value).ok())
                            .ok_or_else(|| "page_size must be a positive integer".to_string())?,
                    ),
                };
            }
        }
        LayoutNode::Component(Component::Image(block)) => {
            if has("id") {
                block.id = non_empty_str(op.get("id"));
            }
            if has("title") {
                block.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut block.attrs, "title", block.title.as_deref());
            }
            if has("src") {
                block.src = string_field("src").unwrap_or_default();
                set_optional_attr(&mut block.attrs, "src", Some(block.src.as_str()));
            }
            if has("alt") {
                block.alt = string_field("alt").unwrap_or_default();
                set_optional_attr(&mut block.attrs, "alt", Some(block.alt.as_str()));
            }
            if has("caption") {
                block.caption = non_empty_str(op.get("caption"));
                set_optional_attr(&mut block.attrs, "caption", block.caption.as_deref());
            }
            if has("fit") {
                block.fit = match string_field("fit")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "cover" => dash_ir::ImageFit::Cover,
                    _ => dash_ir::ImageFit::Contain,
                };
                let fit = match block.fit {
                    dash_ir::ImageFit::Cover => "cover",
                    dash_ir::ImageFit::Contain => "contain",
                };
                set_optional_attr(&mut block.attrs, "fit", Some(fit));
            }
            if let Some(areas) = op.get("areas") {
                block.areas = serde_json::from_value(areas.clone())
                    .map_err(|err| format!("invalid image areas: {err}"))?;
            }
            if has("areas_model") {
                block.areas_model = non_empty_str(op.get("areas_model"));
                set_optional_attr(
                    &mut block.attrs,
                    "areas_model",
                    block.areas_model.as_deref(),
                );
            }
            if has("area_shape") {
                block.area_shape = match string_field("area_shape")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "circle" => dash_ir::AreaShape::Circle,
                    "poly" => dash_ir::AreaShape::Poly,
                    _ => dash_ir::AreaShape::Rect,
                };
                let shape = match block.area_shape {
                    dash_ir::AreaShape::Circle => "circle",
                    dash_ir::AreaShape::Poly => "poly",
                    dash_ir::AreaShape::Rect => "rect",
                };
                set_optional_attr(&mut block.attrs, "area_shape", Some(shape));
            }
        }
        LayoutNode::Component(Component::Button(block)) => {
            if has("id") {
                block.id = non_empty_str(op.get("id"));
            }
            if has("title") {
                block.title = non_empty_str(op.get("title"));
                set_optional_attr(&mut block.attrs, "title", block.title.as_deref());
            }
            if has("label") {
                block.label = string_field("label").unwrap_or_default();
                set_optional_attr(&mut block.attrs, "label", Some(block.label.as_str()));
            }
            if has("style") {
                block.style = match string_field("style")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "primary" => dash_ir::ButtonStyle::Primary,
                    "danger" => dash_ir::ButtonStyle::Danger,
                    _ => dash_ir::ButtonStyle::Secondary,
                };
                let style = match block.style {
                    dash_ir::ButtonStyle::Primary => "primary",
                    dash_ir::ButtonStyle::Danger => "danger",
                    dash_ir::ButtonStyle::Secondary => "secondary",
                };
                set_optional_attr(&mut block.attrs, "style", Some(style));
            }
            if let Some(action) = op.get("action") {
                block.action = Some(
                    serde_json::from_value(action.clone())
                        .map_err(|err| format!("invalid button action: {err}"))?,
                );
            }
        }
        _ => {}
    }
    Ok(None)
}

fn locate_item_tab<'a>(
    dashboard: &'a Dashboard,
    path: &str,
) -> Result<dash_ir::grid::GridTab<'a>, String> {
    let layout = grid_layout(dashboard);
    layout
        .tabs
        .into_iter()
        .find(|tab| tab.items.iter().any(|item| item.path == path))
        .ok_or_else(|| format!("grid item {path} not found"))
}

fn update_item(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let path = required_string(op, "path")?;
    let dashboard = parse(text, root)?;
    let node = find_node(&dashboard, &path)
        .cloned()
        .ok_or_else(|| format!("item {path} not found"))?;
    let tab = locate_item_tab(&dashboard, &path)?;
    let default_kind = grid_item_kind(&node);
    let existing_placement = node_placement(&node).ok().flatten();
    let (placement, _) = read_placement(op, existing_placement, default_kind)?;
    let mut updated = node.clone();
    let markdown_override = set_node_fields(&mut updated, op)?;
    match &mut updated {
        LayoutNode::Card(card) => set_placement_attrs(&mut card.attrs, placement),
        LayoutNode::Component(Component::Metric(card)) => {
            set_placement_attrs(&mut card.attrs, placement)
        }
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => {
            set_placement_attrs(&mut block.attrs, placement)
        }
        LayoutNode::Component(Component::Code(block)) => {
            set_placement_attrs(&mut block.attrs, placement)
        }
        LayoutNode::Component(Component::Gauge(card)) => {
            set_placement_attrs(&mut card.attrs, placement)
        }
        LayoutNode::Component(Component::Funnel(block)) => {
            set_placement_attrs(&mut block.attrs, placement)
        }
        LayoutNode::Component(Component::Pivot(block)) => {
            set_placement_attrs(&mut block.attrs, placement)
        }
        LayoutNode::Component(Component::Image(block)) => {
            set_placement_attrs(&mut block.attrs, placement)
        }
        LayoutNode::Component(Component::Button(block)) => {
            set_placement_attrs(&mut block.attrs, placement)
        }
        _ => return Err("this node is not a chart or Markdown grid item".to_string()),
    }
    let others: Vec<(String, GridPlacement)> = tab
        .items
        .iter()
        .filter(|item| item.path != path)
        .filter_map(|item| {
            node_placement(item.node)
                .ok()
                .flatten()
                .map(|p| (item.path.clone(), p))
        })
        .collect();
    let resolved = resolve_push_down(Some(&path), placement, &others);
    let mut edits = Vec::new();
    for item in &tab.items {
        let range = node_span(&dashboard, &item.path, text.len())?;
        let original = &text[range.clone()];
        if item.path == path {
            let replacement = if markdown_override.is_some() {
                canonical_block(&updated)?
            } else {
                rewrite_node_preserving_body(original, &updated)?
            };
            edits.push((range, replacement));
        } else if let Some(new_placement) = resolved.get(&item.path) {
            let old = node_placement(item.node).ok().flatten();
            if old == Some(*new_placement) {
                continue;
            }
            let mut moved = item.node.clone();
            match &mut moved {
                LayoutNode::Card(card) => set_placement_attrs(&mut card.attrs, *new_placement),
                LayoutNode::Component(Component::Metric(card)) => {
                    set_placement_attrs(&mut card.attrs, *new_placement)
                }
                LayoutNode::Component(Component::Plot(block))
                | LayoutNode::Component(Component::Table(block)) => {
                    set_placement_attrs(&mut block.attrs, *new_placement)
                }
                LayoutNode::Component(Component::Code(block)) => {
                    set_placement_attrs(&mut block.attrs, *new_placement)
                }
                LayoutNode::Component(Component::Gauge(card)) => {
                    set_placement_attrs(&mut card.attrs, *new_placement)
                }
                LayoutNode::Component(Component::Funnel(block)) => {
                    set_placement_attrs(&mut block.attrs, *new_placement)
                }
                LayoutNode::Component(Component::Pivot(block)) => {
                    set_placement_attrs(&mut block.attrs, *new_placement)
                }
                LayoutNode::Component(Component::Image(block)) => {
                    set_placement_attrs(&mut block.attrs, *new_placement)
                }
                LayoutNode::Component(Component::Button(block)) => {
                    set_placement_attrs(&mut block.attrs, *new_placement)
                }
                _ => continue,
            }
            let replacement = rewrite_node_preserving_body(original, &moved)?;
            edits.push((range, replacement));
        }
    }
    apply_edits(text, edits)
}

fn node_explicit_id(node: &LayoutNode) -> Option<String> {
    match node {
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => block.id.clone(),
        LayoutNode::Component(Component::Metric(card)) => card.id.clone(),
        LayoutNode::Component(Component::Gauge(card)) => card.id.clone(),
        LayoutNode::Component(Component::Funnel(block)) => block.id.clone(),
        LayoutNode::Component(Component::Pivot(block)) => block.id.clone(),
        LayoutNode::Component(Component::Image(block)) => block.id.clone(),
        LayoutNode::Component(Component::Button(block)) => block.id.clone(),
        LayoutNode::Card(_) | LayoutNode::Component(_) => None,
        _ => None,
    }
}

fn all_component_ids(dashboard: &Dashboard) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    walk_layout(&dashboard.layout, "layout", &mut |node, _| {
        if let Some(id) = node_explicit_id(node) {
            used.insert(id);
        }
    });
    used
}

fn clone_component_id(dashboard: &Dashboard, original: Option<&str>, fallback: &str) -> String {
    let used = all_component_ids(dashboard);
    let root = original
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback);
    let mut candidate = format!("{root}-copy");
    let mut index = 2;
    while used.contains(&candidate) {
        candidate = format!("{root}-copy-{index}");
        index += 1;
    }
    candidate
}

fn clone_selection_name(selections: &BTreeMap<String, dash_ir::Selection>, base: &str) -> String {
    let mut candidate = format!("{base}_copy");
    let mut index = 2;
    while selections.contains_key(&candidate) {
        candidate = format!("{base}_copy_{index}");
        index += 1;
    }
    candidate
}

fn node_display_title(node: &LayoutNode, dashboard: &Dashboard) -> Option<String> {
    match node {
        LayoutNode::Card(card) => card.title.clone(),
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => block.title.clone(),
        LayoutNode::Component(Component::Metric(card)) => card.title.clone().or_else(|| {
            dashboard
                .frontmatter
                .metrics
                .get(&card.metric)
                .and_then(|metric| metric.label.clone())
        }),
        LayoutNode::Component(Component::Gauge(card)) => card.title.clone().or_else(|| {
            dashboard
                .frontmatter
                .metrics
                .get(&card.metric)
                .and_then(|metric| metric.label.clone())
        }),
        LayoutNode::Component(Component::Funnel(block)) => block.title.clone(),
        LayoutNode::Component(Component::Pivot(block)) => block.title.clone(),
        LayoutNode::Component(Component::Image(block)) => block.title.clone(),
        LayoutNode::Component(Component::Button(block)) => block
            .title
            .clone()
            .or_else(|| (!block.label.trim().is_empty()).then(|| block.label.clone())),
        _ => None,
    }
}

fn copy_title(title: Option<String>) -> Option<String> {
    title
        .map(|value| format!("{} copy", value.trim()))
        .filter(|value| !value.trim().is_empty())
}

fn clone_item(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let path = required_string(op, "path")?;
    let dashboard = parse(text, root)?;
    let node = find_node(&dashboard, &path)
        .cloned()
        .ok_or_else(|| format!("item {path} not found"))?;
    let tab = locate_item_tab(&dashboard, &path)?;
    let kind = grid_item_kind(&node);
    let existing_placement = node_placement(&node)
        .ok()
        .flatten()
        .unwrap_or(GridPlacement {
            col: 1,
            row: 1,
            w: kind.default_size().0,
            h: kind.default_size().1,
        });
    // Default clone placement: next to the original, wrapping to a new row.
    let mut default_placement = existing_placement;
    default_placement.col = existing_placement.col + existing_placement.w;
    if default_placement.col + default_placement.w - 1 > GRID_COLUMNS {
        default_placement.col = 1;
        default_placement.row = existing_placement.row + existing_placement.h;
    }
    let (placement, _) = read_placement(op, Some(default_placement), kind)?;
    let original_id = node_explicit_id(&node);
    let new_id = match non_empty_str(op.get("id")) {
        Some(id) => {
            if all_component_ids(&dashboard).contains(&id) {
                return Err(format!("component id {id:?} already exists"));
            }
            id
        }
        None => clone_component_id(&dashboard, original_id.as_deref(), kind.css_name()),
    };
    let mut selection_map: BTreeMap<String, String> = BTreeMap::new();
    let mut new_selections: Vec<(String, dash_ir::Selection)> = Vec::new();
    if let Some(original_id) = original_id.as_deref() {
        for (name, selection) in &dashboard.frontmatter.selections {
            if selection.from != original_id {
                continue;
            }
            let mut new_name = clone_selection_name(&dashboard.frontmatter.selections, name);
            while new_selections
                .iter()
                .any(|(existing, _)| existing == &new_name)
            {
                new_name = format!("{new_name}_copy");
            }
            let mut cloned = selection.clone();
            cloned.from = new_id.clone();
            selection_map.insert(name.clone(), new_name.clone());
            new_selections.push((new_name, cloned));
        }
    }
    let title_override = if op.get("title").is_some() {
        non_empty_str(op.get("title"))
    } else {
        copy_title(node_display_title(&node, &dashboard))
    };
    let label_override = if op.get("label").is_some() {
        non_empty_str(op.get("label"))
    } else {
        None
    };
    let mut cloned_node = node.clone();
    let rename = |item: &mut LayoutNode,
                  id: &str,
                  title: Option<String>,
                  attrs: &mut StringMap,
                  label: Option<String>| {
        set_placement_attrs(attrs, placement);
        match item {
            LayoutNode::Card(card) => {
                card.title = title.clone();
                set_optional_attr(attrs, "title", title.as_deref());
            }
            LayoutNode::Component(Component::Plot(block))
            | LayoutNode::Component(Component::Table(block)) => {
                block.id = Some(id.to_string());
                block.title = title.clone();
                set_optional_attr(attrs, "title", title.as_deref());
            }
            LayoutNode::Component(Component::Metric(card)) => {
                card.id = Some(id.to_string());
                card.title = title.clone();
                set_optional_attr(attrs, "title", title.as_deref());
            }
            LayoutNode::Component(Component::Gauge(card)) => {
                card.id = Some(id.to_string());
                card.title = title.clone();
                set_optional_attr(attrs, "title", title.as_deref());
            }
            LayoutNode::Component(Component::Funnel(block)) => {
                block.id = Some(id.to_string());
                block.title = title.clone();
                set_optional_attr(attrs, "title", title.as_deref());
            }
            LayoutNode::Component(Component::Pivot(block)) => {
                block.id = Some(id.to_string());
                block.title = title.clone();
                set_optional_attr(attrs, "title", title.as_deref());
            }
            LayoutNode::Component(Component::Image(block)) => {
                block.id = Some(id.to_string());
                block.title = title.clone();
                set_optional_attr(attrs, "title", title.as_deref());
                if !selection_map.is_empty() {
                    for area in &mut block.areas {
                        if let Some(selection) = &area.selection
                            && let Some(new_name) = selection_map.get(selection)
                        {
                            area.selection = Some(new_name.clone());
                        }
                    }
                }
            }
            LayoutNode::Component(Component::Button(block)) => {
                block.id = Some(id.to_string());
                if let Some(title) = title.clone() {
                    block.title = Some(title.clone());
                    set_optional_attr(attrs, "title", Some(title.as_str()));
                }
                if let Some(label) = label {
                    block.label = label;
                }
                set_optional_attr(attrs, "label", Some(block.label.as_str()));
            }
            LayoutNode::Component(Component::Code(block)) => {
                set_placement_attrs(&mut block.attrs, placement);
            }
            _ => {}
        }
    };
    let original_label = match &node {
        LayoutNode::Component(Component::Button(block)) => {
            let base = block.label.trim();
            Some(if base.is_empty() {
                "Button copy".to_string()
            } else {
                format!("{base} copy")
            })
        }
        _ => None,
    };
    let button_label = label_override.or(original_label);
    // Apply id/title/label and placement to the cloned node and its attrs map.
    match &mut cloned_node {
        LayoutNode::Card(card) => {
            let mut attrs = card.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                None,
            );
            if let LayoutNode::Card(card) = &mut cloned_node {
                card.attrs = attrs;
            }
        }
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => {
            let mut attrs = block.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                None,
            );
            match &mut cloned_node {
                LayoutNode::Component(Component::Plot(block))
                | LayoutNode::Component(Component::Table(block)) => block.attrs = attrs,
                _ => unreachable!(),
            }
        }
        LayoutNode::Component(Component::Metric(card)) => {
            let mut attrs = card.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                None,
            );
            if let LayoutNode::Component(Component::Metric(card)) = &mut cloned_node {
                card.attrs = attrs;
            }
        }
        LayoutNode::Component(Component::Gauge(card)) => {
            let mut attrs = card.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                None,
            );
            if let LayoutNode::Component(Component::Gauge(card)) = &mut cloned_node {
                card.attrs = attrs;
            }
        }
        LayoutNode::Component(Component::Funnel(block)) => {
            let mut attrs = block.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                None,
            );
            if let LayoutNode::Component(Component::Funnel(block)) = &mut cloned_node {
                block.attrs = attrs;
            }
        }
        LayoutNode::Component(Component::Pivot(block)) => {
            let mut attrs = block.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                None,
            );
            if let LayoutNode::Component(Component::Pivot(block)) = &mut cloned_node {
                block.attrs = attrs;
            }
        }
        LayoutNode::Component(Component::Image(block)) => {
            let mut attrs = block.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                None,
            );
            if let LayoutNode::Component(Component::Image(block)) = &mut cloned_node {
                block.attrs = attrs;
            }
        }
        LayoutNode::Component(Component::Button(block)) => {
            let mut attrs = block.attrs.clone();
            rename(
                &mut cloned_node,
                &new_id,
                title_override.clone(),
                &mut attrs,
                button_label.clone(),
            );
            if let LayoutNode::Component(Component::Button(block)) = &mut cloned_node {
                block.attrs = attrs;
            }
        }
        LayoutNode::Component(Component::Code(block)) => {
            set_placement_attrs(&mut block.attrs, placement);
        }
        _ => return Err("this node cannot be cloned".to_string()),
    }
    let block = canonical_block(&cloned_node)?;
    let existing: Vec<(String, GridPlacement)> = tab
        .items
        .iter()
        .filter_map(|item| {
            node_placement(item.node)
                .ok()
                .flatten()
                .map(|p| (item.path.clone(), p))
        })
        .collect();
    let resolved = resolve_push_down(None, placement, &existing);
    let pushed = apply_placement_edits(text, &dashboard, &tab.items, &resolved)?;
    let tab_id = (grid_layout(&dashboard).explicit_tabs).then_some(tab.id.as_str());
    let text_with_body = insert_into_tab(&pushed, root, tab_id, &block)?;
    if new_selections.is_empty() {
        return Ok(text_with_body);
    }
    mutate_frontmatter(&text_with_body, |mapping| {
        let key = Yaml::String("selections".to_string());
        if !mapping.contains_key(&key) {
            mapping.insert(key.clone(), Yaml::Mapping(Mapping::new()));
        }
        let selections = mapping
            .get_mut(&key)
            .and_then(Yaml::as_mapping_mut)
            .ok_or_else(|| "frontmatter `selections` must be a mapping".to_string())?;
        for (name, selection) in &new_selections {
            let value = serde_yaml::to_value(selection)
                .map_err(|err| format!("could not serialize selection {name:?}: {err}"))?;
            selections.insert(Yaml::String(name.clone()), value);
        }
        Ok(())
    })
}

fn delete_item(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let path = required_string(op, "path")?;
    let dashboard = parse(text, root)?;
    let _ = find_node(&dashboard, &path).ok_or_else(|| format!("item {path} not found"))?;
    let range = node_span(&dashboard, &path, text.len())?;
    apply_edits(text, vec![(range, String::new())])
}

fn unique_component_id(dashboard: &Dashboard, prefix: &str) -> String {
    let mut used = BTreeSet::new();
    walk_layout(&dashboard.layout, "layout", &mut |node, _| match node {
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => {
            if let Some(id) = &block.id {
                used.insert(id.clone());
            }
        }
        LayoutNode::Component(Component::Metric(card)) => {
            if let Some(id) = &card.id {
                used.insert(id.clone());
            }
        }
        LayoutNode::Component(Component::Gauge(card)) => {
            if let Some(id) = &card.id {
                used.insert(id.clone());
            }
        }
        LayoutNode::Component(Component::Funnel(block)) => {
            if let Some(id) = &block.id {
                used.insert(id.clone());
            }
        }
        LayoutNode::Component(Component::Pivot(block)) => {
            if let Some(id) = &block.id {
                used.insert(id.clone());
            }
        }
        LayoutNode::Component(Component::Image(block)) => {
            if let Some(id) = &block.id {
                used.insert(id.clone());
            }
        }
        LayoutNode::Component(Component::Button(block)) => {
            if let Some(id) = &block.id {
                used.insert(id.clone());
            }
        }
        _ => {}
    });
    let mut index = 1;
    loop {
        let candidate = format!("{prefix}-{index}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

fn default_item_block(
    kind: &str,
    dashboard: &Dashboard,
    placement: GridPlacement,
    op: &serde_json::Value,
) -> Result<String, String> {
    let title = non_empty_str(op.get("title"));
    let attrs = placement_attrs(placement);
    match kind {
        "markdown" => {
            let mut attrs = attrs;
            let title_value = title.clone().unwrap_or_else(|| "Markdown".to_string());
            attrs.insert("title".to_string(), title_value.clone());
            let opening = div_opening(&["card"], None, &attrs);
            let body = op
                .get("markdown")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("New text.");
            Ok(format!("{opening}\n\n{}\n:::\n", body.trim()))
        }
        "kpi" => {
            let metric = op
                .get("metric")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|metric| !metric.is_empty())
                .map(str::to_string)
                .or_else(|| dashboard.frontmatter.metrics.keys().next().cloned())
                .unwrap_or_default();
            let id = non_empty_str(op.get("id"))
                .unwrap_or_else(|| unique_component_id(dashboard, "kpi"));
            let title_value = title.unwrap_or_else(|| {
                dashboard
                    .frontmatter
                    .metrics
                    .get(&metric)
                    .and_then(|metric| metric.label.clone())
                    .unwrap_or_else(|| {
                        if metric.is_empty() {
                            "KPI".to_string()
                        } else {
                            metric.clone()
                        }
                    })
            });
            let mut attrs = attrs;
            if !metric.is_empty() {
                attrs.insert("metric".to_string(), metric);
            }
            attrs.insert("title".to_string(), title_value);
            let opening = div_opening(&["kpi"], Some(&id), &attrs);
            Ok(format!("{opening}\n:::\n"))
        }
        "gauge" => {
            let metric = non_empty_str(op.get("metric"))
                .or_else(|| dashboard.frontmatter.metrics.keys().next().cloned())
                .unwrap_or_default();
            let id = non_empty_str(op.get("id"))
                .unwrap_or_else(|| unique_component_id(dashboard, "gauge"));
            let mut attrs = attrs;
            attrs.insert(
                "title".to_string(),
                title.unwrap_or_else(|| "Gauge".to_string()),
            );
            attrs.insert("metric".to_string(), metric);
            let opening = div_opening(&["gauge"], Some(&id), &attrs);
            Ok(format!("{opening}\n\n:::\n"))
        }
        "funnel" => {
            let id = non_empty_str(op.get("id"))
                .unwrap_or_else(|| unique_component_id(dashboard, "funnel"));
            let mut attrs = attrs;
            attrs.insert(
                "title".to_string(),
                title.unwrap_or_else(|| "Funnel".to_string()),
            );
            let opening = div_opening(&["funnel"], Some(&id), &attrs);
            Ok(format!("{opening}\n\nstages: []\n:::\n"))
        }
        "pivot" => {
            let id = non_empty_str(op.get("id"))
                .unwrap_or_else(|| unique_component_id(dashboard, "pivot"));
            let mut attrs = attrs;
            attrs.insert(
                "title".to_string(),
                title.unwrap_or_else(|| "Pivot".to_string()),
            );
            let opening = div_opening(&["pivot"], Some(&id), &attrs);
            let model = non_empty_str(op.get("model"))
                .or_else(|| dashboard.frontmatter.models.keys().next().cloned())
                .unwrap_or_default();
            Ok(format!(
                "{opening}\n\nmodel: {}\nrows: []\ncolumns: []\nvalues: []\n:::\n",
                quote_qmd(&model)
            ))
        }
        "image" => {
            let id = non_empty_str(op.get("id"))
                .unwrap_or_else(|| unique_component_id(dashboard, "image"));
            let mut attrs = attrs;
            attrs.insert(
                "title".to_string(),
                title.unwrap_or_else(|| "Image".to_string()),
            );
            attrs.insert(
                "src".to_string(),
                non_empty_str(op.get("src")).unwrap_or_else(|| "image.png".to_string()),
            );
            attrs.insert(
                "alt".to_string(),
                non_empty_str(op.get("alt")).unwrap_or_else(|| "Image".to_string()),
            );
            let opening = div_opening(&["image"], Some(&id), &attrs);
            Ok(format!("{opening}\n\n:::\n"))
        }
        "button" => {
            let id = non_empty_str(op.get("id"))
                .unwrap_or_else(|| unique_component_id(dashboard, "button"));
            let mut attrs = attrs;
            attrs.insert(
                "label".to_string(),
                title.unwrap_or_else(|| "Button".to_string()),
            );
            let opening = div_opening(&["button"], Some(&id), &attrs);
            Ok(format!(
                "{opening}\n\naction: {{type: reset_selections}}\n:::\n"
            ))
        }
        "plot" | "table" => {
            let id =
                non_empty_str(op.get("id")).unwrap_or_else(|| unique_component_id(dashboard, kind));
            let title_value = title.unwrap_or_else(|| {
                if kind == "plot" {
                    "New plot".to_string()
                } else {
                    "New table".to_string()
                }
            });
            let query = non_empty_str(op.get("query")).unwrap_or_else(|| {
                if kind == "plot" {
                    "SELECT 1 AS x, 1 AS y\nVISUALISE x AS x, y AS y DRAW bar".to_string()
                } else {
                    "SELECT 1 AS x\nTABULATE x".to_string()
                }
            });
            let mut attrs = attrs;
            set_optional_attr(&mut attrs, "title", Some(&title_value));
            Ok(ggsql_block(Some(&id), Some(&title_value), &query, &attrs))
        }
        other => Err(format!("unknown palette item kind {other:?}")),
    }
}

/// Insert a snippet into the closing fence of a `:::` container block.
fn insert_before_closing_fence(
    text: &str,
    range: Range<usize>,
    snippet: &str,
) -> Result<String, String> {
    let block = &text[range.clone()];
    let mut closing = None;
    let mut offset = 0;
    for line in block.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']).trim();
        if trimmed == ":::" {
            closing = Some(offset);
        }
        offset += line.len();
    }
    let Some(closing) = closing else {
        return Err("container has no closing `:::` fence".to_string());
    };
    let insertion = format!("{}\n\n", snippet.trim_end());
    let position = range.start + closing;
    let mut out = text.to_string();
    out.insert_str(position, &insertion);
    Ok(out)
}

fn insert_into_tab(
    text: &str,
    root: &Path,
    tab_id: Option<&str>,
    snippet: &str,
) -> Result<String, String> {
    let dashboard = parse(text, root)?;
    let layout = grid_layout(&dashboard);
    if layout.explicit_tabs {
        let id = tab_id
            .map(str::to_string)
            .or_else(|| layout.tabs.first().map(|tab| tab.id.clone()))
            .ok_or_else(|| "dashboard has no tab to insert into".to_string())?;
        let tab = layout
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .ok_or_else(|| format!("unknown tab {id:?}"))?;
        let range = node_span(&dashboard, &tab.path, text.len())?;
        insert_before_closing_fence(text, range, snippet)
    } else {
        let mut out = text.to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(snippet.trim_end());
        out.push('\n');
        Ok(out)
    }
}

fn insert_input_placeholder(text: &str, root: &Path, param: &str) -> Result<String, String> {
    let snippet = format!("::: {{.input param={}}}\n:::\n", quote_qmd(param));
    let dashboard = parse(text, root)?;
    let sidebar = dashboard
        .layout
        .iter()
        .enumerate()
        .find(|(_, node)| is_sidebar_node(node))
        .map(|(index, node)| (format!("layout[{index}]"), node.clone()));
    if let Some((path, node)) = sidebar {
        let range = node_span(&dashboard, &path, text.len())?;
        match node {
            LayoutNode::Group(_) => insert_before_closing_fence(text, range, &snippet),
            LayoutNode::Section(_) => {
                let mut out = text.to_string();
                let insertion = if out.ends_with('\n') {
                    format!("{}\n", snippet.trim_end())
                } else {
                    format!("\n{}\n", snippet.trim_end())
                };
                out.insert_str(range.end, &insertion);
                Ok(out)
            }
            _ => insert_before_closing_fence(text, range, &snippet),
        }
    } else {
        let body_start = frontmatter_bounds(text)?
            .map(|(_, _, body)| body)
            .unwrap_or(0);
        let block = format!("::: {{.sidebar}}\n{}\n:::\n\n", snippet.trim_end());
        let mut out = text.to_string();
        out.insert_str(body_start, &block);
        Ok(out)
    }
}

fn add_item(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let kind = required_string(op, "kind")?;
    let item_kind = match kind.as_str() {
        "kpi" => GridItemKind::Kpi,
        "markdown" => GridItemKind::Markdown,
        "plot" => GridItemKind::Plot,
        "table" => GridItemKind::Table,
        "gauge" => GridItemKind::Gauge,
        "funnel" => GridItemKind::Funnel,
        "pivot" => GridItemKind::Pivot,
        "image" => GridItemKind::Image,
        "button" => GridItemKind::Button,
        other => return Err(format!("unknown palette item kind {other:?}")),
    };
    let dashboard = parse(text, root)?;
    let layout = grid_layout(&dashboard);
    let requested_tab = op.get("tab_id").and_then(serde_json::Value::as_str);
    let tab = if layout.explicit_tabs {
        match requested_tab {
            Some(id) => layout
                .tabs
                .iter()
                .find(|tab| tab.id == id)
                .cloned()
                .ok_or_else(|| format!("unknown tab {id:?}"))?,
            None => layout
                .tabs
                .first()
                .cloned()
                .ok_or_else(|| "dashboard has no tab".to_string())?,
        }
    } else {
        layout
            .tabs
            .first()
            .cloned()
            .ok_or_else(|| "dashboard has no grid".to_string())?
    };
    let existing: Vec<(String, GridPlacement)> = tab
        .items
        .iter()
        .filter_map(|item| {
            node_placement(item.node)
                .ok()
                .flatten()
                .map(|p| (item.path.clone(), p))
        })
        .collect();
    let has_position = ["col", "row", "w", "h"]
        .iter()
        .any(|key| op.get(*key).is_some());
    let (mut placement, _) = if has_position {
        read_placement(op, None, item_kind)?
    } else {
        let (w, h) = item_kind.default_size();
        let row = existing
            .iter()
            .map(|(_, placement)| placement.row + placement.h)
            .max()
            .unwrap_or(1);
        (GridPlacement { col: 1, row, w, h }, true)
    };
    if placement.w > GRID_COLUMNS
        || placement.col > GRID_COLUMNS
        || placement.col + placement.w - 1 > GRID_COLUMNS
    {
        // Clamp a palette drag near the right edge to fit the requested width.
        if op.get("col").is_some() && placement.w <= GRID_COLUMNS {
            placement.col = GRID_COLUMNS + 1 - placement.w;
        }
    }
    let mut attrs = StringMap::new();
    set_placement_attrs(&mut attrs, placement);
    let placement = GridPlacement::from_attrs(&attrs)?
        .ok_or_else(|| "grid placement is required".to_string())?;
    let resolved = resolve_push_down(None, placement, &existing);
    let text_with_pushes = apply_placement_edits(text, &dashboard, &tab.items, &resolved)?;
    let dashboard_after = parse(&text_with_pushes, root)?;
    let block = default_item_block(&kind, &dashboard_after, placement, op)?;
    let tab_id = layout.explicit_tabs.then_some(tab.id.as_str());
    insert_into_tab(&text_with_pushes, root, tab_id, &block)
}

fn move_item(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let path = required_string(op, "path")?;
    let target_tab_id = required_string(op, "tab_id")?;
    let dashboard = parse(text, root)?;
    let layout = grid_layout(&dashboard);
    if !layout.explicit_tabs {
        return Err("add a tab before moving charts between tabs".to_string());
    }
    let source_tab = locate_item_tab(&dashboard, &path)?;
    if source_tab.id == target_tab_id {
        return Ok(text.to_string());
    }
    if !layout.tabs.iter().any(|tab| tab.id == target_tab_id) {
        return Err(format!("unknown tab {target_tab_id:?}"));
    }
    let node = find_node(&dashboard, &path)
        .cloned()
        .ok_or_else(|| format!("item {path} not found"))?;
    let placement = node_placement(&node)
        .ok()
        .flatten()
        .ok_or_else(|| "item has no grid placement".to_string())?;
    let range = node_span(&dashboard, &path, text.len())?;
    let chunk = text[range.clone()].trim_end().to_string();
    let after_remove = apply_edits(text, vec![(range, String::new())])?;
    let target_dashboard = parse(&after_remove, root)?;
    let target_tab_after = grid_layout(&target_dashboard)
        .tabs
        .into_iter()
        .find(|tab| tab.id == target_tab_id)
        .ok_or_else(|| format!("unknown tab {target_tab_id:?}"))?;
    let existing: Vec<(String, GridPlacement)> = target_tab_after
        .items
        .iter()
        .filter_map(|item| {
            node_placement(item.node)
                .ok()
                .flatten()
                .map(|p| (item.path.clone(), p))
        })
        .collect();
    let resolved = resolve_push_down(None, placement, &existing);
    let after_pushes = apply_placement_edits(
        &after_remove,
        &target_dashboard,
        &target_tab_after.items,
        &resolved,
    )?;
    insert_into_tab(&after_pushes, root, Some(&target_tab_id), &chunk)
}

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------

fn tab_block(id: &str, title: &str, inner: &str) -> String {
    let attrs = BTreeMap::from([("title".to_string(), title.to_string())]);
    let opening = div_opening(&["tab"], Some(id), &attrs);
    if inner.trim().is_empty() {
        format!("{opening}\n:::\n")
    } else {
        format!("{opening}\n\n{}\n:::\n", inner.trim())
    }
}

fn tabs_block(tabs: &[(String, String, String)]) -> String {
    let chunks: Vec<String> = tabs
        .iter()
        .map(|(id, title, inner)| tab_block(id, title, inner).trim_end().to_string())
        .collect();
    format!("::: {{.tabs}}\n{}\n:::\n", chunks.join("\n\n"))
}

fn unique_tab_id(existing: &[String], prefix: &str) -> String {
    let used: BTreeSet<&str> = existing.iter().map(String::as_str).collect();
    let mut index = 1;
    loop {
        let candidate = format!("{prefix}-{index}");
        if !used.contains(candidate.as_str()) {
            return candidate;
        }
        index += 1;
    }
}

fn existing_tab_ids(dashboard: &Dashboard) -> Vec<String> {
    let layout = grid_layout(dashboard);
    if layout.explicit_tabs {
        layout.tabs.into_iter().map(|tab| tab.id).collect()
    } else {
        Vec::new()
    }
}

fn wrap_implicit_tabs(
    text: &str,
    dashboard: &Dashboard,
    tabs: Vec<(String, String, String)>,
) -> Result<String, String> {
    let layout = grid_layout(dashboard);
    let mut content_items: Vec<_> = layout
        .tabs
        .first()
        .map(|tab| tab.items.clone())
        .unwrap_or_default();
    content_items.sort_by_key(|item| {
        dashboard
            .frontmatter
            .source_spans
            .get(&item.path)
            .map(|span| span.start_offset)
            .unwrap_or(usize::MAX)
    });
    let mut spans = Vec::new();
    for item in &content_items {
        spans.push(node_span(dashboard, &item.path, text.len())?);
    }
    let block = tabs_block(&tabs);
    let edits = spans
        .into_iter()
        .map(|range| (range, String::new()))
        .collect();
    let mut out = apply_edits(text, edits)?;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(block.trim_end());
    out.push('\n');
    Ok(out)
}

fn tabs_container_path(dashboard: &Dashboard) -> Option<String> {
    dashboard
        .layout
        .iter()
        .enumerate()
        .find(|(_, node)| {
            matches!(node, LayoutNode::Group(group) if group.classes.iter().any(|class| class == "tabs"))
        })
        .map(|(index, _)| format!("layout[{index}]"))
}

fn add_tab(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let dashboard = parse(text, root)?;
    let requested_title = non_empty_str(op.get("title"));
    let layout = grid_layout(&dashboard);
    if layout.explicit_tabs {
        let ids = existing_tab_ids(&dashboard);
        let id = unique_tab_id(&ids, "tab");
        let title = requested_title.unwrap_or_else(|| format!("Tab {}", ids.len() + 1));
        let tabs_path = tabs_container_path(&dashboard)
            .ok_or_else(|| "missing `.tabs` container".to_string())?;
        let mut tabs = Vec::new();
        for tab in &layout.tabs {
            let range = node_span(&dashboard, &tab.path, text.len())?;
            let chunk = text[range].trim_end().to_string();
            tabs.push((tab.id.clone(), tab.title.clone(), chunk));
        }
        tabs.push((
            id.clone(),
            title.clone(),
            tab_block(&id, &title, "").trim_end().to_string(),
        ));
        // `tab_block` already adds fences; tabs_block treats the third field
        // as inner content, so pass raw chunks through a rebuild here.
        let chunks: Vec<String> = tabs
            .iter()
            .map(|(_, _, chunk)| chunk.trim_end().to_string())
            .collect();
        let tabs_range = node_span(&dashboard, &tabs_path, text.len())?;
        let opening_end = text[tabs_range.clone()]
            .find('\n')
            .map(|index| tabs_range.start + index)
            .unwrap_or(tabs_range.end);
        let opening = text[tabs_range.start..opening_end].to_string();
        let rebuilt = format!("{opening}\n{}\n:::\n", chunks.join("\n\n"));
        Ok(apply_edits(text, vec![(tabs_range, rebuilt)])?)
    } else {
        let ids: Vec<String> = Vec::new();
        let page_id = if layout.tabs.first().is_some_and(|tab| tab.id != "main") {
            layout.tabs[0].id.clone()
        } else {
            "page".to_string()
        };
        let new_id = unique_tab_id(&ids, "tab");
        let new_title = requested_title.unwrap_or_else(|| "Tab 2".to_string());
        let content_chunks: Vec<String> = {
            let tab = layout.tabs.first().cloned();
            let items = tab.map(|tab| tab.items).unwrap_or_default();
            let mut chunks = Vec::new();
            for item in items {
                let range = node_span(&dashboard, &item.path, text.len())?;
                chunks.push(text[range].trim_end().to_string());
            }
            chunks
        };
        let content = content_chunks.join("\n\n");
        let tabs = vec![
            (page_id.clone(), "Page".to_string(), content),
            (new_id, new_title, String::new()),
        ];
        wrap_implicit_tabs(text, &dashboard, tabs)
    }
}

fn rename_tab(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let id = required_string(op, "id")?;
    let title = op
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string);
    let new_id = non_empty_str(op.get("new_id"));
    let dashboard = parse(text, root)?;
    let layout = grid_layout(&dashboard);
    if layout.explicit_tabs {
        let tab = layout
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .cloned()
            .ok_or_else(|| format!("unknown tab {id:?}"))?;
        let range = node_span(&dashboard, &tab.path, text.len())?;
        let original = &text[range.clone()];
        let final_id = new_id.unwrap_or_else(|| tab.id.clone());
        if final_id != tab.id {
            let existing = existing_tab_ids(&dashboard);
            if existing
                .iter()
                .any(|other| other != &tab.id && other == &final_id)
            {
                return Err(format!("duplicate tab id {final_id:?}"));
            }
        }
        let mut attrs = StringMap::new();
        if let Some(node) = find_node(&dashboard, &tab.path)
            && let LayoutNode::Group(group) = node
        {
            attrs = group.attrs.clone();
        }
        let final_title = title.unwrap_or(tab.title);
        set_optional_attr(&mut attrs, "title", Some(&final_title));
        let opening = div_opening(&["tab"], Some(&final_id), &attrs);
        let replacement = rewrite_div_opening(original, &opening)?;
        apply_edits(text, vec![(range, replacement)])
    } else {
        let final_id = new_id.unwrap_or_else(|| "page".to_string());
        let final_title = title.unwrap_or_else(|| "Page".to_string());
        let content_chunks: Vec<String> = {
            let items = layout
                .tabs
                .first()
                .map(|tab| tab.items.clone())
                .unwrap_or_default();
            let mut chunks = Vec::new();
            for item in items {
                let range = node_span(&dashboard, &item.path, text.len())?;
                chunks.push(text[range].trim_end().to_string());
            }
            chunks
        };
        let tabs = vec![(final_id, final_title, content_chunks.join("\n\n"))];
        wrap_implicit_tabs(text, &dashboard, tabs)
    }
}

fn delete_tab(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let id = required_string(op, "id")?;
    let dashboard = parse(text, root)?;
    let layout = grid_layout(&dashboard);
    if !layout.explicit_tabs {
        return Err("cannot delete the only tab".to_string());
    }
    if layout.tabs.len() <= 1 {
        return Err("at least one tab must remain".to_string());
    }
    let tab = layout
        .tabs
        .iter()
        .find(|tab| tab.id == id)
        .cloned()
        .ok_or_else(|| format!("unknown tab {id:?}"))?;
    let range = node_span(&dashboard, &tab.path, text.len())?;
    apply_edits(text, vec![(range, String::new())])
}

fn reorder_tab(text: &str, root: &Path, op: &serde_json::Value) -> Result<String, String> {
    let id = required_string(op, "id")?;
    let dashboard = parse(text, root)?;
    let layout = grid_layout(&dashboard);
    if !layout.explicit_tabs {
        return Err("this dashboard has no explicit tabs to reorder".to_string());
    }
    let tabs_path =
        tabs_container_path(&dashboard).ok_or_else(|| "missing `.tabs` container".to_string())?;
    let mut entries: Vec<(String, Range<usize>)> = Vec::new();
    for tab in &layout.tabs {
        let range = node_span(&dashboard, &tab.path, text.len())?;
        entries.push((tab.id.clone(), range));
    }
    let Some(position) = entries.iter().position(|(tab_id, _)| tab_id == &id) else {
        return Err(format!("unknown tab {id:?}"));
    };
    let target = if let Some(to_index) = op.get("to_index").and_then(serde_json::Value::as_u64) {
        (to_index as usize).min(entries.len().saturating_sub(1))
    } else {
        match op.get("direction").and_then(serde_json::Value::as_str) {
            Some("up" | "left" | "prev") => position.saturating_sub(1),
            Some("down" | "right" | "next") => (position + 1).min(entries.len().saturating_sub(1)),
            _ => return Err("reorder_tab needs `direction` or `to_index`".to_string()),
        }
    };
    if target == position {
        return Ok(text.to_string());
    }
    let mut order: Vec<usize> = (0..entries.len()).collect();
    let moved = order.remove(position);
    order.insert(target, moved);
    let tabs_range = node_span(&dashboard, &tabs_path, text.len())?;
    let opening_end = text[tabs_range.clone()]
        .find('\n')
        .map(|index| tabs_range.start + index)
        .unwrap_or(tabs_range.end);
    let opening = text[tabs_range.start..opening_end].to_string();
    let chunks: Vec<String> = order
        .iter()
        .map(|index| text[entries[*index].1.clone()].trim_end().to_string())
        .collect();
    let rebuilt = format!("{opening}\n{}\n:::\n", chunks.join("\n\n"));
    apply_edits(text, vec![(tabs_range, rebuilt)])
}
