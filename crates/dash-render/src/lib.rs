use std::collections::BTreeMap;

use dash_exec::{ChangeKind, ExecError, Executor};
use dash_ir::{
    CardNode, Component, Dashboard, GgsqlBlock, GroupNode, LayoutNode, Metric, SectionNode,
};
use dash_runtime::{Runtime, RuntimeError};
use ggsql::array_util::value_to_string;
use ggsql::reader::Reader;
use ggsql::writer::{HtmlWriter, SvgWriter, Writer};

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("execution error: {0}")]
    Exec(#[from] ExecError),
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("ggsql error: {0}")]
    Ggsql(String),
    #[error("could not read metric value for {0:?}")]
    MetricValue(String),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Rendering options.
#[derive(Debug, Clone, Default)]
pub struct RenderOptions {
    /// Render a visible "Execution plan" panel in the HTML output.
    pub debug_plan: bool,
    /// Enable the server-backed event script (inputs + selection clicks) that
    /// talks to a `dash-serve` backend at `/api/state`.
    pub interactive: bool,
    /// Enable the client-side WASM runtime: base URL containing
    /// `dash_wasm.wasm`, `dash-client.mjs` and `ggsql-wasm/`. When set, the
    /// embedded extracts are queried/rendered in the browser instead of
    /// posting events to a server.
    pub client_assets: Option<String>,
}

/// Render the whole dashboard to a standalone HTML document. Evaluates the
/// planner for the initial load (no interaction yet) and renders the result.
pub fn render_dashboard<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    reader: &R,
) -> Result<String, RenderError> {
    render_dashboard_with_options(dashboard, runtime, reader, &RenderOptions::default())
}

/// Like [`render_dashboard`] with options.
pub fn render_dashboard_with_options<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    reader: &R,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let mut executor = Executor::new(dashboard, reader)?;
    executor.evaluate(runtime, ChangeKind::Initial)?;
    render_dashboard_with_executor(dashboard, runtime, &executor, options)
}

/// Render using an already-evaluated [`Executor`] (e.g. after a selection or
/// parameter change).
pub fn render_dashboard_with_executor<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let title = dashboard
        .frontmatter
        .title
        .clone()
        .unwrap_or_else(|| "Dashboard".to_string());
    let subtitle = dashboard
        .frontmatter
        .subtitle
        .as_ref()
        .map(|sub| format!("<p class=\"subtitle\">{}</p>", escape_html(sub)))
        .unwrap_or_default();

    // Top-level nodes: sections with class `sidebar` become an aside, the
    // rest goes into the content column.
    let (sidebars, content): (Vec<&LayoutNode>, Vec<&LayoutNode>) =
        dashboard.layout.iter().partition(|node| is_sidebar(node));

    let sidebar_html = if sidebars.is_empty() {
        String::new()
    } else {
        let inner = sidebars
            .iter()
            .map(|node| render_node(dashboard, runtime, executor, node, false, options))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
        format!("<aside class=\"sidebar\">{inner}</aside>")
    };

    let content_html = content
        .iter()
        .map(|node| render_node(dashboard, runtime, executor, node, false, options))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");

    let extras = render_embeds(dashboard, executor, options)?;

    Ok(format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{}</title>\n<style>{CSS}</style>\n</head>\n<body>\n\
         <header class=\"dash-header\"><h1>{}</h1>{}</header>\n\
         <div class=\"layout\">{}{}<main class=\"content\">{}</main></div>\n\
         {}\n</body>\n</html>\n",
        escape_html(&title),
        escape_html(&title),
        subtitle,
        sidebar_html,
        if sidebar_html.is_empty() { "" } else { "\n" },
        content_html,
        extras
    ))
}

/// Render only the main content area of the dashboard (no header, sidebar,
/// form controls, scripts or embedded JSON). Used by the Shiny target, where
/// Shiny owns the session, inputs and reloading of the content output.
pub fn render_dashboard_fragment<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let content = dashboard
        .layout
        .iter()
        .filter(|node| !is_sidebar(node))
        .map(|node| render_node(dashboard, runtime, executor, node, false, options))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    Ok(format!("<div class=\"content\">{content}</div>"))
}

/// Stylesheet used by the renderer (also embedded in generated Shiny apps).
pub fn dashboard_css() -> &'static str {
    CSS
}

fn render_embeds<R: Reader>(
    dashboard: &Dashboard,
    executor: &Executor<R>,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let mut out = String::new();
    if !executor.extracts().is_empty() {
        let json = serde_json::to_string(executor.extracts())?.replace('<', "\\u003c");
        out.push_str(&format!(
            "<script type=\"application/json\" id=\"dash-extracts\">{json}</script>\n"
        ));
    }
    let dashboard_json = serde_json::to_string(dashboard)?.replace('<', "\\u003c");
    out.push_str(&format!(
        "<script type=\"application/json\" id=\"dash-dashboard\">{dashboard_json}</script>\n"
    ));
    let selections =
        serde_json::to_string(&dashboard.frontmatter.selections)?.replace('<', "\\u003c");
    out.push_str(&format!(
        "<script type=\"application/json\" id=\"dash-selections\">{selections}</script>\n"
    ));
    let client_mode = options.client_assets.is_some();
    if options.interactive || client_mode {
        out.push_str("<div class=\"dash-toolbar\"><button type=\"button\" data-clear-selections>Clear selections</button></div>\n");
    }
    if let Some(base) = &options.client_assets {
        out.push_str(&render_client_script(base, options.interactive));
    } else if options.interactive {
        out.push_str(&format!("<script>{INTERACTIVE_JS}</script>\n"));
    }
    if let Some(plan) = executor.last_plan() {
        let payload = serde_json::json!({ "explain": plan.explain() });
        let json = serde_json::to_string(&payload)?.replace('<', "\\u003c");
        out.push_str(&format!(
            "<script type=\"application/json\" id=\"dash-plan\">{json}</script>\n"
        ));
        if options.debug_plan {
            out.push_str(&format!(
                "<details class=\"plan-debug\"><summary>Execution plan</summary><pre>{}</pre></details>\n",
                escape_html(&plan.explain())
            ));
        }
    }
    Ok(out)
}

