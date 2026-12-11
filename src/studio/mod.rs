//! Loopback (`127.0.0.1`) visual RPA Studio workbench (`da studio`).
//!
//! Serves a zero-dependency single-file HTML workbench (`src/studio/studio.html`)
//! backed by standard `da` YAML files, live browser multi-context recording with
//! the on-page Closed Shadow DOM HUD, bidirectional visual step-card <-> YAML
//! editing with live `runner::preflight`, and PII-aware CSV/JSONL preview and
//! column binding.
//!
//! Security boundaries:
//! - Hardcoded `127.0.0.1` loopback bind.
//! - Rejects non-loopback `Host` and `Origin` headers (`403`).
//! - Constant-time 256-bit CSPRNG Bearer token authentication (`401`) on all
//!   `/api/*` and `/ws/studio` routes.
//! - Strict workspace path sandbox: every file read/write resolves canonically
//!   inside `--workspace` and refuses `..` traversal or symlink escape.
//! - Single-active-session state machine (`Idle` / `Recording`) preventing
//!   concurrent recorder collisions, with clean browser teardown on shutdown.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tungstenite::Message;

use crate::core::bundle::FailureBundles;
use crate::core::case::{self, Case, Expectation, LoadedCase, Observation, OverlayRule, Step};
use crate::core::data::{
    self, CheckpointEntry, CheckpointLedger, CheckpointSink, DataFormat, DataSet,
    SecretColumnPolicy,
};
use crate::core::events::{Event, EventBus};
use crate::core::filter::Filters;
use crate::core::paths;
use crate::core::registry::Registry;
use crate::core::report::{CaseReport, CaseStatus, RunOutcome, StepStatus};
use crate::core::runner::{
    self, CancelToken, CaseCompletionSink, FileScope, ProjectScope, RecordWriters, RunConfig,
};
use crate::core::secrets::Secrets;
use crate::core::sha256;
use crate::exit::ExitCode;
use crate::optimize::{self, OptimizeRequest};
use crate::record::browser::{
    BrowserRecordControl, BrowserRecordOptions, ContextRecordSpec, LiveRecordUpdate,
    record_browser_controlled, validate_context_specs,
};
use crate::record::desktop_live::{
    self, DesktopLiveOptions, DesktopLiveUpdate, DesktopScopeFilter, DesktopWindowTarget,
};
use crate::record::mixed::{self, MixedLiveUpdate, MixedRecordOptions};
use crate::session;
use crate::session::live_preview::{
    HttpHead, PrefixedStream, constant_time_eq, generate_bearer_token, is_loopback_authority,
    is_loopback_origin, read_http_head, write_http_json,
};
use crate::session::model_hook::{BuiltinModelSpec, ModelHookSpec};

const STUDIO_HTML: &str = include_str!("studio.html");
const POLL_SLICE: Duration = Duration::from_millis(25);
const WS_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WS_QUEUE: usize = 128;
const MAX_WORKSPACE_SCAN_DEPTH: usize = 3;
const MAX_WORKSPACE_FILES: usize = 200;
const MAX_PREVIEW_ROWS: usize = 8;
const MAX_API_JSON_BODY_BYTES: usize = 256 * 1024;
const MAX_UPLOAD_DATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_UPLOAD_JSON_BODY_BYTES: usize = 3 * 1024 * 1024;
const MAX_CHECKPOINT_ROWS_RETURNED: usize = 500;
const MAX_RUN_PROGRESS_ROWS: usize = 500;
const MAX_RUN_JOBS: usize = 32;
const MAX_RUN_RETRIES: usize = 5;
const DEFAULT_OPTIMIZE_TIMEOUT_MS: u64 = 60_000;
const MIN_OPTIMIZE_TIMEOUT_MS: u64 = 1_000;
const MAX_OPTIMIZE_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_FLOW_FILENAME: &str = "flow.yaml";
const DEFAULT_STUDIO_BUNDLE_DIR: &str = ".da/studio-failures";

/// Configuration for [`StudioServer::start`].
#[derive(Debug, Clone, Default)]
pub struct StudioConfig {
    /// Root workspace directory for loading/saving YAML flows and datasets.
    pub workspace: PathBuf,
    /// Optional initial flow YAML file (relative to `workspace` or inside it).
    pub initial_file: Option<PathBuf>,
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    pub port: u16,
    /// Optional trusted external JSON-RPC 2.0 model hook configured at startup (`--model-hook`).
    pub model_hook: Option<ModelHookSpec>,
    /// Optional default built-in `genai` model configured at startup (`--model`).
    pub model: Option<BuiltinModelSpec>,
}

impl StudioConfig {
    /// Validates workspace existence, initial file confinement, and optional model spec.
    pub fn validate(&self) -> Result<(PathBuf, String), String> {
        if !self.workspace.is_dir() {
            return Err(format!(
                "workspace `{}` does not exist or is not a directory",
                paths::display(&self.workspace)
            ));
        }
        let canonical_ws = fs::canonicalize(&self.workspace).map_err(|err| {
            format!(
                "could not canonicalize workspace `{}`: {err}",
                paths::display(&self.workspace)
            )
        })?;
        let active_rel = match &self.initial_file {
            Some(path) => {
                let resolved = resolve_workspace_path(&canonical_ws, path)?;
                relative_display(&canonical_ws, &resolved)
            }
            None => DEFAULT_FLOW_FILENAME.to_string(),
        };
        if let Some(spec) = &self.model {
            session::validate_builtin_model(spec)?;
        }
        Ok((canonical_ws, active_rel))
    }
}

/// Active recording handle tracked under the single-active-session mutex.
struct ActiveRecording {
    id: u64,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Active zero-token batch run handle tracked under the single-active-session mutex.
struct ActiveRun {
    id: u64,
    cancel: CancelToken,
    handle: Option<JoinHandle<()>>,
}

/// Latest dry-run optimization proposal waiting for explicit user Apply.
#[derive(Debug, Clone)]
struct PendingOptimizeProposal {
    target_path: String,
    base_sha256: String,
    optimized_yaml: String,
}

/// Live batch run progress snapshot kept for late-joining/refreshing UI clients.
#[derive(Debug, Clone, Default)]
struct RunProgressSnapshot {
    run_id: u64,
    path: String,
    data_path: Option<String>,
    checkpoint_path: Option<String>,
    total_rows: usize,
    scheduled_rows: usize,
    skipped_resumed: usize,
    completed: usize,
    passed: usize,
    failed: usize,
    errored: usize,
    active_case: Option<String>,
    active_step: Option<String>,
    rows: Vec<Value>,
}

impl RunProgressSnapshot {
    fn to_json(&self) -> Value {
        json!({
            "run_id": self.run_id,
            "path": self.path,
            "data_path": self.data_path,
            "checkpoint_path": self.checkpoint_path,
            "total_rows": self.total_rows,
            "scheduled_rows": self.scheduled_rows,
            "skipped_resumed": self.skipped_resumed,
            "completed": self.completed,
            "passed": self.passed,
            "failed": self.failed,
            "errored": self.errored,
            "active_case": self.active_case,
            "active_step": self.active_step,
            "rows": self.rows,
        })
    }
}

/// Mutable server state guarded by `Mutex`.
struct StudioRuntime {
    status: String,
    paused: bool,
    active_file: String,
    network_capture_path: Option<String>,
    latest_trace_dir: Option<String>,
    latest_checkpoint_path: Option<String>,
    captured_requests: usize,
    recorded_steps: Vec<Value>,
    active_recording: Option<ActiveRecording>,
    active_run: Option<ActiveRun>,
    next_session_id: u64,
    last_optimize: Option<PendingOptimizeProposal>,
    run_progress: Option<RunProgressSnapshot>,
    latest_run_summary: Option<Value>,
    last_error: Option<String>,
}

struct StudioShared {
    workspace: PathBuf,
    token: String,
    registry: Registry,
    default_model_hook: Option<ModelHookSpec>,
    default_model: Option<BuiltinModelSpec>,
    shutdown: AtomicBool,
    active_clients: AtomicUsize,
    runtime: Mutex<StudioRuntime>,
    ws_subscribers: Mutex<Vec<mpsc::SyncSender<String>>>,
}

impl StudioShared {
    fn broadcast(&self, event: &Value) {
        let Ok(text) = serde_json::to_string(event) else {
            return;
        };
        let mut subs = lock_mutex(&self.ws_subscribers);
        subs.retain(|tx| match tx.try_send(text.clone()) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        });
    }

    fn subscribe_ws(&self) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::sync_channel(MAX_WS_QUEUE);
        let mut subs = lock_mutex(&self.ws_subscribers);
        subs.push(tx);
        rx
    }
}

/// Running loopback `da studio` HTTP + WebSocket server.
pub struct StudioServer {
    addr: SocketAddr,
    shared: Arc<StudioShared>,
    thread: Option<JoinHandle<()>>,
}

impl StudioServer {
    /// Starts the loopback studio workbench server on `127.0.0.1`.
    pub fn start(config: StudioConfig, registry: Registry) -> Result<Self, String> {
        let (workspace, active_file) = config.validate()?;

        let token = generate_bearer_token();
        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, config.port));
        let listener = TcpListener::bind(bind_addr)
            .map_err(|err| format!("could not bind studio server on `{bind_addr}`: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("could not read studio local address: {err}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("could not configure studio listener: {err}"))?;

        let shared = Arc::new(StudioShared {
            workspace,
            token,
            registry,
            default_model_hook: config.model_hook,
            default_model: config.model,
            shutdown: AtomicBool::new(false),
            active_clients: AtomicUsize::new(0),
            runtime: Mutex::new(StudioRuntime {
                status: "idle".to_string(),
                paused: false,
                active_file,
                network_capture_path: None,
                latest_trace_dir: None,
                latest_checkpoint_path: None,
                captured_requests: 0,
                recorded_steps: Vec::new(),
                active_recording: None,
                active_run: None,
                next_session_id: 0,
                last_optimize: None,
                run_progress: None,
                latest_run_summary: None,
                last_error: None,
            }),
            ws_subscribers: Mutex::new(Vec::new()),
        });

        let loop_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("da-studio".to_string())
            .spawn(move || accept_loop(listener, loop_shared))
            .map_err(|err| format!("could not spawn studio server thread: {err}"))?;

        Ok(Self {
            addr,
            shared,
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn http_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// URL carrying the bearer token in the URL fragment (`#token=...`), which
    /// browsers never send in HTTP requests or `Referer` headers.
    pub fn ui_url(&self) -> String {
        format!("http://{}/#token={}", self.addr, self.shared.token)
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws/studio", self.addr)
    }

    pub fn token(&self) -> &str {
        &self.shared.token
    }

    pub fn announcement_json(&self) -> Value {
        let rt = lock_mutex(&self.shared.runtime);
        json!({
            "ok": true,
            "bind": self.addr.to_string(),
            "http_url": self.http_url(),
            "ui_url": self.ui_url(),
            "ws_url": self.ws_url(),
            "token": self.token(),
            "workspace": paths::display(&self.shared.workspace),
            "active_file": rt.active_file,
        })
    }

    /// Stops accepting connections, stops any active recording or batch run cleanly, and joins workers.
    pub fn shutdown(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);

        // Signal any active recording or batch run to stop and join outside the runtime lock.
        let (rec_handle, run_handle) = {
            let mut rt = lock_mutex(&self.shared.runtime);
            let rec = if let Some(mut rec) = rt.active_recording.take() {
                rec.stop_flag.store(true, Ordering::SeqCst);
                rec.handle.take()
            } else {
                None
            };
            let run = if let Some(mut run) = rt.active_run.take() {
                run.cancel.cancel();
                run.handle.take()
            } else {
                None
            };
            (rec, run)
        };
        if let Some(handle) = rec_handle {
            let _ = handle.join();
        }
        if let Some(handle) = run_handle {
            let _ = handle.join();
        }

        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StudioServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Validates that `url` targets `http://127.0.0.1:<port>...` with safe ASCII
/// URL/fragment characters (including Base64URL `-` and `_` token characters)
/// and contains no shell metacharacters.
pub(crate) fn validate_loopback_studio_url(url: &str) -> Result<(), String> {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return Err("refused to open non-loopback or unsafe studio URL".to_string());
    };
    let port_end = rest.find('/').unwrap_or(rest.len());
    let port_str = &rest[..port_end];
    if port_str.is_empty() || port_str.parse::<u16>().is_err() {
        return Err("refused to open non-loopback or unsafe studio URL".to_string());
    }
    if !url.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b':' | b'/' | b'.' | b'#' | b'=' | b'-' | b'_')
    }) {
        return Err("refused to open non-loopback or unsafe studio URL".to_string());
    }
    Ok(())
}

/// Best-effort launcher opening a strictly validated local `http://127.0.0.1:...`
/// Studio URL in the operator's default system browser.
pub fn open_url_in_browser(url: &str) -> Result<(), String> {
    validate_loopback_studio_url(url)?;

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("could not launch browser: {err}"))
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("could not launch browser: {err}"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("could not launch browser: {err}"))
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn accept_loop(listener: TcpListener, shared: Arc<StudioShared>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !shared.shutdown.load(Ordering::Relaxed) {
        workers.retain(|h| !h.is_finished());
        match listener.accept() {
            Ok((stream, _peer)) => {
                let conn_shared = Arc::clone(&shared);
                if let Ok(handle) = thread::Builder::new()
                    .name("da-studio-conn".to_string())
                    .spawn(move || handle_connection(stream, conn_shared))
                {
                    workers.push(handle);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(POLL_SLICE);
            }
            Err(_) => break,
        }
    }
    for handle in workers {
        let _ = handle.join();
    }
}

fn write_http_html(stream: &mut TcpStream, html: &str) {
    let csp = "default-src 'self' 'unsafe-inline' data:; connect-src 'self' ws://127.0.0.1:* ws://localhost:*; img-src 'self' data: blob:;";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: {csp}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn is_bearer_authorized(head: &HttpHead, expected: &str) -> bool {
    head.header("authorization")
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim)
        .is_some_and(|cand| constant_time_eq(cand.as_bytes(), expected.as_bytes()))
}

fn handle_connection(mut stream: TcpStream, shared: Arc<StudioShared>) {
    let Ok(head) = read_http_head(&mut stream) else {
        write_http_json(
            &mut stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "malformed HTTP request" }),
        );
        return;
    };

    if !head.header("host").is_some_and(is_loopback_authority) {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({ "ok": false, "error": "non-loopback Host refused" }),
        );
        return;
    }

    if let Some(origin) = head.header("origin")
        && !is_loopback_origin(origin)
    {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({ "ok": false, "error": "non-loopback Origin refused" }),
        );
        return;
    }

    let (path, query) = match head.target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (head.target.as_str(), None),
    };
    let is_ws_upgrade = head
        .header("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    if !is_ws_upgrade && head.method == "GET" && matches!(path, "/" | "/index.html") {
        write_http_html(&mut stream, STUDIO_HTML);
        return;
    }

    if is_ws_upgrade && path == "/ws/studio" {
        let header_authed = is_bearer_authorized(&head, &shared.token);
        let mut combined = head.raw_head;
        combined.extend_from_slice(&head.extra_bytes);
        let prefixed = PrefixedStream {
            prefix: Cursor::new(combined),
            stream,
        };
        if let Ok(ws) = tungstenite::accept(prefixed) {
            handle_studio_ws(ws, shared, header_authed);
        }
        return;
    }

    if !is_bearer_authorized(&head, &shared.token) {
        write_http_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "ok": false, "error": "missing or invalid bearer token" }),
        );
        return;
    }

    let body = if matches!(head.method.as_str(), "POST" | "PUT") {
        let max_body_bytes = if head.method == "POST" && path == "/api/data/preview" {
            MAX_UPLOAD_JSON_BODY_BYTES
        } else {
            MAX_API_JSON_BODY_BYTES
        };
        match read_optional_json_body_limited(&mut stream, &head, max_body_bytes) {
            Ok(val) => val.unwrap_or_else(|| json!({})),
            Err(msg) => {
                write_http_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        }
    } else {
        json!({})
    };

    match (head.method.as_str(), path) {
        ("GET", "/api/state") => handle_api_state(&mut stream, &shared),
        ("GET", "/api/desktop/windows") => handle_api_desktop_windows(&mut stream),
        ("GET", "/api/flow") => handle_api_flow_get(&mut stream, &shared, query),
        ("PUT", "/api/flow") => handle_api_flow_put(&mut stream, &shared, &body),
        ("POST", "/api/flow/parse") => handle_api_flow_parse(&mut stream, &shared, &body),
        ("POST", "/api/flow/render") => handle_api_flow_render(&mut stream, &shared, &body),
        ("POST", "/api/data/preview") => handle_api_data_preview(&mut stream, &shared, &body),
        ("POST", "/api/record/start") => handle_api_record_start(&mut stream, &shared, &body),
        ("POST", "/api/record/pause") => handle_api_record_pause(&mut stream, &shared, true),
        ("POST", "/api/record/resume") => handle_api_record_pause(&mut stream, &shared, false),
        ("POST", "/api/record/stop") => handle_api_record_stop(&mut stream, &shared),
        ("POST", "/api/optimize") => handle_api_optimize(&mut stream, &shared, &body),
        ("POST", "/api/optimize/apply") => handle_api_optimize_apply(&mut stream, &shared, &body),
        ("POST", "/api/run/start") => handle_api_run_start(&mut stream, &shared, &body),
        ("POST", "/api/run/stop") => handle_api_run_stop(&mut stream, &shared),
        ("GET", "/api/run/checkpoint") => handle_api_run_checkpoint(&mut stream, &shared, query),
        _ => write_http_json(
            &mut stream,
            "404 Not Found",
            &json!({ "ok": false, "error": format!("unknown route `{} {path}`", head.method) }),
        ),
    }
}

