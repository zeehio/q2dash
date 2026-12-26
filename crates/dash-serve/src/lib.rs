//! Minimal interactive HTTP runtime for a dashboard.
//!
//! Serves the static HTML renderer with interactive mode enabled and exposes
//! `POST /api/state` for parameter/selection events. The browser script sends
//! an event, the server updates the runtime, re-evaluates the planner/executor
//! (cache and extracts are kept per server session) and the page reloads with
//! the new state.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use dash_exec::{CancelToken, ChangeKind, ExecError, Executor};
use dash_ir::{ComponentAction, Dashboard, ExportFormat, ParamSetMode};
use dash_pred::{Literal, Relation, SelectionValue};
use dash_render::{
    ExportArtifact, ExportError, RenderError, RenderOptions, render_dashboard_with_executor,
};
use dash_runtime::{Runtime, RuntimeError};
use ggsql::array_util::value_to_string;
use ggsql::reader::{DialectRef, Reader, SqlDialect};
use serde::Deserialize;

mod preview;
pub use preview::{
    PreviewConfig, PreviewEvent, PreviewHandle, PreviewServer, PreviewStatus, serve_preview,
};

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
    #[error("request cancelled")]
    Cancelled,
}

/// State-change event accepted by `POST /api/state`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateEvent {
    SetParam {
        name: String,
        value: serde_json::Value,
        #[serde(default)]
        mode: Option<ParamSetMode>,
    },
    ResetParams,
    Action {
        action: ComponentAction,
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

/// User-chosen parameters and selections captured from a [`DashboardApp`].
#[derive(Debug, Clone, Default)]
pub struct AppStateSnapshot {
    pub params: BTreeMap<String, serde_json::Value>,
    pub selections: BTreeMap<String, dash_pred::SelectionValue>,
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
                brand: None,
                base_dir: None,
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
        Self::from_validated_parts(dashboard, reader, options)
    }

    /// Build a session app from a dashboard/reader that was already validated
    /// by an earlier session (avoids repeating schema probes per session).
    fn from_validated_parts(
        dashboard: Dashboard,
        reader: R,
        options: RenderOptions,
    ) -> Result<Self, ServeError> {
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

    /// Render options used by this session (including its `base_dir`).
    pub fn render_options(&self) -> &RenderOptions {
        &self.options
    }

    /// Snapshot the user-chosen state (parameters and selections) so a live
    /// preview can carry it across a rebuild.
    pub fn state_snapshot(&self) -> AppStateSnapshot {
        AppStateSnapshot {
            params: self.runtime.params().clone(),
            selections: self.runtime.selections().clone(),
        }
    }

    /// Re-apply a snapshot from an earlier build. Parameters or selections
    /// that no longer exist (or no longer accept the old value) are skipped.
    pub fn restore_state(&mut self, snapshot: &AppStateSnapshot) -> Result<(), ServeError> {
        for (name, value) in &snapshot.params {
            let _ = self.runtime.set_param(name, value.clone());
        }
        for (name, value) in &snapshot.selections {
            let _ = self.runtime.set_selection(name, value.clone());
        }
        match self.executor.evaluate(&self.runtime, ChangeKind::Initial) {
            Ok(_) => Ok(()),
            Err(ExecError::Cancelled) => Err(ServeError::Cancelled),
            Err(err) => Err(ServeError::Exec(err)),
        }
    }

    pub fn executor(&self) -> &Executor<R> {
        &self.executor
    }

    /// Apply a state event and re-evaluate the executor for the affected
    /// change kind.
    pub fn apply(&mut self, event: StateEvent) -> Result<(), ServeError> {
        let token = CancelToken::new();
        self.apply_cancellable(event, &token)
    }

    /// Like [`apply`](Self::apply), but stops between executor steps when
    /// `cancel` is set. Used to supersede stale rapid-interaction requests.
    pub fn apply_cancellable(
        &mut self,
        event: StateEvent,
        cancel: &CancelToken,
    ) -> Result<(), ServeError> {
        let change = match event {
            StateEvent::SetParam { name, value, mode } => {
                self.runtime.set_param_with_mode(
                    &name,
                    value,
                    mode.unwrap_or(ParamSetMode::Replace),
                )?;
                ChangeKind::Parameter
            }
            StateEvent::ResetParams => {
                self.runtime.reset_params();
                ChangeKind::Parameter
            }
            StateEvent::Action { action } => {
                self.runtime.apply_action(&action)?;
                match action.kind {
                    dash_ir::ActionType::ResetSelections => ChangeKind::Selection,
                    dash_ir::ActionType::ResetParams | dash_ir::ActionType::SetParam => {
                        ChangeKind::Parameter
                    }
                    dash_ir::ActionType::SwitchTab | dash_ir::ActionType::OpenUrl => {
                        return Ok(());
                    }
                }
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
                ChangeKind::Selection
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
                ChangeKind::Selection
            }
            StateEvent::ClearSelection { name } => {
                self.runtime.clear_selection(&name)?;
                ChangeKind::Selection
            }
            StateEvent::ClearSelections => {
                self.runtime.clear_all_selections();
                ChangeKind::Selection
            }
        };
        match self
            .executor
            .evaluate_cancellable(&self.runtime, change, cancel)
        {
            Ok(_) => Ok(()),
            Err(ExecError::Cancelled) => Err(ServeError::Cancelled),
            Err(err) => Err(ServeError::Exec(err)),
        }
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

    /// Export one component in the current session state.
    pub fn export_component(
        &self,
        component_id: &str,
        format: ExportFormat,
    ) -> Result<ExportArtifact, ExportError> {
        dash_render::export_component(
            self.executor.dashboard(),
            &self.runtime,
            &self.executor,
            component_id,
            format,
        )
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

/// Reader shared by all sessions behind a mutex; each session keeps its own
/// runtime state, session cache and extracts.
struct SharedReader<R> {
    inner: Arc<Mutex<R>>,
    dialect: DialectRef,
}

impl<R> Clone for SharedReader<R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            dialect: self.dialect,
        }
    }
}

impl<R: Reader> SharedReader<R> {
    fn new(reader: R) -> Self {
        let dialect = dash_exec::dialect_for_reader(&reader).as_ggsql();
        Self {
            inner: Arc::new(Mutex::new(reader)),
            dialect,
        }
    }
}

impl<R: Reader> Reader for SharedReader<R> {
    fn execute_sql(&self, sql: &str) -> ggsql::Result<ggsql::DataFrame> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .execute_sql(sql)
    }

    fn execute_sql_cached(&self, sql: &str) -> ggsql::Result<ggsql::DataFrame> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .execute_sql_cached(sql)
    }

    fn register(&self, name: &str, df: ggsql::DataFrame, replace: bool) -> ggsql::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .register(name, df, replace)
    }

    fn unregister(&self, name: &str) -> ggsql::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .unregister(name)
    }

    fn execute(&self, query: &str) -> ggsql::Result<ggsql::reader::ResolvedSpec> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .execute(query)
    }

    fn dialect(&self) -> &dyn SqlDialect {
        self.dialect
    }

    fn materialize_table(
        &self,
        name: &str,
        column_aliases: &[String],
        body_sql: &str,
    ) -> ggsql::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .materialize_table(name, column_aliases, body_sql)
    }

    fn caches_sources(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .caches_sources()
    }

    fn clear_cache(&self) -> ggsql::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear_cache()
    }
}

