//! Integration and security tests for Wave 4:
//! - Zero-build MV3 Chrome extension manifest & asset self-containment
//! - `da browser-bridge` loopback DevTools facade, Origin/token auth, and full
//!   simulated MV3 extension CDP command/event relay
//! - `da playground` loopback server, Origin/token auth, WS auth handshake,
//!   single-file HTML hygiene, and session pause/resume/status lifecycle

mod support;

use std::fs;
use std::path::Path;

use serde_json::Value;

#[test]
fn mv3_extension_manifest_and_assets_are_zero_build_and_self_contained() {
    let ext_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("extensions")
        .join("chrome-bridge");
    for required in [
        "manifest.json",
        "background.js",
        "popup.html",
        "popup.js",
        "README.md",
    ] {
        let path = ext_dir.join(required);
        assert!(
            path.is_file(),
            "missing MV3 extension file: {}",
            path.display()
        );
    }

    let manifest_raw =
        fs::read_to_string(ext_dir.join("manifest.json")).expect("read manifest.json");
    let manifest: Value = serde_json::from_str(&manifest_raw).expect("parse manifest.json");
    assert_eq!(manifest["manifest_version"], Value::from(3));
    assert_eq!(manifest["background"]["service_worker"], "background.js");
    assert_eq!(manifest["action"]["default_popup"], "popup.html");
    let perms = manifest["permissions"]
        .as_array()
        .expect("permissions array");
    assert!(perms.iter().any(|p| p.as_str() == Some("debugger")));
    assert!(perms.iter().any(|p| p.as_str() == Some("tabs")));

    // Zero external CDN dependencies or non-loopback network endpoints in extension assets.
    for file in ["background.js", "popup.html", "popup.js"] {
        let content = fs::read_to_string(ext_dir.join(file)).expect("read extension asset");
        assert!(
            !content.contains("https://") && !content.contains("http://"),
            "{file} must not load external HTTP/HTTPS resources"
        );
    }
    let bg = fs::read_to_string(ext_dir.join("background.js")).expect("read background.js");
    assert!(
        bg.contains("isLoopbackBridgeUrl"),
        "background.js must enforce loopback bridge URLs"
    );
    assert!(
        bg.contains("chrome.debugger.sendCommand"),
        "background.js must forward CDP commands via chrome.debugger"
    );
    assert!(
        bg.contains("allocateSessionId") && bg.contains("st.sessions.size === 0"),
        "background.js must track per-attach sessionIds and detach chrome.debugger only on the last session"
    );
    assert!(
        bg.contains("countAttachedTabs"),
        "background.js must report only actually attached tabs"
    );
    let popup = fs::read_to_string(ext_dir.join("popup.js")).expect("read popup.js");
    assert!(
        !popup.contains("bridgeToken"),
        "popup.js must not persist pairing tokens in storage"
    );
}