fn read_optional_json_body_limited(
    stream: &mut TcpStream,
    head: &HttpHead,
    max_bytes: usize,
) -> Result<Option<Value>, String> {
    let content_length = match head.header("content-length") {
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| "invalid Content-Length header".to_string())?,
        None => 0,
    };
    if content_length == 0 {
        return Ok(None);
    }
    if content_length > max_bytes {
        return Err(format!("request body exceeds {max_bytes} bytes"));
    }
    let mut body = Vec::with_capacity(content_length);
    let take_from_extra = content_length.min(head.extra_bytes.len());
    body.extend_from_slice(&head.extra_bytes[..take_from_extra]);
    let mut buf = [0u8; 8192];
    while body.len() < content_length {
        let want = (content_length - body.len()).min(buf.len());
        let n = stream
            .read(&mut buf[..want])
            .map_err(|error| format!("could not read request body: {error}"))?;
        if n == 0 {
            return Err("truncated request body".to_string());
        }
        body.extend_from_slice(&buf[..n]);
    }
    let value: Value =
        serde_json::from_slice(&body).map_err(|error| format!("invalid JSON body: {error}"))?;
    Ok(Some(value))
}

fn handle_studio_ws(
    mut ws: tungstenite::WebSocket<PrefixedStream>,
    shared: Arc<StudioShared>,
    header_authed: bool,
) {
    let _ = ws.get_ref().stream.set_read_timeout(Some(POLL_SLICE));
    let _ = ws
        .get_ref()
        .stream
        .set_write_timeout(Some(Duration::from_secs(5)));

    if !header_authed {
        let deadline = Instant::now() + WS_AUTH_TIMEOUT;
        let mut authed = false;
        while !shared.shutdown.load(Ordering::Relaxed) && Instant::now() < deadline {
            match ws.read() {
                Ok(Message::Text(text)) => {
                    if let Ok(val) = serde_json::from_str::<Value>(&text)
                        && val.get("type").and_then(Value::as_str) == Some("auth")
                        && let Some(cand) = val.get("token").and_then(Value::as_str)
                        && constant_time_eq(cand.as_bytes(), shared.token.as_bytes())
                    {
                        authed = true;
                        break;
                    }
                    let _ = ws.send(Message::Text(
                        json!({ "type": "error", "message": "unauthorized" })
                            .to_string()
                            .into(),
                    ));
                    let _ = ws.close(None);
                    return;
                }
                Ok(Message::Ping(payload)) => {
                    let _ = ws.send(Message::Pong(payload));
                }
                Ok(Message::Close(_)) => {
                    let _ = ws.close(None);
                    return;
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(err))
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
        }
        if !authed {
            let _ = ws.send(Message::Text(
                json!({ "type": "error", "message": "authentication timed out" })
                    .to_string()
                    .into(),
            ));
            let _ = ws.close(None);
            return;
        }
    }

    shared.active_clients.fetch_add(1, Ordering::SeqCst);
    let rx = shared.subscribe_ws();

    // Send an immediate authenticated state snapshot.
    let initial = json!({
        "type": "ready",
        "state": build_state_payload(&shared),
    });
    if ws.send(Message::Text(initial.to_string().into())).is_err() {
        shared.active_clients.fetch_sub(1, Ordering::SeqCst);
        return;
    }

    while !shared.shutdown.load(Ordering::Relaxed) {
        let mut disconnected = false;
        while let Ok(msg) = rx.try_recv() {
            if ws.send(Message::Text(msg.into())).is_err() {
                disconnected = true;
                break;
            }
        }
        if disconnected {
            break;
        }
        match ws.read() {
            Ok(Message::Ping(payload)) => {
                if ws.send(Message::Pong(payload)).is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) => {
                let _ = ws.close(None);
                break;
            }
            Ok(Message::Text(text)) => {
                if let Ok(val) = serde_json::from_str::<Value>(&text)
                    && val.get("type").and_then(Value::as_str) == Some("ping")
                    && ws
                        .send(Message::Text(json!({ "type": "pong" }).to_string().into()))
                        .is_err()
                {
                    break;
                }
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }

    let _ = ws.close(None);
    shared.active_clients.fetch_sub(1, Ordering::SeqCst);
}

fn build_state_payload(shared: &StudioShared) -> Value {
    let (yaml_files, data_files) = scan_workspace_files(&shared.workspace);
    let rt = lock_mutex(&shared.runtime);
    let model_configured = shared.default_model.is_some()
        || shared.default_model_hook.is_some()
        || std::env::var("DA_MODEL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    let model_label = if let Some(spec) = &shared.default_model {
        Some(spec.model.clone())
    } else if let Some(hook) = &shared.default_model_hook {
        let name = Path::new(&hook.command)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("hook");
        Some(format!("hook:{name}"))
    } else {
        None
    };
    json!({
        "ok": true,
        "status": rt.status,
        "paused": rt.paused,
        "workspace": paths::display(&shared.workspace),
        "active_file": rt.active_file,
        "network_capture_path": rt.network_capture_path,
        "latest_trace_dir": rt.latest_trace_dir,
        "latest_checkpoint_path": rt.latest_checkpoint_path,
        "captured_requests": rt.captured_requests,
        "recorded_steps": rt.recorded_steps,
        "has_pending_optimize": rt.last_optimize.is_some(),
        "run_progress": rt.run_progress.as_ref().map(RunProgressSnapshot::to_json),
        "latest_run_summary": rt.latest_run_summary,
        "last_error": rt.last_error,
        "active_clients": shared.active_clients.load(Ordering::Relaxed),
        "files": yaml_files,
        "data_files": data_files,
        "capabilities": {
            "browser": cfg!(feature = "browser"),
            "desktop": cfg!(all(windows, feature = "desktop")),
            "desktop_live": desktop_live::is_live_desktop_supported(),
            "desktop_live_reason": desktop_live::desktop_live_unavailable_reason(),
            "mixed_live": mixed::is_mixed_recording_supported(),
            "mixed_live_reason": mixed::mixed_recording_unavailable_reason(),
            "ai": cfg!(feature = "ai"),
            "optimize": true,
            "model_configured": model_configured,
            "model_label": model_label,
        },
    })
}

fn handle_api_state(stream: &mut TcpStream, shared: &StudioShared) {
    write_http_json(stream, "200 OK", &build_state_payload(shared));
}

fn handle_api_desktop_windows(stream: &mut TcpStream) {
    let available = desktop_live::is_live_desktop_supported();
    let reason = desktop_live::desktop_live_unavailable_reason();
    let windows = if available {
        desktop_live::enumerate_visible_windows()
    } else {
        Vec::new()
    };
    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": true,
            "available": available,
            "reason": reason,
            "windows": windows,
        }),
    );
}

fn handle_api_flow_get(stream: &mut TcpStream, shared: &StudioShared, query: Option<&str>) {
    let requested = query
        .and_then(|q| parse_query_param(q, "path"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| lock_mutex(&shared.runtime).active_file.clone());

    let resolved = match resolve_workspace_file(&shared.workspace, &requested) {
        Ok(p) => p,
        Err((status, msg)) => {
            write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
            return;
        }
    };
    let rel = relative_display(&shared.workspace, &resolved);

    if !resolved.exists() {
        let starter_yaml = default_starter_yaml(&rel);
        let parsed = parse_and_preflight_yaml(&starter_yaml, &resolved, &shared.registry);
        write_http_json(
            stream,
            "200 OK",
            &json!({
                "ok": true,
                "path": rel,
                "exists": false,
                "yaml": starter_yaml,
                "document": parsed.document,
                "preflight": parsed.preflight,
            }),
        );
        return;
    }

    let raw_yaml = match fs::read_to_string(&resolved) {
        Ok(text) => text,
        Err(err) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": format!("could not read `{rel}`: {err}") }),
            );
            return;
        }
    };

    {
        let mut rt = lock_mutex(&shared.runtime);
        rt.active_file = rel.clone();
    }

    let parsed = parse_and_preflight_yaml(&raw_yaml, &resolved, &shared.registry);
    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": true,
            "path": rel,
            "exists": true,
            "yaml": raw_yaml,
            "document": parsed.document,
            "preflight": parsed.preflight,
        }),
    );
}

fn handle_api_flow_put(stream: &mut TcpStream, shared: &StudioShared, body: &Value) {
    let requested = body
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| lock_mutex(&shared.runtime).active_file.clone());

    let resolved = match resolve_workspace_file(&shared.workspace, &requested) {
        Ok(p) => p,
        Err((status, msg)) => {
            write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
            return;
        }
    };
    let rel = relative_display(&shared.workspace, &resolved);

    let yaml = if let Some(raw) = body.get("yaml").and_then(Value::as_str) {
        normalize_lf(raw)
    } else if let Some(doc_val) = body.get("document") {
        let doc: StudioFlowDocument = match serde_json::from_value(doc_val.clone()) {
            Ok(d) => d,
            Err(err) => {
                write_http_json(
                    stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": format!("invalid flow document: {err}") }),
                );
                return;
            }
        };
        render_flow_document_yaml(&doc)
    } else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "request must include `yaml` or `document`" }),
        );
        return;
    };

    if let Some(parent) = resolved.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        write_http_json(
            stream,
            "500 Internal Server Error",
            &json!({ "ok": false, "error": format!("could not create directory for `{rel}`: {err}") }),
        );
        return;
    }

    if let Err(err) = fs::write(&resolved, yaml.as_bytes()) {
        write_http_json(
            stream,
            "500 Internal Server Error",
            &json!({ "ok": false, "error": format!("could not save `{rel}`: {err}") }),
        );
        return;
    }

    {
        let mut rt = lock_mutex(&shared.runtime);
        rt.active_file = rel.clone();
    }

    let parsed = parse_and_preflight_yaml(&yaml, &resolved, &shared.registry);
    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": true,
            "saved": true,
            "path": rel,
            "yaml": yaml,
            "document": parsed.document,
            "preflight": parsed.preflight,
        }),
    );
}

fn handle_api_flow_parse(stream: &mut TcpStream, shared: &StudioShared, body: &Value) {
    let Some(raw_yaml) = body.get("yaml").and_then(Value::as_str) else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing `yaml` string" }),
        );
        return;
    };
    let active_rel = lock_mutex(&shared.runtime).active_file.clone();
    let fake_path = shared.workspace.join(&active_rel);
    let parsed = parse_and_preflight_yaml(raw_yaml, &fake_path, &shared.registry);
    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": parsed.parse_error.is_none(),
            "parse_error": parsed.parse_error,
            "document": parsed.document,
            "preflight": parsed.preflight,
        }),
    );
}

fn handle_api_flow_render(stream: &mut TcpStream, shared: &StudioShared, body: &Value) {
    let Some(doc_val) = body.get("document") else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing `document` object" }),
        );
        return;
    };
    let doc: StudioFlowDocument = match serde_json::from_value(doc_val.clone()) {
        Ok(d) => d,
        Err(err) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": format!("invalid `document`: {err}") }),
            );
            return;
        }
    };
    let yaml = render_flow_document_yaml(&doc);
    let active_rel = lock_mutex(&shared.runtime).active_file.clone();
    let fake_path = shared.workspace.join(&active_rel);
    let parsed = parse_and_preflight_yaml(&yaml, &fake_path, &shared.registry);
    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": parsed.parse_error.is_none(),
            "parse_error": parsed.parse_error,
            "yaml": yaml,
            "document": parsed.document,
            "preflight": parsed.preflight,
        }),
    );
}

fn handle_api_data_preview(stream: &mut TcpStream, shared: &StudioShared, body: &Value) {
    let explicit_secret_cols: Vec<String> = body
        .get("secret_cols")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let auto_detect = body
        .get("auto_secret_cols")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let policy = match SecretColumnPolicy::new(auto_detect, &explicit_secret_cols) {
        Ok(p) => p,
        Err(msg) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    let (dataset, display_path) = if let Some(raw_content) =
        body.get("content").and_then(Value::as_str)
    {
        if raw_content.len() > MAX_UPLOAD_DATA_BYTES {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": "dataset content exceeds 2 MiB studio upload limit" }),
            );
            return;
        }
        let filename = body
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("dataset.csv");
        let save_to_ws = body.get("save").and_then(Value::as_bool).unwrap_or(false);
        let format = match DataFormat::from_path(Path::new(filename)) {
            Ok(f) => f,
            Err(msg) => {
                write_http_json(
                    stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        };
        let rows = match format {
            DataFormat::Csv => data::parse_csv(raw_content),
            DataFormat::Jsonl => data::parse_jsonl(raw_content),
            DataFormat::Yaml => data::parse_yaml_sequence(raw_content),
        };
        let rows = match rows {
            Ok(r) => r,
            Err(msg) => {
                write_http_json(
                    stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        };
        let saved_rel = if save_to_ws {
            let dest = match resolve_workspace_path(&shared.workspace, Path::new(filename)) {
                Ok(p) => p,
                Err(msg) => {
                    write_http_json(
                        stream,
                        "403 Forbidden",
                        &json!({ "ok": false, "error": msg }),
                    );
                    return;
                }
            };
            if let Some(parent) = dest.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = fs::create_dir_all(parent)
            {
                write_http_json(
                    stream,
                    "500 Internal Server Error",
                    &json!({ "ok": false, "error": format!("could not create directory: {err}") }),
                );
                return;
            }
            if let Err(err) = fs::write(&dest, normalize_lf(raw_content).as_bytes()) {
                write_http_json(
                    stream,
                    "500 Internal Server Error",
                    &json!({ "ok": false, "error": format!("could not save dataset: {err}") }),
                );
                return;
            }
            relative_display(&shared.workspace, &dest)
        } else {
            filename.to_string()
        };
        (
            DataSet {
                path: PathBuf::from(&saved_rel),
                format,
                rows,
            },
            saved_rel,
        )
    } else if let Some(rel_path) = body.get("path").and_then(Value::as_str) {
        let resolved = match resolve_workspace_path(&shared.workspace, Path::new(rel_path)) {
            Ok(p) => p,
            Err(msg) => {
                write_http_json(
                    stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        };
        let rel = relative_display(&shared.workspace, &resolved);
        match data::load_dataset(&resolved) {
            Ok(ds) => (ds, rel),
            Err(msg) => {
                write_http_json(
                    stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        }
    } else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "provide either `path` or `content` + `filename`" }),
        );
        return;
    };

    let mut secrets = Secrets::new();
    policy.register_dataset_secrets(&dataset, &mut secrets);

    let mut col_names = BTreeSet::new();
    for row in &dataset.rows {
        for key in row.values.keys() {
            col_names.insert(key.clone());
        }
    }
    let columns: Vec<Value> = col_names
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "secret": policy.is_secret_column(name),
            })
        })
        .collect();

    let preview_rows: Vec<Value> = dataset
        .rows
        .iter()
        .take(MAX_PREVIEW_ROWS)
        .map(|row| {
            let mut obj = Map::new();
            for col in &col_names {
                let val = row.values.get(col).map(String::as_str).unwrap_or("");
                let display = if policy.is_secret_column(col) {
                    if val.is_empty() {
                        String::new()
                    } else {
                        "***".to_string()
                    }
                } else {
                    secrets.redact(val)
                };
                obj.insert(col.clone(), Value::String(display));
            }
            json!({
                "row_index": row.row_index,
                "values": Value::Object(obj),
            })
        })
        .collect();

    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": true,
            "path": display_path,
            "row_count": dataset.rows.len(),
            "columns": columns,
            "preview_rows": preview_rows,
        }),
    );
}

