#![cfg(feature = "live-preview")]

//! End-to-end tests for the opt-in `--features live-preview` loopback (`127.0.0.1`)
//! bearer-authenticated CDP screencast & human-takeover bridge.

use std::io::{BufRead, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::support::TempDir;
use do_anything::session::live_preview::{BridgeConfig, LivePreviewBridge};
use serde_json::{Value, json};
use tungstenite::Message;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    let _ = crate::support::ensure_browser_pool();
    crate::support::da_pooled_command(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run da")
}

fn json_stdout(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!(
            "invalid JSON stdout ({e}): {text}\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn raw_http(addr: std::net::SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .expect("connect to loopback bridge");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    stream.write_all(request.as_bytes()).expect("write request");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn loopback_live_preview_bridge_enforces_auth_streams_frames_and_gates_human_takeover() {
    let dir = TempDir::new("live-preview-bridge");
    let sessions_dir = dir.path().join(".da").join("sessions");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test page server");
    listener.set_nonblocking(true).expect("nonblocking");
    let page_port = listener.local_addr().unwrap().port();
    let stop_http = Arc::new(AtomicBool::new(false));
    let stop_http_srv = Arc::clone(&stop_http);
    let html = r#"<!doctype html><html><head><title>Live Takeover</title><style>body{margin:0;padding:16px;background:#eef;}#box{width:260px;height:40px;font-size:18px;}#btn{margin-top:12px;width:160px;height:44px;}</style></head><body><input id="box" type="text" value=""/><br/><button id="btn" onclick="document.getElementById('status').textContent='HUMAN_CLICKED'">Takeover</button><p id="status">IDLE</p><script>setInterval(()=>{document.body.dataset.tick=String((Number(document.body.dataset.tick||0))+1);},100);</script></body></html>"#;
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    let http_thread = thread::spawn(move || {
        while !stop_http_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let start = run_da_in(dir.path(), &["session", "start", "--preview-frames"]);
    assert_eq!(start.status.code(), Some(0), "{start:?}");
    let id = json_stdout(&start)["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url=http://127.0.0.1:{page_port}/"),
        ],
    );
    if open.status.code() != Some(0) {
        let stderr = String::from_utf8_lossy(&open.stderr);
        let stdout = String::from_utf8_lossy(&open.stdout);
        let _ = run_da_in(dir.path(), &["session", "stop", &id]);
        stop_http.store(true, Ordering::Relaxed);
        let _ = http_thread.join();
        if stdout.contains("could not find Chrome") || stderr.contains("could not find Chrome") {
            return;
        }
        panic!("browser.open failed unexpectedly: stdout={stdout}\nstderr={stderr}");
    }

    let mut bridge = LivePreviewBridge::start(BridgeConfig {
        sessions_dir: sessions_dir.clone(),
        session_id: id.clone(),
        port: 0,
        format: "jpeg".to_string(),
        quality: 75,
        max_width: Some(640),
        max_height: Some(480),
    })
    .expect("bridge must start on loopback");
    let addr = bridge.addr();
    assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

    // 1. Unauthenticated and wrong-token HTTP requests must be rejected with 401.
    let (status_no_auth, _) = raw_http(
        addr,
        &format!("GET /status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(status_no_auth, 401);

    let (status_bad_auth, _) = raw_http(
        addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer wrong-token\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(status_bad_auth, 401);

    let (pause_no_auth, _) = raw_http(
        addr,
        &format!(
            "POST /pause HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(pause_no_auth, 401);

    // 2. Non-loopback Origin must be rejected with 403 even with a valid bearer token (CSWSH defense).
    let (status_bad_origin, _) = raw_http(
        addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            bridge.token()
        ),
    );
    assert_eq!(status_bad_origin, 403);

    // 3. Unauthenticated WebSocket upgrade must be rejected with 401.
    let ws_no_auth_req = bridge.ws_url().into_client_request().unwrap();
    assert!(
        tungstenite::connect(ws_no_auth_req).is_err(),
        "unauthenticated WebSocket must be rejected"
    );

    // 4. Authenticated GET /status, POST /pause, and POST /resume gate queued agent steps.
    let (status_ok, body_ok) = raw_http(
        addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            bridge.token()
        ),
    );
    assert_eq!(status_ok, 200, "{body_ok}");
    let status_json: Value = serde_json::from_str(&body_ok).unwrap();
    assert_eq!(status_json["paused_for_human"], json!(false));
    assert_eq!(status_json["target_id"], json!(bridge.target_id()));

    let pause_body = r#"{"reason":"human takeover button"}"#;
    let (pause_ok, pause_resp) = raw_http(
        addr,
        &format!(
            "POST /pause HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pause_body}",
            bridge.token(),
            pause_body.len()
        ),
    );
    assert_eq!(pause_ok, 200, "{pause_resp}");

    let blocked = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            "css=#status",
        ],
    );
    assert_ne!(
        blocked.status.code(),
        Some(0),
        "agent step must be rejected while paused"
    );
    assert_eq!(
        json_stdout(&blocked)["error"]["kind"],
        json!("paused_for_human")
    );

    // 5. Authenticated WebSocket receives ready + CDP screencast frame, rejects raw CDP methods,
    //    and forwards human mouse/insert_text input to the owned tab.
    let mut ws_req = bridge.ws_url().into_client_request().unwrap();
    ws_req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", bridge.token())).unwrap(),
    );
    let (mut ws, _) = tungstenite::connect(ws_req).expect("authenticated WebSocket must connect");

    let mut saw_ready = false;
    let mut saw_frame = false;
    let mut saw_raw_cdp_error = false;
    let mut saw_mouse_ack = false;
    let mut saw_resume_state = false;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let msg: Value = serde_json::from_str(&text).unwrap();
                match msg.get("type").and_then(Value::as_str) {
                    Some("ready") => {
                        saw_ready = true;
                        // Arbitrary raw CDP methods must be rejected.
                        ws.send(Message::Text(
                            json!({ "type": "Page.navigate", "url": "https://evil.example" })
                                .to_string()
                                .into(),
                        ))
                        .unwrap();
                        // Click the #btn button via forwarded human pointer input (at x=80, y=90).
                        ws.send(Message::Text(
                            json!({
                                "type": "mouse",
                                "event_type": "mousePressed",
                                "x": 80.0,
                                "y": 90.0,
                                "button": "left",
                                "click_count": 1
                            })
                            .to_string()
                            .into(),
                        ))
                        .unwrap();
                        ws.send(Message::Text(
                            json!({
                                "type": "mouse",
                                "event_type": "mouseReleased",
                                "x": 80.0,
                                "y": 90.0,
                                "button": "left",
                                "click_count": 1
                            })
                            .to_string()
                            .into(),
                        ))
                        .unwrap();
                        ws.send(Message::Text(
                            json!({ "type": "resume" }).to_string().into(),
                        ))
                        .unwrap();
                    }
                    Some("frame") => {
                        if msg
                            .get("data")
                            .and_then(Value::as_str)
                            .is_some_and(|b64| !b64.is_empty())
                        {
                            saw_frame = true;
                        }
                    }
                    Some("error") => {
                        if msg
                            .get("message")
                            .and_then(Value::as_str)
                            .is_some_and(|m| m.contains("unsupported message type"))
                        {
                            saw_raw_cdp_error = true;
                        }
                    }
                    Some("ack") if msg.get("for").and_then(Value::as_str) == Some("mouse") => {
                        saw_mouse_ack = true;
                    }
                    Some("state") if msg.get("paused_for_human") == Some(&json!(false)) => {
                        saw_resume_state = true;
                    }
                    _ => {}
                }
                if saw_ready && saw_frame && saw_raw_cdp_error && saw_mouse_ack && saw_resume_state
                {
                    break;
                }
            }
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(_) => {}
            Err(err) => panic!("ws read failed: {err}"),
        }
    }
    let _ = ws.close(None);

    assert!(saw_ready, "expected ready message over WS");
    assert!(
        saw_frame,
        "expected at least one CDP screencast frame over WS"
    );
    assert!(saw_raw_cdp_error, "raw CDP method must be rejected");
    assert!(
        saw_mouse_ack,
        "mouse input must be forwarded and acknowledged"
    );
    assert!(saw_resume_state, "WS resume must clear paused_for_human");

    bridge.shutdown();

    // After WS resume + human click on #btn, agent can read the updated DOM state!
    let read_after = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            "css=#status",
        ],
    );
    assert_eq!(read_after.status.code(), Some(0), "{read_after:?}");
    assert_eq!(
        json_stdout(&read_after)["step"]["result"]["text"],
        json!("HUMAN_CLICKED")
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");

    stop_http.store(true, Ordering::Relaxed);
    let _ = http_thread.join();
}