const CSS: &str = r#"
:root { color-scheme: light; }
* { box-sizing: border-box; }
body { margin: 0; padding: 24px; font-family: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif; background: #f4f6f8; color: #1f2933; }
.dash-header { margin-bottom: 20px; }
.dash-header h1 { margin: 0; font-size: 1.6rem; }
.dash-header .subtitle { margin: 4px 0 0; color: #5b6773; }
.layout { display: flex; gap: 20px; align-items: flex-start; }
.sidebar { flex: 0 0 240px; background: #fff; border: 1px solid #dde2e7; border-radius: 10px; padding: 16px; display: flex; flex-direction: column; gap: 14px; }
.content { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 18px; }
.row { display: flex; gap: 18px; align-items: stretch; flex-wrap: wrap; }
.col { display: flex; flex-direction: column; gap: 18px; min-width: 0; }
.card { background: #fff; border: 1px solid #dde2e7; border-radius: 10px; padding: 16px; box-shadow: 0 1px 2px rgba(15, 23, 42, 0.04); overflow: auto; flex: 1; min-width: 0; }
.card h3 { margin: 0 0 12px; font-size: 1rem; }
.kpi-card { display: flex; flex-direction: column; justify-content: center; min-height: 96px; }
.kpi-label { font-size: 0.85rem; color: #5b6773; text-transform: uppercase; letter-spacing: 0.04em; }
.kpi-value { font-size: 2rem; font-weight: 700; margin-top: 6px; }
.plot-card svg { max-width: 100%; height: auto; display: block; margin: 0 auto; }
.input-placeholder label { display: block; font-size: 0.85rem; font-weight: 600; margin-bottom: 4px; }
.input-placeholder select { width: 100%; padding: 6px 8px; border: 1px solid #cfd6dc; border-radius: 6px; background: #fff; }
.input-placeholder input[type="text"], .input-placeholder input[type="search"], .input-placeholder input[type="date"] { width: 100%; padding: 6px 8px; border: 1px solid #cfd6dc; border-radius: 6px; }
.range-row { display: flex; align-items: center; gap: 8px; }
.range-row input[type="range"] { flex: 1; }
.date-range { display: flex; align-items: center; gap: 6px; }
.date-range input[type="date"] { flex: 1; min-width: 0; }
.text-card p { margin: 0; white-space: pre-wrap; }
.error { color: #b42318; background: #fef3f2; border: 1px solid #fecdca; border-radius: 6px; padding: 10px; }
table { border-collapse: collapse; }
.dash-toolbar { margin-top: 12px; }
.dash-toolbar button { padding: 6px 10px; border-radius: 6px; border: 1px solid #cfd6dc; background: #fff; cursor: pointer; }
.plan-debug { margin-top: 20px; background: #fff; border: 1px solid #dde2e7; border-radius: 10px; padding: 12px 16px; }
.plan-debug pre { margin: 8px 0 0; white-space: pre-wrap; font-size: 0.85rem; }
@media (max-width: 900px) { .layout { flex-direction: column; } .sidebar { flex: 1 1 auto; width: 100%; } .row { flex-direction: column; } }
"#;

const INTERACTIVE_JS: &str = r#"
(function () {
  const selections = JSON.parse(document.getElementById('dash-selections').textContent || '{}');
  async function post(payload) {
    const response = await fetch('/api/state', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload)
    });
    if (!response.ok) {
      console.error(await response.text());
      return;
    }
    window.location.reload();
  }
  function paramValue(target) {
    if (target.matches('select[multiple]')) {
      return Array.from(target.selectedOptions).map((option) => option.value);
    }
    if (target.matches('input[type="checkbox"]')) {
      return target.checked;
    }
    if (target.matches('input[type="number"], input[type="range"]')) {
      return Number(target.value);
    }
    if (target.matches('input[type="date"][data-param-part]')) {
      const container = target.closest('.input-placeholder');
      if (container) {
        return Array.from(container.querySelectorAll('input[type="date"][data-param]')).map(
          (element) => element.value
        );
      }
    }
    return target.value;
  }
  document.addEventListener('change', (event) => {
    const target = event.target;
    if (target && target.matches && target.matches('select[data-param], input[data-param]')) {
      if (target.matches('input[type="range"]')) {
        const output = target.parentElement && target.parentElement.querySelector('output');
        if (output) output.textContent = target.value;
      }
      post({ type: 'set_param', name: target.dataset.param, value: paramValue(target) });
    }
  });
  document.addEventListener('click', (event) => {
    const target = event.target;
    if (!target || !target.closest) return;
    if (target.closest('[data-clear-selections]')) {
      post({ type: 'clear_selections' });
      return;
    }
    const cell = target.closest('td');
    const table = cell && cell.closest('table');
    if (!cell || !table) return;
    const headers = Array.from(table.querySelectorAll('thead th')).map((th) => th.textContent.trim());
    const column = headers[cell.cellIndex];
    if (!column) return;
    const value = cell.textContent.trim();
    for (const [name, selection] of Object.entries(selections)) {
      if (Array.isArray(selection.dimensions) && selection.dimensions.includes(column)) {
        post({ type: 'set_selection', name, columns: [column], rows: [[value]] });
        return;
      }
    }
  });
})();
"#;

fn render_client_script(asset_base: &str, hybrid: bool) -> String {
    let base = asset_base.trim_end_matches('/');
    let ggsql_url =
        serde_json::to_string(&format!("{base}/ggsql-wasm/ggsql.js")).unwrap_or_default();
    let client_url = serde_json::to_string(&format!("{base}/dash-client.mjs")).unwrap_or_default();
    let wasm_url = serde_json::to_string(&format!("{base}/dash_wasm.wasm")).unwrap_or_default();
    let fonts_url = serde_json::to_string(&format!("{base}/ggsql-wasm/fonts/")).unwrap_or_default();
    let template = r#"<script type="module">
import initGgsql, { GgsqlContext, registerDefaultFonts } from __GGSQL__;
import { ClientDashboard, bindDashboardDom } from __CLIENT__;
try {
  const wasmBytes = await (await fetch(__WASM__)).arrayBuffer();
  const { instance } = await WebAssembly.instantiate(wasmBytes, {});
  await initGgsql();
  await registerDefaultFonts(__FONTS__);
  const dashboard = JSON.parse(document.getElementById("dash-dashboard").textContent);
  const extracts = JSON.parse(document.getElementById("dash-extracts").textContent || "{}");
  const ctx = new GgsqlContext();
  const client = new ClientDashboard({ wasm: instance.exports, ggsqlContext: ctx, dashboard, extracts });
  const hybrid = __HYBRID__;
  const options = hybrid ? {
    onParam: async (name, value) => {
      const response = await fetch("/api/state", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ type: "set_param", name, value })
      });
      if (!response.ok) {
        console.error(await response.text());
        return false;
      }
      window.location.reload();
      return true;
    }
  } : {};
  bindDashboardDom(client, document, options);
} catch (error) {
  console.error("dash-wasm client failed", error);
}
</script>
"#;
    template
        .replace("__GGSQL__", &ggsql_url)
        .replace("__CLIENT__", &client_url)
        .replace("__WASM__", &wasm_url)
        .replace("__FONTS__", &fonts_url)
        .replace("__HYBRID__", if hybrid { "true" } else { "false" })
}

fn is_sidebar(node: &LayoutNode) -> bool {
    matches!(node, LayoutNode::Section(section) if section.classes.iter().any(|c| c == "sidebar"))
}

/// Runtime keys components by their explicit `id` or, when absent, by their
/// layout path (e.g. `layout[1].children[0]`). Find the key for `block`.
fn component_key_for_block(dashboard: &Dashboard, target: &GgsqlBlock) -> Option<String> {
    fn walk(nodes: &[LayoutNode], prefix: &str, target: &GgsqlBlock) -> Option<String> {
        for (index, node) in nodes.iter().enumerate() {
            let path = format!("{prefix}[{index}]");
            match node {
                LayoutNode::Section(section) => {
                    if let Some(found) =
                        walk(&section.children, &format!("{path}.children"), target)
                    {
                        return Some(found);
                    }
                }
                LayoutNode::Card(card) => {
                    if let Some(found) = walk(&card.children, &format!("{path}.children"), target) {
                        return Some(found);
                    }
                }
                LayoutNode::Group(group) => {
                    if let Some(found) = walk(&group.children, &format!("{path}.children"), target)
                    {
                        return Some(found);
                    }
                }
                LayoutNode::Component(Component::Plot(block) | Component::Table(block)) => {
                    if block == target {
                        return Some(block.id.clone().unwrap_or(path));
                    }
                }
                LayoutNode::Component(_) => {}
            }
        }
        None
    }
    walk(&dashboard.layout, "layout", target)
}

fn render_node<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    node: &LayoutNode,
    in_card: bool,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    match node {
        LayoutNode::Section(section) => {
            render_section(dashboard, runtime, executor, section, options)
        }
        LayoutNode::Card(card) => render_card(dashboard, runtime, executor, card, options),
        LayoutNode::Group(group) => render_group(dashboard, runtime, executor, group, options),
        LayoutNode::Component(component) => {
            render_component(dashboard, runtime, executor, component, in_card, options)
        }
    }
}

fn render_section<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    section: &SectionNode,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let children = section
        .children
        .iter()
        .map(|child| render_node(dashboard, runtime, executor, child, false, options))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");

    if section.classes.iter().any(|c| c == "sidebar") {
        return Ok(format!("<div class=\"sidebar-inner\">{children}</div>"));
    }

    let style = section
        .attrs
        .get("width")
        .map(|width| format!(" style=\"flex: 0 0 {}\"", escape_attr(width)))
        .unwrap_or_default();

    match section.level {
        1 => {
            let title = if section.title.trim().is_empty() {
                String::new()
            } else {
                format!("<h2>{}</h2>", escape_html(&section.title))
            };
            Ok(format!(
                "<section class=\"page\">{title}{children}</section>"
            ))
        }
        2 => Ok(format!(
            "<div class=\"row\" data-height=\"{}\">{children}</div>",
            escape_attr(
                section
                    .attrs
                    .get("height")
                    .map(String::as_str)
                    .unwrap_or("")
            )
        )),
        3 => Ok(format!("<div class=\"col\"{style}>{children}</div>")),
        level => Ok(format!(
            "<section class=\"level-{level}\">{children}</section>"
        )),
    }
}

fn render_group<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    group: &GroupNode,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let children = group
        .children
        .iter()
        .map(|child| render_node(dashboard, runtime, executor, child, false, options))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    let classes = group.classes.join(" ");
    Ok(format!(
        "<div class=\"group {}\">{children}</div>",
        escape_attr(&classes)
    ))
}

fn render_card<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    card: &CardNode,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let children = card
        .children
        .iter()
        .map(|child| render_node(dashboard, runtime, executor, child, true, options))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    let title = card
        .title
        .as_ref()
        .map(|title| format!("<h3>{}</h3>", escape_html(title)))
        .unwrap_or_default();
    Ok(format!("<div class=\"card\">{title}{children}</div>"))
}

fn render_component<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    component: &Component,
    in_card: bool,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    match component {
        Component::Plot(block) => render_ggsql_plot(dashboard, runtime, executor, block, in_card),
        Component::Table(block) => render_ggsql_table(dashboard, runtime, executor, block, in_card),
        Component::Metric(card) => {
            let value = metric_value(dashboard, runtime, executor, &card.metric)?;
            let title = card
                .title
                .clone()
                .or_else(|| {
                    dashboard
                        .frontmatter
                        .metrics
                        .get(&card.metric)
                        .and_then(|metric| metric.label.clone())
                })
                .unwrap_or_else(|| card.metric.clone());
            let format_attr = dashboard
                .frontmatter
                .metrics
                .get(&card.metric)
                .and_then(|metric| metric.format.clone())
                .unwrap_or_default();
            let inner = format!(
                "<div class=\"metric-output\" data-kind=\"metric\" data-metric=\"{}\" data-format=\"{}\"><div class=\"kpi-label\">{}</div><div class=\"kpi-value\" data-kpi-value>{}</div></div>",
                escape_attr(&card.metric),
                escape_attr(&format_attr),
                escape_html(&title),
                escape_html(&value)
            );
            if in_card {
                Ok(inner)
            } else {
                Ok(format!("<div class=\"card kpi-card\">{inner}</div>"))
            }
        }
        Component::Input(input) => render_input(dashboard, executor, input, options),
        Component::Text(text) => {
            let inner = format!("<p>{}</p>", escape_html(&text.text));
            if in_card {
                Ok(inner)
            } else {
                Ok(format!("<div class=\"card text-card\">{inner}</div>"))
            }
        }
        Component::Code(code) => {
            let inner = format!(
                "<pre><code class=\"language-{}\">{}</code></pre>",
                escape_attr(&code.language),
                escape_html(&code.code)
            );
            if in_card {
                Ok(inner)
            } else {
                Ok(format!("<div class=\"card\">{inner}</div>"))
            }
        }
    }
}

