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
}
