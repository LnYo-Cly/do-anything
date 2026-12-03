//! Loopback-only (`127.0.0.1`) DevTools bridge for the zero-build MV3 Chrome extension.
//!
//! Modern Chrome (136+) blocks `--remote-debugging-port` on default user profiles.
//! `da browser-bridge` accepts an authenticated WebSocket uplink from the unpacked
//! MV3 extension under `extensions/chrome-bridge/` (which uses `chrome.debugger`
//! on user-approved tabs) and exposes a standard loopback Chrome DevTools facade
//! (`GET /json/version` and `/devtools/browser/<token>`), so existing
//! `browser.open: { connect: "http://127.0.0.1:<port>" }` and
//! `DA_BROWSER_CONNECT=http://127.0.0.1:<port>` (`connect: "auto"`) work across
//! `da run`, `da session`, `da repair`, `da mcp`, and `da playground` with zero
//! changes to the CDP driver and zero new Cargo dependencies.

use std::collections::BTreeMap;
use std::io::{self, Cursor};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::Message;

use crate::session::live_preview::{
    PrefixedStream, constant_time_eq, generate_bearer_token, is_loopback_authority,
    is_loopback_origin, read_http_head, write_http_json,
};

/// Socket poll slice for responsive shutdown and bidirectional relay.
const POLL_SLICE: Duration = Duration::from_millis(10);
/// Maximum time allowed for an extension client to send its initial `auth` frame.
const WS_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum time a CDP client waits for one extension-forwarded CDP command reply.
const CDP_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Minimum custom token length when `--token` is supplied explicitly.
const MIN_CUSTOM_TOKEN_LEN: usize = 16;

/// Configuration for [`BrowserBridgeServer::start`].
#[derive(Debug, Clone, Default)]
pub struct BridgeServerConfig {
    /// Loopback TCP port (`0` selects an ephemeral port on `127.0.0.1`).
    pub port: u16,
    /// Optional explicit pairing token (>= 16 URL-safe bytes). Generates a 256-bit
    /// CSPRNG token when `None`.
    pub token: Option<String>,
}

impl BridgeServerConfig {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(tok) = &self.token {
            let trimmed = tok.trim();
            if trimmed.len() < MIN_CUSTOM_TOKEN_LEN {
                return Err(format!(
                    "`--token` must be at least {MIN_CUSTOM_TOKEN_LEN} characters long"
                ));
            }
            if !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                return Err(
                    "`--token` may only contain ASCII letters, digits, `-`, `_`, and `.`"
                        .to_string(),
                );
            }
        }
        Ok(())
    }
}

enum ClientInbound {
    Event(String),
    Reply(u64, Value),
}

struct PendingReply {
    client_id: u64,
    is_attach: bool,
    detach_session_id: Option<String>,
}

struct HubState {
    extension_gen: u64,
    extension_tx: Option<mpsc::Sender<String>>,
    pending_replies: BTreeMap<u64, PendingReply>,
    clients: BTreeMap<u64, mpsc::Sender<ClientInbound>>,
    session_owners: BTreeMap<String, u64>,
    next_bridge_id: u64,
    next_client_id: u64,
    attached_tabs: Vec<Value>,
}

impl HubState {
    fn new() -> Self {
        Self {
            extension_gen: 0,
            extension_tx: None,
            pending_replies: BTreeMap::new(),
            clients: BTreeMap::new(),
            session_owners: BTreeMap::new(),
            next_bridge_id: 1,
            next_client_id: 1,
            attached_tabs: Vec::new(),
        }
    }
}

struct BridgeServerShared {
    addr: SocketAddr,
    token: String,
    shutdown: AtomicBool,
    commands_forwarded: AtomicU64,
    events_forwarded: AtomicU64,
    hub: Mutex<HubState>,
}

/// Running loopback MV3 Chrome extension bridge server.
pub struct BrowserBridgeServer {
    shared: Arc<BridgeServerShared>,
    thread: Option<JoinHandle<()>>,
}

