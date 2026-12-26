use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use arrow::array::{
    Array, ArrayRef, BooleanArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array,
    Int64Array, LargeStringArray, StringArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use dash_exec::{ChangeKind, ExecError, Executor};
use dash_ir::grid::{
    GRID_COLUMNS, GridPlacement, dashboard_uses_grid, grid_item_kind, grid_layout,
    is_sidebar as is_sidebar_node, node_placement,
};
use dash_ir::{
    ActionType, AreaShape, ButtonBlock, CardNode, Component, ComponentAction, Dashboard,
    FunnelBlock, GaugeCard, GgsqlBlock, GroupNode, ImageBlock, LayoutNode, Metric, PivotAgg,
    PivotBlock, PivotTotals, SectionNode, SelectionGesture, SelfMode,
};
use dash_runtime::{Runtime, RuntimeError};
use ggsql::array_util::value_to_string;
use ggsql::reader::{Reader, ResolvedSpec};
use ggsql::writer::{HtmlWriter, SvgWriter, Writer};
use serde::Serialize;
use serde_json::Value;

mod fonts;
pub use fonts::ensure_render_fonts;
mod export;
pub use export::{
    ExportArtifact, ExportError, component_export_settings, export_component,
    export_formats_for_component, export_formats_for_component_id,
};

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
    /// Optional `_brand.yml` theme (q2 `quarto-brand` model) used to generate
    /// shared dashboard/table/plot-container CSS tokens.
    pub brand: Option<quarto_brand::Brand>,
    /// Directory of the source QMD, used to resolve local `.image` paths for
    /// data-URI embedding. Defaults to the current working directory.
    pub base_dir: Option<std::path::PathBuf>,
}

/// Data rows behind a single-layer plot, in mark draw order.
#[derive(Debug, Clone, Serialize)]
struct PlotData {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

/// Rendering state shared by all nodes: references plus the plot data
/// collected while rendering plots (embedded for client-side interactions).
struct RenderCtx<'a, R: Reader> {
    dashboard: &'a Dashboard,
    runtime: &'a Runtime,
    executor: &'a Executor<R>,
    options: &'a RenderOptions,
    show_export: bool,
    plot_data: RefCell<BTreeMap<String, PlotData>>,
    embedded_image_bytes: Cell<usize>,
}

impl<'a, R: Reader> RenderCtx<'a, R> {
    fn new(
        dashboard: &'a Dashboard,
        runtime: &'a Runtime,
        executor: &'a Executor<R>,
        options: &'a RenderOptions,
        show_export: bool,
    ) -> Self {
        Self {
            dashboard,
            runtime,
            executor,
            options,
            show_export,
            plot_data: RefCell::new(BTreeMap::new()),
            embedded_image_bytes: Cell::new(0),
        }
    }
}

fn arrow_json_value(array: &ArrayRef, row: usize) -> Value {
    if array.is_null(row) {
        return Value::Null;
    }
    macro_rules! downcast_int {
        ($ty:ty) => {
            if let Some(values) = array.as_any().downcast_ref::<$ty>() {
                return serde_json::json!(values.value(row));
            }
        };
    }
    downcast_int!(Int8Array);
    downcast_int!(Int16Array);
    downcast_int!(Int32Array);
    downcast_int!(Int64Array);
    downcast_int!(UInt8Array);
    downcast_int!(UInt16Array);
    downcast_int!(UInt32Array);
    downcast_int!(UInt64Array);
    if let Some(values) = array.as_any().downcast_ref::<BooleanArray>() {
        return Value::Bool(values.value(row));
    }
    for float in [false, true] {
        if !float {
            if let Some(values) = array.as_any().downcast_ref::<Float32Array>() {
                let value = values.value(row) as f64;
                return if value.is_finite() {
                    serde_json::json!(value)
                } else {
                    Value::Null
                };
            }
        } else if let Some(values) = array.as_any().downcast_ref::<Float64Array>() {
            let value = values.value(row);
            return if value.is_finite() {
                serde_json::json!(value)
            } else {
                Value::Null
            };
        }
    }
    if let Some(values) = array.as_any().downcast_ref::<StringArray>() {
        return Value::String(values.value(row).to_string());
    }
    if let Some(values) = array.as_any().downcast_ref::<LargeStringArray>() {
        return Value::String(values.value(row).to_string());
    }
    Value::String(value_to_string(array, row))
}

/// Extract the prepared layer data (mark order + aesthetic mappings) of a
/// single-layer, non-faceted plot. Returns `None` when the marks cannot be
/// mapped one-to-one to rows (multi-layer or faceted plots).
fn plot_data_from_spec(spec: &ResolvedSpec) -> Option<PlotData> {
    let plot = spec.as_plot()?;
    if plot.layer_count() != 1 || plot.plot().facet.is_some() {
        return None;
    }
    let frame = plot.layer_data(0)?;
    let mut original_names: BTreeMap<String, String> = BTreeMap::new();
    for layer in &plot.plot().layers {
        for mapping in layer.mappings.aesthetics.values() {
            if let ggsql::AestheticValue::Column {
                name,
                original_name,
                ..
            } = mapping
            {
                original_names
                    .entry(name.clone())
                    .or_insert_with(|| original_name.clone().unwrap_or_else(|| name.clone()));
            }
        }
    }
    let frame_columns = frame.get_column_names();
    let columns: Vec<String> = frame_columns
        .iter()
        .map(|column| {
            original_names
                .get(column)
                .cloned()
                .unwrap_or_else(|| column.clone())
        })
        .collect();
    let mut rows = Vec::with_capacity(frame.height());
    for row_index in 0..frame.height() {
        let mut row = Vec::with_capacity(frame_columns.len());
        for array in frame.get_columns() {
            row.push(arrow_json_value(array, row_index));
        }
        rows.push(row);
    }
    Some(PlotData { columns, rows })
}

fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn mark_aria_label(data: &PlotData, row_index: usize, label_columns: &[String]) -> String {
    let mut parts = Vec::new();
    let columns: Vec<usize> = if label_columns.is_empty() {
        (0..data.columns.len()).take(3).collect()
    } else {
        label_columns
            .iter()
            .filter_map(|wanted| data.columns.iter().position(|column| column == wanted))
            .collect()
    };
    for column_index in columns {
        if let Some(value) = data
            .rows
            .get(row_index)
            .and_then(|row| row.get(column_index))
        {
            parts.push(format!(
                "{}: {}",
                data.columns[column_index],
                display_value(value)
            ));
        }
    }
    if parts.is_empty() {
        format!("mark {}", row_index + 1)
    } else {
        parts.join(", ")
    }
}

fn is_grid_shape(tag: &str) -> bool {
    tag.contains("stroke=\"#ffffff\"") && (tag.contains("fill=\"none\"") || !tag.contains("fill="))
}

/// Annotate ggsql SVG mark elements with `data-dash-mark` indices so the
/// browser can map clicks/brushes back to plot rows. Only group children
/// outside the gridline groups are considered, and annotation is skipped
/// when the number of marks does not equal the number of rows.
fn annotate_svg_marks(svg: &str, data: &PlotData, label_columns: &[String]) -> (String, bool) {
    let mut marks: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    while let Some(rel) = svg[pos..].find("<g ") {
        let start = pos + rel;
        let Some(open_end_rel) = svg[start..].find('>') else {
            break;
        };
        let open_end = start + open_end_rel + 1;
        if !svg[start..open_end].contains("clip-path=") {
            pos = open_end;
            continue;
        }
        let Some(close_rel) = svg[open_end..].find("</g>") else {
            break;
        };
        let close = open_end + close_rel;
        let body = &svg[open_end..close];
        let mut shapes: Vec<(usize, usize, &str)> = Vec::new();
        let mut body_pos = 0;
        while let Some(shape_rel) = body[body_pos..].find('<') {
            let shape_start = body_pos + shape_rel;
            let rest = &body[shape_start..];
            let tag_name = rest[1..]
                .split(|ch: char| ch.is_whitespace() || ch == '>' || ch == '/')
                .next()
                .unwrap_or("");
            if matches!(
                tag_name,
                "path" | "rect" | "circle" | "polygon" | "ellipse" | "line"
            ) && let Some(end_rel) = rest.find('>')
            {
                let shape_end = shape_start + end_rel + 1;
                shapes.push((
                    open_end + shape_start,
                    open_end + shape_end,
                    &body[shape_start..shape_end],
                ));
                body_pos = shape_end;
                continue;
            }
            body_pos = shape_start + 1;
        }
        if !shapes.is_empty() && !shapes.iter().all(|(_, _, tag)| is_grid_shape(tag)) {
            marks.extend(shapes.into_iter().map(|(start, end, _)| (start, end)));
        }
        pos = close + 4;
    }
    if marks.is_empty() || marks.len() != data.rows.len() {
        return (svg.to_string(), false);
    }
    let mut out = svg.to_string();
    for (index, (start, end)) in marks.iter().enumerate().rev() {
        let tag = &svg[*start..*end];
        if !tag.ends_with("/>") {
            continue;
        }
        let label = mark_aria_label(data, index, label_columns);
        let attrs = format!(
            " data-dash-mark=\"{index}\" role=\"button\" tabindex=\"0\" aria-label=\"{}\"",
            escape_attr(&label)
        );
        out.insert_str(end - 2, &attrs);
    }
    (out, true)
}

/// Load a q2 `_brand.yml` file into a single-mode [`quarto_brand::Brand`].
pub fn load_brand_file(path: &std::path::Path) -> Result<Option<quarto_brand::Brand>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let yaml = std::fs::read_to_string(path).map_err(|err| err.to_string())?;
    let unified =
        quarto_brand::UnifiedBrand::from_yaml_str(&yaml).map_err(|err| err.to_string())?;
    Ok(Some(unified.split().light))
}

fn css_safe(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, ';' | '{' | '}' | '<' | '>' | '\n' | '\r'))
        .collect()
}

/// Generate dashboard CSS tokens (colors + typography) from a q2 brand.
pub fn brand_css(brand: &quarto_brand::Brand) -> String {
    let color = |name: &str| -> Option<String> {
        let value = brand.color.as_ref()?.named(name)?;
        Some(css_safe(&brand.resolve_color_quiet(value)))
    };
    let fill = |name: &str| -> Option<String> {
        let value = brand.color.as_ref()?.palette.as_ref()?.get(name)?;
        Some(css_safe(&brand.resolve_color_quiet(value)))
    };
    let mut rules: Vec<String> = Vec::new();
    let mut set = |name: &str, value: Option<String>| {
        if let Some(value) = value
            && !value.is_empty()
        {
            rules.push(format!("  --dash-{name}: {value};"));
        }
    };
    set("primary", color("primary").or_else(|| fill("primary")));
    set("secondary", color("secondary"));
    set("tertiary", color("tertiary"));
    set("bg", color("background").or_else(|| fill("background")));
    set("fg", color("foreground").or_else(|| fill("foreground")));
    set("link", color("link"));
    set("muted", color("secondary"));
    let typography = brand.typography.as_ref();
    set(
        "font",
        typography
            .and_then(|t| t.base.as_ref())
            .and_then(|o| o.family.clone())
            .map(|value| css_safe(&value)),
    );
    set(
        "heading-font",
        typography
            .and_then(|t| t.headings.as_ref())
            .and_then(|o| o.family.clone())
            .map(|value| css_safe(&value)),
    );
    if rules.is_empty() {
        return String::new();
    }
    format!("\n:root {{\n{}\n}}\n", rules.join("\n"))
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
    let show_export = options.interactive || options.client_assets.is_some();
    let ctx = RenderCtx::new(dashboard, runtime, executor, options, show_export);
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

    let grid_mode = dashboard_uses_grid(dashboard);
    // Top-level nodes: sections with class `sidebar` become an aside, the
    // rest goes into the content column (or the grid/tab canvas in grid mode).
    let (sidebars, content): (Vec<&LayoutNode>, Vec<&LayoutNode>) = dashboard
        .layout
        .iter()
        .partition(|node| is_sidebar(node) || is_sidebar_node(node));

    let sidebar_html = if sidebars.is_empty() {
        String::new()
    } else {
        let inner = sidebars
            .iter()
            .map(|node| render_node(&ctx, node, false))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
        if grid_mode {
            format!(
                "<aside id=\"dash-sidebar\" class=\"sidebar dash-sidebar\" aria-label=\"Dashboard controls\">{inner}</aside>"
            )
        } else {
            format!("<aside class=\"sidebar\" aria-label=\"Dashboard controls\">{inner}</aside>")
        }
    };

    let content_html = if grid_mode {
        render_grid_content(&ctx)?
    } else {
        content
            .iter()
            .map(|node| render_node(&ctx, node, false))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n")
    };
    let sidebar_toggle = if grid_mode && !sidebar_html.is_empty() {
        "<button type=\"button\" class=\"dash-sidebar-toggle\" data-dash-sidebar-toggle aria-expanded=\"true\" aria-controls=\"dash-sidebar\">Filters</button>\n"
    } else {
        ""
    };
    let layout_class = if grid_mode {
        format!(
            "layout bslib-sidebar-layout dash-grid-layout{}",
            if sidebar_html.is_empty() {
                " no-sidebar"
            } else {
                ""
            }
        )
    } else {
        "layout bslib-sidebar-layout".to_string()
    };

    let extras = render_embeds(&ctx)?;
    let toolbar = if options.interactive || options.client_assets.is_some() {
        "<div class=\"dash-toolbar\"><span class=\"dash-chips\" data-selection-chips></span><button type=\"button\" data-clear-selections>Clear selections</button></div>\n"
    } else {
        ""
    };
    let brand_css = options.brand.as_ref().map(brand_css).unwrap_or_default();
    let body_class = if options.brand.is_some() {
        "dash-branded"
    } else {
        ""
    };

    Ok(format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{}</title>\n<style>{CSS}{brand_css}</style>\n</head>\n<body class=\"{body_class}\">\n\
         <a class=\"skip-link\" href=\"#main-content\">Skip to main content</a>\n\
         <header class=\"dash-header\"><h1>{}</h1>{}</header>\n\
         {}<div class=\"{}\">{}{}{}<main id=\"main-content\" class=\"content main\" tabindex=\"-1\">{}</main></div>\n\
         {}\n</body>\n</html>\n",
        escape_html(&title),
        escape_html(&title),
        subtitle,
        toolbar,
        layout_class,
        sidebar_toggle,
        sidebar_html,
        if sidebar_html.is_empty() { "" } else { "\n" },
        content_html,
        extras
    ))
}

fn plot_data_script(plot_data: &BTreeMap<String, PlotData>) -> Result<String, RenderError> {
    if plot_data.is_empty() {
        return Ok(String::new());
    }
    let json = serde_json::to_string(plot_data)?.replace('<', "\\u003c");
    Ok(format!(
        "<script type=\"application/json\" id=\"dash-plot-data\">{json}</script>\n"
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
    let ctx = RenderCtx::new(dashboard, runtime, executor, options, true);
    let content = if dashboard_uses_grid(dashboard) {
        render_grid_content(&ctx)?
    } else {
        dashboard
            .layout
            .iter()
            .filter(|node| !is_sidebar(node) && !is_sidebar_node(node))
            .map(|node| render_node(&ctx, node, false))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n")
    };
    let plot_data = plot_data_script(&ctx.plot_data.borrow())?;
    let brand_css = options.brand.as_ref().map(brand_css).unwrap_or_default();
    Ok(format!(
        "<div class=\"content\">{content}</div>\n{brand_css}{plot_data}"
    ))
}

/// Render the inner HTML of one Plot/Table/Metric/Text/Code component (the
/// content that belongs inside its card) plus any plot-data script needed for
/// mark interactions. Used by targets with first-class per-component outputs
/// (Shiny for R/Python).
pub fn render_component_fragment<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    component_id: &str,
    options: &RenderOptions,
) -> Result<String, RenderError> {
    let ctx = RenderCtx::new(dashboard, runtime, executor, options, true);
    let Some(component) = find_component_by_id(dashboard, component_id) else {
        return Err(RenderError::Runtime(RuntimeError::UnknownComponent(
            component_id.to_string(),
        )));
    };
    let mut html = render_component(&ctx, component, true)?;
    if let Some(data) = ctx.plot_data.borrow().get(component_id) {
        let payload = serde_json::to_string(data)?.replace('<', "\\u003c");
        html.push_str(&format!(
            "\n<script type=\"application/json\" data-dash-plot-data=\"{}\">{payload}</script>",
            escape_attr(component_id)
        ));
    }
    Ok(html)
}

fn find_component_by_id<'a>(dashboard: &'a Dashboard, target: &str) -> Option<&'a Component> {
    fn walk<'a>(nodes: &'a [LayoutNode], prefix: &str, target: &str) -> Option<&'a Component> {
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
                LayoutNode::Component(component) => {
                    let key = match component {
                        Component::Plot(block) | Component::Table(block) => {
                            block.id.clone().unwrap_or_else(|| path.clone())
                        }
                        Component::Metric(card) => card.id.clone().unwrap_or_else(|| path.clone()),
                        Component::Gauge(card) => card.id.clone().unwrap_or_else(|| path.clone()),
                        Component::Funnel(block) => {
                            block.id.clone().unwrap_or_else(|| path.clone())
                        }
                        Component::Pivot(block) => block.id.clone().unwrap_or_else(|| path.clone()),
                        Component::Image(block) => block.id.clone().unwrap_or_else(|| path.clone()),
                        Component::Button(block) => {
                            block.id.clone().unwrap_or_else(|| path.clone())
                        }
                        Component::Input(input) => input.param.clone(),
                        Component::Text(_) | Component::Code(_) => path.clone(),
                    };
                    if key == target {
                        return Some(component);
                    }
                }
            }
        }
        None
    }
    walk(&dashboard.layout, "layout", target)
}

/// Stylesheet used by the renderer (also embedded in generated Shiny apps).
pub fn dashboard_css() -> &'static str {
    CSS
}

/// Client-side layout behavior for grid dashboards: tab switching, per-tab
/// sidebar input filtering and the collapsible sidebar. Also written as
/// `www/dash-layout.js` by the Shiny targets.
pub fn layout_js() -> &'static str {
    GRID_LAYOUT_JS
}

/// Shared export-menu behaviour (dropdown positioning, error display and
/// dispatch to `window.dashExportRequest`). Used by HTML targets and written
/// into generated Shiny apps as part of `www/dash-export.js`.
pub fn export_ui_js() -> &'static str {
    EXPORT_UI_JS
}

const EXPORT_UI_JS: &str = r#"(function(){
  function closeMenus(except) {
    for (const details of document.querySelectorAll('details.dash-export-details[open]')) {
      if (details !== except) details.removeAttribute('open');
    }
  }
  function positionOpen() {
    for (const details of document.querySelectorAll('details.dash-export-details[open]')) {
      const button = details.querySelector('summary');
      const menu = details.querySelector('.dash-export-menu');
      if (!button || !menu) continue;
      const rect = button.getBoundingClientRect();
      const width = menu.offsetWidth || 116;
      const height = menu.offsetHeight || 0;
      let left = rect.right - width;
      if (left < 8) left = 8;
      let top = rect.bottom + 4;
      if (top + height > window.innerHeight - 8) top = Math.max(8, rect.top - 4 - height);
      menu.style.left = left + 'px';
      menu.style.top = top + 'px';
    }
  }
  function showError(root, message) {
    const element = root && root.querySelector('[data-dash-export-error]');
    if (!element) return;
    element.textContent = message;
    element.hidden = false;
    clearTimeout(element._dashTimer);
    element._dashTimer = setTimeout(function(){ element.hidden = true; }, 6000);
  }
  function clearError(root) {
    const element = root && root.querySelector('[data-dash-export-error]');
    if (element) element.hidden = true;
  }
  document.addEventListener('click', function(event) {
    const target = event.target;
    if (!target || !target.closest) return;
    const toggle = target.closest('summary.dash-export-toggle');
    if (toggle) {
      const details = toggle.closest('details');
      setTimeout(function(){ closeMenus(details); if (details && details.open) positionOpen(); }, 0);
      return;
    }
    const item = target.closest('[data-dash-export-format]');
    if (item) {
      const root = item.closest('[data-dash-export]');
      const component = root && root.getAttribute('data-dash-export-component');
      const format = item.getAttribute('data-dash-export-format');
      const details = item.closest('details');
      if (details) details.removeAttribute('open');
      event.preventDefault();
      if (!component || !format) return;
      clearError(root);
      if (typeof window.dashExportRequest === 'function') {
        try {
          Promise.resolve(window.dashExportRequest(component, format, { button: item, root: root }))
            .catch(function(error){ showError(root, error && error.message ? error.message : String(error)); });
        } catch (error) {
          showError(root, error && error.message ? error.message : String(error));
        }
      } else {
        showError(root, 'Export is not available in this view.');
      }
      return;
    }
    if (!target.closest('.dash-export')) closeMenus(null);
  });
  document.addEventListener('keydown', function(event) {
    if (event.key === 'Escape') closeMenus(null);
  });
  document.addEventListener('scroll', function(){ closeMenus(null); }, true);
  window.addEventListener('resize', function(){ closeMenus(null); });
  window.dashExportShowError = showError;
  window.dashExportCloseMenus = function(){ closeMenus(null); };
})();"#;

