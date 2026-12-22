//! LSP server loop: Content-Length framed JSON-RPC over stdio with debounced
//! background analysis (diagnostics + schema metadata) and immediate
//! completion responses.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use dash_ir::Dashboard;
use dash_q2_adapter::parse_dashboard_with_base;
use serde_json::{Value, json};

use crate::analysis::{self, AnalysisResult, SchemaInfo, WorkerCache, uri_to_path};
use crate::completion;
use crate::transport::{read_message, write_message};

/// How long typing must pause before schema validation runs.
const CHANGE_DEBOUNCE: Duration = Duration::from_millis(300);
/// Debounce for watched-file changes.
const WATCHED_DEBOUNCE: Duration = Duration::from_millis(100);

/// Startup options for the language server.
#[derive(Debug, Clone, Default)]
pub struct ServerOptions {
    /// SQL file executed before schema probes/table discovery (useful for
    /// in-memory SQLite dashboards).
    pub init_sql: Option<PathBuf>,
}

struct Job {
    uri: String,
    path: PathBuf,
    version: i64,
    text: String,
    init_sql: Option<String>,
    refresh_schema: bool,
}

enum Event {
    Client(Result<Value, String>),
    Analysis(Box<AnalysisResult>),
}

struct DocumentState {
    path: PathBuf,
    version: i64,
    text: String,
    schema: SchemaInfo,
    last_dashboard: Option<Dashboard>,
}

struct Pending {
    due: Instant,
    refresh_schema: bool,
}

struct Server {
    docs: BTreeMap<String, DocumentState>,
    pending: BTreeMap<String, Pending>,
    root: Option<PathBuf>,
    init_sql_text: Option<String>,
    shutdown_requested: bool,
    job_tx: Sender<Job>,
}

fn server_capabilities() -> Value {
    json!({
        "textDocumentSync": {
            "openClose": true,
            "change": 1,
            "save": { "includeText": false },
        },
        "completionProvider": {
            "triggerCharacters": [".", "{", " ", ":", "\"", "'", ",", "(", "[", "="],
            "resolveProvider": false,
        },
        "workspace": {
            "workspaceFolders": { "supported": true, "changeNotifications": true },
        },
    })
}

fn response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

fn write_to(writer: &mut dyn Write, message: &Value) {
    if let Err(err) = write_message(writer, message) {
        eprintln!("q2dash-lsp: failed to write response: {err}");
    }
}

fn publish_diagnostics(writer: &mut impl Write, uri: &str, version: i64, diagnostics: &[Value]) {
    write_to(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "version": version,
                "diagnostics": diagnostics,
            },
        }),
    );
}

impl Server {
    fn new(init_sql_text: Option<String>, job_tx: Sender<Job>) -> Self {
        Self {
            docs: BTreeMap::new(),
            pending: BTreeMap::new(),
            root: None,
            init_sql_text,
            shutdown_requested: false,
            job_tx,
        }
    }