impl BrowserBridgeServer {
    /// Starts the bridge strictly on `127.0.0.1`.
    pub fn start(config: BridgeServerConfig) -> Result<Self, String> {
        config.validate()?;
        let token = config
            .token
            .map(|t| t.trim().to_string())
            .unwrap_or_else(generate_bearer_token);

        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, config.port));
        let listener = TcpListener::bind(bind_addr)
            .map_err(|error| format!("could not bind browser-bridge on `{bind_addr}`: {error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("could not read browser-bridge local address: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("could not configure browser-bridge listener: {error}"))?;

        let shared = Arc::new(BridgeServerShared {
            addr,
            token,
            shutdown: AtomicBool::new(false),
            commands_forwarded: AtomicU64::new(0),
            events_forwarded: AtomicU64::new(0),
            hub: Mutex::new(HubState::new()),
        });
        let loop_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("da-browser-bridge".to_string())
            .spawn(move || accept_loop(listener, loop_shared))
            .map_err(|error| format!("could not spawn browser-bridge thread: {error}"))?;

        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.shared.addr
    }

    pub fn http_url(&self) -> String {
        format!("http://{}", self.shared.addr)
    }

    pub fn extension_ws_url(&self) -> String {
        format!("ws://{}/extension", self.shared.addr)
    }

    pub fn devtools_ws_url(&self) -> String {
        format!(
            "ws://{}/devtools/browser/{}",
            self.shared.addr, self.shared.token
        )
    }

    pub fn token(&self) -> &str {
        &self.shared.token
    }

    pub fn extension_connected(&self) -> bool {
        lock_hub(&self.shared.hub).extension_tx.is_some()
    }

    /// Startup announcement JSON printed once when launching `da browser-bridge`.
    pub fn announcement_json(&self) -> Value {
        json!({
            "ok": true,
            "bind": self.shared.addr.to_string(),
            "http_url": self.http_url(),
            "extension_ws_url": self.extension_ws_url(),
            "token": self.token(),
            "connect": self.http_url(),
            "env_hint": format!("DA_BROWSER_CONNECT={}", self.http_url()),
        })
    }

    /// Stops accepting connections and joins the bridge server thread cleanly.
    pub fn shutdown(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        // Drop active extension channel so worker threads exit promptly.
        {
            let mut hub = lock_hub(&self.shared.hub);
            hub.extension_tx = None;
            hub.pending_replies.clear();
            hub.clients.clear();
            hub.session_owners.clear();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BrowserBridgeServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lock_hub(mutex: &Mutex<HubState>) -> std::sync::MutexGuard<'_, HubState> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Returns true when `origin` is a `chrome-extension://<id>` origin with a valid ID.
pub(crate) fn is_extension_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    let Some(rest) = trimmed.strip_prefix("chrome-extension://") else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains('/')
        && !rest.contains('?')
        && !rest.contains('#')
        && !rest.contains('@')
        && rest.chars().all(|c| c.is_ascii_alphanumeric())
}

fn accept_loop(listener: TcpListener, shared: Arc<BridgeServerShared>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !shared.shutdown.load(Ordering::Relaxed) {
        workers.retain(|h| !h.is_finished());
        match listener.accept() {
            Ok((stream, _peer)) => {
                let conn_shared = Arc::clone(&shared);
                if let Ok(handle) = thread::Builder::new()
                    .name("da-browser-bridge-conn".to_string())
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

fn handle_connection(mut stream: TcpStream, shared: Arc<BridgeServerShared>) {
    let Ok(head) = read_http_head(&mut stream) else {
        write_http_json(
            &mut stream,
            "400 Bad Request",
            &json!({ "ok": false, "error": "malformed HTTP request" }),
        );
        return;
    };

    // Defense-in-depth against DNS rebinding (especially for `/json/version`):
    // require every request to carry a loopback Host header.
    if !head.header("host").is_some_and(is_loopback_authority) {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({ "ok": false, "error": "non-loopback Host refused" }),
        );
        return;
    }

    let path = head.target.split('?').next().unwrap_or(&head.target);
    let is_ws_upgrade = head
        .header("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    // Extension WebSocket uplink (`/extension`): allows chrome-extension:// or loopback Origin.
    if is_ws_upgrade && path == "/extension" {
        if let Some(origin) = head.header("origin")
            && !is_extension_origin(origin)
            && !is_loopback_origin(origin)
        {
            write_http_json(
                &mut stream,
                "403 Forbidden",
                &json!({ "ok": false, "error": "Origin not allowed on /extension" }),
            );
            return;
        }
        let header_authed = check_bearer_header(&head, &shared.token);
        let mut combined = head.raw_head;
        combined.extend_from_slice(&head.extra_bytes);
        let prefixed = PrefixedStream {
            prefix: Cursor::new(combined),
            stream,
        };
        if let Ok(ws) = tungstenite::accept(prefixed) {
            handle_extension_ws(ws, shared, header_authed);
        }
        return;
    }

    // All non-extension routes require loopback Origin (or no Origin header) to stop CSWSH/CSRF.
    if let Some(origin) = head.header("origin")
        && !is_loopback_origin(origin)
        && !(path == "/status" && is_extension_origin(origin))
    {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({ "ok": false, "error": "non-loopback Origin refused" }),
        );
        return;
    }

    // Standard DevTools browser WebSocket endpoint (`/devtools/browser/<token>`).
    if is_ws_upgrade && let Some(candidate_token) = path.strip_prefix("/devtools/browser/") {
        if !constant_time_eq(candidate_token.as_bytes(), shared.token.as_bytes()) {
            write_http_json(
                &mut stream,
                "401 Unauthorized",
                &json!({ "ok": false, "error": "invalid browser-bridge token" }),
            );
            return;
        }
        let mut combined = head.raw_head;
        combined.extend_from_slice(&head.extra_bytes);
        let prefixed = PrefixedStream {
            prefix: Cursor::new(combined),
            stream,
        };
        if let Ok(ws) = tungstenite::accept(prefixed) {
            handle_cdp_client_ws(ws, shared);
        }
        return;
    }

    match (head.method.as_str(), path) {
        ("GET", "/json/version") => {
            let ws_url = format!("ws://{}/devtools/browser/{}", shared.addr, shared.token);
            write_http_json(
                &mut stream,
                "200 OK",
                &json!({
                    "Browser": "Chrome-MV3-Bridge/1.0",
                    "Protocol-Version": "1.3",
                    "webSocketDebuggerUrl": ws_url,
                }),
            );
        }
        ("GET", "/status") => {
            if !check_bearer_header(&head, &shared.token) {
                write_http_json(
                    &mut stream,
                    "401 Unauthorized",
                    &json!({ "ok": false, "error": "missing or invalid bearer token" }),
                );
                return;
            }
            let (connected, tabs) = {
                let hub = lock_hub(&shared.hub);
                (hub.extension_tx.is_some(), hub.attached_tabs.clone())
            };
            write_http_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "extension_connected": connected,
                    "attached_tabs": tabs,
                    "commands_forwarded": shared.commands_forwarded.load(Ordering::Relaxed),
                    "events_forwarded": shared.events_forwarded.load(Ordering::Relaxed),
                }),
            );
        }
        _ => write_http_json(
            &mut stream,
            "404 Not Found",
            &json!({ "ok": false, "error": format!("unknown route `{} {path}`", head.method) }),
        ),
    }
}

fn check_bearer_header(head: &crate::session::live_preview::HttpHead, token: &str) -> bool {
    head.header("authorization")
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim)
        .is_some_and(|cand| constant_time_eq(cand.as_bytes(), token.as_bytes()))
}

