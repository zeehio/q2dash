//! Shiny target generator + `dash-shiny-worker` protocol.
//!
//! A generated Shiny app owns sessions, native Shiny inputs and outputs, and
//! delegates dashboard state/planning/cache/rendering to a long-lived Rust
//! worker process per session over JSON lines.
//!
//! Generated app layout:
//!   app.R
//!   dashboard.json
//!   dash-shiny-worker   (copied Rust worker binary)
//!   init.sql            (optional)
//!   www/dash.css
//!   www/dash-selection.js

use std::fs;
use std::path::{Path, PathBuf};

use dash_ir::{Dashboard, ParamKind};
use dash_render::dashboard_css;
use serde_json::Value;

pub mod worker;

#[derive(Debug, thiserror::Error)]
pub enum ShinyError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("native binding library does not exist: {0}")]
    MissingNativeLibrary(PathBuf),
}

pub struct ShinyTargetOptions {
    /// Compiled direct-binding library (`libdash_r.so`/`dash_r_extendr.so`),
    /// copied into the app directory as `dash_r_extendr.so`.
    pub native_library: PathBuf,
    /// Optional SQL file executed against the SQLite reader at session start.
    pub init_sql: Option<PathBuf>,
    /// Override the document title.
    pub title: Option<String>,
}

pub struct ShinyPythonTargetOptions {
    /// Compiled PyO3 extension module (`libdash_python.so`), copied into the
    /// app directory as `dash_python.so`.
    pub native_library: PathBuf,
    pub init_sql: Option<PathBuf>,
    pub title: Option<String>,
}

fn write_dashboard_assets(dashboard: &Dashboard, app_dir: &Path) -> Result<(), ShinyError> {
    fs::create_dir_all(app_dir.join("www"))?;
    fs::write(
        app_dir.join("dashboard.json"),
        serde_json::to_string_pretty(dashboard)?,
    )?;
    let selections =
        serde_json::to_string(&dashboard.frontmatter.selections)?.replace('<', "\\u003c");
    let selection_js = SELECTION_JS.replace("__SELECTIONS__", &selections);
    fs::write(app_dir.join("www/dash-selection.js"), selection_js)?;
    fs::write(app_dir.join("www/dash-search-select.js"), SEARCH_SELECT_JS)?;
    fs::write(app_dir.join("www/dash-layout.js"), dash_render::layout_js())?;
    let mut export_js = String::from(dash_render::export_ui_js());
    export_js.push('\n');
    export_js.push_str(SHINY_EXPORT_JS);
    fs::write(app_dir.join("www/dash-export.js"), export_js)?;
    Ok(())
}

fn write_common_app_files(
    dashboard: &Dashboard,
    init_sql: Option<&PathBuf>,
    app_dir: &Path,
    native_library: &Path,
    library_filename: &str,
) -> Result<(), ShinyError> {
    if !native_library.is_file() {
        return Err(ShinyError::MissingNativeLibrary(
            native_library.to_path_buf(),
        ));
    }
    write_dashboard_assets(dashboard, app_dir)?;
    let library_dst = app_dir.join(library_filename);
    fs::copy(native_library, &library_dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&library_dst)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&library_dst, permissions)?;
    }
    if let Some(init_sql) = init_sql {
        fs::copy(init_sql, app_dir.join("init.sql"))?;
    }
    fs::write(app_dir.join("www/dash.css"), dashboard_css())?;
    Ok(())
}

fn app_title(dashboard: &Dashboard, override_title: Option<&String>) -> String {
    override_title
        .cloned()
        .or_else(|| dashboard.frontmatter.title.clone())
        .unwrap_or_else(|| "Dashboard".to_string())
}

/// Generate a Shiny for R app using direct extendr bindings (no worker
/// subprocess), first-class per-component Shiny outputs and one Shiny input
/// per declared selection.
pub fn generate_shiny_app(
    dashboard: &Dashboard,
    options: &ShinyTargetOptions,
    app_dir: &Path,
) -> Result<PathBuf, ShinyError> {
    write_common_app_files(
        dashboard,
        options.init_sql.as_ref(),
        app_dir,
        &options.native_library,
        "dash_r_extendr.so",
    )?;
    let title = app_title(dashboard, options.title.as_ref());
    let app_r = APP_R.replace("__TITLE__", &r_string_escape(&title));
    fs::write(app_dir.join("app.R"), app_r)?;
    Ok(app_dir.join("app.R"))
}

/// Generate a Shiny for Python app using direct PyO3 bindings, first-class
/// per-component outputs and one Shiny input per declared selection.
pub fn generate_shiny_python_app(
    dashboard: &Dashboard,
    options: &ShinyPythonTargetOptions,
    app_dir: &Path,
) -> Result<PathBuf, ShinyError> {
    write_common_app_files(
        dashboard,
        options.init_sql.as_ref(),
        app_dir,
        &options.native_library,
        "dash_python.so",
    )?;
    let title = app_title(dashboard, options.title.as_ref());
    let app_py = APP_PY.replace("__TITLE__", &py_string_escape(&title));
    fs::write(app_dir.join("app.py"), app_py)?;
    Ok(app_dir.join("app.py"))
}

/// Generate a Shiny for Python app that imports the `q2dash` PyPI package
/// (`from q2dash import dash_python as native`) instead of bundling a native
/// shared library. Suitable for Connect deployments using the q2dash wheel.
pub fn generate_shiny_python_installed_app(
    dashboard: &Dashboard,
    init_sql: Option<&str>,
    title: Option<&String>,
    app_dir: &Path,
    requirements: &str,
) -> Result<PathBuf, ShinyError> {
    fs::create_dir_all(app_dir.join("www"))?;
    write_dashboard_assets(dashboard, app_dir)?;
    fs::write(app_dir.join("www/dash.css"), dashboard_css())?;
    if let Some(sql) = init_sql.filter(|sql| !sql.trim().is_empty()) {
        fs::write(app_dir.join("init.sql"), sql)?;
    }
    let app_title = app_title(dashboard, title);
    let bundled_import = "APP_DIR = Path(__file__).resolve().parent\nif str(APP_DIR) not in sys.path:\n    sys.path.insert(0, str(APP_DIR))\nimport dash_python as native";
    let installed_import =
        "APP_DIR = Path(__file__).resolve().parent\nfrom q2dash import dash_python as native";
    if !APP_PY.contains(bundled_import) {
        return Err(ShinyError::Io(std::io::Error::other(
            "Shiny Python template lost its native import marker",
        )));
    }
    let app_py = APP_PY
        .replacen(bundled_import, installed_import, 1)
        .replace("__TITLE__", &py_string_escape(&app_title));
    fs::write(app_dir.join("app.py"), app_py)?;
    fs::write(app_dir.join("requirements.txt"), requirements)?;
    Ok(app_dir.join("app.py"))
}

