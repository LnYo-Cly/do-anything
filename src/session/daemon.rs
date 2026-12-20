//! Loopback-only (`127.0.0.1`) persistent `da session daemon`.
//!
//! The daemon keeps one long-lived process that owns interactive session
//! lifecycle across independent HTTP and CLI invocations. Browsers launched for
//! interactive sessions are created by this process (not by a short-lived CLI
//! invocation that may live inside a kill-on-close Windows job object), so they
//! stay alive between commands, and [`SessionDaemon::shutdown`] stops every
//! session under the daemon's sessions directory before the process exits.
//!
//! Security boundaries mirror `preview-bridge`: bound strictly to `127.0.0.1`,
//! loopback `Host` and `Origin` required, and every route requires
//! `Authorization: Bearer <256-bit token>` compared in constant time.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::core::paths;
use crate::core::registry::Registry;
use crate::exit::ExitCode;
use crate::session::export::ExportOptions;
use crate::session::live_preview::{
    BridgeConfig, HttpHead, LivePreviewBridge, constant_time_eq, generate_bearer_token,
    is_loopback_authority, is_loopback_origin, read_http_head, read_optional_json_body,
    write_http_json,
};
use crate::session::model_hook::{BuiltinModelSpec, ModelHookSpec};
use crate::session::{self, SessionRequest, SessionResponse, StepInput, store};

/// Environment variable that makes `da session` subcommands target a running
/// session daemon instead of the standalone file-backed implementation.
pub const DAEMON_ENV: &str = "DA_SESSION_DAEMON";

/// Environment variable holding the bearer token for the daemon URL when the
/// token is not embedded in the URL fragment or query string.
pub const DAEMON_TOKEN_ENV: &str = "DA_SESSION_DAEMON_TOKEN";

/// A loopback session daemon endpoint parsed from `--daemon <URL>` or
/// [`DAEMON_ENV`], plus the bearer token used by every request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonEndpoint {
    /// Loopback host (`127.0.0.1` or `localhost`).
    pub host: String,
    /// Loopback TCP port.
    pub port: u16,
    /// Bearer token sent as `Authorization: Bearer <token>`.
    pub token: String,
}

impl DaemonEndpoint {
    /// Parses `http://127.0.0.1:<port>[#token=<token>|?token=<token>]`, using
    /// `token_override` or [`DAEMON_TOKEN_ENV`] when the URL carries no token.
    pub fn parse(raw: &str, token_override: Option<&str>) -> Result<Self, String> {
        let trimmed = raw.trim();
        let keyword = if trimmed.starts_with("daemon://") {
            "daemon://"
        } else {
            "http://"
        };
        let Some(rest) = trimmed.strip_prefix(keyword) else {
            return Err(format!(
                "invalid daemon URL `{raw}`; use `http://127.0.0.1:<port>#token=<token>`"
            ));
        };
        let (authority, fragment) = match rest.split_once('#') {
            Some((authority, fragment)) => (authority, Some(fragment)),
            None => (rest, None),
        };
        let (authority, query_token) = match authority.split_once('?') {
            Some((authority, query)) => {
                let token = query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("token="))
                    .map(str::to_string);
                (authority, token)
            }
            None => (authority, None),
        };
        let authority = authority.split('/').next().unwrap_or("");
        if !is_loopback_authority(authority) {
            return Err(format!(
                "daemon URL `{raw}` must target loopback (`127.0.0.1` or `localhost`)"
            ));
        }
        let (host, port_text) = match authority.rsplit_once(':') {
            Some((host, port)) => (host.trim_matches(['[', ']']), port),
            None => return Err(format!("daemon URL `{raw}` is missing a port")),
        };
        let port = port_text
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| format!("daemon URL `{raw}` has an invalid port `{port_text}`"))?;
        let fragment_token = fragment.and_then(|fragment| {
            fragment
                .split('&')
                .find_map(|pair| pair.strip_prefix("token="))
                .map(str::to_string)
        });
        let token = fragment_token
            .or(query_token)
            .or_else(|| token_override.map(str::to_string))
            .or_else(|| {
                std::env::var(DAEMON_TOKEN_ENV)
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            })
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                format!(
                    "daemon URL `{raw}` is missing a token; append `#token=<token>` or set `{DAEMON_TOKEN_ENV}`"
                )
            })?;
        Ok(Self {
            host: host.to_string(),
            port,
            token,
        })
    }

    /// Sends one JSON-over-HTTP request to the daemon and returns the parsed
    /// response. `exit_code` mirrors the standalone CLI exit code reported in
    /// the `X-Da-Exit-Code` response header when the daemon sets it.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<DaemonReply, String> {
        if !self.host.eq_ignore_ascii_case("localhost") && self.host != "127.0.0.1" {
            return Err(format!(
                "cannot connect to daemon host `{}`; use `127.0.0.1` or `localhost`",
                self.host
            ));
        }
        let connect_host = "127.0.0.1";
        let ip = connect_host
            .parse::<Ipv4Addr>()
            .map_err(|error| format!("invalid loopback host: {error}"))?;
        let addr = SocketAddr::from((ip, self.port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|error| format!("could not connect to session daemon at `{addr}`: {error}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let payload = match body {
            Some(value) => value.to_string(),
            None => String::new(),
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            self.port,
            self.token,
            payload.len()
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("could not send request to session daemon: {error}"))?;
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .map_err(|error| format!("could not read response from session daemon: {error}"))?;
        let (head, body) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| "invalid HTTP response from session daemon".to_string())?;
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| "missing HTTP status from session daemon".to_string())?;
        let exit_code = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("x-da-exit-code") {
                value.trim().parse::<u8>().ok()
            } else {
                None
            }
        });
        let parsed: Value = serde_json::from_str(body.trim())
            .unwrap_or_else(|_| json!({ "ok": status < 400, "body": body.trim() }));
        Ok(DaemonReply {
            status,
            exit_code,
            payload: parsed,
        })
    }
}