#[derive(Debug, Deserialize)]
struct RecordStartRequest {
    #[serde(default = "default_record_mode")]
    mode: String,
    #[serde(default)]
    contexts: Vec<RecordContextInput>,
    #[serde(default)]
    desktop_scope: Option<String>,
    #[serde(default)]
    desktop_windows: Vec<DesktopWindowTarget>,
    #[serde(default)]
    out_path: Option<String>,
    #[serde(default)]
    case_name: Option<String>,
    #[serde(default)]
    capture_network: Option<String>,
    #[serde(default)]
    headless: bool,
    #[serde(default)]
    show_hud: Option<bool>,
    #[serde(default)]
    keep_open: bool,
    #[serde(default)]
    max_events: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn default_record_mode() -> String {
    "browser".to_string()
}

#[derive(Debug, Deserialize)]
struct RecordContextInput {
    name: String,
    #[serde(default = "default_context_mode")]
    mode: String,
    url: String,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    connect: Option<String>,
}

fn default_context_mode() -> String {
    "url".to_string()
}

fn parse_studio_record_contexts(
    contexts: &[RecordContextInput],
) -> Result<Vec<ContextRecordSpec>, String> {
    if contexts.is_empty() {
        return Err("at least one browser context is required".to_string());
    }
    let mut specs = Vec::with_capacity(contexts.len());
    for item in contexts {
        let name = item.name.trim().to_string();
        let url = item.url.trim().to_string();
        if url.is_empty() {
            return Err(format!("context `{name}` requires a starting URL"));
        }
        let spec = match item.mode.trim() {
            "" | "url" => ContextRecordSpec {
                name,
                url,
                connect: None,
                profile: None,
                incognito: false,
            },
            "incognito" => ContextRecordSpec {
                name,
                url,
                connect: None,
                profile: None,
                incognito: true,
            },
            "profile" => {
                let profile = item
                    .profile
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if profile.is_none() {
                    return Err(format!(
                        "context `{name}` in `profile` mode requires a profile name"
                    ));
                }
                ContextRecordSpec {
                    name,
                    url,
                    connect: None,
                    profile,
                    incognito: false,
                }
            }
            "connect" | "connect+incognito" => {
                let connect = item
                    .connect
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if connect.is_none() {
                    return Err(format!(
                        "context `{name}` in `{}` mode requires a DevTools `connect` endpoint",
                        item.mode
                    ));
                }
                ContextRecordSpec {
                    name,
                    url,
                    connect,
                    profile: None,
                    incognito: item.mode.trim() == "connect+incognito",
                }
            }
            other => {
                return Err(format!(
                    "unknown context mode `{other}`; use url, incognito, profile, connect, or connect+incognito"
                ));
            }
        };
        specs.push(spec);
    }
    validate_context_specs(&specs)?;
    Ok(specs)
}

fn parse_studio_desktop_scope(
    scope_mode: Option<&str>,
    desktop_windows: Vec<DesktopWindowTarget>,
) -> Result<DesktopScopeFilter, String> {
    let mut scope = DesktopScopeFilter::default();
    // Always exclude `da studio` itself so clicking Pause / Stop never records a spurious step.
    scope.exclude_title_substrings.push("da studio".to_string());
    match scope_mode.map(str::trim).unwrap_or("all") {
        "" | "all" => Ok(scope),
        "selected" => {
            if desktop_windows.is_empty() {
                return Err(
                    "`desktop_scope: \"selected\"` requires at least one entry in `desktop_windows`"
                        .to_string(),
                );
            }
            let has_empty_entry = desktop_windows.iter().any(|t| {
                t.hwnd.unwrap_or(0) == 0
                    && t.executable
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                    && t.title_contains
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
            });
            if has_empty_entry {
                return Err(
                    "every `desktop_windows` entry must specify `hwnd`, `executable`, or `title_contains`"
                        .to_string(),
                );
            }
            scope.allow_targets = desktop_windows;
            Ok(scope)
        }
        other => Err(format!(
            "invalid `desktop_scope` `{other}`; expected `all` or `selected`"
        )),
    }
}

fn handle_api_record_start(stream: &mut TcpStream, shared: &Arc<StudioShared>, body: &Value) {
    let req: RecordStartRequest = match serde_json::from_value(body.clone()) {
        Ok(r) => r,
        Err(err) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": format!("invalid record start request: {err}") }),
            );
            return;
        }
    };
    match req.mode.trim() {
        "" | "browser" => {}
        "desktop" => {
            handle_api_record_start_desktop(stream, shared, req);
            return;
        }
        "mixed" => {
            handle_api_record_start_mixed(stream, shared, req);
            return;
        }
        other => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": format!("unsupported recording mode `{other}`; expected `browser`, `desktop`, or `mixed`") }),
            );
            return;
        }
    }
    let specs = match parse_studio_record_contexts(&req.contexts) {
        Ok(s) => s,
        Err(msg) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    let out_rel = req
        .out_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| lock_mutex(&shared.runtime).active_file.clone());
    let out_resolved = match resolve_workspace_file(&shared.workspace, &out_rel) {
        Ok(p) => p,
        Err((status, msg)) => {
            write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
            return;
        }
    };
    let out_display = relative_display(&shared.workspace, &out_resolved);

    let capture_net_resolved = match req
        .capture_network
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match resolve_workspace_file(&shared.workspace, raw) {
            Ok(p) => Some(p),
            Err((status, msg)) => {
                write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
                return;
            }
        },
        None => None,
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));

    // Enforce single-active-session invariant atomically and register control flags
    // before spawning the worker so pause/stop and fast-exit cleanup never race.
    let rec_id = {
        let mut rt = lock_mutex(&shared.runtime);
        if rt.status != "idle" {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": format!("studio is busy (`{}`); stop the current session first", rt.status) }),
            );
            return;
        }
        rt.next_session_id = rt.next_session_id.wrapping_add(1);
        let id = rt.next_session_id;
        rt.status = "recording".to_string();
        rt.paused = false;
        rt.active_file = out_display.clone();
        rt.recorded_steps.clear();
        rt.captured_requests = 0;
        rt.last_error = None;
        rt.network_capture_path = capture_net_resolved
            .as_ref()
            .map(|p| relative_display(&shared.workspace, p));
        rt.active_recording = Some(ActiveRecording {
            id,
            stop_flag: Arc::clone(&stop_flag),
            paused_flag: Arc::clone(&paused_flag),
            handle: None,
        });
        id
    };

    let options = if specs.len() == 1 && !specs[0].incognito && specs[0].name == "default" {
        BrowserRecordOptions {
            url: specs[0].url.clone(),
            connect: specs[0].connect.clone(),
            profile: specs[0].profile.clone(),
            case_name: req.case_name,
            out_path: Some(out_resolved.clone()),
            capture_network: capture_net_resolved.clone(),
            headless: req.headless,
            show_hud: Some(req.show_hud.unwrap_or(!req.headless)),
            keep_open: req.keep_open,
            max_events: req.max_events,
            timeout_ms: req.timeout_ms,
            quiet: true,
            ..BrowserRecordOptions::default()
        }
    } else {
        BrowserRecordOptions {
            contexts: specs,
            case_name: req.case_name,
            out_path: Some(out_resolved.clone()),
            capture_network: capture_net_resolved.clone(),
            headless: req.headless,
            show_hud: Some(req.show_hud.unwrap_or(!req.headless)),
            keep_open: req.keep_open,
            max_events: req.max_events,
            timeout_ms: req.timeout_ms,
            quiet: true,
            ..BrowserRecordOptions::default()
        }
    };

    let worker_shared = Arc::clone(shared);
    let worker_stop = Arc::clone(&stop_flag);
    let worker_paused = Arc::clone(&paused_flag);
    let out_rel_worker = out_display.clone();

    let cb_shared = Arc::clone(shared);
    let on_update: Arc<dyn Fn(LiveRecordUpdate) + Send + Sync> =
        Arc::new(move |update| match &update {
            LiveRecordUpdate::State {
                status,
                paused,
                step_count,
                captured_requests,
            } => {
                {
                    let mut rt = lock_mutex(&cb_shared.runtime);
                    rt.paused = *paused;
                    rt.captured_requests = *captured_requests;
                }
                cb_shared.broadcast(&json!({
                    "type": "record.state",
                    "status": status,
                    "paused": paused,
                    "step_count": step_count,
                    "captured_requests": captured_requests,
                }));
            }
            LiveRecordUpdate::Step {
                index,
                context,
                summary,
                step_count,
                captured_requests,
            } => {
                let step_item = json!({
                    "index": index,
                    "context": context,
                    "summary": summary,
                });
                {
                    let mut rt = lock_mutex(&cb_shared.runtime);
                    rt.recorded_steps.push(step_item.clone());
                    rt.captured_requests = *captured_requests;
                }
                cb_shared.broadcast(&json!({
                    "type": "record.event",
                    "step": step_item,
                    "step_count": step_count,
                    "captured_requests": captured_requests,
                }));
            }
        });

    let control = BrowserRecordControl {
        stop_flag: worker_stop,
        paused_flag: worker_paused,
        on_update: Some(on_update),
        disable_stdin_stop: true,
        ..BrowserRecordControl::default()
    };

    let spawn_res = thread::Builder::new()
        .name("da-studio-record".to_string())
        .spawn(move || {
            let outcome = record_browser_controlled(&options, Some(control));
            match outcome {
                Ok(result) => {
                    let parsed = parse_and_preflight_yaml(
                        &result.yaml,
                        &out_resolved,
                        &worker_shared.registry,
                    );
                    let net_rel = result
                        .network_capture_path
                        .as_deref()
                        .map(|p| relative_display(&worker_shared.workspace, p));
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                            rt.status = "idle".to_string();
                            rt.paused = false;
                            rt.active_recording = None;
                        }
                        rt.captured_requests = result.captured_requests;
                        rt.network_capture_path = net_rel.clone();
                        rt.last_error = None;
                    }
                    worker_shared.broadcast(&json!({
                        "type": "record.finished",
                        "ok": true,
                        "path": out_rel_worker,
                        "step_count": result.step_count,
                        "captured_requests": result.captured_requests,
                        "network_capture_path": net_rel,
                        "required_env_vars": result.required_env_vars,
                        "yaml": result.yaml,
                        "document": parsed.document,
                        "preflight": parsed.preflight,
                    }));
                }
                Err(message) => {
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                            rt.status = "idle".to_string();
                            rt.paused = false;
                            rt.active_recording = None;
                        }
                        rt.last_error = Some(message.clone());
                    }
                    worker_shared.broadcast(&json!({
                        "type": "record.error",
                        "ok": false,
                        "error": message,
                    }));
                }
            }
        });

    match spawn_res {
        Ok(handle) => {
            let mut early_finished_handle = None;
            {
                let mut rt = lock_mutex(&shared.runtime);
                if let Some(rec) = &mut rt.active_recording
                    && rec.id == rec_id
                {
                    rec.handle = Some(handle);
                } else {
                    early_finished_handle = Some(handle);
                }
            }
            if let Some(done) = early_finished_handle {
                let _ = done.join();
            }
            write_http_json(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "status": "recording",
                    "out_path": out_display,
                }),
            );
        }
        Err(err) => {
            let mut rt = lock_mutex(&shared.runtime);
            if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                rt.status = "idle".to_string();
                rt.paused = false;
                rt.active_recording = None;
            }
            write_http_json(
                stream,
                "500 Internal Server Error",
                &json!({ "ok": false, "error": format!("could not spawn recorder thread: {err}") }),
            );
        }
    }
}

fn handle_api_record_start_desktop(
    stream: &mut TcpStream,
    shared: &Arc<StudioShared>,
    req: RecordStartRequest,
) {
    if !desktop_live::is_live_desktop_supported() {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({
                "ok": false,
                "error": desktop_live::desktop_live_unavailable_reason()
                    .unwrap_or("live native desktop recording is unavailable on this build"),
            }),
        );
        return;
    }

    let scope = match parse_studio_desktop_scope(req.desktop_scope.as_deref(), req.desktop_windows)
    {
        Ok(s) => s,
        Err(msg) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    let out_rel_raw = req
        .out_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| lock_mutex(&shared.runtime).active_file.clone());
    let (out_resolved, assets_dir) =
        match resolve_studio_desktop_output_and_assets(&shared.workspace, &out_rel_raw) {
            Ok(pair) => pair,
            Err((status, msg)) => {
                write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
                return;
            }
        };
    let out_display = relative_display(&shared.workspace, &out_resolved);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));

    let rec_id = {
        let mut rt = lock_mutex(&shared.runtime);
        if rt.status != "idle" {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": format!("studio is busy (`{}`); stop the current session first", rt.status) }),
            );
            return;
        }
        rt.next_session_id = rt.next_session_id.wrapping_add(1);
        let id = rt.next_session_id;
        rt.status = "recording".to_string();
        rt.paused = false;
        rt.active_file = out_display.clone();
        rt.recorded_steps.clear();
        rt.captured_requests = 0;
        rt.last_error = None;
        rt.network_capture_path = None;
        rt.active_recording = Some(ActiveRecording {
            id,
            stop_flag: Arc::clone(&stop_flag),
            paused_flag: Arc::clone(&paused_flag),
            handle: None,
        });
        id
    };

    let worker_shared = Arc::clone(shared);
    let update_shared = Arc::clone(shared);
    let out_rel_worker = out_display.clone();
    let options = DesktopLiveOptions {
        launch_command: Vec::new(),
        scope,
        case_name: req.case_name,
        out_path: Some(out_resolved.clone()),
        assets_dir: Some(assets_dir),
        max_events: req.max_events,
        timeout_ms: req.timeout_ms,
        quiet: true,
        stop_flag: Some(stop_flag),
        paused_flag: Some(paused_flag),
        on_update: Some(Arc::new(move |update: DesktopLiveUpdate| {
            if let Some(warning) = update.warning {
                update_shared.broadcast(&json!({
                    "type": "record.warning",
                    "rec_id": rec_id,
                    "warning": warning,
                    "step_count": update.step_count,
                }));
                return;
            }
            if let Some(summary) = update.step_summary {
                let entry = json!({
                    "index": update.step_count,
                    "context": "desktop",
                    "kind": summary.get("kind").cloned().unwrap_or_else(|| json!("desktop")),
                    "summary": summary.get("summary").cloned().unwrap_or_else(|| json!("桌面操作")),
                    "visual_fallback": summary.get("visual_fallback").cloned().unwrap_or(json!(false)),
                });
                {
                    let mut rt = lock_mutex(&update_shared.runtime);
                    rt.paused = update.paused;
                    rt.recorded_steps.push(entry.clone());
                }
                update_shared.broadcast(&json!({
                    "type": "record.event",
                    "rec_id": rec_id,
                    "step": entry,
                    "step_count": update.step_count,
                    "captured_requests": 0,
                    "paused": update.paused,
                }));
            } else {
                {
                    let mut rt = lock_mutex(&update_shared.runtime);
                    rt.paused = update.paused;
                }
                update_shared.broadcast(&json!({
                    "type": "record.state",
                    "rec_id": rec_id,
                    "status": if update.paused { "paused" } else { "recording" },
                    "paused": update.paused,
                    "step_count": update.step_count,
                    "captured_requests": 0,
                }));
            }
        })),
        ..DesktopLiveOptions::default()
    };

    let spawn_res = thread::Builder::new()
        .name("da-studio-desktop-rec".to_string())
        .spawn(move || {
            worker_shared.broadcast(&json!({
                "type": "record.state",
                "rec_id": rec_id,
                "status": "recording",
                "mode": "desktop",
                "paused": false,
                "step_count": 0,
                "captured_requests": 0,
            }));

            match desktop_live::record_desktop_live(&options) {
                Ok(result) => {
                    let parsed = parse_and_preflight_yaml(
                        &result.yaml,
                        &out_resolved,
                        &worker_shared.registry,
                    );
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                            rt.status = "idle".to_string();
                            rt.paused = false;
                            rt.active_recording = None;
                        }
                        rt.last_error = None;
                    }
                    worker_shared.broadcast(&json!({
                        "type": "record.finished",
                        "rec_id": rec_id,
                        "ok": true,
                        "mode": "desktop",
                        "path": out_rel_worker,
                        "step_count": result.step_count,
                        "captured_requests": 0,
                        "network_capture_path": Value::Null,
                        "required_env_vars": result.required_env_vars,
                        "yaml": result.yaml,
                        "document": parsed.document,
                        "preflight": parsed.preflight,
                    }));
                }
                Err(message) => {
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                            rt.status = "idle".to_string();
                            rt.paused = false;
                            rt.active_recording = None;
                        }
                        rt.last_error = Some(message.clone());
                    }
                    worker_shared.broadcast(&json!({
                        "type": "record.error",
                        "rec_id": rec_id,
                        "ok": false,
                        "error": message,
                    }));
                }
            }
        });

    match spawn_res {
        Ok(handle) => {
            let mut early_finished_handle = None;
            {
                let mut rt = lock_mutex(&shared.runtime);
                if let Some(rec) = &mut rt.active_recording
                    && rec.id == rec_id
                {
                    rec.handle = Some(handle);
                } else {
                    early_finished_handle = Some(handle);
                }
            }
            if let Some(done) = early_finished_handle {
                let _ = done.join();
                let last_err = lock_mutex(&shared.runtime).last_error.clone();
                write_http_json(
                    stream,
                    "200 OK",
                    &json!({
                        "ok": last_err.is_none(),
                        "status": "idle",
                        "rec_id": rec_id,
                        "mode": "desktop",
                        "out_path": out_display,
                        "error": last_err,
                    }),
                );
                return;
            }
            write_http_json(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "status": "recording",
                    "rec_id": rec_id,
                    "mode": "desktop",
                    "out_path": out_display,
                }),
            );
        }
        Err(err) => {
            let mut rt = lock_mutex(&shared.runtime);
            if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                rt.status = "idle".to_string();
                rt.paused = false;
                rt.active_recording = None;
            }
            write_http_json(
                stream,
                "500 Internal Server Error",
                &json!({ "ok": false, "error": format!("could not spawn desktop recorder thread: {err}") }),
            );
        }
    }
}