struct SessionEntry<R: Reader> {
    app: Mutex<DashboardApp<SharedReader<R>>>,
    cancel: Mutex<Option<CancelToken>>,
}

struct ServerState<R: Reader> {
    dashboard: Dashboard,
    options: RenderOptions,
    reader: SharedReader<R>,
    sessions: Mutex<BTreeMap<String, Arc<SessionEntry<R>>>>,
    counter: AtomicU64,
    max_sessions: usize,
}

impl<R: Reader + Send> ServerState<R> {
    fn new(app: DashboardApp<R>) -> Result<Self, ServeError> {
        let DashboardApp {
            runtime,
            executor,
            options,
        } = app;
        let dashboard = executor.dashboard().clone();
        let reader = SharedReader::new(executor.into_warehouse());
        drop(runtime);
        let max_sessions = std::env::var("DASH_MAX_SESSIONS")
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|limit| *limit > 0)
            .unwrap_or(64);
        Ok(Self {
            dashboard,
            options,
            reader,
            sessions: Mutex::new(BTreeMap::new()),
            counter: AtomicU64::new(0),
            max_sessions,
        })
    }

    fn session(&self, id: &str) -> Option<Arc<SessionEntry<R>>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned()
    }

    fn create_session(&self) -> Result<(String, Arc<SessionEntry<R>>), ServeError> {
        let sequence = self.counter.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let id = format!("{now:032x}{sequence:08x}");
        let app = DashboardApp::from_validated_parts(
            self.dashboard.clone(),
            self.reader.clone(),
            self.options.clone(),
        )?;
        let entry = Arc::new(SessionEntry {
            app: Mutex::new(app),
            cancel: Mutex::new(None),
        });
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while sessions.len() >= self.max_sessions {
            let Some(oldest) = sessions.keys().next().cloned() else {
                break;
            };
            sessions.remove(&oldest);
        }
        sessions.insert(id.clone(), entry.clone());
        Ok((id, entry))
    }

    fn resolve_or_create(
        &self,
        cookie: Option<&str>,
    ) -> Result<(String, Arc<SessionEntry<R>>, bool), ServeError> {
        if let Some(id) = cookie
            && let Some(entry) = self.session(id)
        {
            return Ok((id.to_string(), entry, false));
        }
        let (id, entry) = self.create_session()?;
        Ok((id, entry, true))
    }
}