fn render_ggsql_plot<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    block: &GgsqlBlock,
    in_card: bool,
) -> Result<String, RenderError> {
    let id = block
        .id
        .clone()
        .or_else(|| component_key_for_block(dashboard, block))
        .unwrap_or_else(|| "plot".to_string());
    let query = executor.component_query(runtime, &id)?;
    let spec = executor.execute_resolved(&query)?;
    let width = attr_dimension(&block.attrs, "width", 900);
    let height = attr_dimension(&block.attrs, "height", 420);
    let svg = SvgWriter::new(width, height, 96.0)
        .id_prefix(format!("{id}-"))
        .render(&spec)
        .map_err(|err| RenderError::Ggsql(err.to_string()))?;
    let title = block
        .title
        .as_ref()
        .map(|title| format!("<h3>{}</h3>", escape_html(title)))
        .unwrap_or_default();
    let output = format!(
        "<div class=\"component-output\" data-kind=\"plot\" data-component=\"{}\" data-width=\"{}\" data-height=\"{}\">{svg}</div>",
        escape_attr(&id),
        width,
        height
    );
    if in_card {
        Ok(format!("{title}{output}"))
    } else {
        Ok(format!(
            "<div class=\"card plot-card\">{title}{output}</div>"
        ))
    }
}

fn render_ggsql_table<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    block: &GgsqlBlock,
    in_card: bool,
) -> Result<String, RenderError> {
    let id = block
        .id
        .clone()
        .or_else(|| component_key_for_block(dashboard, block))
        .unwrap_or_else(|| "table".to_string());
    let query = executor.component_query(runtime, &id)?;
    let spec = executor.execute_resolved(&query)?;
    let html = HtmlWriter::new()
        .render(&spec)
        .map_err(|err| RenderError::Ggsql(err.to_string()))?;
    let title = block
        .title
        .as_ref()
        .map(|title| format!("<h3>{}</h3>", escape_html(title)))
        .unwrap_or_default();
    let output = format!(
        "<div class=\"component-output\" data-kind=\"table\" data-component=\"{}\">{html}</div>",
        escape_attr(&id)
    );
    if in_card {
        Ok(format!("{title}{output}"))
    } else {
        Ok(format!(
            "<div class=\"card table-card\">{title}{output}</div>"
        ))
    }
}

