//! Frontend adapter: QMD (parsed by q2's `pampa`) -> `dash-ir`.
//!
//! This is the only crate that knows about q2's AST. Keeping the translation
//! here means changes in q2's parser or config types cannot leak into the IR
//! or into later compiler stages.

use dash_ir::{
    CardNode, Component, Dashboard, Frontmatter, GgsqlBlock, GroupNode, InputControl, LayoutNode,
    MetricCard, SectionNode, StringMap, TextBlock,
};
use pampa::wasm_entry_points::qmd_to_pandoc;
use quarto_pandoc_types::config_value::blocks_to_plain_text;
use quarto_pandoc_types::{
    Block, ConfigValue, ConfigValueKind, Inline, Inlines, QuoteType, inlines_to_plain_text,
};
use yaml_rust2::Yaml;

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
}

/// Parse a QMD string into a [`Dashboard`].
pub fn parse_dashboard(source: &str) -> Result<Dashboard, AdapterError> {
    let (pandoc, _ctx) = qmd_to_pandoc(source.as_bytes()).map_err(AdapterError::QmdParse)?;
    let meta_json = config_value_to_plain_json(&pandoc.meta);
    let frontmatter: Frontmatter = serde_json::from_value(meta_json)?;
    let layout = parse_layout(&pandoc.blocks);
    Ok(Dashboard {
        frontmatter,
        layout,
    })
}

/// Parse a block list into a section tree.
///
/// Headings open sections; a heading of level `L` becomes a child of the
/// nearest open section with level `< L`, mirroring the QMD/Quarto layout
/// convention (level 1 = page, level 2 = row, level 3 = column, ...).
fn parse_layout(blocks: &[Block]) -> Vec<LayoutNode> {
    let mut index = 0;
    parse_until(blocks, &mut index, 0)
}

fn parse_until(blocks: &[Block], index: &mut usize, parent_level: u8) -> Vec<LayoutNode> {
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
                *index += 1;
                let children = parse_until(blocks, index, level);
                nodes.push(LayoutNode::Section(SectionNode {
                    level,
                    title,
                    classes,
                    attrs,
                    children,
                }));
            }
            block => {
                nodes.extend(parse_block(block));
                *index += 1;
            }
        }
    }
    nodes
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

fn parse_block(block: &Block) -> Vec<LayoutNode> {
    match block {
        Block::Div(div) => {
            let classes = div.attr.1.clone();
            let attrs = attrs_to_map(&div.attr.2);
            let id = non_empty_id(&div.attr.0);

            if has_class(&classes, "card") {
                let title = attrs.get("title").cloned();
                let children = parse_layout(&div.content);
                return vec![LayoutNode::Card(CardNode {
                    title,
                    attrs,
                    children,
                })];
            }

            if has_class(&classes, "kpi")
                || has_class(&classes, "valuebox")
                || has_class(&classes, "metric")
            {
                let metric = attrs.get("metric").cloned().unwrap_or_default();
                let title = attrs.get("title").cloned();
                return vec![LayoutNode::Component(Component::Metric(MetricCard {
                    id,
                    title,
                    metric,
                    attrs,
                }))];
            }

            if has_class(&classes, "input") {
                let param = attrs.get("param").cloned().unwrap_or_default();
                return vec![LayoutNode::Component(Component::Input(InputControl {
                    param,
                    attrs,
                }))];
            }

            let children = parse_layout(&div.content);
            vec![LayoutNode::Group(GroupNode {
                id,
                classes,
                attrs,
                children,
            })]
        }
        Block::CodeBlock(code) => {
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
                    return vec![LayoutNode::Component(component)];
                }
            }

            vec![LayoutNode::Component(Component::Code(dash_ir::CodeBlock {
                language,
                code: text.trim().to_string(),
                attrs,
            }))]
        }
        Block::Paragraph(paragraph) => text_node(&paragraph.content),
        Block::Plain(plain) => text_node(&plain.content),
        other => {
            let text = blocks_to_plain_text(std::slice::from_ref(other));
            if text.trim().is_empty() {
                vec![]
            } else {
                vec![LayoutNode::Component(Component::Text(TextBlock { text }))]
            }
        }
    }
}

fn text_node(inlines: &Inlines) -> Vec<LayoutNode> {
    let text = inlines_to_plain_text(inlines).trim().to_string();
    if text.is_empty() {
        vec![]
    } else {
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
    reader: "databricks://token:x@host/sql/1.0/warehouses/abc?catalog=main&schema=retail"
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
    fn malformed_frontmatter_is_an_error() {
        let err = parse_dashboard("---\nparams:\n  region:\n    type: not_a_param\n---\n");
        assert!(matches!(err, Err(AdapterError::Frontmatter(_))));
    }
}