fn session_cookie(cookie_header: Option<&str>) -> Option<String> {
    cookie_header.and_then(|header| {
        header.split(';').find_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            (name.trim() == "dash_session").then(|| value.trim().to_string())
        })
    })
}

fn set_cookie_header(id: &str, created: bool) -> String {
    if created {
        format!("Set-Cookie: dash_session={id}; Path=/; HttpOnly; SameSite=Lax\r\n")
    } else {
        String::new()
    }
}

/// Bind `addr` and serve the app with an independent session per browser
/// cookie (`dash_session`). Each session owns its runtime parameters,
/// selections, planner placements, cache and extracts while sharing the
/// underlying reader connection.
pub fn serve<R: Reader + Send + 'static>(
    app: DashboardApp<R>,
    addr: &str,
) -> Result<(), ServeError> {
    serve_with_assets(app, addr, None)
}

/// Like [`serve`], optionally serving static client assets under `/assets/`.
pub fn serve_with_assets<R: Reader + Send + 'static>(
    app: DashboardApp<R>,
    addr: &str,
    assets_dir: Option<PathBuf>,
) -> Result<(), ServeError> {
    let listener = TcpListener::bind(addr)?;
    serve_on_listener_with_assets(app, listener, assets_dir)
}

/// Serve on an existing listener (useful for tests and embedding).
pub fn serve_on_listener<R: Reader + Send + 'static>(
    app: DashboardApp<R>,
    listener: TcpListener,
) -> Result<(), ServeError> {
    serve_on_listener_with_assets(app, listener, None)
}

/// Serve on an existing listener with an optional static assets directory
/// exposed at `/assets/...`. Connections are handled concurrently; requests
/// for the same session are serialized by that session's mutex.
pub fn serve_on_listener_with_assets<R: Reader + Send + 'static>(
    app: DashboardApp<R>,
    listener: TcpListener,
    assets_dir: Option<PathBuf>,
) -> Result<(), ServeError> {
    let state = Arc::new(ServerState::new(app)?);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state = state.clone();
                let assets_dir = assets_dir.clone();
                std::thread::spawn(move || {
                    if let Err(err) = handle_connection(&state, stream, assets_dir.as_deref()) {
                        eprintln!("q2dash server connection error: {err}");
                    }
                });
            }
            Err(err) => eprintln!("q2dash server accept error: {err}"),
        }
    }
    Ok(())
}

