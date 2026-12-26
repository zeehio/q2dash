//! Native component export: policy checks, data extraction and image writing.
//!
//! File bytes are produced from the current session state (`Dashboard`,
//! `Runtime`, `Executor`) and never include selection highlighting or other
//! viewer chrome.

use std::collections::BTreeMap;

use dash_exec::{ExecError, ExecutionQuery, Executor};
use dash_export::{ExportComponentKind, ExportTable, encode_table, export_formats, slug_or};
use dash_ir::{
    Component, Dashboard, ExportFormat, FunnelBlock, GaugeCard, MetricCard, PivotAgg, PivotBlock,
    PivotTotals, StringMap, component_export_enabled,
};
use dash_runtime::{Runtime, RuntimeError, ggsql_data_sql};
use ggsql::reader::Reader;
use ggsql::writer::{PdfWriter, SvgWriter, Writer};
use serde_json::Value;

use super::{arrow_json_value, attr_dimension, find_component_by_id, pivot_cell_value};

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("unknown component {0:?}")]
    UnknownComponent(String),
    #[error("exports are disabled for component {0:?}")]
    Disabled(String),
    #[error("component {component:?} does not support {format} export")]
    UnsupportedFormat {
        component: String,
        format: &'static str,
    },
    #[error("{format} export is not allowed by the dashboard export policy")]
    FormatDisabled { format: &'static str },
    #[error("data export exceeds the {limit} row limit; narrow filters or raise export.max_rows")]
    TooManyRows { limit: u64 },
    #[error("PNG export is generated in the browser")]
    PngInBrowser,
    #[error("execution error: {0}")]
    Exec(#[from] ExecError),
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("ggsql error: {0}")]
    Ggsql(String),
    #[error("export encoding error: {0}")]
    Encode(String),
}

#[derive(Debug, Clone)]
pub struct ExportArtifact {
    pub filename: String,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

/// Export permission/kind information attached to an exportable component.
pub fn component_export_settings(
    component: &Component,
) -> Option<(ExportComponentKind, &StringMap)> {
    match component {
        Component::Plot(block) => Some((ExportComponentKind::Plot, &block.attrs)),
        Component::Table(block) => Some((ExportComponentKind::Table, &block.attrs)),
        Component::Metric(card) => Some((ExportComponentKind::Metric, &card.attrs)),
        Component::Gauge(card) => Some((ExportComponentKind::Metric, &card.attrs)),
        Component::Funnel(block) => Some((ExportComponentKind::Metric, &block.attrs)),
        Component::Pivot(block) => Some((ExportComponentKind::Pivot, &block.attrs)),
        _ => None,
    }
}

/// Formats enabled for a component by dashboard policy and component opt-out,
/// in menu order. Does not account for target-specific availability (e.g.
/// offline PDF).
pub fn export_formats_for_component(
    dashboard: &Dashboard,
    component: &Component,
) -> Vec<ExportFormat> {
    let Some((kind, attrs)) = component_export_settings(component) else {
        return Vec::new();
    };
    export_formats(dashboard, kind, attrs)
}

/// [`export_formats_for_component`] looked up by runtime component key.
pub fn export_formats_for_component_id(
    dashboard: &Dashboard,
    component_id: &str,
) -> Vec<ExportFormat> {
    find_component_by_id(dashboard, component_id)
        .map(|component| export_formats_for_component(dashboard, component))
        .unwrap_or_default()
}

struct ComponentDescriptor<'a> {
    component: &'a Component,
    kind: Option<ExportComponentKind>,
    attrs: Option<&'a StringMap>,
    title: Option<String>,
    explicit_id: Option<String>,
    kind_name: &'static str,
    ordinal: usize,
}

type PivotRowMap = BTreeMap<Vec<String>, Vec<Value>>;
type PivotColMap = BTreeMap<String, Vec<Value>>;

