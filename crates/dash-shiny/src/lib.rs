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
    #[error("worker binary does not exist: {0}")]
    MissingWorker(PathBuf),
}

pub struct ShinyTargetOptions {
    /// Path to the compiled `dash-shiny-worker` binary (copied into the app).
    pub worker_binary: PathBuf,
    /// Optional SQL file executed against the SQLite reader at worker startup.
    pub init_sql: Option<PathBuf>,
    /// Override the document title.
    pub title: Option<String>,
}

/// Generate a self-contained Shiny app directory for `dashboard`.
pub fn generate_shiny_app(
    dashboard: &Dashboard,
    options: &ShinyTargetOptions,
    app_dir: &Path,
) -> Result<PathBuf, ShinyError> {
    if !options.worker_binary.is_file() {
        return Err(ShinyError::MissingWorker(options.worker_binary.clone()));
    }
    fs::create_dir_all(app_dir.join("www"))?;

    fs::write(
        app_dir.join("dashboard.json"),
        serde_json::to_string_pretty(dashboard)?,
    )?;

    let worker_dst = app_dir.join("dash-shiny-worker");
    fs::copy(&options.worker_binary, &worker_dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&worker_dst)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&worker_dst, permissions)?;
    }

    if let Some(init_sql) = &options.init_sql {
        fs::copy(init_sql, app_dir.join("init.sql"))?;
    }

    fs::write(app_dir.join("www/dash.css"), dashboard_css())?;
    let selections =
        serde_json::to_string(&dashboard.frontmatter.selections)?.replace('<', "\\u003c");
    let selection_js = SELECTION_JS.replace("__SELECTIONS__", &selections);
    fs::write(app_dir.join("www/dash-selection.js"), selection_js)?;

    let title = options
        .title
        .clone()
        .or_else(|| dashboard.frontmatter.title.clone())
        .unwrap_or_else(|| "Dashboard".to_string());
    let app_r = APP_R.replace("__TITLE__", &r_string_escape(&title));
    fs::write(app_dir.join("app.R"), app_r)?;
    Ok(app_dir.join("app.R"))
}

/// Extract metadata for the Shiny UI (params with resolved choices, plus
/// selection declarations) from a worker session.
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
            // `search_select` queries contain {{search.q}}/{{search.limit}};
            // render them with an empty query for the initial Shiny choices.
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

const APP_R: &str = r#"library(shiny)
library(jsonlite)
library(processx)

app_title <- "__TITLE__"
worker_bin <- normalizePath(file.path(getwd(), "dash-shiny-worker"), mustWork = FALSE)
dashboard_json <- normalizePath(file.path(getwd(), "dashboard.json"), mustWork = TRUE)
init_sql <- file.path(getwd(), "init.sql")
worker_args <- c("--dashboard", dashboard_json)
if (file.exists(init_sql)) {
  worker_args <- c(worker_args, "--init-sql", normalizePath(init_sql))
}

`%||%` <- function(a, b) if (is.null(a) || length(a) == 0) b else a

start_worker <- function() {
  processx::process$new(worker_bin, worker_args, stdin = "|", stdout = "|", stderr = "|")
}

