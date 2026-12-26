//! Native session bindings shared by the R (extendr) and Python (PyO3)
//! targets. Each session owns a `DashboardApp<UriReader>` (runtime state,
//! executor cache/extracts, rendered layout metadata) and speaks compact JSON
//! over an integer handle so both language bindings stay thin.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use dash_exec::{UriReader, open_dashboard_reader_with_env};
use dash_ir::grid::dashboard_uses_grid;
use dash_ir::{Component, Dashboard, ExportFormat, LayoutNode, ParamKind};
use dash_render::{RenderOptions, render_component_fragment, render_dashboard_fragment};
use dash_serve::{DashboardApp, ServeError, StateEvent};
use ggsql::array_util::value_to_string;
use ggsql::reader::Reader;
use serde_json::{Value, json};

type Session = Arc<Mutex<DashboardApp<UriReader>>>;

fn sessions() -> &'static Mutex<BTreeMap<u64, Session>> {
    static SESSIONS: OnceLock<Mutex<BTreeMap<u64, Session>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn next_handle() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn ok(mut value: Value) -> String {
    if let Some(map) = value.as_object_mut() {
        map.insert("ok".into(), Value::Bool(true));
    }
    value.to_string()
}

fn error(message: impl Into<String>) -> String {
    json!({ "ok": false, "error": message.into() }).to_string()
}

fn with_session<F>(handle: u64, f: F) -> String
where
    F: FnOnce(&mut DashboardApp<UriReader>) -> Result<Value, String>,
{
    let session = {
        let guard = sessions()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(&handle).cloned()
    };
    let Some(session) = session else {
        return error(format!("unknown session handle {handle}"));
    };
    let mut app = session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match f(&mut app) {
        Ok(value) => ok(value),
        Err(err) => error(err),
    }
}

/// Create a session from a dashboard JSON document, optional init SQL and a
/// JSON object of per-viewer credential overrides for `${VAR}` URI placeholders.
pub fn create(dashboard_json: &str, init_sql: &str, credentials_json: &str) -> String {
    create_with_base_dir(dashboard_json, init_sql, credentials_json, None)
}

/// Like [`create`], with an optional dashboard `base_dir` so local image
/// sources resolve relative to the QMD/assets directory.
pub fn create_with_base_dir(
    dashboard_json: &str,
    init_sql: &str,
    credentials_json: &str,
    base_dir: Option<&str>,
) -> String {
    let dashboard: Dashboard = match serde_json::from_str(dashboard_json) {
        Ok(dashboard) => dashboard,
        Err(err) => return error(format!("invalid dashboard JSON: {err}")),
    };
    let credentials: BTreeMap<String, String> = if credentials_json.trim().is_empty() {
        BTreeMap::new()
    } else {
        match serde_json::from_str(credentials_json) {
            Ok(credentials) => credentials,
            Err(err) => return error(format!("invalid credentials JSON: {err}")),
        }
    };
    let reader = match open_dashboard_reader_with_env(&dashboard, &credentials) {
        Ok(reader) => reader,
        Err(err) => return error(err.to_string()),
    };
    if !init_sql.trim().is_empty() {
        for statement in init_sql.split(';') {
            let statement = statement.trim();
            if statement.is_empty() {
                continue;
            }
            if let Err(err) = reader.execute_sql(statement) {
                return error(format!("init SQL failed: {err}"));
            }
        }
    }
    let brand = dash_render::load_brand_file(std::path::Path::new("_brand.yml"))
        .ok()
        .flatten();
    let options = RenderOptions {
        debug_plan: false,
        interactive: false,
        client_assets: None,
        brand,
        base_dir: base_dir
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from),
    };
    let app = match DashboardApp::with_options(dashboard, reader, options) {
        Ok(app) => app,
        Err(err) => return error(err.to_string()),
    };
    let handle = next_handle();
    sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(handle, Arc::new(Mutex::new(app)));
    ok(json!({ "handle": handle }))
}

/// Destroy a session and release its cache/extracts.
pub fn destroy(handle: u64) -> String {
    let removed = sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&handle);
    match removed {
        Some(_) => ok(json!({})),
        None => error(format!("unknown session handle {handle}")),
    }
}

/// Dashboard metadata: title, params (with choices), selection declarations,
/// layout tree and first-class component outputs.
pub fn metadata(handle: u64) -> String {
    with_session(handle, |app| metadata_for_app(app))
}

