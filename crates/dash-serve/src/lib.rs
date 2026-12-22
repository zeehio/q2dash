//! Minimal interactive HTTP runtime for a dashboard.
//!
//! Serves the static HTML renderer with interactive mode enabled and exposes
//! `POST /api/state` for parameter/selection events. The browser script sends
//! an event, the server updates the runtime, re-evaluates the planner/executor
//! (cache and extracts are kept per server session) and the page reloads with
//! the new state.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};

use dash_exec::{ChangeKind, ExecError, Executor};
use dash_ir::Dashboard;
use dash_pred::{Literal, Relation, SelectionValue};
use dash_render::{RenderError, RenderOptions, render_dashboard_with_executor};
use dash_runtime::{Runtime, RuntimeError};
use ggsql::array_util::value_to_string;
use ggsql::reader::Reader;
use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("execution error: {0}")]
    Exec(#[from] ExecError),
    #[error("render error: {0}")]
    Render(#[from] RenderError),
    #[error("invalid event: {0}")]
    InvalidEvent(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("schema validation failed: {0}")]
    Validation(String),
}

/// State-change event accepted by `POST /api/state`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateEvent {
    SetParam {
        name: String,
        value: serde_json::Value,
    },
    SetSelection {
        name: String,
        columns: Vec<String>,
        rows: Vec<Vec<serde_json::Value>>,
    },
    SetSelectionRange {
        name: String,
        dimension: String,
        #[serde(default)]
        min: Option<serde_json::Value>,
        #[serde(default)]
        max: Option<serde_json::Value>,
    },
    ClearSelection {
        name: String,
    },
    ClearSelections,
}

/// A single interactive dashboard session: runtime state + executor (and its
/// session cache/extracts) + render options.
pub struct DashboardApp<R: Reader> {
    runtime: Runtime,
    executor: Executor<R>,
    options: RenderOptions,
}

impl<R: Reader> DashboardApp<R> {
    /// Create an interactive app (interactive script enabled, no debug panel).
    pub fn new(dashboard: Dashboard, reader: R) -> Result<Self, ServeError> {
        Self::with_options(
            dashboard,
            reader,
            RenderOptions {
                debug_plan: false,
                interactive: true,
                client_assets: None,
            },
        )
    }

    pub fn with_options(
        dashboard: Dashboard,
        reader: R,
        options: RenderOptions,
    ) -> Result<Self, ServeError> {
        let report = dash_schema::validate_all(&dashboard, &reader);
        if !report.is_valid() {
            let messages = report
                .errors()
                .map(|diagnostic| format!("{}: {}", diagnostic.path, diagnostic.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ServeError::Validation(messages));
        }
        let dialect = dash_exec::dialect_for_reader(&reader);
        let runtime = Runtime::new(dashboard.clone()).with_dialect(dialect);
        let mut executor = Executor::from_owned(dashboard, reader)?;
        executor.evaluate(&runtime, ChangeKind::Initial)?;
        Ok(Self {
            runtime,
            executor,
            options,
        })
    }

    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub fn executor(&self) -> &Executor<R> {
        &self.executor
    }

    /// Apply a state event and re-evaluate the executor for the affected
    /// change kind. Parameters force a warehouse refresh; selections use the
    /// planner/cache/extract path.
    pub fn apply(&mut self, event: StateEvent) -> Result<(), ServeError> {
        match event {
            StateEvent::SetParam { name, value } => {
                self.runtime.set_param(&name, value)?;
                self.executor
                    .evaluate(&self.runtime, ChangeKind::Parameter)?;
            }
            StateEvent::SetSelection {
                name,
                columns,
                rows,
            } => {
                let rows = rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(Literal::from_json)
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| ServeError::InvalidEvent(err.to_string()))?;
                let relation = Relation::new(columns, rows)
                    .map_err(|err| ServeError::InvalidEvent(err.to_string()))?;
                self.runtime
                    .set_selection(&name, SelectionValue::Tuples(relation))?;
                self.executor
                    .evaluate(&self.runtime, ChangeKind::Selection)?;
            }
            StateEvent::SetSelectionRange {
                name,
                dimension,
                min,
                max,
            } => {
                let to_literal = |value: Option<serde_json::Value>| {
                    value
                        .filter(|value| !value.is_null())
                        .map(|value| Literal::from_json(&value))
                        .transpose()
                        .map_err(|err| ServeError::InvalidEvent(err.to_string()))
                };
                let min = to_literal(min)?;
                let max = to_literal(max)?;
                self.runtime.set_selection(
                    &name,
                    SelectionValue::Range {
                        dimension,
                        min,
                        max,
                    },
                )?;
                self.executor
                    .evaluate(&self.runtime, ChangeKind::Selection)?;
            }
            StateEvent::ClearSelection { name } => {
                self.runtime.clear_selection(&name)?;
                self.executor
                    .evaluate(&self.runtime, ChangeKind::Selection)?;
            }
            StateEvent::ClearSelections => {
                self.runtime.clear_all_selections();
                self.executor
                    .evaluate(&self.runtime, ChangeKind::Selection)?;
            }
        }
        Ok(())
    }