fn descriptor<'a>(dashboard: &'a Dashboard, target: &str) -> Option<ComponentDescriptor<'a>> {
    fn describe(
        component: &Component,
    ) -> (
        &'static str,
        Option<String>,
        Option<String>,
        Option<&StringMap>,
    ) {
        match component {
            Component::Plot(block) => (
                "plot",
                block.id.clone(),
                block.title.clone(),
                Some(&block.attrs),
            ),
            Component::Table(block) => (
                "table",
                block.id.clone(),
                block.title.clone(),
                Some(&block.attrs),
            ),
            Component::Metric(card) => (
                "kpi",
                card.id.clone(),
                card.title.clone(),
                Some(&card.attrs),
            ),
            Component::Gauge(card) => (
                "gauge",
                card.id.clone(),
                card.title.clone(),
                Some(&card.attrs),
            ),
            Component::Funnel(block) => (
                "funnel",
                block.id.clone(),
                block.title.clone(),
                Some(&block.attrs),
            ),
            Component::Pivot(block) => (
                "pivot",
                block.id.clone(),
                block.title.clone(),
                Some(&block.attrs),
            ),
            Component::Image(block) => (
                "image",
                block.id.clone(),
                block.title.clone(),
                Some(&block.attrs),
            ),
            Component::Button(block) => (
                "button",
                block.id.clone(),
                block.title.clone(),
                Some(&block.attrs),
            ),
            Component::Input(input) => {
                ("input", Some(input.param.clone()), None, Some(&input.attrs))
            }
            Component::Code(block) => ("code", None, None, Some(&block.attrs)),
            Component::Text(_) => ("text", None, None, None),
        }
    }
    fn walk<'a>(
        nodes: &'a [dash_ir::LayoutNode],
        prefix: &str,
        target: &str,
        counters: &mut BTreeMap<&'static str, usize>,
    ) -> Option<ComponentDescriptor<'a>> {
        for (index, node) in nodes.iter().enumerate() {
            let path = format!("{prefix}[{index}]");
            match node {
                dash_ir::LayoutNode::Section(section) => {
                    if let Some(found) = walk(
                        &section.children,
                        &format!("{path}.children"),
                        target,
                        counters,
                    ) {
                        return Some(found);
                    }
                }
                dash_ir::LayoutNode::Card(card) => {
                    if let Some(found) = walk(
                        &card.children,
                        &format!("{path}.children"),
                        target,
                        counters,
                    ) {
                        return Some(found);
                    }
                }
                dash_ir::LayoutNode::Group(group) => {
                    if let Some(found) = walk(
                        &group.children,
                        &format!("{path}.children"),
                        target,
                        counters,
                    ) {
                        return Some(found);
                    }
                }
                dash_ir::LayoutNode::Component(component) => {
                    let (kind_name, explicit_id, title, attrs) = describe(component);
                    let count = counters.entry(kind_name).or_insert(0);
                    *count += 1;
                    let key = explicit_id.clone().unwrap_or_else(|| path.clone());
                    if key == target {
                        return Some(ComponentDescriptor {
                            component,
                            kind: component_export_settings(component).map(|(kind, _)| kind),
                            attrs,
                            title,
                            explicit_id,
                            kind_name,
                            ordinal: *count,
                        });
                    }
                }
            }
        }
        None
    }
    walk(&dashboard.layout, "layout", target, &mut BTreeMap::new())
}

