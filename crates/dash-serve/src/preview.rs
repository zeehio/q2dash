//! Live preview server: watches dashboard files, reloads the dashboard on
//! change and pushes reload/diagnostic events to browsers via SSE.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dash_exec::{UriReader, open_dashboard_reader_with_env};
use dash_ir::ExportFormat;
use dash_q2_adapter::{
    LspDiagnostic, format_diagnostics, parse_dashboard_file, to_lsp_diagnostics,
};
use dash_render::{ExportError, RenderOptions, dashboard_css, load_brand_file};
use dash_runtime::RuntimeError;
use dash_schema::validate_all;
use ggsql::reader::Reader;
use notify::{RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    DashboardApp, ServeError, StateEvent, find_bytes, parse_query, serve_asset,
    write_bytes_response_with_headers, write_response,
};

/// Configuration for the live preview server.
#[derive(Debug, Clone)]
pub struct PreviewConfig {
    pub dashboard_path: PathBuf,
    /// Address to bind when using [`serve_preview`].
    pub bind: String,
    /// Optional SQL file executed when opening each fresh reader (useful for
    /// in-memory SQLite demos).
    pub init_sql: Option<PathBuf>,
    /// Per-viewer credential overrides for `${VAR}` source URI placeholders.
    pub credentials: BTreeMap<String, String>,
    /// Optional browser assets directory exposed at `/assets/...`.
    pub assets_dir: Option<PathBuf>,
    /// File-change debounce window before reloading.
    pub debounce: Duration,
}

impl PreviewConfig {
    pub fn new(dashboard_path: impl Into<PathBuf>) -> Self {
        Self {
            dashboard_path: dashboard_path.into(),
            bind: "127.0.0.1:8080".to_string(),
            init_sql: None,
            credentials: BTreeMap::new(),
            assets_dir: None,
            debounce: Duration::from_millis(150),
        }
    }

    pub fn with_bind(mut self, bind: impl Into<String>) -> Self {
        self.bind = bind.into();
        self
    }

    pub fn with_init_sql(mut self, path: impl Into<PathBuf>) -> Self {
        self.init_sql = Some(path.into());
        self
    }

    pub fn with_credentials(mut self, credentials: BTreeMap<String, String>) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn with_assets(mut self, dir: impl Into<PathBuf>) -> Self {
        self.assets_dir = Some(dir.into());
        self
    }