fn authenticate_ws_first_frame(
    ws: &mut tungstenite::WebSocket<PrefixedStream>,
    expected_token: &str,
    shutdown: &AtomicBool,
) -> bool {
    let deadline = Instant::now() + WS_AUTH_TIMEOUT;
    let _ = ws.get_ref().stream.set_read_timeout(Some(POLL_SLICE));
    while !shutdown.load(Ordering::Relaxed) && Instant::now() < deadline {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let parsed: Result<Value, _> = serde_json::from_str(&text);
                if let Ok(val) = parsed
                    && val.get("type").and_then(Value::as_str) == Some("auth")
                    && let Some(cand) = val.get("token").and_then(Value::as_str)
                    && constant_time_eq(cand.as_bytes(), expected_token.as_bytes())
                {
                    return true;
                }
                let _ = ws.send(Message::Text(
                    json!({ "type": "error", "message": "unauthorized" })
                        .to_string()
                        .into(),
                ));
                return false;
            }
            Ok(Message::Ping(payload)) => {
                let _ = ws.send(Message::Pong(payload));
            }
            Ok(Message::Close(_)) => return false,
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return false,
        }
    }
    let _ = ws.send(Message::Text(
        json!({ "type": "error", "message": "authentication timed out" })
            .to_string()
            .into(),
    ));
    false
}