/// Render one component output (Plot/Table/Metric/Text/Code) as an HTML
/// fragment, including plot-data metadata for mark/brush interactions.
pub fn component(handle: u64, component_id: &str) -> String {
    with_session(handle, |app| {
        let options = app.render_options().clone();
        let html = render_component_fragment(
            app.executor().dashboard(),
            app.runtime(),
            app.executor(),
            component_id,
            &options,
        )
        .map_err(|err| err.to_string())?;
        Ok(json!({ "html": html }))
    })
}

/// Full dashboard content fragment (layout + all components). Kept for
/// compatibility/fallback; first-class apps use `component` per output.
pub fn render(handle: u64) -> String {
    with_session(handle, |app| {
        let options = app.render_options().clone();
        let html = render_dashboard_fragment(
            app.executor().dashboard(),
            app.runtime(),
            app.executor(),
            &options,
        )
        .map_err(|err| err.to_string())?;
        Ok(json!({ "html": html }))
    })
}

/// Apply a state event (`set_param`, `set_selection`, ...), re-evaluating the
/// executor and returning the new runtime state snapshot.
pub fn event(handle: u64, event_json: &str) -> String {
    let event: StateEvent = match serde_json::from_str(event_json) {
        Ok(event) => event,
        Err(err) => return error(format!("invalid event JSON: {err}")),
    };
    with_session(handle, |app| match app.apply(event) {
        Ok(()) => Ok(json!({ "state": app.runtime().state_json() })),
        Err(err) => Err(err.to_string()),
    })
}

/// Choices for a `search_select` parameter.
pub fn choices(handle: u64, param: &str, query: &str) -> String {
    with_session(handle, |app| {
        let choices = app.choices(param, query).map_err(|err| err.to_string())?;
        Ok(json!({ "choices": choices }))
    })
}

/// Current runtime state snapshot (params + selections).
pub fn state(handle: u64) -> String {
    with_session(handle, |app| Ok(app.runtime().state_json()))
}

