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
    fs::create_dir_all(app_dir.join("www"))?;
    fs::write(
        app_dir.join("dashboard.json"),
        serde_json::to_string_pretty(dashboard)?,
    )?;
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
    let selections =
        serde_json::to_string(&dashboard.frontmatter.selections)?.replace('<', "\\u003c");
    let selection_js = SELECTION_JS.replace("__SELECTIONS__", &selections);
    fs::write(app_dir.join("www/dash-selection.js"), selection_js)?;
    fs::write(app_dir.join("www/dash-search-select.js"), SEARCH_SELECT_JS)?;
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

dash_ok <- function(res, context = "q2-dash native call") {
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
node_ui <- function(node, in_card = FALSE) {
  kind <- node$kind %||% ""
  if (identical(kind, "section")) {
    classes <- unlist(node$classes %||% list())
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
    classes <- c("group", unlist(node$classes %||% list()))
    return(div(class = paste(classes, collapse = " "), layout_ui(node$children %||% list(), in_card)))
  }
  if (kind %in% c("plot", "table", "metric")) {
    output <- uiOutput(node$output_id)
    if (isTRUE(in_card)) return(output)
    card_class <- switch(kind, plot = "card plot-card", table = "card table-card", metric = "card kpi-card")
    return(div(class = card_class, output))
  }
  if (identical(kind, "text")) return(div(class = "card text-card", tags$p(node$text %||% "")))
  if (identical(kind, "code")) return(div(class = "card", tags$pre(tags$code(class = paste0("language-", node$language %||% ""), node$code %||% ""))))
  NULL
}

layout_ui <- function(nodes, in_card = FALSE) {
  tagList(lapply(nodes, function(node) node_ui(node, in_card)))
}

ui <- fluidPage(
  tags$head(
    tags$link(rel = "stylesheet", type = "text/css", href = "dash.css"),
    tags$script(src = "dash-selection.js"),
    tags$script(src = "dash-search-select.js")
  ),
  titlePanel(app_title),
  sidebarLayout(
    sidebarPanel(
      uiOutput("param_controls"),
      uiOutput("selection_chips"),
      actionButton("clear_selections", "Clear selections")
    ),
    mainPanel(uiOutput("dashboard_content"), width = 9)
  )
)

server <- function(input, output, session) {
  creds <- viewer_credentials(session)
  creds_json <- if (length(creds) == 0) "{}" else toJSON(creds, auto_unbox = TRUE)
  created <- dash_ok(dash_call("wrap__dash_create", dashboard_json, init_sql, creds_json), "create")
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
      build_control(name, meta$params[[name]])
    }))
  })

  output$dashboard_content <- renderUI({
    layout_ui(meta$layout)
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

const APP_PY: &str = r#"import json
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
        raise RuntimeError(response.get("error", "q2-dash native call failed"))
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


def layout_ui(nodes, in_card=False):
    children = [
        child
        for child in (node_ui(node, in_card) for node in (nodes or []))
        if child is not None
    ]
    return ui.TagList(*children)


def node_ui(node, in_card=False):
    kind = node.get("kind") or ""
    if kind == "section":
        classes = node.get("classes") or []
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
            attrs = node.get("attrs") or {}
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
        classes = " ".join(
            ["group"] + [str(value) for value in (node.get("classes") or [])]
        )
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
    ),
    ui.tags.h1(TITLE),
    ui.layout_sidebar(
        ui.sidebar(
            ui.output_ui("param_controls"),
            ui.output_ui("selection_chips"),
            ui.input_action_button("clear_selections", "Clear selections"),
        ),
        ui.output_ui("dashboard_content"),
    ),
)


def server(input, output, session):
    creds = viewer_credentials(session)
    created = dash_call(native.dash_create, DASHBOARD_JSON, INIT_SQL, json.dumps(creds))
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
            build_control(name, meta["params"][name]) for name in meta["params"]
        ]
        return ui.div(*controls)

    output(id="param_controls")(render.ui(render_param_controls))

    def render_dashboard_content():
        return layout_ui(meta["layout"])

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

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "q2-dash-shiny-{label}-{}-{:?}",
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
        assert!(source.contains("\"selection_\" + name"));
        assert!(source.contains("app = App(app_ui, server)"));
        assert!(app_dir.join("dash_python.so").is_file());
        assert!(app_dir.join("dashboard.json").is_file());
        assert_eq!(
            fs::read_to_string(app_dir.join("www/dash.css")).unwrap(),
            dashboard_css()
        );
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