fn handle_extension_ws(
    mut ws: tungstenite::WebSocket<PrefixedStream>,
    shared: Arc<BridgeServerShared>,
    header_authed: bool,
) {
    let _ = ws.get_ref().stream.set_read_timeout(Some(POLL_SLICE));
    let _ = ws
        .get_ref()
        .stream
        .set_write_timeout(Some(Duration::from_secs(5)));

    if !header_authed && !authenticate_ws_first_frame(&mut ws, &shared.token, &shared.shutdown) {
        let _ = ws.close(None);
        return;
    }

    let (tx, rx) = mpsc::channel::<String>();
    let my_gen = {
        let mut hub = lock_hub(&shared.hub);
        hub.extension_gen += 1;
        hub.extension_tx = Some(tx);
        hub.extension_gen
    };

    let _ = ws.send(Message::Text(
        json!({ "type": "ready", "protocol": "da-mv3-bridge/1" })
            .to_string()
            .into(),
    ));

    while !shared.shutdown.load(Ordering::Relaxed) {
        // 1. Forward outbound CDP commands queued for the extension.
        let mut channel_closed = false;
        loop {
            match rx.try_recv() {
                Ok(outbound) => {
                    if ws.send(Message::Text(outbound.into())).is_err() {
                        channel_closed = true;
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    channel_closed = true;
                    break;
                }
            }
        }
        if channel_closed {
            break;
        }

        // 2. Read incoming reply or CDP event from the extension.
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Ok(msg) = serde_json::from_str::<Value>(&text) {
                    process_extension_message(&msg, &mut ws, &shared);
                }
            }
            Ok(Message::Ping(payload)) => {
                if ws.send(Message::Pong(payload)).is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }

    // Clean up our extension slot if we are still the active generation.
    {
        let mut hub = lock_hub(&shared.hub);
        if hub.extension_gen == my_gen {
            hub.extension_tx = None;
            hub.attached_tabs.clear();
            hub.pending_replies.clear();
            hub.session_owners.clear();
        }
    }
    let _ = ws.close(None);
}

fn process_extension_message(
    msg: &Value,
    ws: &mut tungstenite::WebSocket<PrefixedStream>,
    shared: &BridgeServerShared,
) {
    match msg.get("type").and_then(Value::as_str).unwrap_or("") {
        "reply" => {
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                let mut hub = lock_hub(&shared.hub);
                let Some(pending) = hub.pending_replies.remove(&id) else {
                    return;
                };
                let client_alive = hub.clients.contains_key(&pending.client_id);
                if pending.is_attach
                    && msg.get("error").is_none()
                    && let Some(sid) = msg.pointer("/result/sessionId").and_then(Value::as_str)
                {
                    if client_alive {
                        hub.session_owners
                            .insert(sid.to_string(), pending.client_id);
                    } else if let Some(ext_tx) = hub.extension_tx.clone() {
                        // Client disconnected while Target.attachToTarget was in flight:
                        // immediately release the newly created session so refcounts never leak.
                        let detach_id = hub.next_bridge_id;
                        hub.next_bridge_id += 1;
                        let detach_call = json!({
                            "type": "cdp_call",
                            "id": detach_id,
                            "method": "Target.detachFromTarget",
                            "params": { "sessionId": sid },
                        });
                        let _ = ext_tx.send(detach_call.to_string());
                        return;
                    }
                }
                if let Some(dsid) = pending.detach_session_id {
                    hub.session_owners.remove(&dsid);
                }
                if let Some(tx) = hub.clients.get(&pending.client_id) {
                    let _ = tx.send(ClientInbound::Reply(id, msg.clone()));
                }
            }
        }
        "cdp_event" => {
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                return;
            };
            let mut outbound = json!({
                "method": method,
                "params": msg.get("params").cloned().unwrap_or_else(|| json!({})),
            });
            let sid = msg
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(ref sid_str) = sid {
                outbound["sessionId"] = Value::String(sid_str.clone());
            }
            shared.events_forwarded.fetch_add(1, Ordering::Relaxed);
            let text = outbound.to_string();
            let mut hub = lock_hub(&shared.hub);
            if let Some(ref sid_str) = sid {
                if let Some(&owner) = hub.session_owners.get(sid_str)
                    && let Some(tx) = hub.clients.get(&owner)
                {
                    let _ = tx.send(ClientInbound::Event(text));
                }
            } else {
                hub.clients
                    .retain(|_, tx| tx.send(ClientInbound::Event(text.clone())).is_ok());
            }
        }
        "target_event" => {
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                return;
            };
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let detached_sid = if method == "Target.detachedFromTarget" {
                params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else {
                None
            };
            let outbound = json!({
                "method": method,
                "params": params,
            });
            shared.events_forwarded.fetch_add(1, Ordering::Relaxed);
            let text = outbound.to_string();
            let mut hub = lock_hub(&shared.hub);
            if let Some(ref sid_str) = detached_sid {
                if let Some(owner) = hub.session_owners.remove(sid_str)
                    && let Some(tx) = hub.clients.get(&owner)
                {
                    let _ = tx.send(ClientInbound::Event(text));
                }
            } else {
                hub.clients
                    .retain(|_, tx| tx.send(ClientInbound::Event(text.clone())).is_ok());
            }
        }
        "tabs" | "hello" => {
            if let Some(tabs) = msg.get("tabs").and_then(Value::as_array) {
                lock_hub(&shared.hub).attached_tabs = tabs.clone();
            }
        }
        "ping" => {
            let _ = ws.send(Message::Text(json!({ "type": "pong" }).to_string().into()));
        }
        _ => {}
    }
}