fn render_embeds<R: Reader>(ctx: &RenderCtx<'_, R>) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let executor = ctx.executor;
    let options = ctx.options;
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
    let state = serde_json::to_string(&ctx.runtime.state_json())?.replace('<', "\\u003c");
    out.push_str(&format!(
        "<script type=\"application/json\" id=\"dash-state\">{state}</script>\n"
    ));
    out.push_str(&plot_data_script(&ctx.plot_data.borrow())?);
    if dashboard_uses_grid(dashboard) {
        let tab_params = dash_graph::tab_param_map(dashboard);
        let json = serde_json::to_string(&tab_params)?.replace('<', "\\u003c");
        out.push_str(&format!(
            "<script type=\"application/json\" id=\"dash-tab-params\">{json}</script>\n"
        ));
        out.push_str("<script>\n");
        out.push_str(GRID_LAYOUT_JS);
        out.push_str("</script>\n");
    }
    if ctx.show_export {
        out.push_str(&format!("<script>{EXPORT_UI_JS}</script>\n"));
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
:root {
  color-scheme: light;
  --dash-primary: #0067a5;
  --dash-secondary: #f38400;
  --dash-bg: #f4f6f8;
  --dash-surface: #ffffff;
  --dash-fg: #1f2933;
  --dash-muted: #5b6773;
  --dash-border: #dde2e7;
  --dash-link: #0067a5;
  --dash-font: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
  --dash-heading-font: var(--dash-font);
}
* { box-sizing: border-box; }
html { scroll-behavior: smooth; }
body { margin: 0; padding: 24px; font-family: var(--dash-font); background: var(--dash-bg); color: var(--dash-fg); }
.skip-link { position: absolute; left: -9999px; top: 0; background: var(--dash-surface); color: var(--dash-fg); padding: 8px 12px; border: 2px solid var(--dash-primary); border-radius: 6px; z-index: 10000; }
.skip-link:focus { left: 8px; top: 8px; }
:focus-visible { outline: 2px solid var(--dash-primary); outline-offset: 2px; }
a { color: var(--dash-link); }
.dash-header { margin-bottom: 20px; }
.dash-header h1 { margin: 0; font-size: 1.6rem; font-family: var(--dash-heading-font); }
.dash-header .subtitle { margin: 4px 0 0; color: var(--dash-muted); }
.layout { display: flex; gap: 20px; align-items: flex-start; }
.bslib-sidebar-layout { display: flex; gap: 20px; align-items: flex-start; }
.sidebar { flex: 0 0 240px; background: var(--dash-surface); border: 1px solid var(--dash-border); border-radius: 10px; padding: 16px; display: flex; flex-direction: column; gap: 14px; }
.content { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 18px; }
.bslib-grid { display: flex; gap: 18px; align-items: stretch; flex-wrap: wrap; }
.row { display: flex; gap: 18px; align-items: stretch; flex-wrap: wrap; }
.row.kpi-row { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(110px, 100%), 1fr)); width: 100%; max-width: 100%; gap: 14px; }
.row.kpi-row > .kpi-card { min-width: 0; width: auto; overflow: hidden; }
.row.kpi-row .kpi-label, .row.kpi-row .kpi-value { min-width: 0; overflow-wrap: anywhere; }
.col, .bslib-grid-item { display: flex; flex-direction: column; gap: 18px; min-width: 0; }
.card, .bslib-card { position: relative; background: var(--dash-surface); border: 1px solid var(--dash-border); border-radius: 10px; padding: 16px; box-shadow: 0 1px 2px rgba(15, 23, 42, 0.04); overflow: auto; flex: 1; min-width: 0; }
.card h3 { margin: 0 0 12px; font-size: 1rem; font-family: var(--dash-heading-font); }
.dash-export { position: absolute; top: 6px; right: 6px; z-index: 20; font-size: 0.72rem; line-height: 1.2; }
.dash-export-details { position: relative; }
.dash-export-toggle { list-style: none; display: inline-flex; align-items: center; gap: 3px; cursor: pointer; padding: 3px 7px; border: 1px solid var(--dash-border); border-radius: 6px; background: var(--dash-surface); color: var(--dash-fg); user-select: none; white-space: nowrap; }
.dash-export-toggle::-webkit-details-marker { display: none; }
.dash-export-toggle:hover { background: var(--dash-bg); }
.dash-export-toggle:focus-visible { outline: 2px solid var(--dash-primary); outline-offset: 1px; }
.dash-export-caret { font-size: 0.65rem; }
.dash-export-menu { position: fixed; display: grid; gap: 5px; padding: 5px; min-width: 116px; background: var(--dash-surface); color: var(--dash-fg); border: 1px solid var(--dash-border); border-radius: 7px; box-shadow: 0 6px 18px rgba(15, 23, 42, 0.16); z-index: 1000; }
.dash-export-details:not([open]) .dash-export-menu { display: none; }
.dash-export-links, .dash-shiny-export-link { position: absolute !important; width: 1px !important; height: 1px !important; padding: 0 !important; margin: -1px !important; overflow: hidden !important; clip: rect(0, 0, 0, 0) !important; white-space: nowrap !important; border: 0 !important; }
.dash-export-group { display: grid; gap: 2px; }
.dash-export-group-label { padding: 2px 5px 1px; font-size: 0.62rem; font-weight: 700; letter-spacing: 0.05em; text-transform: uppercase; color: var(--dash-muted); }
.dash-export-item { border: 0; background: transparent; text-align: left; padding: 4px 6px; border-radius: 4px; cursor: pointer; color: var(--dash-fg); font: inherit; }
.dash-export-item:hover, .dash-export-item:focus-visible { background: var(--dash-bg); outline: none; }
.dash-export-item:focus-visible { box-shadow: inset 0 0 0 2px var(--dash-primary); }
.dash-export-error { position: absolute; top: calc(100% + 4px); right: 0; width: max-content; max-width: 280px; padding: 5px 8px; border-radius: 6px; background: #b42318; color: #ffffff; font-size: 0.7rem; box-shadow: 0 4px 12px rgba(15, 23, 42, 0.2); z-index: 1100; }
.card h3, .plot-card > h3, .table-card > h3 { padding-right: 74px; }
.kpi-card { display: flex; flex-direction: column; justify-content: center; min-height: 96px; }
.bslib-value-box { justify-content: center; }
.value-box-grid { display: flex; flex-direction: column; justify-content: center; }
.value-box-title, .kpi-label { font-size: 0.85rem; color: var(--dash-muted); text-transform: uppercase; letter-spacing: 0.04em; }
.value-box-value, .kpi-value { font-size: 2rem; font-weight: 700; margin-top: 6px; color: var(--dash-fg); }
.plot-card svg { max-width: 100%; height: auto; display: block; margin: 0 auto; }
.input-placeholder label { display: block; font-size: 0.85rem; font-weight: 600; margin-bottom: 4px; }
.input-placeholder select { width: 100%; padding: 6px 8px; border: 1px solid var(--dash-border); border-radius: 6px; background: var(--dash-surface); color: var(--dash-fg); }
.input-placeholder input[type="text"], .input-placeholder input[type="search"], .input-placeholder input[type="date"] { width: 100%; padding: 6px 8px; border: 1px solid var(--dash-border); border-radius: 6px; background: var(--dash-surface); color: var(--dash-fg); }
.dash-combobox { position: relative; }
.dash-choices { position: absolute; z-index: 50; left: 0; right: 0; top: 100%; margin: 2px 0 0; padding: 4px 0; list-style: none; background: var(--dash-surface); border: 1px solid var(--dash-border); border-radius: 6px; max-height: 240px; overflow: auto; box-shadow: 0 4px 12px rgba(15, 23, 42, 0.12); }
.dash-choices li { padding: 6px 10px; cursor: pointer; }
.dash-choices li[aria-selected="true"] { background: #e8f0f7; }
.dash-choices li.dash-choice-empty { color: var(--dash-muted); cursor: default; }
.input-placeholder .dash-combobox input[type="search"] { width: 100%; padding: 6px 8px; border: 1px solid var(--dash-border); border-radius: 6px; }
.range-row { display: flex; align-items: center; gap: 8px; }
.range-row input[type="range"] { flex: 1; }
.date-range { display: flex; align-items: center; gap: 6px; }
.date-range input[type="date"] { flex: 1; min-width: 0; }
.text-card p { margin: 0; white-space: pre-wrap; }
.error { color: #b42318; background: #fef3f2; border: 1px solid #fecdca; border-radius: 6px; padding: 10px; }
table { border-collapse: collapse; width: 100%; }
table th { background: #eef4f8; color: var(--dash-fg); font-weight: 600; text-align: left; }
table th, table td { border-bottom: 1px solid var(--dash-border); padding: 6px 8px; }
table tbody tr:nth-child(even) { background: #fafcfd; }
.dash-toolbar { margin-top: 12px; display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
.dash-toolbar button { padding: 6px 10px; border-radius: 6px; border: 1px solid var(--dash-border); background: var(--dash-surface); color: var(--dash-fg); cursor: pointer; }
.dash-chips { display: inline-flex; gap: 6px; flex-wrap: wrap; align-items: center; }
.dash-chip { display: inline-flex; align-items: center; gap: 4px; background: #e8f0f7; border: 1px solid #b9d3e6; border-radius: 999px; padding: 2px 8px; font-size: 0.85rem; }
.dash-chip button { border: 0; background: transparent; cursor: pointer; font-size: 1rem; line-height: 1; padding: 0 2px; color: var(--dash-fg); }
[data-kind="plot"] { position: relative; }
[data-dash-mark] { cursor: pointer; }
[data-dash-mark]:focus { outline: none; }
[data-dash-mark]:focus-visible { stroke: #111111; stroke-width: 3; }
[data-dash-mark].dash-selected { filter: drop-shadow(0 0 3px rgba(0, 103, 165, 0.9)); }
[data-dash-mark].dash-dimmed { opacity: 0.22; }
[data-dash-mark].dash-hover-match { filter: drop-shadow(0 0 4px rgba(0, 103, 165, 0.95)); }
[data-dash-mark].dash-hover-dim { opacity: 0.35; }
.dash-brush-rect { position: fixed; border: 1px dashed var(--dash-primary); background: rgba(0, 103, 165, 0.12); pointer-events: none; z-index: 9999; }
.plan-debug { margin-top: 20px; background: var(--dash-surface); border: 1px solid var(--dash-border); border-radius: 10px; padding: 12px 16px; }
.plan-debug pre { margin: 8px 0 0; white-space: pre-wrap; font-size: 0.85rem; }
@media (max-width: 900px) { body { padding: 14px; } .layout, .bslib-sidebar-layout { flex-direction: column; align-items: stretch; } .sidebar { flex: 1 1 auto; width: 100%; } .content { width: 100%; } .row:not(.kpi-row), .bslib-grid:not(.kpi-row) { flex-direction: column; } .row.kpi-row { grid-template-columns: repeat(auto-fit, minmax(min(110px, 100%), 1fr)); gap: 8px; } .row.kpi-row > .kpi-card { padding: 8px; min-height: 72px; border-radius: 8px; } .row.kpi-row .kpi-label { font-size: clamp(0.6rem, 2.2vw, 0.75rem); letter-spacing: 0.01em; line-height: 1.15; overflow-wrap: anywhere; } .row.kpi-row .kpi-value { font-size: clamp(1.05rem, 3.6vw, 1.35rem); margin-top: 3px; } }
.dash-grid-layout { display: grid; grid-template-columns: 240px minmax(0, 1fr); grid-template-rows: auto 1fr; grid-template-areas: "toggle main" "sidebar main"; gap: 10px 20px; align-items: start; }
.dash-grid-layout > .dash-sidebar { grid-area: sidebar; }
.dash-grid-layout > main { grid-area: main; min-width: 0; }
.dash-grid-layout.no-sidebar, .dash-grid-layout.sidebar-hidden { grid-template-columns: minmax(0, 1fr); grid-template-rows: auto; grid-template-areas: "main"; }
.dash-grid-layout.no-sidebar > .dash-sidebar, .dash-grid-layout.no-sidebar > .dash-sidebar-toggle, .dash-grid-layout.sidebar-hidden > .dash-sidebar, .dash-grid-layout.sidebar-hidden > .dash-sidebar-toggle { display: none; }
.dash-grid-layout.sidebar-collapsed { grid-template-columns: minmax(0, 1fr); grid-template-rows: auto auto; grid-template-areas: "toggle" "main"; }
.dash-grid-layout.sidebar-collapsed > .dash-sidebar { display: none; }
.dash-sidebar-toggle { grid-area: toggle; justify-self: start; margin: 0; padding: 6px 10px; border: 1px solid var(--dash-border); border-radius: 6px; background: var(--dash-surface); color: var(--dash-fg); cursor: pointer; font: inherit; font-size: 0.85rem; }
.dash-sidebar-toggle::before { content: "▾ "; }
.dash-grid-layout.sidebar-collapsed > .dash-sidebar-toggle::before { content: "▸ "; }
.dash-tabs { display: flex; flex-direction: column; gap: 14px; min-width: 0; }
.dash-tablist { display: flex; flex-wrap: wrap; gap: 6px; border-bottom: 1px solid var(--dash-border); padding-bottom: 6px; }
.dash-tab-button { padding: 6px 12px; border: 1px solid transparent; border-radius: 6px 6px 0 0; background: transparent; color: var(--dash-muted); font: inherit; cursor: pointer; }
.dash-tab-button[aria-selected="true"] { background: var(--dash-surface); border-color: var(--dash-border); color: var(--dash-fg); font-weight: 600; }
.dash-grid { display: grid; grid-template-columns: repeat(12, minmax(0, 1fr)); grid-auto-rows: 48px; gap: 16px; width: 100%; min-width: 0; }
.dash-grid[hidden] { display: none; }
.dash-grid > .grid-item { min-width: 0; min-height: 0; display: flex; }
.dash-grid > .grid-item.kpi { --dash-min-w: 2; --dash-min-h: 112px; }
.dash-grid > .grid-item.markdown { --dash-min-w: 3; --dash-min-h: 112px; }
.dash-grid > .grid-item.table, .dash-grid > .grid-item.plot { --dash-min-w: 4; --dash-min-h: 240px; }
.dash-grid > .grid-item.other { --dash-min-w: 1; --dash-min-h: 48px; }
.dash-grid > .grid-item > .card { width: 100%; height: 100%; min-width: 0; min-height: 0; }
.dash-grid > .grid-item > .plot-card, .dash-grid > .grid-item > .table-card { display: flex; flex-direction: column; overflow: hidden; }
.dash-grid > .grid-item > .plot-card > .component-output { flex: 1 1 auto; min-height: 0; overflow: hidden; }
.dash-grid > .grid-item > .table-card > .component-output { flex: 1 1 auto; min-height: 0; overflow: auto; display: block; }
.dash-grid > .grid-item .plot-card svg { width: 100%; height: 100%; min-height: 0; }
.dash-grid > .grid-item.markdown > .card { overflow: auto; }
.dash-grid > .grid-item > .button-card { padding: 4px; overflow: hidden; }
.dash-grid > .grid-item.below-min { overflow: auto; }
.dash-grid > .grid-item.below-min > .card { overflow: visible; min-width: calc(var(--dash-min-w, 1) * 90px); min-height: var(--dash-min-h, 48px); }
@media (max-width: 900px) {
  .dash-grid-layout { grid-template-columns: minmax(0, 1fr); grid-template-rows: auto auto auto; grid-template-areas: "toggle" "sidebar" "main"; gap: 10px 0; }
  .dash-grid-layout .dash-sidebar { width: 100%; }
  .dash-grid { display: flex; flex-direction: column; gap: 14px; }
  .dash-grid > .grid-item { width: 100%; height: max(calc(var(--dash-h, 2) * 64px - 16px), var(--dash-min-h, 0px)); }
}
.dash-gauge { display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 4px; text-align: center; min-width: 0; height: 100%; padding: 4px; }
.dash-gauge-title { font-size: 0.85rem; font-weight: 600; color: var(--dash-muted); text-transform: uppercase; letter-spacing: 0.04em; }
.dash-gauge-svg { width: min(100%, 170px); height: auto; max-height: 170px; }
.dash-gauge-value { font-size: 1.4rem; font-weight: 700; }
.dash-gauge-range { font-size: 0.78rem; color: var(--dash-muted); }
.dash-funnel { display: flex; flex-direction: column; gap: 8px; min-width: 0; height: 100%; }
.dash-funnel-title, .dash-pivot-title, .dash-image-title { font-size: 0.85rem; font-weight: 600; color: var(--dash-muted); text-transform: uppercase; letter-spacing: 0.04em; }
.dash-funnel-stage { display: grid; grid-template-columns: minmax(70px, 1fr) 2fr minmax(120px, auto); align-items: center; gap: 8px; width: 100%; padding: 4px 6px; border: 1px solid transparent; border-radius: 6px; background: transparent; color: inherit; font: inherit; text-align: left; }
button.dash-funnel-stage { cursor: pointer; }
button.dash-funnel-stage:hover, button.dash-funnel-stage:focus-visible { border-color: var(--dash-border); background: #f8fafc; }
.dash-funnel-label { font-weight: 600; font-size: 0.88rem; overflow-wrap: anywhere; }
.dash-funnel-bar { display: block; height: 12px; background: #e2e8f0; border-radius: 999px; overflow: hidden; }
.dash-funnel-bar > span { display: block; height: 100%; background: var(--dash-primary); border-radius: 999px; }
.dash-funnel-value { font-size: 0.82rem; color: var(--dash-muted); white-space: nowrap; }
.dash-pivot { display: flex; flex-direction: column; gap: 6px; min-width: 0; height: 100%; overflow: auto; }
.dash-pivot-table th, .dash-pivot-table td { white-space: nowrap; font-size: 0.86rem; }
.dash-pivot-total { font-weight: 700; background: #f4f7fa; }
.dash-pivot-missing { color: var(--dash-muted); }
.dash-pivot-click { padding: 2px 4px; border: 0; border-radius: 4px; background: transparent; color: inherit; font: inherit; cursor: pointer; }
.dash-pivot-click:hover, .dash-pivot-click:focus-visible { background: #e8f0f7; }
.dash-image { display: flex; flex-direction: column; gap: 6px; margin: 0; min-width: 0; height: 100%; }
.dash-image-frame { position: relative; display: inline-block; max-width: 100%; line-height: 0; align-self: flex-start; }
.dash-image-frame img { display: block; max-width: 100%; height: auto; }
.dash-image[data-fit="cover"] .dash-image-frame { width: 100%; height: 100%; min-height: 140px; }
.dash-image[data-fit="cover"] .dash-image-frame img { width: 100%; height: 100%; object-fit: cover; }
.dash-image-areas { position: absolute; inset: 0; }
.dash-image-area { position: absolute; padding: 0; border: 2px solid transparent; background: transparent; cursor: pointer; border-radius: 4px; }
.dash-image-area:hover, .dash-image-area:focus-visible { border-color: var(--dash-primary); background: rgba(0, 103, 165, 0.16); }
.dash-image figcaption { font-size: 0.82rem; color: var(--dash-muted); }
.dash-button { display: inline-flex; align-items: center; justify-content: center; min-width: 0; font: inherit; font-weight: 600; line-height: 1.2; text-align: center; border-radius: 6px; padding: 4px 12px; cursor: pointer; border: 1px solid var(--dash-border); }
.dash-button-secondary { background: var(--dash-surface); color: var(--dash-fg); }
.dash-button-primary { background: var(--dash-primary); border-color: var(--dash-primary); color: #ffffff; }
.dash-button-danger { background: #b42318; border-color: #b42318; color: #ffffff; }
.dash-button:hover, .dash-button:focus-visible { filter: brightness(0.97); }
[data-selection][data-values].dash-dimmed { opacity: 0.35; }
[data-selection][data-values].dash-selected { border-color: var(--dash-primary); background: rgba(0, 103, 165, 0.16); }
@media (prefers-reduced-motion: reduce) { html { scroll-behavior: auto; } * { transition: none !important; animation: none !important; } }
"#;

const GRID_LAYOUT_JS: &str = r#"
(function () {
  function readTabMap() {
    var element = document.getElementById("dash-tab-params");
    if (element) {
      try { return JSON.parse(element.textContent || "{}"); } catch (_) {}
    }
    var root = document.querySelector("[data-dash-tab-params]");
    if (root) {
      try { return JSON.parse(root.getAttribute("data-dash-tab-params") || "{}"); } catch (_) {}
    }
    return {};
  }

  function initAll() {
    var layout = document.querySelector(".dash-grid-layout");
    var buttons = Array.prototype.slice.call(document.querySelectorAll("[data-dash-tab-target]"));
    var panels = Array.prototype.slice.call(document.querySelectorAll("[data-dash-panel]"));
    var sidebar = document.getElementById("dash-sidebar");
    var toggle = document.querySelector("[data-dash-sidebar-toggle]");
    var tabMap = readTabMap();
    var STORAGE_KEY = "q2dash-sidebar-collapsed";

    function applySidebar(tabId) {
      if (!layout || !sidebar) return;
      var params = tabMap && Object.prototype.hasOwnProperty.call(tabMap, tabId) ? tabMap[tabId] : null;
      var hideSidebar = false;
      if (params !== null) {
        hideSidebar = params.length === 0;
        var placeholders = sidebar.querySelectorAll(".input-placeholder[data-param]");
        for (var i = 0; i < placeholders.length; i += 1) {
          var param = placeholders[i].getAttribute("data-param");
          placeholders[i].hidden = params.indexOf(param) === -1;
        }
      }
      layout.classList.toggle("sidebar-hidden", hideSidebar);
    }

    function restoreCollapsed() {
      if (!layout || !sidebar) return;
      var stored = null;
      try { stored = window.localStorage.getItem(STORAGE_KEY); } catch (_) {}
      var collapsed = stored === "true" || (stored === null && window.innerWidth < 900);
      layout.classList.toggle("sidebar-collapsed", collapsed);
      if (toggle) toggle.setAttribute("aria-expanded", collapsed ? "false" : "true");
    }

    function activate(tabId, focus) {
      buttons.forEach(function (button) {
        var active = button.getAttribute("data-dash-tab-target") === tabId;
        button.setAttribute("aria-selected", active ? "true" : "false");
        button.setAttribute("tabindex", active ? "0" : "-1");
        button.classList.toggle("active", active);
        if (active && focus) button.focus();
      });
      panels.forEach(function (panel) {
        panel.hidden = panel.getAttribute("data-dash-panel") !== tabId;
      });
      applySidebar(tabId);
    }

    window.dashActivateTab = function (tabId) {
      if (!tabId) return;
      var exists = buttons.some(function (button) {
        return button.getAttribute("data-dash-tab-target") === tabId;
      });
      if (exists) activate(tabId, false);
    };

    buttons.forEach(function (button, index) {
      if (button.getAttribute("data-dash-layout-bound") === "true") return;
      button.setAttribute("data-dash-layout-bound", "true");
      button.addEventListener("click", function () {
        activate(button.getAttribute("data-dash-tab-target"), false);
      });
      button.addEventListener("keydown", function (event) {
        var next = null;
        if (event.key === "ArrowRight") next = (index + 1) % buttons.length;
        else if (event.key === "ArrowLeft") next = (index - 1 + buttons.length) % buttons.length;
        else if (event.key === "Home") next = 0;
        else if (event.key === "End") next = buttons.length - 1;
        if (next !== null) {
          event.preventDefault();
          activate(buttons[next].getAttribute("data-dash-tab-target"), true);
        }
      });
    });

    if (toggle && toggle.getAttribute("data-dash-layout-bound") !== "true") {
      toggle.setAttribute("data-dash-layout-bound", "true");
      toggle.addEventListener("click", function () {
        if (!layout) return;
        var collapsed = !layout.classList.contains("sidebar-collapsed");
        layout.classList.toggle("sidebar-collapsed", collapsed);
        toggle.setAttribute("aria-expanded", collapsed ? "false" : "true");
        try { window.localStorage.setItem(STORAGE_KEY, collapsed ? "true" : "false"); } catch (_) {}
      });
    }

    restoreCollapsed();
    if (buttons.length) {
      var initial = buttons.find(function (button) {
        return button.getAttribute("aria-selected") === "true";
      }) || buttons[0];
      activate(initial.getAttribute("data-dash-tab-target"), false);
    } else if (panels.length) {
      applySidebar(panels[0].getAttribute("data-dash-panel"));
    }
    return Boolean(layout);
  }

  window.dashLayoutInit = initAll;
  var ready = initAll();
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", initAll);
  if (window.jQuery) {
    window.jQuery(document).on("shiny:value", function (event) {
      if (event && (event.name === "dashboard_content" || event.name === "param_controls")) {
        window.setTimeout(initAll, 0);
      }
    });
  }
  if (window.Shiny && window.Shiny.addCustomMessageHandler) {
    window.Shiny.addCustomMessageHandler("dash-layout-init", function () { initAll(); });
  }
  if (!ready && window.MutationObserver) {
    var observer = new MutationObserver(function () {
      if (initAll()) observer.disconnect();
    });
    observer.observe(document.documentElement, { childList: true, subtree: true });
    window.setTimeout(function () { observer.disconnect(); }, 5000);
  }
})();
"#;

const INTERACTIVE_JS: &str = r#"
(function () {
  function readJson(id, fallback) {
    const element = document.getElementById(id);
    if (!element) return fallback || {};
    try { return JSON.parse(element.textContent || "{}"); } catch (_) { return fallback || {}; }
  }
  const selections = readJson("dash-selections", {});
  const plotData = readJson("dash-plot-data", {});
  const state = readJson("dash-state", { params: {}, selections: {} });
  let suppressClickUntil = 0;

  function tuplesFromValues(valuesMap, dims) {
    if (!valuesMap || !Array.isArray(dims) || dims.length === 0) return null;
    const lists = [];
    for (const dim of dims) {
      if (!Object.prototype.hasOwnProperty.call(valuesMap, dim)) return null;
      const raw = valuesMap[dim];
      const items = Array.isArray(raw) ? raw.slice() : [raw];
      if (items.length === 0 || items.some((item) => item === null || item === undefined)) return null;
      lists.push(items);
    }
    let rows = [[]];
    for (const items of lists) {
      const next = [];
      for (const row of rows) {
        for (const item of items) next.push(row.concat([item]));
      }
      rows = next;
    }
    return rows;
  }
  function activateTab(tabId) {
    if (!tabId) return;
    if (typeof window.dashActivateTab === "function") {
      window.dashActivateTab(tabId);
      return;
    }
    const selector = '[data-dash-tab-target="' + String(tabId).replace(/"/g, '\\"') + '"]';
    const button = document.querySelector(selector);
    if (button) button.click();
  }
  function openAllowed(url) {
    if (typeof url !== "string" || !/^(https?:\/\/|mailto:)/i.test(url.trim())) return;
    window.open(url, "_blank", "noopener,noreferrer");
  }
  function dispatchAction(action) {
    if (!action || typeof action !== "object") return;
    if (action.type === "switch_tab") { activateTab(action.tab); return; }
    if (action.type === "open_url") { openAllowed(action.url); return; }
    if (action.type === "set_param") {
      const payload = { type: "set_param", name: action.name, value: action.value };
      if (action.mode && action.mode !== "replace") payload.mode = action.mode;
      post(payload);
      return;
    }
    if (action.type === "reset_selections") { post({ type: "clear_selections" }); return; }
    if (action.type === "reset_params") { post({ type: "reset_params" }); return; }
  }
  function activateSelectionElement(element) {
    const name = element.getAttribute("data-selection");
    const def = selections[name];
    let values = {};
    try { values = JSON.parse(element.getAttribute("data-values") || "{}"); } catch (_) { return; }
    const dims = def && Array.isArray(def.dimensions) && def.dimensions.length ? def.dimensions : Object.keys(values);
    const rows = tuplesFromValues(values, dims);
    if (!rows) return;
    post({ type: "set_selection", name: name, columns: dims, rows: rows });
  }
  function parseAction(element) {
    try { return JSON.parse(element.getAttribute("data-action") || "{}"); } catch (_) { return null; }
  }

  let pendingPost = null;
  async function post(payload) {
    if (pendingPost) pendingPost.abort();
    const controller = new AbortController();
    pendingPost = controller;
    try {
      const response = await fetch("/api/state", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
        signal: controller.signal
      });
      if (!response.ok) {
        console.error(await response.text());
        return;
      }
      window.location.reload();
    } catch (error) {
      if (error && error.name !== "AbortError") console.error(error);
    } finally {
      if (pendingPost === controller) pendingPost = null;
    }
  }

  function valueText(value) { return value == null ? "" : String(value); }
  function toNumber(value) {
    if (typeof value === "number" && Number.isFinite(value)) return value;
    if (typeof value === "string" && value.trim() !== "" && Number.isFinite(Number(value))) return Number(value);
    return null;
  }
  function compareValues(a, b) {
    const na = toNumber(a), nb = toNumber(b);
    if (na !== null && nb !== null) return na - nb;
    const sa = valueText(a), sb = valueText(b);
    return sa < sb ? -1 : sa > sb ? 1 : 0;
  }
  function rowMatchesState(value, row, columns) {
    if (!value || value.kind === "none") return false;
    if (value.kind === "tuples") {
      const indices = (value.columns || []).map((column) => columns.indexOf(column));
      if (indices.some((index) => index < 0)) return false;
      return (value.rows || []).some((selected) =>
        selected.every((item, index) => valueText(item) === valueText(row[indices[index]]))
      );
    }
    if (value.kind === "range") {
      const index = columns.indexOf(value.dimension);
      if (index < 0) return false;
      const item = row[index];
      if (value.min != null && compareValues(item, value.min) < 0) return false;
      if (value.max != null && compareValues(item, value.max) > 0) return false;
      return true;
    }
    return false;
  }
  function stateLabel(name, value) {
    if (!value || value.kind === "none") return "";
    if (value.kind === "tuples") {
      return name + ": " + (value.rows || []).map((row) => row.map(valueText).join(" / ")).join(", ");
    }
    if (value.kind === "range") {
      const min = value.min == null ? "\u2026" : valueText(value.min);
      const max = value.max == null ? "\u2026" : valueText(value.max);
      return name + ": " + min + " \u2013 " + max;
    }
    return name;
  }
  function renderChips() {
    const host = document.querySelector("[data-selection-chips]");
    if (!host) return;
    host.textContent = "";
    for (const [name, value] of Object.entries(state.selections || {})) {
      if (!value || value.kind === "none") continue;
      const chip = document.createElement("span");
      chip.className = "dash-chip";
      chip.dataset.selectionChip = name;
      chip.appendChild(document.createTextNode(stateLabel(name, value)));
      const remove = document.createElement("button");
      remove.type = "button";
      remove.dataset.clearSelection = name;
      remove.setAttribute("aria-label", "Remove " + name + " selection");
      remove.textContent = "\u00d7";
      chip.appendChild(remove);
      host.appendChild(chip);
    }
  }
  function selectionPayload(def, data, rowIndices) {
    const dims = Array.isArray(def.dimensions) ? def.dimensions : [];
    const columnIndices = dims.map((dimension) => data.columns.indexOf(dimension));
    if (columnIndices.length === 0 || columnIndices.some((index) => index < 0)) return null;
    const rows = [];
    const seen = new Set();
    for (const rowIndex of rowIndices) {
      const row = data.rows[rowIndex];
      if (!row) continue;
      const values = columnIndices.map((index) => row[index]);
      const key = JSON.stringify(values.map(valueText));
      if (!seen.has(key)) { seen.add(key); rows.push(values); }
    }
    if (rows.length === 0) return null;
    if (dims.length === 1) {
      const numbers = rows.map((row) => toNumber(row[0]));
      if (numbers.every((item) => item !== null)) {
        return { kind: "range", name: def.name, dimension: dims[0], min: Math.min(...numbers), max: Math.max(...numbers) };
      }
    }
    return { kind: "tuples", name: def.name, columns: dims, rows: rows };
  }
  function postSelection(payload) {
    if (payload.kind === "range") {
      return post({ type: "set_selection_range", name: payload.name, dimension: payload.dimension, min: payload.min, max: payload.max });
    }
    return post({ type: "set_selection", name: payload.name, columns: payload.columns, rows: payload.rows });
  }
  function applyHighlight() {
    const defs = Object.entries(selections).filter(([, def]) => def.self === "highlight" && def.on !== "hover");
    for (const container of document.querySelectorAll('[data-kind="plot"]')) {
      const componentId = container.dataset.component;
      const data = plotData[componentId];
      if (!data) continue;
      const marks = Array.from(container.querySelectorAll("[data-dash-mark]"));
      for (const mark of marks) mark.classList.remove("dash-selected", "dash-dimmed");
      const active = defs
        .filter(([, def]) => def.from === componentId)
        .map(([name]) => state.selections && state.selections[name])
        .filter((value) => value && value.kind !== "none");
      if (active.length === 0) continue;
      for (const mark of marks) {
        const row = data.rows[Number(mark.dataset.dashMark)];
        const matched = row && active.some((value) => rowMatchesState(value, row, data.columns));
        mark.classList.add(matched ? "dash-selected" : "dash-dimmed");
      }
    }
    for (const element of document.querySelectorAll('[data-selection][data-values]:not([data-dash-mark])')) {
      const name = element.getAttribute("data-selection");
      const def = selections[name];
      if (!def) continue;
      element.classList.remove("dash-selected", "dash-dimmed");
      element.setAttribute("aria-pressed", "false");
      if (def.self !== "highlight" && def.self !== "filter") continue;
      const active = state.selections && state.selections[name];
      if (!active || active.kind === "none") continue;
      let values = {};
      try { values = JSON.parse(element.getAttribute("data-values") || "{}"); } catch (_) { continue; }
      const dims = Array.isArray(def.dimensions) && def.dimensions.length ? def.dimensions : Object.keys(values);
      const combos = tuplesFromValues(values, dims) || [];
      const selected = active.kind === "tuples" && combos.some((combo) =>
        (active.rows || []).some((row) => Array.isArray(row) && row.length === combo.length &&
          row.every((item, index) => valueText(item) === valueText(combo[index])))
      );
      element.classList.add(selected ? "dash-selected" : "dash-dimmed");
      element.setAttribute("aria-pressed", selected ? "true" : "false");
    }
  }
  function clearHover() {
    for (const element of document.querySelectorAll(".dash-hover-match, .dash-hover-dim")) {
      element.classList.remove("dash-hover-match", "dash-hover-dim");
    }
  }
  function applyHover(mark) {
    clearHover();
    const container = mark.closest('[data-kind="plot"]');
    if (!container) return;
    const componentId = container.dataset.component;
    const hoverDef = Object.entries(selections).find(([, def]) => def.from === componentId && def.on === "hover");
    if (!hoverDef) return;
    const def = hoverDef[1];
    const data = plotData[componentId];
    const row = data && data.rows[Number(mark.dataset.dashMark)];
    if (!data || !row) return;
    const dims = def.dimensions || [];
    const indices = dims.map((dimension) => data.columns.indexOf(dimension));
    if (indices.some((index) => index < 0)) return;
    const target = indices.map((index) => valueText(row[index]));
    for (const other of document.querySelectorAll('[data-kind="plot"]')) {
      const otherData = plotData[other.dataset.component];
      if (!otherData) continue;
      const otherIndices = dims.map((dimension) => otherData.columns.indexOf(dimension));
      if (otherIndices.some((index) => index < 0)) continue;
      for (const otherMark of other.querySelectorAll("[data-dash-mark]")) {
        const otherRow = otherData.rows[Number(otherMark.dataset.dashMark)];
        const matched = otherRow && otherIndices.every((index, k) => valueText(otherRow[index]) === target[k]);
        otherMark.classList.add(matched ? "dash-hover-match" : "dash-hover-dim");
      }
    }
  }
  function activateMark(mark) {
    const container = mark.closest('[data-kind="plot"]');
    if (!container) return;
    const componentId = container.dataset.component;
    const data = plotData[componentId];
    const rowIndex = Number(mark.dataset.dashMark);
    if (!data || !data.rows[rowIndex]) return;
    for (const [name, def] of Object.entries(selections)) {
      if (def.from !== componentId) continue;
      if (def.on !== "click" && def.on !== "brush") continue;
      const payload = selectionPayload(Object.assign({}, def, { name: name }), data, [rowIndex]);
      if (payload) { postSelection(payload); return; }
    }
  }
  function paramValue(target) {
    if (target.matches('select[multiple]')) {
      return Array.from(target.selectedOptions).map((option) => option.value);
    }
    if (target.matches('input[type="checkbox"]')) return target.checked;
    if (target.matches('input[type="number"], input[type="range"]')) return Number(target.value);
    if (target.matches('input[type="date"][data-param-part]')) {
      const container = target.closest('.input-placeholder');
      if (container) {
        return Array.from(container.querySelectorAll('input[type="date"][data-param]')).map((element) => element.value);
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
  document.addEventListener('keydown', (event) => {
    const target = event.target;
    if (!target || !target.matches || !target.matches('[data-dash-mark]')) return;
    if (event.key !== 'Enter' && event.key !== ' ') return;
    event.preventDefault();
    activateMark(target);
  });
  document.addEventListener('mouseover', (event) => {
    const target = event.target;
    const mark = target && target.closest ? target.closest('[data-dash-mark]') : null;
    if (mark) applyHover(mark);
  });
  document.addEventListener('mouseout', (event) => {
    const target = event.target;
    const mark = target && target.closest ? target.closest('[data-dash-mark]') : null;
    if (mark) clearHover();
  });
  document.addEventListener('mousedown', (event) => {
    if (event.button !== undefined && event.button !== 0) return;
    const target = event.target;
    const container = target && target.closest ? target.closest('[data-kind="plot"]') : null;
    if (!container) return;
    const componentId = container.dataset.component;
    const brushDefs = Object.entries(selections).filter(([, def]) => def.from === componentId && def.on === "brush");
    const data = plotData[componentId];
    if (brushDefs.length === 0 || !data) return;
    const startX = event.clientX, startY = event.clientY;
    const overlay = document.createElement("div");
    overlay.className = "dash-brush-rect";
    document.body.appendChild(overlay);
    const update = (x, y) => {
      overlay.style.left = Math.min(startX, x) + "px";
      overlay.style.top = Math.min(startY, y) + "px";
      overlay.style.width = Math.abs(x - startX) + "px";
      overlay.style.height = Math.abs(y - startY) + "px";
    };
    update(startX, startY);
    const move = (moveEvent) => update(moveEvent.clientX, moveEvent.clientY);
    const up = (upEvent) => {
      document.removeEventListener("mousemove", move);
      document.removeEventListener("mouseup", up);
      const left = Math.min(startX, upEvent.clientX), right = Math.max(startX, upEvent.clientX);
      const top = Math.min(startY, upEvent.clientY), bottom = Math.max(startY, upEvent.clientY);
      if (right - left < 4 && bottom - top < 4) { overlay.remove(); return; }
      suppressClickUntil = Date.now() + 300;
      const selected = [];
      for (const mark of container.querySelectorAll("[data-dash-mark]")) {
        const box = mark.getBoundingClientRect();
        if (box.right >= left && box.left <= right && box.bottom >= top && box.top <= bottom) {
          selected.push(Number(mark.dataset.dashMark));
        }
      }
      overlay.remove();
      if (selected.length === 0) return;
      for (const [name, def] of brushDefs) {
        const payload = selectionPayload(Object.assign({}, def, { name: name }), data, selected);
        if (payload) { postSelection(payload); break; }
      }
    };
    document.addEventListener("mousemove", move);
    document.addEventListener("mouseup", up);
    event.preventDefault();
  });
  document.addEventListener('click', (event) => {
    const target = event.target;
    if (!target || !target.closest) return;
    if (Date.now() < suppressClickUntil) return;
    if (target.closest('[data-clear-selections]')) {
      post({ type: 'clear_selections' });
      return;
    }
    const clearButton = target.closest('[data-clear-selection]');
    if (clearButton) {
      post({ type: 'clear_selection', name: clearButton.dataset.clearSelection });
      return;
    }
    const selectionElement = target.closest('[data-selection][data-values]');
    if (selectionElement) { activateSelectionElement(selectionElement); return; }
    const actionElement = target.closest('[data-action]');
    if (actionElement) {
      const action = parseAction(actionElement);
      if (action) dispatchAction(action);
      return;
    }
    const mark = target.closest('[data-dash-mark]');
    if (mark) { activateMark(mark); return; }
    const cell = target.closest('td');
    const table = cell && cell.closest('table');
    if (!cell || !table) return;
    const headers = Array.from(table.querySelectorAll('thead th')).map((th) => th.textContent.trim());
    const column = headers[cell.cellIndex];
    if (!column) return;
    const value = cell.textContent.trim();
    for (const [name, selection] of Object.entries(selections)) {
      if (selection.on === "brush" || selection.on === "hover") continue;
      if (Array.isArray(selection.dimensions) && selection.dimensions.includes(column)) {
        post({ type: 'set_selection', name, columns: [column], rows: [[value]] });
        return;
      }
    }
  });
  // Searchable select comboboxes: debounced /api/choices requests with
  // AbortController cancellation of stale keystrokes.
  const comboboxes = new WeakMap();
  function comboboxFor(input) {
    let state = comboboxes.get(input);
    if (state) return state;
    const container = input.closest("[data-combobox]");
    if (!container) return null;
    state = {
      input: input,
      container: container,
      list: container.querySelector(".dash-choices"),
      param: container.dataset.param,
      minChars: Number(container.dataset.minChars || 1),
      limit: Number(container.dataset.limit || 50),
      timer: null,
      controller: null,
      choices: [],
      active: -1
    };
    comboboxes.set(input, state);
    return state;
  }
  function closeChoices(state) {
    state.list.hidden = true;
    state.list.textContent = "";
    state.input.setAttribute("aria-expanded", "false");
    state.active = -1;
    state.choices = [];
  }
  function chooseCombo(state, value) {
    state.input.value = value;
    closeChoices(state);
    post({ type: "set_param", name: state.param, value: value });
  }
  function showChoices(state, choices) {
    state.choices = choices;
    state.active = choices.length ? 0 : -1;
    state.list.textContent = "";
    if (choices.length === 0) {
      const empty = document.createElement("li");
      empty.className = "dash-choice-empty";
      empty.textContent = "No matches";
      state.list.appendChild(empty);
    } else {
      choices.forEach(function (choice, index) {
        const item = document.createElement("li");
        item.setAttribute("role", "option");
        item.dataset.choice = choice;
        item.textContent = choice;
        item.setAttribute("aria-selected", index === 0 ? "true" : "false");
        state.list.appendChild(item);
      });
    }
    state.list.hidden = false;
    state.input.setAttribute("aria-expanded", "true");
  }
  async function fetchChoices(state, query) {
    if (state.controller) state.controller.abort();
    const controller = new AbortController();
    state.controller = controller;
    try {
      const url = "/api/choices?param=" + encodeURIComponent(state.param) + "&q=" + encodeURIComponent(query) + "&limit=" + state.limit;
      const response = await fetch(url, { signal: controller.signal });
      if (!response.ok) return;
      const payload = await response.json();
      if (controller.signal.aborted) return;
      showChoices(state, Array.isArray(payload.choices) ? payload.choices : []);
    } catch (error) {
      if (error && error.name !== "AbortError") console.error(error);
    }
  }
  document.addEventListener("input", function (event) {
    const input = event.target;
    if (!input || !input.matches || !input.matches("[data-search-input]")) return;
    const state = comboboxFor(input);
    if (!state) return;
    if (state.timer) clearTimeout(state.timer);
    const query = input.value.trim();
    if (query.length < state.minChars) { closeChoices(state); return; }
    state.timer = setTimeout(function () { fetchChoices(state, query); }, 200);
  });
  document.addEventListener("focusin", function (event) {
    const input = event.target;
    if (!input || !input.matches || !input.matches("[data-search-input]")) return;
    const state = comboboxFor(input);
    if (!state) return;
    const query = input.value.trim();
    if (query.length >= state.minChars) fetchChoices(state, query);
  });
  document.addEventListener("keydown", function (event) {
    const input = event.target;
    if (!input || !input.matches || !input.matches("[data-search-input]")) return;
    const state = comboboxFor(input);
    if (!state || state.list.hidden) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (state.choices.length === 0) return;
      const count = state.choices.length;
      state.active = event.key === "ArrowDown" ? (state.active + 1) % count : (state.active - 1 + count) % count;
      Array.from(state.list.querySelectorAll('li[role="option"]')).forEach(function (item, index) {
        item.setAttribute("aria-selected", index === state.active ? "true" : "false");
        if (index === state.active && item.scrollIntoView) item.scrollIntoView({ block: "nearest" });
      });
    } else if (event.key === "Enter") {
      if (state.active >= 0 && state.choices[state.active] !== undefined) {
        event.preventDefault();
        chooseCombo(state, state.choices[state.active]);
      }
    } else if (event.key === "Escape") {
      closeChoices(state);
    }
  });
  document.addEventListener("click", function (event) {
    const target = event.target;
    if (!target || !target.closest) return;
    const option = target.closest('.dash-choices li[role="option"]');
    if (option) {
      const container = option.closest("[data-combobox]");
      const input = container && container.querySelector("[data-search-input]");
      const state = input && comboboxFor(input);
      if (state) chooseCombo(state, option.dataset.choice);
      return;
    }
    if (!target.closest("[data-combobox]")) {
      for (const input of document.querySelectorAll("[data-search-input]")) {
        const state = comboboxFor(input);
        if (state) closeChoices(state);
      }
    }
  });

  function downloadBlob(filename, blob) {
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = filename;
    anchor.style.display = "none";
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    window.setTimeout(function () { URL.revokeObjectURL(url); }, 1000);
  }
  function findPlotContainer(root, component) {
    let current = root && root.parentElement;
    while (current) {
      const matches = Array.from(current.querySelectorAll('[data-kind="plot"]')).filter(function (node) {
        return node.getAttribute("data-component") === component;
      });
      if (matches.length === 1) return matches[0];
      current = current.parentElement;
    }
    return null;
  }
  function cleanPlotSvg(container) {
    const source = container && container.querySelector("svg");
    if (!source) return null;
    const clone = source.cloneNode(true);
    for (const mark of clone.querySelectorAll("[data-dash-mark]")) {
      mark.removeAttribute("data-dash-mark");
      mark.removeAttribute("role");
      mark.removeAttribute("tabindex");
      mark.removeAttribute("aria-label");
      mark.classList.remove("dash-selected", "dash-dimmed", "dash-hover-match", "dash-hover-dim");
    }
    clone.setAttribute("xmlns", "http://www.w3.org/2000/svg");
    return clone;
  }
  function rasterizeSvgToPng(svg, width, height) {
    return new Promise(function (resolve, reject) {
      const markup = new XMLSerializer().serializeToString(svg);
      const url = URL.createObjectURL(new Blob([markup], { type: "image/svg+xml;charset=utf-8" }));
      const image = new Image();
      image.onload = function () {
        const canvas = document.createElement("canvas");
        canvas.width = Math.max(1, Math.round(width * 2));
        canvas.height = Math.max(1, Math.round(height * 2));
        const context = canvas.getContext("2d");
        context.drawImage(image, 0, 0, canvas.width, canvas.height);
        URL.revokeObjectURL(url);
        canvas.toBlob(function (blob) {
          if (blob) resolve(blob);
          else reject(new Error("Could not encode PNG"));
        }, "image/png");
      };
      image.onerror = function () {
        URL.revokeObjectURL(url);
        reject(new Error("Could not rasterise plot SVG"));
      };
      image.src = url;
    });
  }
  window.dashExportRequest = async function (component, format, context) {
    const root = context && context.root;
    const basename = (root && root.getAttribute("data-dash-export-basename")) || "dashboard-component";
    if (format === "png") {
      const container = findPlotContainer(root, component);
      if (!container) throw new Error("Plot is not available for export");
      const svg = cleanPlotSvg(container);
      const width = Number(container.getAttribute("data-width") || 900);
      const height = Number(container.getAttribute("data-height") || 420);
      const blob = await rasterizeSvgToPng(svg, width, height);
      downloadBlob(basename + ".png", blob);
      return;
    }
    const response = await fetch("/api/export?component=" + encodeURIComponent(component) + "&format=" + encodeURIComponent(format), {
      credentials: "same-origin",
      cache: "no-store"
    });
    if (!response.ok) throw new Error((await response.text()) || ("Export failed (" + response.status + ")"));
    const blob = await response.blob();
    let filename = basename + "." + format;
    const disposition = response.headers.get("Content-Disposition") || "";
    const match = /filename="([^"]+)"/.exec(disposition);
    if (match) filename = match[1];
    downloadBlob(filename, blob);
  };

  renderChips();
  applyHighlight();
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
import { ClientDashboard, bindDashboardDom, installDashboardExport } from __CLIENT__;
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
  let pendingStatePost = null;
  const postHybridState = async (payload) => {
    if (pendingStatePost) pendingStatePost.abort();
    const controller = new AbortController();
    pendingStatePost = controller;
    try {
      const response = await fetch("/api/state", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
        signal: controller.signal
      });
      if (!response.ok) {
        console.error(await response.text());
        return false;
      }
      window.location.reload();
      return true;
    } catch (error) {
      if (error && error.name === "AbortError") return true;
      console.error(error);
      return false;
    } finally {
      if (pendingStatePost === controller) pendingStatePost = null;
    }
  };
  const options = hybrid ? {
    onParam: async (name, value, mode) => {
      const payload = { type: "set_param", name, value };
      if (mode && mode !== "replace") payload.mode = mode;
      return postHybridState(payload);
    },
    onAction: async (action) => {
      if (!action || typeof action !== "object") return false;
      if (action.type === "switch_tab" || action.type === "open_url") return false;
      if (action.type === "reset_selections") return postHybridState({ type: "clear_selections" });
      if (action.type === "reset_params") return postHybridState({ type: "reset_params" });
      if (action.type === "set_param") {
        const payload = { type: "set_param", name: action.name, value: action.value };
        if (action.mode && action.mode !== "replace") payload.mode = action.mode;
        return postHybridState(payload);
      }
      return false;
    }
  } : {};
  bindDashboardDom(client, document, options);
  if (typeof installDashboardExport === "function") {
    installDashboardExport(client, document, { serverMode: hybrid });
  }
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
fn component_key_for(dashboard: &Dashboard, target: &Component) -> Option<String> {
    fn explicit_id(component: &Component) -> Option<String> {
        match component {
            Component::Plot(block) | Component::Table(block) => block.id.clone(),
            Component::Metric(card) => card.id.clone(),
            Component::Gauge(card) => card.id.clone(),
            Component::Funnel(block) => block.id.clone(),
            Component::Pivot(block) => block.id.clone(),
            Component::Image(block) => block.id.clone(),
            Component::Button(block) => block.id.clone(),
            Component::Input(_) | Component::Text(_) | Component::Code(_) => None,
        }
    }
    fn walk(nodes: &[LayoutNode], prefix: &str, target: &Component) -> Option<String> {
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
                LayoutNode::Component(component) => {
                    if std::ptr::eq(component, target) {
                        return Some(explicit_id(component).unwrap_or(path));
                    }
                }
            }
        }
        None
    }
    walk(&dashboard.layout, "layout", target).or_else(|| explicit_id(target))
}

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

fn safe_grid_placement(node: &LayoutNode, fallback_row: usize) -> GridPlacement {
    match node_placement(node) {
        Ok(Some(placement)) => placement,
        _ => {
            let (_, height) = grid_item_kind(node).default_size();
            GridPlacement {
                col: 1,
                row: fallback_row as u32 + 1,
                w: GRID_COLUMNS,
                h: height,
            }
        }
    }
}

fn render_grid_item<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    item: &dash_ir::grid::GridItemRef<'_>,
    fallback_row: usize,
) -> Result<String, RenderError> {
    let placement = safe_grid_placement(item.node, fallback_row);
    let kind = grid_item_kind(item.node);
    let (min_w, min_h) = kind.min_size();
    let below_min = placement.w < min_w || placement.h < min_h;
    let inner = render_node(ctx, item.node, false)?;
    let class = if below_min {
        format!("grid-item {} below-min", kind.css_name())
    } else {
        format!("grid-item {}", kind.css_name())
    };
    Ok(format!(
        "<div class=\"{class}\" style=\"grid-column: {} / span {}; grid-row: {} / span {}; --dash-h: {};\" data-dash-grid-item data-grid-kind=\"{}\" data-col=\"{}\" data-row=\"{}\" data-w=\"{}\" data-h=\"{}\" data-dash-path=\"{}\">\n{inner}\n</div>",
        placement.col,
        placement.w,
        placement.row,
        placement.h,
        placement.h,
        kind.css_name(),
        placement.col,
        placement.row,
        placement.w,
        placement.h,
        escape_attr(&item.path)
    ))
}

fn render_grid_panel<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    tab: &dash_ir::grid::GridTab<'_>,
    index: usize,
    explicit_tabs: bool,
) -> Result<String, RenderError> {
    let mut items: Vec<(GridPlacement, &dash_ir::grid::GridItemRef<'_>)> = tab
        .items
        .iter()
        .enumerate()
        .map(|(item_index, item)| (safe_grid_placement(item.node, item_index), item))
        .collect();
    items.sort_by_key(|(placement, item)| (placement.row, placement.col, item.path.clone()));
    let mut body = String::new();
    for (_, item) in items {
        body.push_str(&render_grid_item(ctx, item, 0)?);
        body.push('\n');
    }
    if explicit_tabs {
        let hidden = if index == 0 { "" } else { " hidden" };
        Ok(format!(
            "<div class=\"dash-grid bslib-grid\" role=\"tabpanel\" id=\"dash-tab-panel-{index}\" aria-labelledby=\"dash-tab-button-{index}\" data-dash-panel=\"{}\"{hidden}>\n{body}</div>",
            escape_attr(&tab.id)
        ))
    } else {
        Ok(format!(
            "<div class=\"dash-grid bslib-grid\" data-dash-panel=\"{}\" data-dash-implicit-tab=\"true\">\n{body}</div>",
            escape_attr(&tab.id)
        ))
    }
}

fn render_grid_content<R: Reader>(ctx: &RenderCtx<'_, R>) -> Result<String, RenderError> {
    let layout = grid_layout(ctx.dashboard);
    if !layout.explicit_tabs {
        let tab = layout
            .tabs
            .first()
            .cloned()
            .unwrap_or(dash_ir::grid::GridTab {
                id: "main".to_string(),
                title: String::new(),
                path: "layout".to_string(),
                items: Vec::new(),
            });
        return render_grid_panel(ctx, &tab, 0, false);
    }
    let mut out = String::from(
        "<div class=\"dash-tabs\" data-dash-tabs>\n<div class=\"dash-tablist\" role=\"tablist\" aria-label=\"Dashboard tabs\">\n",
    );
    for (index, tab) in layout.tabs.iter().enumerate() {
        let selected = index == 0;
        out.push_str(&format!(
            "<button type=\"button\" class=\"dash-tab-button{}\" id=\"dash-tab-button-{index}\" role=\"tab\" aria-selected=\"{}\" aria-controls=\"dash-tab-panel-{index}\" tabindex=\"{}\" data-dash-tab-target=\"{}\">{}</button>\n",
            if selected { " active" } else { "" },
            if selected { "true" } else { "false" },
            if selected { "0" } else { "-1" },
            escape_attr(&tab.id),
            escape_html(&tab.title)
        ));
    }
    out.push_str("</div>\n<div class=\"dash-tab-panels\">\n");
    for (index, tab) in layout.tabs.iter().enumerate() {
        out.push_str(&render_grid_panel(ctx, tab, index, true)?);
        out.push('\n');
    }
    out.push_str("</div>\n</div>\n");
    Ok(out)
}

fn render_node<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    node: &LayoutNode,
    in_card: bool,
) -> Result<String, RenderError> {
    match node {
        LayoutNode::Section(section) => render_section(ctx, section),
        LayoutNode::Card(card) => render_card(ctx, card),
        LayoutNode::Group(group) => render_group(ctx, group),
        LayoutNode::Component(component) => render_component(ctx, component, in_card),
    }
}

fn render_section<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    section: &SectionNode,
) -> Result<String, RenderError> {
    let children = section
        .children
        .iter()
        .map(|child| render_node(ctx, child, false))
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
        2 => {
            let kpi_row = !section.children.is_empty()
                && section
                    .children
                    .iter()
                    .all(|child| matches!(child, LayoutNode::Component(Component::Metric(_))));
            Ok(format!(
                "<div class=\"row bslib-grid{}\" data-height=\"{}\">{children}</div>",
                if kpi_row { " kpi-row" } else { "" },
                escape_attr(
                    section
                        .attrs
                        .get("height")
                        .map(String::as_str)
                        .unwrap_or("")
                )
            ))
        }
        3 => Ok(format!(
            "<div class=\"col bslib-grid-item\"{style}>{children}</div>"
        )),
        level => Ok(format!(
            "<section class=\"level-{level}\">{children}</section>"
        )),
    }
}

fn render_group<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    group: &GroupNode,
) -> Result<String, RenderError> {
    let children = group
        .children
        .iter()
        .map(|child| render_node(ctx, child, false))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    if group.classes.iter().any(|class| class == "sidebar") {
        return Ok(format!("<div class=\"sidebar-inner\">{children}</div>"));
    }
    let classes = group.classes.join(" ");
    Ok(format!(
        "<div class=\"group {}\">{children}</div>",
        escape_attr(&classes)
    ))
}

fn render_card<R: Reader>(ctx: &RenderCtx<'_, R>, card: &CardNode) -> Result<String, RenderError> {
    let children = card
        .children
        .iter()
        .map(|child| render_node(ctx, child, true))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    let title = card
        .title
        .as_ref()
        .map(|title| format!("<h3>{}</h3>", escape_html(title)))
        .unwrap_or_default();
    Ok(format!(
        "<div class=\"card bslib-card card-body\">{title}{children}</div>"
    ))
}

fn component_export_title(dashboard: &Dashboard, component: &Component) -> Option<String> {
    match component {
        Component::Plot(block) | Component::Table(block) => block.title.clone(),
        Component::Metric(card) => card.title.clone().or_else(|| {
            dashboard
                .frontmatter
                .metrics
                .get(&card.metric)
                .and_then(|metric| metric.label.clone())
        }),
        Component::Gauge(card) => card.title.clone().or_else(|| {
            dashboard
                .frontmatter
                .metrics
                .get(&card.metric)
                .and_then(|metric| metric.label.clone())
        }),
        Component::Funnel(block) => block.title.clone(),
        Component::Pivot(block) => block.title.clone(),
        _ => None,
    }
}

fn export_toolbar_html(dashboard: &Dashboard, component: &Component, key: &str) -> Option<String> {
    let formats = export_formats_for_component(dashboard, component);
    if formats.is_empty() {
        return None;
    }
    let title = component_export_title(dashboard, component)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| key.to_string());
    let basename = crate::export::export_download_basename(dashboard, key);
    let (kind_attr, metric_attr) = match component {
        Component::Plot(_) => ("plot", None),
        Component::Table(_) => ("table", None),
        Component::Metric(card) => ("kpi", Some(card.metric.as_str())),
        Component::Gauge(card) => ("gauge", Some(card.metric.as_str())),
        Component::Funnel(_) => ("funnel", None),
        Component::Pivot(_) => ("pivot", None),
        _ => ("component", None),
    };
    let metric_attr = metric_attr
        .map(|metric| format!(" data-dash-export-metric=\"{}\"", escape_attr(metric)))
        .unwrap_or_default();
    let mut groups = String::new();
    for (image, name) in [(true, "Image"), (false, "Data")] {
        let items = formats
            .iter()
            .filter(|format| format.is_image() == image)
            .map(|format| {
                format!(
                    "<button type=\"button\" class=\"dash-export-item\" role=\"menuitem\" data-dash-export-format=\"{}\">{}</button>",
                    format.id(),
                    format.id().to_ascii_uppercase()
                )
            })
            .collect::<Vec<_>>();
        if !items.is_empty() {
            groups.push_str(&format!(
                "<div class=\"dash-export-group\" role=\"group\" aria-label=\"{name}\"><div class=\"dash-export-group-label\" aria-hidden=\"true\">{name}</div>{}</div>",
                items.join("")
            ));
        }
    }
    Some(format!(
        "<div class=\"dash-export\" data-dash-export data-dash-export-component=\"{key}\" data-dash-export-basename=\"{basename}\" data-dash-export-kind=\"{kind_attr}\"{metric_attr}><details class=\"dash-export-details\"><summary class=\"dash-export-toggle\" aria-label=\"Export {title}\"><span class=\"dash-export-label\">Export</span><span class=\"dash-export-caret\" aria-hidden=\"true\">▾</span></summary><div class=\"dash-export-menu\" role=\"menu\" aria-label=\"Export {title}\">{groups}</div></details><span class=\"dash-export-error\" data-dash-export-error role=\"alert\" hidden></span></div>",
        key = escape_attr(key),
        basename = escape_attr(&basename),
        title = escape_attr(&title),
    ))
}

fn render_component<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    component: &Component,
    in_card: bool,
) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let html = match component {
        Component::Plot(block) => render_ggsql_plot(ctx, block, in_card)?,
        Component::Table(block) => render_ggsql_table(ctx, block, in_card)?,
        Component::Metric(card) => {
            let value = metric_value(dashboard, ctx.runtime, ctx.executor, &card.metric)?;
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
                "<div class=\"metric-output bslib-value-box value-box-grid\" data-kind=\"metric\" data-metric=\"{}\" data-format=\"{}\"><div class=\"kpi-label value-box-title\">{}</div><div class=\"kpi-value value-box-value\" data-kpi-value aria-live=\"polite\">{}</div></div>",
                escape_attr(&card.metric),
                escape_attr(&format_attr),
                escape_html(&title),
                escape_html(&value)
            );
            if in_card {
                inner
            } else {
                format!(
                    "<div class=\"card kpi-card bslib-card bslib-value-box card-body\">{inner}</div>"
                )
            }
        }
        Component::Input(input) => {
            render_input(dashboard, ctx.runtime, ctx.executor, input, ctx.options)?
        }
        Component::Text(text) => {
            let inner = format!("<p>{}</p>", escape_html(&text.text));
            if in_card {
                inner
            } else {
                format!("<div class=\"card text-card bslib-card card-body\">{inner}</div>")
            }
        }
        Component::Code(code) => {
            let inner = format!(
                "<pre><code class=\"language-{}\">{}</code></pre>",
                escape_attr(&code.language),
                escape_html(&code.code)
            );
            if in_card {
                inner
            } else {
                format!("<div class=\"card bslib-card card-body\">{inner}</div>")
            }
        }
        Component::Gauge(card) => render_gauge(ctx, card, in_card)?,
        Component::Funnel(block) => {
            let key = component_key_for(dashboard, component).unwrap_or_default();
            render_funnel(ctx, block, &key, in_card)?
        }
        Component::Pivot(block) => {
            let key = component_key_for(dashboard, component).unwrap_or_default();
            render_pivot(ctx, block, &key, in_card)?
        }
        Component::Image(block) => {
            let key = component_key_for(dashboard, component).unwrap_or_default();
            render_image(ctx, block, &key, in_card)?
        }
        Component::Button(block) => render_button(ctx, block, in_card)?,
    };
    if ctx.show_export
        && let Some(key) = component_key_for(dashboard, component)
        && let Some(toolbar) = export_toolbar_html(dashboard, component, &key)
    {
        return Ok(format!("{toolbar}{html}"));
    }
    Ok(html)
}

fn render_ggsql_plot<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    block: &GgsqlBlock,
    in_card: bool,
) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let id = block
        .id
        .clone()
        .or_else(|| component_key_for_block(dashboard, block))
        .unwrap_or_else(|| "plot".to_string());
    ensure_render_fonts();
    let query = ctx.executor.component_query(ctx.runtime, &id)?;
    let spec = ctx.executor.execute_resolved(&query)?;
    let plot_data = plot_data_from_spec(&spec);
    let width = attr_dimension(&block.attrs, "width", 900);
    let height = attr_dimension(&block.attrs, "height", 420);
    let svg = SvgWriter::new(width, height, 96.0)
        .id_prefix(format!("{id}-"))
        .render(&spec)
        .map_err(|err| RenderError::Ggsql(err.to_string()))?;
    let svg = if let Some(data) = &plot_data {
        let label_columns: Vec<String> = dashboard
            .frontmatter
            .selections
            .values()
            .filter(|selection| {
                selection.from == id
                    && matches!(
                        selection.on,
                        SelectionGesture::Click | SelectionGesture::Brush
                    )
            })
            .flat_map(|selection| selection.dimensions.clone())
            .collect();
        let (annotated, interactive) = annotate_svg_marks(&svg, data, &label_columns);
        if interactive {
            ctx.plot_data.borrow_mut().insert(id.clone(), data.clone());
        }
        annotated
    } else {
        svg
    };
    let title = block
        .title
        .as_ref()
        .map(|title| format!("<h3>{}</h3>", escape_html(title)))
        .unwrap_or_default();
    let output = format!(
        "<div class=\"component-output\" data-kind=\"plot\" data-component=\"{}\" data-width=\"{}\" data-height=\"{}\" role=\"figure\" aria-label=\"{}\">{svg}</div>",
        escape_attr(&id),
        width,
        height,
        escape_attr(block.title.as_deref().unwrap_or(&id))
    );
    if in_card {
        Ok(format!("{title}{output}"))
    } else {
        Ok(format!(
            "<div class=\"card plot-card bslib-card card-body\">{title}{output}</div>"
        ))
    }
}

fn render_ggsql_table<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    block: &GgsqlBlock,
    in_card: bool,
) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let id = block
        .id
        .clone()
        .or_else(|| component_key_for_block(dashboard, block))
        .unwrap_or_else(|| "table".to_string());
    let query = ctx.executor.component_query(ctx.runtime, &id)?;
    let spec = ctx.executor.execute_resolved(&query)?;
    let html = HtmlWriter::new()
        .render(&spec)
        .map_err(|err| RenderError::Ggsql(err.to_string()))?;
    let title = block
        .title
        .as_ref()
        .map(|title| format!("<h3>{}</h3>", escape_html(title)))
        .unwrap_or_default();
    let output = format!(
        "<div class=\"component-output\" data-kind=\"table\" data-component=\"{}\" aria-label=\"{}\">{html}</div>",
        escape_attr(&id),
        escape_attr(block.title.as_deref().unwrap_or(&id))
    );
    if in_card {
        Ok(format!("{title}{output}"))
    } else {
        Ok(format!(
            "<div class=\"card table-card bslib-card card-body\">{title}{output}</div>"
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
    runtime: &Runtime,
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
    if param.kind != dash_ir::ParamKind::SearchSelect
        && choices.is_empty()
        && let Some(sql) = &param.from
        && let Ok(df) = executor.execute_warehouse_sql(sql)
        && let Ok(column) = df.column(&df.get_column_names()[0])
    {
        let limit = param
            .limit
            .map(|limit| limit as usize)
            .unwrap_or(usize::MAX);
        for row in 0..df.height().min(limit) {
            choices.push(value_to_string(column, row));
        }
    }
    // Prefer the live runtime value (it may differ from the default after a
    // parameter change); fall back to the declared default.
    let current_value = runtime
        .params()
        .get(&param_name_raw)
        .cloned()
        .or_else(|| param.default.clone());
    let selected_values: Vec<String> = match &current_value {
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
        dash_ir::ParamKind::SearchSelect => {
            let min_chars = param.min_chars.unwrap_or(1).max(1);
            let limit = param.limit.unwrap_or(50).max(1);
            format!(
                "<label for=\"{control_id}\">{label_html}</label><div class=\"dash-combobox\" data-combobox data-param=\"{param_name}\" data-min-chars=\"{min_chars}\" data-limit=\"{limit}\"><input id=\"{control_id}\" type=\"search\" role=\"combobox\" aria-autocomplete=\"list\" aria-expanded=\"false\" aria-controls=\"{control_id}-list\" autocomplete=\"off\" data-search-input value=\"{}\" placeholder=\"Type to search...\"{disabled}><ul id=\"{control_id}-list\" class=\"dash-choices\" role=\"listbox\" hidden></ul></div>",
                escape_attr(&selected)
            )
        }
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
    Ok(format!(
        "<div class=\"input-placeholder\" data-param=\"{param_name}\">{body}</div>"
    ))
}

fn metric_raw_value<R: Reader>(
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
    Ok(value_to_string(column, 0))
}

fn metric_value<R: Reader>(
    dashboard: &Dashboard,
    runtime: &Runtime,
    executor: &Executor<R>,
    name: &str,
) -> Result<String, RenderError> {
    let raw = metric_raw_value(runtime, executor, name)?;
    let metric: Option<&Metric> = dashboard.frontmatter.metrics.get(name);
    Ok(format_metric(
        &raw,
        metric.and_then(|m| m.format.as_deref()),
    ))
}

fn threshold_color(color: &str) -> &'static str {
    match color {
        "ok" => "#15803d",
        "warning" => "#b45309",
        "danger" => "#b42318",
        "accent" => "#2563eb",
        _ => "#64748b",
    }
}

fn action_json(action: &ComponentAction) -> String {
    serde_json::json!({
        "type": match action.kind {
            ActionType::ResetSelections => "reset_selections",
            ActionType::ResetParams => "reset_params",
            ActionType::SetParam => "set_param",
            ActionType::SwitchTab => "switch_tab",
            ActionType::OpenUrl => "open_url",
        },
        "name": action.name,
        "value": action.value,
        "mode": match action.mode {
            dash_ir::ParamSetMode::Replace => "replace",
            dash_ir::ParamSetMode::Add => "add",
            dash_ir::ParamSetMode::Remove => "remove",
            dash_ir::ParamSetMode::Toggle => "toggle",
        },
        "tab": action.tab,
        "url": action.url,
    })
    .to_string()
}

fn render_gauge<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    card: &GaugeCard,
    in_card: bool,
) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let metric = dashboard.frontmatter.metrics.get(&card.metric);
    let raw = metric_raw_value(ctx.runtime, ctx.executor, &card.metric)?;
    let formatted = format_metric(&raw, metric.and_then(|m| m.format.as_deref()));
    let value = raw.trim().parse::<f64>().ok();
    let min = card.min.unwrap_or(0.0);
    let max = card.max.unwrap_or(100.0);
    let span = if max > min { max - min } else { 1.0 };
    let ratio = value
        .map(|v| ((v - min) / span).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    let color = card
        .thresholds
        .iter()
        .find(|t| value.map(|v| v <= t.to).unwrap_or(false))
        .map(|t| threshold_color(&t.color))
        .unwrap_or("#2563eb");
    let circumference = 2.0 * std::f64::consts::PI * 70.0;
    let dash = circumference * ratio;
    let title = card
        .title
        .clone()
        .or_else(|| metric.and_then(|m| m.label.clone()))
        .unwrap_or_else(|| card.metric.clone());
    let target = card.target.map(|target| {
        let t_ratio = ((target - min) / span).clamp(0.0, 1.0);
        let angle = -90.0 + t_ratio * 360.0;
        let rad = angle.to_radians();
        format!("<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#17212b\" stroke-width=\"3\"/>", 100.0 + 58.0 * rad.cos(), 100.0 + 58.0 * rad.sin(), 100.0 + 82.0 * rad.cos(), 100.0 + 82.0 * rad.sin())
    }).unwrap_or_default();
    let format_attr = metric.and_then(|m| m.format.clone()).unwrap_or_default();
    let thresholds_json = serde_json::to_string(
        &card
            .thresholds
            .iter()
            .map(|t| serde_json::json!({ "to": t.to, "color": t.color }))
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let inner = format!(
        "<div class=\"dash-gauge\" data-kind=\"gauge\" data-metric=\"{}\" data-value=\"{}\" data-min=\"{}\" data-max=\"{}\" data-format=\"{}\" data-title=\"{}\" data-thresholds=\"{}\" role=\"img\" aria-label=\"{}: {}\"><div class=\"dash-gauge-title\">{}</div><svg viewBox=\"0 0 200 200\" class=\"dash-gauge-svg\" aria-hidden=\"true\"><circle cx=\"100\" cy=\"100\" r=\"70\" fill=\"none\" stroke=\"#e2e8f0\" stroke-width=\"16\"/><circle data-gauge-arc cx=\"100\" cy=\"100\" r=\"70\" fill=\"none\" stroke=\"{}\" stroke-width=\"16\" stroke-linecap=\"round\" stroke-dasharray=\"{:.2} {:.2}\" transform=\"rotate(-90 100 100)\"/>{}</svg><div class=\"dash-gauge-value\" data-gauge-value>{}</div><div class=\"dash-gauge-range\">{} – {}</div></div>",
        escape_attr(&card.metric),
        escape_attr(&raw),
        escape_attr(&min.to_string()),
        escape_attr(&max.to_string()),
        escape_attr(&format_attr),
        escape_attr(&title),
        escape_attr(&thresholds_json),
        escape_attr(&title),
        escape_attr(&formatted),
        escape_html(&title),
        color,
        dash,
        circumference,
        target,
        escape_html(&formatted),
        escape_html(&format_metric(
            &min.to_string(),
            metric.and_then(|m| m.format.as_deref())
        )),
        escape_html(&format_metric(
            &max.to_string(),
            metric.and_then(|m| m.format.as_deref())
        ))
    );
    if in_card {
        Ok(inner)
    } else {
        Ok(format!(
            "<div class=\"card gauge-card bslib-card card-body\">{inner}</div>"
        ))
    }
}

fn render_funnel<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    block: &FunnelBlock,
    component_key: &str,
    in_card: bool,
) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let mut values: Vec<(f64, String, String)> = Vec::new();
    for stage in &block.stages {
        let metric = dashboard.frontmatter.metrics.get(&stage.metric);
        let raw = metric_raw_value(ctx.runtime, ctx.executor, &stage.metric)?;
        let formatted = format_metric(&raw, metric.and_then(|m| m.format.as_deref()));
        let value = raw.trim().parse::<f64>().unwrap_or(0.0).max(0.0);
        let label = stage
            .label
            .clone()
            .or_else(|| metric.and_then(|m| m.label.clone()))
            .unwrap_or_else(|| stage.metric.clone());
        values.push((value, formatted, label));
    }
    let first = values.first().map(|v| v.0).unwrap_or(0.0).max(1e-9);
    let component_id = if component_key.is_empty() {
        block.id.clone().unwrap_or_default()
    } else {
        component_key.to_string()
    };
    let selection = dashboard.frontmatter.selections.iter().find(|(_, sel)| {
        sel.from == component_id
            && sel.on == SelectionGesture::Click
            && matches!(
                sel.self_mode,
                SelfMode::Keep | SelfMode::Highlight | SelfMode::Filter
            )
    });
    let title = block.title.clone().unwrap_or_else(|| "Funnel".to_string());
    let mut rows = String::new();
    let mut previous: Option<f64> = None;
    for (index, (value, formatted, label)) in values.iter().enumerate() {
        let pct_first = value / first * 100.0;
        let conversion = previous.map(|p| if p > 0.0 { value / p * 100.0 } else { 0.0 });
        let width = (pct_first / 100.0 * 100.0).clamp(0.0, 100.0);
        let stage = &block.stages[index];
        let stage_value = stage
            .value
            .clone()
            .unwrap_or_else(|| serde_json::Value::String(stage.metric.clone()));
        let metric_format = dashboard
            .frontmatter
            .metrics
            .get(&stage.metric)
            .and_then(|m| m.format.clone())
            .unwrap_or_default();
        let stage_attrs = format!(
            "data-metric=\"{}\" data-format=\"{}\"",
            escape_attr(&stage.metric),
            escape_attr(&metric_format)
        );
        let tag = if let Some((sel_name, sel_def)) = selection {
            let dimension = block
                .selection_dimension
                .clone()
                .or_else(|| sel_def.dimensions.first().cloned())
                .unwrap_or_default();
            let values_json = serde_json::json!({ dimension: stage_value }).to_string();
            format!(
                "<button type=\"button\" class=\"dash-funnel-stage\" data-kind=\"funnel-stage\" {stage_attrs} data-selection=\"{}\" data-values=\"{}\" aria-label=\"{}: {}\" aria-pressed=\"false\">",
                escape_attr(sel_name),
                escape_attr(&values_json),
                escape_attr(label),
                escape_attr(formatted)
            )
        } else {
            format!("<div class=\"dash-funnel-stage\" data-kind=\"funnel-stage\" {stage_attrs}>")
        };
        let close = if selection.is_some() {
            "</button>"
        } else {
            "</div>"
        };
        rows.push_str(&format!(
            "{}<span class=\"dash-funnel-label\">{}</span><span class=\"dash-funnel-bar\"><span data-funnel-bar style=\"width:{:.1}%\"></span></span><span class=\"dash-funnel-value\" data-funnel-value>{} · {:.1}%{}</span>{}",
            tag,
            escape_html(label),
            width,
            escape_html(formatted),
            pct_first,
            conversion.map(|c| format!(" · {c:.1}% prev")).unwrap_or_default(),
            close
        ));
        previous = Some(*value);
    }
    let inner = format!(
        "<div class=\"dash-funnel\" data-kind=\"funnel\" data-component=\"{}\"><div class=\"dash-funnel-title\">{}</div>{rows}</div>",
        escape_attr(&component_id),
        escape_html(&title)
    );
    if in_card {
        Ok(inner)
    } else {
        Ok(format!(
            "<div class=\"card funnel-card bslib-card card-body\">{inner}</div>"
        ))
    }
}

type PivotValues = Vec<serde_json::Value>;
type PivotRowMap = BTreeMap<Vec<String>, PivotValues>;
type PivotColMap = BTreeMap<String, PivotValues>;

fn pivot_missing_text(agg: PivotAgg, format: Option<&str>) -> String {
    match agg {
        PivotAgg::Sum | PivotAgg::Count => format_metric("0", format),
        _ => "—".to_string(),
    }
}

fn pivot_cell_value(df: &ggsql::DataFrame, column: &str, row: usize) -> serde_json::Value {
    let raw = df
        .column(column)
        .map(|col| value_to_string(col, row))
        .unwrap_or_default();
    if raw.is_empty() || raw == "NULL" || raw == "null" {
        serde_json::Value::Null
    } else if let Ok(number) = raw.parse::<f64>() {
        serde_json::Number::from_f64(number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::String(raw))
    } else {
        serde_json::Value::String(raw)
    }
}

fn pivot_value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn pivot_format_value(value_def: &dash_ir::PivotValue, value: &serde_json::Value) -> String {
    if value.is_null() {
        return pivot_missing_text(value_def.agg, value_def.format.as_deref());
    }
    match value_def.agg {
        PivotAgg::Concat => {
            let mut text = pivot_value_text(value);
            if text.chars().count() > 200 {
                text = text.chars().take(199).collect::<String>() + "…";
            }
            text
        }
        _ => format_metric(&pivot_value_text(value), value_def.format.as_deref()),
    }
}

fn pivot_values_html(values: &[serde_json::Value], defs: &[dash_ir::PivotValue]) -> String {
    defs.iter()
        .enumerate()
        .map(|(index, value_def)| {
            let value = values
                .get(index)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            format!(
                "<span class=\"dash-pivot-value\">{}</span>",
                escape_html(&pivot_format_value(value_def, &value))
            )
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// First selection emitted by `component_id` for `gesture` whose dimensions
/// are all available on the clicked target.
fn pivot_selection(
    dashboard: &Dashboard,
    component_id: &str,
    gesture: SelectionGesture,
    available: &[String],
) -> Option<(String, Vec<String>)> {
    dashboard
        .frontmatter
        .selections
        .iter()
        .find_map(|(name, sel)| {
            if sel.from != component_id || sel.on != gesture || sel.dimensions.is_empty() {
                return None;
            }
            if sel.dimensions.iter().all(|dim| available.contains(dim)) {
                Some((name.clone(), sel.dimensions.clone()))
            } else {
                None
            }
        })
}

fn pivot_selection_values(
    dims: &[String],
    row_dims: &[String],
    row_values: &[serde_json::Value],
    col_dim: &str,
    col_value: &serde_json::Value,
) -> Option<String> {
    let mut map = serde_json::Map::new();
    for dim in dims {
        if let Some(index) = row_dims.iter().position(|candidate| candidate == dim) {
            let value = row_values
                .get(index)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            if value.is_null() {
                return None;
            }
            map.insert(dim.clone(), value);
        } else if dim == col_dim {
            if col_value.is_null() {
                return None;
            }
            map.insert(dim.clone(), col_value.clone());
        } else {
            return None;
        }
    }
    Some(serde_json::Value::Object(map).to_string())
}

fn pivot_selection_button(
    selection: &Option<(String, Vec<String>)>,
    values_json: &Option<String>,
    inner: &str,
) -> String {
    match (selection, values_json) {
        (Some((name, _)), Some(values)) => format!(
            "<button type=\"button\" class=\"dash-pivot-click\" data-selection=\"{}\" data-values=\"{}\" aria-pressed=\"false\">{inner}</button>",
            escape_attr(name),
            escape_attr(values)
        ),
        _ => inner.to_string(),
    }
}

fn render_pivot<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    _block: &PivotBlock,
    component_key: &str,
    in_card: bool,
) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let plan = ctx
        .runtime
        .render_pivot_sql_with_cache(component_key, &BTreeMap::new())?;
    let pivot_id = if component_key.is_empty() {
        plan.id.clone()
    } else {
        component_key.to_string()
    };
    let row_dims = plan.rows.clone();
    let col_dim = plan.columns.clone();
    let value_defs = plan.values.clone();

    let cell_df = ctx.executor.execute_warehouse_sql(&plan.cell_sql)?;
    let mut col_keys: Vec<String> = Vec::new();
    let mut col_json: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let mut row_keys: Vec<Vec<String>> = Vec::new();
    let mut row_json: BTreeMap<Vec<String>, Vec<serde_json::Value>> = BTreeMap::new();
    let mut cells: BTreeMap<(Vec<String>, String), Vec<serde_json::Value>> = BTreeMap::new();
    for r in 0..cell_df.height() {
        let row_values: Vec<serde_json::Value> = (0..row_dims.len())
            .map(|i| pivot_cell_value(&cell_df, &format!("r{i}"), r))
            .collect();
        let row_key: Vec<String> = row_values.iter().map(pivot_value_text).collect();
        let col_value = pivot_cell_value(&cell_df, "c0", r);
        let col_key = pivot_value_text(&col_value);
        let values: Vec<serde_json::Value> = (0..value_defs.len())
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
     -> Result<(PivotRowMap, PivotColMap), ExecError> {
        let df = ctx.executor.execute_warehouse_sql(sql)?;
        let mut by_rows = BTreeMap::new();
        let mut by_cols = BTreeMap::new();
        for r in 0..df.height() {
            let values: Vec<serde_json::Value> = (0..value_defs.len())
                .map(|i| pivot_cell_value(&df, &format!("v{i}"), r))
                .collect();
            if with_col {
                let col_key = pivot_value_text(&pivot_cell_value(&df, "c0", r));
                by_cols.insert(col_key, values);
            } else {
                let key: Vec<String> = (0..row_count)
                    .map(|i| pivot_value_text(&pivot_cell_value(&df, &format!("r{i}"), r)))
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
    let grand_total: Vec<serde_json::Value> = if let Some(sql) = &plan.grand_total_sql {
        let df = ctx.executor.execute_warehouse_sql(sql)?;
        if df.height() > 0 {
            (0..value_defs.len())
                .map(|i| pivot_cell_value(&df, &format!("v{i}"), 0))
                .collect()
        } else {
            vec![serde_json::Value::Null; value_defs.len()]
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

    let mut cell_available = row_dims.clone();
    cell_available.push(col_dim.clone());
    let body_selection = pivot_selection(
        dashboard,
        &pivot_id,
        SelectionGesture::Click,
        &cell_available,
    );
    let row_selection =
        pivot_selection(dashboard, &pivot_id, SelectionGesture::RowClick, &row_dims);
    let col_selection = pivot_selection(
        dashboard,
        &pivot_id,
        SelectionGesture::ColumnClick,
        std::slice::from_ref(&col_dim),
    );

    let column_header: String = col_keys
        .iter()
        .map(|key| {
            let inner = if key.is_empty() {
                "—".to_string()
            } else {
                escape_html(key)
            };
            let col_value = col_json
                .get(key)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let values = col_selection
                .as_ref()
                .and_then(|(_, dims)| pivot_selection_values(dims, &[], &[], &col_dim, &col_value));
            let content = if values.is_some() {
                pivot_selection_button(&col_selection, &values, &inner)
            } else {
                inner
            };
            format!("<th scope=\"col\">{content}</th>")
        })
        .collect();

    let empty_values = vec![serde_json::Value::Null; value_defs.len()];
    let mut body = String::new();
    for (row_index, rk) in row_keys.iter().enumerate() {
        let rjson = row_json.get(rk).cloned().unwrap_or_default();
        body.push_str("<tr>");
        for (dim_index, value) in rk.iter().enumerate() {
            let inner = if value.is_empty() {
                "—".to_string()
            } else {
                escape_html(value)
            };
            let values = row_selection.as_ref().and_then(|(_, dims)| {
                pivot_selection_values(dims, &row_dims, &rjson, &col_dim, &serde_json::Value::Null)
            });
            let content = if values.is_some() {
                pivot_selection_button(&row_selection, &values, &inner)
            } else {
                inner
            };
            body.push_str(&format!(
                "<th scope=\"row\" data-row-dim=\"{}\">{content}</th>",
                escape_attr(&row_dims[dim_index])
            ));
        }
        for ck in &col_keys {
            let entries = cells.get(&(rk.clone(), ck.clone()));
            let values = entries.cloned().unwrap_or_else(|| empty_values.clone());
            let cjson = col_json.get(ck).cloned().unwrap_or(serde_json::Value::Null);
            let mut selection_values = None;
            if entries.is_some()
                && let Some((_, dims)) = &body_selection
            {
                let combined = pivot_selection_values(dims, &row_dims, &rjson, &col_dim, &cjson);
                if combined.is_some() && values.iter().all(|value| !value.is_null()) {
                    selection_values = combined;
                }
            }
            let inner = pivot_values_html(&values, &value_defs);
            let content = pivot_selection_button(&body_selection, &selection_values, &inner);
            let missing_class = if entries.is_none() {
                " dash-pivot-missing-cell"
            } else {
                ""
            };
            body.push_str(&format!(
                "<td class=\"dash-pivot-cell{missing_class}\">{content}</td>"
            ));
        }
        if show_rows {
            let values = row_totals
                .get(rk)
                .cloned()
                .unwrap_or_else(|| empty_values.clone());
            body.push_str(&format!(
                "<td class=\"dash-pivot-total\">{}</td>",
                pivot_values_html(&values, &value_defs)
            ));
        }
        body.push_str("</tr>");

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
                body.push_str("<tr class=\"dash-pivot-subtotal\">");
                body.push_str(&format!(
                    "<th scope=\"rowgroup\" colspan=\"{}\">{}</th>",
                    k,
                    escape_html(&label)
                ));
                for _ in k..row_dims.len() {
                    body.push_str("<th></th>");
                }
                for _ in &col_keys {
                    body.push_str(&format!(
                        "<td class=\"dash-pivot-total\">{}</td>",
                        pivot_values_html(&subtotal_values, &value_defs)
                    ));
                }
                if show_rows {
                    body.push_str(&format!(
                        "<td class=\"dash-pivot-total\">{}</td>",
                        pivot_values_html(&subtotal_values, &value_defs)
                    ));
                }
                body.push_str("</tr>");
            }
        }
    }
    if row_keys.is_empty() {
        let colspan = row_dims.len() + col_keys.len().max(1) + if show_rows { 1 } else { 0 };
        body.push_str(&format!(
            "<tr><td colspan=\"{colspan}\" class=\"dash-pivot-missing\">No data</td></tr>"
        ));
    }
    if show_cols {
        body.push_str("<tr class=\"dash-pivot-total-row\">");
        body.push_str("<th scope=\"row\">Total</th>");
        let extra_headers = row_dims.len().saturating_sub(1);
        for _ in 0..extra_headers {
            body.push_str("<th></th>");
        }
        for ck in &col_keys {
            let values = col_totals
                .get(ck)
                .cloned()
                .unwrap_or_else(|| empty_values.clone());
            body.push_str(&format!(
                "<td class=\"dash-pivot-total\">{}</td>",
                pivot_values_html(&values, &value_defs)
            ));
        }
        if show_grand {
            let values = if grand_total.is_empty() {
                empty_values.clone()
            } else {
                grand_total.clone()
            };
            body.push_str(&format!(
                "<td class=\"dash-pivot-total\">{}</td>",
                pivot_values_html(&values, &value_defs)
            ));
        }
        body.push_str("</tr>");
    }
    let header_cells = row_dims
        .iter()
        .map(|dim| {
            format!(
                "<th scope=\"col\" data-row-dim=\"{}\">{}</th>",
                escape_attr(dim),
                escape_html(dim)
            )
        })
        .collect::<String>();
    let head_rows = format!("<tr>{header_cells}{column_header}</tr>");
    let inner = format!(
        "<div class=\"dash-pivot\" data-kind=\"pivot\" data-component=\"{}\" data-pivot-model=\"{}\" data-page-size=\"{}\"><div class=\"dash-pivot-title\">{}</div><table class=\"dash-pivot-table\"><thead>{head_rows}</thead><tbody>{body}</tbody></table></div>",
        escape_attr(&pivot_id),
        escape_attr(&plan.model),
        plan.page_size,
        escape_html(&plan.title)
    );
    if in_card {
        Ok(inner)
    } else {
        Ok(format!(
            "<div class=\"card pivot-card bslib-card card-body\">{inner}</div>"
        ))
    }
}

fn render_image<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    block: &ImageBlock,
    component_key: &str,
    in_card: bool,
) -> Result<String, RenderError> {
    let dashboard = ctx.dashboard;
    let image_id = if component_key.is_empty() {
        block.id.clone().unwrap_or_else(|| "image".to_string())
    } else {
        component_key.to_string()
    };
    let selection = dashboard
        .frontmatter
        .selections
        .iter()
        .find(|(_, sel)| sel.from == image_id && sel.on == SelectionGesture::Click);
    let fit = match block.fit {
        dash_ir::ImageFit::Contain => "contain",
        dash_ir::ImageFit::Cover => "cover",
    };
    let (width, height) = block
        .attrs
        .get("width")
        .zip(block.attrs.get("height"))
        .map(|(w, h)| (w.clone(), h.clone()))
        .unwrap_or_default();
    let size_style = if width.is_empty() {
        String::new()
    } else {
        format!(
            "width:{}px;height:{}px;",
            escape_attr(&width),
            escape_attr(&height)
        )
    };
    let (src, size_warning) = match resolve_image_source(ctx, &block.src) {
        Ok(resolved) => resolved,
        Err(message) => {
            let inner = format!(
                "<div class=\"card image-card bslib-card card-body\"><div class=\"error\" data-image-error>{}</div></div>",
                escape_html(&message)
            );
            return Ok(inner);
        }
    };
    let mut areas = String::new();
    let mut areas_error: Option<String> = None;
    let mut skipped_areas = 0usize;
    if let Some(model_name) = block.areas_model.as_deref() {
        let model_sql = ctx.runtime.render_model_sql(model_name)?;
        let dims: Vec<String> = selection
            .map(|(_, sel)| sel.dimensions.clone())
            .unwrap_or_default();
        let sql = format!("SELECT * FROM ({model_sql}) AS _dash_areas LIMIT 500");
        match ctx.executor.execute_warehouse_sql(&sql) {
            Ok(df) => {
                let rows = df.height();
                for r in 0..rows {
                    let mut values = serde_json::Map::new();
                    let mut ok = true;
                    for dim in &dims {
                        let raw = df
                            .column(dim)
                            .map(|c| value_to_string(c, r))
                            .unwrap_or_default();
                        if raw.is_empty() || raw == "NULL" || raw == "null" {
                            ok = false;
                            break;
                        }
                        values.insert(dim.clone(), serde_json::Value::String(raw));
                    }
                    if !ok {
                        skipped_areas += 1;
                        continue;
                    }
                    let num = |name: &str| -> f64 {
                        df.column(name)
                            .map(|c| value_to_string(c, r).parse::<f64>().unwrap_or(0.0))
                            .unwrap_or(0.0)
                    };
                    let label = df
                        .column("label")
                        .map(|c| value_to_string(c, r))
                        .unwrap_or_default();
                    let label = if label.trim().is_empty() {
                        "Area".to_string()
                    } else {
                        label
                    };
                    let values_json = serde_json::Value::Object(values).to_string();
                    let (shape_attr, style) = match block.area_shape {
                        AreaShape::Circle => (
                            "circle",
                            format!(
                                "left:{:.2}%;top:{:.2}%;width:{:.2}%;height:{:.2}%;border-radius:50%;",
                                num("cx") - num("r"),
                                num("cy") - num("r"),
                                2.0 * num("r"),
                                2.0 * num("r")
                            ),
                        ),
                        _ => (
                            "rect",
                            format!(
                                "left:{:.2}%;top:{:.2}%;width:{:.2}%;height:{:.2}%;",
                                num("x"),
                                num("y"),
                                num("w"),
                                num("h")
                            ),
                        ),
                    };
                    let selection_attr = selection
                        .map(|(name, _)| {
                            format!(
                                " data-selection=\"{}\" data-values=\"{}\"",
                                escape_attr(name),
                                escape_attr(&values_json)
                            )
                        })
                        .unwrap_or_default();
                    areas.push_str(&format!(
                        "<button type=\"button\" class=\"dash-image-area\" data-kind=\"image-area\" data-area-shape=\"{shape_attr}\" style=\"{style}\"{selection_attr} aria-label=\"{}\" aria-pressed=\"false\" title=\"{}\"></button>",
                        escape_attr(&label),
                        escape_attr(&label)
                    ));
                }
            }
            Err(err) => {
                areas_error = Some(err.to_string());
            }
        }
    } else {
        for area in &block.areas {
            let style = match area.shape {
                AreaShape::Rect => format!(
                    "left:{:.2}%;top:{:.2}%;width:{:.2}%;height:{:.2}%;",
                    area.x.unwrap_or(0.0),
                    area.y.unwrap_or(0.0),
                    area.w.unwrap_or(0.0),
                    area.h.unwrap_or(0.0)
                ),
                AreaShape::Circle => format!(
                    "left:{:.2}%;top:{:.2}%;width:{:.2}%;height:{:.2}%;border-radius:50%;",
                    area.cx.unwrap_or(0.0) - area.r.unwrap_or(0.0),
                    area.cy.unwrap_or(0.0) - area.r.unwrap_or(0.0),
                    2.0 * area.r.unwrap_or(0.0),
                    2.0 * area.r.unwrap_or(0.0)
                ),
                AreaShape::Poly => {
                    let xs: Vec<f64> = area.points.iter().map(|p| p[0]).collect();
                    let ys: Vec<f64> = area.points.iter().map(|p| p[1]).collect();
                    let min_x = xs.iter().cloned().fold(f64::INFINITY, f64::min);
                    let max_x = xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                    let min_y = ys.iter().cloned().fold(f64::INFINITY, f64::min);
                    let max_y = ys.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                    format!(
                        "left:{min_x:.2}%;top:{min_y:.2}%;width:{:.2}%;height:{:.2}%;clip-path:polygon({});",
                        max_x - min_x,
                        max_y - min_y,
                        area.points
                            .iter()
                            .map(|p| format!(
                                "{:.2}% {:.2}%",
                                (p[0] - min_x) / (max_x - min_x).max(1e-9) * 100.0,
                                (p[1] - min_y) / (max_y - min_y).max(1e-9) * 100.0
                            ))
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                }
            };
            if let Some(selection_name) = &area.selection {
                let values_json = serde_json::Value::Object(
                    area.values
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                )
                .to_string();
                areas.push_str(&format!(
                    "<button type=\"button\" class=\"dash-image-area\" data-kind=\"image-area\" style=\"{style}\" data-selection=\"{}\" data-values=\"{}\" aria-label=\"{}\" aria-pressed=\"false\" title=\"{}\"></button>",
                    escape_attr(selection_name),
                    escape_attr(&values_json),
                    escape_attr(&area.label),
                    escape_attr(&area.label)
                ));
            } else if let Some(action) = &area.action {
                areas.push_str(&format!(
                    "<button type=\"button\" class=\"dash-image-area\" data-kind=\"image-area\" style=\"{style}\" data-action=\"{}\" aria-label=\"{}\" title=\"{}\"></button>",
                    escape_attr(&action_json(action)),
                    escape_attr(&area.label),
                    escape_attr(&area.label)
                ));
            } else {
                areas.push_str(&format!(
                    "<button type=\"button\" class=\"dash-image-area\" style=\"{style}\" aria-label=\"{}\" title=\"{}\"></button>",
                    escape_attr(&area.label),
                    escape_attr(&area.label)
                ));
            }
        }
    }
    let title = block
        .title
        .as_deref()
        .map(|t| format!("<div class=\"dash-image-title\">{}</div>", escape_html(t)))
        .unwrap_or_default();
    let caption = block
        .caption
        .as_deref()
        .map(|c| format!("<figcaption>{}</figcaption>", escape_html(c)))
        .unwrap_or_default();
    let selection_name = selection.map(|(name, _)| name.clone()).unwrap_or_default();
    let areas_model_attr = block.areas_model.clone().unwrap_or_default();
    let area_shape = match block.area_shape {
        AreaShape::Circle => "circle",
        AreaShape::Poly => "poly",
        AreaShape::Rect => "rect",
    };
    let warning_attr = size_warning
        .map(|warning| format!(" data-image-warning=\"{}\"", escape_attr(warning)))
        .unwrap_or_default();
    let error_html = areas_error
        .map(|err| {
            format!(
                "<div class=\"error\" data-image-error>Image areas query failed: {}</div>",
                escape_html(&err)
            )
        })
        .unwrap_or_default();
    let skipped_html = if skipped_areas > 0 {
        format!(
            "<div class=\"dash-image-warning\" role=\"status\">{} area(s) skipped: a selection value was null.</div>",
            skipped_areas
        )
    } else {
        String::new()
    };
    let inner = format!(
        "<figure class=\"dash-image\" data-kind=\"image\" data-component=\"{}\" data-fit=\"{fit}\" data-areas-model=\"{}\" data-area-shape=\"{area_shape}\" data-selection=\"{}\" style=\"{size_style}\"{warning_attr}>{title}<div class=\"dash-image-frame\"><img src=\"{}\" alt=\"{}\" style=\"object-fit:{fit};\" loading=\"lazy\"/><div class=\"dash-image-areas\">{areas}</div></div>{error_html}{skipped_html}{caption}</figure>",
        escape_attr(&image_id),
        escape_attr(&areas_model_attr),
        escape_attr(&selection_name),
        escape_attr(&src),
        escape_attr(&block.alt),
    );
    if in_card {
        Ok(inner)
    } else {
        Ok(format!(
            "<div class=\"card image-card bslib-card card-body\">{inner}</div>"
        ))
    }
}

fn render_button<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    block: &ButtonBlock,
    in_card: bool,
) -> Result<String, RenderError> {
    let style = match block.style {
        dash_ir::ButtonStyle::Primary => "primary",
        dash_ir::ButtonStyle::Danger => "danger",
        dash_ir::ButtonStyle::Secondary => "secondary",
    };
    let action = block
        .action
        .as_ref()
        .map(action_json)
        .unwrap_or_else(|| "{}".to_string());
    let inner = format!(
        "<button type=\"button\" class=\"dash-button dash-button-{}\" data-kind=\"button\" data-action=\"{}\" style=\"width:100%;height:100%;\">{}</button>",
        style,
        escape_attr(&action),
        escape_html(if block.label.trim().is_empty() {
            "Button"
        } else {
            &block.label
        })
    );
    let _ = ctx;
    if in_card {
        Ok(inner)
    } else {
        Ok(format!(
            "<div class=\"card button-card bslib-card card-body\">{inner}</div>"
        ))
    }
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
        Some(spec) => parse_number_format_spec(spec)
            .map(|parsed| apply_number_format(value, &parsed))
            .unwrap_or_else(|| raw.to_string()),
        None => raw.to_string(),
    }
}

/// A small d3/Python-style number format pattern, e.g. `$,.2f`, `,.0f`,
/// `.1f` or `,.1%`. Named presets (`usd`, `int`, `percent`) are handled in
/// `format_metric` before this parser.
#[derive(Debug, PartialEq, Eq)]
struct NumberFormatSpec {
    prefix: String,
    grouping: bool,
    precision: Option<usize>,
    kind: char,
}

fn parse_number_format_spec(spec: &str) -> Option<NumberFormatSpec> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let start = match spec.char_indices().find_map(|(index, ch)| {
        (ch.is_ascii_digit() || matches!(ch, '.' | ',' | '#' | '+' | '%')).then_some(index)
    }) {
        Some(index) => index,
        None => {
            // A pattern with only a prefix and type, e.g. `$f` or `€d`.
            let (index, ch) = spec.char_indices().last()?;
            if index > 0 && matches!(ch, 'f' | 'd' | '%') {
                index
            } else {
                return None;
            }
        }
    };
    let prefix = spec[..start].to_string();
    let mut rest = &spec[start..];
    if let Some(stripped) = rest.strip_prefix('+') {
        rest = stripped;
    }
    // Accept a leading zero (e.g. `0.0%`) as a convenience alias for `.0%`.
    if let Some(stripped) = rest.strip_prefix('0') {
        rest = stripped;
    }
    let mut grouping = false;
    if let Some(stripped) = rest.strip_prefix(',') {
        grouping = true;
        rest = stripped;
    }
    let mut precision: Option<usize> = None;
    if let Some(stripped) = rest.strip_prefix('.') {
        let digits: String = stripped
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            return None;
        }
        let parsed: usize = digits.parse().ok()?;
        if parsed > 6 {
            return None;
        }
        precision = Some(parsed);
        rest = &stripped[digits.len()..];
    }
    let kind = match rest.chars().next() {
        Some(kind @ ('f' | 'd' | '%')) => kind,
        _ => return None,
    };
    if rest[kind.len_utf8()..].is_empty() {
        Some(NumberFormatSpec {
            prefix,
            grouping,
            precision,
            kind,
        })
    } else {
        None
    }
}

fn apply_number_format(value: f64, spec: &NumberFormatSpec) -> String {
    let digits = spec.precision.unwrap_or(match spec.kind {
        'f' => 2,
        '%' => 1,
        _ => 0,
    });
    let scaled = if spec.kind == '%' {
        value * 100.0
    } else {
        value
    };
    let abs = scaled.abs();
    let mut number = if spec.kind == 'd' || digits == 0 {
        format!("{abs:.0}")
    } else {
        format!("{abs:.digits$}")
    };
    if spec.grouping {
        number = with_commas(&number);
    }
    let negative = scaled < 0.0 && number.chars().any(|ch| ch.is_ascii_digit() && ch != '0');
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&spec.prefix);
    out.push_str(&number);
    if spec.kind == '%' {
        out.push('%');
    }
    out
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

const IMAGE_EMBED_LIMIT_PER_FILE: usize = 5 * 1024 * 1024;
const IMAGE_EMBED_LIMIT_TOTAL: usize = 20 * 1024 * 1024;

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

fn image_mime_for_path(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("svg") => "image/svg+xml",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        _ => "image/png",
    }
}

/// Resolve an `.image` source to something usable in a `src` attribute.
/// Remote `http(s)` URLs are kept verbatim; local relative paths are read and
/// embedded as data URIs under the per-file/total size budgets.
fn resolve_image_source<R: Reader>(
    ctx: &RenderCtx<'_, R>,
    src: &str,
) -> Result<(String, Option<&'static str>), String> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return Err("image_missing_src: image `src` is empty".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("data:") || lower.starts_with("file:") || lower.starts_with("javascript:")
    {
        return Err(format!(
            "image_invalid_src: `{}` scheme is not allowed",
            trimmed.split(':').next().unwrap_or(trimmed)
        ));
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok((trimmed.to_string(), None));
    }
    let path = std::path::Path::new(trimmed);
    if path.is_absolute() {
        return Err("image_invalid_src: local image paths must be relative to the QMD".to_string());
    }
    let base = ctx
        .options
        .base_dir
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let full = base.join(path);
    let bytes = std::fs::read(&full)
        .map_err(|err| format!("image_missing_file: {} ({err})", full.display()))?;
    let mut warning = None;
    if bytes.len() > IMAGE_EMBED_LIMIT_PER_FILE {
        warning = Some("image_too_large: image exceeds 5 MB");
    }
    let used = ctx.embedded_image_bytes.get();
    if used + bytes.len() > IMAGE_EMBED_LIMIT_TOTAL {
        warning = Some("image_too_large: total embedded images exceed 20 MB");
    }
    ctx.embedded_image_bytes.set(used + bytes.len());
    let mime = image_mime_for_path(&full);
    Ok((
        format!("data:{mime};base64,{}", base64_encode(&bytes)),
        warning,
    ))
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
    ggsql_uri: "sqlite://:memory:"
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
            html.contains("data-kpi-value aria-live=\"polite\">$550</div>"),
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
            html.contains("onParam: async (name, value, mode) =>"),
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
            min_chars: None,
            limit: None,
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

    #[test]
    fn format_metric_handles_custom_number_patterns() {
        assert_eq!(format_metric("1234.166666666", Some("$,.2f")), "$1,234.17");
        assert_eq!(format_metric("1234.0", Some("$,.2f")), "$1,234.00");
        assert_eq!(format_metric("-1234.1666", Some("$,.2f")), "-$1,234.17");
        assert_eq!(format_metric("-0.001", Some("$,.2f")), "$0.00");
        assert_eq!(format_metric("1234.1666", Some(",.2f")), "1,234.17");
        assert_eq!(format_metric("1234.1666", Some(".1f")), "1234.2");
        assert_eq!(format_metric("1234.1666", Some("$f")), "$1234.17");
        assert_eq!(format_metric("1234.6", Some(",.0f")), "1,235");
        assert_eq!(format_metric("1234.6", Some("$,.0f")), "$1,235");
        assert_eq!(format_metric("1234", Some("€,.2f")), "€1,234.00");
        assert_eq!(format_metric("0.1234", Some(",.1%")), "12.3%");
        assert_eq!(format_metric("0.1234", Some("0.0%")), "12%");
        assert_eq!(format_metric("1234.6", Some(",.0d")), "1,235");
        assert_eq!(format_metric("1234.5", Some("bogus")), "1234.5");
        assert_eq!(format_metric("1234.5", Some("$,.2q")), "1234.5");
        assert_eq!(format_metric("1234.5", Some("$,.999f")), "1234.5");
    }

    #[test]
    fn interactive_plots_annotate_marks_and_embed_state_and_plot_data() {
        let qmd = r#"---
title: Interactive
dimensions:
  week: { from: "week" }
  region: { from: "region" }
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
    mode: toggle
    self: highlight
  week_brush:
    from: trend
    on: brush
    dimensions: [week]
models:
  sales:
    sql: "SELECT week, region, revenue FROM fct_orders"
    filter_by: [region_pick, week_brush]
---

```{ggsql}
#| id: trend
SELECT week, region, SUM(revenue) AS revenue FROM {{models.sales}}
GROUP BY week, region
VISUALISE week AS x, revenue AS y, region AS fill
DRAW bar
```
"#;
        let dashboard = parse_dashboard(qmd).expect("qmd parses");
        let report = validate(&dashboard);
        assert!(report.is_valid(), "invalid: {:#?}", report.diagnostics);
        let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        reader
            .execute_sql("CREATE TABLE fct_orders (week TEXT, region TEXT, revenue REAL)")
            .unwrap();
        reader
            .execute_sql(
                "INSERT INTO fct_orders VALUES
                 ('W1','North',10),('W2','North',20),('W1','South',15),('W2','South',5)",
            )
            .unwrap();
        let runtime = Runtime::new(dashboard.clone());
        let html = render_dashboard_with_options(
            &dashboard,
            &runtime,
            &reader,
            &RenderOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .expect("render works");

        assert_eq!(html.matches("data-dash-mark=").count(), 4, "html: {html}");
        assert!(
            html.contains("role=\"button\" tabindex=\"0\""),
            "html: {html}"
        );
        assert!(
            html.contains("aria-label=\"region: North, week: W1\""),
            "selection dimensions become aria label: {html}"
        );
        assert!(html.contains("id=\"dash-state\""), "state embedded");
        assert!(html.contains("id=\"dash-plot-data\""), "plot data embedded");
        assert!(
            html.contains("data-selection-chips"),
            "chips container present"
        );
        assert!(
            html.contains("set_selection_range"),
            "interactive script supports range selections"
        );

        // Prepared plot rows follow mark draw order (sorted by x, then fill)
        // rather than the original SQL insertion order.
        let start = html.find("id=\"dash-plot-data\">").unwrap() + "id=\"dash-plot-data\">".len();
        let end = html[start..].find("</script>").unwrap() + start;
        let plot_data: Value = serde_json::from_str(&html[start..end]).unwrap();
        let rows = plot_data["trend"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0][0], "North");
        assert_eq!(rows[0][1], "W1");
        assert_eq!(rows[1][0], "South");
        assert_eq!(rows[1][1], "W1");
        let columns = plot_data["trend"]["columns"].as_array().unwrap();
        assert!(columns.iter().any(|column| column == "region"));
        assert!(columns.iter().any(|column| column == "week"));

        // Shiny fragments also carry annotated marks and plot data for the
        // client-side selection bridge.
        let fragment = render_dashboard_fragment(
            &dashboard,
            &runtime,
            &Executor::new(&dashboard, &reader).unwrap(),
            &RenderOptions::default(),
        )
        .unwrap();
        assert!(fragment.contains("data-dash-mark="), "fragment: {fragment}");
        assert!(
            fragment.contains("id=\"dash-plot-data\""),
            "fragment: {fragment}"
        );
    }

    #[test]
    fn selection_state_is_embedded_for_highlighting_and_chips() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let mut runtime = Runtime::new(dashboard.clone());
        let relation = dash_pred::Relation::new(
            vec!["region".into()],
            vec![vec![dash_pred::Literal::String("South".into())]],
        )
        .unwrap();
        runtime
            .set_selection("region_pick", dash_pred::SelectionValue::Tuples(relation))
            .unwrap();
        let html = render_dashboard_with_options(
            &dashboard,
            &runtime,
            &reader,
            &RenderOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();
        let start = html.find("id=\"dash-state\">").unwrap() + "id=\"dash-state\">".len();
        let end = html[start..].find("</script>").unwrap() + start;
        let state: Value = serde_json::from_str(&html[start..end]).unwrap();
        assert_eq!(state["selections"]["region_pick"]["kind"], "tuples");
        assert_eq!(
            state["selections"]["region_pick"]["rows"],
            serde_json::json!([["South"]])
        );
        assert_eq!(state["params"]["region"], "North");
    }

    #[test]
    fn plot_data_annotation_skips_non_matching_mark_counts() {
        let data = PlotData {
            columns: vec!["region".into(), "week".into()],
            rows: vec![vec![
                Value::String("North".into()),
                Value::String("W1".into()),
            ]],
        };
        // A grid-only group has no mark candidates.
        let svg = r##"<svg><g clip-path="url(#c)"><path d="M0 0" fill="none" stroke="#ffffff"/></g></svg>"##;
        let (annotated, ok) = annotate_svg_marks(svg, &data, &["region".to_string()]);
        assert!(!ok);
        assert_eq!(annotated, svg);

        // Two marks for one row are ambiguous and stay unannotated.
        let svg = r##"<svg><g clip-path="url(#c)"><path d="M0 0" fill="#0067a5"/><path d="M1 0" fill="#f38400"/></g></svg>"##;
        let (annotated, ok) = annotate_svg_marks(svg, &data, &["region".to_string()]);
        assert!(!ok);
        assert_eq!(annotated, svg);

        // Grid group is ignored; the single non-grid mark is annotated.
        let svg = r##"<svg><g clip-path="url(#c)"><path d="M0 0" fill="none" stroke="#ffffff"/></g><g clip-path="url(#c)"><path d="M0 0" fill="#0067a5"/></g></svg>"##;
        let (annotated, ok) = annotate_svg_marks(svg, &data, &["region".to_string()]);
        assert!(ok, "only non-grid groups count as marks: {annotated}");
        assert_eq!(annotated.matches("data-dash-mark=").count(), 1);
        assert!(annotated.contains("aria-label=\"region: North\""));
    }

    #[test]
    fn search_select_renders_combobox_with_current_runtime_value() {
        let qmd = r#"---
title: Genes
dimensions:
  gene: { from: "gene" }
params:
  gene:
    type: search_select
    label: Gene
    from: "SELECT gene FROM genes WHERE lower(gene) LIKE '%' || lower({{search.q}}) || '%' ORDER BY gene LIMIT {{search.limit}}"
    default: TP53
    limit: 5
    min_chars: 1
---
::: {.input param="gene"}
:::
"#;
        let dashboard = parse_dashboard(qmd).expect("qmd parses");
        let report = validate(&dashboard);
        assert!(report.is_valid(), "invalid: {:#?}", report.diagnostics);
        let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        reader
            .execute_sql("CREATE TABLE genes (gene TEXT)")
            .unwrap();
        reader
            .execute_sql("INSERT INTO genes VALUES ('TP53'),('BRCA1')")
            .unwrap();
        let mut runtime = Runtime::new(dashboard.clone());
        runtime
            .set_param("gene", serde_json::json!("BRCA1"))
            .unwrap();
        let html = render_dashboard_with_options(
            &dashboard,
            &runtime,
            &reader,
            &RenderOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(html.contains("data-combobox"), "html: {html}");
        assert!(html.contains("data-param=\"gene\""), "html: {html}");
        assert!(html.contains("data-min-chars=\"1\""), "html: {html}");
        assert!(html.contains("data-limit=\"5\""), "html: {html}");
        assert!(html.contains("value=\"BRCA1\""), "current value: {html}");
        assert!(html.contains("/api/choices"), "client script: {html}");
        assert!(
            html.contains("AbortController"),
            "cancellation in client script: {html}"
        );
    }

    #[test]
    fn component_fragment_renders_single_plot_with_plot_data_script() {
        let qmd = r#"---
title: Fragment
dimensions:
  week: { from: "week" }
  region: { from: "region" }
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
models:
  sales:
    sql: "SELECT week, region, revenue FROM fct_orders"
---

```{ggsql}
#| id: trend
SELECT week, region, SUM(revenue) AS revenue FROM {{models.sales}}
GROUP BY week, region
VISUALISE week AS x, revenue AS y, region AS fill
DRAW bar
```
"#;
        let dashboard = parse_dashboard(qmd).unwrap();
        let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        reader
            .execute_sql("CREATE TABLE fct_orders (week TEXT, region TEXT, revenue REAL)")
            .unwrap();
        reader
            .execute_sql("INSERT INTO fct_orders VALUES ('W1','North',10),('W1','South',15)")
            .unwrap();
        let runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        let fragment = render_component_fragment(
            &dashboard,
            &runtime,
            &executor,
            "trend",
            &RenderOptions::default(),
        )
        .unwrap();
        assert!(
            fragment.contains("data-kind=\"plot\""),
            "fragment: {fragment}"
        );
        assert!(fragment.contains("data-dash-mark="), "fragment: {fragment}");
        assert!(
            fragment.contains("data-dash-plot-data=\"trend\""),
            "fragment: {fragment}"
        );
        assert!(
            !fragment.contains("<div class=\"card plot-card\">"),
            "no outer card wrapper: {fragment}"
        );
        assert!(matches!(
            render_component_fragment(
                &dashboard,
                &runtime,
                &executor,
                "missing",
                &RenderOptions::default()
            ),
            Err(RenderError::Runtime(RuntimeError::UnknownComponent(_)))
        ));
    }

    #[test]
    fn brand_tokens_bslib_markup_and_accessibility_are_rendered() {
        let brand_yaml = r##"
color:
  primary: "#123456"
  secondary: "#654321"
  background: "#fafafa"
  foreground: "#111111"
typography:
  base:
    family: "Inter, sans-serif"
"##;
        let unified = quarto_brand::UnifiedBrand::from_yaml_str(brand_yaml).unwrap();
        let brand = unified.split().light;
        let tokens = brand_css(&brand);
        assert!(
            tokens.contains("--dash-primary: #123456"),
            "tokens: {tokens}"
        );
        assert!(tokens.contains("--dash-bg: #fafafa"), "tokens: {tokens}");
        assert!(tokens.contains("--dash-fg: #111111"), "tokens: {tokens}");
        assert!(
            tokens.contains("--dash-font: Inter, sans-serif"),
            "tokens: {tokens}"
        );
        assert!(
            tokens.contains("--dash-secondary: #654321;"),
            "tokens: {tokens}"
        );

        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let html = render_dashboard_with_options(
            &dashboard,
            &runtime,
            &reader,
            &RenderOptions {
                interactive: true,
                brand: Some(brand),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            html.contains("--dash-primary: #123456"),
            "html should carry brand tokens"
        );
        assert!(
            html.contains("--dash-font: Inter, sans-serif"),
            "html should carry brand font"
        );
        assert!(html.contains("bslib-sidebar-layout"), "bslib layout class");
        assert!(html.contains("bslib-grid"), "bslib grid class");
        assert!(html.contains("bslib-card"), "bslib card class");
        assert!(html.contains("bslib-value-box"), "bslib value box class");
        assert!(html.contains("value-box-value"), "value box value class");
        assert!(html.contains("class=\"skip-link\""), "skip link");
        assert!(html.contains("id=\"main-content\""), "main landmark");
        assert!(html.contains("role=\"figure\""), "plot figure role");
        assert!(
            html.contains("prefers-reduced-motion"),
            "reduced motion CSS"
        );
        assert!(html.contains(":focus-visible"), "focus-visible CSS");
        // Without a brand the stylesheet still has safe fallbacks.
        let plain = render_dashboard(&dashboard, &runtime, &reader).unwrap();
        assert!(plain.contains("--dash-primary: #0067a5"));
        assert!(!plain.contains("--dash-primary: #123456"));
    }

    const GRID_QMD: &str = r#"---
title: "Grid dashboard"
sources:
  local:
    ggsql_uri: "sqlite://:memory:"
params:
  region:
    type: select
    label: Region
    choices: [all, North, South]
    default: all
  min_revenue:
    type: slider
    label: Min revenue
    min: 0
    max: 1000
    default: 0
models:
  sales:
    sql: |
      SELECT week, region, revenue, order_id
      FROM fct_orders
      WHERE ({{params.region}} = 'all' OR region = {{params.region}})
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---
::: {.sidebar}
::: {.input param="region"}
:::
::: {.input param="min_revenue"}
:::
:::

::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.kpi metric="revenue" title="Revenue" col=1 row=1 w=2 h=2}
:::
::: {.card title="About" col=3 row=1 w=6 h=2}
Hello **grid**.
:::
```{ggsql}
#| id: trend
#| title: "Weekly revenue"
#| col: 1
#| row: 3
#| w: 6
#| h: 6
SELECT week, region, revenue FROM {{models.sales}} VISUALISE week AS x, revenue AS y DRAW bar
```
:::
::: {.tab id="detail" title="Detail"}
```{ggsql}
#| id: detail
#| col: 1
#| row: 1
#| w: 12
#| h: 6
SELECT region, revenue FROM {{models.sales}} WHERE revenue >= {{params.min_revenue}} TABULATE *
```
:::
::: {.tab id="notes" title="Notes"}
::: {.card title="Tiny notes" col=1 row=1 w=2 h=1}
Only static text.
:::
:::
:::
"#;

    #[test]
    fn renders_grid_tabs_sidebar_filter_metadata_and_layout_script() {
        let dashboard = parse_dashboard(GRID_QMD).expect("grid qmd parses");
        let report = validate(&dashboard);
        assert!(
            report.is_valid(),
            "invalid grid dashboard: {:#?}",
            report.diagnostics
        );
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let html = render_dashboard(&dashboard, &runtime, &reader).expect("render works");

        assert!(
            html.contains("bslib-sidebar-layout dash-grid-layout"),
            "grid layout wrapper missing"
        );
        assert!(
            !html.contains("bslib-sidebar-layout dash-grid-layout no-sidebar"),
            "sidebar present on dashboard"
        );
        let toggle = html
            .find("data-dash-sidebar-toggle")
            .expect("toggle button");
        let aside = html.find("id=\"dash-sidebar\"").expect("sidebar aside");
        assert!(toggle < aside, "toggle must precede the sidebar");
        let main_start = html.find("<main id=\"main-content\"").unwrap();
        let main_end = html[main_start..].find("</main>").unwrap() + main_start;
        assert!(
            !html[main_start..main_end].contains("data-dash-sidebar-toggle"),
            "toggle lives outside main so it sits above the sidebar on narrow screens"
        );

        for tab in ["overview", "detail", "notes"] {
            assert!(
                html.contains(&format!("data-dash-tab-target=\"{tab}\"")),
                "tab button {tab}"
            );
            assert!(
                html.contains(&format!("data-dash-panel=\"{tab}\"")),
                "tab panel {tab}"
            );
        }
        assert!(html.contains("aria-selected=\"true\""));
        assert!(html.contains("class=\"dash-tab-button active\""));
        // First tab starts visible, later panels are hidden until clicked.
        let overview_panel = html.find("data-dash-panel=\"overview\"").unwrap();
        let detail_panel = html.find("data-dash-panel=\"detail\"").unwrap();
        assert!(!html[overview_panel..overview_panel + 160].contains(" hidden"));
        assert!(html[detail_panel..detail_panel + 160].contains(" hidden"));

        // Grid items carry span placement, GridItemKind data (not data-kind,
        // which is reserved for component output hooks) and below-min hints.
        assert!(html.contains("data-dash-grid-item data-grid-kind=\"kpi\" data-col=\"1\" data-row=\"1\" data-w=\"2\" data-h=\"2\""));
        assert!(
            html.contains("style=\"grid-column: 1 / span 2; grid-row: 1 / span 2; --dash-h: 2;\"")
        );
        assert!(html.contains("grid-column: 1 / span 6; grid-row: 3 / span 6; --dash-h: 6;"));
        assert!(
            html.contains("grid-item markdown below-min"),
            "small markdown card should scroll internally"
        );
        assert!(!html.contains("grid-item kpi below-min"));
        assert!(
            !html.contains("data-dash-grid-item data-kind="),
            "grid items must not collide with component data-kind hooks"
        );
        assert_eq!(
            html.matches("data-kind=\"plot\" data-component=").count(),
            1,
            "one component plot hook"
        );

        // Markdown card and tab params metadata.
        assert!(
            html.contains("<p>Hello grid.</p>"),
            "card markdown body rendered as a paragraph"
        );
        let marker = "id=\"dash-tab-params\">";
        let start = html.find(marker).unwrap() + marker.len();
        let end = html[start..].find("</script>").unwrap() + start;
        let tab_params: BTreeMap<String, Vec<String>> =
            serde_json::from_str(&html[start..end]).unwrap();
        assert_eq!(tab_params["overview"], vec!["region"]);
        assert_eq!(tab_params["detail"], vec!["min_revenue", "region"]);
        assert!(tab_params["notes"].is_empty());

        // The collapsible sidebar, per-tab filtering, responsive CSS and tab
        // script are embedded in the static page.
        assert!(
            html.contains("window.dashLayoutInit"),
            "layout JS marker missing"
        );
        assert!(html.contains("q2dash-sidebar-collapsed"));
        assert!(html.contains("sidebar-hidden"));
        assert!(html.contains("@media (max-width: 900px)"));
        assert!(html.contains("grid-template-areas: \"toggle\" \"sidebar\" \"main\""));
        assert!(html.contains("data-param=\"region\""));
        assert!(html.contains("data-param=\"min_revenue\""));
        assert!(!html.contains("async function post(payload)"));

        // Shiny-style content fragment stays grid/tab aware and excludes the sidebar.
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        let fragment =
            render_dashboard_fragment(&dashboard, &runtime, &executor, &RenderOptions::default())
                .unwrap();
        assert!(fragment.contains("data-dash-tabs"));
        assert!(fragment.contains("data-dash-grid-item"));
        assert!(!fragment.contains("id=\"dash-sidebar\""));
        assert!(!fragment.contains("data-param=\"region\""));
    }
    const NEW_COMPONENTS_QMD: &str = r#"---
title: "Components"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  region: { from: "region" }
  category: { from: "category" }
  channel: { from: "channel" }
  stage: { from: "stage" }
  group: { from: "group" }
params:
  group:
    type: multi_select
    choices: [A, B]
    default: []
selections:
  funnel_pick:
    from: sales_funnel
    on: click
    dimensions: [stage]
    mode: toggle
    self: highlight
  pivot_cell:
    from: revenue_pivot
    on: click
    dimensions: [region, channel]
    mode: toggle
    self: highlight
  pivot_row:
    from: revenue_pivot
    on: row_click
    dimensions: [region]
  pivot_col:
    from: revenue_pivot
    on: column_click
    dimensions: [channel]
  image_pick:
    from: map_img
    on: click
    dimensions: [group]
    mode: toggle
    self: highlight
models:
  sales:
    sql: "SELECT region, category, channel, revenue, order_id FROM sales"
metrics:
  avg_sale:
    model: sales
    expr: "AVG(revenue)"
    format: "$,.2f"
    label: "Avg Sale"
  visits:
    model: sales
    expr: "COUNT(*)"
    format: int
    label: Visits
  orders:
    model: sales
    expr: "COUNT(DISTINCT order_id)"
    format: int
    label: Orders
  buyers:
    model: sales
    expr: "COUNT(DISTINCT region)"
    format: int
    label: Buyers
---

::: {.gauge id="gauge" title="Avg Sale" metric="avg_sale" min=0 max=250 target=150}
thresholds:
  - {to: 100, color: warning}
  - {to: 250, color: ok}
:::

::: {.funnel id="sales_funnel" title="Sales funnel" selection_dimension="stage"}
stages:
  - {metric: visits, label: Visits, value: visit}
  - {metric: orders, label: Orders, value: order}
  - {metric: buyers, label: Buyers, value: buyer}
:::

::: {.pivot id="revenue_pivot" title="Revenue matrix"}
model: sales
rows: [region, category]
columns: [channel]
values:
  - {column: revenue, agg: sum, label: Revenue, format: "$,.2f"}
  - {column: revenue, agg: avg, label: "Avg", format: ".1f"}
  - {column: category, agg: concat, label: Categories, separator: "|", distinct: true, order: asc}
totals: both
subtotals: true
page_size: 2
:::

::: {.image id="map_img" src="map.png" alt="Map" title="Pick a group" fit="contain"}
areas:
  - shape: rect
    x: 10
    y: 20
    w: 6
    h: 8
    label: "Group A"
    selection: image_pick
    values: {group: [A1, A2]}
  - shape: circle
    cx: 40
    cy: 30
    r: 4
    label: "Reset"
    action: {type: reset_params}
:::

::: {.button id="toggle_group" label="Toggle group A" style="primary"}
action: {type: set_param, name: group, value: A, mode: toggle}
:::
"#;

    fn new_components_reader() -> SqliteReader {
        let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        reader
            .execute_sql(
                "CREATE TABLE sales (region TEXT, category TEXT, channel TEXT, revenue REAL, order_id TEXT)",
            )
            .unwrap();
        reader
            .execute_sql(
                "INSERT INTO sales VALUES
                 ('North','A','online',100,'o1'),
                 ('North','A','store',50,'o2'),
                 ('North','B','online',200,'o3'),
                 ('South','A','online',75,'o4'),
                 ('South','B','store',125,'o5'),
                 ('South','B','online',25,'o6')",
            )
            .unwrap();
        reader
    }

    #[test]
    fn renders_gauge_funnel_pivot_image_and_button_components() {
        let temp = std::env::temp_dir().join(format!(
            "q2dash-new-components-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::write(temp.join("map.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();

        let dashboard = parse_dashboard(NEW_COMPONENTS_QMD).expect("qmd parses");
        let report = validate(&dashboard);
        assert!(
            report.is_valid(),
            "invalid dashboard: {:#?}",
            report.diagnostics
        );
        let image_report = dash_semantics::validate_image_files(&dashboard, &temp);
        assert!(
            image_report.diagnostics.is_empty(),
            "image files: {:#?}",
            image_report.diagnostics
        );
        let runtime = Runtime::new(dashboard.clone());
        let reader = new_components_reader();
        let html = render_dashboard_with_options(
            &dashboard,
            &runtime,
            &reader,
            &RenderOptions {
                base_dir: Some(temp.clone()),
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();

        // Gauge: custom format, threshold colour and target metadata.
        assert!(html.contains("data-kind=\"gauge\""), "gauge rendered");
        assert!(html.contains("$95.83"), "gauge formatted value: {html}");
        assert!(
            html.contains("stroke=\"#b45309\""),
            "threshold warning colour"
        );
        assert!(html.contains("data-gauge-value"), "gauge hook for client");

        // Funnel: declared stage order, formatted values, percentages and
        // clickable stages wired to the declared selection.
        assert!(html.contains("data-kind=\"funnel\""), "funnel rendered");
        let visits = html.find("data-metric=\"visits\"").unwrap();
        let orders = html.find("data-metric=\"orders\"").unwrap();
        let buyers = html.find("data-metric=\"buyers\"").unwrap();
        assert!(visits < orders && orders < buyers, "funnel order preserved");
        assert!(html.contains("6 · 100.0%"), "first stage percentage");
        assert!(
            html.contains("data-selection=\"funnel_pick\""),
            "funnel selection"
        );
        assert!(
            html.contains("&quot;stage&quot;:&quot;visit&quot;"),
            "funnel stage value"
        );

        // Pivot: SQL aggregate cells and totals (avg grand total 575/6),
        // missing cells render 0 for sum, row subtotal, totals non-clickable,
        // body/row/column selection hooks, and concat.
        assert!(html.contains("data-kind=\"pivot\""), "pivot rendered");
        assert!(html.contains("data-component=\"revenue_pivot\""));
        assert!(html.contains("$575.00"), "grand total revenue: {html}");
        assert!(
            html.contains("95.8"),
            "grand total average not average of cells"
        );
        assert!(html.contains("North subtotal"), "row subtotal rendered");
        assert!(html.contains("A|B"), "concat distinct ordered value");
        assert!(
            html.contains("data-selection=\"pivot_cell\""),
            "cell selection"
        );
        assert!(
            html.contains("data-selection=\"pivot_row\""),
            "row selection"
        );
        assert!(
            html.contains("data-selection=\"pivot_col\""),
            "column selection"
        );
        // Two row dimensions and one column: body cell values include row + column dims.
        assert!(
            html.contains("&quot;region&quot;:&quot;North&quot;")
                && html.contains("&quot;channel&quot;:&quot;online&quot;"),
            "cell selection values: {html}"
        );
        // Totals rows/columns are not clickable.
        let total_row_start = html.find("dash-pivot-total-row").expect("totals row");
        let total_row_end = html[total_row_start..]
            .find("</tr>")
            .map(|offset| total_row_start + offset)
            .unwrap_or(html.len());
        assert!(
            !html[total_row_start..total_row_end].contains("data-selection="),
            "total row remains non-clickable"
        );
        let subtotal_start = html.find("dash-pivot-subtotal").expect("subtotal row");
        let subtotal_end = html[subtotal_start..]
            .find("</tr>")
            .map(|offset| subtotal_start + offset)
            .unwrap_or(html.len());
        assert!(
            !html[subtotal_start..subtotal_end].contains("data-selection="),
            "subtotal row remains non-clickable"
        );

        // Image: local file embedded as data URI, static areas are buttons,
        // selection values and action JSON are carried for the client.
        assert!(html.contains("data:image/png;base64,"), "image embedded");
        assert!(
            html.contains("src=\"data:image/png;base64,"),
            "img src embedded"
        );
        assert!(
            html.contains("aria-label=\"Group A\""),
            "area accessible label"
        );
        assert!(
            html.contains("data-selection=\"image_pick\""),
            "area selection"
        );
        assert!(
            html.contains("data-values=\"{&quot;group&quot;:[&quot;A1&quot;,&quot;A2&quot;]}\"")
        );
        assert!(html.contains("data-action="), "area action carried");
        assert!(html.contains("reset_params"), "area action type");

        // Button: native button with action and style.
        assert!(html.contains("dash-button-primary"), "button style");
        assert!(html.contains("Toggle group A"), "button label");
        assert!(html.contains("data-kind=\"button\""));
        assert!(html.contains("set_param"), "button action");
        assert!(html.contains("&quot;mode&quot;:&quot;toggle&quot;"));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn missing_local_image_is_reported_by_file_validation() {
        let dashboard = parse_dashboard(NEW_COMPONENTS_QMD).expect("qmd parses");
        let empty = std::env::temp_dir().join(format!(
            "q2dash-image-missing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).unwrap();
        let report = dash_semantics::validate_image_files(&dashboard, &empty);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "image_missing_file"),
            "diagnostics: {:#?}",
            report.diagnostics
        );
        let _ = std::fs::remove_dir_all(&empty);
    }

    fn export_bytes<R: Reader>(
        dashboard: &Dashboard,
        runtime: &Runtime,
        executor: &Executor<R>,
        component: &str,
        format: dash_ir::ExportFormat,
    ) -> Result<ExportArtifact, ExportError> {
        export_component(dashboard, runtime, executor, component, format)
    }

    #[test]
    fn exports_plot_images_and_component_data_with_current_filters() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let mut runtime = Runtime::new(dashboard.clone());
        let reader = memory_reader();
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();

        let svg = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "trend",
            dash_ir::ExportFormat::Svg,
        )
        .unwrap();
        assert_eq!(svg.filename, "retail-trend.svg");
        assert_eq!(svg.content_type, "image/svg+xml");
        assert!(String::from_utf8_lossy(&svg.bytes).starts_with("<svg"));
        let pdf = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "trend",
            dash_ir::ExportFormat::Pdf,
        )
        .unwrap();
        assert!(pdf.bytes.starts_with(b"%PDF-"), "pdf magic");

        let plot_csv = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "trend",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let plot_csv = String::from_utf8(plot_csv.bytes).unwrap();
        assert!(plot_csv.starts_with("week,region,revenue\n"), "{plot_csv}");
        assert!(plot_csv.contains("2026-01-19,South,125"), "{plot_csv}");

        let detail_csv = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "detail",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let detail_csv = String::from_utf8(detail_csv.bytes).unwrap();
        assert!(
            detail_csv.starts_with("region,category,revenue,orders\n"),
            "{detail_csv}"
        );
        assert!(detail_csv.contains("North,A,300.0,2"), "{detail_csv}");
        let detail_xlsx = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "detail",
            dash_ir::ExportFormat::Xlsx,
        )
        .unwrap();
        assert!(detail_xlsx.bytes.starts_with(b"PK\x03\x04"));
        assert_eq!(detail_xlsx.filename, "retail-detail.xlsx");

        let kpi_csv = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "layout[1].children[0]",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let kpi_csv = String::from_utf8(kpi_csv.bytes).unwrap();
        assert_eq!(kpi_csv, "metric,value\nrevenue,550.0\n");

        // Selection filters target components but not their source plot.
        let relation = dash_pred::Relation::new(
            vec!["region".into()],
            vec![vec![dash_pred::Literal::String("South".into())]],
        )
        .unwrap();
        runtime
            .set_selection("region_pick", dash_pred::SelectionValue::Tuples(relation))
            .unwrap();
        executor.evaluate(&runtime, ChangeKind::Selection).unwrap();
        let detail_csv = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "detail",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let detail_csv = String::from_utf8(detail_csv.bytes).unwrap();
        assert!(detail_csv.contains("South,A,75.0,1"), "{detail_csv}");
        assert!(!detail_csv.contains("North"), "{detail_csv}");
        let plot_csv = export_bytes(
            &dashboard,
            &runtime,
            &executor,
            "trend",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let plot_csv = String::from_utf8(plot_csv.bytes).unwrap();
        assert!(plot_csv.contains("North"), "{plot_csv}");
    }

    #[test]
    fn export_policy_caps_and_restricts_formats() {
        let mut dashboard = parse_dashboard(QMD).expect("qmd parses");
        let runtime = Runtime::new(dashboard.clone());
        let reader = memory_reader();
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();

        dashboard.frontmatter.export =
            Some(dash_ir::ExportSetting::Config(dash_ir::ExportConfig {
                formats: Some(vec!["svg".into(), "csv".into()]),
                max_rows: Some(serde_json::json!(2)),
                extra: Default::default(),
            }));
        assert!(matches!(
            export_component(
                &dashboard,
                &runtime,
                &executor,
                "trend",
                dash_ir::ExportFormat::Pdf
            ),
            Err(ExportError::FormatDisabled { .. })
        ));
        assert!(matches!(
            export_component(
                &dashboard,
                &runtime,
                &executor,
                "detail",
                dash_ir::ExportFormat::Csv
            ),
            Err(ExportError::TooManyRows { limit: 2 })
        ));
        assert!(
            export_component(
                &dashboard,
                &runtime,
                &executor,
                "trend",
                dash_ir::ExportFormat::Png
            )
            .is_err()
        );

        dashboard.frontmatter.export = Some(dash_ir::ExportSetting::Bool(false));
        assert!(matches!(
            export_component(
                &dashboard,
                &runtime,
                &executor,
                "trend",
                dash_ir::ExportFormat::Svg
            ),
            Err(ExportError::Disabled(_))
        ));

        fn disable_export(nodes: &mut [LayoutNode]) {
            for node in nodes {
                match node {
                    LayoutNode::Section(section) => disable_export(&mut section.children),
                    LayoutNode::Card(card) => disable_export(&mut card.children),
                    LayoutNode::Group(group) => disable_export(&mut group.children),
                    LayoutNode::Component(Component::Plot(block))
                        if block.id.as_deref() == Some("trend") =>
                    {
                        block.attrs.insert("export".into(), "false".into());
                    }
                    _ => {}
                }
            }
        }
        let mut dashboard = parse_dashboard(QMD).expect("qmd parses");
        disable_export(&mut dashboard.layout);
        assert!(matches!(
            export_component(
                &dashboard,
                &runtime,
                &executor,
                "trend",
                dash_ir::ExportFormat::Svg
            ),
            Err(ExportError::Disabled(_))
        ));
        assert!(export_formats_for_component_id(&dashboard, "trend").is_empty());
    }

    #[test]
    fn exports_gauge_funnel_and_pivot_data() {
        let dashboard = parse_dashboard(NEW_COMPONENTS_QMD).expect("qmd parses");
        let runtime = Runtime::new(dashboard.clone());
        let reader = new_components_reader();
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();

        let gauge = export_component(
            &dashboard,
            &runtime,
            &executor,
            "gauge",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let gauge = String::from_utf8(gauge.bytes).unwrap();
        assert_eq!(gauge, "metric,value\navg_sale,95.83333333333333\n");

        let funnel = export_component(
            &dashboard,
            &runtime,
            &executor,
            "sales_funnel",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let funnel = String::from_utf8(funnel.bytes).unwrap();
        assert_eq!(
            funnel,
            "stage,metric,value\nVisits,visits,6\nOrders,orders,6\nBuyers,buyers,2\n"
        );

        let pivot = export_component(
            &dashboard,
            &runtime,
            &executor,
            "revenue_pivot",
            dash_ir::ExportFormat::Csv,
        )
        .unwrap();
        let pivot = String::from_utf8(pivot.bytes).unwrap();
        assert!(pivot.starts_with("region,category,"), "{pivot}");
        assert!(pivot.contains("online"), "{pivot}");
        assert!(pivot.contains("North,A,"), "{pivot}");
        assert!(pivot.contains("subtotal"), "{pivot}");
        assert!(pivot.contains("Total"), "{pivot}");
    }

    #[test]
    fn export_toolbar_only_renders_in_interactive_or_fragment_targets() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let runtime = Runtime::new(dashboard.clone());
        let reader = memory_reader();

        let static_html =
            render_dashboard_with_options(&dashboard, &runtime, &reader, &RenderOptions::default())
                .unwrap();
        assert!(
            !static_html.contains("data-dash-export"),
            "static render has no export menu"
        );

        let interactive_html = render_dashboard_with_options(
            &dashboard,
            &runtime,
            &reader,
            &RenderOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            interactive_html.contains("data-dash-export"),
            "interactive export menu"
        );
        assert!(interactive_html.contains("data-dash-export-format=\"pdf\""));
        assert!(interactive_html.contains("data-dash-export-format=\"xlsx\""));
        let fragment = render_component_fragment(
            &dashboard,
            &runtime,
            &Executor::new(&dashboard, &reader).unwrap(),
            "trend",
            &RenderOptions::default(),
        )
        .unwrap();
        assert!(
            fragment.contains("data-dash-export"),
            "shiny fragment export menu"
        );

        let mut disabled = dashboard.clone();
        disabled.frontmatter.export = Some(dash_ir::ExportSetting::Config(dash_ir::ExportConfig {
            formats: Some(vec!["csv".into()]),
            max_rows: None,
            extra: Default::default(),
        }));
        let html = render_dashboard_with_options(
            &disabled,
            &runtime,
            &reader,
            &RenderOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(html.contains("data-dash-export-format=\"csv\""));
        assert!(!html.contains("data-dash-export-format=\"svg\""));
    }
}