fn handle_api_record_start_mixed(
    stream: &mut TcpStream,
    shared: &Arc<StudioShared>,
    req: RecordStartRequest,
) {
    if !mixed::is_mixed_recording_supported() {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({
                "ok": false,
                "error": mixed::mixed_recording_unavailable_reason()
                    .unwrap_or("live browser + desktop mixed recording is unavailable on this build"),
            }),
        );
        return;
    }

    let specs = match parse_studio_record_contexts(&req.contexts) {
        Ok(s) => s,
        Err(msg) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };
    let scope = match parse_studio_desktop_scope(req.desktop_scope.as_deref(), req.desktop_windows)
    {
        Ok(s) => s,
        Err(msg) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    let out_rel_raw = req
        .out_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| lock_mutex(&shared.runtime).active_file.clone());
    let (out_resolved, assets_dir) =
        match resolve_studio_desktop_output_and_assets(&shared.workspace, &out_rel_raw) {
            Ok(pair) => pair,
            Err((status, msg)) => {
                write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
                return;
            }
        };
    let out_display = relative_display(&shared.workspace, &out_resolved);

    let capture_net_resolved = match req
        .capture_network
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match resolve_workspace_file(&shared.workspace, raw) {
            Ok(p) => Some(p),
            Err((status, msg)) => {
                write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
                return;
            }
        },
        None => None,
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));

    let rec_id = {
        let mut rt = lock_mutex(&shared.runtime);
        if rt.status != "idle" {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": format!("studio is busy (`{}`); stop the current session first", rt.status) }),
            );
            return;
        }
        rt.next_session_id = rt.next_session_id.wrapping_add(1);
        let id = rt.next_session_id;
        rt.status = "recording".to_string();
        rt.paused = false;
        rt.active_file = out_display.clone();
        rt.recorded_steps.clear();
        rt.captured_requests = 0;
        rt.last_error = None;
        rt.network_capture_path = capture_net_resolved
            .as_ref()
            .map(|p| relative_display(&shared.workspace, p));
        rt.active_recording = Some(ActiveRecording {
            id,
            stop_flag: Arc::clone(&stop_flag),
            paused_flag: Arc::clone(&paused_flag),
            handle: None,
        });
        id
    };

    let worker_shared = Arc::clone(shared);
    let update_shared = Arc::clone(shared);
    let out_rel_worker = out_display.clone();
    let options = MixedRecordOptions {
        url: String::new(),
        contexts: specs,
        connect: None,
        profile: None,
        capture_network: capture_net_resolved,
        headless: req.headless,
        show_hud: Some(req.show_hud.unwrap_or(true)),
        keep_open: req.keep_open,
        desktop_launch: Vec::new(),
        desktop_scope: scope,
        exclude_title_substrings: vec!["da studio".to_string()],
        case_name: req.case_name,
        out_path: Some(out_resolved.clone()),
        assets_dir: Some(assets_dir),
        max_events: req.max_events,
        timeout_ms: req.timeout_ms,
        quiet: true,
        disable_stdin_stop: true,
        stop_flag: Some(stop_flag),
        paused_flag: Some(paused_flag),
        on_update: Some(Arc::new(move |update: MixedLiveUpdate| match update {
            MixedLiveUpdate::Warning {
                warning,
                step_count,
                ..
            } => {
                update_shared.broadcast(&json!({
                    "type": "record.warning",
                    "rec_id": rec_id,
                    "warning": warning,
                    "step_count": step_count,
                }));
            }
            MixedLiveUpdate::Step {
                index,
                context,
                kind,
                summary,
                visual_fallback,
                step_count,
                captured_requests,
                paused,
            } => {
                let entry =
                    mixed::mixed_step_to_ws_json(index, &context, &kind, &summary, visual_fallback);
                {
                    let mut rt = lock_mutex(&update_shared.runtime);
                    rt.paused = paused;
                    rt.captured_requests = captured_requests;
                    rt.recorded_steps.push(entry.clone());
                }
                update_shared.broadcast(&json!({
                    "type": "record.event",
                    "rec_id": rec_id,
                    "step": entry,
                    "step_count": step_count,
                    "captured_requests": captured_requests,
                    "paused": paused,
                }));
            }
            MixedLiveUpdate::State {
                status,
                paused,
                step_count,
                captured_requests,
            } => {
                {
                    let mut rt = lock_mutex(&update_shared.runtime);
                    rt.paused = paused;
                    rt.captured_requests = captured_requests;
                }
                update_shared.broadcast(&json!({
                    "type": "record.state",
                    "rec_id": rec_id,
                    "status": status,
                    "mode": "mixed",
                    "paused": paused,
                    "step_count": step_count,
                    "captured_requests": captured_requests,
                }));
            }
        })),
    };

    let spawn_res = thread::Builder::new()
        .name("da-studio-mixed-rec".to_string())
        .spawn(move || {
            worker_shared.broadcast(&json!({
                "type": "record.state",
                "rec_id": rec_id,
                "status": "recording",
                "mode": "mixed",
                "paused": false,
                "step_count": 0,
                "captured_requests": 0,
            }));
            match mixed::record_mixed(&options) {
                Ok(result) => {
                    let parsed = parse_and_preflight_yaml(
                        &result.yaml,
                        &out_resolved,
                        &worker_shared.registry,
                    );
                    let net_rel = result
                        .network_capture_path
                        .as_deref()
                        .map(|p| relative_display(&worker_shared.workspace, p));
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                            rt.status = "idle".to_string();
                            rt.paused = false;
                            rt.active_recording = None;
                        }
                        rt.captured_requests = result.captured_requests;
                        rt.network_capture_path = net_rel.clone();
                        rt.last_error = None;
                    }
                    worker_shared.broadcast(&json!({
                        "type": "record.finished",
                        "rec_id": rec_id,
                        "ok": true,
                        "mode": "mixed",
                        "path": out_rel_worker,
                        "step_count": result.step_count,
                        "captured_requests": result.captured_requests,
                        "network_capture_path": net_rel,
                        "required_env_vars": result.required_env_vars,
                        "yaml": result.yaml,
                        "document": parsed.document,
                        "preflight": parsed.preflight,
                    }));
                }
                Err(message) => {
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                            rt.status = "idle".to_string();
                            rt.paused = false;
                            rt.active_recording = None;
                        }
                        rt.last_error = Some(message.clone());
                    }
                    worker_shared.broadcast(&json!({
                        "type": "record.error",
                        "rec_id": rec_id,
                        "ok": false,
                        "error": message,
                    }));
                }
            }
        });

    match spawn_res {
        Ok(handle) => {
            let mut early_finished_handle = None;
            {
                let mut rt = lock_mutex(&shared.runtime);
                if let Some(rec) = &mut rt.active_recording
                    && rec.id == rec_id
                {
                    rec.handle = Some(handle);
                } else {
                    early_finished_handle = Some(handle);
                }
            }
            if let Some(done) = early_finished_handle {
                let _ = done.join();
                let last_err = lock_mutex(&shared.runtime).last_error.clone();
                write_http_json(
                    stream,
                    "200 OK",
                    &json!({
                        "ok": last_err.is_none(),
                        "status": "idle",
                        "rec_id": rec_id,
                        "mode": "mixed",
                        "out_path": out_display,
                        "error": last_err,
                    }),
                );
                return;
            }
            write_http_json(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "status": "recording",
                    "rec_id": rec_id,
                    "mode": "mixed",
                    "out_path": out_display,
                }),
            );
        }
        Err(err) => {
            let mut rt = lock_mutex(&shared.runtime);
            if rt.active_recording.as_ref().is_some_and(|r| r.id == rec_id) {
                rt.status = "idle".to_string();
                rt.paused = false;
                rt.active_recording = None;
            }
            write_http_json(
                stream,
                "500 Internal Server Error",
                &json!({ "ok": false, "error": format!("could not spawn mixed recorder thread: {err}") }),
            );
        }
    }
}

fn handle_api_record_pause(stream: &mut TcpStream, shared: &StudioShared, pause: bool) {
    let mut rt = lock_mutex(&shared.runtime);
    let Some(rec) = &rt.active_recording else {
        write_http_json(
            stream,
            "409 Conflict",
            &json!({ "ok": false, "error": "no active recording session" }),
        );
        return;
    };
    rec.paused_flag.store(pause, Ordering::SeqCst);
    rt.paused = pause;
    let step_count = rt.recorded_steps.len();
    let captured_requests = rt.captured_requests;
    drop(rt);

    shared.broadcast(&json!({
        "type": "record.state",
        "status": "recording",
        "paused": pause,
        "step_count": step_count,
        "captured_requests": captured_requests,
    }));
    write_http_json(stream, "200 OK", &json!({ "ok": true, "paused": pause }));
}

fn handle_api_record_stop(stream: &mut TcpStream, shared: &StudioShared) {
    let rt = lock_mutex(&shared.runtime);
    let Some(rec) = &rt.active_recording else {
        write_http_json(
            stream,
            "409 Conflict",
            &json!({ "ok": false, "error": "no active recording session" }),
        );
        return;
    };
    rec.stop_flag.store(true, Ordering::SeqCst);
    drop(rt);
    write_http_json(stream, "200 OK", &json!({ "ok": true, "stopping": true }));
}

/// Validates HTTP JSON payload fields for `POST /api/optimize` so untrusted HTTP
/// callers cannot inject arbitrary external `model_hook` commands or raw `api_key`
/// secrets over the loopback API.
pub(crate) fn validate_optimize_http_payload(body: &Value) -> Result<(), String> {
    if let Some(obj) = body.as_object() {
        if let Some(hook) = obj.get("model_hook")
            && !hook.is_null()
        {
            return Err(
                "`model_hook` cannot be supplied over HTTP; configure `--model-hook` at `da studio` startup"
                    .to_string(),
            );
        }
        if let Some(raw_key) = obj.get("api_key")
            && !raw_key.is_null()
            && raw_key.as_str().is_none_or(|s| !s.trim().is_empty())
        {
            return Err(
                "raw `api_key` is forbidden over HTTP; pass `api_key_env` naming an environment variable"
                    .to_string(),
            );
        }
    }
    Ok(())
}

struct OptimizeStatusGuard<'a> {
    shared: &'a StudioShared,
}

impl Drop for OptimizeStatusGuard<'_> {
    fn drop(&mut self) {
        let mut reset = false;
        {
            let mut rt = lock_mutex(&self.shared.runtime);
            if rt.status == "optimizing" {
                rt.status = "idle".to_string();
                reset = true;
            }
        }
        if reset {
            self.shared.broadcast(&json!({
                "type": "optimize.state",
                "status": "idle",
            }));
        }
    }
}

fn non_empty_opt(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn handle_api_optimize(stream: &mut TcpStream, shared: &Arc<StudioShared>, body: &Value) {
    if let Err(msg) = validate_optimize_http_payload(body) {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": msg }),
        );
        return;
    }

    let req_path = non_empty_opt(body, "path")
        .unwrap_or_else(|| lock_mutex(&shared.runtime).active_file.clone());
    let resolved_case = match resolve_workspace_path(&shared.workspace, Path::new(&req_path)) {
        Ok(p) => p,
        Err(msg) => {
            write_http_json(
                stream,
                "403 Forbidden",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };
    if !resolved_case.is_file() {
        write_http_json(
            stream,
            "404 Not Found",
            &json!({
                "ok": false,
                "error": format!("flow file `{}` does not exist; save it first", relative_display(&shared.workspace, &resolved_case))
            }),
        );
        return;
    }
    let case_rel = relative_display(&shared.workspace, &resolved_case);

    let network_path = match non_empty_opt(body, "network_path") {
        Some(raw) => match resolve_workspace_path(&shared.workspace, Path::new(&raw)) {
            Ok(p) => {
                if !p.is_file() {
                    write_http_json(
                        stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": format!("network capture file `{raw}` does not exist") }),
                    );
                    return;
                }
                Some(p)
            }
            Err(msg) => {
                write_http_json(
                    stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        },
        None => None,
    };

    let trace_dir = match non_empty_opt(body, "trace_dir") {
        Some(raw) => match resolve_workspace_path(&shared.workspace, Path::new(&raw)) {
            Ok(p) => {
                if !p.is_dir() {
                    write_http_json(
                        stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": format!("trace directory `{raw}` does not exist or is not a directory") }),
                    );
                    return;
                }
                Some(p)
            }
            Err(msg) => {
                write_http_json(
                    stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        },
        None => None,
    };

    let (model_hook, model_spec) = if let Some(model_name) = non_empty_opt(body, "model") {
        let spec = BuiltinModelSpec {
            model: model_name,
            adapter: non_empty_opt(body, "adapter"),
            endpoint: non_empty_opt(body, "endpoint"),
            api_key_env: non_empty_opt(body, "api_key_env"),
            reasoning_effort: non_empty_opt(body, "reasoning_effort"),
            coord_mode: None,
        };
        if let Err(msg) = session::validate_builtin_model(&spec) {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
        (None, Some(spec))
    } else {
        (
            shared.default_model_hook.clone(),
            shared.default_model.clone(),
        )
    };

    let allow_api_shortcuts = body
        .get("allow_api_shortcuts")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verify = body.get("verify").and_then(Value::as_bool).unwrap_or(false);
    let timeout_ms = body
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_OPTIMIZE_TIMEOUT_MS)
        .clamp(MIN_OPTIMIZE_TIMEOUT_MS, MAX_OPTIMIZE_TIMEOUT_MS);

    let baseline_bytes = match fs::read(&resolved_case) {
        Ok(b) => b,
        Err(err) => {
            write_http_json(
                stream,
                "500 Internal Server Error",
                &json!({ "ok": false, "error": format!("could not read `{case_rel}`: {err}") }),
            );
            return;
        }
    };
    let base_sha256 = sha256::hex(&baseline_bytes);

    // Acquire single-active-session lock atomically.
    {
        let mut rt = lock_mutex(&shared.runtime);
        if rt.status != "idle" {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": format!("studio is busy (`{}`); wait or stop the current session first", rt.status) }),
            );
            return;
        }
        rt.status = "optimizing".to_string();
        rt.last_error = None;
        rt.last_optimize = None;
    }
    let _guard = OptimizeStatusGuard { shared };
    shared.broadcast(&json!({
        "type": "optimize.state",
        "status": "optimizing",
        "path": case_rel,
    }));

    let mut secrets = Secrets::new();
    let outcome = optimize::run_optimize(
        OptimizeRequest {
            case_path: resolved_case,
            trace_dir,
            network_path,
            allow_api_shortcuts,
            verify,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: None,
            in_place: false,
            dry_run: true,
            timeout_ms,
            model_hook,
            model: model_spec,
        },
        &shared.registry,
        &mut secrets,
    );

    if outcome.exit_code == ExitCode::Success {
        let mut resp_payload = outcome.payload.clone();
        if let Some(obj) = resp_payload.as_object_mut() {
            obj.insert("path".to_string(), Value::String(case_rel.clone()));
            obj.insert(
                "base_sha256".to_string(),
                Value::String(base_sha256.clone()),
            );
        }
        if let Some(opt_yaml) = resp_payload
            .get("optimized_yaml")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let mut rt = lock_mutex(&shared.runtime);
            rt.last_optimize = Some(PendingOptimizeProposal {
                target_path: case_rel.clone(),
                base_sha256,
                optimized_yaml: opt_yaml,
            });
        }
        shared.broadcast(&json!({
            "type": "optimize.result",
            "ok": true,
            "path": case_rel,
            "steps_before": resp_payload.get("steps_before").cloned().unwrap_or(Value::Null),
            "steps_after": resp_payload.get("steps_after").cloned().unwrap_or(Value::Null),
            "changed": resp_payload.get("changed").cloned().unwrap_or(Value::Bool(false)),
        }));
        // Release the `"optimizing"` session lock before flushing the HTTP response so an
        // immediate follow-up `POST /api/optimize/apply` never races with guard drop.
        drop(_guard);
        write_http_json(stream, "200 OK", &resp_payload);
    } else {
        let http_status = match outcome.exit_code {
            ExitCode::Usage | ExitCode::InvalidCase => "400 Bad Request",
            ExitCode::TestFailure => "422 Unprocessable Entity",
            _ => "500 Internal Server Error",
        };
        let err_msg = outcome
            .payload
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                let trimmed = outcome.text.trim();
                if trimmed.is_empty() {
                    "optimization failed".to_string()
                } else {
                    trimmed.to_string()
                }
            });
        {
            let mut rt = lock_mutex(&shared.runtime);
            rt.last_error = Some(err_msg.clone());
        }
        drop(_guard);
        write_http_json(
            stream,
            http_status,
            &json!({
                "ok": false,
                "error": err_msg,
                "result": outcome.payload,
            }),
        );
    }
}

fn handle_api_optimize_apply(stream: &mut TcpStream, shared: &StudioShared, body: &Value) {
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    let body_path = non_empty_opt(body, "path");
    let body_yaml = body
        .get("optimized_yaml")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let body_base_sha = non_empty_opt(body, "base_sha256");

    let target_rel_raw = {
        let rt = lock_mutex(&shared.runtime);
        if rt.status != "idle" {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": format!("studio is busy (`{}`); stop the active session before applying", rt.status) }),
            );
            return;
        }
        body_path
            .or_else(|| rt.last_optimize.as_ref().map(|p| p.target_path.clone()))
            .unwrap_or_else(|| rt.active_file.clone())
    };

    let resolved = match resolve_workspace_path(&shared.workspace, Path::new(&target_rel_raw)) {
        Ok(p) => p,
        Err(msg) => {
            write_http_json(
                stream,
                "403 Forbidden",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };
    let rel_display = relative_display(&shared.workspace, &resolved);

    let (candidate_yaml, expected_base_sha) = {
        let rt = lock_mutex(&shared.runtime);
        if rt.status != "idle" {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": format!("studio is busy (`{}`); stop the active session before applying", rt.status) }),
            );
            return;
        }
        let matching_cached = rt
            .last_optimize
            .as_ref()
            .filter(|p| p.target_path == rel_display);
        let yaml = match body_yaml {
            Some(y) => y,
            None => match matching_cached {
                Some(cached) => cached.optimized_yaml.clone(),
                None => {
                    write_http_json(
                        stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": "no pending optimization proposal to apply; run `POST /api/optimize` first or provide `optimized_yaml`" }),
                    );
                    return;
                }
            },
        };
        let base_sha = body_base_sha.or_else(|| matching_cached.map(|c| c.base_sha256.clone()));
        (yaml, base_sha)
    };

    if !force && let Some(expected_sha) = expected_base_sha {
        if !resolved.is_file() {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({
                    "ok": false,
                    "error": format!("`{rel_display}` was removed on disk since optimize preview; re-run optimize or pass `force: true`"),
                }),
            );
            return;
        }
        match fs::read(&resolved) {
            Ok(cur_bytes) => {
                let current_sha = sha256::hex(&cur_bytes);
                if current_sha != expected_sha {
                    write_http_json(
                        stream,
                        "409 Conflict",
                        &json!({
                            "ok": false,
                            "error": format!("`{rel_display}` changed on disk since optimize preview; re-run optimize or pass `force: true`"),
                        }),
                    );
                    return;
                }
            }
            Err(err) => {
                write_http_json(
                    stream,
                    "500 Internal Server Error",
                    &json!({ "ok": false, "error": format!("could not read `{rel_display}`: {err}") }),
                );
                return;
            }
        }
    }

    let normalized = normalize_lf(&candidate_yaml);
    let parsed = parse_and_preflight_yaml(&normalized, &resolved, &shared.registry);
    let preflight_ok = parsed
        .preflight
        .get("ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !preflight_ok {
        write_http_json(
            stream,
            "422 Unprocessable Entity",
            &json!({
                "ok": false,
                "error": "optimized YAML failed preflight validation; file was not modified",
                "preflight": parsed.preflight,
            }),
        );
        return;
    }

    if let Some(parent) = resolved.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        write_http_json(
            stream,
            "500 Internal Server Error",
            &json!({ "ok": false, "error": format!("could not create directory: {err}") }),
        );
        return;
    }
    if let Err(err) = fs::write(&resolved, normalized.as_bytes()) {
        write_http_json(
            stream,
            "500 Internal Server Error",
            &json!({ "ok": false, "error": format!("could not write `{rel_display}`: {err}") }),
        );
        return;
    }

    {
        let mut rt = lock_mutex(&shared.runtime);
        rt.active_file = rel_display.clone();
        rt.last_optimize = None;
    }
    shared.broadcast(&json!({
        "type": "flow.updated",
        "path": rel_display,
        "yaml": normalized,
        "document": parsed.document,
        "preflight": parsed.preflight,
    }));
    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": true,
            "path": rel_display,
            "yaml": normalized,
            "document": parsed.document,
            "preflight": parsed.preflight,
        }),
    );
}