send_request <- function(proc, request) {
  line <- jsonlite::toJSON(request, auto_unbox = TRUE, null = "null")
  proc$write_input(paste0(line, "\n"))
  deadline <- Sys.time() + 30
  repeat {
    proc$poll_io(100)
    lines <- proc$read_output_lines()
    if (length(lines) > 0) {
      return(jsonlite::fromJSON(lines[[1]], simplifyVector = FALSE))
    }
    if (!proc$is_alive()) {
      stop(paste("dash-shiny worker exited:", paste(proc$read_error_lines(), collapse = "\n")))
    }
    if (Sys.time() > deadline) stop("dash-shiny worker timed out")
  }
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
    search_select = textInput(id, label, value = as.character(default %||% "")),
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

ui <- fluidPage(
  tags$head(
    tags$link(rel = "stylesheet", type = "text/css", href = "dash.css"),
    tags$script(src = "dash-selection.js")
  ),
  titlePanel(app_title),
  sidebarLayout(
    sidebarPanel(
      uiOutput("param_controls"),
      actionButton("clear_selections", "Clear selections")
    ),
    mainPanel(uiOutput("dashboard_content"), width = 9)
  )
)

server <- function(input, output, session) {
  proc <- start_worker()
  session$onSessionEnded(function() {
    if (proc$is_alive()) proc$kill()
  })
  meta <- send_request(proc, list(op = "metadata"))
  if (!isTRUE(meta$ok)) stop(meta$error)

  html_state <- reactiveVal(NULL)
  state_version <- reactiveVal(0)
  refresh <- function() {
    res <- send_request(proc, list(op = "render"))
    if (!isTRUE(res$ok)) stop(res$error)
    html_state(res$html)
    state_version(state_version() + 1)
  }
  refresh()

  output$param_controls <- renderUI({
    tagList(lapply(names(meta$params), function(name) {
      build_control(name, meta$params[[name]])
    }))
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
        res <- send_request(proc, list(
          op = "event",
          event = list(type = "set_param", name = name, value = value)
        ))
        if (!isTRUE(res$ok)) showNotification(res$error, type = "error")
        refresh()
      }, ignoreInit = TRUE, ignoreNULL = FALSE)
    })
  }

  observeEvent(input$clear_selections, {
    res <- send_request(proc, list(
      op = "event",
      event = list(type = "clear_selections")
    ))
    if (!isTRUE(res$ok)) showNotification(res$error, type = "error")
    refresh()
  })

  observeEvent(input$selection_event, {
    ev <- input$selection_event
    if (is.null(ev) || is.null(ev$name)) return()
    event <- if (identical(ev$type, "set_selection_range")) {
      list(
        type = "set_selection_range",
        name = ev$name,
        dimension = ev$dimension,
        min = ev$min,
        max = ev$max
      )
    } else {
      columns <- as.list(as.character(unlist(ev$columns)))
      rows <- lapply(ev$rows, function(row) as.list(as.character(unlist(row))))
      list(type = "set_selection", name = ev$name, columns = columns, rows = rows)
    }
    res <- send_request(proc, list(op = "event", event = event))
    if (!isTRUE(res$ok)) showNotification(res$error, type = "error")
    refresh()
  })

  output$dashboard_content <- renderUI({
    state_version()
    req(html_state())
    HTML(html_state())
  })
}

shinyApp(ui, server)
"#;

const SELECTION_JS: &str = r#"const dashSelections = __SELECTIONS__;
function dashPlotData() {
  const element = document.getElementById("dash-plot-data");
  if (!element) return {};
  try { return JSON.parse(element.textContent || "{}"); } catch (_) { return {}; }
}
function dashSendSelection(payload) {
  payload.nonce = Date.now();
  Shiny.setInputValue("selection_event", payload, { priority: "event" });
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
    dashSendSelection({
      name: name,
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
document.addEventListener("click", function (event) {
  const target = event.target;
  if (!target || !target.closest) return;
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
      dashSendSelection({ name: name, columns: [column], rows: [[value]] });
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
    fn generates_shiny_app_files_and_copies_worker() {
        let temp = temp_dir("gen");
        let worker = temp.join("fake-worker");
        fs::write(&worker, "#!/bin/sh\nexit 0\n").unwrap();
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
                worker_binary: worker,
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
        assert!(app_source.contains("renderUI"));
        assert!(app_dir.join("dashboard.json").is_file());
        assert!(app_dir.join("init.sql").is_file());
        assert!(app_dir.join("dash-shiny-worker").is_file());
        assert_eq!(
            fs::read_to_string(app_dir.join("www/dash.css")).unwrap(),
            dashboard_css()
        );
        let selection_js = fs::read_to_string(app_dir.join("www/dash-selection.js")).unwrap();
        assert!(selection_js.contains("Shiny.setInputValue"));
        assert!(selection_js.contains("dashSelections"));
        assert!(selection_js.contains("data-dash-mark"));
        assert!(selection_js.contains("dash_plot_data") || selection_js.contains("dashPlotData"));
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn missing_worker_is_an_error() {
        let temp = temp_dir("missing");
        let err = generate_shiny_app(
            &Dashboard::default(),
            &ShinyTargetOptions {
                worker_binary: temp.join("nope"),
                init_sql: None,
                title: None,
            },
            &temp.join("app"),
        )
        .unwrap_err();
        assert!(matches!(err, ShinyError::MissingWorker(_)));
        let _ = fs::remove_dir_all(&temp);
    }
}