/// Export one component in the current session state. Returns the filename,
/// content type and base64-encoded file bytes.
pub fn export_component(handle: u64, component_id: &str, format: &str) -> String {
    with_session(handle, |app| {
        let format = ExportFormat::parse_id(format)
            .ok_or_else(|| format!("unknown export format {format:?}"))?;
        let artifact = app
            .export_component(component_id, format)
            .map_err(|err| err.to_string())?;
        Ok(json!({
            "filename": artifact.filename,
            "content_type": artifact.content_type,
            "bytes_base64": base64_encode(&artifact.bytes),
        }))
    })
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let value = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((value >> 18) & 63) as usize] as char);
        out.push(TABLE[((value >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn scalar_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Build metadata for an already-constructed app (also reused by the legacy
/// worker protocol).
pub fn metadata_for_app<R: Reader>(app: &DashboardApp<R>) -> Result<Value, String> {
    let dashboard = app.executor().dashboard();
    let mut params = serde_json::Map::new();
    for (name, param) in &dashboard.frontmatter.params {
        let mut choices: Vec<String> = param.choices.iter().map(scalar_string).collect();
        if choices.is_empty()
            && let Some(sql) = &param.from
        {
            let rendered = if param.kind == ParamKind::SearchSelect {
                app.runtime()
                    .render_search_choices_sql(name, "")
                    .map_err(|err| err.to_string())?
            } else {
                sql.clone()
            };
            if let Ok(frame) = app.executor().execute_warehouse_sql(&rendered) {
                let columns = frame.get_column_names();
                if let Some(first) = columns.first()
                    && let Ok(column) = frame.column(first)
                {
                    let limit = param.limit.unwrap_or(50) as usize;
                    for row in 0..frame.height().min(limit) {
                        choices.push(value_to_string(column, row));
                    }
                }
            }
        }
        let kind = serde_json::to_value(param.kind).map_err(|err| err.to_string())?;
        params.insert(
            name.clone(),
            json!({
                "kind": kind,
                "label": param.label,
                "default": param.default,
                "choices": choices,
                "min": param.min,
                "max": param.max,
                "step": param.step,
                "min_chars": param.min_chars,
                "limit": param.limit,
            }),
        );
    }
    let (layout, outputs) = layout_spec(dashboard);
    let exports: Vec<Value> = outputs
        .iter()
        .filter_map(|output| {
            let component_id = output.get("component_id")?.as_str()?;
            let output_id = output.get("output_id")?.as_str()?;
            let kind = output.get("kind")?.as_str()?;
            let formats = dash_render::export_formats_for_component_id(dashboard, component_id);
            if formats.is_empty() {
                return None;
            }
            let downloads: Vec<Value> = formats
                .iter()
                .filter(|format| **format != ExportFormat::Png)
                .map(|format| {
                    json!({
                        "format": format.id(),
                        "output_id": format!("dash_export_{}_{}", output_id, format.id()),
                    })
                })
                .collect();
            Some(json!({
                "component_id": component_id,
                "output_id": output_id,
                "kind": kind,
                "formats": formats.iter().map(|format| format.id()).collect::<Vec<_>>(),
                "downloads": downloads,
            }))
        })
        .collect();
    Ok(json!({
        "title": dashboard.frontmatter.title,
        "params": params,
        "selections": dashboard.frontmatter.selections,
        "layout": layout,
        "outputs": outputs,
        "exports": exports,
        "grid_mode": dashboard_uses_grid(dashboard),
        "tab_params": dash_graph::tab_param_map(dashboard),
    }))
}

fn sanitize_id(raw: &str) -> String {
    let mut out = String::from("out_");
    for ch in raw.chars() {
        let ch = if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            ch
        } else {
            '_'
        };
        if ch == '_' && out.ends_with('_') {
            continue;
        }
        out.push(ch);
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

struct LayoutBuilder<'a> {
    outputs: Vec<Value>,
    used_output_ids: BTreeMap<String, usize>,
    dashboard: &'a Dashboard,
}

impl LayoutBuilder<'_> {
    fn output_for(&mut self, component_id: &str, kind: &str, title: Option<&str>) -> String {
        let base = sanitize_id(component_id);
        let count = self.used_output_ids.entry(base.clone()).or_insert(0);
        *count += 1;
        let output_id = if *count == 1 {
            base
        } else {
            format!("{base}_{count}")
        };
        self.outputs.push(json!({
            "output_id": output_id,
            "component_id": component_id,
            "kind": kind,
            "title": title,
        }));
        output_id
    }

    fn nodes(&mut self, nodes: &[LayoutNode], prefix: &str) -> Vec<Value> {
        nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let path = format!("{prefix}[{index}]");
                match node {
                    LayoutNode::Section(section) => {
                        let children = self.nodes(&section.children, &format!("{path}.children"));
                        json!({
                            "kind": "section",
                            "level": section.level,
                            "title": section.title,
                            "classes": section.classes,
                            "attrs": section.attrs,
                            "children": children,
                        })
                    }
                    LayoutNode::Card(card) => {
                        let children = self.nodes(&card.children, &format!("{path}.children"));
                        json!({
                            "kind": "card",
                            "title": card.title,
                            "attrs": card.attrs,
                            "children": children,
                        })
                    }
                    LayoutNode::Group(group) => {
                        let children = self.nodes(&group.children, &format!("{path}.children"));
                        json!({
                            "kind": "group",
                            "id": group.id,
                            "classes": group.classes,
                            "attrs": group.attrs,
                            "children": children,
                        })
                    }
                    LayoutNode::Component(Component::Plot(block)) => {
                        let component_id = block.id.clone().unwrap_or_else(|| path.clone());
                        let output_id =
                            self.output_for(&component_id, "plot", block.title.as_deref());
                        json!({
                            "kind": "plot",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": block.title,
                            "attrs": block.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Table(block)) => {
                        let component_id = block.id.clone().unwrap_or_else(|| path.clone());
                        let output_id =
                            self.output_for(&component_id, "table", block.title.as_deref());
                        json!({
                            "kind": "table",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": block.title,
                            "attrs": block.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Metric(card)) => {
                        let component_id = card.id.clone().unwrap_or_else(|| path.clone());
                        let title = card.title.clone().or_else(|| {
                            self.dashboard
                                .frontmatter
                                .metrics
                                .get(&card.metric)
                                .and_then(|metric| metric.label.clone())
                        });
                        let output_id = self.output_for(&component_id, "metric", title.as_deref());
                        json!({
                            "kind": "metric",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": title,
                            "metric": card.metric,
                            "attrs": card.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Gauge(card)) => {
                        let component_id = card.id.clone().unwrap_or_else(|| path.clone());
                        let output_id =
                            self.output_for(&component_id, "gauge", card.title.as_deref());
                        json!({
                            "kind": "gauge",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": card.title,
                            "attrs": card.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Funnel(block)) => {
                        let component_id = block.id.clone().unwrap_or_else(|| path.clone());
                        let output_id =
                            self.output_for(&component_id, "funnel", block.title.as_deref());
                        json!({
                            "kind": "funnel",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": block.title,
                            "attrs": block.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Pivot(block)) => {
                        let component_id = block.id.clone().unwrap_or_else(|| path.clone());
                        let output_id =
                            self.output_for(&component_id, "pivot", block.title.as_deref());
                        json!({
                            "kind": "pivot",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": block.title,
                            "attrs": block.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Image(block)) => {
                        let component_id = block.id.clone().unwrap_or_else(|| path.clone());
                        let output_id =
                            self.output_for(&component_id, "image", block.title.as_deref());
                        json!({
                            "kind": "image",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": block.title,
                            "attrs": block.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Button(block)) => {
                        let component_id = block.id.clone().unwrap_or_else(|| path.clone());
                        let output_id = self.output_for(
                            &component_id,
                            "button",
                            block.title.as_deref().or(Some(block.label.as_str())),
                        );
                        json!({
                            "kind": "button",
                            "component_id": component_id,
                            "output_id": output_id,
                            "title": block.label,
                            "attrs": block.attrs,
                        })
                    }
                    LayoutNode::Component(Component::Input(input)) => {
                        json!({ "kind": "input", "param": input.param })
                    }
                    LayoutNode::Component(Component::Text(text)) => {
                        json!({ "kind": "text", "text": text.text })
                    }
                    LayoutNode::Component(Component::Code(code)) => {
                        json!({
                            "kind": "code",
                            "language": code.language,
                            "code": code.code,
                            "attrs": code.attrs,
                        })
                    }
                }
            })
            .collect()
    }
}

/// Serializable layout tree + first-class outputs for Shiny R/Python.
pub fn layout_spec(dashboard: &Dashboard) -> (Value, Vec<Value>) {
    let mut builder = LayoutBuilder {
        outputs: Vec::new(),
        used_output_ids: BTreeMap::new(),
        dashboard,
    };
    let nodes = builder.nodes(&dashboard.layout, "layout");
    let outputs = builder.outputs;
    (Value::Array(nodes), outputs)
}

/// Suppress unused-import warning for `ServeError` while keeping the error type
/// visible to binding implementors.
#[allow(dead_code)]
fn _serve_error_is_send(_: &ServeError) {}

#[cfg(test)]
mod tests {
    use dash_q2_adapter::parse_dashboard;
    use serde_json::json;

    use super::*;

    const QMD: &str = r#"---
title: "Retail"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  week: { from: "week" }
  region: { from: "region" }
params:
  region:
    type: select
    label: Region
    from: "SELECT DISTINCT region FROM fct_orders ORDER BY region"
    default: all
  gene:
    type: search_select
    label: Gene
    from: "SELECT gene FROM genes WHERE lower(gene) LIKE '%' || lower({{search.q}}) || '%' ORDER BY gene LIMIT {{search.limit}}"
    default: TP53
    limit: 5
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
    mode: toggle
models:
  sales:
    sql: |
      SELECT week, region, category, revenue, order_id
      FROM fct_orders
      WHERE ({{params.region}} = 'all' OR region = {{params.region}})
    filter_by: [region_pick]
    execution:
      initial: warehouse
      interactions: auto
      materialize: session_cache
      ttl: 15m
      extract:
        max_rows: 100
        max_bytes: 1MB
        allow_browser: true
        columns: [week, region, category, revenue, order_id]
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---

## {.sidebar}

::: {.input param="region"}
:::

::: {.input param="gene"}
:::

## Row {height=60%}

```{ggsql}
#| id: trend
#| title: "Weekly revenue"
SELECT week, region, SUM(revenue) AS revenue FROM {{models.sales}}
GROUP BY week, region
VISUALISE week AS x, revenue AS y, region AS fill
DRAW bar
```

```{ggsql}
#| id: detail
#| title: "Detail"
SELECT region, category, SUM(revenue) AS revenue
FROM {{models.sales}}
GROUP BY region, category
TABULATE region, category, revenue
```

::: {.kpi metric="revenue" title="Revenue"}
:::
"#;

    const INIT_SQL: &str = "
CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL);
INSERT INTO fct_orders VALUES
  ('W1','North','A','o1',100),
  ('W1','North','B','o2',50),
  ('W2','North','A','o3',200),
  ('W2','South','A','o4',75),
  ('W3','South','B','o5',125);
CREATE TABLE genes (gene TEXT);
INSERT INTO genes VALUES ('TP53'),('BRCA1'),('BRCA2');
";

    fn dashboard_json() -> String {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        serde_json::to_string(&dashboard).unwrap()
    }

    fn create_session() -> u64 {
        let response: Value =
            serde_json::from_str(&create(&dashboard_json(), INIT_SQL, "")).unwrap();
        assert_eq!(response["ok"], true, "create: {response}");
        response["handle"].as_u64().unwrap()
    }

    #[test]
    fn session_metadata_layout_outputs_and_component_fragments() {
        let handle = create_session();
        let meta: Value = serde_json::from_str(&metadata(handle)).unwrap();
        assert_eq!(meta["ok"], true, "metadata: {meta}");
        assert_eq!(meta["title"], "Retail");
        assert_eq!(meta["params"]["gene"]["kind"], "search_select");
        assert_eq!(meta["params"]["gene"]["limit"], 5);
        assert_eq!(meta["grid_mode"], false);
        assert_eq!(meta["tab_params"]["main"], json!(["region"]));
        let outputs = meta["outputs"].as_array().unwrap();
        let ids: Vec<&str> = outputs
            .iter()
            .map(|output| output["output_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["out_trend", "out_detail", "out_layout_1_children_2"]
        );
        assert_eq!(outputs[0]["kind"], "plot");
        assert_eq!(outputs[1]["kind"], "table");
        assert_eq!(outputs[2]["kind"], "metric");
        let metric_component_id = outputs[2]["component_id"].as_str().unwrap().to_string();

        // Layout tree carries first-class output ids for components.
        let layout = meta["layout"].as_array().unwrap();
        let row = layout
            .iter()
            .find(|node| node["kind"] == "section" && node["title"] == "Row")
            .unwrap();
        let trend = row["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["kind"] == "plot")
            .unwrap();
        assert_eq!(trend["output_id"], "out_trend");
        assert_eq!(trend["component_id"], "trend");

        let plot: Value = serde_json::from_str(&component(handle, "trend")).unwrap();
        assert_eq!(plot["ok"], true, "plot: {plot}");
        let html = plot["html"].as_str().unwrap();
        assert!(html.contains("data-kind=\"plot\""), "html: {html}");
        assert!(html.contains("data-dash-mark="), "html: {html}");
        assert!(
            html.contains("data-dash-plot-data=\"trend\""),
            "html: {html}"
        );

        let table: Value = serde_json::from_str(&component(handle, "detail")).unwrap();
        assert!(table["html"].as_str().unwrap().contains("<table"));

        // Metric component id falls back to its layout path.
        let metric: Value = serde_json::from_str(&component(handle, &metric_component_id)).unwrap();
        assert_eq!(metric["ok"], true, "metric: {metric}");
        assert!(metric["html"].as_str().unwrap().contains("$550"));
        let destroyed: Value = serde_json::from_str(&destroy(handle)).unwrap();
        assert_eq!(destroyed["ok"], true);
        assert_eq!(
            serde_json::from_str::<Value>(&metadata(handle)).unwrap()["ok"],
            false
        );
    }

    #[test]
    fn events_update_component_outputs_and_choices_work() {
        let handle = create_session();
        let event_json =
            json!({"type": "set_param", "name": "region", "value": "South"}).to_string();
        let response: Value = serde_json::from_str(&event(handle, &event_json)).unwrap();
        assert_eq!(response["ok"], true, "event: {response}");
        assert_eq!(response["state"]["params"]["region"], "South");
        let plot: Value = serde_json::from_str(&component(handle, "trend")).unwrap();
        assert!(
            plot["html"].as_str().unwrap().contains("South"),
            "plot html after param change: {plot}"
        );
        let meta: Value = serde_json::from_str(&metadata(handle)).unwrap();
        let metric_component_id = meta["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|output| output["kind"] == "metric")
            .unwrap()["component_id"]
            .as_str()
            .unwrap()
            .to_string();
        let metric: Value = serde_json::from_str(&component(handle, &metric_component_id)).unwrap();
        assert_eq!(metric["ok"], true, "metric: {metric}");
        assert!(metric["html"].as_str().unwrap().contains("$200"));

        let choices: Value = serde_json::from_str(&choices(handle, "gene", "BR")).unwrap();
        assert_eq!(choices["choices"], json!(["BRCA1", "BRCA2"]));
        let state_response: Value = serde_json::from_str(&state(handle)).unwrap();
        assert_eq!(state_response["params"]["region"], "South");
        let destroyed: Value = serde_json::from_str(&destroy(handle)).unwrap();
        assert_eq!(destroyed["ok"], true);
    }

    #[test]
    fn credentials_supply_uri_placeholders_per_session() {
        let mut dashboard = parse_dashboard(QMD).unwrap();
        dashboard
            .frontmatter
            .sources
            .get_mut("local")
            .unwrap()
            .ggsql_uri = "sqlite://${VIEWER_DB}".into();
        let dashboard_json = serde_json::to_string(&dashboard).unwrap();
        let response: Value = serde_json::from_str(&create(
            &dashboard_json,
            "CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL); CREATE TABLE genes (gene TEXT);",
            r#"{"VIEWER_DB": ":memory:"}"#,
        ))
        .unwrap();
        assert_eq!(response["ok"], true, "create: {response}");
        let handle = response["handle"].as_u64().unwrap();
        // Empty tables are valid for metadata/choices.
        let choices_response: Value = serde_json::from_str(&choices(handle, "gene", "BR")).unwrap();
        assert_eq!(choices_response["ok"], true);
        assert_eq!(choices_response["choices"], json!([]));
        let destroyed: Value = serde_json::from_str(&destroy(handle)).unwrap();
        assert_eq!(destroyed["ok"], true);
        // Missing placeholder is reported instead of falling through.
        let bad: Value = serde_json::from_str(&create(&dashboard_json, "", "{}")).unwrap();
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().unwrap().contains("VIEWER_DB"));
    }
    #[test]
    fn base_dir_embeds_local_images_in_live_component_rendering() {
        let dir = std::env::temp_dir().join(format!(
            "q2dash-bindings-image-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/map.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
        let qmd = r#"---
title: "Image session"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
---
::: {.image id="map" src="assets/map.png" alt="Map" title="Map"}
:::
"#;
        let dashboard = parse_dashboard(qmd).expect("qmd parses");
        let json = serde_json::to_string(&dashboard).unwrap();
        let created: Value = serde_json::from_str(&create_with_base_dir(
            &json,
            "",
            "",
            Some(dir.to_str().unwrap()),
        ))
        .unwrap();
        assert_eq!(created["ok"], true, "create: {created}");
        let handle = created["handle"].as_u64().unwrap();
        let fragment: Value = serde_json::from_str(&component(handle, "map")).unwrap();
        assert_eq!(fragment["ok"], true, "component: {fragment}");
        let html = fragment["html"].as_str().unwrap();
        assert!(html.contains("data:image/png;base64,"), "html: {html}");
        destroy(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metadata_and_session_exports_cover_components_and_formats() {
        let handle = create_session();
        let meta: Value = serde_json::from_str(&metadata(handle)).unwrap();
        let exports = meta["exports"].as_array().unwrap();
        assert_eq!(exports.len(), 3, "exports: {exports:?}");
        let trend = exports
            .iter()
            .find(|entry| entry["component_id"] == "trend")
            .unwrap();
        assert_eq!(
            trend["formats"],
            json!(["svg", "pdf", "png", "csv", "xlsx"])
        );
        let downloads = trend["downloads"].as_array().unwrap();
        assert_eq!(downloads.len(), 4);
        assert_eq!(downloads[0]["format"], "svg");
        assert_eq!(downloads[0]["output_id"], "dash_export_out_trend_svg");
        assert!(downloads.iter().all(|download| download["format"] != "png"));
        let metric = exports
            .iter()
            .find(|entry| entry["kind"] == "metric")
            .unwrap();
        assert_eq!(metric["formats"], json!(["csv", "xlsx"]));

        let exported: Value =
            serde_json::from_str(&export_component(handle, "detail", "csv")).unwrap();
        assert_eq!(exported["ok"], true, "export: {exported}");
        assert_eq!(exported["filename"], "retail-detail.csv");
        assert_eq!(exported["content_type"], "text/csv; charset=utf-8");
        assert!(
            exported["bytes_base64"]
                .as_str()
                .unwrap()
                .starts_with("cmVnaW9uLGNhdGVnb3J5LHJldmVudWUK"),
            "exported: {exported}"
        );
        let png: Value = serde_json::from_str(&export_component(handle, "trend", "png")).unwrap();
        assert_eq!(png["ok"], false);
        assert!(png["error"].as_str().unwrap().contains("browser"));
        let bad_format: Value =
            serde_json::from_str(&export_component(handle, "trend", "tiff")).unwrap();
        assert_eq!(bad_format["ok"], false);
        destroy(handle);
    }
}