fn json_scalar_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn render_input<R: Reader>(
    dashboard: &Dashboard,
    executor: &Executor<R>,
    input: &dash_ir::InputControl,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let Some(param) = dashboard.frontmatter.params.get(&input.param) else {
        return Ok(format!(
            "<div class=\"error\">Unknown parameter {}</div>",
            escape_html(&input.param)
        ));
    };
    let label = param.label.clone().unwrap_or_else(|| input.param.clone());
    let param_name_raw = input.param.clone();
    let param_name = escape_attr(&param_name_raw);
    let control_id = format!("control-{}", escape_attr(&param_name_raw));
    let disabled = if options.interactive { "" } else { " disabled" };

    let mut choices: Vec<String> = param.choices.iter().map(json_scalar_string).collect();
    if choices.is_empty() {
        if let Some(sql) = &param.from {
            if let Ok(df) = executor.execute_warehouse_sql(sql) {
                if let Ok(column) = df.column(&df.get_column_names()[0]) {
                    for row in 0..df.height() {
                        choices.push(value_to_string(column, row));
                    }
                }
            }
        }
    }
    let selected_values: Vec<String> = match &param.default {
        Some(serde_json::Value::Array(items)) => items.iter().map(json_scalar_string).collect(),
        Some(value) => vec![json_scalar_string(value)],
        None => Vec::new(),
    };
    let selected = selected_values.first().cloned().unwrap_or_default();
    let is_selected = |choice: &String| selected_values.iter().any(|value| value == choice);
    let option_tags = choices
        .iter()
        .map(|choice| {
            let selected_attr = if is_selected(choice) { " selected" } else { "" };
            format!(
                "<option value=\"{}\"{}>{}</option>",
                escape_attr(choice),
                selected_attr,
                escape_html(choice)
            )
        })
        .collect::<Vec<_>>()
        .join("");
    let label_html = escape_html(&label);

    let body = match param.kind {
        dash_ir::ParamKind::Select => format!(
            "<label for=\"{control_id}\">{label_html}</label><select id=\"{control_id}\" data-param=\"{param_name}\"{disabled}>{option_tags}</select>"
        ),
        dash_ir::ParamKind::MultiSelect => format!(
            "<label for=\"{control_id}\">{label_html}</label><select id=\"{control_id}\" data-param=\"{param_name}\" multiple size=\"4\"{disabled}>{option_tags}</select>"
        ),
        dash_ir::ParamKind::Slider => {
            let min = param.min.unwrap_or(0.0);
            let max = param.max.unwrap_or(100.0);
            let step = param.step.unwrap_or(1.0);
            let value = if selected.is_empty() {
                min.to_string()
            } else {
                selected.clone()
            };
            format!(
                "<label for=\"{control_id}\">{label_html}</label><div class=\"range-row\"><input id=\"{control_id}\" type=\"range\" data-param=\"{param_name}\" min=\"{min}\" max=\"{max}\" step=\"{step}\" value=\"{value}\"{disabled}><output for=\"{control_id}\">{value}</output></div>"
            )
        }
        dash_ir::ParamKind::Toggle => {
            let checked = if selected == "true" { " checked" } else { "" };
            format!(
                "<label class=\"toggle\"><input id=\"{control_id}\" type=\"checkbox\" data-param=\"{param_name}\"{checked}{disabled}> <span>{label_html}</span></label>"
            )
        }
        dash_ir::ParamKind::Search => format!(
            "<label for=\"{control_id}\">{label_html}</label><input id=\"{control_id}\" type=\"search\" data-param=\"{param_name}\" value=\"{}\"{disabled}>",
            escape_attr(&selected)
        ),
        dash_ir::ParamKind::Text => format!(
            "<label for=\"{control_id}\">{label_html}</label><input id=\"{control_id}\" type=\"text\" data-param=\"{param_name}\" value=\"{}\"{disabled}>",
            escape_attr(&selected)
        ),
        dash_ir::ParamKind::DateRange => {
            let start = selected_values.first().cloned().unwrap_or_default();
            let finish = selected_values.get(1).cloned().unwrap_or_default();
            format!(
                "<label for=\"{control_id}-start\">{label_html}</label><div class=\"date-range\"><input id=\"{control_id}-start\" type=\"date\" data-param=\"{param_name}\" data-param-part=\"start\" value=\"{}\"{disabled}><span>to</span><input id=\"{control_id}-end\" type=\"date\" data-param=\"{param_name}\" data-param-part=\"end\" value=\"{}\"{disabled}></div>",
                escape_attr(&start),
                escape_attr(&finish)
            )
        }
    };
    Ok(format!("<div class=\"input-placeholder\">{body}</div>"))
}