/// Extract metadata for the legacy worker protocol (params with resolved
/// choices, selection declarations, title).
pub fn worker_metadata<R: ggsql::reader::Reader>(
    app: &dash_serve::DashboardApp<R>,
) -> Result<Value, String> {
    let dashboard = app.executor().dashboard();
    let mut params = serde_json::Map::new();
    for (name, param) in &dashboard.frontmatter.params {
        let mut choices: Vec<String> = param.choices.iter().map(json_scalar_string).collect();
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
                        choices.push(ggsql::array_util::value_to_string(column, row));
                    }
                }
            }
        }
        let kind = serde_json::to_value(param.kind).map_err(|err| err.to_string())?;
        params.insert(
            name.clone(),
            serde_json::json!({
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
    Ok(serde_json::json!({
        "ok": true,
        "title": dashboard.frontmatter.title,
        "params": params,
        "selections": dashboard.frontmatter.selections,
    }))
}

fn json_scalar_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn r_string_escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn py_string_escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

const APP_R: &str = r#"library(shiny)
library(jsonlite)

app_title <- "__TITLE__"
app_dir <- getwd()
dash_dll <- dyn.load(normalizePath(file.path(app_dir, "dash_r_extendr.so"), mustWork = TRUE))
dashboard_json <- paste(readLines(file.path(app_dir, "dashboard.json"), warn = FALSE), collapse = "\n")
init_sql <- ""
init_path <- file.path(app_dir, "init.sql")
if (file.exists(init_path)) {
  init_sql <- paste(readLines(init_path, warn = FALSE), collapse = "\n")
}

`%||%` <- function(a, b) if (is.null(a) || length(a) == 0) b else a

# Direct extendr binding call: JSON string in, JSON string out, no subprocess.
dash_call <- function(name, ...) {
  fromJSON(.Call(name, ..., PACKAGE = "dash_r_extendr"), simplifyVector = FALSE)
}

dash_ok <- function(res, context = "q2dash native call") {
  if (!isTRUE(res$ok)) stop(paste(context, ":", res$error %||% "unknown error"))
  res
}

# Per-viewer credentials: override with session$userData$dash_credentials or
# supply a Bearer token (e.g. from Posit Connect OAuth) for ${DATABRICKS_TOKEN}.
# Missing URI placeholders fall back to the process environment inside Rust.
viewer_credentials <- function(session) {
  creds <- tryCatch(session$userData$dash_credentials, error = function(e) NULL)
  if (is.null(creds)) creds <- list()
  auth <- tryCatch(suppressWarnings(session$request$HTTP_AUTHORIZATION), error = function(e) NULL)
  if (!is.null(auth) && is.character(auth) && length(auth) == 1 &&
      nzchar(auth) && grepl("^Bearer[[:space:]]+", auth, ignore.case = TRUE)) {
    creds$DATABRICKS_TOKEN <- sub("^Bearer[[:space:]]+", "", auth, ignore.case = TRUE)
  }
  creds
}

build_control <- function(name, p) {
  id <- paste0("param_", name)
  label <- if (is.null(p$label) || !nzchar(p$label)) name else p$label
  kind <- p$kind
  choices <- unlist(p$choices)
  default <- p$default
  switch(kind,
    select = selectInput(
      id, label,
      choices = choices,
      selected = as.character(default %||% choices[1])
    ),
    multi_select = selectInput(
      id, label,
      choices = choices,
      selected = as.character(unlist(default)),
      multiple = TRUE
    ),
    slider = sliderInput(
      id, label,
      min = p$min %||% 0,
      max = p$max %||% 100,
      value = default %||% (p$min %||% 0),
      step = p$step %||% 1
    ),
    toggle = checkboxInput(id, label, value = isTRUE(default)),
    search = textInput(id, label, value = as.character(default %||% "")),
    search_select = {
      initial <- as.character(default %||% "")
      initial_choices <- if (nzchar(initial)) stats::setNames(initial, initial) else character(0)
      limit <- as.integer(p$limit %||% 50)
      min_chars <- as.integer(p$min_chars %||% 1)
      load_js <- sprintf(
        "function(query, callback) { dashSearchSelectLoad('%s', query, callback, %d); }",
        id, min_chars
      )
      selectizeInput(
        id, label,
        choices = initial_choices,
        selected = if (nzchar(initial)) initial else NULL,
        options = list(
          valueField = "value",
          labelField = "label",
          searchField = "label",
          loadThrottle = 200,
          maxOptions = limit,
          placeholder = "Type to search...",
          create = FALSE,
          persist = FALSE,
          load = I(load_js)
        )
      )
    },
    text = textInput(id, label, value = as.character(default %||% "")),
    date_range = {
      values <- unlist(default)
      start <- if (length(values) >= 1 && nzchar(values[1])) as.Date(values[1]) else Sys.Date() - 30
      end <- if (length(values) >= 2 && nzchar(values[2])) as.Date(values[2]) else Sys.Date()
      dateRangeInput(id, label, start = start, end = end)
    },
    textInput(id, label, value = as.character(default %||% ""))
  )
}

# Build the dashboard layout with first-class Shiny outputs per component.
node_classes <- function(node) unlist(node$classes %||% list())
node_attrs <- function(node) node$attrs %||% list()

node_placement <- function(node) {
  attrs <- node_attrs(node)
  keys <- c("col", "row", "w", "h")
  if (!all(keys %in% names(attrs))) return(NULL)
  values <- suppressWarnings(as.integer(c(attrs$col, attrs$row, attrs$w, attrs$h)))
  if (any(is.na(values)) || any(values < 1)) return(NULL)
  names(values) <- keys
  values
}

grid_kind <- function(node) {
  kind <- node$kind %||% ""
  if (identical(kind, "metric")) return("kpi")
  if (identical(kind, "plot")) return("plot")
  if (identical(kind, "table")) return("table")
  if (identical(kind, "card")) return("markdown")
  "other"
}

grid_min_size <- function(kind) {
  if (identical(kind, "kpi")) return(c(2L, 2L))
  if (identical(kind, "markdown")) return(c(3L, 2L))
  if (kind %in% c("table", "plot")) return(c(4L, 4L))
  c(1L, 1L)
}

grid_item_ui <- function(node) {
  p <- node_placement(node)
  if (is.null(p)) p <- c(col = 1L, row = 1L, w = 12L, h = 2L)
  kind <- grid_kind(node)
  minimum <- grid_min_size(kind)
  below <- p[["w"]] < minimum[1] || p[["h"]] < minimum[2]
  classes <- paste(c("grid-item", kind, if (below) "below-min"), collapse = " ")
  style <- sprintf(
    "grid-column: %d / span %d; grid-row: %d / span %d; --dash-h: %d;",
    p[["col"]], p[["w"]], p[["row"]], p[["h"]], p[["h"]]
  )
  div(
    class = classes, style = style,
    `data-dash-grid-item` = "", `data-grid-kind` = kind,
    `data-col` = p[["col"]], `data-row` = p[["row"]],
    `data-w` = p[["w"]], `data-h` = p[["h"]],
    node_ui(node, FALSE)
  )
}

grid_order <- function(nodes) {
  rows <- vapply(nodes, function(node) { p <- node_placement(node); if (is.null(p)) 1e9 else p[["row"]] }, numeric(1))
  cols <- vapply(nodes, function(node) { p <- node_placement(node); if (is.null(p)) 1e9 else p[["col"]] }, numeric(1))
  order(rows, cols)
}

grid_items_ui <- function(nodes) {
  if (length(nodes) == 0) return(tagList())
  tagList(lapply(nodes[grid_order(nodes)], grid_item_ui))
}

grid_layout_ui <- function(nodes) {
  content <- Filter(function(node) !("sidebar" %in% node_classes(node)), nodes)
  tabs <- Filter(function(node) identical(node$kind %||% "", "group") && "tabs" %in% node_classes(node), content)
  if (length(tabs) > 0) {
    tab_nodes <- Filter(function(node) "tab" %in% node_classes(node), tabs[[1]]$children %||% list())
    ids <- vapply(seq_along(tab_nodes), function(i) {
      tab <- tab_nodes[[i]]
      explicit <- tab$id %||% node_attrs(tab)$id
      if (!is.null(explicit) && nzchar(explicit)) explicit else paste0("tab-", i)
    }, character(1))
    buttons <- tagList(lapply(seq_along(tab_nodes), function(i) {
      title <- node_attrs(tab_nodes[[i]])$title %||% ids[i]
      if (!nzchar(title)) title <- ids[i]
      selected <- i == 1
      tags$button(
        type = "button", class = paste(c("dash-tab-button", if (selected) "active"), collapse = " "),
        id = paste0("dash-tab-button-", i - 1), role = "tab",
        `aria-selected` = if (selected) "true" else "false",
        `aria-controls` = paste0("dash-tab-panel-", i - 1),
        tabindex = if (selected) "0" else "-1",
        `data-dash-tab-target` = ids[i], title
      )
    }))
    panels <- tagList(lapply(seq_along(tab_nodes), function(i) {
      attrs <- list(
        class = "dash-grid bslib-grid", role = "tabpanel",
        id = paste0("dash-tab-panel-", i - 1),
        `aria-labelledby` = paste0("dash-tab-button-", i - 1),
        `data-dash-panel` = ids[i]
      )
      if (i > 1) attrs$hidden <- "hidden"
      do.call(div, c(attrs, list(grid_items_ui(tab_nodes[[i]]$children %||% list()))))
    }))
    return(div(
      class = "dash-tabs", `data-dash-tabs` = "",
      div(class = "dash-tablist", role = "tablist", `aria-label` = "Dashboard tabs", buttons),
      div(class = "dash-tab-panels", panels)
    ))
  }
  div(
    class = "dash-grid bslib-grid",
    `data-dash-panel` = "main", `data-dash-implicit-tab` = "true",
    grid_items_ui(content)
  )
}

node_ui <- function(node, in_card = FALSE) {
  kind <- node$kind %||% ""
  if (identical(kind, "section")) {
    classes <- node_classes(node)
    if ("sidebar" %in% classes) return(NULL)
    children <- layout_ui(node$children %||% list(), FALSE)
    level <- as.integer(node$level %||% 1)
    if (level == 1) {
      title <- node$title %||% ""
      return(tags$section(class = "page", tagList(if (nzchar(title)) tags$h2(title), children)))
    }
    if (level == 2) return(div(class = "row", children))
    if (level == 3) {
      width <- node$attrs$width %||% NULL
      style <- if (!is.null(width)) paste0("flex: 0 0 ", width) else NULL
      return(div(class = "col", style = style, children))
    }
    return(tags$section(class = paste0("level-", level), children))
  }
  if (identical(kind, "card")) {
    title <- node$title %||% ""
    return(div(class = "card", tagList(if (nzchar(title)) tags$h3(title), layout_ui(node$children %||% list(), TRUE))))
  }
  if (identical(kind, "group")) {
    classes <- c("group", node_classes(node))
    return(div(class = paste(classes, collapse = " "), layout_ui(node$children %||% list(), in_card)))
  }
  if (kind %in% c("plot", "table", "metric")) {
    output <- uiOutput(node$output_id)
    if (isTRUE(in_card)) return(output)
    card_class <- switch(kind, plot = "card plot-card", table = "card table-card", metric = "card kpi-card")
    return(div(class = card_class, output))
  }
  if (identical(kind, "text")) {
    if (isTRUE(in_card)) return(tags$p(node$text %||% ""))
    return(div(class = "card text-card", tags$p(node$text %||% "")))
  }
  if (identical(kind, "code")) return(div(class = "card", tags$pre(tags$code(class = paste0("language-", node$language %||% ""), node$code %||% ""))))
  NULL
}

layout_ui <- function(nodes, in_card = FALSE) {
  tagList(lapply(nodes, function(node) node_ui(node, in_card)))
}

export_links_ui <- function(exports) {
  links <- list()
  for (exp in exports %||% list()) {
    for (dl in exp$downloads %||% list()) {
      links[[length(links) + 1]] <- downloadButton(
        dl$output_id,
        label = "",
        class = "dash-shiny-export-link",
        `data-dash-export-component` = exp$component_id,
        `data-dash-export-format` = dl$format
      )
    }
  }
  div(class = "dash-export-links", tagList(links))
}

ui <- fluidPage(
  tags$head(
    tags$link(rel = "stylesheet", type = "text/css", href = "dash.css"),
    tags$script(src = "dash-selection.js"),
    tags$script(src = "dash-search-select.js"),
    tags$script(src = "dash-layout.js"),
    tags$script(src = "dash-export.js")
  ),
  titlePanel(app_title),
  div(
    class = "layout bslib-sidebar-layout dash-grid-layout",
    tags$button(
      "Filters", type = "button", class = "dash-sidebar-toggle", `data-dash-sidebar-toggle` = "",
      `aria-expanded` = "true", `aria-controls` = "dash-sidebar"
    ),
    tags$aside(
      id = "dash-sidebar", class = "sidebar dash-sidebar", `aria-label` = "Dashboard controls",
      uiOutput("param_controls"),
      uiOutput("selection_chips"),
      actionButton("clear_selections", "Clear selections")
    ),
    tags$main(
      id = "main-content", class = "content main", tabindex = "-1",
      uiOutput("dashboard_content")
    )
  )
)

server <- function(input, output, session) {
  creds <- viewer_credentials(session)
  creds_json <- if (length(creds) == 0) "{}" else toJSON(creds, auto_unbox = TRUE)
  created <- dash_ok(dash_call("wrap__dash_create", dashboard_json, init_sql, creds_json, normalizePath(".")), "create")
  handle <- created$handle
  session$onSessionEnded(function() {
    try(dash_call("wrap__dash_destroy", handle), silent = TRUE)
  })
  meta <- dash_ok(dash_call("wrap__dash_metadata", handle), "metadata")

  state_version <- reactiveVal(0)
  bump <- function() state_version(state_version() + 1)

  send_event <- function(event) {
    res <- dash_call("wrap__dash_event", handle, toJSON(event, auto_unbox = TRUE, null = "null"))
    if (!isTRUE(res$ok)) showNotification(res$error %||% "event failed", type = "error")
    bump()
  }

  output$param_controls <- renderUI({
    tagList(lapply(names(meta$params), function(name) {
      div(class = "input-placeholder", `data-param` = name, build_control(name, meta$params[[name]]))
    }))
  })

  output$dashboard_content <- renderUI({
    tab_params <- jsonlite::toJSON(meta$tab_params %||% list(), auto_unbox = TRUE)
    content <- if (isTRUE(meta$grid_mode)) grid_layout_ui(meta$layout) else layout_ui(meta$layout)
    tags$div(class = "dash-content-root", `data-dash-tab-params` = tab_params, content, export_links_ui(meta$exports))
  })

  # First-class Shiny outputs: one renderUI per Plot/Table/KPI component.
  for (out in meta$outputs) {
    local({
      oid <- out$output_id
      cid <- out$component_id
      output[[oid]] <- renderUI({
        state_version()
        res <- dash_call("wrap__dash_component", handle, cid)
        if (!isTRUE(res$ok)) return(div(class = "error", res$error %||% "render failed"))
        HTML(res$html)
      })
    })
  }

  # One native Shiny download handler per exportable component/format.
  for (exp in meta$exports %||% list()) {
    for (dl in exp$downloads %||% list()) {
      local({
        did <- dl$output_id
        cid <- exp$component_id
        fmt <- dl$format
        cache <- new.env(parent = emptyenv())
        get_artifact <- function() {
          res <- dash_call("wrap__dash_export", handle, cid, fmt)
          if (!isTRUE(res$ok)) stop(res$error %||% "export failed")
          cache$res <- res
          res
        }
        output[[did]] <- downloadHandler(
          filename = function() get_artifact()$filename,
          content = function(file) {
            res <- if (is.null(cache$res)) get_artifact() else cache$res
            writeBin(as.raw(jsonlite::base64_dec(res$bytes_base64)), file)
            cache$res <- NULL
          }
        )
      })
    }
  }

  # Selection state chips output.
  output$selection_chips <- renderUI({
    state_version()
    res <- dash_call("wrap__dash_state", handle)
    selections <- res$selections %||% list()
    chips <- list()
    for (name in names(selections)) {
      sel <- selections[[name]]
      if (is.null(sel$kind) || identical(sel$kind, "none")) next
      if (identical(sel$kind, "tuples")) {
        rows <- vapply(sel$rows %||% list(), function(row) {
          paste(vapply(row, function(value) as.character(value %||% ""), character(1)), collapse = "/")
        }, character(1))
        label <- paste0(name, ": ", paste(rows, collapse = ", "))
      } else {
        label <- paste0(name, ": ", sel$min %||% "...", " - ", sel$max %||% "...")
      }
      chips[[length(chips) + 1]] <- span(class = "dash-chip", label)
    }
    div(class = "dash-chips", tagList(chips))
  })

  for (param_name in names(meta$params)) {
    local({
      name <- param_name
      id <- paste0("param_", name)
      observeEvent(input[[id]], {
        value <- input[[id]]
        kind <- meta$params[[name]]$kind
        if (kind %in% c("multi_select", "date_range")) {
          value <- as.list(as.character(value))
        }
        send_event(list(type = "set_param", name = name, value = value))
      }, ignoreInit = TRUE, ignoreNULL = FALSE)
    })
  }

  # Server-side search_select choices: debounced selectize loading calls
  # dash_choices(handle, param, query) and returns only matching rows.
  for (param_name in names(meta$params)) {
    local({
      name <- param_name
      param <- meta$params[[name]]
      if (!identical(param$kind, "search_select")) return(invisible(NULL))
      id <- paste0("param_", name)
      query_id <- paste0(id, "_query")
      observeEvent(input[[query_id]], {
        payload <- input[[query_id]]
        if (is.null(payload)) return()
        query <- as.character(payload$query %||% "")
        nonce <- payload$nonce %||% 0
        choices <- list()
        if (nzchar(trimws(query))) {
          res <- tryCatch(
            dash_call("wrap__dash_choices", handle, name, query),
            error = function(e) list(ok = FALSE)
          )
          if (isTRUE(res$ok)) choices <- as.list(res$choices %||% list())
        }
        session$sendCustomMessage(paste0(id, "_choices"), list(nonce = nonce, choices = choices))
      }, ignoreInit = TRUE)
    })
  }

  observeEvent(input$clear_selections, {
    send_event(list(type = "clear_selections"))
  })

  observeEvent(input$dash_action, {
    payload <- input$dash_action
    if (is.null(payload) || is.null(payload$action)) return()
    send_event(list(type = "action", action = payload$action))
  }, ignoreInit = TRUE)

  # First-class selection inputs: selection_<name>.
  for (sel_name in names(meta$selections)) {
    local({
      name <- sel_name
      input_id <- paste0("selection_", name)
      observeEvent(input[[input_id]], {
        ev <- input[[input_id]]
        if (is.null(ev)) return()
        if (identical(ev$kind, "range")) {
          event <- list(
            type = "set_selection_range",
            name = name,
            dimension = ev$dimension,
            min = ev$min,
            max = ev$max
          )
        } else {
          columns <- as.list(as.character(unlist(ev$columns)))
          rows <- lapply(ev$rows %||% list(), function(row) {
            lapply(row, function(value) if (is.null(value)) NULL else value)
          })
          event <- list(type = "set_selection", name = name, columns = columns, rows = rows)
        }
        send_event(event)
      }, ignoreInit = TRUE)
    })
  }
}

shinyApp(ui, server)
"#;

const APP_PY: &str = r#"import base64
import json
import sys
from pathlib import Path

from shiny import App, reactive, render, ui

APP_DIR = Path(__file__).resolve().parent
if str(APP_DIR) not in sys.path:
    sys.path.insert(0, str(APP_DIR))
import dash_python as native

TITLE = "__TITLE__"
DASHBOARD_JSON = (APP_DIR / "dashboard.json").read_text(encoding="utf-8")
INIT_SQL = (
    (APP_DIR / "init.sql").read_text(encoding="utf-8")
    if (APP_DIR / "init.sql").exists()
    else ""
)


def dash_call(fn, *args):
    response = json.loads(fn(*args))
    if not response.get("ok"):
        raise RuntimeError(response.get("error", "q2dash native call failed"))
    return response


def viewer_credentials(session):
    creds = {}
    user_data = getattr(session, "user_data", None)
    if isinstance(user_data, dict):
        creds.update(user_data.get("dash_credentials") or {})
    try:
        conn = getattr(session, "http_conn", None)
        headers = getattr(conn, "headers", None) if conn is not None else None
        auth = headers.get("authorization", "") if headers is not None else ""
        if auth.lower().startswith("bearer "):
            creds["DATABRICKS_TOKEN"] = auth[7:].strip()
    except Exception:
        pass
    return creds


def build_control(name, p):
    input_id = "param_" + name
    label = p.get("label") or name
    kind = p.get("kind")
    choices = p.get("choices") or []
    default = p.get("default")
    if kind == "select":
        choices_map = {str(choice): str(choice) for choice in choices}
        selected = None if default is None else str(default)
        if selected is None and choices:
            selected = str(choices[0])
        return ui.input_select(input_id, label, choices=choices_map, selected=selected)
    if kind == "multi_select":
        choices_map = {str(choice): str(choice) for choice in choices}
        if isinstance(default, list):
            selected = [str(value) for value in default]
        elif default is not None:
            selected = [str(default)]
        else:
            selected = []
        return ui.input_select(
            input_id, label, choices=choices_map, selected=selected, multiple=True
        )
    if kind == "slider":
        min_value = p.get("min") if p.get("min") is not None else 0
        max_value = p.get("max") if p.get("max") is not None else 100
        value = default if default is not None else min_value
        step = p.get("step") if p.get("step") is not None else 1
        return ui.input_slider(
            input_id, label, min=min_value, max=max_value, value=value, step=step
        )
    if kind == "toggle":
        return ui.input_checkbox(input_id, label, value=bool(default))
    if kind == "search_select":
        initial = "" if default is None else str(default)
        initial_choices = {initial: initial} if initial else []
        limit = int(p.get("limit") or 50)
        min_chars = int(p.get("min_chars") or 1)
        load_js = ui.js_eval(
            "function(query, callback) { dashSearchSelectLoad('"
            + input_id
            + "', query, callback, "
            + str(min_chars)
            + "); }"
        )
        return ui.input_selectize(
            input_id,
            label,
            choices=initial_choices,
            selected=initial if initial else None,
            options={
                "valueField": "value",
                "labelField": "label",
                "searchField": "label",
                "loadThrottle": 200,
                "maxOptions": limit,
                "placeholder": "Type to search...",
                "create": False,
                "persist": False,
                "load": load_js,
            },
        )
    if kind == "date_range":
        values = default if isinstance(default, list) else []
        start = values[0] if len(values) >= 1 and values[0] else "2026-01-01"
        end = values[1] if len(values) >= 2 and values[1] else "2026-12-31"
        return ui.input_date_range(input_id, label, start=start, end=end)
    value = "" if default is None else str(default)
    return ui.input_text(input_id, label, value=value)


def node_classes(node):
    return [str(value) for value in (node.get("classes") or [])]


def node_attrs(node):
    return node.get("attrs") or {}


def node_placement(node):
    attrs = node_attrs(node)
    try:
        placement = {key: int(attrs[key]) for key in ("col", "row", "w", "h")}
    except Exception:
        return None
    if any(value < 1 for value in placement.values()):
        return None
    return placement


def grid_kind(node):
    kind = node.get("kind") or ""
    return {"metric": "kpi", "plot": "plot", "table": "table", "card": "markdown"}.get(
        kind, "other"
    )


def grid_min_size(kind):
    return {
        "kpi": (2, 2),
        "markdown": (3, 2),
        "table": (4, 4),
        "plot": (4, 4),
    }.get(kind, (1, 1))


def grid_item_ui(node):
    p = node_placement(node) or {"col": 1, "row": 1, "w": 12, "h": 2}
    kind = grid_kind(node)
    min_w, min_h = grid_min_size(kind)
    below = p["w"] < min_w or p["h"] < min_h
    classes = "grid-item " + kind + (" below-min" if below else "")
    style = (
        f"grid-column: {p['col']} / span {p['w']}; "
        f"grid-row: {p['row']} / span {p['h']}; --dash-h: {p['h']};"
    )
    return ui.div(
        node_ui(node, False),
        class_=classes,
        style=style,
        **{
            "data-dash-grid-item": "",
            "data-grid-kind": kind,
            "data-col": str(p["col"]),
            "data-row": str(p["row"]),
            "data-w": str(p["w"]),
            "data-h": str(p["h"]),
        },
    )


def grid_items_ui(nodes):
    def sort_key(node):
        p = node_placement(node)
        return (p["row"], p["col"]) if p else (10**9, 10**9)

    return ui.TagList(*[grid_item_ui(node) for node in sorted(nodes, key=sort_key)])


def _tab_id(tab, index):
    explicit = tab.get("id") or node_attrs(tab).get("id")
    return explicit if explicit else f"tab-{index + 1}"


def grid_layout_ui(nodes):
    content = [node for node in (nodes or []) if "sidebar" not in node_classes(node)]
    tabs = [
        node
        for node in content
        if (node.get("kind") == "group" and "tabs" in node_classes(node))
    ]
    if tabs:
        tab_nodes = [
            node for node in (tabs[0].get("children") or []) if "tab" in node_classes(node)
        ]
        ids = [_tab_id(tab, index) for index, tab in enumerate(tab_nodes)]
        buttons = ui.TagList(
            *[
                ui.tags.button(
                    node_attrs(tab).get("title") or ids[index],
                    type="button",
                    class_="dash-tab-button" + (" active" if index == 0 else ""),
                    id=f"dash-tab-button-{index}",
                    role="tab",
                    **{
                        "aria-selected": "true" if index == 0 else "false",
                        "aria-controls": f"dash-tab-panel-{index}",
                        "tabindex": "0" if index == 0 else "-1",
                        "data-dash-tab-target": ids[index],
                    },
                )
                for index, tab in enumerate(tab_nodes)
            ]
        )
        panels = ui.TagList(
            *[
                ui.div(
                    grid_items_ui(tab.get("children") or []),
                    class_="dash-grid bslib-grid",
                    role="tabpanel",
                    id=f"dash-tab-panel-{index}",
                    **{
                        "aria-labelledby": f"dash-tab-button-{index}",
                        "data-dash-panel": ids[index],
                        **({"hidden": "hidden"} if index > 0 else {}),
                    },
                )
                for index, tab in enumerate(tab_nodes)
            ]
        )
        return ui.div(
            ui.div(
                buttons,
                class_="dash-tablist",
                role="tablist",
                **{"aria-label": "Dashboard tabs"},
            ),
            ui.div(panels, class_="dash-tab-panels"),
            class_="dash-tabs",
            **{"data-dash-tabs": ""},
        )
    return ui.div(
        grid_items_ui(content),
        class_="dash-grid bslib-grid",
        **{"data-dash-panel": "main", "data-dash-implicit-tab": "true"},
    )


def layout_ui(nodes, in_card=False):
    children = [
        child
        for child in (node_ui(node, in_card) for node in (nodes or []))
        if child is not None
    ]
    return ui.TagList(*children)


def export_links_ui(exports):
    links = []
    for export_info in exports or []:
        for download in export_info.get("downloads") or []:
            links.append(
                ui.download_button(
                    download["output_id"],
                    "",
                    class_="dash-shiny-export-link",
                    **{
                        "data-dash-export-component": export_info["component_id"],
                        "data-dash-export-format": download["format"],
                    },
                )
            )
    return ui.div(*links, class_="dash-export-links")


def node_ui(node, in_card=False):
    kind = node.get("kind") or ""
    if kind == "section":
        classes = node_classes(node)
        if "sidebar" in classes:
            return None
        children = layout_ui(node.get("children") or [], False)
        level = int(node.get("level") or 1)
        title = node.get("title") or ""
        if level == 1:
            return ui.tags.section(
                ui.tags.h2(title) if title else None, children, class_="page"
            )
        if level == 2:
            return ui.div(children, class_="row")
        if level == 3:
            attrs = node_attrs(node)
            width = attrs.get("width")
            if width:
                return ui.div(children, class_="col", style="flex: 0 0 " + str(width))
            return ui.div(children, class_="col")
        return ui.tags.section(children, class_="level-" + str(level))
    if kind == "card":
        title = node.get("title") or ""
        return ui.div(
            ui.tags.h3(title) if title else None,
            layout_ui(node.get("children") or [], True),
            class_="card",
        )
    if kind == "group":
        classes = " ".join(["group"] + node_classes(node))
        return ui.div(layout_ui(node.get("children") or [], in_card), class_=classes)
    if kind in ("plot", "table", "metric"):
        output = ui.output_ui(node["output_id"])
        if in_card:
            return output
        card_class = {
            "plot": "card plot-card",
            "table": "card table-card",
            "metric": "card kpi-card",
        }[kind]
        return ui.div(output, class_=card_class)
    if kind == "text":
        if in_card:
            return ui.tags.p(node.get("text") or "")
        return ui.div(ui.tags.p(node.get("text") or ""), class_="card text-card")
    if kind == "code":
        code_class = "language-" + str(node.get("language") or "")
        return ui.div(
            ui.tags.pre(ui.tags.code(node.get("code") or "", class_=code_class)),
            class_="card",
        )
    return None

def selection_chips_ui(state):
    chips = []
    for name, selection in (state.get("selections") or {}).items():
        kind = selection.get("kind")
        if not kind or kind == "none":
            continue
        if kind == "tuples":
            rows = [
                "/".join("" if value is None else str(value) for value in row)
                for row in (selection.get("rows") or [])
            ]
            label = name + ": " + ", ".join(rows)
        else:
            low = selection.get("min")
            high = selection.get("max")
            label = name + ": " + ("..." if low is None else str(low)) + " - " + ("..." if high is None else str(high))
        chips.append(ui.span(label, class_="dash-chip"))
    return ui.div(*chips, class_="dash-chips")


app_ui = ui.page_fluid(
    ui.tags.head(
        ui.tags.link(rel="stylesheet", type="text/css", href="dash.css"),
        ui.tags.script(src="dash-selection.js"),
        ui.tags.script(src="dash-search-select.js"),
        ui.tags.script(src="dash-layout.js"),
        ui.tags.script(src="dash-export.js"),
    ),
    ui.tags.h1(TITLE),
    ui.div(
        ui.tags.button(
            "Filters",
            type="button",
            class_="dash-sidebar-toggle",
            **{
                "data-dash-sidebar-toggle": "",
                "aria-expanded": "true",
                "aria-controls": "dash-sidebar",
            },
        ),
        ui.tags.aside(
            ui.output_ui("param_controls"),
            ui.output_ui("selection_chips"),
            ui.input_action_button("clear_selections", "Clear selections"),
            id="dash-sidebar",
            class_="sidebar dash-sidebar",
            **{"aria-label": "Dashboard controls"},
        ),
        ui.tags.main(
            ui.output_ui("dashboard_content"),
            id="main-content",
            class_="content main",
            tabindex="-1",
        ),
        class_="layout bslib-sidebar-layout dash-grid-layout",
    ),
)


def server(input, output, session):
    creds = viewer_credentials(session)
    created = dash_call(native.dash_create, DASHBOARD_JSON, INIT_SQL, json.dumps(creds), str(APP_DIR))
    handle = created["handle"]
    session.on_ended(lambda: native.dash_destroy(handle))
    meta = dash_call(native.dash_metadata, handle)
    state_version = reactive.value(0)
    state_counter = [0]

    def bump():
        state_counter[0] += 1
        state_version.set(state_counter[0])

    def send_event(event):
        response = json.loads(native.dash_event(handle, json.dumps(event)))
        if not response.get("ok"):
            raise RuntimeError(response.get("error", "event failed"))
        bump()

    def render_param_controls():
        controls = [
            ui.div(
                build_control(name, meta["params"][name]),
                class_="input-placeholder",
                **{"data-param": name},
            )
            for name in meta["params"]
        ]
        return ui.div(*controls)

    output(id="param_controls")(render.ui(render_param_controls))

    def render_dashboard_content():
        tab_params = json.dumps(meta.get("tab_params") or {})
        content = (
            grid_layout_ui(meta["layout"])
            if meta.get("grid_mode")
            else layout_ui(meta["layout"])
        )
        return ui.div(
            content,
            export_links_ui(meta.get("exports") or []),
            class_="dash-content-root",
            **{"data-dash-tab-params": tab_params},
        )

    output(id="dashboard_content")(render.ui(render_dashboard_content))

    def make_component(component_id):
        def render_component():
            state_version.get()
            response = json.loads(native.dash_component(handle, component_id))
            if not response.get("ok"):
                return ui.div(response.get("error", "render failed"), class_="error")
            return ui.HTML(response["html"])

        return render_component

    for component_output in meta["outputs"]:
        output(id=component_output["output_id"])(
            render.ui(make_component(component_output["component_id"]))
        )

    def make_export_download(export_info, download_info):
        cid = export_info["component_id"]
        fmt = download_info["format"]
        did = download_info["output_id"]
        cache = {}

        def artifact():
            response = json.loads(native.dash_export(handle, cid, fmt))
            if not response.get("ok"):
                raise RuntimeError(response.get("error", "export failed"))
            cache["res"] = response
            return response

        def download_fn():
            response = cache.get("res") or artifact()
            yield base64.b64decode(response["bytes_base64"])
            cache.clear()

        output(id=did)(
            render.download_button(
                download_fn,
                filename=lambda: artifact()["filename"],
                media_type=lambda: artifact()["content_type"],
            )
        )

    for export_info in meta.get("exports") or []:
        for download_info in export_info.get("downloads") or []:
            make_export_download(export_info, download_info)

    def render_selection_chips():
        state_version.get()
        response = json.loads(native.dash_state(handle))
        if not response.get("ok"):
            return ui.div()
        return selection_chips_ui(response)

    output(id="selection_chips")(render.ui(render_selection_chips))

    effects = []

    def same_initial(value, default):
        if isinstance(value, (list, tuple)) and isinstance(default, (list, tuple)):
            return list(value) == list(default)
        return value == default

    def make_param_observer(name, param):
        input_id = "param_" + name
        default = param.get("default")
        started = [False]

        @reactive.effect
        def _observer():
            value = input[input_id]()
            if value is None:
                return
            if not started[0] and same_initial(value, default):
                started[0] = True
                return
            started[0] = True
            kind = param.get("kind")
            if kind in ("multi_select", "date_range"):
                value = list(value or [])
            send_event({"type": "set_param", "name": name, "value": value})

        return _observer

    for param_name, param in meta["params"].items():
        effects.append(make_param_observer(param_name, param))

    def make_choice_observer(name, param):
        input_id = "param_" + name
        query_id = input_id + "_query"
        min_chars = int(param.get("min_chars") or 1)

        @reactive.effect
        def _observer():
            payload = input[query_id]()
            if not isinstance(payload, dict):
                return
            query = str(payload.get("query") or "").strip()
            nonce = payload.get("nonce")
            choices = []
            if len(query) >= min_chars:
                response = json.loads(native.dash_choices(handle, name, query))
                if response.get("ok"):
                    choices = list(response.get("choices") or [])
            session.send_custom_message(
                input_id + "_choices", {"nonce": nonce, "choices": choices}
            )

        return _observer

    for param_name, param in meta["params"].items():
        if param.get("kind") == "search_select":
            effects.append(make_choice_observer(param_name, param))

    @reactive.effect
    def _clear_selections():
        value = input["clear_selections"]()
        if value is None or value == 0:
            return
        send_event({"type": "clear_selections"})

    effects.append(_clear_selections)

    @reactive.effect
    def _dash_action():
        payload = input["dash_action"]()
        if not isinstance(payload, dict) or not payload.get("action"):
            return
        send_event({"type": "action", "action": payload.get("action")})

    effects.append(_dash_action)

    def make_selection_observer(name):
        input_id = "selection_" + name

        @reactive.effect
        def _observer():
            event = input[input_id]()
            if not isinstance(event, dict) or not event:
                return
            if event.get("kind") == "range":
                payload = {
                    "type": "set_selection_range",
                    "name": name,
                    "dimension": event.get("dimension"),
                    "min": event.get("min"),
                    "max": event.get("max"),
                }
            else:
                payload = {
                    "type": "set_selection",
                    "name": name,
                    "columns": event.get("columns") or [],
                    "rows": event.get("rows") or [],
                }
            send_event(payload)

        return _observer

    for selection_name in meta.get("selections") or {}:
        effects.append(make_selection_observer(selection_name))


app = App(app_ui, server)
"#;

const SHINY_EXPORT_JS: &str = r#"(function () {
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
    const links = document.querySelectorAll(".dash-shiny-export-link");
    for (const link of links) {
      if (link.getAttribute("data-dash-export-component") === component &&
          link.getAttribute("data-dash-export-format") === format) {
        link.click();
        return;
      }
    }
    throw new Error("Export is not available for this component.");
  };
})();"#;