#[derive(Debug, Deserialize)]
struct RunStartRequest {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    data_path: Option<String>,
    #[serde(default)]
    checkpoint_path: Option<String>,
    #[serde(default)]
    resume: bool,
    #[serde(default)]
    row_key: Option<String>,
    #[serde(default)]
    export_vars: Vec<String>,
    #[serde(default)]
    secret_cols: Vec<String>,
    #[serde(default)]
    auto_secret_cols: Option<bool>,
    #[serde(default)]
    jobs: Option<usize>,
    #[serde(default)]
    retries: Option<usize>,
    #[serde(default)]
    bail: bool,
    #[serde(default)]
    bundle_dir: Option<String>,
}

fn handle_api_run_start(stream: &mut TcpStream, shared: &Arc<StudioShared>, body: &Value) {
    let req: RunStartRequest = match serde_json::from_value(body.clone()) {
        Ok(r) => r,
        Err(err) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": format!("invalid run request: {err}") }),
            );
            return;
        }
    };

    let jobs = match req.jobs {
        Some(0) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": "`jobs` must be at least 1" }),
            );
            return;
        }
        Some(n) => n.min(MAX_RUN_JOBS),
        None => 1,
    };
    let retries = req.retries.unwrap_or(0).min(MAX_RUN_RETRIES);

    let flow_rel_raw = req
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| lock_mutex(&shared.runtime).active_file.clone());
    let resolved_case = match resolve_workspace_path(&shared.workspace, Path::new(&flow_rel_raw)) {
        Ok(p) => p,
        Err(msg) => {
            write_http_json(
                stream,
                "403 Forbidden",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };
    if !resolved_case.is_file() {
        write_http_json(
            stream,
            "404 Not Found",
            &json!({ "ok": false, "error": format!("flow file `{flow_rel_raw}` does not exist") }),
        );
        return;
    }
    let case_rel = relative_display(&shared.workspace, &resolved_case);

    let data_resolved = match req
        .data_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match resolve_workspace_path(&shared.workspace, Path::new(raw)) {
            Ok(p) => Some(p),
            Err(msg) => {
                write_http_json(
                    stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        },
        None => None,
    };
    let data_rel = data_resolved
        .as_deref()
        .map(|p| relative_display(&shared.workspace, p));

    let checkpoint_resolved = match req
        .checkpoint_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match resolve_workspace_path(&shared.workspace, Path::new(raw)) {
            Ok(p) => Some(p),
            Err(msg) => {
                write_http_json(
                    stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        },
        None => None,
    };
    let checkpoint_rel = checkpoint_resolved
        .as_deref()
        .map(|p| relative_display(&shared.workspace, p));

    if req.resume && (data_resolved.is_none() || checkpoint_resolved.is_none()) {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "`resume: true` requires both `data_path` and `checkpoint_path`" }),
        );
        return;
    }

    let bundle_dir_raw = req
        .bundle_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_STUDIO_BUNDLE_DIR);
    let bundle_dir_resolved =
        match resolve_workspace_path(&shared.workspace, Path::new(bundle_dir_raw)) {
            Ok(p) => p,
            Err(msg) => {
                write_http_json(
                    stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        };

    let auto_secret = req.auto_secret_cols.unwrap_or(true);
    let secret_policy = match SecretColumnPolicy::new(auto_secret, &req.secret_cols) {
        Ok(p) => p,
        Err(msg) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    let template = match case::load_file(&resolved_case) {
        Ok(loaded) => loaded,
        Err(err) => {
            write_http_json(
                stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": format!("{case_rel}: {}", err.message) }),
            );
            return;
        }
    };

    let mut secrets = Secrets::new();
    let total_rows: usize;
    let skipped_resumed: usize;
    let cases_to_run: Vec<LoadedCase>;
    let checkpoint_to_open: Option<PathBuf>;

    if let Some(dp) = &data_resolved {
        let dataset = match data::load_dataset(dp) {
            Ok(ds) => ds,
            Err(msg) => {
                write_http_json(
                    stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": msg }),
                );
                return;
            }
        };
        secret_policy.register_dataset_secrets(&dataset, &mut secrets);
        let row_key_opt = req
            .row_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let identities =
            match data::prepare_row_identities(&dataset, row_key_opt, &secret_policy, &secrets) {
                Ok(ids) => ids,
                Err(err) => {
                    write_http_json(
                        stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": secrets.redact(&err.message) }),
                    );
                    return;
                }
            };

        let mut expanded =
            data::expand_case_with_dataset(&template, &dataset, &identities, &[], &[]);
        // Normalize checkpoint case identity to workspace-relative path so CLI `da run`
        // and `da studio` checkpoints remain 100% interoperable without leaking absolute paths.
        for loaded in &mut expanded {
            if let Some(meta) = loaded.data_row.as_mut() {
                meta.case_file = case_rel.clone();
                meta.case_id_sha256 = data::case_identity_sha256(&case_rel, &meta.base_case_name);
            }
        }
        total_rows = expanded.len();

        let preflight_errors = runner::preflight(&expanded, &shared.registry, &mut secrets);
        if !preflight_errors.is_empty() {
            let msgs: Vec<String> = preflight_errors
                .iter()
                .map(|e| secrets.redact(&e.message))
                .collect();
            write_http_json(
                stream,
                "422 Unprocessable Entity",
                &json!({
                    "ok": false,
                    "error": msgs.join("; "),
                    "errors": msgs,
                }),
            );
            return;
        }

        // Re-check row keys against all `${env:...}` secrets discovered during preflight.
        let mut scope = vec![ProjectScope {
            name: String::new(),
            source_file: resolved_case.clone(),
            base_dir: resolved_case.parent().map(Path::to_path_buf),
            vars: BTreeMap::new(),
            hooks: case::LifecycleHooks::default(),
            files: vec![FileScope {
                path: resolved_case.clone(),
                source_yaml: None,
                vars: BTreeMap::new(),
                hooks: case::LifecycleHooks::default(),
                cases: expanded,
            }],
        }];
        data::sanitize_row_identities_for_secrets(&mut scope, &secrets);
        let sanitized = scope
            .into_iter()
            .next()
            .and_then(|p| p.files.into_iter().next())
            .map(|f| f.cases)
            .unwrap_or_default();

        if req.resume
            && let Some(ckpt_path) = &checkpoint_resolved
        {
            let ledger = match CheckpointLedger::load(ckpt_path) {
                Ok(l) => l,
                Err(msg) => {
                    write_http_json(
                        stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": secrets.redact(&msg) }),
                    );
                    return;
                }
            };
            let mut rem = Vec::with_capacity(sanitized.len());
            let mut skipped = 0usize;
            for item in sanitized {
                if item
                    .data_row
                    .as_ref()
                    .is_some_and(|meta| ledger.is_passed(meta))
                {
                    skipped += 1;
                } else {
                    rem.push(item);
                }
            }
            cases_to_run = rem;
            skipped_resumed = skipped;
        } else {
            cases_to_run = sanitized;
            skipped_resumed = 0;
        }

        if cases_to_run.is_empty() && skipped_resumed > 0 {
            let finished = {
                let mut rt = lock_mutex(&shared.runtime);
                if rt.status != "idle" {
                    write_http_json(
                        stream,
                        "409 Conflict",
                        &json!({ "ok": false, "error": format!("studio is busy (`{}`)", rt.status) }),
                    );
                    return;
                }
                rt.next_session_id = rt.next_session_id.wrapping_add(1);
                let run_id = rt.next_session_id;
                let summary = json!({
                    "ok": true,
                    "status": "completed",
                    "run_id": run_id,
                    "path": case_rel,
                    "data_path": data_rel,
                    "checkpoint_path": checkpoint_rel,
                    "total_rows": total_rows,
                    "scheduled_rows": 0,
                    "skipped_resumed": skipped_resumed,
                    "completed": 0,
                    "passed": 0,
                    "failed": 0,
                    "errored": 0,
                    "interrupted": false,
                    "bailed": false,
                    "not_run": 0,
                    "duration_ms": 0,
                    "rows": [],
                });
                rt.latest_checkpoint_path = checkpoint_rel.clone();
                rt.latest_run_summary = Some(summary.clone());
                summary
            };
            let mut ws_evt = finished.clone();
            if let Some(obj) = ws_evt.as_object_mut() {
                obj.insert(
                    "type".to_string(),
                    Value::String("run.finished".to_string()),
                );
            }
            shared.broadcast(&ws_evt);
            write_http_json(stream, "200 OK", &finished);
            return;
        }

        checkpoint_to_open = checkpoint_resolved.clone();
    } else {
        let single = vec![template];
        let preflight_errors = runner::preflight(&single, &shared.registry, &mut secrets);
        if !preflight_errors.is_empty() {
            let msgs: Vec<String> = preflight_errors
                .iter()
                .map(|e| secrets.redact(&e.message))
                .collect();
            write_http_json(
                stream,
                "422 Unprocessable Entity",
                &json!({
                    "ok": false,
                    "error": msgs.join("; "),
                    "errors": msgs,
                }),
            );
            return;
        }
        total_rows = 1;
        skipped_resumed = 0;
        cases_to_run = single;
        checkpoint_to_open = None;
    }

    let scheduled_rows = cases_to_run.len();
    let cancel = CancelToken::new();

    // Acquire single-active-session lock atomically BEFORE touching disk for the checkpoint
    // sink or spawning the worker thread, so rejected `409 Conflict` calls have zero side effects.
    let run_id = {
        let mut rt = lock_mutex(&shared.runtime);
        if rt.status != "idle" {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": format!("studio is busy (`{}`); stop the current session first", rt.status) }),
            );
            return;
        }
        rt.next_session_id = rt.next_session_id.wrapping_add(1);
        let id = rt.next_session_id;
        rt.status = "running".to_string();
        rt.last_error = None;
        rt.run_progress = Some(RunProgressSnapshot {
            run_id: id,
            path: case_rel.clone(),
            data_path: data_rel.clone(),
            checkpoint_path: checkpoint_rel.clone(),
            total_rows,
            scheduled_rows,
            skipped_resumed,
            completed: 0,
            passed: 0,
            failed: 0,
            errored: 0,
            active_case: None,
            active_step: None,
            rows: Vec::new(),
        });
        rt.active_run = Some(ActiveRun {
            id,
            cancel: cancel.clone(),
            handle: None,
        });
        id
    };

    let completion_sink = if let Some(ckpt_path) = checkpoint_to_open {
        match CheckpointSink::open(ckpt_path, req.export_vars.clone(), secret_policy) {
            Ok(sink) => {
                if checkpoint_rel.is_some() {
                    let mut rt = lock_mutex(&shared.runtime);
                    if rt.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                        rt.latest_checkpoint_path = checkpoint_rel.clone();
                    }
                }
                Some(Arc::new(sink) as Arc<dyn CaseCompletionSink>)
            }
            Err(msg) => {
                let mut rt = lock_mutex(&shared.runtime);
                if rt.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                    rt.status = "idle".to_string();
                    rt.active_run = None;
                    rt.run_progress = None;
                }
                write_http_json(
                    stream,
                    "500 Internal Server Error",
                    &json!({ "ok": false, "error": secrets.redact(&msg) }),
                );
                return;
            }
        }
    } else {
        None
    };

    let worker_shared = Arc::clone(shared);
    let worker_cancel = cancel;
    let case_rel_worker = case_rel.clone();
    let data_rel_worker = data_rel.clone();
    let checkpoint_rel_worker = checkpoint_rel.clone();

    let spawn_res = thread::Builder::new()
        .name("da-studio-run".to_string())
        .spawn(move || {
            let event_secrets = secrets.clone();
            let ev_shared = Arc::clone(&worker_shared);
            let mut bus = EventBus::new();
            bus.subscribe(move |event| {
                let (phase, detail) = match event {
                    Event::RunStarted { cases } => {
                        ("run_started", json!({ "scheduled_rows": cases }))
                    }
                    Event::CaseStarted { case, name } => {
                        let safe_name = event_secrets.redact(name);
                        {
                            let mut rt = lock_mutex(&ev_shared.runtime);
                            if let Some(p) = rt.run_progress.as_mut() {
                                p.active_case = Some(safe_name.clone());
                                p.active_step = None;
                            }
                        }
                        (
                            "case_started",
                            json!({ "case_index": case, "name": safe_name }),
                        )
                    }
                    Event::StepStarted { case, step, name } => {
                        let safe_step = format!("#{} {}", step + 1, event_secrets.redact(name));
                        {
                            let mut rt = lock_mutex(&ev_shared.runtime);
                            if let Some(p) = rt.run_progress.as_mut() {
                                p.active_step = Some(safe_step.clone());
                            }
                        }
                        (
                            "step_started",
                            json!({ "case_index": case, "step_index": step + 1, "step": safe_step }),
                        )
                    }
                    Event::StepFinished {
                        case,
                        step,
                        name,
                        status,
                        duration,
                    } => {
                        let status_str = match status {
                            StepStatus::Passed => "passed",
                            StepStatus::Failed => "failed",
                            StepStatus::Error => "error",
                            StepStatus::Skipped => "skipped",
                        };
                        (
                            "step_finished",
                            json!({
                                "case_index": case,
                                "step_index": step + 1,
                                "step": event_secrets.redact(name),
                                "status": status_str,
                                "duration_ms": u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                            }),
                        )
                    }
                    Event::CaseFinished {
                        case,
                        name,
                        status,
                        duration,
                    } => {
                        let safe_name = event_secrets.redact(name);
                        let status_str = match status {
                            CaseStatus::Passed => "passed",
                            CaseStatus::Failed => "failed",
                            CaseStatus::Error => "error",
                        };
                        let dur_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                        let row_item = json!({
                            "case_index": case,
                            "name": safe_name,
                            "status": status_str,
                            "duration_ms": dur_ms,
                        });
                        {
                            let mut rt = lock_mutex(&ev_shared.runtime);
                            if let Some(p) = rt.run_progress.as_mut() {
                                p.completed += 1;
                                match status {
                                    CaseStatus::Passed => p.passed += 1,
                                    CaseStatus::Failed => p.failed += 1,
                                    CaseStatus::Error => p.errored += 1,
                                }
                                if p.rows.len() < MAX_RUN_PROGRESS_ROWS {
                                    p.rows.push(row_item.clone());
                                }
                            }
                        }
                        ("case_finished", row_item)
                    }
                    Event::RunFinished { duration, .. } => (
                        "run_finished",
                        json!({ "duration_ms": u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }),
                    ),
                };

                let progress_json = {
                    let rt = lock_mutex(&ev_shared.runtime);
                    rt.run_progress.as_ref().map(RunProgressSnapshot::to_json)
                };
                ev_shared.broadcast(&json!({
                    "type": "run.progress",
                    "run_id": run_id,
                    "phase": phase,
                    "detail": detail,
                    "progress": progress_json,
                }));
            });

            let mut bundles = FailureBundles::new(bundle_dir_resolved);
            let outcome = runner::run_configured(
                &cases_to_run,
                &worker_shared.registry,
                &bus,
                RecordWriters {
                    failures: Some(&mut bundles),
                    record: None,
                    trace_steps: false,
                },
                &Filters::default(),
                &mut secrets,
                &RunConfig {
                    jobs,
                    bail: req.bail,
                    retries,
                    cancel: Some(worker_cancel),
                    failure_handler: None,
                    completion_sink,
                },
            );

            match outcome {
                RunOutcome::Completed(report) => {
                    let summary = report.summary();
                    let mut latest_bundle_rel: Option<String> = None;
                    let rows: Vec<Value> = report
                        .cases
                        .iter()
                        .take(MAX_RUN_PROGRESS_ROWS)
                        .map(|c| {
                            let status_str = match c.status {
                                CaseStatus::Passed => "passed",
                                CaseStatus::Failed => "failed",
                                CaseStatus::Error => "error",
                            };
                            let bundle_rel = c.bundle.as_deref().map(|bp| {
                                let rel = relative_display(&worker_shared.workspace, bp);
                                if latest_bundle_rel.is_none() {
                                    latest_bundle_rel = Some(rel.clone());
                                }
                                rel
                            });
                            json!({
                                "name": secrets.redact(&c.name),
                                "status": status_str,
                                "attempts": c.attempts,
                                "duration_ms": u64::try_from(c.duration.as_millis()).unwrap_or(u64::MAX),
                                "error": summarize_case_report_error(c).map(|e| secrets.redact(&e)),
                                "bundle": bundle_rel,
                            })
                        })
                        .collect();
                    let ok = summary.cases_failed == 0
                        && summary.cases_errored == 0
                        && !report.interrupted;
                    let finished = json!({
                        "ok": ok,
                        "status": if report.interrupted { "stopped" } else { "completed" },
                        "run_id": run_id,
                        "path": case_rel_worker,
                        "data_path": data_rel_worker,
                        "checkpoint_path": checkpoint_rel_worker,
                        "total_rows": total_rows,
                        "scheduled_rows": scheduled_rows,
                        "skipped_resumed": skipped_resumed,
                        "completed": report.cases.len(),
                        "passed": summary.cases_passed,
                        "failed": summary.cases_failed,
                        "errored": summary.cases_errored,
                        "interrupted": report.interrupted,
                        "bailed": report.bailed,
                        "not_run": report.not_run,
                        "duration_ms": u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX),
                        "latest_trace_dir": latest_bundle_rel,
                        "rows": rows,
                    });
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                            rt.status = "idle".to_string();
                            rt.active_run = None;
                        }
                        if let Some(trace) = latest_bundle_rel {
                            rt.latest_trace_dir = Some(trace);
                        }
                        rt.latest_run_summary = Some(finished.clone());
                        if let Some(p) = rt.run_progress.as_mut() {
                            p.active_case = None;
                            p.active_step = None;
                        }
                    }
                    let mut ws_evt = finished;
                    if let Some(obj) = ws_evt.as_object_mut() {
                        obj.insert("type".to_string(), Value::String("run.finished".to_string()));
                    }
                    worker_shared.broadcast(&ws_evt);
                }
                RunOutcome::Rejected { errors } => {
                    let msg = errors
                        .iter()
                        .map(|e| secrets.redact(&e.message))
                        .collect::<Vec<_>>()
                        .join("; ");
                    let err_summary = json!({
                        "ok": false,
                        "status": "error",
                        "run_id": run_id,
                        "path": case_rel_worker,
                        "data_path": data_rel_worker,
                        "checkpoint_path": checkpoint_rel_worker,
                        "error": msg,
                    });
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                            rt.status = "idle".to_string();
                            rt.active_run = None;
                        }
                        rt.last_error = Some(msg.clone());
                        rt.latest_run_summary = Some(err_summary);
                    }
                    worker_shared.broadcast(&json!({
                        "type": "run.error",
                        "run_id": run_id,
                        "ok": false,
                        "error": msg,
                    }));
                }
                RunOutcome::NoMatch { .. } => {
                    let finished = json!({
                        "ok": true,
                        "status": "completed",
                        "run_id": run_id,
                        "path": case_rel_worker,
                        "data_path": data_rel_worker,
                        "checkpoint_path": checkpoint_rel_worker,
                        "total_rows": 0,
                        "scheduled_rows": 0,
                        "skipped_resumed": skipped_resumed,
                        "completed": 0,
                        "passed": 0,
                        "failed": 0,
                        "errored": 0,
                        "interrupted": false,
                        "bailed": false,
                        "not_run": 0,
                        "duration_ms": 0,
                        "rows": [],
                    });
                    {
                        let mut rt = lock_mutex(&worker_shared.runtime);
                        if rt.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                            rt.status = "idle".to_string();
                            rt.active_run = None;
                        }
                        rt.latest_run_summary = Some(finished.clone());
                    }
                    let mut ws_evt = finished;
                    if let Some(obj) = ws_evt.as_object_mut() {
                        obj.insert("type".to_string(), Value::String("run.finished".to_string()));
                    }
                    worker_shared.broadcast(&ws_evt);
                }
            }
        });

    match spawn_res {
        Ok(handle) => {
            let mut early_finished = None;
            {
                let mut rt = lock_mutex(&shared.runtime);
                if let Some(run) = &mut rt.active_run
                    && run.id == run_id
                {
                    run.handle = Some(handle);
                } else {
                    early_finished = Some(handle);
                }
            }
            if let Some(done) = early_finished {
                let _ = done.join();
                let terminal = {
                    let rt = lock_mutex(&shared.runtime);
                    rt.latest_run_summary
                        .as_ref()
                        .filter(|s| s.get("run_id").and_then(Value::as_u64) == Some(run_id))
                        .cloned()
                };
                if let Some(summary) = terminal {
                    write_http_json(stream, "200 OK", &summary);
                } else {
                    write_http_json(
                        stream,
                        "200 OK",
                        &json!({
                            "ok": true,
                            "status": "completed",
                            "run_id": run_id,
                            "path": case_rel,
                            "data_path": data_rel,
                            "checkpoint_path": checkpoint_rel,
                            "total_rows": total_rows,
                            "scheduled_rows": scheduled_rows,
                            "skipped_resumed": skipped_resumed,
                            "rows": [],
                        }),
                    );
                }
                return;
            }
            write_http_json(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "status": "running",
                    "run_id": run_id,
                    "path": case_rel,
                    "data_path": data_rel,
                    "checkpoint_path": checkpoint_rel,
                    "total_rows": total_rows,
                    "scheduled_rows": scheduled_rows,
                    "skipped_resumed": skipped_resumed,
                }),
            );
        }
        Err(err) => {
            let mut rt = lock_mutex(&shared.runtime);
            if rt.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                rt.status = "idle".to_string();
                rt.active_run = None;
            }
            write_http_json(
                stream,
                "500 Internal Server Error",
                &json!({ "ok": false, "error": format!("could not spawn batch runner thread: {err}") }),
            );
        }
    }
}