/// Response from one loopback daemon request.
#[derive(Debug, Clone)]
pub struct DaemonReply {
    /// HTTP status code.
    pub status: u16,
    /// Standalone CLI exit code when the daemon reported one.
    pub exit_code: Option<u8>,
    /// Parsed JSON response payload.
    pub payload: Value,
}

impl DaemonReply {
    /// Whether the HTTP response indicates success.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

fn parse_observe_list(
    body: &Map<String, Value>,
    key: &str,
) -> Result<Vec<store::StoredObservation>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| format!("invalid `{key}`: {error}")),
    }
}

fn parse_optional_model<T: serde::de::DeserializeOwned>(
    body: &Map<String, Value>,
    key: &str,
) -> Result<Option<T>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| format!("invalid `{key}`: {error}")),
    }
}

/// Socket poll slice for responsive daemon shutdown.
const POLL_SLICE: Duration = Duration::from_millis(25);

/// Configuration for [`SessionDaemon::start`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Directory that holds session subdirectories (`state.json`, `steps.jsonl`, ...).
    pub sessions_dir: PathBuf,
    /// Default idle timeout applied when `start` does not override it.
    pub idle_timeout_ms: u64,
    /// Loopback TCP port (`0` asks the OS for an ephemeral port on `127.0.0.1`).
    pub port: u16,
    /// Plugin paths stored on sessions the daemon starts.
    pub plugins: Vec<String>,
}

impl DaemonConfig {
    /// Validates daemon configuration before binding any socket.
    pub fn validate(&self) -> Result<(), String> {
        if self.sessions_dir.as_os_str().is_empty() {
            return Err("`sessions_dir` must not be empty".to_string());
        }
        Ok(())
    }
}

/// Result of a clean daemon shutdown.
#[derive(Debug, Clone, Default)]
pub struct ShutdownReport {
    /// Session ids stopped (closed and removed) during shutdown.
    pub stopped: Vec<String>,
    /// Redacted errors from sessions that could not be stopped cleanly.
    pub errors: Vec<String>,
}

struct DaemonShared {
    sessions_dir: PathBuf,
    idle_timeout_ms: u64,
    base_directory: PathBuf,
    plugins: Vec<String>,
    registry: Registry,
    token: String,
    shutdown: AtomicBool,
    bridges: Mutex<BTreeMap<String, LivePreviewBridge>>,
}