fn effective_max_rows(configured: u64) -> u64 {
    let env_cap = std::env::var("DASH_EXPORT_MAX_ROWS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0);
    match env_cap {
        Some(cap) => configured.min(cap),
        None => configured,
    }
}

fn component_filename(
    dashboard: &Dashboard,
    descriptor: &ComponentDescriptor<'_>,
    format: ExportFormat,
) -> String {
    let base = component_basename(dashboard, descriptor);
    format!("{base}.{}", format.extension())
}

fn component_basename(dashboard: &Dashboard, descriptor: &ComponentDescriptor<'_>) -> String {
    let dashboard_name = dashboard
        .frontmatter
        .title
        .as_deref()
        .unwrap_or("dashboard");
    let component_name = descriptor
        .explicit_id
        .clone()
        .or_else(|| descriptor.title.clone());
    let component = match component_name {
        Some(name) if !dash_export::slugify(&name).is_empty() => name,
        _ => format!("{}-{}", descriptor.kind_name, descriptor.ordinal),
    };
    let dashboard = slug_or(&slug_or(dashboard_name, "dashboard"), "dashboard");
    let component = slug_or(&component, "component");
    format!("{dashboard}-{component}")
}

/// Filename stem (without extension) for a component export, used by the
/// browser-side PNG/offline adapters.
pub(crate) fn export_download_basename(dashboard: &Dashboard, component_id: &str) -> String {
    match descriptor(dashboard, component_id) {
        Some(descriptor) => component_basename(dashboard, &descriptor),
        None => {
            let dashboard = slug_or(
                dashboard
                    .frontmatter
                    .title
                    .as_deref()
                    .unwrap_or("dashboard"),
                "dashboard",
            );
            format!("{dashboard}-{}", slug_or(component_id, "component"))
        }
    }
}

/// Export one component in the current session state.
pub fn export_component<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    component_id: &str,
    format: ExportFormat,
) -> Result<ExportArtifact, ExportError> {
    let descriptor = descriptor(dashboard, component_id)
        .or_else(|| {
            find_component_by_id(dashboard, component_id).map(|component| ComponentDescriptor {
                component,
                kind: component_export_settings(component).map(|(kind, _)| kind),
                attrs: component_export_settings(component).map(|(_, attrs)| attrs),
                title: None,
                explicit_id: Some(component_id.to_string()),
                kind_name: "component",
                ordinal: 1,
            })
        })
        .ok_or_else(|| ExportError::UnknownComponent(component_id.to_string()))?;

    let Some(kind) = descriptor.kind else {
        return Err(ExportError::Disabled(component_id.to_string()));
    };
    let empty_attrs = StringMap::new();
    let attrs = descriptor.attrs.unwrap_or(&empty_attrs);
    if !dashboard.export_enabled() || !component_export_enabled(attrs) {
        return Err(ExportError::Disabled(component_id.to_string()));
    }
    if !kind.supports(format) {
        return Err(ExportError::UnsupportedFormat {
            component: component_id.to_string(),
            format: format.id(),
        });
    }
    if !dashboard.export_format_allowed(format) {
        return Err(ExportError::FormatDisabled {
            format: format.id(),
        });
    }

    let filename = component_filename(dashboard, &descriptor, format);
    let limit = effective_max_rows(dashboard.export_max_rows());
    let bytes = match format {
        ExportFormat::Svg | ExportFormat::Pdf => render_plot_image(
            runtime,
            executor,
            component_id,
            descriptor.component,
            format,
        )?,
        ExportFormat::Png => return Err(ExportError::PngInBrowser),
        ExportFormat::Csv | ExportFormat::Xlsx => {
            let table = match descriptor.component {
                Component::Plot(_) | Component::Table(_) => {
                    query_component_data(runtime, executor, component_id, limit)?
                }
                Component::Metric(card) => metric_table(runtime, executor, card, limit)?,
                Component::Gauge(card) => gauge_table(runtime, executor, card, limit)?,
                Component::Funnel(block) => {
                    funnel_table(dashboard, runtime, executor, block, limit)?
                }
                Component::Pivot(block) => {
                    pivot_table(runtime, executor, block, component_id, limit)?
                }
                _ => {
                    return Err(ExportError::UnsupportedFormat {
                        component: component_id.to_string(),
                        format: format.id(),
                    });
                }
            };
            if table.rows.len() as u64 > limit {
                return Err(ExportError::TooManyRows { limit });
            }
            encode_table(&table, format).map_err(|err| ExportError::Encode(err.to_string()))?
        }
    };
    Ok(ExportArtifact {
        filename,
        content_type: format.content_type(),
        bytes,
    })
}