fn handle_api_run_stop(stream: &mut TcpStream, shared: &StudioShared) {
    let rt = lock_mutex(&shared.runtime);
    let Some(run) = &rt.active_run else {
        write_http_json(
            stream,
            "409 Conflict",
            &json!({ "ok": false, "error": "no active batch run" }),
        );
        return;
    };
    let run_id = run.id;
    run.cancel.cancel();
    drop(rt);
    shared.broadcast(&json!({ "type": "run.stopping", "run_id": run_id }));
    write_http_json(
        stream,
        "200 OK",
        &json!({ "ok": true, "stopping": true, "run_id": run_id }),
    );
}

fn handle_api_run_checkpoint(stream: &mut TcpStream, shared: &StudioShared, query: Option<&str>) {
    let requested = query
        .and_then(|q| parse_query_param(q, "path"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| lock_mutex(&shared.runtime).latest_checkpoint_path.clone())
        .unwrap_or_else(|| "checkpoint.jsonl".to_string());

    let resolved = match resolve_workspace_file(&shared.workspace, &requested) {
        Ok(p) => p,
        Err((status, msg)) => {
            write_http_json(stream, status, &json!({ "ok": false, "error": msg }));
            return;
        }
    };
    let rel = relative_display(&shared.workspace, &resolved);

    let text = match fs::read_to_string(&resolved) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            write_http_json(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "exists": false,
                    "path": rel,
                    "total_records": 0,
                    "counts": { "total": 0, "passed": 0, "failed": 0, "error": 0, "interrupted": 0 },
                    "latest_rows": [],
                }),
            );
            return;
        }
        Err(err) => {
            write_http_json(
                stream,
                "500 Internal Server Error",
                &json!({ "ok": false, "error": format!("could not read checkpoint `{rel}`: {err}") }),
            );
            return;
        }
    };

    match summarize_checkpoint_jsonl(&rel, &text) {
        Ok(summary) => write_http_json(stream, "200 OK", &summary),
        Err(msg) => write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": msg }),
        ),
    }
}

pub(crate) fn summarize_checkpoint_jsonl(display_path: &str, text: &str) -> Result<Value, String> {
    let mut entries = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: CheckpointEntry = serde_json::from_str(trimmed).map_err(|err| {
            format!(
                "{display_path}: line {}: invalid checkpoint JSONL entry: {err}",
                idx + 1
            )
        })?;
        entries.push(entry);
    }
    let total_records = entries.len();
    let mut latest_by_key: BTreeMap<String, CheckpointEntry> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for entry in entries {
        let case_part = entry
            .case_id_sha256
            .as_deref()
            .or(entry.case_name.as_deref())
            .unwrap_or("");
        let row_part = if let Some(hash) = &entry.row_key_sha256 {
            format!("sha:{hash}")
        } else if let Some(key) = &entry.row_key {
            format!("key:{key}")
        } else {
            format!("idx:{}", entry.row_index)
        };
        let dedup_key = format!("{case_part}\0{row_part}");
        if !latest_by_key.contains_key(&dedup_key) {
            order.push(dedup_key.clone());
        }
        latest_by_key.insert(dedup_key, entry);
    }

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut error = 0usize;
    let mut interrupted = 0usize;
    let mut latest_rows = Vec::new();
    let skip_prefix = order.len().saturating_sub(MAX_CHECKPOINT_ROWS_RETURNED);

    for (idx, key) in order.into_iter().enumerate() {
        let Some(entry) = latest_by_key.get(&key) else {
            continue;
        };
        match entry.status.as_str() {
            "passed" => passed += 1,
            "failed" => failed += 1,
            "interrupted" => interrupted += 1,
            _ => error += 1,
        }
        if idx >= skip_prefix {
            let display_key = if let Some(hash) = &entry.row_key_sha256 {
                let short = hash.get(..8).unwrap_or(hash);
                format!("row {} #{short}", entry.row_index)
            } else if let Some(k) = &entry.row_key {
                format!("row {} ({k})", entry.row_index)
            } else {
                format!("row {}", entry.row_index)
            };
            latest_rows.push(json!({
                "row_index": entry.row_index,
                "display_key": display_key,
                "status": entry.status,
                "attempts": entry.attempts,
                "duration_ms": entry.duration_ms,
                "timestamp": entry.timestamp,
                "error": entry.error,
                "exports": entry.exports,
            }));
        }
    }

    Ok(json!({
        "ok": true,
        "exists": true,
        "path": display_path,
        "total_records": total_records,
        "counts": {
            "total": passed + failed + error + interrupted,
            "passed": passed,
            "failed": failed,
            "error": error,
            "interrupted": interrupted,
        },
        "latest_rows": latest_rows,
    }))
}

fn summarize_case_report_error(report: &CaseReport) -> Option<String> {
    for step in report
        .before_each
        .iter()
        .chain(&report.steps)
        .chain(&report.finally)
        .chain(&report.after_each)
    {
        if step.status == StepStatus::Skipped {
            continue;
        }
        if let Some(assertion) = step.assertions.iter().find(|a| !a.passed) {
            return Some(format!(
                "{}: {} {}",
                step.name, assertion.path, assertion.comparison
            ));
        }
        if let Some(problem) = &step.error {
            let first = problem.message.lines().next().unwrap_or("").trim();
            return Some(format!("{}: {first}", step.name));
        }
    }
    report
        .error
        .as_ref()
        .map(|p| p.message.lines().next().unwrap_or("").trim().to_string())
        .or_else(|| {
            report
                .close_errors
                .first()
                .map(|e| format!("close: {}", e.lines().next().unwrap_or("").trim()))
        })
}

/// Resolves `requested` strictly inside `canonical_workspace`, rejecting empty
/// paths, NUL bytes, `..` traversal, out-of-workspace absolute paths, and
/// symlinks whose target escapes `canonical_workspace`.
pub(crate) fn resolve_workspace_path(
    canonical_workspace: &Path,
    requested: &Path,
) -> Result<PathBuf, String> {
    let raw = requested.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("workspace file path must not be empty or contain NUL bytes".to_string());
    }

    for comp in requested.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(format!(
                "path `{trimmed}` escapes workspace boundary; `..` traversal is forbidden"
            ));
        }
    }

    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        for comp in requested.components() {
            if matches!(comp, Component::RootDir | Component::Prefix(_)) {
                return Err(format!(
                    "path `{trimmed}` escapes workspace boundary; root prefix traversal is forbidden"
                ));
            }
        }
        canonical_workspace.join(requested)
    };

    // Walk up to the deepest existing directory entry (using symlink_metadata so
    // dangling symlinks stop here and fail canonicalize rather than bypassing containment).
    let mut existing = candidate.clone();
    let mut suffix_parts: Vec<std::ffi::OsString> = Vec::new();
    while fs::symlink_metadata(&existing).is_err() {
        let Some(name) = existing.file_name().map(std::ffi::OsStr::to_os_string) else {
            return Err(format!(
                "path `{trimmed}` has no existing workspace ancestor"
            ));
        };
        suffix_parts.push(name);
        let Some(parent) = existing.parent() else {
            return Err(format!(
                "path `{trimmed}` has no existing workspace ancestor"
            ));
        };
        existing = parent.to_path_buf();
    }

    let mut canonical = fs::canonicalize(&existing)
        .map_err(|err| format!("could not resolve path `{trimmed}`: {err}"))?;
    if !canonical.starts_with(canonical_workspace) {
        return Err(format!(
            "path `{trimmed}` resolves outside workspace `{}`",
            paths::display(canonical_workspace)
        ));
    }
    for part in suffix_parts.into_iter().rev() {
        if part == ".." {
            return Err(format!(
                "path `{trimmed}` escapes workspace boundary; `..` traversal is forbidden"
            ));
        }
        canonical.push(part);
    }
    if !canonical.starts_with(canonical_workspace) {
        return Err(format!(
            "path `{trimmed}` resolves outside workspace `{}`",
            paths::display(canonical_workspace)
        ));
    }
    Ok(canonical)
}

/// Resolves a file path strictly inside `canonical_workspace`, rejecting
/// workspace traversal (`403 Forbidden`) as well as the workspace root itself,
/// trailing directory separators, or any existing directory (`400 Bad Request`).
fn resolve_workspace_file(
    canonical_workspace: &Path,
    raw_path: &str,
) -> Result<PathBuf, (&'static str, String)> {
    let trimmed = raw_path.trim();
    let resolved = resolve_workspace_path(canonical_workspace, Path::new(trimmed))
        .map_err(|msg| ("403 Forbidden", msg))?;
    if trimmed.ends_with('/')
        || trimmed.ends_with('\\')
        || resolved == canonical_workspace
        || resolved.is_dir()
    {
        return Err((
            "400 Bad Request",
            format!("path `{trimmed}` must name a file inside the workspace, not a directory"),
        ));
    }
    Ok(resolved)
}

/// Resolves a desktop recording YAML output path and its sibling `assets/`
/// directory strictly inside `canonical_workspace`.
///
/// Rejects `.` / workspace root / existing directories (`400 Bad Request`),
/// traversal (`403 Forbidden`), and any `assets/` path (including symlinks or
/// junctions) whose resolved target escapes `canonical_workspace` (`403 Forbidden`).
fn resolve_studio_desktop_output_and_assets(
    canonical_workspace: &Path,
    raw_out_path: &str,
) -> Result<(PathBuf, PathBuf), (&'static str, String)> {
    let out_resolved = resolve_workspace_file(canonical_workspace, raw_out_path)?;
    let parent = out_resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            (
                "403 Forbidden",
                format!(
                    "output path `{}` has no valid parent inside the workspace",
                    raw_out_path.trim()
                ),
            )
        })?;
    if !parent.starts_with(canonical_workspace) {
        return Err((
            "403 Forbidden",
            format!(
                "parent directory for `{}` resolves outside workspace",
                raw_out_path.trim()
            ),
        ));
    }
    let raw_assets = parent.join("assets");
    let assets_resolved = resolve_workspace_path(canonical_workspace, &raw_assets)
        .map_err(|msg| ("403 Forbidden", msg))?;
    if assets_resolved.exists() && !assets_resolved.is_dir() {
        return Err((
            "400 Bad Request",
            format!(
                "visual crop directory `{}` collides with an existing non-directory file",
                relative_display(canonical_workspace, &assets_resolved)
            ),
        ));
    }
    Ok((out_resolved, assets_resolved))
}

fn relative_display(workspace: &Path, target: &Path) -> String {
    target
        .strip_prefix(workspace)
        .map(paths::display)
        .unwrap_or_else(|_| paths::display(target))
}

fn scan_workspace_files(workspace: &Path) -> (Vec<String>, Vec<String>) {
    let mut yaml_files = Vec::new();
    let mut data_files = Vec::new();
    scan_dir_recursive(workspace, workspace, 0, &mut yaml_files, &mut data_files);
    yaml_files.sort();
    data_files.sort();
    (yaml_files, data_files)
}