#[cfg(feature = "live-preview")]
mod live_preview_tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::process::Command;
    use std::thread;
    use std::time::Duration;

    use do_anything::browser_bridge::{BridgeServerConfig, BrowserBridgeServer};
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::playground::{PlaygroundConfig, PlaygroundServer};
    use serde_json::{Value, json};
    use tungstenite::Message;
    use tungstenite::client::IntoClientRequest;

    use crate::support::TempDir;

    fn da() -> &'static str {
        env!("CARGO_BIN_EXE_da")
    }

    fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).expect("connect loopback");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
        let mut req = if has_host {
            format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n")
        } else {
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n")
        };
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(payload) = body {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
            req.push_str("\r\n");
            req.push_str(payload);
        } else {
            req.push_str("\r\n");
        }
        stream.write_all(req.as_bytes()).expect("write request");
        stream.flush().expect("flush request");

        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        (status, head.to_string(), resp_body.to_string())
    }

    #[test]
    fn browser_bridge_enforces_origin_and_token_auth() {
        let mut bridge = BrowserBridgeServer::start(BridgeServerConfig {
            port: 0,
            token: None,
        })
        .expect("start browser bridge");
        let addr = bridge.addr();
        let token = bridge.token().to_string();
        assert!(token.len() >= 40, "expected >=256-bit token");

        // DNS rebinding Host rejected with 403 on `/json/version` and `/status`.
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/json/version",
            &[("Host", "rebind.evil.example:9224")],
            None,
        );
        assert_eq!(st, 403);
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/status",
            &[
                ("Host", "rebind.evil.example:9224"),
                ("Authorization", &format!("Bearer {token}")),
            ],
            None,
        );
        assert_eq!(st, 403);

        // Non-loopback Origin rejected with 403 on `/json/version` and `/status`.
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/json/version",
            &[("Origin", "https://evil.example")],
            None,
        );
        assert_eq!(st, 403);
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/status",
            &[
                ("Origin", "https://evil.example"),
                ("Authorization", &format!("Bearer {token}")),
            ],
            None,
        );
        assert_eq!(st, 403);

        // Missing or wrong Bearer token rejected with 401 on `/status`.
        let (st, _, _) = http_request(addr, "GET", "/status", &[], None);
        assert_eq!(st, 401);
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/status",
            &[("Authorization", "Bearer wrong-token")],
            None,
        );
        assert_eq!(st, 401);

        // Wrong token on `/devtools/browser/<wrong>` refused with 401.
        let mut bad_cdp = format!("ws://{addr}/devtools/browser/wrong-token")
            .into_client_request()
            .expect("build ws req");
        bad_cdp
            .headers_mut()
            .insert("Origin", "http://127.0.0.1:3000".parse().unwrap());
        assert!(tungstenite::connect(bad_cdp).is_err());

        // Non-extension/non-loopback Origin refused on `/extension`.
        let mut evil_ext = format!("ws://{addr}/extension")
            .into_client_request()
            .expect("build ext ws req");
        evil_ext
            .headers_mut()
            .insert("Origin", "https://evil.example".parse().unwrap());
        assert!(tungstenite::connect(evil_ext).is_err());

        // Wrong first-frame auth on `/extension` receives unauthorized error and closes.
        let mut bad_auth_ext = format!("ws://{addr}/extension")
            .into_client_request()
            .expect("build ext ws req");
        bad_auth_ext.headers_mut().insert(
            "Origin",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                .parse()
                .unwrap(),
        );
        let (mut ws, _) = tungstenite::connect(bad_auth_ext).expect("ws upgrade");
        ws.send(Message::Text(
            json!({ "type": "auth", "token": "wrong-token" })
                .to_string()
                .into(),
        ))
        .expect("send bad auth");
        let reply = ws.read().expect("read unauthorized reply");
        assert!(
            reply.to_string().contains("unauthorized"),
            "expected unauthorized reply, got: {reply}"
        );
        assert!(!bridge.extension_connected());

        bridge.shutdown();
    }

    #[test]
    fn browser_bridge_relays_cdp_commands_and_events_end_to_end_via_json_version() {
        let mut bridge = BrowserBridgeServer::start(BridgeServerConfig {
            port: 0,
            token: None,
        })
        .expect("start browser bridge");
        let addr = bridge.addr();
        let token = bridge.token().to_string();

        // 1. Connect simulated MV3 Chrome extension on `/extension`.
        let mut ext_req = format!("ws://{addr}/extension")
            .into_client_request()
            .expect("build ext req");
        ext_req.headers_mut().insert(
            "Origin",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                .parse()
                .unwrap(),
        );
        let (mut ext_ws, _) = tungstenite::connect(ext_req).expect("connect ext ws");
        ext_ws
            .send(Message::Text(
                json!({ "type": "auth", "token": token }).to_string().into(),
            ))
            .expect("send auth frame");
        let ready = ext_ws.read().expect("read ready");
        assert!(ready.to_string().contains("\"ready\""), "got: {ready}");

        // Spawn simulated MV3 extension background responder thread.
        let ext_thread = thread::spawn(move || {
            let mut handled = 0usize;
            while handled < 5 {
                let Ok(Message::Text(raw)) = ext_ws.read() else {
                    break;
                };
                let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if msg.get("type").and_then(Value::as_str) != Some("cdp_call") {
                    continue;
                }
                let id = msg["id"].as_u64().unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let result = match method {
                    "Target.getTargets" => json!({
                        "targetInfos": [{
                            "targetId": "tab-42",
                            "type": "page",
                            "title": "Existing Tab",
                            "url": "https://example.test/app",
                            "attached": true
                        }]
                    }),
                    "Target.createTarget" => json!({ "targetId": "tab-99" }),
                    "Target.attachToTarget" => json!({ "sessionId": "ext-sess-99" }),
                    "Page.navigate" => {
                        // Also emit a live CDP event before replying!
                        let _ = ext_ws.send(Message::Text(
                            json!({
                                "type": "cdp_event",
                                "sessionId": "ext-sess-99",
                                "method": "Page.loadEventFired",
                                "params": { "timestamp": 123.45 }
                            })
                            .to_string()
                            .into(),
                        ));
                        json!({ "frameId": "frame-1" })
                    }
                    "Runtime.evaluate" => json!({
                        "result": { "type": "string", "value": "Bridge OK" }
                    }),
                    _ => json!({}),
                };
                ext_ws
                    .send(Message::Text(
                        json!({ "type": "reply", "id": id, "result": result })
                            .to_string()
                            .into(),
                    ))
                    .expect("send reply");
                handled += 1;
            }
        });

        // 2. Discover WebSocket URL via standard DevTools `GET /json/version`.
        let (status, _, body) = http_request(addr, "GET", "/json/version", &[], None);
        assert_eq!(status, 200);
        let ver: Value = serde_json::from_str(&body).expect("parse /json/version");
        let ws_url = ver["webSocketDebuggerUrl"]
            .as_str()
            .expect("webSocketDebuggerUrl")
            .to_string();
        assert!(ws_url.starts_with(&format!("ws://{addr}/devtools/browser/")));

        // 3. Connect as a standard CDP client and execute Target + Page + Runtime calls.
        let (mut cdp_ws, _) = tungstenite::connect(&ws_url).expect("connect CDP ws");

        let mut call_cdp = |id: u64,
                            method: &str,
                            params: Value,
                            session_id: Option<&str>|
         -> (Value, Vec<Value>) {
            let mut req = json!({ "id": id, "method": method, "params": params });
            if let Some(sid) = session_id {
                req["sessionId"] = Value::String(sid.to_string());
            }
            cdp_ws
                .send(Message::Text(req.to_string().into()))
                .expect("send CDP cmd");
            let mut events = Vec::new();
            loop {
                let msg = cdp_ws.read().expect("read CDP reply");
                let parsed: Value = serde_json::from_str(&msg.to_string()).expect("parse CDP msg");
                if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                    return (parsed, events);
                }
                events.push(parsed);
            }
        };

        let (targets, _) = call_cdp(1, "Target.getTargets", json!({}), None);
        assert_eq!(targets["result"]["targetInfos"][0]["targetId"], "tab-42");

        let (created, _) = call_cdp(
            2,
            "Target.createTarget",
            json!({ "url": "about:blank" }),
            None,
        );
        assert_eq!(created["result"]["targetId"], "tab-99");

        let (attached, _) = call_cdp(
            3,
            "Target.attachToTarget",
            json!({ "targetId": "tab-99", "flatten": true }),
            None,
        );
        let sid = attached["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();
        assert_eq!(sid, "ext-sess-99");

        let (nav, nav_events) = call_cdp(
            4,
            "Page.navigate",
            json!({ "url": "https://example.test/v2" }),
            Some(&sid),
        );
        assert_eq!(nav["result"]["frameId"], "frame-1");
        assert!(
            nav_events
                .iter()
                .any(|e| e["method"] == "Page.loadEventFired" && e["sessionId"] == "ext-sess-99"),
            "expected relayed Page.loadEventFired event, got: {nav_events:?}"
        );

        let (eval, _) = call_cdp(
            5,
            "Runtime.evaluate",
            json!({ "expression": "document.title" }),
            Some(&sid),
        );
        assert_eq!(eval["result"]["result"]["value"], "Bridge OK");

        // Confirm `/status` reflects connected extension and forwarded commands/events.
        let (st, _, status_body) = http_request(
            addr,
            "GET",
            "/status",
            &[("Authorization", &format!("Bearer {token}"))],
            None,
        );
        assert_eq!(st, 200);
        let status_json: Value = serde_json::from_str(&status_body).expect("parse status");
        assert_eq!(status_json["ok"], true);
        assert!(status_json["commands_forwarded"].as_u64().unwrap_or(0) >= 5);
        assert!(status_json["events_forwarded"].as_u64().unwrap_or(0) >= 1);

        let _ = cdp_ws.close(None);
        let _ = ext_thread.join();
        bridge.shutdown();
    }

    #[test]
    fn playground_enforces_auth_origin_and_lifecycle_without_browser() {
        let dir = TempDir::new("playground-security");
        let mut registry = Registry::new();
        drivers::register(&mut registry).expect("register drivers");
        drivers::register_observers(&mut registry).expect("register observers");

        let mut server = PlaygroundServer::start(
            PlaygroundConfig {
                sessions_dir: dir.path().join("sessions"),
                session_id: None,
                initial_url: None,
                connect: None,
                headless: true,
                port: 0,
                format: "jpeg".to_string(),
                quality: 80,
                max_width: None,
                max_height: None,
                model_hook: None,
                model: None,
                plugins: Vec::new(),
                base_directory: dir.path().to_path_buf(),
            },
            registry,
        )
        .expect("start playground");
        let addr = server.addr();
        let token = server.token().to_string();
        let ui_url = server.ui_url();
        assert!(ui_url.contains("/#token="));

        // 1. `GET /` serves self-contained HTML with CSP and ZERO secret token embedded.
        let (status, head, html) = http_request(addr, "GET", "/", &[], None);
        assert_eq!(status, 200);
        assert!(head.contains("Content-Security-Policy"));
        assert!(html.contains("do-anything"));
        assert!(
            !html.contains(&token),
            "static HTML shell must never embed the bearer token"
        );

        // 2. Non-loopback Host (DNS rebinding) and Origin rejected 403; missing/bad token rejected 401.
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/",
            &[("Host", "rebind.evil.example:8080")],
            None,
        );
        assert_eq!(st, 403);
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/api/status",
            &[
                ("Host", "rebind.evil.example:8080"),
                ("Authorization", &format!("Bearer {token}")),
            ],
            None,
        );
        assert_eq!(st, 403);
        let (st, _, _) = http_request(
            addr,
            "GET",
            "/api/status",
            &[
                ("Origin", "https://evil.example"),
                ("Authorization", &format!("Bearer {token}")),
            ],
            None,
        );
        assert_eq!(st, 403);
        let (st, _, _) = http_request(addr, "GET", "/api/status", &[], None);
        assert_eq!(st, 401);
        let (st, _, _) = http_request(
            addr,
            "POST",
            "/api/pause",
            &[("Authorization", "Bearer invalid")],
            Some("{}"),
        );
        assert_eq!(st, 401);

        // 3. `/ws` rejects bad first-frame auth token before attaching anything.
        let (mut bad_ws, _) = tungstenite::connect(format!("ws://{addr}/ws")).expect("connect ws");
        bad_ws
            .send(Message::Text(
                json!({ "type": "auth", "token": "wrong" })
                    .to_string()
                    .into(),
            ))
            .expect("send bad ws auth");
        let ws_reply = bad_ws.read().expect("read ws rejection");
        assert!(ws_reply.to_string().contains("unauthorized"));

        // 4. Authenticated status, pause, and resume succeed.
        let auth_hdr = format!("Bearer {token}");
        let (st, _, body) = http_request(
            addr,
            "GET",
            "/api/status",
            &[("Authorization", &auth_hdr)],
            None,
        );
        assert_eq!(st, 200);
        let st_json: Value = serde_json::from_str(&body).expect("parse status");
        assert_eq!(st_json["ok"], true);
        assert_eq!(st_json["has_browser"], false);
        assert_eq!(st_json["paused_for_human"], false);

        let (st, _, body) = http_request(
            addr,
            "POST",
            "/api/pause",
            &[("Authorization", &auth_hdr)],
            Some(r#"{"reason":"human check"}"#),
        );
        assert_eq!(st, 200);
        let p_json: Value = serde_json::from_str(&body).expect("parse pause");
        assert_eq!(p_json["paused_for_human"], true);

        let (st, _, body) = http_request(
            addr,
            "POST",
            "/api/resume",
            &[("Authorization", &auth_hdr)],
            Some("{}"),
        );
        assert_eq!(st, 200);
        let r_json: Value = serde_json::from_str(&body).expect("parse resume");
        assert_eq!(r_json["paused_for_human"], false);

        // 5. CLI `--help` exposes both `da playground` and `da browser-bridge`.
        let pg_help = Command::new(da())
            .args(["playground", "--help"])
            .output()
            .expect("run da playground --help");
        assert!(pg_help.status.success());
        assert!(String::from_utf8_lossy(&pg_help.stdout).contains("--connect"));

        let br_help = Command::new(da())
            .args(["browser-bridge", "--help"])
            .output()
            .expect("run da browser-bridge --help");
        assert!(br_help.status.success());
        assert!(String::from_utf8_lossy(&br_help.stdout).contains("--token"));

        server.shutdown();
    }

    #[test]
    fn browser_bridge_supports_pipelined_nested_cdp_commands_without_deadlock() {
        let mut bridge = BrowserBridgeServer::start(BridgeServerConfig {
            port: 0,
            token: None,
        })
        .expect("start browser bridge");
        let addr = bridge.addr();
        let token = bridge.token().to_string();

        // Simulated MV3 extension that holds an outer CDP command (`Runtime.evaluate` /
        // `Page.navigate`) until the client sends a nested/pipelined command on the SAME
        // WebSocket (`Page.handleJavaScriptDialog` / `Fetch.fulfillRequest`).
        let ext_url = bridge.extension_ws_url();
        let ext_token = token.clone();
        let ext_thread = thread::spawn(move || {
            let mut req = ext_url.into_client_request().expect("ext req");
            req.headers_mut().insert(
                "Origin",
                "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                    .parse()
                    .unwrap(),
            );
            let (mut ext_ws, _) = tungstenite::connect(req).expect("connect ext ws");
            ext_ws
                .send(Message::Text(
                    json!({ "type": "auth", "token": ext_token })
                        .to_string()
                        .into(),
                ))
                .expect("send auth");
            let ready = ext_ws.read().expect("read ready");
            assert!(ready.to_string().contains("ready"));

            let mut held_eval_id: Option<u64> = None;
            let mut held_nav_id: Option<u64> = None;
            let mut completed_flows = 0usize;

            while completed_flows < 2 {
                let Ok(Message::Text(text)) = ext_ws.read() else {
                    break;
                };
                let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if msg["type"] != "cdp_call" {
                    continue;
                }
                let id = msg["id"].as_u64().expect("bridge id");
                let method = msg["method"].as_str().unwrap_or("");
                match method {
                    "Target.attachToTarget" => {
                        let _ = ext_ws.send(Message::Text(
                            json!({
                                "type": "reply",
                                "id": id,
                                "result": { "sessionId": "ext-sess-1-1" }
                            })
                            .to_string()
                            .into(),
                        ));
                    }
                    "Runtime.evaluate" => {
                        // Hold reply until client responds to Page.javascriptDialogOpening!
                        held_eval_id = Some(id);
                        let _ = ext_ws.send(Message::Text(
                            json!({
                                "type": "cdp_event",
                                "sessionId": "ext-sess-1-1",
                                "method": "Page.javascriptDialogOpening",
                                "params": { "message": "confirm?", "type": "confirm" }
                            })
                            .to_string()
                            .into(),
                        ));
                    }
                    "Page.handleJavaScriptDialog" => {
                        let _ = ext_ws.send(Message::Text(
                            json!({ "type": "reply", "id": id, "result": {} })
                                .to_string()
                                .into(),
                        ));
                        if let Some(outer_id) = held_eval_id.take() {
                            let _ = ext_ws.send(Message::Text(
                                json!({
                                    "type": "reply",
                                    "id": outer_id,
                                    "result": { "result": { "value": "dialog-unblocked" } }
                                })
                                .to_string()
                                .into(),
                            ));
                            completed_flows += 1;
                        }
                    }
                    "Page.navigate" => {
                        // Hold reply until client fulfills Fetch.requestPaused!
                        held_nav_id = Some(id);
                        let _ = ext_ws.send(Message::Text(
                            json!({
                                "type": "cdp_event",
                                "sessionId": "ext-sess-1-1",
                                "method": "Fetch.requestPaused",
                                "params": { "requestId": "req-42" }
                            })
                            .to_string()
                            .into(),
                        ));
                    }
                    "Fetch.fulfillRequest" => {
                        let _ = ext_ws.send(Message::Text(
                            json!({ "type": "reply", "id": id, "result": {} })
                                .to_string()
                                .into(),
                        ));
                        if let Some(outer_id) = held_nav_id.take() {
                            let _ = ext_ws.send(Message::Text(
                                json!({
                                    "type": "reply",
                                    "id": outer_id,
                                    "result": { "frameId": "mocked-frame" }
                                })
                                .to_string()
                                .into(),
                            ));
                            completed_flows += 1;
                        }
                    }
                    _ => {}
                }
            }
            let _ = ext_ws.close(None);
        });

        let (st, _, ver_body) = http_request(addr, "GET", "/json/version", &[], None);
        assert_eq!(st, 200);
        let ws_url =
            serde_json::from_str::<Value>(&ver_body).expect("version json")["webSocketDebuggerUrl"]
                .as_str()
                .expect("ws url")
                .to_string();
        let (mut cdp_ws, _) = tungstenite::connect(&ws_url).expect("connect cdp ws");

        // Wait briefly for extension handshake, then attach.
        thread::sleep(Duration::from_millis(60));
        cdp_ws
            .send(Message::Text(
                json!({ "id": 1, "method": "Target.attachToTarget", "params": { "targetId": "tab-1" } })
                    .to_string()
                    .into(),
            ))
            .expect("send attach");
        let attached: Value =
            serde_json::from_str(&cdp_ws.read().expect("read attach").to_string()).unwrap();
        let sid = attached["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        // Flow 1: outer Runtime.evaluate + nested Page.handleJavaScriptDialog before outer replies.
        cdp_ws
            .send(Message::Text(
                json!({
                    "id": 10,
                    "sessionId": sid,
                    "method": "Runtime.evaluate",
                    "params": { "expression": "confirm('ok?')" }
                })
                .to_string()
                .into(),
            ))
            .expect("send outer eval");
        let ev1: Value =
            serde_json::from_str(&cdp_ws.read().expect("read dialog event").to_string()).unwrap();
        assert_eq!(ev1["method"], "Page.javascriptDialogOpening");
        cdp_ws
            .send(Message::Text(
                json!({
                    "id": 11,
                    "sessionId": sid,
                    "method": "Page.handleJavaScriptDialog",
                    "params": { "accept": true }
                })
                .to_string()
                .into(),
            ))
            .expect("send nested dialog handler");
        let mut saw_inner = false;
        let mut saw_outer = false;
        while !saw_inner || !saw_outer {
            let msg: Value =
                serde_json::from_str(&cdp_ws.read().expect("read dialog replies").to_string())
                    .unwrap();
            if msg["id"] == 11 {
                saw_inner = true;
            } else if msg["id"] == 10 {
                assert_eq!(msg["result"]["result"]["value"], "dialog-unblocked");
                saw_outer = true;
            }
        }

        // Flow 2: outer Page.navigate + nested Fetch.fulfillRequest before outer replies.
        cdp_ws
            .send(Message::Text(
                json!({
                    "id": 20,
                    "sessionId": sid,
                    "method": "Page.navigate",
                    "params": { "url": "https://mocked.test/" }
                })
                .to_string()
                .into(),
            ))
            .expect("send outer nav");
        let ev2: Value =
            serde_json::from_str(&cdp_ws.read().expect("read fetch event").to_string()).unwrap();
        assert_eq!(ev2["method"], "Fetch.requestPaused");
        cdp_ws
            .send(Message::Text(
                json!({
                    "id": 21,
                    "sessionId": sid,
                    "method": "Fetch.fulfillRequest",
                    "params": { "requestId": "req-42", "responseCode": 200 }
                })
                .to_string()
                .into(),
            ))
            .expect("send nested fetch fulfill");
        let mut saw_fetch = false;
        let mut saw_nav = false;
        while !saw_fetch || !saw_nav {
            let msg: Value =
                serde_json::from_str(&cdp_ws.read().expect("read fetch replies").to_string())
                    .unwrap();
            if msg["id"] == 21 {
                saw_fetch = true;
            } else if msg["id"] == 20 {
                assert_eq!(msg["result"]["frameId"], "mocked-frame");
                saw_nav = true;
            }
        }

        let _ = cdp_ws.close(None);
        let _ = ext_thread.join();
        bridge.shutdown();
    }

    #[test]
    fn browser_bridge_isolates_concurrent_clients_and_detaches_owned_sessions_on_close() {
        let mut bridge = BrowserBridgeServer::start(BridgeServerConfig {
            port: 0,
            token: None,
        })
        .expect("start browser bridge");
        let addr = bridge.addr();
        let token = bridge.token().to_string();

        let ext_url = bridge.extension_ws_url();
        let ext_token = token.clone();
        let (detached_tx, detached_rx) = std::sync::mpsc::channel::<String>();
        let ext_thread = thread::spawn(move || {
            let mut req = ext_url.into_client_request().expect("ext req");
            req.headers_mut().insert(
                "Origin",
                "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                    .parse()
                    .unwrap(),
            );
            let (mut ext_ws, _) = tungstenite::connect(req).expect("connect ext ws");
            ext_ws
                .send(Message::Text(
                    json!({ "type": "auth", "token": ext_token })
                        .to_string()
                        .into(),
                ))
                .expect("send auth");
            let _ = ext_ws.read().expect("read ready");

            let mut next_seq = 1u64;
            let mut active = std::collections::BTreeSet::<String>::new();
            let mut evals = 0usize;
            while evals < 2 {
                let Ok(Message::Text(text)) = ext_ws.read() else {
                    break;
                };
                let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if msg["type"] != "cdp_call" {
                    continue;
                }
                let id = msg["id"].as_u64().expect("bridge id");
                match msg["method"].as_str().unwrap_or("") {
                    "Target.attachToTarget" => {
                        let sid = format!("ext-sess-1-{next_seq}");
                        next_seq += 1;
                        active.insert(sid.clone());
                        let _ = ext_ws.send(Message::Text(
                            json!({
                                "type": "reply",
                                "id": id,
                                "result": { "sessionId": sid }
                            })
                            .to_string()
                            .into(),
                        ));
                    }
                    "Target.detachFromTarget" => {
                        if let Some(sid) = msg.pointer("/params/sessionId").and_then(Value::as_str)
                        {
                            active.remove(sid);
                            let _ = detached_tx.send(sid.to_string());
                        }
                        let _ = ext_ws.send(Message::Text(
                            json!({ "type": "reply", "id": id, "result": {} })
                                .to_string()
                                .into(),
                        ));
                    }
                    "Runtime.evaluate" => {
                        let sid = msg["sessionId"].as_str().unwrap_or("").to_string();
                        assert!(
                            active.contains(&sid),
                            "session `{sid}` should still be active (active: {active:?})"
                        );
                        // Emit one session-scoped event for each active session.
                        for s in &active {
                            let _ = ext_ws.send(Message::Text(
                                json!({
                                    "type": "cdp_event",
                                    "sessionId": s,
                                    "method": "Runtime.consoleAPICalled",
                                    "params": { "for": s }
                                })
                                .to_string()
                                .into(),
                            ));
                        }
                        let _ = ext_ws.send(Message::Text(
                            json!({
                                "type": "reply",
                                "id": id,
                                "result": { "result": { "value": format!("ok:{sid}") } }
                            })
                            .to_string()
                            .into(),
                        ));
                        evals += 1;
                    }
                    _ => {}
                }
            }
            let _ = ext_ws.close(None);
        });

        let (st, _, ver_body) = http_request(addr, "GET", "/json/version", &[], None);
        assert_eq!(st, 200);
        let ws_url =
            serde_json::from_str::<Value>(&ver_body).expect("version json")["webSocketDebuggerUrl"]
                .as_str()
                .expect("ws url")
                .to_string();
        thread::sleep(Duration::from_millis(60));

        let (mut c1, _) = tungstenite::connect(&ws_url).expect("connect c1");
        let (mut c2, _) = tungstenite::connect(&ws_url).expect("connect c2");

        c1.send(Message::Text(
            json!({ "id": 1, "method": "Target.attachToTarget", "params": { "targetId": "tab-1" } })
                .to_string()
                .into(),
        ))
        .unwrap();
        let r1: Value = serde_json::from_str(&c1.read().unwrap().to_string()).unwrap();
        let sid1 = r1["result"]["sessionId"].as_str().unwrap().to_string();

        c2.send(Message::Text(
            json!({ "id": 1, "method": "Target.attachToTarget", "params": { "targetId": "tab-1" } })
                .to_string()
                .into(),
        ))
        .unwrap();
        let r2: Value = serde_json::from_str(&c2.read().unwrap().to_string()).unwrap();
        let sid2 = r2["result"]["sessionId"].as_str().unwrap().to_string();
        assert_ne!(sid1, sid2, "concurrent clients must get unique sessionIds");

        // Trigger an eval from c1: c1 must receive ONLY sid1's event, never sid2's!
        c1.send(Message::Text(
            json!({ "id": 2, "sessionId": sid1, "method": "Runtime.evaluate", "params": {} })
                .to_string()
                .into(),
        ))
        .unwrap();
        let ev_c1: Value = serde_json::from_str(&c1.read().unwrap().to_string()).unwrap();
        assert_eq!(ev_c1["method"], "Runtime.consoleAPICalled");
        assert_eq!(ev_c1["sessionId"], sid1);
        let rep_c1: Value = serde_json::from_str(&c1.read().unwrap().to_string()).unwrap();
        assert_eq!(rep_c1["result"]["result"]["value"], format!("ok:{sid1}"));

        // Drain the sid2 event sent during that eval on c2 and verify it belongs to sid2 only.
        let ev_c2: Value = serde_json::from_str(&c2.read().unwrap().to_string()).unwrap();
        assert_eq!(ev_c2["sessionId"], sid2);

        // Close c1 WITHOUT calling Target.detachFromTarget (like BrowserSession::detach).
        // The bridge must automatically detach sid1 while keeping c2's sid2 alive.
        let _ = c1.close(None);
        drop(c1);
        let auto_detached = detached_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("bridge must auto-detach sid1 on c1 close");
        assert_eq!(auto_detached, sid1);

        // Client c2 continues working uninterrupted on sid2.
        c2.send(Message::Text(
            json!({ "id": 2, "sessionId": sid2, "method": "Runtime.evaluate", "params": {} })
                .to_string()
                .into(),
        ))
        .unwrap();
        let ev_c2_after: Value = serde_json::from_str(&c2.read().unwrap().to_string()).unwrap();
        assert_eq!(ev_c2_after["sessionId"], sid2);
        let rep_c2: Value = serde_json::from_str(&c2.read().unwrap().to_string()).unwrap();
        assert_eq!(rep_c2["result"]["result"]["value"], format!("ok:{sid2}"));

        let _ = c2.close(None);
        let _ = ext_thread.join();
        bridge.shutdown();
    }

    #[test]
    fn playground_start_does_not_leak_session_when_port_is_already_in_use() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("bind occupied port");
        let busy_port = occupied.local_addr().expect("local addr").port();

        let dir = TempDir::new("playground-bind-fail");
        let sessions_dir = dir.path().join("sessions");
        let mut registry = Registry::new();
        drivers::register(&mut registry).expect("register drivers");
        drivers::register_observers(&mut registry).expect("register observers");

        let err = match PlaygroundServer::start(
            PlaygroundConfig {
                sessions_dir: sessions_dir.clone(),
                session_id: None,
                initial_url: Some("http://127.0.0.1:1/never-reached".to_string()),
                connect: None,
                headless: true,
                port: busy_port,
                format: "jpeg".to_string(),
                quality: 80,
                max_width: None,
                max_height: None,
                model_hook: None,
                model: None,
                plugins: Vec::new(),
                base_directory: dir.path().to_path_buf(),
            },
            registry,
        ) {
            Ok(_) => panic!("starting playground on occupied port must fail"),
            Err(err) => err,
        };
        assert!(err.contains("could not bind playground server"), "{err}");
        assert!(
            !sessions_dir.exists(),
            "sessions_dir must not be created when bind fails"
        );
        drop(occupied);
    }
}