    pub fn with_debounce(mut self, debounce: Duration) -> Self {
        self.debounce = debounce;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewStatus {
    Ok,
    Error,
}

/// Event sent to preview subscribers/browsers when the dashboard changes.
#[derive(Debug, Clone, Serialize)]
pub struct PreviewEvent {
    pub revision: u64,
    pub status: PreviewStatus,
    pub diagnostics: Vec<LspDiagnostic>,
    pub text: String,
}

struct PreviewInner {
    revision: u64,
    status: PreviewStatus,
    app: Option<DashboardApp<UriReader>>,
    diagnostics: Vec<LspDiagnostic>,
    diagnostics_text: String,
}

struct PreviewState {
    config: PreviewConfig,
    inner: Mutex<PreviewInner>,
    subscribers: Mutex<Vec<Sender<PreviewEvent>>>,
}

struct BuildError {
    diagnostics: Vec<LspDiagnostic>,
    text: String,
}

impl PreviewState {
    fn new(config: PreviewConfig) -> Arc<Self> {
        let state = Arc::new(Self {
            config,
            inner: Mutex::new(PreviewInner {
                revision: 0,
                status: PreviewStatus::Error,
                app: None,
                diagnostics: Vec::new(),
                diagnostics_text: String::new(),
            }),
            subscribers: Mutex::new(Vec::new()),
        });
        state.reload();
        state
    }

    fn subscribe(&self) -> Receiver<PreviewEvent> {
        let (sender, receiver) = mpsc::channel();
        self.subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(sender);
        receiver
    }

    fn broadcast(&self, event: PreviewEvent) {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subscribers.retain(|sender| sender.send(event.clone()).is_ok());
    }

    fn build(&self) -> Result<DashboardApp<UriReader>, BuildError> {
        let source = fs::read_to_string(&self.config.dashboard_path).map_err(|err| {
            plain_build_error(
                "io_error",
                format!(
                    "could not read {}: {err}",
                    self.config.dashboard_path.display()
                ),
            )
        })?;
        if source.trim().is_empty() {
            // Editors and fs::write() truncate before writing; never replace
            // the last good render with an empty document from that window.
            return Err(plain_build_error(
                "empty_document",
                format!(
                    "{} is empty (or was truncated while saving)",
                    self.config.dashboard_path.display()
                ),
            ));
        }
        let dashboard = parse_dashboard_file(&self.config.dashboard_path)
            .map_err(|err| plain_build_error("parse_error", err.to_string()))?;
        let reader = open_dashboard_reader_with_env(&dashboard, &self.config.credentials)
            .map_err(|err| plain_build_error("reader_error", err.to_string()))?;
        if let Some(init_sql_path) = &self.config.init_sql {
            let init_sql = fs::read_to_string(init_sql_path).map_err(|err| {
                plain_build_error(
                    "io_error",
                    format!("could not read {}: {err}", init_sql_path.display()),
                )
            })?;
            for statement in init_sql.split(';') {
                let statement = statement.trim();
                if statement.is_empty() {
                    continue;
                }
                reader.execute_sql(statement).map_err(|err| {
                    plain_build_error("init_sql_error", format!("init SQL failed: {err}"))
                })?;
            }
        }
        let mut report = validate_all(&dashboard, &reader);
        dash_semantics::extend_image_file_checks(
            &mut report,
            &dashboard,
            self.config
                .dashboard_path
                .parent()
                .unwrap_or_else(|| Path::new(".")),
        );
        if !report.is_valid() {
            let file_name = self
                .config
                .dashboard_path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("dashboard.qmd");
            let diagnostics = to_lsp_diagnostics(&report, &dashboard);
            let text = format_diagnostics(&report, &dashboard, file_name, &source);
            return Err(BuildError { diagnostics, text });
        }
        let brand = self
            .config
            .dashboard_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("_brand.yml");
        let brand = load_brand_file(&brand).ok().flatten();
        let options = RenderOptions {
            debug_plan: false,
            interactive: true,
            client_assets: None,
            brand,
            base_dir: Some(
                self.config
                    .dashboard_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf(),
            ),
        };
        DashboardApp::from_validated_parts(dashboard, reader, options)
            .map_err(|err| plain_build_error("render_error", err.to_string()))
    }

    fn reload(&self) {
        let previous = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.app.as_ref().map(|app| app.state_snapshot())
        };
        let mut outcome = self.build();
        if let (Ok(app), Some(snapshot)) = (outcome.as_mut(), previous)
            && app.restore_state(&snapshot).is_err()
        {
            // The old state no longer evaluates against the new dashboard;
            // fall back to a clean build with default parameters.
            outcome = self.build();
        }
        let event;
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.revision += 1;
            match outcome {
                Ok(app) => {
                    inner.app = Some(app);
                    inner.status = PreviewStatus::Ok;
                    inner.diagnostics.clear();
                    inner.diagnostics_text.clear();
                }
                Err(error) => {
                    // Keep the last good app so the preview still renders
                    // behind the diagnostics overlay.
                    inner.status = PreviewStatus::Error;
                    inner.diagnostics = error.diagnostics;
                    inner.diagnostics_text = error.text;
                }
            }
            event = PreviewEvent {
                revision: inner.revision,
                status: inner.status,
                diagnostics: inner.diagnostics.clone(),
                text: inner.diagnostics_text.clone(),
            };
        }
        self.broadcast(event);
    }

    fn snapshot(&self) -> (u64, PreviewStatus, Vec<LspDiagnostic>, String) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            inner.revision,
            inner.status,
            inner.diagnostics.clone(),
            inner.diagnostics_text.clone(),
        )
    }
}

fn plain_build_error(code: &str, message: String) -> BuildError {
    BuildError {
        diagnostics: vec![LspDiagnostic {
            range: dash_q2_adapter::LspRange {
                start: dash_q2_adapter::LspPosition {
                    line: 0,
                    character: 0,
                },
                end: dash_q2_adapter::LspPosition {
                    line: 0,
                    character: 0,
                },
            },
            severity: 1,
            code: code.to_string(),
            source: "q2dash".to_string(),
            message: message.clone(),
            code_description: None,
        }],
        text: format!("Error: {message}\n"),
    }
}