/// Handle to a running loopback session daemon.
pub struct SessionDaemon {
    addr: SocketAddr,
    shared: Arc<DaemonShared>,
    thread: Option<JoinHandle<()>>,
    stopped: bool,
}

impl SessionDaemon {
    /// Starts the bearer-authenticated loopback daemon bound strictly to `127.0.0.1`.
    pub fn start(config: DaemonConfig, registry: Registry) -> Result<Self, String> {
        config.validate()?;
        let token = generate_bearer_token();
        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, config.port));
        let listener = TcpListener::bind(bind_addr)
            .map_err(|error| format!("could not bind session daemon on `{bind_addr}`: {error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("could not read session daemon local address: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("could not configure session daemon listener: {error}"))?;

        let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let shared = Arc::new(DaemonShared {
            sessions_dir: config.sessions_dir,
            idle_timeout_ms: config.idle_timeout_ms,
            base_directory,
            plugins: config.plugins,
            registry,
            token,
            shutdown: AtomicBool::new(false),
            bridges: Mutex::new(BTreeMap::new()),
        });
        let loop_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("da-session-daemon".to_string())
            .spawn(move || accept_loop(listener, loop_shared))
            .map_err(|error| format!("could not spawn session daemon thread: {error}"))?;

        Ok(Self {
            addr,
            shared,
            thread: Some(thread),
            stopped: false,
        })
    }

    /// The bound loopback socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The loopback HTTP base URL of this daemon.
    pub fn http_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The per-process bearer token required by every route.
    pub fn token(&self) -> &str {
        &self.shared.token
    }

    /// The directory that holds the daemon's sessions.
    pub fn sessions_dir(&self) -> &Path {
        &self.shared.sessions_dir
    }

    /// Whether `POST /shutdown` (or [`Self::request_shutdown`]) has been requested.
    pub fn shutdown_requested(&self) -> bool {
        self.shared.shutdown.load(Ordering::SeqCst)
    }

    /// Requests the accept loop to stop; the owner must still call [`Self::shutdown`].
    pub fn request_shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
    }

    /// Startup announcement JSON written once to standard output.
    pub fn announcement_json(&self) -> Value {
        json!({
            "ok": true,
            "daemon": true,
            "bind": self.addr.to_string(),
            "http_url": self.http_url(),
            "token": self.token(),
            "sessions_dir": paths::display(&self.shared.sessions_dir),
            "idle_timeout_ms": self.shared.idle_timeout_ms,
        })
    }

    /// Stops accepting connections, shuts down attached preview bridges, and
    /// stops every session under the daemon's sessions directory.
    pub fn shutdown(&mut self) -> ShutdownReport {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let mut report = ShutdownReport::default();
        if self.stopped {
            return report;
        }
        self.stopped = true;
        if let Ok(mut bridges) = self.shared.bridges.lock() {
            for (_, mut bridge) in std::mem::take(&mut *bridges) {
                bridge.shutdown();
            }
        }
        for id in session_ids_in_dir(&self.shared.sessions_dir) {
            let response = session::handle(
                SessionRequest::Stop {
                    sessions_dir: self.shared.sessions_dir.clone(),
                    id: id.clone(),
                },
                &self.shared.registry,
            );
            if response.exit_code == ExitCode::Success {
                report.stopped.push(id);
                continue;
            }
            let message = response
                .payload
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    response
                        .payload
                        .get("errors")
                        .and_then(Value::as_array)
                        .map(|errors| {
                            errors
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .filter(|text| !text.is_empty())
                })
                .unwrap_or_else(|| "unknown error".to_string());
            report
                .errors
                .push(format!("could not stop session `{id}`: {message}"));
        }
        report
    }
}

impl Drop for SessionDaemon {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.shutdown();
        }
    }
}