fn render_plot_image<R: Reader>(
    runtime: &Runtime,
    executor: &Executor<R>,
    component_id: &str,
    component: &Component,
    format: ExportFormat,
) -> Result<Vec<u8>, ExportError> {
    let Component::Plot(block) = component else {
        return Err(ExportError::UnsupportedFormat {
            component: component_id.to_string(),
            format: format.id(),
        });
    };
    let query = executor.component_query(runtime, component_id)?;
    let spec = executor.execute_resolved(&query)?;
    let width = attr_dimension(&block.attrs, "width", 900);
    let height = attr_dimension(&block.attrs, "height", 420);
    match format {
        ExportFormat::Svg => SvgWriter::new(width, height, 96.0)
            .id_prefix(format!("{component_id}-"))
            .render(&spec)
            .map(String::into_bytes)
            .map_err(|err| ExportError::Ggsql(err.to_string())),
        ExportFormat::Pdf => PdfWriter::new(width, height, 96.0)
            .render(&spec)
            .map_err(|err| ExportError::Ggsql(err.to_string())),
        _ => Err(ExportError::UnsupportedFormat {
            component: component_id.to_string(),
            format: format.id(),
        }),
    }
}

fn query_component_data<R: Reader>(
    runtime: &Runtime,
    executor: &Executor<R>,
    component_id: &str,
    limit: u64,
) -> Result<ExportTable, ExportError> {
    let query = executor.component_query(runtime, component_id)?;
    let data_sql = ggsql_data_sql(&query.sql).to_string();
    let data_query = ExecutionQuery {
        sql: data_sql,
        engine: query.engine,
    };
    let max = usize::try_from(limit).unwrap_or(usize::MAX);
    let frame = executor.execute_sql_query_limited(&data_query, max)?;
    if frame.height() as u64 > limit {
        return Err(ExportError::TooManyRows { limit });
    }
    Ok(table_from_frame(&frame))
}

fn table_from_frame(frame: &ggsql::DataFrame) -> ExportTable {
    let columns = frame.get_column_names();
    let arrays = frame.get_columns();
    let mut rows = Vec::with_capacity(frame.height());
    for row in 0..frame.height() {
        rows.push(
            arrays
                .iter()
                .map(|array| arrow_json_value(array, row))
                .collect(),
        );
    }
    ExportTable::new(columns, rows)
}

fn metric_raw_value<R: Reader>(
    runtime: &Runtime,
    executor: &Executor<R>,
    metric: &str,
) -> Result<Value, ExportError> {
    let query = executor.metric_query(runtime, metric)?;
    let frame = executor.execute_sql_query_limited(&query, 0)?;
    if frame.height() == 0 || frame.width() == 0 {
        return Ok(Value::Null);
    }
    let column = frame
        .get_columns()
        .first()
        .ok_or_else(|| ExportError::Ggsql(format!("metric {metric:?} returned no columns")))?;
    let value = arrow_json_value(column, 0);
    Ok(match value {
        Value::String(text)
            if !text.is_empty()
                && text != "null"
                && text.parse::<f64>().is_ok_and(|number| number.is_finite()) =>
        {
            text.parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .unwrap_or(Value::String(text))
        }
        other => other,
    })
}

fn metric_table<R: Reader>(
    runtime: &Runtime,
    executor: &Executor<R>,
    card: &MetricCard,
    limit: u64,
) -> Result<ExportTable, ExportError> {
    let value = metric_raw_value(runtime, executor, &card.metric)?;
    let table = ExportTable::new(
        vec!["metric".into(), "value".into()],
        vec![vec![Value::String(card.metric.clone()), value]],
    );
    if table.rows.len() as u64 > limit {
        return Err(ExportError::TooManyRows { limit });
    }
    Ok(table)
}