/// Cloneable handle used by tests/embedders to inspect preview state and
/// subscribe to reload events.
#[derive(Clone)]
pub struct PreviewHandle {
    state: Arc<PreviewState>,
}

impl PreviewHandle {
    pub fn revision(&self) -> u64 {
        self.state.snapshot().0
    }

    pub fn status(&self) -> PreviewStatus {
        self.state.snapshot().1
    }

    pub fn diagnostics(&self) -> Vec<LspDiagnostic> {
        self.state.snapshot().2
    }

    pub fn diagnostics_text(&self) -> String {
        self.state.snapshot().3
    }

    /// Subscribe to future reload/diagnostic events.
    pub fn subscribe(&self) -> Receiver<PreviewEvent> {
        self.state.subscribe()
    }

    /// Trigger a reload immediately (normally done by the file watcher).
    pub fn reload(&self) {
        self.state.reload();
    }
}

/// Preview server bound to a listener; call [`serve`](Self::serve) to accept
/// connections (usually in a background thread in tests).
pub struct PreviewServer {
    state: Arc<PreviewState>,
    listener: TcpListener,
    addr: SocketAddr,
    _watcher: PreviewWatcher,
}

impl PreviewServer {
    pub fn bind(config: PreviewConfig, addr: &str) -> Result<Self, ServeError> {
        let listener = TcpListener::bind(addr)?;
        Self::on_listener(config, listener)
    }

