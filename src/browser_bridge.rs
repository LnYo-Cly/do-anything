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
const POLL_SLICE: Duration = Duration::from_millis(15);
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

struct HubState {
    extension_gen: u64,
    extension_tx: Option<mpsc::Sender<String>>,
    pending_replies: BTreeMap<u64, mpsc::Sender<Value>>,
    event_subscribers: BTreeMap<u64, mpsc::Sender<String>>,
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
            event_subscribers: BTreeMap::new(),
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
            hub.event_subscribers.clear();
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
                let waiter = lock_hub(&shared.hub).pending_replies.remove(&id);
                if let Some(tx) = waiter {
                    let _ = tx.send(msg.clone());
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
            if let Some(sid) = msg.get("sessionId").and_then(Value::as_str) {
                outbound["sessionId"] = Value::String(sid.to_string());
            }
            shared.events_forwarded.fetch_add(1, Ordering::Relaxed);
            broadcast_cdp_event(&shared.hub, &outbound.to_string());
        }
        "target_event" => {
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                return;
            };
            let outbound = json!({
                "method": method,
                "params": msg.get("params").cloned().unwrap_or_else(|| json!({})),
            });
            shared.events_forwarded.fetch_add(1, Ordering::Relaxed);
            broadcast_cdp_event(&shared.hub, &outbound.to_string());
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

fn broadcast_cdp_event(hub_mutex: &Mutex<HubState>, text: &str) {
    let mut hub = lock_hub(hub_mutex);
    hub.event_subscribers
        .retain(|_, tx| tx.send(text.to_string()).is_ok());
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

    let (ev_tx, ev_rx) = mpsc::channel::<String>();
    let client_id = {
        let mut hub = lock_hub(&shared.hub);
        let id = hub.next_client_id;
        hub.next_client_id += 1;
        hub.event_subscribers.insert(id, ev_tx);
        id
    };

    struct SubGuard<'a> {
        hub: &'a Mutex<HubState>,
        client_id: u64,
    }
    impl Drop for SubGuard<'_> {
        fn drop(&mut self) {
            lock_hub(self.hub).event_subscribers.remove(&self.client_id);
        }
    }
    let _guard = SubGuard {
        hub: &shared.hub,
        client_id,
    };

    while !shared.shutdown.load(Ordering::Relaxed) {
        // 1. Flush any queued CDP events to this client.
        if !flush_events_to_cdp_client(&mut ws, &ev_rx) {
            break;
        }

        // 2. Read next CDP JSON-RPC command from this client.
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

                let reply = forward_cdp_command_to_extension(
                    &shared, method, &params, session_id, &mut ws, &ev_rx,
                );
                let outbound = match reply {
                    Ok(ext_msg) => {
                        if let Some(err) = ext_msg.get("error") {
                            json!({
                                "id": client_cmd_id,
                                "error": err,
                            })
                        } else {
                            json!({
                                "id": client_cmd_id,
                                "result": ext_msg.get("result").cloned().unwrap_or_else(|| json!({})),
                            })
                        }
                    }
                    Err(message) => json!({
                        "id": client_cmd_id,
                        "error": { "code": -32000, "message": message },
                    }),
                };
                if ws.send(Message::Text(outbound.to_string().into())).is_err() {
                    break;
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

    let _ = ws.close(None);
}

fn flush_events_to_cdp_client(
    ws: &mut tungstenite::WebSocket<PrefixedStream>,
    ev_rx: &mpsc::Receiver<String>,
) -> bool {
    loop {
        match ev_rx.try_recv() {
            Ok(event_text) => {
                if ws.send(Message::Text(event_text.into())).is_err() {
                    return false;
                }
            }
            Err(mpsc::TryRecvError::Empty) => return true,
            Err(mpsc::TryRecvError::Disconnected) => return false,
        }
    }
}

fn forward_cdp_command_to_extension(
    shared: &BridgeServerShared,
    method: &str,
    params: &Value,
    session_id: Option<&str>,
    ws: &mut tungstenite::WebSocket<PrefixedStream>,
    ev_rx: &mpsc::Receiver<String>,
) -> Result<Value, String> {
    let (bridge_id, reply_rx) = {
        let mut hub = lock_hub(&shared.hub);
        let Some(ext_tx) = hub.extension_tx.clone() else {
            return Err(format!(
                "Chrome MV3 bridge extension is not connected; load `extensions/chrome-bridge` and connect to ws://{}/extension",
                shared.addr
            ));
        };
        let id = hub.next_bridge_id;
        hub.next_bridge_id += 1;
        let (rep_tx, rep_rx) = mpsc::channel::<Value>();
        hub.pending_replies.insert(id, rep_tx);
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
        (id, rep_rx)
    };

    shared.commands_forwarded.fetch_add(1, Ordering::Relaxed);
    let deadline = Instant::now() + CDP_CALL_TIMEOUT;
    while !shared.shutdown.load(Ordering::Relaxed) && Instant::now() < deadline {
        if !flush_events_to_cdp_client(ws, ev_rx) {
            lock_hub(&shared.hub).pending_replies.remove(&bridge_id);
            return Err("CDP client closed".to_string());
        }
        match reply_rx.recv_timeout(POLL_SLICE) {
            Ok(val) => {
                // Flush any CDP events emitted before the extension's reply so
                // ordering matches real Chrome's WebSocket stream.
                let _ = flush_events_to_cdp_client(ws, ev_rx);
                return Ok(val);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("Chrome MV3 bridge extension disconnected before replying".to_string());
            }
        }
    }

    lock_hub(&shared.hub).pending_replies.remove(&bridge_id);
    Err(format!(
        "timed out waiting for Chrome MV3 bridge extension reply to `{method}`"
    ))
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