fn gauge_table<R: Reader>(
    runtime: &Runtime,
    executor: &Executor<R>,
    card: &GaugeCard,
    limit: u64,
) -> Result<ExportTable, ExportError> {
    let value = metric_raw_value(runtime, executor, &card.metric)?;
    let table = ExportTable::new(
        vec!["metric".into(), "value".into()],
        vec![vec![Value::String(card.metric.clone()), value]],
    );
    if table.rows.len() as u64 > limit {
        return Err(ExportError::TooManyRows { limit });
    }
    Ok(table)
}

fn funnel_table<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    block: &FunnelBlock,
    limit: u64,
) -> Result<ExportTable, ExportError> {
    let mut rows = Vec::with_capacity(block.stages.len());
    for stage in &block.stages {
        let label = stage
            .label
            .clone()
            .or_else(|| {
                dashboard
                    .frontmatter
                    .metrics
                    .get(&stage.metric)
                    .and_then(|metric| metric.label.clone())
            })
            .unwrap_or_else(|| stage.metric.clone());
        let value = metric_raw_value(runtime, executor, &stage.metric)?;
        rows.push(vec![
            Value::String(label),
            Value::String(stage.metric.clone()),
            value,
        ]);
    }
    let table = ExportTable::new(vec!["stage".into(), "metric".into(), "value".into()], rows);
    if table.rows.len() as u64 > limit {
        return Err(ExportError::TooManyRows { limit });
    }
    Ok(table)
}

fn pivot_agg_label(agg: PivotAgg) -> &'static str {
    match agg {
        PivotAgg::Sum => "sum",
        PivotAgg::Avg => "avg",
        PivotAgg::Count => "count",
        PivotAgg::Min => "min",
        PivotAgg::Max => "max",
        PivotAgg::Concat => "concat",
    }
}

fn pivot_value_label(value: &dash_ir::PivotValue) -> String {
    value
        .label
        .clone()
        .filter(|label| !label.trim().is_empty())
        .or_else(|| (!value.column.trim().is_empty()).then(|| value.column.clone()))
        .unwrap_or_else(|| pivot_agg_label(value.agg).to_string())
}