fn metric_value<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    name: &str,
) -> Result<String, RenderError> {
    let query = executor.metric_query(runtime, name)?;
    let df = executor.execute_sql_query(&query)?;
    if df.height() == 0 || df.width() == 0 {
        return Err(RenderError::MetricValue(name.to_string()));
    }
    let column = df
        .column(&df.get_column_names()[0])
        .map_err(|err| RenderError::Ggsql(err.to_string()))?;
    let raw = value_to_string(column, 0);
    let metric: Option<&Metric> = dashboard.frontmatter.metrics.get(name);
    Ok(format_metric(
        &raw,
        metric.and_then(|m| m.format.as_deref()),
    ))
}

fn format_metric(raw: &str, format: Option<&str>) -> String {
    if raw.trim().is_empty() || raw == "NULL" || raw == "null" {
        return "—".to_string();
    }
    let Ok(value) = raw.trim().parse::<f64>() else {
        return raw.to_string();
    };
    match format {
        Some("usd") | Some("currency") => {
            let sign = if value < 0.0 { "-" } else { "" };
            let abs = value.abs();
            if (abs.fract()).abs() < 1e-9 {
                format!("{sign}${}", with_commas(&format!("{abs:.0}")))
            } else {
                format!("{sign}${}", with_commas(&format!("{abs:.2}")))
            }
        }
        Some("int") => format!(
            "{}{}",
            if value < 0.0 { "-" } else { "" },
            with_commas(&format!("{:.0}", value.abs()))
        ),
        Some("percent") => format!("{:.1}%", value * 100.0),
        _ => raw.to_string(),
    }
}