fn scan_dir_recursive(
    root: &Path,
    dir: &Path,
    depth: usize,
    yaml_files: &mut Vec<String>,
    data_files: &mut Vec<String>,
) {
    if depth > MAX_WORKSPACE_SCAN_DEPTH
        || yaml_files.len() + data_files.len() >= MAX_WORKSPACE_FILES
    {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if yaml_files.len() + data_files.len() >= MAX_WORKSPACE_FILES {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || matches!(name.as_str(), "target" | "node_modules" | "harness") {
            continue;
        }
        if path.is_dir() {
            scan_dir_recursive(root, &path, depth + 1, yaml_files, data_files);
        } else if path.is_file() {
            let lower = name.to_ascii_lowercase();
            let rel = relative_display(root, &path);
            if lower.ends_with(".yaml") || lower.ends_with(".yml") {
                yaml_files.push(rel);
            } else if lower.ends_with(".csv") || lower.ends_with(".jsonl") {
                data_files.push(rel);
            }
        }
    }
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_lf(raw: &str) -> String {
    let mut s = raw.replace("\r\n", "\n");
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

fn default_starter_yaml(rel_path: &str) -> String {
    let stem = Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("New RPA Flow");
    format!(
        "name: {}\nsteps:\n  - browser.open:\n      url: \"https://example.com\"\n",
        yaml_scalar_str(stem)
    )
}

/// Structured flow representation exchanged between Studio cards UI and YAML.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioFlowDocument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub observe: Vec<StudioObservationCard>,
    #[serde(default)]
    pub on_overlay: Vec<StudioOverlayCard>,
    #[serde(default)]
    pub steps: Vec<StudioStepCard>,
    #[serde(default)]
    pub finally: Vec<StudioStepCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioObservationCard {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioOverlayCard {
    pub name: String,
    pub when: StudioStepCard,
    #[serde(default)]
    pub do_steps: Vec<StudioStepCard>,
    #[serde(default = "default_overlay_triggers")]
    pub max_triggers: usize,
}

fn default_overlay_triggers() -> usize {
    case::DEFAULT_OVERLAY_MAX_TRIGGERS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioExpectCard {
    pub path: String,
    pub matcher: String,
    pub expected: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioRetryCard {
    pub timeout_ms: u64,
    #[serde(default = "default_retry_interval")]
    pub interval_ms: u64,
    #[serde(default)]
    pub until: Vec<StudioExpectCard>,
}

fn default_retry_interval() -> u64 {
    case::DEFAULT_RETRY_INTERVAL_MS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioStepCard {
    pub action: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub optional: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<StudioRetryCard>,
    #[serde(default)]
    pub save: BTreeMap<String, String>,
    #[serde(default)]
    pub expect: Vec<StudioExpectCard>,
    /// Computed display metadata (ignored when rendering YAML).
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub context_badge: String,
    #[serde(default)]
    pub bindable_fields: Vec<String>,
}

struct ParsedFlowBundle {
    parse_error: Option<String>,
    document: Option<StudioFlowDocument>,
    preflight: Value,
}

fn parse_and_preflight_yaml(raw_yaml: &str, path: &Path, registry: &Registry) -> ParsedFlowBundle {
    let parsed_case = match case::parse(raw_yaml) {
        Ok(c) => c,
        Err(err) => {
            return ParsedFlowBundle {
                parse_error: Some(err.to_string()),
                document: None,
                preflight: json!({
                    "ok": false,
                    "errors": [{ "message": err.to_string() }],
                    "unset_env_vars": [],
                }),
            };
        }
    };

    let doc = case_to_studio_document(&parsed_case);

    // Offline-safe preflight: substitute unset `${env:...}` placeholders only on a
    // temporary copy so cases containing `${env:PASSWORD}` or `${env:BASE_URL}`
    // validate cleanly in the visual editor without requiring live shell secrets.
    let mut temp_case = parsed_case.clone();
    let mut secrets = Secrets::new();
    let mut unset_env_vars = BTreeSet::new();
    let expand_err =
        expand_case_offline_for_studio(&mut temp_case, &mut secrets, &mut unset_env_vars);
    let preflight = match expand_err {
        Err(msg) => json!({
            "ok": false,
            "errors": [{ "message": secrets.redact(&msg) }],
            "unset_env_vars": unset_env_vars.into_iter().collect::<Vec<_>>(),
        }),
        Ok(()) => {
            let mut loaded = LoadedCase::new(path.to_path_buf(), temp_case);
            loaded.source_yaml = Some(raw_yaml.to_string());
            let errors = runner::preflight(std::slice::from_ref(&loaded), registry, &mut secrets);
            let error_items: Vec<Value> = errors
                .iter()
                .map(|e| json!({ "message": secrets.redact(&e.message) }))
                .collect();
            json!({
                "ok": error_items.is_empty(),
                "errors": error_items,
                "unset_env_vars": unset_env_vars.into_iter().collect::<Vec<_>>(),
            })
        }
    };

    ParsedFlowBundle {
        parse_error: None,
        document: Some(doc),
        preflight,
    }
}

fn expand_case_offline_for_studio(
    case: &mut Case,
    secrets: &mut Secrets,
    unset: &mut BTreeSet<String>,
) -> Result<(), String> {
    let mut url_prefix_vars = BTreeSet::new();
    for step in case.steps.iter().chain(&case.finally) {
        collect_url_prefix_vars_value(&step.args, None, &mut url_prefix_vars);
    }
    for (name, val) in &mut case.vars {
        let lower = name.to_ascii_lowercase();
        let url_ctx = matches!(
            lower.as_str(),
            "url" | "connect" | "endpoint" | "base_url" | "origin"
        ) || lower.ends_with("_url")
            || lower.ends_with("_endpoint")
            || lower.ends_with("_origin")
            || url_prefix_vars.contains(name.as_str());
        *val = expand_env_placeholder_offline(val, url_ctx, secrets, unset)?;
    }
    for obs in &mut case.observe {
        expand_value_offline(&mut obs.args, None, secrets, unset)?;
    }
    for rule in &mut case.on_overlay {
        expand_value_offline(&mut rule.when.args, None, secrets, unset)?;
        for s in &mut rule.do_steps {
            expand_value_offline(&mut s.args, None, secrets, unset)?;
        }
    }
    for step in case.steps.iter_mut().chain(case.finally.iter_mut()) {
        expand_value_offline(&mut step.args, None, secrets, unset)?;
    }
    Ok(())
}

fn collect_url_prefix_vars_value(val: &Value, key: Option<&str>, out: &mut BTreeSet<String>) {
    match val {
        Value::String(s) => {
            if let Some(k) = key {
                let l = k.to_ascii_lowercase();
                if matches!(
                    l.as_str(),
                    "url" | "connect" | "endpoint" | "base_url" | "origin"
                ) && let Some(after) = s.trim().strip_prefix("${")
                    && let Some(end) = after.find('}')
                {
                    let name = after[..end].trim();
                    if !name.is_empty() && !name.starts_with("env:") {
                        out.insert(name.to_string());
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_url_prefix_vars_value(item, None, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_url_prefix_vars_value(v, Some(k.as_str()), out);
            }
        }
        _ => {}
    }
}

fn expand_value_offline(
    val: &mut Value,
    key: Option<&str>,
    secrets: &mut Secrets,
    unset: &mut BTreeSet<String>,
) -> Result<(), String> {
    match val {
        Value::String(s) => {
            let url_ctx = key.is_some_and(|k| {
                matches!(
                    k.to_ascii_lowercase().as_str(),
                    "url" | "connect" | "endpoint" | "base_url" | "origin"
                )
            });
            *s = expand_env_placeholder_offline(s, url_ctx, secrets, unset)?;
        }
        Value::Array(items) => {
            for item in items {
                expand_value_offline(item, None, secrets, unset)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                expand_value_offline(v, Some(k.as_str()), secrets, unset)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn expand_env_placeholder_offline(
    text: &str,
    url_ctx: bool,
    secrets: &mut Secrets,
    unset: &mut BTreeSet<String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${env:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let Some(end) = after.find('}') else {
            return Err(format!("unclosed `${{env:...}}` placeholder in `{text}`"));
        };
        let env_name = &after[..end];
        if env_name.is_empty()
            || !env_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(format!("invalid env variable name `{env_name}`"));
        }
        match std::env::var(env_name) {
            Ok(val) => {
                if !val.is_empty() {
                    secrets.record(&val);
                }
                out.push_str(&val);
            }
            Err(_) => {
                unset.insert(env_name.to_string());
                if url_ctx && out.is_empty() && !after[end + 1..].starts_with("://") {
                    out.push_str("http://127.0.0.1:1");
                } else {
                    out.push_str(&format!("env_placeholder_{env_name}"));
                }
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn case_to_studio_document(c: &Case) -> StudioFlowDocument {
    let mut active_ctx = "default".to_string();
    let steps = c
        .steps
        .iter()
        .map(|s| step_to_card(s, &mut active_ctx))
        .collect();
    let finally = c
        .finally
        .iter()
        .map(|s| step_to_card(s, &mut active_ctx))
        .collect();
    let observe = c.observe.iter().map(obs_to_card).collect();
    let on_overlay = c.on_overlay.iter().map(overlay_to_card).collect();
    StudioFlowDocument {
        name: c.name.clone(),
        project: c.project.clone(),
        suite: c.suite.clone(),
        layer: c.layer.clone(),
        tags: c.tags.clone(),
        vars: c.vars.clone(),
        observe,
        on_overlay,
        steps,
        finally,
    }
}

fn obs_to_card(obs: &Observation) -> StudioObservationCard {
    StudioObservationCard {
        name: obs.name.clone(),
        kind: obs.kind.clone(),
        args: obs.args.clone(),
    }
}

fn overlay_to_card(rule: &OverlayRule) -> StudioOverlayCard {
    let mut ctx = "overlay".to_string();
    StudioOverlayCard {
        name: rule.name.clone(),
        when: step_to_card(&rule.when, &mut ctx),
        do_steps: rule
            .do_steps
            .iter()
            .map(|s| step_to_card(s, &mut ctx))
            .collect(),
        max_triggers: rule.max_triggers,
    }
}

fn expect_to_card(exp: &Expectation) -> StudioExpectCard {
    StudioExpectCard {
        path: exp.path.clone(),
        matcher: exp.matcher.comparison().to_string(),
        expected: exp.matcher.expected(),
    }
}

fn step_to_card(step: &Step, active_ctx: &mut String) -> StudioStepCard {
    if (step.action == "browser.open" || step.action == "browser.switch_context")
        && let Some(ctx) = step.args.get("context").and_then(Value::as_str)
        && !ctx.trim().is_empty()
    {
        *active_ctx = ctx.to_string();
    }

    let badge = if step.action.starts_with("browser.") {
        let incognito = step
            .args
            .get("incognito")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if incognito {
            format!("浏览器 · {active_ctx} (隐私)")
        } else {
            format!("浏览器 · {active_ctx}")
        }
    } else if step.action.starts_with("desktop.") {
        "桌面应用".to_string()
    } else if step.action.starts_with("http.") {
        "HTTP 接口".to_string()
    } else {
        step.action.split('.').next().unwrap_or("step").to_string()
    };

    let summary = summarize_step_human(step);
    let bindable_fields = detect_bindable_fields(step);

    let mut save = BTreeMap::new();
    for sv in &step.save {
        save.insert(sv.name.clone(), sv.path.clone());
    }
    let expect = step.expect.iter().map(expect_to_card).collect();
    let retry = step.retry.as_ref().map(|r| StudioRetryCard {
        timeout_ms: r.timeout_ms,
        interval_ms: r.interval_ms,
        until: r.until.iter().map(expect_to_card).collect(),
    });

    StudioStepCard {
        action: step.action.clone(),
        args: step.args.clone(),
        optional: step.optional,
        retry,
        save,
        expect,
        summary,
        context_badge: badge,
        bindable_fields,
    }
}

fn summarize_step_human(step: &Step) -> String {
    let args = step.args.as_object();
    let target = args
        .and_then(|m| {
            m.get("testid")
                .or_else(|| m.get("name"))
                .or_else(|| m.get("text"))
                .or_else(|| m.get("css"))
                .or_else(|| m.get("automation_id"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    match step.action.as_str() {
        "browser.open" => format!(
            "打开页面 {}",
            args.and_then(|m| m.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        "browser.switch_context" => format!(
            "切换到窗口 {}",
            args.and_then(|m| m.get("context"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        "browser.switch_tab" => "切换标签页".to_string(),
        "browser.click" => format!("点击元素 {target}"),
        "browser.type" => {
            let val = args
                .and_then(|m| m.get("text").or_else(|| m.get("value")))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("输入内容 `{val}` → {target}")
        }
        "browser.select" => format!("选择下拉项 → {target}"),
        "browser.read" => {
            let saved: Vec<&str> = step.save.iter().map(|s| s.name.as_str()).collect();
            if saved.is_empty() {
                format!("读取元素 {target}")
            } else {
                format!("提取 {target} → 存为 {}", saved.join(", "))
            }
        }
        "browser.press" => format!(
            "按键 {}",
            args.and_then(|m| m.get("key"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        "http.request" => format!(
            "{} {}",
            args.and_then(|m| m.get("method"))
                .and_then(Value::as_str)
                .unwrap_or("GET"),
            args.and_then(|m| m.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        other => format!("{other} {target}").trim().to_string(),
    }
}

fn detect_bindable_fields(step: &Step) -> Vec<String> {
    let Some(obj) = step.args.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["url", "text", "value", "label", "body"] {
        if obj.get(key).and_then(Value::as_str).is_some() {
            out.push(key.to_string());
        }
    }
    out
}

/// Renders a [`StudioFlowDocument`] back into clean, deterministic standard `da` YAML.
pub(crate) fn render_flow_document_yaml(doc: &StudioFlowDocument) -> String {
    let mut out = String::new();
    out.push_str(&format!("name: {}\n", yaml_scalar_str(&doc.name)));
    if let Some(project) = doc.project.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!("project: {}\n", yaml_scalar_str(project)));
    }
    if let Some(suite) = doc.suite.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!("suite: {}\n", yaml_scalar_str(suite)));
    }
    if let Some(layer) = doc.layer.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!("layer: {}\n", yaml_scalar_str(layer)));
    }
    if !doc.tags.is_empty() {
        out.push_str("tags:\n");
        for tag in &doc.tags {
            out.push_str(&format!("  - {}\n", yaml_scalar_str(tag)));
        }
    }
    if !doc.vars.is_empty() {
        out.push_str("vars:\n");
        for (k, v) in &doc.vars {
            out.push_str(&format!("  {k}: {}\n", yaml_scalar_str(v)));
        }
    }
    if !doc.observe.is_empty() {
        out.push_str("observe:\n");
        for obs in &doc.observe {
            out.push_str(&format!("  {}:\n", obs.name));
            if obs.args.as_object().is_none_or(Map::is_empty) {
                out.push_str(&format!("    {}: {{}}\n", obs.kind));
            } else {
                out.push_str(&format!("    {}:\n", obs.kind));
                write_yaml_value(&mut out, &obs.args, 6);
            }
        }
    }
    if !doc.on_overlay.is_empty() {
        out.push_str("on_overlay:\n");
        for rule in &doc.on_overlay {
            out.push_str(&format!("  - name: {}\n", yaml_scalar_str(&rule.name)));
            if rule.max_triggers != case::DEFAULT_OVERLAY_MAX_TRIGGERS {
                out.push_str(&format!("    max_triggers: {}\n", rule.max_triggers));
            }
            out.push_str("    when:\n");
            write_step_mapping(&mut out, &rule.when, 6);
            out.push_str("    do:\n");
            for step in &rule.do_steps {
                write_step_list_item(&mut out, step, 6);
            }
        }
    }

    out.push_str("steps:\n");
    for step in &doc.steps {
        write_step_list_item(&mut out, step, 2);
    }

    if !doc.finally.is_empty() {
        out.push_str("finally:\n");
        for step in &doc.finally {
            write_step_list_item(&mut out, step, 2);
        }
    }
    out
}

fn write_step_list_item(out: &mut String, step: &StudioStepCard, indent: usize) {
    let pad = " ".repeat(indent);
    let inner_pad = " ".repeat(indent + 2);
    if step.args.as_object().is_none_or(Map::is_empty) {
        out.push_str(&format!("{pad}- {}: {{}}\n", step.action));
    } else {
        out.push_str(&format!("{pad}- {}:\n", step.action));
        write_yaml_value(out, &step.args, indent + 4);
    }
    if step.optional {
        out.push_str(&format!("{inner_pad}optional: true\n"));
    }
    write_step_retry(out, step.retry.as_ref(), indent + 2);
    if !step.save.is_empty() {
        out.push_str(&format!("{inner_pad}save:\n"));
        for (k, v) in &step.save {
            out.push_str(&format!("{inner_pad}  {k}: {}\n", yaml_scalar_str(v)));
        }
    }
    write_step_expect(out, &step.expect, indent + 2);
}

fn write_step_mapping(out: &mut String, step: &StudioStepCard, indent: usize) {
    let pad = " ".repeat(indent);
    if step.args.as_object().is_none_or(Map::is_empty) {
        out.push_str(&format!("{pad}{}: {{}}\n", step.action));
    } else {
        out.push_str(&format!("{pad}{}:\n", step.action));
        write_yaml_value(out, &step.args, indent + 2);
    }
    write_step_retry(out, step.retry.as_ref(), indent);
    write_step_expect(out, &step.expect, indent);
}

fn write_step_retry(out: &mut String, retry: Option<&StudioRetryCard>, indent: usize) {
    let Some(retry) = retry else {
        return;
    };
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}retry:\n"));
    out.push_str(&format!("{pad}  timeout_ms: {}\n", retry.timeout_ms));
    if retry.interval_ms != case::DEFAULT_RETRY_INTERVAL_MS {
        out.push_str(&format!("{pad}  interval_ms: {}\n", retry.interval_ms));
    }
    if !retry.until.is_empty() {
        out.push_str(&format!("{pad}  until:\n"));
        for exp in &retry.until {
            write_expect_item(out, exp, indent + 4);
        }
    }
}

fn write_step_expect(out: &mut String, expect: &[StudioExpectCard], indent: usize) {
    if expect.is_empty() {
        return;
    }
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}expect:\n"));
    for exp in expect {
        write_expect_item(out, exp, indent + 2);
    }
}

fn write_expect_item(out: &mut String, exp: &StudioExpectCard, indent: usize) {
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}- path: {}\n", yaml_scalar_str(&exp.path)));
    match &exp.expected {
        Value::Object(map) if map.is_empty() => {
            out.push_str(&format!("{pad}  {}: {{}}\n", exp.matcher));
        }
        Value::Array(arr) if arr.is_empty() => {
            out.push_str(&format!("{pad}  {}: []\n", exp.matcher));
        }
        Value::Object(_) | Value::Array(_) => {
            out.push_str(&format!("{pad}  {}:\n", exp.matcher));
            write_yaml_value(out, &exp.expected, indent + 4);
        }
        scalar => {
            out.push_str(&format!(
                "{pad}  {}: {}\n",
                exp.matcher,
                yaml_inline_scalar(scalar)
            ));
        }
    }
}

fn write_yaml_value(out: &mut String, val: &Value, indent: usize) {
    let pad = " ".repeat(indent);
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let key = if is_plain_yaml_key(k) {
                    k.clone()
                } else {
                    yaml_scalar_str(k)
                };
                match v {
                    Value::Object(inner) if inner.is_empty() => {
                        out.push_str(&format!("{pad}{key}: {{}}\n"));
                    }
                    Value::Array(arr) if arr.is_empty() => {
                        out.push_str(&format!("{pad}{key}: []\n"));
                    }
                    Value::Object(_) | Value::Array(_) => {
                        out.push_str(&format!("{pad}{key}:\n"));
                        write_yaml_value(out, v, indent + 2);
                    }
                    scalar => {
                        out.push_str(&format!("{pad}{key}: {}\n", yaml_inline_scalar(scalar)));
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(map) if map.is_empty() => {
                        out.push_str(&format!("{pad}- {{}}\n"));
                    }
                    Value::Object(map) => {
                        let mut first = true;
                        for (k, v) in map {
                            let key = if is_plain_yaml_key(k) {
                                k.clone()
                            } else {
                                yaml_scalar_str(k)
                            };
                            let prefix = if first {
                                first = false;
                                format!("{pad}- ")
                            } else {
                                format!("{pad}  ")
                            };
                            match v {
                                Value::Object(inner) if inner.is_empty() => {
                                    out.push_str(&format!("{prefix}{key}: {{}}\n"));
                                }
                                Value::Array(arr) if arr.is_empty() => {
                                    out.push_str(&format!("{prefix}{key}: []\n"));
                                }
                                Value::Object(_) | Value::Array(_) => {
                                    out.push_str(&format!("{prefix}{key}:\n"));
                                    write_yaml_value(out, v, indent + 4);
                                }
                                scalar => {
                                    out.push_str(&format!(
                                        "{prefix}{key}: {}\n",
                                        yaml_inline_scalar(scalar)
                                    ));
                                }
                            }
                        }
                    }
                    Value::Array(arr) if arr.is_empty() => {
                        out.push_str(&format!("{pad}- []\n"));
                    }
                    Value::Array(_) => {
                        out.push_str(&format!("{pad}-\n"));
                        write_yaml_value(out, item, indent + 2);
                    }
                    scalar => {
                        out.push_str(&format!("{pad}- {}\n", yaml_inline_scalar(scalar)));
                    }
                }
            }
        }
        scalar => {
            out.push_str(&format!("{pad}{}\n", yaml_inline_scalar(scalar)));
        }
    }
}

fn is_plain_yaml_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn yaml_inline_scalar(val: &Value) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => yaml_scalar_str(s),
        other => other.to_string(),
    }
}

fn yaml_scalar_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_sandbox_allows_nested_files_and_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!("da-studio-sandbox-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("flows")).expect("create workspace");
        let ws = fs::canonicalize(&dir).expect("canonicalize ws");

        let ok_existing_dir =
            resolve_workspace_path(&ws, Path::new("flows/demo.yaml")).expect("allow nested");
        assert!(ok_existing_dir.starts_with(&ws));

        let ok_new_subdir = resolve_workspace_path(&ws, Path::new("sub/a/flow.yaml"))
            .expect("allow new nested dir");
        assert!(ok_new_subdir.starts_with(&ws));

        assert!(resolve_workspace_path(&ws, Path::new("../escape.yaml")).is_err());
        assert!(resolve_workspace_path(&ws, Path::new("flows/../../escape.yaml")).is_err());
        assert!(resolve_workspace_path(&ws, Path::new("")).is_err());
        assert!(resolve_workspace_path(&ws, Path::new("a\0b.yaml")).is_err());

        let outside = std::env::temp_dir().join("outside-da-studio-file.yaml");
        assert!(resolve_workspace_path(&ws, &outside).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn studio_desktop_output_and_assets_sandbox_blocks_root_dirs_and_symlink_escapes() {
        let base = std::env::temp_dir().join(format!(
            "da-studio-desktop-assets-sandbox-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let ws_raw = base.join("ws");
        let outside_raw = base.join("outside");
        fs::create_dir_all(ws_raw.join("flows")).expect("create workspace + flows");
        fs::create_dir_all(&outside_raw).expect("create outside dir");
        let ws = fs::canonicalize(&ws_raw).expect("canonicalize ws");

        // 1. Valid root & nested YAML paths derive `assets` strictly inside `ws`.
        let (out1, assets1) =
            resolve_studio_desktop_output_and_assets(&ws, "desk.yaml").expect("root flow");
        assert_eq!(out1, ws.join("desk.yaml"));
        assert_eq!(assets1, ws.join("assets"));
        assert!(assets1.starts_with(&ws));

        let (out2, assets2) =
            resolve_studio_desktop_output_and_assets(&ws, "flows/demo.yaml").expect("nested flow");
        assert_eq!(out2, ws.join("flows").join("demo.yaml"));
        assert_eq!(assets2, ws.join("flows").join("assets"));
        assert!(assets2.starts_with(&ws));

        // 2. `.`, `./`, workspace root path, existing subdir, and trailing slash MUST be rejected (`400`)
        // so `out_resolved.parent().join("assets")` can never escape to `<parent>/assets`.
        for bad_dir in [".", "./", "flows", "newdir/", &ws.to_string_lossy()] {
            let err = resolve_studio_desktop_output_and_assets(&ws, bad_dir).expect_err(&format!(
                "expected directory path `{bad_dir}` to be rejected"
            ));
            assert_eq!(err.0, "400 Bad Request", "bad_dir={bad_dir}, err={err:?}");
        }

        // 3. Traversal rejected (`403`).
        let err = resolve_studio_desktop_output_and_assets(&ws, "../escape.yaml")
            .expect_err("traversal must be rejected");
        assert_eq!(err.0, "403 Forbidden");

        // 4. Existing non-directory file at `<out-dir>/assets` rejected (`400`).
        fs::write(ws.join("flows").join("assets"), b"not a dir").expect("write colliding file");
        let err = resolve_studio_desktop_output_and_assets(&ws, "flows/demo.yaml")
            .expect_err("colliding assets file must be rejected");
        assert_eq!(err.0, "400 Bad Request");
        let _ = fs::remove_file(ws.join("flows").join("assets"));

        // 5. Symlink or Windows directory junction at `<ws>/assets -> <outside>` rejected (`403`).
        let link_path = ws_raw.join("assets");
        let created_link = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside_raw, &link_path).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(&outside_raw, &link_path).is_ok()
                    || std::process::Command::new("cmd")
                        .args([
                            "/C",
                            "mklink",
                            "/J",
                            &link_path.to_string_lossy(),
                            &outside_raw.to_string_lossy(),
                        ])
                        .output()
                        .is_ok_and(|o| o.status.success())
            }
            #[cfg(not(any(unix, windows)))]
            {
                false
            }
        };
        if cfg!(any(unix, windows)) {
            assert!(
                created_link,
                "expected symlink or NTFS junction creation to succeed at {}",
                link_path.display()
            );
            let err = resolve_studio_desktop_output_and_assets(&ws, "desk.yaml")
                .expect_err("symlinked out-of-workspace assets dir must be rejected");
            assert_eq!(err.0, "403 Forbidden", "err={err:?}");
            // Clean up link without recursing into target.
            let _ = fs::remove_dir(&link_path).or_else(|_| fs::remove_file(&link_path));
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn flow_document_round_trips_steps_vars_save_and_expect_losslessly() {
        let yaml = r##"name: Studio Roundtrip
vars:
  base_url: "${env:UNSET_STUDIO_BASE_URL}"
  email: alice@example.com
steps:
  - browser.open:
      context: reg
      incognito: true
      url: "${base_url}/register"
  - browser.type:
      css: "#email"
      text: "${email}"
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##;
        let parsed = case::parse(yaml).expect("parse baseline");
        let doc = case_to_studio_document(&parsed);
        assert_eq!(doc.name, "Studio Roundtrip");
        assert_eq!(doc.steps.len(), 3);
        assert!(doc.steps[0].context_badge.contains("隐私"));
        assert!(doc.steps[1].bindable_fields.contains(&"text".to_string()));
        assert_eq!(
            doc.steps[2].save.get("auth_url").map(String::as_str),
            Some("$.text")
        );

        let rendered = render_flow_document_yaml(&doc);
        let reparsed = case::parse(&rendered).expect("reparse rendered yaml");
        assert_eq!(reparsed.name, parsed.name);
        assert_eq!(reparsed.vars, parsed.vars);
        assert_eq!(reparsed.steps.len(), parsed.steps.len());
        assert_eq!(reparsed.steps[2].save, parsed.steps[2].save);
        assert_eq!(reparsed.steps[2].expect, parsed.steps[2].expect);
    }

    #[test]
    fn validate_loopback_studio_url_accepts_base64url_tokens_and_rejects_unsafe_urls() {
        assert!(
            validate_loopback_studio_url(
                "http://127.0.0.1:43210/#token=AbC_123-xyz_DEF-9876543210"
            )
            .is_ok()
        );
        for _ in 0..32 {
            let tok = generate_bearer_token();
            let ui_url = format!("http://127.0.0.1:41234/#token={tok}");
            assert!(
                validate_loopback_studio_url(&ui_url).is_ok(),
                "real generated ui_url rejected: {ui_url}"
            );
        }
        assert!(validate_loopback_studio_url("https://example.com/#token=abc").is_err());
        assert!(validate_loopback_studio_url("http://127.0.0.1:notaport/#token=abc").is_err());
        assert!(validate_loopback_studio_url("http://127.0.0.1:8080/#token=a&calc").is_err());
        assert!(validate_loopback_studio_url("http://127.0.0.1:8080/#token=a b").is_err());
        assert!(validate_loopback_studio_url("http://127.0.0.1:8080@evil.com/").is_err());
    }

    #[test]
    fn flow_document_round_trips_on_overlay_when_expect_and_retry_losslessly() {
        let yaml = r##"name: Overlay Roundtrip
on_overlay:
  - name: dismiss_cookie_banner
    max_triggers: 3
    when:
      browser.read:
        css: "#cookie-banner"
      retry:
        timeout_ms: 1500
        interval_ms: 250
        until:
          - path: $.found
            equals: true
      expect:
        - path: $.text
          contains: "Accept"
    do:
      - browser.click:
          css: "#accept-cookies"
steps:
  - browser.open:
      url: "http://127.0.0.1:8080/"
"##;
        let parsed = case::parse(yaml).expect("parse overlay baseline");
        let doc = case_to_studio_document(&parsed);
        assert_eq!(doc.on_overlay.len(), 1);
        assert_eq!(doc.on_overlay[0].when.expect.len(), 1);
        assert!(doc.on_overlay[0].when.retry.is_some());

        let rendered = render_flow_document_yaml(&doc);
        let reparsed = case::parse(&rendered)
            .unwrap_or_else(|e| panic!("reparse overlay yaml failed: {e}\nyaml:\n{rendered}"));
        assert_eq!(reparsed.on_overlay.len(), 1);
        assert_eq!(reparsed.on_overlay[0].name, parsed.on_overlay[0].name);
        assert_eq!(
            reparsed.on_overlay[0].max_triggers,
            parsed.on_overlay[0].max_triggers
        );
        assert_eq!(
            reparsed.on_overlay[0].when.expect,
            parsed.on_overlay[0].when.expect
        );
        assert_eq!(
            reparsed.on_overlay[0].when.retry,
            parsed.on_overlay[0].when.retry
        );
        assert_eq!(
            reparsed.on_overlay[0].do_steps.len(),
            parsed.on_overlay[0].do_steps.len()
        );
    }

    #[test]
    fn flow_document_round_trips_empty_container_expectations_losslessly() {
        let yaml = r##"name: Empty Container Expects
steps:
  - http.request:
      method: GET
      url: "http://127.0.0.1:8080/items"
    expect:
      - path: $.items
        equals: []
      - path: $.meta
        equals: {}
      - path: $.errors
        not_equals: []
      - path: $.tags
        not_equals: {}
      - path: $.nested
        contains: []
"##;
        let parsed = case::parse(yaml).expect("parse empty container expects");
        let doc = case_to_studio_document(&parsed);
        let rendered = render_flow_document_yaml(&doc);
        assert!(
            rendered.contains("equals: []")
                && rendered.contains("equals: {}")
                && rendered.contains("not_equals: []")
                && rendered.contains("not_equals: {}")
                && rendered.contains("contains: []"),
            "empty array/object expectations must not degrade to null:\n{rendered}"
        );
        let reparsed = case::parse(&rendered)
            .unwrap_or_else(|e| panic!("reparse empty container expects failed: {e}\n{rendered}"));
        assert_eq!(reparsed.steps[0].expect, parsed.steps[0].expect);
    }

    #[test]
    fn validate_optimize_http_payload_blocks_model_hook_and_raw_api_key() {
        assert!(
            validate_optimize_http_payload(&json!({
                "path": "flow.yaml",
                "allow_api_shortcuts": false,
                "model": "openai::gpt-4o-mini",
                "api_key_env": "OPENAI_API_KEY"
            }))
            .is_ok()
        );
        assert!(
            validate_optimize_http_payload(&json!({
                "path": "flow.yaml",
                "model_hook": { "command": "sh", "args": ["-c", "echo hi"] }
            }))
            .is_err()
        );
        assert!(
            validate_optimize_http_payload(&json!({
                "path": "flow.yaml",
                "api_key": "sk-live-secret-123"
            }))
            .is_err()
        );
        // Explicitly null or empty string `api_key` is harmless.
        assert!(
            validate_optimize_http_payload(&json!({
                "path": "flow.yaml",
                "model_hook": null,
                "api_key": ""
            }))
            .is_ok()
        );
    }

    #[test]
    fn summarize_checkpoint_jsonl_deduplicates_retries_and_masks_hashed_keys() {
        let jsonl = concat!(
            r#"{"case_id_sha256":"c1","row_index":1,"row_key":"u1","status":"failed","attempts":1,"duration_ms":120,"timestamp":"2026-12-11T00:00:00Z","error":"timeout"}"#,
            "\n",
            r#"{"case_id_sha256":"c1","row_index":2,"row_key_sha256":"abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789","status":"passed","attempts":1,"duration_ms":90,"timestamp":"2026-12-11T00:00:01Z","exports":{"code":"OK-2"}}"#,
            "\n",
            r#"{"case_id_sha256":"c1","row_index":1,"row_key":"u1","status":"passed","attempts":1,"duration_ms":85,"timestamp":"2026-12-11T00:00:02Z","exports":{"code":"OK-1"}}"#,
            "\n",
            r#"{"case_id_sha256":"c1","row_index":3,"status":"interrupted","attempts":1,"duration_ms":15,"timestamp":"2026-12-11T00:00:03Z"}"#,
            "\n"
        );
        let summary = summarize_checkpoint_jsonl("checkpoint.jsonl", jsonl).expect("parse ckpt");
        assert_eq!(summary["ok"], true);
        assert_eq!(summary["exists"], true);
        assert_eq!(summary["total_records"], 4);
        assert_eq!(summary["counts"]["total"], 3);
        assert_eq!(summary["counts"]["passed"], 2);
        assert_eq!(summary["counts"]["failed"], 0);
        assert_eq!(summary["counts"]["interrupted"], 1);
        let rows = summary["latest_rows"].as_array().expect("latest_rows");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["display_key"], "row 1 (u1)");
        assert_eq!(rows[0]["status"], "passed");
        assert_eq!(rows[1]["display_key"], "row 2 #abcdef01");
        assert_eq!(rows[2]["display_key"], "row 3");
        assert_eq!(rows[2]["status"], "interrupted");

        assert!(summarize_checkpoint_jsonl("checkpoint.jsonl", "{not-json}\n").is_err());
    }
}