    /// Choices for a `search_select` parameter, executing its `from` query
    /// with `query` escaped as a SQL literal and bounded by the parameter's
    /// `limit` (default 50).
    pub fn choices(&self, param: &str, query: &str) -> Result<Vec<String>, ServeError> {
        let limit = self.runtime.search_choices_limit(param)?;
        let sql = self.runtime.render_search_choices_sql(param, query)?;
        let frame = self.executor.execute_warehouse_sql(&sql)?;
        let mut choices = Vec::new();
        if frame.width() > 0 {
            let column_name = frame.get_column_names()[0].clone();
            let column = frame
                .column(&column_name)
                .map_err(|err| ServeError::Exec(ExecError::Ggsql(err.to_string())))?;
            for row in 0..frame.height().min(limit) {
                choices.push(value_to_string(column, row));
            }
        }
        Ok(choices)
    }

    pub fn render_page(&self) -> Result<String, RenderError> {
        render_dashboard_with_executor(
            self.executor.dashboard(),
            &self.runtime,
            &self.executor,
            &self.options,
        )
    }
}

/// Bind `addr` and serve the app forever (one shared session per process for
/// now).
pub fn serve<R: Reader>(app: DashboardApp<R>, addr: &str) -> Result<(), ServeError> {
    serve_with_assets(app, addr, None)
}

/// Like [`serve`], optionally serving static client assets under `/assets/`.
pub fn serve_with_assets<R: Reader>(
    app: DashboardApp<R>,
    addr: &str,
    assets_dir: Option<PathBuf>,
) -> Result<(), ServeError> {
    let listener = TcpListener::bind(addr)?;
    serve_on_listener_with_assets(app, listener, assets_dir)
}

/// Serve on an existing listener (useful for tests and embedding).
pub fn serve_on_listener<R: Reader>(
    app: DashboardApp<R>,
    listener: TcpListener,
) -> Result<(), ServeError> {
    serve_on_listener_with_assets(app, listener, None)
}

/// Serve on an existing listener with an optional static assets directory
/// exposed at `/assets/...`.
pub fn serve_on_listener_with_assets<R: Reader>(
    mut app: DashboardApp<R>,
    listener: TcpListener,
    assets_dir: Option<PathBuf>,
) -> Result<(), ServeError> {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(err) = handle_connection(&mut app, stream, assets_dir.as_deref()) {
                    eprintln!("q2-dash server connection error: {err}");
                }
            }
            Err(err) => eprintln!("q2-dash server accept error: {err}"),
        }
    }
    Ok(())
}