    pub fn on_listener(config: PreviewConfig, listener: TcpListener) -> Result<Self, ServeError> {
        let addr = listener.local_addr()?;
        let state = PreviewState::new(config.clone());
        let watcher = PreviewWatcher::start(&config, state.clone())?;
        Ok(Self {
            state,
            listener,
            addr,
            _watcher: watcher,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn handle(&self) -> PreviewHandle {
        PreviewHandle {
            state: self.state.clone(),
        }
    }

    pub fn serve(self) -> Result<(), ServeError> {
        for stream in self.listener.incoming() {
            match stream {
                Ok(stream) => {
                    let state = self.state.clone();
                    let assets = self.state.config.assets_dir.clone();
                    thread::spawn(move || {
                        if let Err(err) =
                            handle_preview_connection(&state, stream, assets.as_deref())
                        {
                            eprintln!("q2dash preview connection error: {err}");
                        }
                    });
                }
                Err(err) => eprintln!("q2dash preview accept error: {err}"),
            }
        }
        Ok(())
    }
}

/// Bind and serve a live preview on `config.bind` forever.
pub fn serve_preview(config: PreviewConfig) -> Result<(), ServeError> {
    let bind = config.bind.clone();
    let path = config.dashboard_path.clone();
    let server = PreviewServer::bind(config, &bind)?;
    println!(
        "q2dash preview: watching {} (reload on change) at http://{}",
        path.display(),
        server.local_addr()
    );
    server.serve()
}

/// Keeps the active watcher alive; dropping it stops file events. The inner
/// watcher value is never read after construction.
#[allow(dead_code)]
enum ActiveWatcher {
    Native(notify::RecommendedWatcher),
    Poll(notify::PollWatcher),
}

struct PreviewWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    watcher: Option<ActiveWatcher>,
}

impl PreviewWatcher {
    fn start(config: &PreviewConfig, state: Arc<PreviewState>) -> Result<Self, ServeError> {
        let (sender, receiver) = mpsc::channel::<PathBuf>();
        let event_sender = sender.clone();
        let callback = move |event: notify::Result<notify::Event>| {
            if let Ok(event) = event {
                for path in event.paths {
                    let _ = event_sender.send(path);
                }
            }
        };
        let roots = watch_roots(config);
        let watcher = match start_native_watcher(callback.clone(), &roots) {
            Some(watcher) => watcher,
            None => {
                // inotify watch descriptors can be exhausted (or unavailable
                // in restricted environments): fall back to polling.
                let poll_interval = config.debounce.max(Duration::from_millis(100));
                let notify_config = notify::Config::default().with_poll_interval(poll_interval);
                let mut watcher = notify::PollWatcher::new(callback, notify_config)
                    .map_err(|err| ServeError::Io(std::io::Error::other(err.to_string())))?;
                for root in &roots {
                    let _ = watcher.watch(root, RecursiveMode::Recursive);
                }
                ActiveWatcher::Poll(watcher)
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let debounce = config.debounce;
        let handle = thread::spawn(move || watch_loop(receiver, state, debounce, thread_stop));
        Ok(Self {
            stop,
            handle: Some(handle),
            watcher: Some(watcher),
        })
    }
}

fn start_native_watcher(
    callback: impl notify::EventHandler,
    roots: &[PathBuf],
) -> Option<ActiveWatcher> {
    let mut watcher = notify::recommended_watcher(callback).ok()?;
    for root in roots {
        if watcher.watch(root, RecursiveMode::Recursive).is_err() {
            return None;
        }
    }
    Some(ActiveWatcher::Native(watcher))
}

impl Drop for PreviewWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        drop(self.watcher.take());
    }
}

fn watch_loop(
    receiver: Receiver<PathBuf>,
    state: Arc<PreviewState>,
    debounce: Duration,
    stop: Arc<AtomicBool>,
) {
    loop {
        let first = match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(path) => path,
            Err(RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut relevant = is_relevant_path(&first);
        let mut deadline = Instant::now() + debounce;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match receiver.recv_timeout(remaining) {
                Ok(path) => {
                    if is_relevant_path(&path) {
                        // Quiet-period debounce: truncate+write (or an editor's
                        // burst of saves) should produce one reload.
                        relevant = true;
                        deadline = Instant::now() + debounce;
                    }
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if relevant && !stop.load(Ordering::SeqCst) {
            state.reload();
        }
    }
}

fn is_relevant_path(path: &Path) -> bool {
    const IGNORED_DIRS: &[&str] = &[".git", "target", "node_modules", "renv", ".venv"];
    if path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| IGNORED_DIRS.contains(&name))
    }) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name.ends_with('~')
        || name.starts_with(".#")
        || name.starts_with('#')
        || name.ends_with(".swp")
        || name.ends_with(".tmp")
    {
        return false;
    }
    let Some(extension) = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
    else {
        return false;
    };
    matches!(
        extension.as_str(),
        "qmd" | "yml" | "yaml" | "sql" | "css" | "scss" | "json" | "toml" | "csv" | "tsv"
    )
}

fn frontmatter_yaml(source: &str) -> Option<&str> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let rest = source.strip_prefix("---")?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let end = rest.find("\n---")?;
    Some(&rest[..end])
}

fn watch_roots(config: &PreviewConfig) -> Vec<PathBuf> {
    let mut roots = BTreeSet::new();
    let qmd = &config.dashboard_path;
    let base = qmd
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    roots.insert(base.clone());
    if let Some(init_sql) = &config.init_sql {
        roots.insert(
            init_sql
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
        );
    }
    if let Ok(source) = fs::read_to_string(qmd)
        && let Some(yaml) = frontmatter_yaml(&source)
        && let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(yaml)
    {
        for field in [
            "sources",
            "params",
            "selections",
            "dimensions",
            "metrics",
            "semantic",
            "models",
        ] {
            let Some(raw) = value.get(field).and_then(|value| value.as_str()) else {
                continue;
            };
            let path = PathBuf::from(raw);
            let resolved = if path.is_absolute() {
                path
            } else {
                base.join(path)
            };
            if resolved.is_dir() {
                roots.insert(resolved);
            } else if let Some(parent) = resolved.parent() {
                roots.insert(parent.to_path_buf());
            }
        }
    }
    roots
        .into_iter()
        .filter(|root| root.exists())
        .map(|root| fs::canonicalize(&root).unwrap_or(root))
        .collect()
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const PREVIEW_OVERLAY_CSS: &str = r#"
.dash-preview-errors { position: fixed; left: 16px; right: 16px; top: 16px; max-height: 65vh; overflow: auto; background: #fff7f5; color: #5c1a13; border: 2px solid #b42318; border-radius: 10px; padding: 14px 16px; z-index: 99999; box-shadow: 0 8px 28px rgba(15, 23, 42, 0.22); font-family: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif; font-size: 0.9rem; }
.dash-preview-errors strong { display: block; margin-bottom: 6px; }
.dash-preview-errors pre { margin: 0; white-space: pre-wrap; font-size: 0.82rem; line-height: 1.45; }
"#;

const PREVIEW_CLIENT_JS: &str = r#"
(function () {
  function panel() {
    let element = document.getElementById("dash-preview-errors");
    if (!element) {
      element = document.createElement("div");
      element.id = "dash-preview-errors";
      element.className = "dash-preview-errors";
      element.setAttribute("role", "alert");
      document.body.appendChild(element);
    }
    return element;
  }
  function showErrors(payload) {
    const element = panel();
    element.textContent = "";
    const title = document.createElement("strong");
    title.textContent = "q2dash preview: dashboard has errors (revision " + (payload.revision || 0) + ")";
    element.appendChild(title);
    const pre = document.createElement("pre");
    const diagnostics = Array.isArray(payload.diagnostics) ? payload.diagnostics : [];
    pre.textContent = payload.text || diagnostics.map(function (diagnostic) {
      const href = diagnostic.codeDescription && diagnostic.codeDescription.href;
      return (diagnostic.message || diagnostic.code || "error") + (href ? "\n  " + href : "");
    }).join("\n\n");
    element.appendChild(pre);
  }
  function pageRevision() {
    const meta = document.querySelector('meta[name="dash-preview-revision"]');
    return meta ? Number(meta.getAttribute("content")) || 0 : 0;
  }
  function setup() {
    if (!window.EventSource) return;
    const source = new EventSource("/api/events");
    source.addEventListener("reload", function () { window.location.reload(); });
    source.addEventListener("diagnostics", function (event) {
      try { showErrors(JSON.parse(event.data)); } catch (_) {}
    });
    // After a dropped SSE connection, catch up if the server moved on while
    // this page stayed open (its revision is older than the current one).
    source.addEventListener("status", function (event) {
      try {
        const payload = JSON.parse(event.data);
        if ((payload.revision || 0) > pageRevision()) {
          window.location.reload();
        }
      } catch (_) {}
    });
  }
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", setup);
  } else {
    setup();
  }
})();
"#;

fn preview_client_markup() -> String {
    format!("<style>{PREVIEW_OVERLAY_CSS}</style>\n<script>{PREVIEW_CLIENT_JS}</script>\n")
}

fn inject_preview_client(html: &str, revision: u64) -> String {
    let markup = format!(
        "<meta name=\"dash-preview-revision\" content=\"{revision}\">\n{}",
        preview_client_markup()
    );
    match html.rfind("</body>") {
        Some(position) => {
            let mut out = html.to_string();
            out.insert_str(position, &markup);
            out
        }
        None => format!("{html}\n{markup}"),
    }
}

fn error_page(text: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>q2dash preview: errors</title>\n<style>{}</style>\n</head>\n<body>\n<header class=\"dash-header\"><h1>q2dash preview</h1></header>\n<div id=\"dash-preview-errors\" class=\"dash-preview-errors\" role=\"alert\"><strong>q2dash preview: dashboard has errors</strong><pre>{}</pre></div>\n{}\n</body>\n</html>\n",
        dashboard_css(),
        html_escape(text),
        preview_client_markup()
    )
}

fn render_preview_page(state: &PreviewState) -> String {
    let inner = state
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(app) = &inner.app {
        match app.render_page() {
            Ok(html) => inject_preview_client(&html, inner.revision),
            Err(err) => error_page(&format!("render failed: {err}\n{}", inner.diagnostics_text)),
        }
    } else {
        error_page(&inner.diagnostics_text)
    }
}

fn handle_preview_connection(
    state: &PreviewState,
    mut stream: TcpStream,
    assets_dir: Option<&Path>,
) -> Result<(), ServeError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            header_end = position;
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
        ("GET", "/") | ("GET", "/index.html") => {
            let page = render_preview_page(state);
            write_response(&mut stream, 200, "OK", "text/html; charset=utf-8", &page)?;
        }
        ("GET", "/api/events") => {
            serve_preview_sse(state, stream)?;
            return Ok(());
        }
        ("GET", "/api/status") => {
            let (revision, status, diagnostics, text) = state.snapshot();
            let payload = json!({
                "revision": revision,
                "status": status,
                "diagnostics": diagnostics,
                "text": text,
            });
            write_response(
                &mut stream,
                200,
                "OK",
                "application/json; charset=utf-8",
                &payload.to_string(),
            )?;
        }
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
            let inner = state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(app) = &inner.app else {
                write_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "text/plain; charset=utf-8",
                    "dashboard has errors; fix them before querying choices",
                )?;
                return Ok(());
            };
            match app.choices(param, query) {
                Ok(choices) => {
                    let payload = json!({ "choices": choices }).to_string();
                    write_response(
                        &mut stream,
                        200,
                        "OK",
                        "application/json; charset=utf-8",
                        &payload,
                    )?;
                }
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
        ("GET", "/api/export") => {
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
            let inner = state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(app) = &inner.app else {
                write_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "text/plain; charset=utf-8",
                    "dashboard has errors; fix them before exporting",
                )?;
                return Ok(());
            };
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
                    return Ok(());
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
            let mut inner = state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match inner.app.as_mut() {
                Some(app) => match app.apply(event) {
                    Ok(()) | Err(ServeError::Cancelled) => {
                        write_response(&mut stream, 204, "No Content", "text/plain", "")?;
                    }
                    Err(err) => {
                        write_response(
                            &mut stream,
                            500,
                            "Internal Server Error",
                            "text/plain; charset=utf-8",
                            &err.to_string(),
                        )?;
                    }
                },
                None => {
                    write_response(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        "text/plain; charset=utf-8",
                        "dashboard has errors; fix them before sending events",
                    )?;
                }
            }
        }
        _ => write_response(&mut stream, 404, "Not Found", "text/plain", "not found")?,
    }
    Ok(())
}