/// Lists session ids under `sessions_dir` that carry a `state.json`.
fn session_ids_in_dir(sessions_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .filter_map(|entry| entry.ok().map(|item| item.path()))
        .filter(|path| path.is_dir() && path.join(store::STATE_FILE).is_file())
        .filter_map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
        })
        .filter(|name| store::validate_session_id(name).is_ok())
        .collect();
    ids.sort();
    ids
}

fn accept_loop(listener: TcpListener, shared: Arc<DaemonShared>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !shared.shutdown.load(Ordering::Relaxed) {
        workers.retain(|handle| !handle.is_finished());
        match listener.accept() {
            Ok((stream, _peer)) => {
                let conn_shared = Arc::clone(&shared);
                if let Ok(handle) = thread::Builder::new()
                    .name("da-session-daemon-conn".to_string())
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

fn bad_request(stream: &mut TcpStream, message: &str) {
    write_http_json(
        stream,
        "400 Bad Request",
        &json!({ "ok": false, "error": message }),
    );
}

fn handle_connection(mut stream: TcpStream, shared: Arc<DaemonShared>) {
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

    // Defense-in-depth against Cross-Site WebSocket Hijacking (CSWSH): reject
    // any browser request originating from a non-loopback Origin.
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

    let provided = head
        .header("authorization")
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim);
    let authorized = provided
        .is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), shared.token.as_bytes()));
    if !authorized {
        write_http_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "ok": false, "error": "missing or invalid bearer token" }),
        );
        return;
    }

    let path = head.target.split('?').next().unwrap_or(&head.target);
    match (head.method.as_str(), path) {
        ("GET", "/status") => handle_status(&mut stream, &shared),
        ("GET", "/list") => handle_list(&mut stream, &shared),
        ("POST", "/start") => handle_start(&mut stream, &head, &shared),
        ("POST", "/step") => handle_step(&mut stream, &head, &shared),
        ("POST", "/snapshot") => handle_snapshot(&mut stream, &head, &shared),
        ("POST", "/pause") => handle_pause(&mut stream, &head, &shared),
        ("POST", "/resume") => handle_resume(&mut stream, &head, &shared),
        ("POST", "/privacy") => handle_privacy(&mut stream, &head, &shared),
        ("POST", "/export") => handle_export(&mut stream, &head, &shared),
        ("POST", "/stop") => handle_stop(&mut stream, &head, &shared),
        ("POST", "/shutdown") => handle_shutdown(&mut stream, &shared),
        ("POST", "/preview-bridge") => handle_preview_bridge_start(&mut stream, &head, &shared),
        ("POST", "/preview-bridge/stop") => handle_preview_bridge_stop(&mut stream, &head, &shared),
        _ => write_http_json(
            &mut stream,
            "404 Not Found",
            &json!({ "ok": false, "error": format!("unknown route `{} {path}`", head.method) }),
        ),
    }
}

fn read_json_object(stream: &mut TcpStream, head: &HttpHead) -> Result<Map<String, Value>, String> {
    match read_optional_json_body(stream, head)? {
        None => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map),
        Some(_) => Err("request body must be a JSON object".to_string()),
    }
}

fn required_string(body: &Map<String, Value>, key: &str) -> Result<String, String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("missing string `{key}` in request body"))
}