const SEARCH_SELECT_JS: &str = r#"(function () {
  const pending = {};
  const latestNonce = {};
  const registered = {};

  function ensureHandler(id) {
    if (registered[id]) return;
    registered[id] = true;
    Shiny.addCustomMessageHandler(id + "_choices", function (message) {
      if (!message) return;
      if (message.nonce !== undefined && latestNonce[id] !== undefined && message.nonce !== latestNonce[id]) {
        return;
      }
      const callback = pending[id];
      if (!callback) return;
      delete pending[id];
      const choices = Array.isArray(message.choices) ? message.choices : [];
      callback(choices.map(function (choice) {
        return { value: choice, label: choice };
      }));
    });
  }

  window.dashSearchSelectLoad = function (id, query, callback, minChars) {
    ensureHandler(id);
    const text = (query || "").trim();
    const minimum = minChars || 1;
    if (text.length < minimum) {
      callback();
      return;
    }
    const nonce = (latestNonce[id] || 0) + 1;
    latestNonce[id] = nonce;
    pending[id] = callback;
    Shiny.setInputValue(
      id + "_query",
      { query: text, nonce: nonce },
      { priority: "event" }
    );
  };
})();
"#;

const SELECTION_JS: &str = r#"const dashSelections = __SELECTIONS__;
function dashPlotData() {
  const merged = {};
  const global = document.getElementById("dash-plot-data");
  if (global) {
    try { Object.assign(merged, JSON.parse(global.textContent || "{}")); } catch (_) {}
  }
  document.querySelectorAll("script[data-dash-plot-data]").forEach(function (element) {
    try {
      const id = element.getAttribute("data-dash-plot-data");
      const parsed = JSON.parse(element.textContent || "{}");
      if (id) merged[id] = parsed;
    } catch (_) {}
  });
  return merged;
}
function dashSendSelection(name, payload) {
  payload.name = name;
  payload.nonce = Date.now();
  Shiny.setInputValue("selection_" + name, payload, { priority: "event" });
}
function dashTuplesFromValues(valuesMap, dims) {
  if (!valuesMap || !Array.isArray(dims) || dims.length === 0) return null;
  const lists = [];
  for (const dim of dims) {
    if (!Object.prototype.hasOwnProperty.call(valuesMap, dim)) return null;
    const raw = valuesMap[dim];
    const items = Array.isArray(raw) ? raw.slice() : [raw];
    if (items.length === 0 || items.some(function (item) { return item === null || item === undefined; })) return null;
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
function dashActivateTab(tabId) {
  if (!tabId) return;
  if (typeof window.dashActivateTab === "function") { window.dashActivateTab(tabId); return; }
  const button = document.querySelector('[data-dash-tab-target="' + String(tabId).replace(/"/g, '\\"') + '"]');
  if (button) button.click();
}
function dashDispatchAction(action) {
  if (!action || typeof action !== "object") return;
  if (action.type === "switch_tab") { dashActivateTab(action.tab); return; }
  if (action.type === "open_url") {
    if (typeof action.url === "string" && /^(https?:\/\/|mailto:)/i.test(action.url.trim())) {
      window.open(action.url, "_blank", "noopener,noreferrer");
    }
    return;
  }
  Shiny.setInputValue("dash_action", { action: action, nonce: Date.now() }, { priority: "event" });
}
function dashActivateSelectionElement(element) {
  const name = element.getAttribute("data-selection");
  const selection = dashSelections[name];
  let values = {};
  try { values = JSON.parse(element.getAttribute("data-values") || "{}"); } catch (_) { return; }
  const dims = selection && Array.isArray(selection.dimensions) && selection.dimensions.length
    ? selection.dimensions
    : Object.keys(values);
  const rows = dashTuplesFromValues(values, dims);
  if (!rows) return;
  dashSendSelection(name, { kind: "tuples", columns: dims, rows: rows });
}
function dashActivateMark(mark) {
  const container = mark.closest('[data-kind="plot"]');
  if (!container) return;
  const componentId = container.dataset.component;
  const data = dashPlotData()[componentId];
  const row = data && data.rows[Number(mark.dataset.dashMark)];
  if (!data || !row) return;
  for (const [name, selection] of Object.entries(dashSelections)) {
    if (selection.from !== componentId) continue;
    if (selection.on !== "click" && selection.on !== "brush") continue;
    const dims = Array.isArray(selection.dimensions) ? selection.dimensions : [];
    const indices = dims.map(function (dimension) { return data.columns.indexOf(dimension); });
    if (indices.length === 0 || indices.some(function (index) { return index < 0; })) continue;
    dashSendSelection(name, {
      kind: "tuples",
      columns: dims,
      rows: [indices.map(function (index) { return row[index]; })]
    });
    return;
  }
}
document.addEventListener("keydown", function (event) {
  const target = event.target;
  if (!target || !target.matches || !target.matches("[data-dash-mark]")) return;
  if (event.key !== "Enter" && event.key !== " ") return;
  event.preventDefault();
  dashActivateMark(target);
});
function dashSelectionPayload(selection, data, rowIndices) {
  const dims = Array.isArray(selection.dimensions) ? selection.dimensions : [];
  const columnIndices = dims.map(function (dimension) { return data.columns.indexOf(dimension); });
  if (columnIndices.length === 0 || columnIndices.some(function (index) { return index < 0; })) return null;
  const rows = [];
  const seen = new Set();
  for (const rowIndex of rowIndices) {
    const row = data.rows[rowIndex];
    if (!row) continue;
    const values = columnIndices.map(function (index) { return row[index]; });
    const key = JSON.stringify(values.map(function (value) { return value == null ? "" : String(value); }));
    if (!seen.has(key)) { seen.add(key); rows.push(values); }
  }
  if (rows.length === 0) return null;
  if (dims.length === 1) {
    const numbers = rows.map(function (row) {
      const value = row[0];
      if (typeof value === "number" && Number.isFinite(value)) return value;
      if (typeof value === "string" && value.trim() !== "" && Number.isFinite(Number(value))) return Number(value);
      return null;
    });
    if (numbers.every(function (value) { return value !== null; })) {
      return { kind: "range", dimension: dims[0], min: Math.min.apply(null, numbers), max: Math.max.apply(null, numbers) };
    }
  }
  return { kind: "tuples", columns: dims, rows: rows };
}
let dashSuppressClickUntil = 0;
document.addEventListener("mousedown", function (event) {
  if (event.button !== undefined && event.button !== 0) return;
  const target = event.target;
  const container = target && target.closest ? target.closest('[data-kind="plot"]') : null;
  if (!container) return;
  const componentId = container.dataset.component;
  const brushDefs = Object.entries(dashSelections).filter(function (entry) {
    return entry[1].from === componentId && entry[1].on === "brush";
  });
  const data = dashPlotData()[componentId];
  if (brushDefs.length === 0 || !data) return;
  const startX = event.clientX, startY = event.clientY;
  const overlay = document.createElement("div");
  overlay.className = "dash-brush-rect";
  document.body.appendChild(overlay);
  const update = function (x, y) {
    overlay.style.left = Math.min(startX, x) + "px";
    overlay.style.top = Math.min(startY, y) + "px";
    overlay.style.width = Math.abs(x - startX) + "px";
    overlay.style.height = Math.abs(y - startY) + "px";
  };
  update(startX, startY);
  const move = function (moveEvent) { update(moveEvent.clientX, moveEvent.clientY); };
  const up = function (upEvent) {
    document.removeEventListener("mousemove", move);
    document.removeEventListener("mouseup", up);
    const left = Math.min(startX, upEvent.clientX), right = Math.max(startX, upEvent.clientX);
    const top = Math.min(startY, upEvent.clientY), bottom = Math.max(startY, upEvent.clientY);
    if (right - left < 4 && bottom - top < 4) { overlay.remove(); return; }
    dashSuppressClickUntil = Date.now() + 300;
    const selected = [];
    container.querySelectorAll("[data-dash-mark]").forEach(function (mark) {
      const box = mark.getBoundingClientRect();
      if (box.right >= left && box.left <= right && box.bottom >= top && box.top <= bottom) {
        selected.push(Number(mark.dataset.dashMark));
      }
    });
    overlay.remove();
    if (selected.length === 0) return;
    for (const entry of brushDefs) {
      const payload = dashSelectionPayload(entry[1], data, selected);
      if (payload) { dashSendSelection(entry[0], payload); break; }
    }
  };
  document.addEventListener("mousemove", move);
  document.addEventListener("mouseup", up);
  event.preventDefault();
});
document.addEventListener("click", function (event) {
  const target = event.target;
  if (!target || !target.closest) return;
  if (Date.now() < dashSuppressClickUntil) return;
  const selectionElement = target.closest("[data-selection][data-values]");
  if (selectionElement) {
    dashActivateSelectionElement(selectionElement);
    return;
  }
  const actionElement = target.closest("[data-action]");
  if (actionElement) {
    try {
      dashDispatchAction(JSON.parse(actionElement.getAttribute("data-action") || "{}"));
    } catch (_) {}
    return;
  }
  const mark = target.closest("[data-dash-mark]");
  if (mark) {
    dashActivateMark(mark);
    return;
  }
  const cell = target.closest("td");
  const table = cell && cell.closest("table");
  if (!cell || !table) return;
  const headers = Array.from(table.querySelectorAll("thead th")).map(function (th) {
    return th.textContent.trim();
  });
  const column = headers[cell.cellIndex];
  if (!column) return;
  const value = cell.textContent.trim();
  for (const [name, selection] of Object.entries(dashSelections)) {
    if (selection.on === "brush" || selection.on === "hover") continue;
    if (Array.isArray(selection.dimensions) && selection.dimensions.includes(column)) {
      dashSendSelection(name, { kind: "tuples", columns: [column], rows: [[value]] });
      return;
    }
  }
});
"#;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dash_ir::{Dashboard, Frontmatter};
    use dash_render::dashboard_css;
    use dash_serve::DashboardApp;
    use ggsql::reader::Reader;

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "q2dash-shiny-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn generates_direct_extendr_shiny_app_files() {
        let temp = temp_dir("gen");
        let library = temp.join("fake-native.so");
        fs::write(&library, b"fake native library").unwrap();
        let init = temp.join("init.sql");
        fs::write(&init, "CREATE TABLE t (x INTEGER);\n").unwrap();

        let dashboard = Dashboard {
            frontmatter: Frontmatter {
                title: Some("Retail".into()),
                ..Default::default()
            },
            layout: vec![],
        };
        let app_dir = temp.join("app");
        let app_r = generate_shiny_app(
            &dashboard,
            &ShinyTargetOptions {
                native_library: library,
                init_sql: Some(init),
                title: None,
            },
            &app_dir,
        )
        .unwrap();

        assert_eq!(app_r, app_dir.join("app.R"));
        let app_source = fs::read_to_string(&app_r).unwrap();
        assert!(app_source.contains("library(shiny)"));
        assert!(app_source.contains("app_title <- \"Retail\""));
        assert!(app_source.contains("shinyApp(ui, server)"));
        assert!(app_source.contains("dyn.load"));
        assert!(app_source.contains("wrap__dash_create"));
        assert!(app_source.contains("wrap__dash_component"));
        assert!(app_source.contains("viewer_credentials"));
        assert!(app_source.contains("selection_"));
        assert!(app_source.contains("renderUI"));
        assert!(!app_source.contains("processx"));
        assert!(app_dir.join("dashboard.json").is_file());
        assert!(app_dir.join("init.sql").is_file());
        assert!(app_dir.join("dash_r_extendr.so").is_file());
        assert!(!app_dir.join("dash-shiny-worker").exists());
        assert_eq!(
            fs::read_to_string(app_dir.join("www/dash.css")).unwrap(),
            dashboard_css()
        );
        let selection_js = fs::read_to_string(app_dir.join("www/dash-selection.js")).unwrap();
        assert!(selection_js.contains("Shiny.setInputValue"));
        assert!(selection_js.contains("\"selection_\" + name"));
        assert!(selection_js.contains("data-dash-mark"));
        assert!(selection_js.contains("data-dash-plot-data"));
        assert!(selection_js.contains("dashDispatchAction"));
        assert!(selection_js.contains("[data-selection][data-values]"));
        assert!(app_source.contains("input$dash_action"));
        assert!(app_source.contains("wrap__dash_export"));
        assert!(app_source.contains("downloadHandler"));
        assert!(app_source.contains("dash-shiny-export-link"));
        assert!(app_source.contains("dash-export.js"));
        let export_js = fs::read_to_string(app_dir.join("www/dash-export.js")).unwrap();
        assert!(export_js.contains("dashExportRequest"));
        assert!(export_js.contains("data-dash-export-format"));
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn generates_shiny_for_python_app_files() {
        let temp = temp_dir("py-gen");
        let library = temp.join("fake-native.so");
        fs::write(&library, b"fake native library").unwrap();
        let dashboard = Dashboard {
            frontmatter: Frontmatter {
                title: Some("Retail".into()),
                ..Default::default()
            },
            layout: vec![],
        };
        let app_dir = temp.join("py-app");
        let app_py = generate_shiny_python_app(
            &dashboard,
            &ShinyPythonTargetOptions {
                native_library: library,
                init_sql: None,
                title: Some("Retail Python".into()),
            },
            &app_dir,
        )
        .unwrap();
        assert_eq!(app_py, app_dir.join("app.py"));
        let source = fs::read_to_string(&app_py).unwrap();
        assert!(source.contains("from shiny import App"));
        assert!(source.contains("import dash_python as native"));
        assert!(source.contains("TITLE = \"Retail Python\""));
        assert!(source.contains("native.dash_create"));
        assert!(source.contains("native.dash_component"));
        assert!(source.contains("viewer_credentials"));
        assert!(source.contains("dash_action"));
        assert!(source.contains("\"selection_\" + name"));
        assert!(source.contains("app = App(app_ui, server)"));
        assert!(source.contains("native.dash_export"));
        assert!(source.contains("render.download_button"));
        assert!(source.contains("dash-shiny-export-link"));
        assert!(source.contains("dash-export.js"));
        assert!(app_dir.join("www/dash-export.js").is_file());
        assert!(app_dir.join("dash_python.so").is_file());
        assert!(app_dir.join("dashboard.json").is_file());
        assert_eq!(
            fs::read_to_string(app_dir.join("www/dash.css")).unwrap(),
            dashboard_css()
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn generates_shiny_python_app_importing_installed_q2dash_package() {
        let temp = temp_dir("py-wheel");
        let qmd = r#"---
title: Wheel App
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
---
::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.card title="Notes" col=1 row=1 w=6 h=2}
Hello wheel.
:::
:::
:::
"#;
        let dashboard = dash_q2_adapter::parse_dashboard(qmd).unwrap();
        let app_dir = temp.join("wheel-app");
        let app_py = generate_shiny_python_installed_app(
            &dashboard,
            Some("CREATE TABLE t (x INTEGER);"),
            None,
            &app_dir,
            "shiny\nq2dash==0.1.0\n",
        )
        .unwrap();
        assert_eq!(app_py, app_dir.join("app.py"));
        let source = fs::read_to_string(&app_py).unwrap();
        assert!(
            source.contains("from q2dash import dash_python as native"),
            "{source}"
        );
        assert!(
            !source.contains("\nimport dash_python as native"),
            "{source}"
        );
        assert!(!source.contains("sys.path.insert"), "{source}");
        assert!(app_dir.join("dashboard.json").is_file());
        assert!(app_dir.join("www/dash.css").is_file());
        assert!(app_dir.join("www/dash-layout.js").is_file());
        assert!(app_dir.join("init.sql").is_file());
        assert_eq!(
            fs::read_to_string(app_dir.join("requirements.txt")).unwrap(),
            "shiny\nq2dash==0.1.0\n"
        );
        assert!(!app_dir.join("dash_python.so").exists());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn generates_selectize_search_select_wiring_for_r_and_python() {
        let temp = temp_dir("search-select");
        let library = temp.join("fake-native.so");
        fs::write(&library, b"fake").unwrap();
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
        let dashboard = dash_q2_adapter::parse_dashboard(qmd).unwrap();
        let r_dir = temp.join("r");
        generate_shiny_app(
            &dashboard,
            &ShinyTargetOptions {
                native_library: library.clone(),
                init_sql: None,
                title: None,
            },
            &r_dir,
        )
        .unwrap();
        let app_r = fs::read_to_string(r_dir.join("app.R")).unwrap();
        assert!(app_r.contains("selectizeInput"), "R control: {app_r}");
        assert!(app_r.contains("dashSearchSelectLoad"), "R load callback");
        assert!(
            app_r.contains("wrap__dash_choices"),
            "R native choices call"
        );
        assert!(app_r.contains("paste0(id, \"_query\")"), "R query input");
        assert!(
            app_r.contains("paste0(id, \"_choices\")"),
            "R choices message"
        );
        assert!(
            app_r.contains("loadThrottle = 200"),
            "debounced selectize load"
        );

        let py_dir = temp.join("py");
        generate_shiny_python_app(
            &dashboard,
            &ShinyPythonTargetOptions {
                native_library: library,
                init_sql: None,
                title: None,
            },
            &py_dir,
        )
        .unwrap();
        let app_py = fs::read_to_string(py_dir.join("app.py")).unwrap();
        assert!(app_py.contains("ui.input_selectize"), "Python control");
        assert!(app_py.contains("ui.js_eval"), "Python load callback");
        assert!(
            app_py.contains("native.dash_choices"),
            "Python native choices call"
        );
        assert!(app_py.contains("_choices"), "Python choices message");
        assert!(app_py.contains("\"loadThrottle\": 200"), "Python debounce");
        for dir in [&r_dir, &py_dir] {
            let js = fs::read_to_string(dir.join("www/dash-search-select.js")).unwrap();
            assert!(js.contains("addCustomMessageHandler"));
            assert!(js.contains("Shiny.setInputValue"));
            assert!(js.contains("latestNonce"));
        }
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn generates_grid_tabs_apps_with_data_hooks_and_valid_syntax() {
        let temp = temp_dir("grid-gen");
        let library = temp.join("fake-native.so");
        fs::write(&library, b"fake").unwrap();
        let qmd = r#"---
title: Grid Retail
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
params:
  region:
    type: select
    label: Region
    choices: [all, North, South]
    default: all
  note:
    type: text
    label: Note
    default: hi
models:
  sales:
    sql: "SELECT region, revenue FROM fct_orders WHERE ({{params.region}} = 'all' OR region = {{params.region}})"
metrics:
  revenue: { model: sales, expr: "sum(revenue)", format: usd, label: Revenue }
---
::: {.sidebar}
::: {.input param="region"}
:::
::: {.input param="note"}
:::
:::
::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.kpi metric="revenue" title="Revenue" col=1 row=1 w=2 h=2}
:::
::: {.card title="Notes" col=3 row=1 w=6 h=2}
Static **notes**.
:::
```{ggsql}
#| id: trend
#| title: "Weekly revenue"
#| col: 1
#| row: 3
#| w: 6
#| h: 6
SELECT region, revenue FROM {{models.sales}} VISUALISE region AS x, revenue AS y DRAW bar
```
:::
::: {.tab id="detail" title="Detail"}
```{ggsql}
#| id: detail
#| title: "Detail"
#| col: 1
#| row: 1
#| w: 12
#| h: 6
SELECT region, revenue FROM {{models.sales}} TABULATE region, revenue
```
:::
:::
"#;
        let dashboard = dash_q2_adapter::parse_dashboard(qmd).expect("grid qmd parses");
        // Build the real Shiny metadata (simplified layout tree, outputs,
        // grid_mode and tab_params) as the native bindings would return it.
        let reader =
            ggsql::reader::SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        reader
            .execute_sql(
                "CREATE TABLE fct_orders (region TEXT, revenue REAL);
                 INSERT INTO fct_orders VALUES ('North', 100), ('South', 75);",
            )
            .unwrap();
        let meta_app = DashboardApp::new(dashboard.clone(), reader).unwrap();
        let meta_json =
            serde_json::to_string_pretty(&dash_bindings::metadata_for_app(&meta_app).unwrap())
                .unwrap();
        assert!(
            meta_json.contains("\"grid_mode\": true"),
            "meta: {meta_json}"
        );
        assert!(meta_json.contains("\"tab_params\""), "meta: {meta_json}");
        let r_dir = temp.join("r-grid");
        generate_shiny_app(
            &dashboard,
            &ShinyTargetOptions {
                native_library: library.clone(),
                init_sql: None,
                title: None,
            },
            &r_dir,
        )
        .unwrap();
        fs::write(r_dir.join("meta.json"), &meta_json).unwrap();
        let app_r = fs::read_to_string(r_dir.join("app.R")).unwrap();
        assert!(app_r.contains("grid_layout_ui <- function(nodes)"));
        assert!(app_r.contains("grid_item_ui <- function(node)"));
        assert!(app_r.contains("data-dash-grid-item"));
        assert!(app_r.contains("data-grid-kind"));
        assert!(app_r.contains("data-dash-tab-target"));
        assert!(app_r.contains("data-dash-tab-params"));
        assert!(app_r.contains("isTRUE(meta$grid_mode)"));
        assert!(app_r.contains("grid_layout_ui(meta$layout)"));
        assert!(app_r.contains("dash-layout.js"));
        assert!(
            app_r.contains("node_ui(node, FALSE)"),
            "grid items keep their card wrapper"
        );
        assert!(!app_r.contains("data-dash-grid-item` = \"\", `data-kind`"));
        let layout_js = fs::read_to_string(r_dir.join("www/dash-layout.js")).unwrap();
        assert_eq!(layout_js, dash_render::layout_js());
        let metadata: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(r_dir.join("dashboard.json")).unwrap())
                .unwrap();
        let tabs = &metadata["layout"][1]["Group"];
        assert_eq!(tabs["classes"], serde_json::json!(["tabs"]));
        assert_eq!(tabs["children"][0]["Group"]["id"], "overview");
        assert_eq!(
            tabs["children"][0]["Group"]["children"][0]["Component"]["Metric"]["attrs"]["col"],
            "1"
        );
        assert_eq!(
            tabs["children"][0]["Group"]["children"][2]["Component"]["Plot"]["attrs"]["h"],
            "6"
        );

        let py_dir = temp.join("py-grid");
        generate_shiny_python_app(
            &dashboard,
            &ShinyPythonTargetOptions {
                native_library: library,
                init_sql: None,
                title: None,
            },
            &py_dir,
        )
        .unwrap();
        fs::write(py_dir.join("meta.json"), &meta_json).unwrap();
        let app_py = fs::read_to_string(py_dir.join("app.py")).unwrap();
        assert!(app_py.contains("def grid_layout_ui(nodes):"));
        assert!(app_py.contains("def grid_item_ui(node):"));
        assert!(app_py.contains("data-dash-grid-item"));
        assert!(app_py.contains("data-grid-kind"));
        assert!(app_py.contains("data-dash-tab-target"));
        assert!(app_py.contains("data-dash-tab-params"));
        assert!(app_py.contains("grid_layout_ui(meta[\"layout\"])"));
        assert!(
            app_py.contains("node_ui(node, False)"),
            "grid items keep their card wrapper"
        );
        assert!(app_py.contains("dash-layout.js"));

        // Exercise the generated UI helpers with the real metadata when R and
        // Python (and their Shiny packages) are available in this environment.
        let r_check = r_dir.join("check_grid.R");
        fs::write(
            &r_check,
            r#"if (!requireNamespace("shiny", quietly = TRUE)) quit(status = 0)
suppressPackageStartupMessages(library(shiny))
setwd(commandArgs(TRUE)[1])
source_lines <- readLines("app.R")
source_lines <- source_lines[seq_len(grep("^server <- function", source_lines) - 1)]
source_lines <- source_lines[!grepl("^dash_dll <- dyn.load", source_lines)]
eval(parse(text = source_lines))
meta <- jsonlite::fromJSON("meta.json", simplifyVector = FALSE)
stopifnot(isTRUE(meta$grid_mode))
html <- paste(as.character(grid_layout_ui(meta$layout)), collapse = "\n")
stopifnot(grepl("data-dash-tabs", html, fixed = TRUE))
stopifnot(grepl("data-dash-grid-item", html, fixed = TRUE))
stopifnot(grepl('data-grid-kind="kpi"', html, fixed = TRUE))
stopifnot(grepl('data-grid-kind="markdown"', html, fixed = TRUE))
stopifnot(grepl('data-dash-tab-target="overview"', html, fixed = TRUE))
stopifnot(grepl('data-dash-tab-target="detail"', html, fixed = TRUE))
stopifnot(grepl("grid-column: 1 / span 2; grid-row: 1 / span 2", html, fixed = TRUE))
stopifnot(grepl('class="card kpi-card"', html, fixed = TRUE))
stopifnot(grepl('class="card plot-card"', html, fixed = TRUE))
tp <- as.character(jsonlite::toJSON(meta$tab_params, auto_unbox = TRUE))
stopifnot(grepl('"overview":["region"]', tp, fixed = TRUE))
stopifnot(grepl('"detail":["region"]', tp, fixed = TRUE))
stopifnot(!grepl('"note"', tp, fixed = TRUE))
cat("R GRID UI OK\n")
"#,
        )
        .unwrap();
        if let Ok(status) = std::process::Command::new("Rscript")
            .arg(&r_check)
            .arg(&r_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            assert!(status.success(), "generated R grid UI helpers work");
        }

        let py_check = py_dir.join("check_grid.py");
        fs::write(
            &py_check,
            r#"import json
import sys
from pathlib import Path

try:
    from shiny import ui
except Exception:
    sys.exit(0)

app_dir = Path(sys.argv[1]).resolve()
source = (app_dir / "app.py").read_text(encoding="utf-8").splitlines()
cut = next(i for i, line in enumerate(source) if line.startswith("def server("))
snippet = "\n".join(
    line
    for line in source[:cut]
    if not line.startswith("import dash_python")
)
ns = {"__file__": str(app_dir / "app.py"), "__name__": "grid_test_app"}
exec(compile(snippet, "app.py", "exec"), ns)
meta = json.loads((app_dir / "meta.json").read_text(encoding="utf-8"))
assert meta["grid_mode"] is True
html = str(ns["grid_layout_ui"](meta["layout"]))
assert "data-dash-tabs" in html, html
assert "data-dash-grid-item" in html, html
assert 'data-grid-kind="kpi"' in html, html
assert 'data-grid-kind="markdown"' in html, html
assert 'data-dash-tab-target="overview"' in html, html
assert 'data-dash-tab-target="detail"' in html, html
assert "grid-column: 1 / span 2; grid-row: 1 / span 2" in html, html
assert 'class="card kpi-card"' in html, html
assert 'class="card plot-card"' in html, html
tp = json.dumps(meta["tab_params"])
assert '"overview": ["region"]' in tp, tp
assert '"detail": ["region"]' in tp, tp
assert "note" not in tp, tp
print("PY GRID UI OK")
"#,
        )
        .unwrap();
        if let Ok(status) = std::process::Command::new("python3")
            .arg(&py_check)
            .arg(&py_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            assert!(status.success(), "generated Python grid UI helpers work");
        }

        // Syntax-check the generated apps when the runtimes are available.
        if let Ok(status) = std::process::Command::new("Rscript")
            .arg("-e")
            .arg("parse(file=commandArgs(TRUE)[1])")
            .arg(r_dir.join("app.R"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            assert!(status.success(), "generated app.R parses");
        }
        if let Ok(status) = std::process::Command::new("python3")
            .arg("-c")
            .arg("import ast, sys; ast.parse(open(sys.argv[1], encoding='utf-8').read())")
            .arg(py_dir.join("app.py"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            assert!(status.success(), "generated app.py parses");
        }
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn missing_native_library_is_an_error() {
        let temp = temp_dir("missing");
        let err = generate_shiny_app(
            &Dashboard::default(),
            &ShinyTargetOptions {
                native_library: temp.join("nope"),
                init_sql: None,
                title: None,
            },
            &temp.join("app"),
        )
        .unwrap_err();
        assert!(matches!(err, ShinyError::MissingNativeLibrary(_)));
        let err = generate_shiny_python_app(
            &Dashboard::default(),
            &ShinyPythonTargetOptions {
                native_library: temp.join("nope"),
                init_sql: None,
                title: None,
            },
            &temp.join("py-app"),
        )
        .unwrap_err();
        assert!(matches!(err, ShinyError::MissingNativeLibrary(_)));
        let _ = fs::remove_dir_all(&temp);
    }
}