    fn root_path(&self) -> PathBuf {
        self.root
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn document_path(&self, uri: &str) -> PathBuf {
        uri_to_path(uri).unwrap_or_else(|| self.root_path().join("untitled.qmd"))
    }

    fn schedule(&mut self, uri: &str, due: Instant, refresh_schema: bool) {
        self.pending
            .entry(uri.to_string())
            .and_modify(|pending| {
                pending.due = pending.due.min(due);
                pending.refresh_schema |= refresh_schema;
            })
            .or_insert(Pending {
                due,
                refresh_schema,
            });
    }

    fn handle_notification_or_request(
        &mut self,
        message: &Value,
        writer: &mut impl Write,
    ) -> Option<i32> {
        let object = message.as_object()?;
        // Responses to server requests (none currently) are ignored.
        let method = object.get("method").and_then(Value::as_str)?;
        let id = object.get("id").cloned();
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        let respond = |writer: &mut dyn Write, result: Value| {
            if let Some(id) = &id {
                write_to(writer, &response(id.clone(), result));
            }
        };
        let respond_error = |writer: &mut dyn Write, code: i64, message: String| {
            if let Some(id) = &id {
                write_to(writer, &error_response(id.clone(), code, message));
            }
        };
        match method {
            "initialize" => {
                if let Some(root_uri) = params.get("rootUri").and_then(Value::as_str) {
                    self.root = uri_to_path(root_uri);
                } else if let Some(root_path) = params.get("rootPath").and_then(Value::as_str) {
                    self.root = Some(PathBuf::from(root_path));
                } else if let Some(folder_uri) = params
                    .get("workspaceFolders")
                    .and_then(Value::as_array)
                    .and_then(|folders| folders.first())
                    .and_then(|folder| folder.get("uri"))
                    .and_then(Value::as_str)
                {
                    self.root = uri_to_path(folder_uri);
                }
                if self.init_sql_text.is_none()
                    && let Some(init_sql) = params
                        .get("initializationOptions")
                        .and_then(|options| options.get("initSql"))
                        .and_then(Value::as_str)
                {
                    let path = {
                        let raw = Path::new(init_sql);
                        if raw.is_absolute() {
                            raw.to_path_buf()
                        } else {
                            self.root_path().join(raw)
                        }
                    };
                    match fs::read_to_string(&path) {
                        Ok(text) => self.init_sql_text = Some(text),
                        Err(err) => eprintln!(
                            "q2dash-lsp: could not read initSql {}: {err}",
                            path.display()
                        ),
                    }
                }
                respond(
                    writer,
                    json!({
                        "capabilities": server_capabilities(),
                        "serverInfo": {
                            "name": "q2dash-lsp",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                    }),
                );
            }
            "initialized" => {}
            "shutdown" => {
                self.shutdown_requested = true;
                respond(writer, Value::Null);
            }
            "exit" => {
                return Some(if self.shutdown_requested { 0 } else { 1 });
            }
            "textDocument/didOpen" => {
                let document = params.get("textDocument")?;
                let uri = document.get("uri").and_then(Value::as_str)?;
                let text = document
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let version = document.get("version").and_then(Value::as_i64).unwrap_or(0);
                let path = self.document_path(uri);
                self.docs.insert(
                    uri.to_string(),
                    DocumentState {
                        path,
                        version,
                        text,
                        schema: SchemaInfo::default(),
                        last_dashboard: None,
                    },
                );
                self.schedule(uri, Instant::now(), true);
            }
            "textDocument/didChange" => {
                let document = params.get("textDocument")?;
                let uri = document.get("uri").and_then(Value::as_str)?;
                let changes = params.get("contentChanges").and_then(Value::as_array)?;
                let text = changes
                    .last()
                    .and_then(|change| change.get("text"))
                    .and_then(Value::as_str)?;
                let version = document
                    .get("version")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(|| self.docs.get(uri).map(|doc| doc.version + 1).unwrap_or(1));
                if let Some(doc) = self.docs.get_mut(uri) {
                    doc.text = text.to_string();
                    doc.version = version;
                } else {
                    let path = self.document_path(uri);
                    self.docs.insert(
                        uri.to_string(),
                        DocumentState {
                            path,
                            version,
                            text: text.to_string(),
                            schema: SchemaInfo::default(),
                            last_dashboard: None,
                        },
                    );
                }
                self.schedule(uri, Instant::now() + CHANGE_DEBOUNCE, false);
            }
            "textDocument/didSave" => {
                let uri = params
                    .get("textDocument")
                    .and_then(|document| document.get("uri"))
                    .and_then(Value::as_str)?;
                if let Some(text) = params.get("text").and_then(Value::as_str)
                    && let Some(doc) = self.docs.get_mut(uri)
                {
                    doc.text = text.to_string();
                }
                self.schedule(uri, Instant::now(), true);
            }
            "textDocument/didClose" => {
                let uri = params
                    .get("textDocument")
                    .and_then(|document| document.get("uri"))
                    .and_then(Value::as_str)?;
                self.docs.remove(uri);
                self.pending.remove(uri);
                write_to(
                    writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": { "uri": uri, "diagnostics": [] },
                    }),
                );
            }
            "textDocument/completion" => {
                let Some(uri) = params
                    .get("textDocument")
                    .and_then(|document| document.get("uri"))
                    .and_then(Value::as_str)
                else {
                    respond_error(writer, -32602, "missing textDocument.uri".to_string());
                    return None;
                };
                let line = params
                    .get("position")
                    .and_then(|position| position.get("line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let character = params
                    .get("position")
                    .and_then(|position| position.get("character"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let result = match self.docs.get(uri) {
                    Some(doc) => {
                        let base_dir = doc.path.parent().unwrap_or_else(|| Path::new("."));
                        let parsed = parse_dashboard_with_base(&doc.text, base_dir).ok();
                        let dashboard = parsed.as_ref().or(doc.last_dashboard.as_ref());
                        Value::Array(completion::completions(
                            &doc.text,
                            line,
                            character,
                            dashboard,
                            &doc.schema,
                        ))
                    }
                    None => json!([]),
                };
                respond(writer, result);
            }
            "workspace/didChangeWatchedFiles" => {
                let due = Instant::now() + WATCHED_DEBOUNCE;
                for uri in self.docs.keys().cloned().collect::<Vec<_>>() {
                    self.schedule(&uri, due, true);
                }
            }
            "workspace/didChangeConfiguration"
            | "$/cancelRequest"
            | "workspace/didChangeWorkspaceFolders" => {}
            _ => {
                respond_error(writer, -32601, format!("Method not found: {method}"));
            }
        }
        None
    }

    fn handle_analysis(&mut self, result: AnalysisResult, writer: &mut impl Write) {
        let Some(doc) = self.docs.get_mut(&result.uri) else {
            return;
        };
        if doc.version != result.version {
            return;
        }
        if result.dashboard.is_some() {
            if !result.schema.status.is_empty() {
                doc.schema = result.schema;
            }
            doc.last_dashboard = result.dashboard;
        } else if !result.schema.status.is_empty() {
            doc.schema = result.schema;
        }
        publish_diagnostics(writer, &result.uri, result.version, &result.diagnostics);
    }

    fn flush_due_jobs(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.due <= now)
            .map(|(uri, _)| uri.clone())
            .collect();
        for uri in due {
            let Some(pending) = self.pending.remove(&uri) else {
                continue;
            };
            let Some(doc) = self.docs.get(&uri) else {
                continue;
            };
            let _ = self.job_tx.send(Job {
                uri,
                path: doc.path.clone(),
                version: doc.version,
                text: doc.text.clone(),
                init_sql: self.init_sql_text.clone(),
                refresh_schema: pending.refresh_schema,
            });
        }
    }

    fn next_deadline(&self) -> Option<Duration> {
        self.pending
            .values()
            .map(|pending| pending.due.saturating_duration_since(Instant::now()))
            .min()
    }
}

fn spawn_reader(event_tx: Sender<Event>) {
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        loop {
            match read_message(&mut reader) {
                Ok(Some(message)) => {
                    if event_tx.send(Event::Client(Ok(message))).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = event_tx.send(Event::Client(Err(err)));
                    break;
                }
            }
        }
    });
}

fn spawn_worker(job_rx: Receiver<Job>, event_tx: Sender<Event>) {
    thread::spawn(move || {
        let mut cache = WorkerCache::new();
        let mut queue: VecDeque<Job> = VecDeque::new();
        loop {
            let job = match queue.pop_front() {
                Some(job) => job,
                None => match job_rx.recv() {
                    Ok(job) => job,
                    Err(_) => break,
                },
            };
            while let Ok(newer) = job_rx.try_recv() {
                queue.push_back(newer);
            }
            // A newer job for the same document is queued: skip this stale one.
            if queue.iter().any(|queued| queued.uri == job.uri) {
                continue;
            }
            let result = analysis::analyze(
                &job.uri,
                &job.path,
                job.version,
                &job.text,
                job.init_sql.as_deref(),
                job.refresh_schema,
                &mut cache,
            );
            if event_tx.send(Event::Analysis(Box::new(result))).is_err() {
                break;
            }
        }
    });
}

/// Run the language server over stdin/stdout until `exit` or EOF. Returns the
/// process exit code (0 after a normal shutdown, 1 otherwise).
pub fn run_server(options: ServerOptions) -> Result<i32, String> {
    let init_sql_text = match &options.init_sql {
        Some(path) => Some(
            fs::read_to_string(path)
                .map_err(|err| format!("could not read init SQL {}: {err}", path.display()))?,
        ),
        None => None,
    };
    let (event_tx, event_rx) = mpsc::channel::<Event>();
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    spawn_reader(event_tx.clone());
    spawn_worker(job_rx, event_tx);

    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    let mut server = Server::new(init_sql_text, job_tx);
    let exit_code;
    loop {
        server.flush_due_jobs();
        let event = match server.next_deadline() {
            Some(timeout) if timeout.is_zero() => continue,
            Some(timeout) => match event_rx.recv_timeout(timeout) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    exit_code = 0;
                    break;
                }
            },
            None => match event_rx.recv() {
                Ok(event) => event,
                Err(_) => {
                    exit_code = 0;
                    break;
                }
            },
        };
        match event {
            Event::Client(Ok(message)) => {
                if let Some(code) = server.handle_notification_or_request(&message, &mut writer) {
                    exit_code = code;
                    break;
                }
            }
            Event::Client(Err(err)) => {
                eprintln!("q2dash-lsp: {err}");
                write_to(
                    &mut writer,
                    &error_response(Value::Null, -32700, format!("Parse error: {err}")),
                );
            }
            Event::Analysis(result) => server.handle_analysis(*result, &mut writer),
        }
    }
    let _ = writer.flush();
    Ok(exit_code)
}