fn optional_string(body: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn optional_bool(body: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn optional_u64(body: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a non-negative integer")),
    }
}

fn write_session_response(stream: &mut TcpStream, response: &SessionResponse) {
    let status = match response.exit_code {
        ExitCode::Success => "200 OK",
        ExitCode::Usage => "400 Bad Request",
        ExitCode::InvalidCase => "422 Unprocessable Entity",
        ExitCode::Timeout => "504 Gateway Timeout",
        ExitCode::TestFailure | ExitCode::Environment => "409 Conflict",
        ExitCode::NotImplemented => "501 Not Implemented",
        ExitCode::Interrupted => "503 Service Unavailable",
    };
    write_http_json_with_exit_code(stream, status, response.exit_code as u8, &response.payload);
}

/// Writes an HTTP JSON response carrying `X-Da-Exit-Code` so daemon callers
/// (and the `da session --daemon` CLI bridge) preserve standalone exit codes.
fn write_http_json_with_exit_code(
    stream: &mut TcpStream,
    status: &str,
    exit_code: u8,
    body: &Value,
) {
    let payload = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Da-Exit-Code: {exit_code}\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Runs one session request on behalf of the daemon process. Browsers opened
/// by this request are owned directly by the daemon (host-owned) so they
/// survive between independent HTTP requests and are torn down on shutdown.
fn hosted_handle(shared: &DaemonShared, request: SessionRequest) -> SessionResponse {
    session::set_daemon_hosted(true);
    let response = session::handle(request, &shared.registry);
    session::set_daemon_hosted(false);
    response
}

fn write_operation_error(stream: &mut TcpStream, error: (ExitCode, &'static str, String)) {
    let (_code, kind, message) = error;
    let status = match kind {
        "not_found" => "404 Not Found",
        "busy" => "409 Conflict",
        _ => "500 Internal Server Error",
    };
    write_http_json(stream, status, &json!({ "ok": false, "error": message }));
}

fn handle_status(stream: &mut TcpStream, shared: &DaemonShared) {
    let active_sessions = session_ids_in_dir(&shared.sessions_dir);
    write_http_json(
        stream,
        "200 OK",
        &json!({
            "ok": true,
            "daemon": true,
            "sessions_dir": paths::display(&shared.sessions_dir),
            "idle_timeout_ms": shared.idle_timeout_ms,
            "active_sessions": active_sessions,
        }),
    );
}

fn handle_list(stream: &mut TcpStream, shared: &DaemonShared) {
    let response = hosted_handle(
        shared,
        SessionRequest::List {
            sessions_dir: shared.sessions_dir.clone(),
            idle_override_ms: None,
        },
    );
    write_session_response(stream, &response);
}

fn handle_start(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let idle_timeout_ms = match optional_u64(&body, "idle_timeout_ms") {
        Ok(Some(value)) => value,
        Ok(None) => shared.idle_timeout_ms,
        Err(message) => return bad_request(stream, &message),
    };
    let preview_frames = match optional_bool(&body, "preview_frames", false) {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let observe = match parse_observe_list(&body, "observe") {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let model_hook: Option<ModelHookSpec> = match parse_optional_model(&body, "model_hook") {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let model: Option<BuiltinModelSpec> = match parse_optional_model(&body, "model") {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let response = hosted_handle(
        shared,
        SessionRequest::Start {
            sessions_dir: shared.sessions_dir.clone(),
            idle_timeout_ms,
            observe,
            model_hook,
            model,
            plugins: shared.plugins.clone(),
            preview_frames,
        },
    );
    write_session_response(stream, &response);
}

fn handle_step(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    // A complete step definition (`--step`, `--file`, stdin) travels verbatim as
    // `text` so `expect`, `optional` and `save` reach the same parser the
    // standalone file-backed path uses. Flags-only steps use `action`/`args`.
    let text_step = match body.get("text") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        Some(Value::String(_)) => return bad_request(stream, "`text` must not be empty"),
        Some(_) => return bad_request(stream, "`text` must be a string"),
    };
    let step = if let Some(text) = text_step {
        if body.contains_key("action") {
            return bad_request(stream, "pass either `text` or `action`, not both");
        }
        StepInput::Text(text)
    } else {
        let action = match required_string(&body, "action") {
            Ok(action) => action,
            Err(message) => return bad_request(stream, &message),
        };
        let args = match body.get("args") {
            None | Some(Value::Null) => json!({}),
            Some(Value::Object(map)) => Value::Object(map.clone()),
            Some(_) => return bad_request(stream, "`args` must be a JSON object"),
        };
        let save = match body.get("save") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Object(map)) => {
                let mut pairs = Vec::with_capacity(map.len());
                for (name, value) in map {
                    let Some(path) = value.as_str() else {
                        return bad_request(stream, "`save` values must be JSONPath strings");
                    };
                    pairs.push((name.clone(), path.to_string()));
                }
                pairs
            }
            Some(_) => return bad_request(stream, "`save` must be a JSON object"),
        };
        StepInput::Flags {
            action,
            with_raw: Some(args.to_string()),
            args: Vec::new(),
            save,
        }
    };
    let response = hosted_handle(
        shared,
        SessionRequest::Step {
            sessions_dir: shared.sessions_dir.clone(),
            id,
            base_directory: shared.base_directory.clone(),
            step,
        },
    );
    write_session_response(stream, &response);
}

/// Builds the daemon `/step` request body from a CLI [`super::StepInput`].
///
/// A complete step definition (`StepInput::Text`) is sent verbatim so the daemon
/// parses it with the same `parse_single_step` call standalone mode uses and
/// keeps `expect`, `optional` and `save`. Flag-built steps (`--arg`, `--with`,
/// `--save`) are resolved here with the same parser standalone mode uses and
/// sent as `{id, action, args, save}`.
pub fn step_input_request(
    id: &str,
    input: super::StepInput,
    registry: &Registry,
) -> Result<Value, String> {
    if let super::StepInput::Text(text) = &input {
        return Ok(json!({ "id": id, "text": text }));
    }
    let step = super::parse_step_input(input, registry)?;
    let save: Map<String, Value> = step
        .save
        .iter()
        .map(|item| (item.name.clone(), Value::String(item.path.clone())))
        .collect();
    Ok(json!({
        "id": id,
        "action": step.action,
        "args": step.args,
        "save": Value::Object(save),
    }))
}

fn handle_snapshot(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    let scope_ref = match optional_string(&body, "ref") {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let max_depth = match optional_u64(&body, "max_depth") {
        Ok(value) => value.map(|value| value as usize),
        Err(message) => return bad_request(stream, &message),
    };
    let max_nodes = match optional_u64(&body, "max_nodes") {
        Ok(value) => value.map(|value| value as usize),
        Err(message) => return bad_request(stream, &message),
    };
    let response = hosted_handle(
        shared,
        SessionRequest::Snapshot {
            sessions_dir: shared.sessions_dir.clone(),
            id,
            scope_ref,
            max_depth,
            max_nodes,
        },
    );
    write_session_response(stream, &response);
}

fn handle_pause(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    if let Err(message) = store::validate_session_id(&id) {
        return bad_request(stream, &message);
    }
    let reason = match optional_string(&body, "reason") {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let suppress_recording = match optional_bool(&body, "suppress_recording", false) {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    match session::pause_session_dir_with_privacy(
        &shared.sessions_dir.join(&id),
        &id,
        reason.as_deref(),
        suppress_recording,
    ) {
        Ok(payload) => write_http_json(stream, "200 OK", &payload),
        Err(error) => write_operation_error(stream, error),
    }
}

fn handle_resume(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    if let Err(message) = store::validate_session_id(&id) {
        return bad_request(stream, &message);
    }
    let keep_privacy = match optional_bool(&body, "keep_privacy", false) {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    match session::resume_session_dir_with_privacy(
        &shared.sessions_dir.join(&id),
        &id,
        keep_privacy,
    ) {
        Ok(payload) => write_http_json(stream, "200 OK", &payload),
        Err(error) => write_operation_error(stream, error),
    }
}

fn handle_privacy(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    if let Err(message) = store::validate_session_id(&id) {
        return bad_request(stream, &message);
    }
    let enabled = match body.get("enabled") {
        Some(Value::Bool(value)) => *value,
        _ => return bad_request(stream, "missing boolean `enabled`"),
    };
    match session::set_privacy_session_dir(&shared.sessions_dir.join(&id), &id, enabled) {
        Ok(payload) => write_http_json(stream, "200 OK", &payload),
        Err(error) => write_operation_error(stream, error),
    }
}

fn handle_export(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    let case_name = match optional_string(&body, "case_name") {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let include_reads = match optional_bool(&body, "include_reads", false) {
        Ok(value) => value,
        Err(message) => return bad_request(stream, &message),
    };
    let out_path = match optional_string(&body, "out") {
        Ok(value) => value.map(PathBuf::from),
        Err(message) => return bad_request(stream, &message),
    };
    let response = hosted_handle(
        shared,
        SessionRequest::Export {
            sessions_dir: shared.sessions_dir.clone(),
            id,
            options: ExportOptions {
                case_name,
                include_reads,
            },
            out_path,
        },
    );
    write_session_response(stream, &response);
}

fn handle_stop(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    let response = hosted_handle(
        shared,
        SessionRequest::Stop {
            sessions_dir: shared.sessions_dir.clone(),
            id,
        },
    );
    write_session_response(stream, &response);
}

fn handle_shutdown(stream: &mut TcpStream, shared: &DaemonShared) {
    shared.shutdown.store(true, Ordering::SeqCst);
    write_http_json(
        stream,
        "200 OK",
        &json!({ "ok": true, "shutting_down": true }),
    );
}

fn handle_preview_bridge_start(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    let port = match optional_u64(&body, "port") {
        Ok(Some(value)) => match u16::try_from(value) {
            Ok(port) => port,
            Err(_) => return bad_request(stream, "`port` must fit in 0..=65535"),
        },
        Ok(None) => 0,
        Err(message) => return bad_request(stream, &message),
    };
    let format = match optional_string(&body, "format") {
        Ok(value) => value.unwrap_or_else(|| "jpeg".to_string()),
        Err(message) => return bad_request(stream, &message),
    };
    let quality = match optional_u64(&body, "quality") {
        Ok(Some(value)) => match u8::try_from(value) {
            Ok(quality) => quality,
            Err(_) => return bad_request(stream, "`quality` must fit in 1..=100"),
        },
        Ok(None) => 80,
        Err(message) => return bad_request(stream, &message),
    };
    let max_width = match optional_u64(&body, "max_width") {
        Ok(Some(value)) => match u32::try_from(value) {
            Ok(width) => Some(width),
            Err(_) => return bad_request(stream, "`max_width` is too large"),
        },
        Ok(None) => None,
        Err(message) => return bad_request(stream, &message),
    };
    let max_height = match optional_u64(&body, "max_height") {
        Ok(Some(value)) => match u32::try_from(value) {
            Ok(height) => Some(height),
            Err(_) => return bad_request(stream, "`max_height` is too large"),
        },
        Ok(None) => None,
        Err(message) => return bad_request(stream, &message),
    };
    let config = BridgeConfig {
        sessions_dir: shared.sessions_dir.clone(),
        session_id: id.clone(),
        port,
        format,
        quality,
        max_width,
        max_height,
    };
    if let Err(message) = config.validate() {
        return bad_request(stream, &message);
    }
    let bridge = match LivePreviewBridge::start(config) {
        Ok(bridge) => bridge,
        Err(message) => {
            write_http_json(
                stream,
                "409 Conflict",
                &json!({ "ok": false, "error": message }),
            );
            return;
        }
    };
    let announcement = bridge.announcement_json();
    let mut bridge = bridge;
    let previous = match shared.bridges.lock() {
        Ok(mut bridges) => bridges.insert(id.clone(), bridge),
        Err(_) => {
            bridge.shutdown();
            write_http_json(
                stream,
                "500 Internal Server Error",
                &json!({ "ok": false, "error": "preview bridge registry is unavailable" }),
            );
            return;
        }
    };
    if let Some(mut old) = previous {
        old.shutdown();
    }
    write_http_json(stream, "200 OK", &announcement);
}

fn handle_preview_bridge_stop(stream: &mut TcpStream, head: &HttpHead, shared: &DaemonShared) {
    let body = match read_json_object(stream, head) {
        Ok(body) => body,
        Err(message) => return bad_request(stream, &message),
    };
    let id = match required_string(&body, "id") {
        Ok(id) => id,
        Err(message) => return bad_request(stream, &message),
    };
    let removed = match shared.bridges.lock() {
        Ok(mut bridges) => bridges.remove(&id),
        Err(_) => None,
    };
    match removed {
        Some(mut bridge) => {
            bridge.shutdown();
            write_http_json(
                stream,
                "200 OK",
                &json!({ "ok": true, "session_id": id, "stopped": true }),
            );
        }
        None => write_http_json(
            stream,
            "404 Not Found",
            &json!({
                "ok": false,
                "error": format!("no preview bridge attached to session `{id}`")
            }),
        ),
    }
}
