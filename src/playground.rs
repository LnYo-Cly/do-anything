//! Single-file loopback (`127.0.0.1`) interactive Web Playground (`da playground`).
//!
//! Serves a zero-dependency embedded HTML UI (`src/playground.html`) backed by
//! `da session` and the shared `live-preview` CDP screencast + human-takeover
//! relay. Enforces strict loopback binding, non-loopback `Origin` rejection
//! (`403`), constant-time 256-bit CSPRNG bearer authentication (`401`) on all
//! `/api/*` and `/ws` routes, and `Secrets` redaction across responses.

use std::io::{self, Cursor, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::Message;

use crate::core::registry::Registry;
use crate::exit::ExitCode;
use crate::session::export::ExportOptions;
use crate::session::live_preview::{
    HttpHead, PrefixedStream, ScreencastRelayParams, constant_time_eq, generate_bearer_token,
    is_loopback_authority, is_loopback_origin, load_owned_browser_target, read_http_head,
    read_optional_json_body, relay_screencast_ws, write_http_json,
};
use crate::session::model_hook::{
    BuiltinModelSpec, CoordMode, DEFAULT_HOOK_TIMEOUT_MS, ModelHookSpec,
};
use crate::session::{
    self, ActRequest, DEFAULT_ACT_MAX_STEPS, DEFAULT_IDLE_TIMEOUT_MS, DEFAULT_WAIT_FOR_INTERVAL_MS,
    DEFAULT_WAIT_FOR_TIMEOUT_MS, ExtractRequest, LocateRequest, SessionRequest, StepInput,
    WaitForRequest, store,
};

const PLAYGROUND_HTML: &str = include_str!("playground.html");
const POLL_SLICE: Duration = Duration::from_millis(25);
const WS_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const BROWSER_WAIT_POLL: Duration = Duration::from_millis(200);

/// Configuration for [`PlaygroundServer::start`].
#[derive(Debug, Clone)]
pub struct PlaygroundConfig {
    pub sessions_dir: PathBuf,
    /// Optional existing session ID; creates a fresh managed session when `None`.
    pub session_id: Option<String>,
    /// Optional URL opened immediately at startup.
    pub initial_url: Option<String>,
    /// Optional loopback DevTools / `da browser-bridge` endpoint for `browser.open.connect`.
    pub connect: Option<String>,
    /// Launch a headless browser when creating a new browser (`true` by default).
    pub headless: bool,
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    pub port: u16,
    /// Screencast image format (`"jpeg"` or `"png"`).
    pub format: String,
    /// JPEG compression quality (`1..=100`).
    pub quality: u8,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub model_hook: Option<ModelHookSpec>,
    pub model: Option<BuiltinModelSpec>,
    pub plugins: Vec<String>,
    pub base_directory: PathBuf,
}

impl PlaygroundConfig {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(id) = &self.session_id {
            store::validate_session_id(id)?;
        }
        if !matches!(self.format.as_str(), "jpeg" | "png") {
            return Err(format!(
                "invalid screencast format `{}`; use `jpeg` or `png`",
                self.format
            ));
        }
        if self.quality == 0 || self.quality > 100 {
            return Err(format!(
                "invalid screencast quality {}; use 1..=100",
                self.quality
            ));
        }
        if self.max_width == Some(0) || self.max_height == Some(0) {
            return Err("`max_width` and `max_height` must be at least 1".to_string());
        }
        Ok(())
    }
}

struct PlaygroundShared {
    sessions_dir: PathBuf,
    session_dir: PathBuf,
    session_id: String,
    owns_session: bool,
    base_directory: PathBuf,
    connect: Option<String>,
    headless: bool,
    token: String,
    format: String,
    quality: u8,
    max_width: Option<u32>,
    max_height: Option<u32>,
    registry: Registry,
    session_gate: Mutex<()>,
    shutdown: AtomicBool,
    active_clients: AtomicUsize,
    frames_sent: AtomicU64,
}