#[test]
fn preview_bridge_announcement_and_status_expose_protocol_version_one() {
    let dir = TempDir::new("live-preview-protocol");
    let sessions_dir = dir.path().join(".da").join("sessions");
    let session_dir = sessions_dir.join("s-proto1");
    std::fs::create_dir_all(&session_dir).expect("create fake session dir");
    let state = json!({
        "schema_version": 1,
        "id": "s-proto1",
        "created_at_ms": 1_u64,
        "last_active_ms": 1_u64,
        "idle_timeout_ms": 1_800_000_u64,
        "handles": {
            "browser": {
                "websocket_url": "ws://127.0.0.1:9222/devtools/browser/proto-test",
                "target_id": "TARGET-1"
            }
        }
    });
    std::fs::write(
        session_dir.join("state.json"),
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .expect("write fake session state");

    let mut child = crate::support::da_pooled_command(da())
        .current_dir(dir.path())
        .args(["session", "preview-bridge", "s-proto1", "--port", "0"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn da preview-bridge");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read preview-bridge announcement line");
    let announcement: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("invalid announcement JSON ({error}): {line:?}"));
    assert_eq!(announcement["ok"], json!(true), "{announcement}");
    assert_eq!(
        announcement["protocol_version"],
        json!(1),
        "startup announcement must expose protocol_version 1: {announcement}"
    );

    let http_url = announcement["http_url"]
        .as_str()
        .expect("announcement http_url");
    let addr = http_url
        .strip_prefix("http://")
        .expect("loopback http_url")
        .parse()
        .expect("socket address");
    let token = announcement["token"].as_str().expect("announcement token");
    let (status, body) = raw_http(
        addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(status, 200, "{body}");
    let status_json: Value = serde_json::from_str(&body).expect("valid /status JSON");
    assert_eq!(
        status_json["protocol_version"],
        json!(1),
        "/status must expose protocol_version 1: {status_json}"
    );

    drop(child.stdin.take());
    let output = child.wait_with_output().expect("wait preview-bridge");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn preview_bridge_privacy_toggle_suppresses_preview_frame_and_step_writes_during_human_takeover() {
    let dir = TempDir::new("live-preview-privacy");
    let sessions_dir = dir.path().join(".da").join("sessions");
    let session_dir = sessions_dir.join("s-privacy");
    std::fs::create_dir_all(&session_dir).expect("create fake session dir");
    let state = json!({
        "schema_version": 1,
        "id": "s-privacy",
        "created_at_ms": 1_u64,
        "last_active_ms": 1_u64,
        "idle_timeout_ms": 1_800_000_u64,
        "preview_frames": true,
        "handles": {
            "browser": {
                "websocket_url": "ws://127.0.0.1:9222/devtools/browser/privacy-test",
                "target_id": "TARGET-PRIVACY"
            }
        }
    });
    std::fs::write(
        session_dir.join("state.json"),
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .expect("write fake session state");
    // Seed an already-recorded step log so we can assert nothing is appended while privacy is active.
    let steps_path = session_dir.join("steps.jsonl");
    std::fs::write(&steps_path, "{}\n").expect("seed steps.jsonl");
    let protected_sentinel = "PUBLIC_BEFORE_PRIVACY";
    std::fs::write(
        session_dir.join("preview.png"),
        b"PUBLIC_PNG_BEFORE_PRIVACY",
    )
    .expect("seed preview.png");
    std::fs::write(
        session_dir.join("preview.json"),
        format!("{{\"sentinel\":\"{protected_sentinel}\"}}\n"),
    )
    .expect("seed preview.json");

    let mut child = crate::support::da_pooled_command(da())
        .current_dir(dir.path())
        .args(["session", "preview-bridge", "s-privacy", "--port", "0"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn da preview-bridge");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read preview-bridge announcement line");
    let announcement: Value =
        serde_json::from_str(line.trim()).expect("valid preview-bridge announcement");
    let http_url = announcement["http_url"]
        .as_str()
        .expect("announcement http_url");
    let addr = http_url
        .strip_prefix("http://")
        .expect("loopback http_url")
        .parse()
        .expect("socket address");
    let token = announcement["token"]
        .as_str()
        .expect("announcement token")
        .to_string();

    let request = |method: &str, path: &str, body: &str| -> (u16, Value) {
        let (status, raw) = raw_http(
            addr,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        );
        let parsed = serde_json::from_str(&raw).unwrap_or_else(|error| {
            panic!("invalid JSON in {method} {path} response ({error}): {raw}")
        });
        (status, parsed)
    };

    // 1. `POST /pause` with `suppress_recording: true` activates privacy mode too.
    let (pause_status, pause_body) = request(
        "POST",
        "/pause",
        r#"{"reason":"typing password","suppress_recording":true}"#,
    );
    assert_eq!(pause_status, 200, "{pause_body}");
    assert_eq!(pause_body["paused_for_human"], json!(true), "{pause_body}");
    assert_eq!(pause_body["privacy_mode"], json!(true), "{pause_body}");

    let (status_code, status_body) = request("GET", "/status", "");
    assert_eq!(status_code, 200, "{status_body}");
    assert_eq!(status_body["privacy_mode"], json!(true), "{status_body}");
    assert_eq!(
        status_body["paused_for_human"],
        json!(true),
        "{status_body}"
    );

    // 2. While privacy is active, no agent step or WS input may append to steps.jsonl or
    //    overwrite preview.png / preview.json.
    let steps_before = std::fs::read_to_string(&steps_path).expect("read steps.jsonl");
    let png_before = std::fs::read(session_dir.join("preview.png")).expect("read preview.png");
    let meta_before = std::fs::read_to_string(session_dir.join("preview.json")).expect("read meta");
    let blocked = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            "s-privacy",
            "browser.read",
            "--arg",
            "css=#status",
        ],
    );
    assert_ne!(
        blocked.status.code(),
        Some(0),
        "agent step must be rejected"
    );
    assert_eq!(
        std::fs::read_to_string(&steps_path).expect("read steps.jsonl"),
        steps_before,
        "privacy mode must not append raw input to steps.jsonl"
    );
    assert_eq!(
        std::fs::read(session_dir.join("preview.png")).expect("read preview.png"),
        png_before,
        "privacy mode must not overwrite preview.png"
    );
    assert_eq!(
        std::fs::read_to_string(session_dir.join("preview.json")).expect("read meta"),
        meta_before,
        "privacy mode must not overwrite preview.json"
    );

    // 3. Explicit `POST /privacy` toggles privacy mode on and reports it in /status.
    let (priv_off_status, priv_off_body) = request("POST", "/privacy", r#"{"enabled":false}"#);
    assert_eq!(priv_off_status, 200, "{priv_off_body}");
    assert_eq!(
        priv_off_body["privacy_mode"],
        json!(false),
        "{priv_off_body}"
    );
    let (priv_on_status, priv_on_body) = request("POST", "/privacy", r#"{"enabled":true}"#);
    assert_eq!(priv_on_status, 200, "{priv_on_body}");
    assert_eq!(priv_on_body["privacy_mode"], json!(true), "{priv_on_body}");
    let (_, status_on) = request("GET", "/status", "");
    assert_eq!(status_on["privacy_mode"], json!(true), "{status_on}");

    // 4. `resume` clears privacy mode automatically unless `keep_privacy: true`.
    let (resume_status, resume_body) = request("POST", "/resume", "{}");
    assert_eq!(resume_status, 200, "{resume_body}");
    assert_eq!(
        resume_body["paused_for_human"],
        json!(false),
        "{resume_body}"
    );
    assert_eq!(resume_body["privacy_mode"], json!(false), "{resume_body}");
    let (_, status_after_resume) = request("GET", "/status", "");
    assert_eq!(status_after_resume["privacy_mode"], json!(false));
    // The protected files were never rewritten across the whole privacy window.
    assert_eq!(
        std::fs::read_to_string(&steps_path).expect("read steps.jsonl"),
        steps_before
    );
    assert_eq!(
        std::fs::read(session_dir.join("preview.png")).expect("read preview.png"),
        png_before
    );

    // 5. `keep_privacy: true` keeps privacy active after resume until explicitly disabled.
    let (_, _) = request("POST", "/privacy", r#"{"enabled":true}"#);
    let (keep_status, keep_body) = request("POST", "/resume", r#"{"keep_privacy":true}"#);
    assert_eq!(keep_status, 200, "{keep_body}");
    assert_eq!(keep_body["paused_for_human"], json!(false), "{keep_body}");
    assert_eq!(keep_body["privacy_mode"], json!(true), "{keep_body}");
    let (_, status_kept) = request("GET", "/status", "");
    assert_eq!(status_kept["privacy_mode"], json!(true), "{status_kept}");
    let (_, clear_body) = request("POST", "/privacy", r#"{"enabled":false}"#);
    assert_eq!(clear_body["privacy_mode"], json!(false), "{clear_body}");

    drop(child.stdin.take());
    let output = child.wait_with_output().expect("wait preview-bridge");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn preview_bridge_privacy_endpoints_require_auth_and_loopback_origin() {
    let dir = TempDir::new("live-preview-privacy-auth");
    let sessions_dir = dir.path().join(".da").join("sessions");
    let session_dir = sessions_dir.join("s-auth");
    std::fs::create_dir_all(&session_dir).expect("create fake session dir");
    let state = json!({
        "schema_version": 1,
        "id": "s-auth",
        "created_at_ms": 1_u64,
        "last_active_ms": 1_u64,
        "idle_timeout_ms": 1_800_000_u64,
        "handles": {
            "browser": {
                "websocket_url": "ws://127.0.0.1:9222/devtools/browser/auth-test",
                "target_id": "TARGET-AUTH"
            }
        }
    });
    std::fs::write(
        session_dir.join("state.json"),
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .expect("write fake session state");

    let mut child = crate::support::da_pooled_command(da())
        .current_dir(dir.path())
        .args(["session", "preview-bridge", "s-auth", "--port", "0"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn da preview-bridge");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read preview-bridge announcement line");
    let announcement: Value =
        serde_json::from_str(line.trim()).expect("valid preview-bridge announcement");
    let addr = announcement["http_url"]
        .as_str()
        .expect("announcement http_url")
        .strip_prefix("http://")
        .expect("loopback http_url")
        .parse::<std::net::SocketAddr>()
        .expect("socket address");

    // Missing bearer token -> 401.
    let (no_auth, _) = raw_http(
        addr,
        &format!(
            "POST /privacy HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{{\"enabled\":true}}  "
        ),
    );
    assert_eq!(no_auth, 401);

    // Non-loopback Origin -> 403.
    let (bad_origin, _) = raw_http(
        addr,
        &format!(
            "POST /privacy HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\nContent-Length: 16\r\nConnection: close\r\n\r\n{{\"enabled\":true}}",
            announcement["token"].as_str().unwrap()
        ),
    );
    assert_eq!(bad_origin, 403);

    drop(child.stdin.take());
    let output = child.wait_with_output().expect("wait preview-bridge");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn preview_bridge_cli_validates_args_and_exits_cleanly_on_stdin_eof() {
    let dir = TempDir::new("live-preview-cli");
    // Invalid format -> usage error (exit 2).
    let bad_fmt = run_da_in(
        dir.path(),
        &[
            "--output",
            "json",
            "session",
            "preview-bridge",
            "s-123",
            "--format",
            "gif",
        ],
    );
    assert_eq!(bad_fmt.status.code(), Some(2), "{bad_fmt:?}");

    // Non-existent session -> environment error (exit 4).
    let missing = run_da_in(
        dir.path(),
        &["--output", "json", "session", "preview-bridge", "s-missing"],
    );
    assert_eq!(missing.status.code(), Some(4), "{missing:?}");
}