fn with_commas(number: &str) -> String {
    let (int_part, frac_part) = match number.split_once('.') {
        Some((int_part, frac_part)) => (int_part, Some(frac_part)),
        None => (number, None),
    };
    let mut out = String::new();
    for (index, ch) in int_part.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    let mut grouped: String = out.chars().rev().collect();
    if let Some(frac) = frac_part {
        grouped.push('.');
        grouped.push_str(frac);
    }
    grouped
}

fn attr_dimension(attrs: &BTreeMap<String, String>, key: &str, default: u32) -> u32 {
    attrs
        .get(key)
        .and_then(|value| {
            let digits = value
                .trim()
                .trim_end_matches("px")
                .trim()
                .parse::<u32>()
                .ok()?;
            Some(digits)
        })
        .unwrap_or(default)
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn escape_attr(input: &str) -> String {
    escape_html(input)
}

#[cfg(test)]
mod tests {
    use dash_exec::{ChangeKind, Executor, Placement};
    use dash_q2_adapter::parse_dashboard;
    use dash_semantics::validate;
    use ggsql::reader::SqliteReader;

    use super::*;

    const QMD: &str = r#"---
title: "Retail"
sources:
  local:
    reader: "sqlite://:memory:"
dimensions:
  week: { from: "week" }
  region: { from: "region" }
params:
  region:
    type: select
    label: Region
    from: "SELECT DISTINCT region FROM fct_orders ORDER BY region"
    default: North
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
models:
  sales:
    sql: |
      SELECT week, region, category, revenue, order_id
      FROM fct_orders
      WHERE 1 = 1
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
  orders:
    model: sales
    expr: "count(distinct order_id)"
    format: int
    label: Orders
---

## {.sidebar}

::: {.input param="region"}
:::

## Row {height=16%}

::: {.kpi metric="revenue" title="Revenue"}
:::

::: {.kpi metric="orders" title="Orders"}
:::

## Row {height=60%}

### Column {width=60%}

```{ggsql}
#| id: trend
#| title: "Weekly revenue"
SELECT week, region, SUM(revenue) AS revenue FROM {{models.sales}}
GROUP BY week, region
VISUALISE week AS x, revenue AS y, region AS fill
DRAW bar
```

### Column {width=40%}

```{ggsql}
#| id: detail
#| title: "Detail by region"
SELECT region, category, SUM(revenue) AS revenue, COUNT(DISTINCT order_id) AS orders
FROM {{models.sales}}
GROUP BY region, category
TABULATE region, category, revenue, orders
FORMAT revenue LABEL * => '{:num %.0f}'
```
"#;

    fn memory_reader() -> SqliteReader {
        let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        reader
            .execute_sql(
                "CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL)",
            )
            .unwrap();
        reader
            .execute_sql(
                "INSERT INTO fct_orders VALUES
                 ('2026-01-05','North','A','o1',100),
                 ('2026-01-05','North','B','o2',50),
                 ('2026-01-12','North','A','o3',200),
                 ('2026-01-12','South','A','o4',75),
                 ('2026-01-19','South','B','o5',125)",
            )
            .unwrap();
        reader
    }

    #[test]
    fn renders_static_dashboard_html() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let report = validate(&dashboard);
        assert!(
            report.is_valid(),
            "invalid dashboard: {:#?}",
            report.diagnostics
        );
        let runtime = Runtime::new(dashboard.clone());
        let reader = memory_reader();

        let html = render_dashboard(&dashboard, &runtime, &reader).expect("render works");
        assert!(html.contains("<!DOCTYPE html>"), "html: {html}");
        assert!(html.contains("Retail"), "html: {html}");
        assert!(html.contains("<svg"), "plot should render as svg: {html}");
        assert!(html.contains("<table"), "table should render: {html}");
        assert!(html.contains("Weekly revenue"), "html: {html}");
        assert!(html.contains("Detail by region"), "html: {html}");
        // No selection active yet: revenue 550, orders 5.
        assert!(html.contains("$550"), "KPI revenue: {html}");
        assert!(html.contains(">5<"), "KPI orders: {html}");
        // Region input rendered with choices from the database.
        assert!(html.contains("North"), "input choices: {html}");
        assert!(html.contains("South"), "input choices: {html}");
    }

    #[test]
    fn selection_filters_targets_but_not_source_plot() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let mut runtime = Runtime::new(dashboard.clone());
        let reader = memory_reader();

        let relation = dash_pred::Relation::new(
            vec!["region".into()],
            vec![vec![dash_pred::Literal::String("South".into())]],
        )
        .unwrap();
        runtime
            .set_selection("region_pick", dash_pred::SelectionValue::Tuples(relation))
            .unwrap();

        let source_sql = runtime.render_component_query("trend").unwrap();
        assert!(
            !source_sql.contains("_dash_base"),
            "source sql: {source_sql}"
        );
        let detail_sql = runtime.render_component_query("detail").unwrap();
        assert!(
            detail_sql.contains("_dash_base"),
            "detail sql: {detail_sql}"
        );
        assert!(
            detail_sql.contains("region IN ('South')"),
            "detail sql: {detail_sql}"
        );

        let html = render_dashboard(&dashboard, &runtime, &reader).expect("render works");
        // Tables and KPIs consuming the filtered model only see South:
        // South rows are 75 (A) and 125 (B); revenue KPI is 200, orders 2.
        assert!(
            html.contains(">75</td>"),
            "detail table should show South row A: {html}"
        );
        assert!(
            html.contains(">125</td>"),
            "detail table should show South row B: {html}"
        );
        assert!(
            html.contains("$200"),
            "filtered revenue KPI should be 200: {html}"
        );
        assert!(
            !html.contains(">300</td>"),
            "filtered table should not include North totals: {html}"
        );
        assert!(
            !html.contains("$550"),
            "filtered KPI should not include unfiltered total: {html}"
        );
    }

    #[test]
    fn executor_uses_cache_and_embeds_plan_and_extracts() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let mut runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();

        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        assert!(executor.cache().has("sales"));
        assert!(executor.extracts().contains_key("sales"));

        let relation = dash_pred::Relation::new(
            vec!["region".into()],
            vec![vec![dash_pred::Literal::String("South".into())]],
        )
        .unwrap();
        runtime
            .set_selection("region_pick", dash_pred::SelectionValue::Tuples(relation))
            .unwrap();
        let plan = executor.evaluate(&runtime, ChangeKind::Selection).unwrap();
        assert_eq!(plan.model("sales").unwrap().placement, Placement::Browser);
        assert_eq!(executor.placements()["sales"], Placement::Browser);

        let html = render_dashboard_with_executor(
            &dashboard,
            &runtime,
            &executor,
            &RenderOptions {
                debug_plan: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(html.contains("id=\"dash-extracts\""), "html: {html}");
        assert!(html.contains("id=\"dash-plan\""), "html: {html}");
        assert!(html.contains("Execution plan"), "html: {html}");
        assert!(html.contains("sales: browser"), "html: {html}");
        assert!(
            html.contains(">75</td>") && html.contains(">125</td>"),
            "filtered table should show South rows: {html}"
        );
        assert!(html.contains("$200"), "filtered KPI should be 200: {html}");

        let marker = "id=\"dash-extracts\">";
        let start = html.find(marker).unwrap() + marker.len();
        let end = html[start..].find("</script>").unwrap() + start;
        let json = &html[start..end];
        assert!(json.contains("South"), "extract json: {json}");
        assert!(json.contains("\"row_count\":5"), "extract json: {json}");
    }

    #[test]
    fn client_mode_embeds_dashboard_dom_hooks_and_wasm_module_script() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();

        let html = render_dashboard_with_executor(
            &dashboard,
            &runtime,
            &executor,
            &RenderOptions {
                client_assets: Some("/assets".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(html.contains("id=\"dash-dashboard\""), "html: {html}");
        assert!(
            html.contains(
                "data-kind=\"plot\" data-component=\"trend\" data-width=\"900\" data-height=\"420\""
            ),
            "plot DOM hooks: {html}"
        );
        assert!(
            html.contains("data-kind=\"table\" data-component=\"detail\""),
            "table DOM hooks: {html}"
        );
        assert!(
            html.contains("data-kind=\"metric\" data-metric=\"revenue\" data-format=\"usd\""),
            "metric DOM hooks: {html}"
        );
        assert!(
            html.contains("data-kpi-value>$550</div>"),
            "KPI value hook: {html}"
        );
        assert!(
            html.contains("/assets/dash-client.mjs"),
            "client import: {html}"
        );
        assert!(
            html.contains("/assets/ggsql-wasm/ggsql.js"),
            "ggsql-wasm import: {html}"
        );
        assert!(
            html.contains("/assets/dash_wasm.wasm"),
            "wasm fetch: {html}"
        );
        assert!(
            html.contains("const hybrid = false;"),
            "snapshot client mode should mark hybrid false: {html}"
        );
        assert!(
            !html.contains("async function post(payload)"),
            "client mode must not install the server interactive script: {html}"
        );
        assert!(
            html.contains("data-param=\"region\" disabled"),
            "parameter controls are disabled in snapshot client mode: {html}"
        );
    }

    #[test]
    fn hybrid_mode_enables_parameters_and_bridges_them_to_server() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();

        let html = render_dashboard_with_executor(
            &dashboard,
            &runtime,
            &executor,
            &RenderOptions {
                interactive: true,
                client_assets: Some("/assets".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(html.contains("const hybrid = true;"), "html: {html}");
        assert!(
            !html.contains("data-param=\"region\" disabled"),
            "hybrid mode should enable parameter controls: {html}"
        );
        assert!(
            html.contains("onParam: async (name, value) =>"),
            "hybrid server bridge missing: {html}"
        );
        assert!(
            html.contains("/api/state") && html.contains("type: \"set_param\""),
            "server parameter endpoint missing: {html}"
        );
        assert!(
            !html.contains("async function post(payload)"),
            "hybrid mode should use the module client, not the old server-only script: {html}"
        );
    }

    #[test]
    fn renders_all_parameter_control_types() {
        use dash_ir::{Frontmatter, InputControl, Param, ParamKind, StringMap};

        let param = |kind: ParamKind| Param {
            label: None,
            kind,
            default: None,
            from: None,
            choices: vec![],
            min: None,
            max: None,
            step: None,
        };
        let mut fm = Frontmatter::default();
        let mut region = param(ParamKind::Select);
        region.choices = vec![serde_json::json!("North"), serde_json::json!("South")];
        region.default = Some(serde_json::json!("North"));
        fm.params.insert("region".into(), region);

        let mut regions = param(ParamKind::MultiSelect);
        regions.choices = vec![serde_json::json!("North"), serde_json::json!("South")];
        regions.default = Some(serde_json::json!(["North", "South"]));
        fm.params.insert("regions".into(), regions);

        let mut threshold = param(ParamKind::Slider);
        threshold.min = Some(0.0);
        threshold.max = Some(100.0);
        threshold.step = Some(5.0);
        threshold.default = Some(serde_json::json!(50));
        fm.params.insert("threshold".into(), threshold);

        let mut active = param(ParamKind::Toggle);
        active.default = Some(serde_json::json!(true));
        fm.params.insert("active".into(), active);

        let mut query = param(ParamKind::Search);
        query.default = Some(serde_json::json!("penguin"));
        fm.params.insert("query".into(), query);

        let mut note = param(ParamKind::Text);
        note.default = Some(serde_json::json!("hello"));
        fm.params.insert("note".into(), note);

        let mut period = param(ParamKind::DateRange);
        period.default = Some(serde_json::json!(["2026-01-01", "2026-03-31"]));
        fm.params.insert("period".into(), period);

        let layout = [
            "region",
            "regions",
            "threshold",
            "active",
            "query",
            "note",
            "period",
        ]
        .into_iter()
        .map(|name| {
            LayoutNode::Component(Component::Input(InputControl {
                param: name.into(),
                attrs: StringMap::new(),
            }))
        })
        .collect();
        let dashboard = Dashboard {
            frontmatter: fm,
            layout,
        };
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        let html = render_dashboard_with_executor(
            &dashboard,
            &runtime,
            &executor,
            &RenderOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(html.contains("data-param=\"region\""), "select: {html}");
        assert!(
            html.contains("data-param=\"regions\" multiple size=\"4\""),
            "multi-select: {html}"
        );
        assert!(
            html.contains("type=\"range\" data-param=\"threshold\" min=\"0\" max=\"100\" step=\"5\" value=\"50\">"),
            "slider: {html}"
        );
        assert!(
            html.contains("<output for=\"control-threshold\">50</output>"),
            "slider output: {html}"
        );
        assert!(
            html.contains("type=\"checkbox\" data-param=\"active\" checked"),
            "toggle: {html}"
        );
        assert!(
            html.contains("type=\"search\" data-param=\"query\" value=\"penguin\""),
            "search: {html}"
        );
        assert!(
            html.contains("type=\"text\" data-param=\"note\" value=\"hello\""),
            "text: {html}"
        );
        assert!(
            html.contains(
                "type=\"date\" data-param=\"period\" data-param-part=\"start\" value=\"2026-01-01\""
            ),
            "date start: {html}"
        );
        assert!(
            html.contains(
                "type=\"date\" data-param=\"period\" data-param-part=\"end\" value=\"2026-03-31\""
            ),
            "date end: {html}"
        );
        // Server interactive script reads all input value types.
        assert!(
            html.contains("select[multiple]"),
            "client paramValue helper: {html}"
        );
        assert!(
            html.contains("input[type=\"checkbox\"]"),
            "client checkbox handling: {html}"
        );
    }

    #[test]
    fn fragment_omits_sidebar_and_inputs() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        let fragment =
            render_dashboard_fragment(&dashboard, &runtime, &executor, &RenderOptions::default())
                .unwrap();
        assert!(
            fragment.contains("data-kind=\"metric\""),
            "fragment: {fragment}"
        );
        assert!(
            fragment.contains("data-kind=\"plot\""),
            "fragment: {fragment}"
        );
        assert!(
            fragment.contains("data-kind=\"table\""),
            "fragment: {fragment}"
        );
        assert!(
            !fragment.contains("data-param=\"region\""),
            "fragment should omit sidebar inputs: {fragment}"
        );
        assert!(
            !fragment.contains("<script"),
            "fragment should not include scripts: {fragment}"
        );
        assert!(
            !fragment.contains("<!DOCTYPE"),
            "fragment should be a fragment: {fragment}"
        );
        assert!(dashboard_css().contains(".card"), "css should be exposed");
    }

    #[test]
    fn renders_multi_file_retail_example() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let qmd = root.join("examples/retail_multi/dashboard.qmd");
        let dashboard = dash_q2_adapter::parse_dashboard_file(&qmd).expect("multi-file parses");
        let report = validate(&dashboard);
        assert!(
            report.is_valid(),
            "invalid multi-file dashboard: {:#?}",
            report.diagnostics
        );
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let html = render_dashboard(&dashboard, &runtime, &reader).expect("render works");
        assert!(html.contains("Retail (multi-file)"), "html: {html}");
        assert!(html.contains("$550"), "KPI: {html}");
        assert!(
            html.contains("data-kind=\"plot\" data-component=\"trend\""),
            "plot: {html}"
        );
        assert!(
            html.contains("data-kind=\"table\" data-component=\"detail\""),
            "table: {html}"
        );
    }

    #[test]
    fn format_metric_handles_formats() {
        assert_eq!(format_metric("1234.0", Some("usd")), "$1,234");
        assert_eq!(format_metric("1234.5", Some("usd")), "$1,234.50");
        assert_eq!(format_metric("12345", Some("int")), "12,345");
        assert_eq!(format_metric("0.123", Some("percent")), "12.3%");
        assert_eq!(format_metric("abc", None), "abc");
        assert_eq!(format_metric("NULL", Some("usd")), "—");
    }
}