fn write_sse_event(stream: &mut TcpStream, event: &str, data: &str) -> std::io::Result<()> {
    write!(stream, "event: {event}\ndata: {data}\n\n")?;
    stream.flush()
}

fn serve_preview_sse(state: &PreviewState, mut stream: TcpStream) -> std::io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n",
    )?;
    stream.flush()?;
    let receiver = state.subscribe();
    let (revision, status, diagnostics, text) = state.snapshot();
    let initial = json!({ "revision": revision, "status": status });
    write_sse_event(&mut stream, "status", &initial.to_string())?;
    if status == PreviewStatus::Error {
        let payload = json!({
            "revision": revision,
            "status": status,
            "diagnostics": diagnostics,
            "text": text,
        });
        write_sse_event(&mut stream, "diagnostics", &payload.to_string())?;
    }
    loop {
        match receiver.recv_timeout(Duration::from_secs(15)) {
            Ok(event) => {
                let name = match event.status {
                    PreviewStatus::Ok => "reload",
                    PreviewStatus::Error => "diagnostics",
                };
                let Ok(data) = serde_json::to_string(&event) else {
                    continue;
                };
                if write_sse_event(&mut stream, name, &data).is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if stream.write_all(b": keep-alive\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::time::Duration;

    use super::*;

    const QMD_HEAD: &str = r#"---
title: "Preview TITLE"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  region: { from: "region" }
params:
  region:
    type: select
    choices: [all, North, South]
    default: all
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---

## Row

```{ggsql}
#| id: trend
SELECT region, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY region
VISUALISE region AS x, revenue AS y DRAW bar
```

::: {.kpi metric="revenue" title="Revenue"}
:::
"#;

    fn dashboard_source(title: &str, sql: &str) -> String {
        QMD_HEAD.replace("Preview TITLE", title).replace(
            "metrics:",
            &format!("models:\n  sales:\n    sql: \"{sql}\"\nmetrics:"),
        )
    }

    const FILTERED_SQL: &str = "SELECT region, revenue FROM fct_orders WHERE ({{params.region}} = 'all' OR region = {{params.region}})";

    fn http_post(addr: SocketAddr, path: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(
                format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "q2dash-preview-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn http_get(addr: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    fn wait_event(rx: &Receiver<PreviewEvent>, wanted: PreviewStatus) -> PreviewEvent {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for preview {wanted:?}"
            );
            let event = rx
                .recv_timeout(remaining)
                .unwrap_or_else(|err| panic!("preview event timeout: {err}"));
            if event.status == wanted {
                return event;
            }
        }
    }

    #[test]
    fn preview_reloads_on_file_change_and_keeps_last_good_render() {
        let dir = temp_dir("reload");
        let qmd = dir.join("dashboard.qmd");
        let init = dir.join("init.sql");
        fs::write(
            &init,
            "CREATE TABLE fct_orders (region TEXT, revenue REAL);\n\
             INSERT INTO fct_orders VALUES ('North', 100), ('South', 75);\n",
        )
        .unwrap();
        fs::write(&qmd, dashboard_source("Preview v1", FILTERED_SQL)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let config = PreviewConfig::new(&qmd)
            .with_init_sql(&init)
            .with_debounce(Duration::from_millis(120));
        let server = PreviewServer::on_listener(config, listener).unwrap();
        let handle = server.handle();
        assert_eq!(handle.status(), PreviewStatus::Ok);
        let first_revision = handle.revision();
        thread::spawn(move || {
            let _ = server.serve();
        });

        let page = http_get(addr, "/");
        assert!(page.starts_with("HTTP/1.1 200 OK"), "page: {page}");
        assert!(page.contains("Preview v1"), "page: {page}");
        assert!(page.contains("$175"), "KPI: {page}");
        assert!(
            page.contains("EventSource(\"/api/events\")"),
            "preview script must be injected"
        );
        assert!(page.contains("dash-preview-errors"), "overlay present");
        assert!(
            page.contains("name=\"dash-preview-revision\""),
            "revision meta present"
        );

        // User state is carried across reloads: filter to North, then edit
        // the dashboard; the rebuilt app keeps the region=North filter.
        let response = http_post(
            addr,
            "/api/state",
            r#"{"type":"set_param","name":"region","value":"North"}"#,
        );
        assert!(
            response.starts_with("HTTP/1.1 204 No Content"),
            "state event response: {response}"
        );
        let page = http_get(addr, "/");
        assert!(page.contains("$100"), "filtered page: {page}");

        let events = handle.subscribe();
        fs::write(&qmd, dashboard_source("Preview v2", FILTERED_SQL)).unwrap();
        let event = wait_event(&events, PreviewStatus::Ok);
        assert!(event.revision > first_revision);
        let page = http_get(addr, "/");
        assert!(page.contains("Preview v2"), "reloaded page: {page}");
        assert!(
            page.contains("$100") && !page.contains("$175"),
            "state should survive reload: {page}"
        );

        // A transient truncate (empty file while an editor saves) must not
        // replace the last good render with an empty dashboard.
        fs::write(&qmd, "").unwrap();
        let event = wait_event(&events, PreviewStatus::Error);
        assert!(
            event.text.contains("empty") || !event.diagnostics.is_empty(),
            "empty-document diagnostic: {event:?}"
        );
        let page = http_get(addr, "/");
        assert!(
            page.contains("Preview v2") && page.contains("$100"),
            "last good render should survive an empty file: {page}"
        );

        // Invalid schema: keep rendering the last good dashboard and report
        // diagnostics with spans/catalog codes.
        fs::write(
            &qmd,
            dashboard_source("Preview broken", "SELECT missing_column FROM fct_orders"),
        )
        .unwrap();
        let event = wait_event(&events, PreviewStatus::Error);
        assert!(!event.diagnostics.is_empty(), "diagnostics: {event:?}");
        assert!(
            event.text.contains("missing_column") || !event.text.is_empty(),
            "diagnostic text: {}",
            event.text
        );
        let page = http_get(addr, "/");
        assert!(
            page.contains("Preview v2") && page.contains("$100"),
            "last good render should stay: {page}"
        );
        let status = http_get(addr, "/api/status");
        assert!(status.contains("\"status\":\"error\""), "status: {status}");

        // Fixing the file clears errors and reloads the browser.
        fs::write(&qmd, dashboard_source("Preview v3", FILTERED_SQL)).unwrap();
        let _ = wait_event(&events, PreviewStatus::Ok);
        let page = http_get(addr, "/");
        assert!(page.contains("Preview v3"), "fixed page: {page}");
        assert!(
            page.contains("$100") && !page.contains("$175"),
            "state should survive error recovery: {page}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_sse_stream_pushes_reload_events() {
        let dir = temp_dir("sse");
        let qmd = dir.join("dashboard.qmd");
        let init = dir.join("init.sql");
        fs::write(
            &init,
            "CREATE TABLE fct_orders (region TEXT, revenue REAL);\n\
             INSERT INTO fct_orders VALUES ('North', 100);\n",
        )
        .unwrap();
        fs::write(
            &qmd,
            dashboard_source("SSE v1", "SELECT region, revenue FROM fct_orders"),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let config = PreviewConfig::new(&qmd)
            .with_init_sql(&init)
            .with_debounce(Duration::from_millis(120));
        let server = PreviewServer::on_listener(config, listener).unwrap();
        thread::spawn(move || {
            let _ = server.serve();
        });

        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        stream
            .write_all(
                b"GET /api/events HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
        let mut received = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut read_until = |stream: &mut TcpStream, received: &mut Vec<u8>, needle: &str| {
            loop {
                let text = String::from_utf8_lossy(received).to_string();
                if text.contains(needle) {
                    return;
                }
                let read = loop {
                    match stream.read(&mut chunk) {
                        Ok(read) => break read,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(err) => panic!("SSE read: {err}"),
                    }
                };
                assert!(read > 0, "SSE stream closed early");
                received.extend_from_slice(&chunk[..read]);
            }
        };
        read_until(&mut stream, &mut received, "event: status");
        assert!(
            String::from_utf8_lossy(&received).contains("text/event-stream"),
            "SSE headers missing"
        );

        fs::write(
            &qmd,
            dashboard_source("SSE v2", "SELECT region, revenue FROM fct_orders"),
        )
        .unwrap();
        read_until(&mut stream, &mut received, "event: reload");
        let text = String::from_utf8_lossy(&received);
        assert!(text.contains("\"status\":\"ok\""), "reload payload: {text}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_starts_with_error_page_when_dashboard_is_invalid() {
        let dir = temp_dir("invalid");
        let qmd = dir.join("dashboard.qmd");
        fs::write(
            &qmd,
            "---\ntitle: Bad\ndimensions:\n  region: { from: \"region\" }\n---\n\
             ::: {.kpi metric=\"missing\" title=\"Missing\"}\n:::\n",
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let config = PreviewConfig::new(&qmd).with_debounce(Duration::from_millis(120));
        let server = PreviewServer::on_listener(config, listener).unwrap();
        assert_eq!(server.handle().status(), PreviewStatus::Error);
        assert!(!server.handle().diagnostics().is_empty());
        thread::spawn(move || {
            let _ = server.serve();
        });
        let page = http_get(addr, "/");
        assert!(page.contains("dash-preview-errors"), "error page: {page}");
        assert!(page.contains("missing"), "error page text: {page}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_export_route_serves_current_filtered_data() {
        let dir = temp_dir("export");
        let qmd = dir.join("dashboard.qmd");
        let init = dir.join("init.sql");
        fs::write(
            &init,
            "CREATE TABLE fct_orders (region TEXT, revenue REAL);\n\
             INSERT INTO fct_orders VALUES ('North', 100), ('South', 75);\n",
        )
        .unwrap();
        fs::write(&qmd, dashboard_source("Export preview", FILTERED_SQL)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let config = PreviewConfig::new(&qmd)
            .with_init_sql(&init)
            .with_debounce(Duration::from_millis(120));
        let server = PreviewServer::on_listener(config, listener).unwrap();
        assert_eq!(server.handle().status(), PreviewStatus::Ok);
        thread::spawn(move || {
            let _ = server.serve();
        });

        let page = http_get(addr, "/");
        assert!(page.contains("data-dash-export"), "toolbar: {page}");
        let csv = http_get(addr, "/api/export?component=trend&format=csv");
        assert!(csv.starts_with("HTTP/1.1 200 OK"), "{csv}");
        assert!(
            csv.contains("region,revenue\nNorth,100.0\nSouth,75.0\n"),
            "{csv}"
        );
        assert!(
            csv.contains("Content-Disposition: attachment; filename=\"export-preview-trend.csv\""),
            "{csv}"
        );

        let state = http_post(
            addr,
            "/api/state",
            r#"{"type":"set_param","name":"region","value":"South"}"#,
        );
        assert!(state.starts_with("HTTP/1.1 204"), "{state}");
        let filtered = http_get(addr, "/api/export?component=trend&format=csv");
        assert!(filtered.contains("South,75.0"), "{filtered}");
        assert!(!filtered.contains("North"), "{filtered}");

        let bad = http_get(addr, "/api/export?component=trend&format=tiff");
        assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");
        let _ = fs::remove_dir_all(&dir);
    }
}