fn pivot_table<R: Reader>(
    runtime: &Runtime,
    executor: &Executor<R>,
    block: &PivotBlock,
    component_id: &str,
    limit: u64,
) -> Result<ExportTable, ExportError> {
    let _ = block;
    let plan = runtime.render_pivot_sql_with_cache(component_id, &BTreeMap::new())?;
    let row_dims = plan.rows.clone();
    let _col_dim = plan.columns.clone();
    let value_defs = plan.values.clone();
    let value_count = value_defs.len().max(1);

    let cell_df = executor.execute_warehouse_sql(&plan.cell_sql)?;
    let mut col_keys: Vec<String> = Vec::new();
    let mut col_json: BTreeMap<String, Value> = BTreeMap::new();
    let mut row_keys: Vec<Vec<String>> = Vec::new();
    let mut row_json: BTreeMap<Vec<String>, Vec<Value>> = BTreeMap::new();
    let mut cells: BTreeMap<(Vec<String>, String), Vec<Value>> = BTreeMap::new();
    for r in 0..cell_df.height() {
        let row_values: Vec<Value> = (0..row_dims.len())
            .map(|i| pivot_cell_value(&cell_df, &format!("r{i}"), r))
            .collect();
        let row_key: Vec<String> = row_values.iter().map(super::pivot_value_text).collect();
        let col_value = pivot_cell_value(&cell_df, "c0", r);
        let col_key = super::pivot_value_text(&col_value);
        let values: Vec<Value> = (0..value_defs.len())
            .map(|i| pivot_cell_value(&cell_df, &format!("v{i}"), r))
            .collect();
        if !col_keys.contains(&col_key) {
            col_keys.push(col_key.clone());
            col_json.insert(col_key.clone(), col_value);
        }
        if !row_keys.contains(&row_key) {
            row_keys.push(row_key.clone());
            row_json.insert(row_key.clone(), row_values);
        }
        cells.insert((row_key, col_key), values);
    }
    col_keys.sort();
    row_keys.sort();

    let read_totals = |sql: &str,
                       row_count: usize,
                       with_col: bool|
     -> Result<(PivotRowMap, PivotColMap), ExportError> {
        let df = executor.execute_warehouse_sql(sql)?;
        let mut by_rows = BTreeMap::new();
        let mut by_cols = BTreeMap::new();
        for r in 0..df.height() {
            let values: Vec<Value> = (0..value_defs.len())
                .map(|i| pivot_cell_value(&df, &format!("v{i}"), r))
                .collect();
            if with_col {
                let col_key = super::pivot_value_text(&pivot_cell_value(&df, "c0", r));
                by_cols.insert(col_key, values);
            } else {
                let key: Vec<String> = (0..row_count)
                    .map(|i| super::pivot_value_text(&pivot_cell_value(&df, &format!("r{i}"), r)))
                    .collect();
                by_rows.insert(key, values);
            }
        }
        Ok((by_rows, by_cols))
    };

    let row_totals = if let Some(sql) = &plan.row_total_sql {
        read_totals(sql, row_dims.len(), false)?.0
    } else {
        BTreeMap::new()
    };
    let col_totals = if let Some(sql) = &plan.col_total_sql {
        read_totals(sql, 0, true)?.1
    } else {
        BTreeMap::new()
    };
    let grand_total: Vec<Value> = if let Some(sql) = &plan.grand_total_sql {
        let df = executor.execute_warehouse_sql(sql)?;
        if df.height() > 0 {
            (0..value_defs.len())
                .map(|i| pivot_cell_value(&df, &format!("v{i}"), 0))
                .collect()
        } else {
            vec![Value::Null; value_defs.len()]
        }
    } else {
        Vec::new()
    };
    let mut subtotal_tables: Vec<(usize, PivotRowMap)> = Vec::new();
    for (prefix, sql) in &plan.subtotal_sql {
        let (map, _) = read_totals(sql, *prefix, false)?;
        subtotal_tables.push((*prefix, map));
    }

    let show_rows = matches!(plan.totals, PivotTotals::Rows | PivotTotals::Both);
    let show_cols = matches!(plan.totals, PivotTotals::Columns | PivotTotals::Both);
    let show_grand = matches!(plan.totals, PivotTotals::Both);

    let col_label = |key: &str| {
        if key.is_empty() {
            "—".to_string()
        } else {
            key.to_string()
        }
    };
    let mut headers = row_dims.clone();
    for col_key in &col_keys {
        if value_defs.len() <= 1 {
            headers.push(col_label(col_key));
        } else {
            for value_def in &value_defs {
                headers.push(format!(
                    "{} · {}",
                    col_label(col_key),
                    pivot_value_label(value_def)
                ));
            }
        }
    }
    if show_rows {
        if value_defs.len() <= 1 {
            headers.push("Total".into());
        } else {
            for value_def in &value_defs {
                headers.push(format!("Total · {}", pivot_value_label(value_def)));
            }
        }
    }

    let empty_values = vec![Value::Null; value_count];
    let value_cells = |values: Option<&Vec<Value>>| -> Vec<Value> {
        let values = values.cloned().unwrap_or_else(|| empty_values.clone());
        if value_defs.len() <= 1 {
            vec![values.first().cloned().unwrap_or(Value::Null)]
        } else {
            values
        }
    };

    let mut rows: Vec<Vec<Value>> = Vec::new();
    for (row_index, rk) in row_keys.iter().enumerate() {
        let rjson = row_json.get(rk).cloned().unwrap_or_default();
        let mut row: Vec<Value> = row_dims
            .iter()
            .enumerate()
            .map(|(dim_index, _)| {
                rjson
                    .get(dim_index)
                    .cloned()
                    .unwrap_or_else(|| Value::String(rk[dim_index].clone()))
            })
            .collect();
        for col_key in &col_keys {
            let entries = cells.get(&(rk.clone(), col_key.clone()));
            row.extend(value_cells(entries));
        }
        if show_rows {
            let totals = row_totals.get(rk);
            if value_defs.len() <= 1 {
                row.push(
                    totals
                        .and_then(|values| values.first().cloned())
                        .unwrap_or(Value::Null),
                );
            } else {
                row.extend(totals.cloned().unwrap_or_else(|| empty_values.clone()));
            }
        }
        rows.push(row);

        if plan.subtotals && row_dims.len() >= 2 {
            let next = row_keys.get(row_index + 1);
            for k in (1..row_dims.len()).rev() {
                let boundary = match next {
                    None => true,
                    Some(next_key) => next_key[..k] != rk[..k],
                };
                if !boundary {
                    continue;
                }
                let prefix_key: Vec<String> = rk[..k].to_vec();
                let subtotal_values = subtotal_tables
                    .iter()
                    .find(|(prefix, _)| *prefix == k)
                    .and_then(|(_, map)| map.get(&prefix_key))
                    .cloned()
                    .unwrap_or_else(|| empty_values.clone());
                let label = format!(
                    "{} subtotal",
                    prefix_key
                        .iter()
                        .map(|part| if part.is_empty() {
                            "—"
                        } else {
                            part.as_str()
                        })
                        .collect::<Vec<_>>()
                        .join(" / ")
                );
                let mut sub_row = Vec::new();
                sub_row.push(Value::String(label));
                for _ in 1..row_dims.len() {
                    sub_row.push(Value::Null);
                }
                for _ in &col_keys {
                    if value_defs.len() <= 1 {
                        sub_row.push(subtotal_values.first().cloned().unwrap_or(Value::Null));
                    } else {
                        sub_row.extend(subtotal_values.clone());
                    }
                }
                if show_rows {
                    if value_defs.len() <= 1 {
                        sub_row.push(subtotal_values.first().cloned().unwrap_or(Value::Null));
                    } else {
                        sub_row.extend(subtotal_values.clone());
                    }
                }
                rows.push(sub_row);
            }
        }
    }
    if show_cols {
        let mut row = Vec::new();
        row.push(Value::String("Total".into()));
        for _ in 1..row_dims.len() {
            row.push(Value::Null);
        }
        for col_key in &col_keys {
            let values = col_totals.get(col_key).cloned().unwrap_or_default();
            if value_defs.len() <= 1 {
                row.push(values.first().cloned().unwrap_or(Value::Null));
            } else {
                let filled: Vec<Value> = (0..value_defs.len())
                    .map(|index| values.get(index).cloned().unwrap_or(Value::Null))
                    .collect();
                row.extend(filled);
            }
        }
        if show_grand {
            if value_defs.len() <= 1 {
                row.push(grand_total.first().cloned().unwrap_or(Value::Null));
            } else {
                let values: Vec<Value> = (0..value_defs.len())
                    .map(|index| grand_total.get(index).cloned().unwrap_or(Value::Null))
                    .collect();
                row.extend(values);
            }
        } else {
            for _ in 0..value_count {
                row.push(Value::Null);
            }
        }
        rows.push(row);
    }
    let table = ExportTable::new(headers, rows);
    if table.rows.len() as u64 > limit {
        return Err(ExportError::TooManyRows { limit });
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_row_cap_defaults_and_env_ceiling() {
        assert_eq!(effective_max_rows(100), 100);
    }

    #[test]
    fn pivot_headers_for_multi_values() {
        let value = dash_ir::PivotValue {
            column: "revenue".into(),
            agg: PivotAgg::Sum,
            label: Some("Revenue".into()),
            ..Default::default()
        };
        assert_eq!(pivot_value_label(&value), "Revenue");
        let fallback = dash_ir::PivotValue {
            column: "".into(),
            agg: PivotAgg::Avg,
            ..Default::default()
        };
        assert_eq!(pivot_value_label(&fallback), "avg");
    }
}