/// Running loopback `da playground` HTTP + WebSocket server.
pub struct PlaygroundServer {
    addr: SocketAddr,
    shared: Arc<PlaygroundShared>,
    thread: Option<JoinHandle<()>>,
}

impl PlaygroundServer {
    /// Starts the loopback playground server on `127.0.0.1`.
    pub fn start(config: PlaygroundConfig, registry: Registry) -> Result<Self, String> {
        config.validate()?;

        // Validate an explicit `--session` and bind/configure the loopback socket BEFORE
        // creating any new session or spawning Chrome, so bind errors leave zero leaked state.
        if let Some(id) = &config.session_id {
            let dir = config.sessions_dir.join(id);
            if !dir.join(store::STATE_FILE).is_file() {
                return Err(format!(
                    "session `{id}` does not exist; start one with `da session start` or omit `--session`"
                ));
            }
        }

        let token = generate_bearer_token();
        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, config.port));
        let listener = TcpListener::bind(bind_addr).map_err(|error| {
            format!("could not bind playground server on `{bind_addr}`: {error}")
        })?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("could not read playground local address: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("could not configure playground listener: {error}"))?;

        let (session_id, owns_session) = match config.session_id {
            Some(id) => (id, false),
            None => {
                let start_resp = session::handle(
                    SessionRequest::Start {
                        sessions_dir: config.sessions_dir.clone(),
                        idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
                        observe: Vec::new(),
                        model_hook: config.model_hook.clone(),
                        model: config.model.clone(),
                        plugins: config.plugins.clone(),
                        preview_frames: false,
                    },
                    &registry,
                );
                if start_resp.exit_code != ExitCode::Success {
                    let msg = start_resp
                        .payload
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("could not start playground session");
                    return Err(msg.to_string());
                }
                let id = start_resp
                    .payload
                    .get("session_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "session start reply missing `session_id`".to_string())?
                    .to_string();
                (id, true)
            }
        };

        let session_dir = config.sessions_dir.join(&session_id);
        if let Some(url) = &config.initial_url {
            let open_args = build_open_args(
                url,
                None,
                &session_dir,
                config.connect.as_deref(),
                config.headless,
            );
            let open_resp = session::handle(
                SessionRequest::Step {
                    sessions_dir: config.sessions_dir.clone(),
                    id: session_id.clone(),
                    base_directory: config.base_directory.clone(),
                    step: StepInput::Flags {
                        action: "browser.open".to_string(),
                        with_raw: Some(open_args.to_string()),
                        args: Vec::new(),
                        save: Vec::new(),
                    },
                },
                &registry,
            );
            if open_resp.exit_code != ExitCode::Success {
                if owns_session {
                    let _ = session::handle(
                        SessionRequest::Stop {
                            sessions_dir: config.sessions_dir.clone(),
                            id: session_id.clone(),
                        },
                        &registry,
                    );
                }
                let msg = open_resp
                    .payload
                    .pointer("/error/message")
                    .or_else(|| open_resp.payload.pointer("/step/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("could not open initial URL");
                return Err(format!("`browser.open` failed: {msg}"));
            }
        }

        let shared = Arc::new(PlaygroundShared {
            sessions_dir: config.sessions_dir,
            session_dir,
            session_id,
            owns_session,
            base_directory: config.base_directory,
            connect: config.connect,
            headless: config.headless,
            token,
            format: config.format,
            quality: config.quality,
            max_width: config.max_width,
            max_height: config.max_height,
            registry,
            session_gate: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            active_clients: AtomicUsize::new(0),
            frames_sent: AtomicU64::new(0),
        });

        let loop_shared = Arc::clone(&shared);
        let thread = match thread::Builder::new()
            .name("da-playground".to_string())
            .spawn(move || accept_loop(listener, loop_shared))
        {
            Ok(handle) => handle,
            Err(error) => {
                if shared.owns_session {
                    let _ = session::handle(
                        SessionRequest::Stop {
                            sessions_dir: shared.sessions_dir.clone(),
                            id: shared.session_id.clone(),
                        },
                        &shared.registry,
                    );
                }
                return Err(format!("could not spawn playground thread: {error}"));
            }
        };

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
    /// browsers never transmit in HTTP requests or `Referer` headers.
    pub fn ui_url(&self) -> String {
        format!("http://{}/#token={}", self.addr, self.shared.token)
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }

    pub fn token(&self) -> &str {
        &self.shared.token
    }

    pub fn session_id(&self) -> &str {
        &self.shared.session_id
    }

    pub fn announcement_json(&self) -> Value {
        json!({
            "ok": true,
            "session_id": self.shared.session_id,
            "bind": self.addr.to_string(),
            "http_url": self.http_url(),
            "ui_url": self.ui_url(),
            "ws_url": self.ws_url(),
            "token": self.token(),
            "format": self.shared.format,
            "quality": self.shared.quality,
        })
    }

    /// Stops accepting connections, joins worker threads, and closes an auto-created session.
    pub fn shutdown(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if self.shared.owns_session && self.shared.session_dir.exists() {
            let _guard = lock_gate(&self.shared.session_gate);
            let _ = session::handle(
                SessionRequest::Stop {
                    sessions_dir: self.shared.sessions_dir.clone(),
                    id: self.shared.session_id.clone(),
                },
                &self.shared.registry,
            );
        }
    }
}

impl Drop for PlaygroundServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lock_gate(mutex: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn accept_loop(listener: TcpListener, shared: Arc<PlaygroundShared>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !shared.shutdown.load(Ordering::Relaxed) {
        workers.retain(|h| !h.is_finished());
        match listener.accept() {
            Ok((stream, _peer)) => {
                let conn_shared = Arc::clone(&shared);
                if let Ok(handle) = thread::Builder::new()
                    .name("da-playground-conn".to_string())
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

fn handle_connection(mut stream: TcpStream, shared: Arc<PlaygroundShared>) {
    let Ok(head) = read_http_head(&mut stream) else {
        write_http_json(
            &mut stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "malformed HTTP request" }),
        );
        return;
    };

    // Defense-in-depth against DNS rebinding: require a loopback Host header.
    if !head.header("host").is_some_and(is_loopback_authority) {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({ "ok": false, "error": "non-loopback Host refused" }),
        );
        return;
    }

    // Refuse any cross-origin browser request immediately (CSWSH / CSRF protection).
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

    let path = head.target.split('?').next().unwrap_or(&head.target);
    let is_ws_upgrade = head
        .header("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    // Static single-file HTML shell (contains zero secrets or live session data).
    if !is_ws_upgrade && head.method == "GET" && matches!(path, "/" | "/index.html") {
        write_http_html(&mut stream, PLAYGROUND_HTML);
        return;
    }

    // Live screencast + human takeover WebSocket (`/ws`).
    if is_ws_upgrade && path == "/ws" {
        let header_authed = is_bearer_authorized(&head, &shared.token);
        let mut combined = head.raw_head;
        combined.extend_from_slice(&head.extra_bytes);
        let prefixed = PrefixedStream {
            prefix: Cursor::new(combined),
            stream,
        };
        if let Ok(ws) = tungstenite::accept(prefixed) {
            handle_playground_ws(ws, shared, header_authed);
        }
        return;
    }

    // All `/api/*` routes require constant-time Bearer token authentication.
    if !is_bearer_authorized(&head, &shared.token) {
        write_http_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "ok": false, "error": "missing or invalid bearer token" }),
        );
        return;
    }

    let body = if head.method == "POST" {
        match read_optional_json_body(&mut stream, &head) {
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
        ("GET", "/api/status") => handle_api_status(&mut stream, &shared),
        ("POST", "/api/open") => handle_api_open(&mut stream, &shared, &body),
        ("POST", "/api/step") => handle_api_step(&mut stream, &shared, &body),
        ("POST", "/api/snapshot") => handle_api_snapshot(&mut stream, &shared, &body),
        ("POST", "/api/act") => handle_api_act(&mut stream, &shared, &body),
        ("POST", "/api/locate") => handle_api_locate(&mut stream, &shared, &body),
        ("POST", "/api/extract") => handle_api_extract(&mut stream, &shared, &body),
        ("POST", "/api/wait-for") => handle_api_wait_for(&mut stream, &shared, &body),
        ("POST", "/api/pause") => handle_api_pause(&mut stream, &shared, &body),
        ("POST", "/api/resume") => handle_api_resume(&mut stream, &shared),
        ("POST", "/api/export") => handle_api_export(&mut stream, &shared, &body),
        ("POST", "/api/stop") => handle_api_stop(&mut stream, &shared),
        _ => write_http_json(
            &mut stream,
            "404 Not Found",
            &json!({ "ok": false, "error": format!("unknown route `{} {path}`", head.method) }),
        ),
    }
}

fn handle_playground_ws(
    mut ws: tungstenite::WebSocket<PrefixedStream>,
    shared: Arc<PlaygroundShared>,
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

    // Wait for `browser.open` if no browser handle exists yet.
    let mut sent_waiting = false;
    while !shared.shutdown.load(Ordering::Relaxed) {
        if load_owned_browser_target(&shared.session_dir, &shared.session_id).is_ok() {
            break;
        }
        if !sent_waiting {
            if ws
                .send(Message::Text(
                    json!({ "type": "waiting_for_browser", "session_id": shared.session_id })
                        .to_string()
                        .into(),
                ))
                .is_err()
            {
                return;
            }
            sent_waiting = true;
        }
        match ws.read() {
            Ok(Message::Ping(payload)) => {
                if ws.send(Message::Pong(payload)).is_err() {
                    return;
                }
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
                ) =>
            {
                thread::sleep(BROWSER_WAIT_POLL);
            }
            Err(_) => return,
        }
    }

    if shared.shutdown.load(Ordering::Relaxed) {
        let _ = ws.close(None);
        return;
    }

    relay_screencast_ws(
        ws,
        &ScreencastRelayParams {
            session_dir: &shared.session_dir,
            session_id: &shared.session_id,
            format: &shared.format,
            quality: shared.quality,
            max_width: shared.max_width,
            max_height: shared.max_height,
            shutdown: &shared.shutdown,
            active_clients: &shared.active_clients,
            frames_sent: &shared.frames_sent,
        },
    );
}

fn handle_api_status(stream: &mut TcpStream, shared: &PlaygroundShared) {
    let state = store::load_state(&shared.session_dir).ok();
    let flag = store::read_pause_flag(&shared.session_dir);
    let paused_for_human = flag.is_some() || state.as_ref().is_some_and(|s| s.paused_for_human);
    let paused_reason = flag
        .and_then(|f| f.reason)
        .or_else(|| state.as_ref().and_then(|s| s.paused_reason.clone()));
    let has_browser = state
        .as_ref()
        .is_some_and(|s| s.handles.contains_key("browser"));
    let steps = store::load_steps(&shared.session_dir).unwrap_or_default();
    let step_summaries: Vec<Value> = steps
        .iter()
        .map(|s| {
            let mut item = json!({
                "index": s.index,
                "action": s.action,
                "status": s.status,
                "duration_ms": s.duration_ms,
                "used_ref": s.used_ref,
                "fragile": s.fragile,
            });
            if let Some(usage) = &s.usage {
                item["usage"] = usage.clone();
            }
            if let Some(err) = &s.error {
                item["error"] = Value::String(err.clone());
            }
            item
        })
        .collect();
    let mut body = json!({
        "ok": true,
        "session_id": shared.session_id,
        "has_browser": has_browser,
        "paused_for_human": paused_for_human,
        "screencast_active": shared.active_clients.load(Ordering::Relaxed) > 0,
        "frames_sent": shared.frames_sent.load(Ordering::Relaxed),
        "steps": step_summaries,
    });
    if let Some(reason) = paused_reason {
        body["paused_reason"] = Value::String(reason);
    }
    let redacted = redact_for_session(&shared.session_dir, &body);
    write_http_json(stream, "200 OK", &redacted);
}

fn build_open_args(
    url: &str,
    body: Option<&Value>,
    session_dir: &Path,
    default_connect: Option<&str>,
    default_headless: bool,
) -> Value {
    let existing = store::load_state(session_dir)
        .ok()
        .and_then(|state| state.handles.get("browser").cloned());
    let existing_connect = existing
        .as_ref()
        .and_then(|h| h.get("connect"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let existing_profile = existing
        .as_ref()
        .and_then(|h| h.get("profile_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let existing_headless = existing
        .as_ref()
        .and_then(|h| h.get("headless"))
        .and_then(Value::as_bool);
    let existing_width = existing
        .as_ref()
        .and_then(|h| h.get("width"))
        .and_then(Value::as_u64);
    let existing_height = existing
        .as_ref()
        .and_then(|h| h.get("height"))
        .and_then(Value::as_u64);

    let mut open_args = serde_json::Map::new();
    open_args.insert("url".to_string(), Value::String(url.to_string()));
    let connect = body
        .and_then(|b| b.get("connect"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(existing_connect)
        .or_else(|| default_connect.map(str::to_string));
    if let Some(conn) = connect {
        open_args.insert("connect".to_string(), Value::String(conn));
    } else {
        let profile = body
            .and_then(|b| b.get("profile"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(existing_profile);
        if let Some(prof) = profile {
            open_args.insert("profile".to_string(), Value::String(prof));
        }
        let headless = body
            .and_then(|b| b.get("headless"))
            .and_then(Value::as_bool)
            .or(existing_headless)
            .unwrap_or(default_headless);
        open_args.insert("headless".to_string(), Value::Bool(headless));
        let width = body
            .and_then(|b| b.get("width"))
            .and_then(Value::as_u64)
            .or(existing_width)
            .unwrap_or(1280);
        let height = body
            .and_then(|b| b.get("height"))
            .and_then(Value::as_u64)
            .or(existing_height)
            .unwrap_or(800);
        open_args.insert("width".to_string(), json!(width));
        open_args.insert("height".to_string(), json!(height));
    }
    Value::Object(open_args)
}

fn handle_api_open(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let Some(url) = body
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing non-empty `url`" }),
        );
        return;
    };
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        let open_args = build_open_args(
            url,
            Some(body),
            &shared.session_dir,
            shared.connect.as_deref(),
            shared.headless,
        );
        session::handle(
            SessionRequest::Step {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                base_directory: shared.base_directory.clone(),
                step: StepInput::Flags {
                    action: "browser.open".to_string(),
                    with_raw: Some(open_args.to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn handle_api_step(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let Some(action) = body
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing non-empty `action`" }),
        );
        return;
    };
    let with_raw = body
        .get("with_raw")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| body.get("args").map(Value::to_string));
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::Step {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                base_directory: shared.base_directory.clone(),
                step: StepInput::Flags {
                    action: action.to_string(),
                    with_raw,
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn handle_api_snapshot(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::Snapshot {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                scope_ref: body
                    .get("scope_ref")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                max_depth: body
                    .get("max_depth")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok()),
                max_nodes: body
                    .get("max_nodes")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok()),
            },
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn handle_api_act(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let Some(goal) = body.get("goal").and_then(Value::as_str) else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing `goal`" }),
        );
        return;
    };
    let max_steps = body
        .get("max_steps")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(DEFAULT_ACT_MAX_STEPS);
    let timeout_ms = body
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS);
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                base_directory: shared.base_directory.clone(),
                goal: goal.to_string(),
                max_steps,
                evidence: None,
                screenshot: body
                    .get("screenshot")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                som: body.get("som").and_then(Value::as_bool).unwrap_or(false),
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms,
            }),
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn handle_api_locate(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let Some(query) = body.get("query").and_then(Value::as_str) else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing `query`" }),
        );
        return;
    };
    let coord_mode = match body.get("coord_mode").and_then(Value::as_str) {
        Some(raw) => match CoordMode::parse(raw) {
            Ok(mode) => Some(mode),
            Err(err) => {
                write_http_json(
                    stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": err }),
                );
                return;
            }
        },
        None => None,
    };
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                base_directory: shared.base_directory.clone(),
                query: query.to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode,
                deep_think: body
                    .get("deep_think")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                som: body.get("som").and_then(Value::as_bool).unwrap_or(false),
                timeout_ms: body
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS),
                click: body.get("click").and_then(Value::as_bool).unwrap_or(false),
            }),
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn handle_api_extract(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let Some(query) = body.get("query").and_then(Value::as_str) else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing `query`" }),
        );
        return;
    };
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::Extract(ExtractRequest {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                base_directory: shared.base_directory.clone(),
                query: query.to_string(),
                schema: body.get("schema").cloned(),
                evidence: None,
                screenshot: body
                    .get("screenshot")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                save: body.get("save").and_then(Value::as_str).map(str::to_string),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: body
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS),
            }),
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn handle_api_wait_for(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let Some(assertion) = body.get("assertion").and_then(Value::as_str) else {
        write_http_json(
            stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "missing `assertion`" }),
        );
        return;
    };
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::WaitFor(WaitForRequest {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                base_directory: shared.base_directory.clone(),
                assertion: assertion.to_string(),
                timeout_ms: body
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_WAIT_FOR_TIMEOUT_MS),
                interval_ms: body
                    .get("interval_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_WAIT_FOR_INTERVAL_MS),
                evidence: None,
                screenshot: body
                    .get("screenshot")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                call_timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            }),
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn handle_api_pause(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let reason = body.get("reason").and_then(Value::as_str);
    match session::pause_session_dir(&shared.session_dir, &shared.session_id, reason) {
        Ok(payload) => write_http_json(stream, "200 OK", &payload),
        Err((_code, _kind, msg)) => write_http_json(
            stream,
            "409 Conflict",
            &json!({ "ok": false, "error": msg }),
        ),
    }
}

fn handle_api_resume(stream: &mut TcpStream, shared: &PlaygroundShared) {
    match session::resume_session_dir(&shared.session_dir, &shared.session_id) {
        Ok(payload) => write_http_json(stream, "200 OK", &payload),
        Err((_code, _kind, msg)) => write_http_json(
            stream,
            "409 Conflict",
            &json!({ "ok": false, "error": msg }),
        ),
    }
}

fn handle_api_export(stream: &mut TcpStream, shared: &PlaygroundShared, body: &Value) {
    let options = ExportOptions {
        case_name: body
            .get("case_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        include_reads: body
            .get("include_reads")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::Export {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
                options,
                out_path: None,
            },
            &shared.registry,
        )
    };
    if resp.exit_code == ExitCode::Success {
        let mut payload = resp.payload.clone();
        if let Some(yaml) = resp.raw_yaml {
            payload["yaml"] = Value::String(yaml);
        }
        let redacted = redact_for_session(&shared.session_dir, &payload);
        write_http_json(stream, "200 OK", &redacted);
    } else {
        write_session_response(stream, &shared.session_dir, &resp);
    }
}

fn handle_api_stop(stream: &mut TcpStream, shared: &PlaygroundShared) {
    let resp = {
        let _guard = lock_gate(&shared.session_gate);
        session::handle(
            SessionRequest::Stop {
                sessions_dir: shared.sessions_dir.clone(),
                id: shared.session_id.clone(),
            },
            &shared.registry,
        )
    };
    write_session_response(stream, &shared.session_dir, &resp);
}

fn redact_for_session(session_dir: &Path, payload: &Value) -> Value {
    match store::load_state(session_dir) {
        Ok(state) if !state.env_names.is_empty() => {
            store::secrets_from_env_names(&state.env_names).redact_json(payload)
        }
        _ => payload.clone(),
    }
}

fn write_session_response(
    stream: &mut TcpStream,
    session_dir: &Path,
    resp: &session::SessionResponse,
) {
    let status = match resp.exit_code {
        ExitCode::Success => "200 OK",
        ExitCode::Usage => "400 Bad Request",
        ExitCode::InvalidCase => "422 Unprocessable Entity",
        ExitCode::Timeout => "504 Gateway Timeout",
        ExitCode::TestFailure | ExitCode::Environment => "409 Conflict",
        ExitCode::NotImplemented => "501 Not Implemented",
        ExitCode::Interrupted => "503 Service Unavailable",
    };
    let redacted = redact_for_session(session_dir, &resp.payload);
    write_http_json(stream, status, &redacted);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_playground_html_has_no_external_cdn_links() {
        assert!(PLAYGROUND_HTML.contains("do-anything"));
        assert!(!PLAYGROUND_HTML.contains("https://cdn."));
        assert!(!PLAYGROUND_HTML.contains("https://unpkg.com"));
        assert!(!PLAYGROUND_HTML.contains("https://fonts.googleapis.com"));
        assert!(PLAYGROUND_HTML.contains("Authorization"));
        assert!(PLAYGROUND_HTML.contains("history.replaceState"));
    }

    #[test]
    fn build_open_args_inherits_existing_browser_handle_options() {
        let base = std::env::temp_dir().join(format!(
            "da-playground-open-args-{}",
            generate_bearer_token()
        ));
        let _ = std::fs::create_dir_all(&base);

        // 1. Existing session opened with `connect` inherits `connect` and omits launch-only fields.
        let connected_state = json!({
            "schema_version": 1,
            "id": "s-conn",
            "created_at_ms": 1,
            "last_active_ms": 1,
            "idle_timeout_ms": 60_000,
            "handles": {
                "browser": {
                    "mode": "connected",
                    "connect": "http://127.0.0.1:9224",
                    "headless": true,
                    "width": 1280,
                    "height": 800
                }
            }
        });
        std::fs::write(base.join(store::STATE_FILE), connected_state.to_string())
            .expect("write connected state");

        let args = build_open_args(
            "https://example.test/next",
            Some(&json!({})),
            &base,
            None,
            true,
        );
        assert_eq!(args["url"], "https://example.test/next");
        assert_eq!(args["connect"], "http://127.0.0.1:9224");
        assert!(args.get("headless").is_none());
        assert!(args.get("width").is_none());
        assert!(args.get("height").is_none());

        // 2. Existing session opened with custom headed viewport + profile inherits all of them.
        let custom_state = json!({
            "schema_version": 1,
            "id": "s-custom",
            "created_at_ms": 1,
            "last_active_ms": 1,
            "idle_timeout_ms": 60_000,
            "handles": {
                "browser": {
                    "mode": "launched",
                    "profile_name": "work",
                    "headless": false,
                    "width": 960,
                    "height": 640
                }
            }
        });
        std::fs::write(base.join(store::STATE_FILE), custom_state.to_string())
            .expect("write custom state");

        let args = build_open_args(
            "https://example.test/page2",
            Some(&json!({})),
            &base,
            None,
            true,
        );
        assert_eq!(args["url"], "https://example.test/page2");
        assert!(args.get("connect").is_none());
        assert_eq!(args["profile"], "work");
        assert_eq!(args["headless"], false);
        assert_eq!(args["width"], 960);
        assert_eq!(args["height"], 640);

        let _ = std::fs::remove_dir_all(&base);
    }
}