struct InFlightCall {
    client_cmd_id: Value,
    method: String,
    deadline: Instant,
    ext_gen: u64,
}

fn handle_cdp_client_ws(
    mut ws: tungstenite::WebSocket<PrefixedStream>,
    shared: Arc<BridgeServerShared>,
) {
    let _ = ws.get_ref().stream.set_read_timeout(Some(POLL_SLICE));
    let _ = ws
        .get_ref()
        .stream
        .set_write_timeout(Some(Duration::from_secs(5)));

    let (inbound_tx, inbound_rx) = mpsc::channel::<ClientInbound>();
    let client_id = {
        let mut hub = lock_hub(&shared.hub);
        let id = hub.next_client_id;
        hub.next_client_id += 1;
        hub.clients.insert(id, inbound_tx);
        id
    };

    let mut in_flight: BTreeMap<u64, InFlightCall> = BTreeMap::new();

    'client: while !shared.shutdown.load(Ordering::Relaxed) {
        // 1. Drain inbound CDP events and command replies in strict wire FIFO order.
        loop {
            match inbound_rx.try_recv() {
                Ok(ClientInbound::Event(event_text)) => {
                    if ws.send(Message::Text(event_text.into())).is_err() {
                        break 'client;
                    }
                }
                Ok(ClientInbound::Reply(bridge_id, ext_msg)) => {
                    let Some(call) = in_flight.remove(&bridge_id) else {
                        continue;
                    };
                    let outbound = if let Some(err) = ext_msg.get("error") {
                        json!({
                            "id": call.client_cmd_id,
                            "error": err,
                        })
                    } else {
                        json!({
                            "id": call.client_cmd_id,
                            "result": ext_msg.get("result").cloned().unwrap_or_else(|| json!({})),
                        })
                    };
                    if ws.send(Message::Text(outbound.to_string().into())).is_err() {
                        break 'client;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break 'client,
            }
        }

        // 2. Fail in-flight commands if the extension disconnected or timed out.
        if !in_flight.is_empty() {
            let now = Instant::now();
            let (ext_connected, current_gen) = {
                let hub = lock_hub(&shared.hub);
                (hub.extension_tx.is_some(), hub.extension_gen)
            };
            let expired: Vec<(u64, String)> = in_flight
                .iter()
                .filter_map(|(&bid, call)| {
                    if !ext_connected || current_gen != call.ext_gen {
                        Some((
                            bid,
                            "Chrome MV3 bridge extension disconnected before replying".to_string(),
                        ))
                    } else if now >= call.deadline {
                        Some((
                            bid,
                            format!(
                                "timed out waiting for Chrome MV3 bridge extension reply to `{}`",
                                call.method
                            ),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            if !expired.is_empty() {
                let mut hub = lock_hub(&shared.hub);
                for (bid, _) in &expired {
                    hub.pending_replies.remove(bid);
                }
                drop(hub);
                for (bid, message) in expired {
                    if let Some(call) = in_flight.remove(&bid) {
                        let outbound = json!({
                            "id": call.client_cmd_id,
                            "error": { "code": -32000, "message": message },
                        });
                        if ws.send(Message::Text(outbound.to_string().into())).is_err() {
                            break 'client;
                        }
                    }
                }
            }
        }

        // 3. Read next CDP command without blocking in-flight replies (supports nested/pipelined
        //    commands such as `Page.handleJavaScriptDialog` and `Fetch.fulfillRequest`).
        match ws.read() {
            Ok(Message::Text(text)) => {
                let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let client_cmd_id = cmd.get("id").cloned().unwrap_or(Value::Null);
                let Some(method) = cmd.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let params = cmd.get("params").cloned().unwrap_or_else(|| json!({}));
                let session_id = cmd.get("sessionId").and_then(Value::as_str);
                let detach_session_id = if method == "Target.detachFromTarget" {
                    params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .or(session_id)
                        .map(str::to_string)
                } else {
                    None
                };

                match enqueue_cdp_command_to_extension(
                    &shared,
                    client_id,
                    method,
                    &params,
                    session_id,
                    detach_session_id,
                ) {
                    Ok((bridge_id, ext_gen)) => {
                        in_flight.insert(
                            bridge_id,
                            InFlightCall {
                                client_cmd_id,
                                method: method.to_string(),
                                deadline: Instant::now() + CDP_CALL_TIMEOUT,
                                ext_gen,
                            },
                        );
                    }
                    Err(message) => {
                        let outbound = json!({
                            "id": client_cmd_id,
                            "error": { "code": -32000, "message": message },
                        });
                        if ws.send(Message::Text(outbound.to_string().into())).is_err() {
                            break 'client;
                        }
                    }
                }
            }
            Ok(Message::Ping(payload)) => {
                if ws.send(Message::Pong(payload)).is_err() {
                    break 'client;
                }
            }
            Ok(Message::Close(_)) => break 'client,
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break 'client,
        }
    }

    // Release this client's registration and detach every session it still owns
    // so disconnecting a CDP client (e.g. BrowserSession::detach) never leaks
    // extension refcounts and never disturbs concurrent clients.
    {
        let mut hub = lock_hub(&shared.hub);
        hub.clients.remove(&client_id);
        // Retain only in-flight Target.attachToTarget waiters so their late reply
        // triggers immediate detach; drop all other pending waiters for this client.
        hub.pending_replies
            .retain(|_, p| p.client_id != client_id || p.is_attach);
        let owned_sessions: Vec<String> = hub
            .session_owners
            .iter()
            .filter(|&(_, &owner)| owner == client_id)
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in &owned_sessions {
            hub.session_owners.remove(sid);
        }
        if let Some(ext_tx) = hub.extension_tx.clone() {
            for sid in owned_sessions {
                let id = hub.next_bridge_id;
                hub.next_bridge_id += 1;
                let payload = json!({
                    "type": "cdp_call",
                    "id": id,
                    "method": "Target.detachFromTarget",
                    "params": { "sessionId": sid },
                });
                let _ = ext_tx.send(payload.to_string());
            }
        }
    }

    let _ = ws.close(None);
}

fn enqueue_cdp_command_to_extension(
    shared: &BridgeServerShared,
    client_id: u64,
    method: &str,
    params: &Value,
    session_id: Option<&str>,
    detach_session_id: Option<String>,
) -> Result<(u64, u64), String> {
    let mut hub = lock_hub(&shared.hub);
    let Some(ext_tx) = hub.extension_tx.clone() else {
        return Err(format!(
            "Chrome MV3 bridge extension is not connected; load `extensions/chrome-bridge` and connect to ws://{}/extension",
            shared.addr
        ));
    };
    let id = hub.next_bridge_id;
    hub.next_bridge_id += 1;
    let ext_gen = hub.extension_gen;
    hub.pending_replies.insert(
        id,
        PendingReply {
            client_id,
            is_attach: method == "Target.attachToTarget",
            detach_session_id,
        },
    );
    let mut payload = json!({
        "type": "cdp_call",
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        payload["sessionId"] = Value::String(sid.to_string());
    }
    if ext_tx.send(payload.to_string()).is_err() {
        hub.pending_replies.remove(&id);
        return Err("Chrome MV3 bridge extension disconnected".to_string());
    }
    shared.commands_forwarded.fetch_add(1, Ordering::Relaxed);
    Ok((id, ext_gen))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_origin_validator_accepts_only_chrome_extension_ids() {
        assert!(is_extension_origin(
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
        ));
        assert!(!is_extension_origin("https://evil.example"));
        assert!(!is_extension_origin("chrome-extension://"));
        assert!(!is_extension_origin("chrome-extension://abc/extra"));
        assert!(!is_extension_origin("chrome-extension://abc@evil"));
    }

    #[test]
    fn custom_token_validation_enforces_length_and_safe_charset() {
        assert!(
            BridgeServerConfig {
                port: 0,
                token: Some("short".to_string()),
            }
            .validate()
            .is_err()
        );
        assert!(
            BridgeServerConfig {
                port: 0,
                token: Some("valid_token_with_16_plus_chars".to_string()),
            }
            .validate()
            .is_ok()
        );
        assert!(
            BridgeServerConfig {
                port: 0,
                token: Some("bad token with spaces!!".to_string()),
            }
            .validate()
            .is_err()
        );
    }
}