fn handle_connection<R: Reader>(
    app: &mut DashboardApp<R>,
    mut stream: TcpStream,
    assets_dir: Option<&Path>,
) -> Result<(), ServeError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        if let Some(pos) = find_bytes(&buffer, b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > 128 * 1024 {
            write_response(
                &mut stream,
                400,
                "Bad Request",
                "text/plain",
                "request too large",
            )?;
            return Ok(());
        }
    }

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or_default();
    let target = request_parts.next().unwrap_or("/");
    let (path, query_string) = target.split_once('?').unwrap_or((target, ""));
    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }

    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_end = (body_start + content_length).min(buffer.len());
    let body = &buffer[body_start..body_end];

    if method == "GET"
        && let Some(relative) = path.strip_prefix("/assets/")
    {
        serve_asset(&mut stream, assets_dir, relative)?;
        return Ok(());
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => match app.render_page() {
            Ok(html) => write_response(&mut stream, 200, "OK", "text/html; charset=utf-8", &html)?,
            Err(err) => write_response(
                &mut stream,
                500,
                "Internal Server Error",
                "text/plain; charset=utf-8",
                &err.to_string(),
            )?,
        },
        ("GET", "/api/choices") => {
            let params = parse_query(query_string);
            let param_value = |wanted: &str| {
                params
                    .iter()
                    .find(|(key, _)| key == wanted)
                    .map(|(_, value)| value.as_str())
                    .unwrap_or("")
            };
            let param = param_value("param");
            let query = param_value("q");
            match app.choices(param, query) {
                Ok(choices) => write_response(
                    &mut stream,
                    200,
                    "OK",
                    "application/json; charset=utf-8",
                    &serde_json::json!({ "choices": choices }).to_string(),
                )?,
                Err(
                    ServeError::Runtime(RuntimeError::UnknownParam(_))
                    | ServeError::Runtime(RuntimeError::ParamNotSearchSelect(_))
                    | ServeError::Runtime(RuntimeError::ParamMissingChoices(_)),
                ) => write_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    &format!("parameter {param:?} is not a search_select parameter"),
                )?,
                Err(err) => write_response(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    "text/plain; charset=utf-8",
                    &err.to_string(),
                )?,
            }
        }
        ("POST", "/api/state") => {
            let event: StateEvent = match serde_json::from_slice(body) {
                Ok(event) => event,
                Err(err) => {
                    write_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        "text/plain; charset=utf-8",
                        &format!("invalid state event: {err}"),
                    )?;
                    return Ok(());
                }
            };
            match app.apply(event) {
                Ok(()) => write_response(&mut stream, 204, "No Content", "text/plain", "")?,
                Err(err) => write_response(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    "text/plain; charset=utf-8",
                    &err.to_string(),
                )?,
            }
        }
        _ => write_response(&mut stream, 404, "Not Found", "text/plain", "not found")?,
    }
    Ok(())
}

fn serve_asset(
    stream: &mut TcpStream,
    assets_dir: Option<&Path>,
    relative: &str,
) -> Result<(), ServeError> {
    let Some(base) = assets_dir else {
        write_response(
            stream,
            404,
            "Not Found",
            "text/plain",
            "assets not configured",
        )?;
        return Ok(());
    };
    let safe = !relative.is_empty()
        && !relative.starts_with('/')
        && !relative.contains('\\')
        && relative
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    if !safe {
        write_response(stream, 404, "Not Found", "text/plain", "not found")?;
        return Ok(());
    }
    let path = base.join(relative);
    if !path.is_file() {
        write_response(stream, 404, "Not Found", "text/plain", "not found")?;
        return Ok(());
    }
    let content_type = match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
    {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "ttf" => "font/ttf",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "html" => "text/html; charset=utf-8",
        _ => "application/octet-stream",
    };
    let bytes = std::fs::read(&path)?;
    write_bytes_response(stream, 200, "OK", content_type, &bytes)?;
    Ok(())
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = &raw[index + 1..index + 3];
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    write_bytes_response(stream, status, reason, content_type, body.as_bytes())
}

fn write_bytes_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::thread;

    use dash_q2_adapter::parse_dashboard;
    use dash_semantics::validate;
    use ggsql::reader::SqliteReader;

    use super::*;
    use crate::StateEvent;

    const QMD: &str = r#"---
title: "Retail"
sources:
  local: { reader: "sqlite://:memory:" }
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
    min_chars: 1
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