fn handle_connection<R: Reader + Send>(
    state: &ServerState<R>,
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
    let mut cookie_header: Option<String> = None;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if key.eq_ignore_ascii_case("cookie") {
                cookie_header = Some(value.trim().to_string());
            }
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

    let cookie_id = session_cookie(cookie_header.as_deref());
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let (id, entry, created) = match state.resolve_or_create(cookie_id.as_deref()) {
                Ok(value) => value,
                Err(err) => {
                    write_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        "text/plain; charset=utf-8",
                        &err.to_string(),
                    )?;
                    return Ok(());
                }
            };
            let headers = set_cookie_header(&id, created);
            let app = entry
                .app
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match app.render_page() {
                Ok(html) => write_bytes_response_with_headers(
                    &mut stream,
                    200,
                    "OK",
                    "text/html; charset=utf-8",
                    html.as_bytes(),
                    &headers,
                )?,
                Err(err) => write_bytes_response_with_headers(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    "text/plain; charset=utf-8",
                    err.to_string().as_bytes(),
                    &headers,
                )?,
            }
        }
        ("GET", "/api/choices") => {
            let (id, entry, created) = match state.resolve_or_create(cookie_id.as_deref()) {
                Ok(value) => value,
                Err(err) => {
                    write_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        "text/plain; charset=utf-8",
                        &err.to_string(),
                    )?;
                    return Ok(());
                }
            };
            let headers = set_cookie_header(&id, created);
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
            let app = entry
                .app
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match app.choices(param, query) {
                Ok(choices) => write_bytes_response_with_headers(
                    &mut stream,
                    200,
                    "OK",
                    "application/json; charset=utf-8",
                    serde_json::json!({ "choices": choices })
                        .to_string()
                        .as_bytes(),
                    &headers,
                )?,
                Err(
                    ServeError::Runtime(RuntimeError::UnknownParam(_))
                    | ServeError::Runtime(RuntimeError::ParamNotSearchSelect(_))
                    | ServeError::Runtime(RuntimeError::ParamMissingChoices(_)),
                ) => write_bytes_response_with_headers(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    format!("parameter {param:?} is not a search_select parameter").as_bytes(),
                    &headers,
                )?,
                Err(err) => write_bytes_response_with_headers(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    "text/plain; charset=utf-8",
                    err.to_string().as_bytes(),
                    &headers,
                )?,
            }
        }
        ("GET", "/api/export") => {
            let Some(session_id) = cookie_id.as_deref() else {
                write_response(
                    &mut stream,
                    404,
                    "Not Found",
                    "text/plain; charset=utf-8",
                    "no active dashboard session; reload the dashboard",
                )?;
                return Ok(());
            };
            let Some(entry) = state.session(session_id) else {
                write_response(
                    &mut stream,
                    404,
                    "Not Found",
                    "text/plain; charset=utf-8",
                    "dashboard session not found; reload the dashboard",
                )?;
                return Ok(());
            };
            let params = parse_query(query_string);
            let param_value = |wanted: &str| {
                params
                    .iter()
                    .find(|(key, _)| key == wanted)
                    .map(|(_, value)| value.as_str())
                    .unwrap_or("")
            };
            let component = param_value("component");
            let raw_format = param_value("format");
            let Some(format) = ExportFormat::parse_id(raw_format) else {
                write_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    &format!("unknown export format {raw_format:?}"),
                )?;
                return Ok(());
            };
            let app = entry
                .app
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match app.export_component(component, format) {
                Ok(artifact) => {
                    let headers = format!(
                        "Content-Disposition: attachment; filename=\"{}\"\r\nCache-Control: no-store\r\n",
                        artifact.filename
                    );
                    write_bytes_response_with_headers(
                        &mut stream,
                        200,
                        "OK",
                        artifact.content_type,
                        &artifact.bytes,
                        &headers,
                    )?;
                }
                Err(err) => {
                    let (status, reason) = match &err {
                        ExportError::UnknownComponent(_)
                        | ExportError::Disabled(_)
                        | ExportError::UnsupportedFormat { .. }
                        | ExportError::FormatDisabled { .. }
                        | ExportError::PngInBrowser => (400, "Bad Request"),
                        ExportError::TooManyRows { .. } => (413, "Payload Too Large"),
                        _ => (500, "Internal Server Error"),
                    };
                    write_response(
                        &mut stream,
                        status,
                        reason,
                        "text/plain; charset=utf-8",
                        &err.to_string(),
                    )?;
                }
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
            let (id, entry, created) = match state.resolve_or_create(cookie_id.as_deref()) {
                Ok(value) => value,
                Err(err) => {
                    write_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        "text/plain; charset=utf-8",
                        &err.to_string(),
                    )?;
                    return Ok(());
                }
            };
            let headers = set_cookie_header(&id, created);
            let token = CancelToken::new();
            if let Ok(mut current) = entry.cancel.lock() {
                if let Some(previous) = current.take() {
                    previous.cancel();
                }
                *current = Some(token.clone());
            }
            let mut app = entry
                .app
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if token.is_cancelled() {
                write_bytes_response_with_headers(
                    &mut stream,
                    204,
                    "No Content",
                    "text/plain",
                    b"",
                    &headers,
                )?;
                return Ok(());
            }
            match app.apply_cancellable(event, &token) {
                Ok(()) | Err(ServeError::Cancelled) => write_bytes_response_with_headers(
                    &mut stream,
                    204,
                    "No Content",
                    "text/plain",
                    b"",
                    &headers,
                )?,
                Err(err) => write_bytes_response_with_headers(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    "text/plain; charset=utf-8",
                    err.to_string().as_bytes(),
                    &headers,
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
    write_bytes_response_with_headers(stream, status, reason, content_type, body, "")
}

fn write_bytes_response_with_headers(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
) -> std::io::Result<()> {
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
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
    fn interactive_grid_dashboard_page_includes_tabs_sidebar_filtering_and_layout_script() {
        let qmd = r#"---
title: "Grid serve"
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
    sql: "SELECT week, region, revenue FROM fct_orders WHERE ({{params.region}} = 'all' OR region = {{params.region}})"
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
```{ggsql}
#| id: trend
#| title: "Weekly revenue"
#| col: 3
#| row: 1
#| w: 6
#| h: 6
SELECT week, region, revenue FROM {{models.sales}}
VISUALISE week AS x, revenue AS y, region AS fill
DRAW bar
```
:::
::: {.tab id="detail" title="Detail"}
```{ggsql}
#| id: detail
#| title: "Detail"
#| col: 1
#| row: 1
#| w: 12
#| h: 4
SELECT region, revenue FROM {{models.sales}} TABULATE region, revenue
```
:::
:::
"#;
        let dashboard = parse_dashboard(qmd).expect("qmd parses");
        let mut app = DashboardApp::new(dashboard, memory_reader()).unwrap();
        let html = app.render_page().unwrap();
        assert!(
            html.contains("bslib-sidebar-layout dash-grid-layout"),
            "grid layout: {html}"
        );
        assert!(html.contains("data-dash-tabs"), "tabs markup: {html}");
        assert!(
            html.contains("data-dash-tab-target=\"overview\""),
            "overview tab"
        );
        assert!(
            html.contains("data-dash-tab-target=\"detail\""),
            "detail tab"
        );
        assert!(html.contains("data-dash-panel=\"overview\""), "tab panels");
        assert!(html.contains("data-dash-panel=\"detail\""), "detail panel");
        assert!(html.contains("data-dash-grid-item"), "grid items");
        assert!(html.contains("data-dash-sidebar-toggle"), "sidebar toggle");
        assert!(html.contains("window.dashLayoutInit"), "layout script");
        let marker = "id=\"dash-tab-params\">";
        let start = html.find(marker).expect("tab params script") + marker.len();
        let end = html[start..].find("</script>").unwrap() + start;
        let tab_params: serde_json::Value = serde_json::from_str(&html[start..end]).unwrap();
        assert_eq!(tab_params["overview"], serde_json::json!(["region"]));
        assert_eq!(tab_params["detail"], serde_json::json!(["region"]));
        assert!(
            !tab_params
                .as_object()
                .unwrap()
                .values()
                .any(|v| v == &serde_json::json!(["note"]))
        );
        assert!(html.contains("sidebar-hidden"), "sidebar hiding CSS/JS");
        assert!(
            !html.contains("data-dash-grid-item data-kind="),
            "grid wrappers don't collide with data-kind hooks"
        );
        assert!(html.contains("$550"), "initial KPI: {html}");

        app.apply(StateEvent::SetParam {
            name: "region".into(),
            value: serde_json::json!("South"),
            mode: None,
        })
        .unwrap();
        let html = app.render_page().unwrap();
        assert!(html.contains("$200"), "filtered KPI: {html}");
        assert!(
            html.contains("data-dash-tab-target=\"overview\""),
            "tabs survive state update"
        );
        assert!(
            html.contains("data-dash-grid-item"),
            "grid survives state update"
        );
    }

    #[test]
    fn applying_param_and_selection_events_updates_state_and_html() {
        let mut app = app();

        app.apply(StateEvent::SetParam {
            name: "region".into(),
            value: serde_json::json!("South"),
            mode: None,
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
            mode: None,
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

    fn response_cookie(response: &str) -> String {
        response
            .lines()
            .find_map(|line| {
                line.strip_prefix("Set-Cookie: dash_session=")
                    .map(|rest| rest.split(';').next().unwrap_or("").to_string())
            })
            .unwrap_or_default()
    }

    fn http_get_with_cookie(addr: std::net::SocketAddr, path: &str, cookie: &str) -> String {
        http_request(
            addr,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nCookie: dash_session={cookie}\r\nConnection: close\r\n\r\n"
            ),
        )
    }

    fn http_post_state(addr: std::net::SocketAddr, body: &str, cookie: &str) -> String {
        http_request(
            addr,
            &format!(
                "POST /api/state HTTP/1.1\r\nHost: localhost\r\nCookie: dash_session={cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            ),
        )
    }

    #[test]
    fn http_server_serves_static_client_assets_safely() {
        let assets = std::env::temp_dir().join(format!(
            "q2dash-assets-{}-{:?}",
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
        let cookie = response_cookie(&page);
        assert!(!cookie.is_empty(), "session cookie should be set: {page}");

        let body = r#"{"type":"set_param","name":"region","value":"South"}"#;
        let response = http_post_state(addr, body, &cookie);
        assert!(
            response.starts_with("HTTP/1.1 204 No Content"),
            "response: {response}"
        );

        let page_after = http_get_with_cookie(addr, "/", &cookie);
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

    #[test]
    fn http_server_keeps_sessions_independent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let app = app();
        thread::spawn(move || {
            let _ = serve_on_listener(app, listener);
        });

        let page_a = http_request(
            addr,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        let page_b = http_request(
            addr,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        let cookie_a = response_cookie(&page_a);
        let cookie_b = response_cookie(&page_b);
        assert!(!cookie_a.is_empty() && !cookie_b.is_empty());
        assert_ne!(cookie_a, cookie_b, "each client gets its own session");

        let body = r#"{"type":"set_param","name":"region","value":"South"}"#;
        let response = http_post_state(addr, body, &cookie_a);
        assert!(
            response.starts_with("HTTP/1.1 204 No Content"),
            "{response}"
        );

        let page_a_after = http_get_with_cookie(addr, "/", &cookie_a);
        assert!(
            page_a_after.contains("$200"),
            "session A updated: {page_a_after}"
        );
        let page_b_after = http_get_with_cookie(addr, "/", &cookie_b);
        assert!(
            page_b_after.contains("$550"),
            "session B must stay unfiltered: {page_b_after}"
        );
        assert!(
            !page_b_after.contains("$200"),
            "session B must not see session A's parameter: {page_b_after}"
        );
        // An unknown/stale cookie starts a fresh session.
        let page_stale = http_get_with_cookie(addr, "/", "deadbeef");
        assert!(page_stale.contains("$550"), "stale cookie: {page_stale}");
        assert!(!response_cookie(&page_stale).is_empty());

        // Choices endpoint works per session with the same cookie.
        let choices = http_get_with_cookie(addr, "/api/choices?param=gene&q=KR", &cookie_b);
        assert!(
            choices.contains("\"choices\":[\"KRAS\"]"),
            "session choices: {choices}"
        );
    }

    #[test]
    fn http_export_route_serves_current_session_files_and_errors() {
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
        assert!(page.contains("data-dash-export"), "menu rendered: {page}");
        assert!(page.contains("/api/export") || page.contains("dashExportRequest"));
        let cookie = response_cookie(&page);
        assert!(!cookie.is_empty());

        let response =
            http_get_with_cookie(addr, "/api/export?component=detail&format=csv", &cookie);
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(
            response.contains("Content-Disposition: attachment; filename=\"retail-detail.csv\""),
            "{response}"
        );
        assert!(
            response.contains("region,category,revenue\nNorth,A,300.0\n"),
            "{response}"
        );

        let svg = http_get_with_cookie(addr, "/api/export?component=trend&format=svg", &cookie);
        assert!(svg.starts_with("HTTP/1.1 200 OK"), "{svg}");
        assert!(svg.contains("<svg"), "{svg}");

        // Filters from the session state are reflected in the export.
        let body = r#"{"type":"set_param","name":"region","value":"South"}"#;
        let state = http_post_state(addr, body, &cookie);
        assert!(state.starts_with("HTTP/1.1 204"), "{state}");
        let filtered =
            http_get_with_cookie(addr, "/api/export?component=detail&format=csv", &cookie);
        assert!(filtered.contains("South,A,75.0"), "{filtered}");
        assert!(!filtered.contains("North"), "{filtered}");

        // Unknown formats/components are client errors; missing sessions do not
        // create an exportable default session.
        let bad_format =
            http_get_with_cookie(addr, "/api/export?component=detail&format=tiff", &cookie);
        assert!(bad_format.starts_with("HTTP/1.1 400"), "{bad_format}");
        let bad_component =
            http_get_with_cookie(addr, "/api/export?component=missing&format=csv", &cookie);
        assert!(bad_component.starts_with("HTTP/1.1 400"), "{bad_component}");
        let no_session = http_request(
            addr,
            "GET /api/export?component=detail&format=csv HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(no_session.starts_with("HTTP/1.1 404"), "{no_session}");
    }
}