## Row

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
#| title: "Detail by region"
SELECT region, category, SUM(revenue) AS revenue
FROM {{models.sales}}
GROUP BY region, category
TABULATE region, category, revenue
```

::: {.kpi metric="revenue" title="Revenue"}
:::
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
            .execute_sql("CREATE TABLE genes (gene TEXT)")
            .unwrap();
        reader
            .execute_sql(
                "INSERT INTO genes VALUES ('TP53'),('BRCA1'),('BRCA2'),('EGFR'),('KRAS'),('MYC'),('ALK')",
            )
            .unwrap();
        reader
    }

    fn app() -> DashboardApp<SqliteReader> {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let report = validate(&dashboard);
        assert!(
            report.is_valid(),
            "invalid dashboard: {:#?}",
            report.diagnostics
        );
        DashboardApp::new(dashboard, memory_reader()).unwrap()
    }

    #[test]
    fn interactive_page_has_enabled_inputs_and_client_script() {
        let app = app();
        let html = app.render_page().unwrap();
        assert!(html.contains("data-param=\"region\""), "html: {html}");
        assert!(
            !html.contains("data-param=\"region\" disabled"),
            "input should be enabled: {html}"
        );
        assert!(html.contains("id=\"dash-selections\""), "html: {html}");
        assert!(html.contains("/api/state"), "client script missing: {html}");
        assert!(
            html.contains("data-clear-selections"),
            "clear button missing: {html}"
        );
        assert!(html.contains("$550"), "initial revenue: {html}");
    }

    #[test]
    fn applying_param_and_selection_events_updates_state_and_html() {
        let mut app = app();

        app.apply(StateEvent::SetParam {
            name: "region".into(),
            value: serde_json::json!("South"),
        })
        .unwrap();
        let html = app.render_page().unwrap();
        assert!(
            html.contains("$200"),
            "param South revenue should be 200: {html}"
        );
        assert!(
            html.contains(">75</td>") && html.contains(">125</td>"),
            "South rows: {html}"
        );
        assert!(
            !html.contains(">300</td>"),
            "North row should be filtered: {html}"
        );

        app.apply(StateEvent::SetParam {
            name: "region".into(),
            value: serde_json::json!("all"),
        })
        .unwrap();
        app.apply(StateEvent::SetSelection {
            name: "region_pick".into(),
            columns: vec!["region".into()],
            rows: vec![vec![serde_json::json!("South")]],
        })
        .unwrap();
        let html = app.render_page().unwrap();
        assert!(
            html.contains("$200"),
            "selection South revenue should be 200: {html}"
        );
        assert!(
            html.contains(">75</td>") && html.contains(">125</td>"),
            "South rows: {html}"
        );
        assert!(
            !html.contains(">300</td>"),
            "North row should be filtered by selection: {html}"
        );
        assert_eq!(
            app.executor().placements()["sales"],
            dash_exec::Placement::Browser
        );

        app.apply(StateEvent::ClearSelections).unwrap();
        let html = app.render_page().unwrap();
        assert!(html.contains("$550"), "cleared selection total: {html}");
        assert!(
            html.contains(">300</td>"),
            "cleared selection should show North rows: {html}"
        );
    }

    #[test]
    fn range_selection_event_filters_with_between() {
        let mut app = app();
        app.apply(StateEvent::SetSelectionRange {
            name: "region_pick".into(),
            dimension: "week".into(),
            min: Some(serde_json::json!("2026-01-12")),
            max: Some(serde_json::json!("2026-01-12")),
        })
        .unwrap();
        let html = app.render_page().unwrap();
        assert!(
            html.contains("$275"),
            "week 2026-01-12 revenue should be 275: {html}"
        );
        assert!(!html.contains("$550"), "total should be filtered: {html}");
        assert!(
            html.contains("BETWEEN") || html.contains("region_pick"),
            "selection active"
        );
        assert!(
            html.contains("\"kind\":\"range\""),
            "range state embedded: {html}"
        );
        app.apply(StateEvent::ClearSelection {
            name: "region_pick".into(),
        })
        .unwrap();
        assert!(app.render_page().unwrap().contains("$550"));
    }

    #[test]
    fn search_select_choices_are_queried_and_bounded() {
        let app = app();
        let html = app.render_page().unwrap();
        assert!(html.contains("data-combobox"), "combobox markup: {html}");
        assert!(html.contains("data-search-input"), "search input: {html}");
        assert!(html.contains("role=\"combobox\""), "combobox role: {html}");
        assert!(html.contains("value=\"TP53\""), "current value: {html}");
        assert!(
            !html.contains("<option value=\"TP53\""),
            "no full select options"
        );

        let choices = app.choices("gene", "BR").unwrap();
        assert_eq!(choices, vec!["BRCA1", "BRCA2"]);
        // Limit from the parameter (5) is enforced even when the query matches more.
        let choices = app.choices("gene", "").unwrap();
        assert_eq!(choices.len(), 5, "choices: {choices:?}");
        // Quotes in the search text are escaped by the active dialect.
        let choices = app.choices("gene", "' OR 1=1 --").unwrap();
        assert!(choices.is_empty(), "choices: {choices:?}");
        assert!(matches!(
            app.choices("region", "x"),
            Err(ServeError::Runtime(RuntimeError::ParamNotSearchSelect(_)))
        ));
        assert!(matches!(
            app.choices("missing", "x"),
            Err(ServeError::Runtime(RuntimeError::UnknownParam(_)))
        ));
    }

    #[test]
    fn http_choices_endpoint_returns_json_and_validates_param() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let app = app();
        thread::spawn(move || {
            let _ = serve_on_listener(app, listener);
        });
        let response = http_request(
            addr,
            "GET /api/choices?param=gene&q=BR HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "choices response: {response}"
        );
        assert!(
            response.contains("application/json"),
            "content type: {response}"
        );
        assert!(
            response.contains("\"choices\":[\"BRCA1\",\"BRCA2\"]"),
            "choices body: {response}"
        );
        let bad = http_request(
            addr,
            "GET /api/choices?param=region&q=No HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            bad.starts_with("HTTP/1.1 400 Bad Request"),
            "bad param: {bad}"
        );
    }

    #[test]
    fn invalid_dashboard_schema_is_rejected_at_app_start() {
        let mut dashboard = parse_dashboard(QMD).expect("qmd parses");
        dashboard.frontmatter.models.get_mut("sales").unwrap().sql =
            "SELECT no_such_column FROM fct_orders".into();
        let err = match DashboardApp::new(dashboard, memory_reader()) {
            Ok(_) => panic!("invalid schema should fail"),
            Err(err) => err,
        };
        assert!(
            matches!(err, ServeError::Validation(_)),
            "unexpected: {err}"
        );
        assert!(err.to_string().contains("no_such_column"), "error: {err}");
    }

    #[test]
    fn invalid_selection_rows_are_rejected() {
        let mut app = app();
        let err = app
            .apply(StateEvent::SetSelection {
                name: "region_pick".into(),
                columns: vec![],
                rows: vec![vec![serde_json::json!("South")]],
            })
            .unwrap_err();
        assert!(
            matches!(err, ServeError::InvalidEvent(_)),
            "unexpected: {err}"
        );
    }

    fn http_request(addr: std::net::SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    #[test]
    fn http_server_serves_static_client_assets_safely() {
        let assets = std::env::temp_dir().join(format!(
            "q2-dash-assets-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&assets);
        std::fs::create_dir_all(assets.join("ggsql-wasm")).unwrap();
        std::fs::write(assets.join("dash-client.mjs"), "export const ok = 1;\n").unwrap();
        std::fs::write(assets.join("ggsql-wasm/ggsql.js"), "export default 1;\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let app = app();
        let assets_for_thread = assets.clone();
        thread::spawn(move || {
            let _ = serve_on_listener_with_assets(app, listener, Some(assets_for_thread));
        });

        let js = http_request(
            addr,
            "GET /assets/dash-client.mjs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(js.starts_with("HTTP/1.1 200 OK"), "js response: {js}");
        assert!(js.contains("text/javascript"), "js content type: {js}");
        assert!(js.contains("export const ok = 1"), "js body: {js}");

        let nested = http_request(
            addr,
            "GET /assets/ggsql-wasm/ggsql.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            nested.starts_with("HTTP/1.1 200 OK"),
            "nested response: {nested}"
        );

        let traversal = http_request(
            addr,
            "GET /assets/../secret.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            traversal.starts_with("HTTP/1.1 404 Not Found"),
            "traversal: {traversal}"
        );

        let missing = http_request(
            addr,
            "GET /assets/missing.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            missing.starts_with("HTTP/1.1 404 Not Found"),
            "missing: {missing}"
        );

        let _ = std::fs::remove_dir_all(&assets);
    }

    #[test]
    fn http_server_serves_page_and_accepts_state_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let app = app();
        thread::spawn(move || {
            let _ = serve_on_listener(app, listener);
        });

        let page = http_request(
            addr,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(page.starts_with("HTTP/1.1 200 OK"), "page: {page}");
        assert!(page.contains("<!DOCTYPE html>"), "page: {page}");
        assert!(page.contains("$550"), "page: {page}");

        let body = r#"{"type":"set_param","name":"region","value":"South"}"#;
        let request = format!(
            "POST /api/state HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let response = http_request(addr, &request);
        assert!(
            response.starts_with("HTTP/1.1 204 No Content"),
            "response: {response}"
        );

        let page_after = http_request(
            addr,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(page_after.contains("$200"), "updated page: {page_after}");
        assert!(
            page_after.contains(">75</td>"),
            "updated page: {page_after}"
        );

        let bad_body = r#"{"type":"nope"}"#;
        let bad_request = format!(
            "POST /api/state HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            bad_body.len(),
            bad_body
        );
        let bad_response = http_request(addr, &bad_request);
        assert!(
            bad_response.starts_with("HTTP/1.1 400 Bad Request"),
            "bad: {bad_response}"
        );
    }
}
