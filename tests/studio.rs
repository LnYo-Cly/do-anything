//! Integration and security tests for Phase S1 (`da studio` + Closed Shadow DOM recording HUD):
//! - Loopback HTTP/WS security (`401` missing/wrong Bearer token, `403` non-loopback `Origin`/`Host`)
//! - Strict workspace path sandbox rejecting `..` traversal and out-of-workspace files
//! - Bidirectional step-card <-> standard YAML parsing, rendering, save/load, and live offline preflight
//! - CSV/JSONL preview & upload with automatic PII/secret column detection (`***`)
//! - WebSocket `/ws/studio` authentication handshake and live state broadcasts
//! - CLI `da studio --no-open --output json` startup announcement and clean stdin-EOF shutdown
//! - Live headless browser Closed Shadow DOM HUD anti-misrecord and HUD control actions

mod support;

#[cfg(feature = "live-preview")]
mod studio_tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use do_anything::core::case::{self, LoadedCase};
    use do_anything::core::events::EventBus;
    use do_anything::core::filter::Filters;
    use do_anything::core::registry::Registry;
    use do_anything::core::report::RunOutcome;
    use do_anything::core::runner;
    use do_anything::core::secrets::Secrets;
    use do_anything::drivers;
    use do_anything::record::browser::{
        BrowserRecordControl, BrowserRecordOptions, LiveRecordUpdate, record_browser_controlled,
    };
    use do_anything::session::model_hook::ModelHookSpec;
    use do_anything::studio::{StudioConfig, StudioServer};
    use serde_json::{Value, json};
    use tungstenite::Message;
    use tungstenite::client::IntoClientRequest;

    use crate::support::TempDir;

    fn da() -> &'static str {
        env!("CARGO_BIN_EXE_da")
    }

    fn full_registry() -> Registry {
        let mut reg = Registry::new();
        drivers::register(&mut reg).expect("register all built-in drivers");
        reg
    }

    fn send_http(
        addr: SocketAddr,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).expect("connect studio server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set write timeout");

        let mut req = format!("{method} {target} HTTP/1.1\r\n");
        let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
        if !has_host {
            req.push_str(&format!("Host: {addr}\r\n"));
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("Connection: close\r\n\r\n");
        if let Some(b) = body {
            req.push_str(b);
        }
        stream.write_all(req.as_bytes()).expect("write request");
        stream.flush().expect("flush request");

        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        (status, head.to_string(), resp_body.to_string())
    }

    #[test]
    fn studio_enforces_loopback_auth_origin_csp_and_workspace_sandbox() {
        let dir = TempDir::new("studio-security-sandbox");
        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: None,
                port: 0,
                ..StudioConfig::default()
            },
            full_registry(),
        )
        .expect("start studio server");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // 1. Static HTML root serves clean embedded single-file UI with strict CSP and no CDN URLs.
        let (status, head, html) = send_http(addr, "GET", "/", &[], None);
        assert_eq!(status, 200);
        assert!(head.contains("Content-Security-Policy:"));
        assert!(html.contains("RPA Studio"));
        assert!(!html.contains("cdn.jsdelivr") && !html.contains("unpkg.com"));

        // 2. Missing or wrong Bearer token on `/api/*` -> 401.
        let (status, _, _) = send_http(addr, "GET", "/api/state", &[], None);
        assert_eq!(status, 401);
        let (status, _, _) = send_http(
            addr,
            "GET",
            "/api/state",
            &[("Authorization", "Bearer wrong-token")],
            None,
        );
        assert_eq!(status, 401);

        // 3. Non-loopback `Origin` -> 403, non-loopback `Host` -> 403.
        let (status, _, _) = send_http(
            addr,
            "GET",
            "/api/state",
            &[
                ("Authorization", &auth),
                ("Origin", "https://evil.example.com"),
            ],
            None,
        );
        assert_eq!(status, 403);
        let (status, _, _) = send_http(
            addr,
            "GET",
            "/api/state",
            &[("Host", "evil.example.com"), ("Authorization", &auth)],
            None,
        );
        assert_eq!(status, 403);

        // 4. Authenticated `/api/state` succeeds and reports capabilities.
        let (status, _, body) =
            send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
        assert_eq!(status, 200);
        let payload: Value = serde_json::from_str(&body).expect("parse state json");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["status"], "idle");
        assert_eq!(payload["capabilities"]["browser"], true);

        // 5. Workspace path sandbox blocks `..` traversal on GET/PUT `/api/flow` and `/api/data/preview`.
        let (status, _, _) = send_http(
            addr,
            "GET",
            "/api/flow?path=..%2Fescape.yaml",
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(status, 403);

        let escape_put = json!({
            "path": "../escape.yaml",
            "yaml": "name: Escape\nsteps:\n  - browser.open:\n      url: \"https://example.com\"\n"
        })
        .to_string();
        let (status, _, _) = send_http(
            addr,
            "PUT",
            "/api/flow",
            &[("Authorization", &auth)],
            Some(&escape_put),
        );
        assert_eq!(status, 403);

        let escape_data = json!({ "path": "../secret.csv" }).to_string();
        let (status, _, _) = send_http(
            addr,
            "POST",
            "/api/data/preview",
            &[("Authorization", &auth)],
            Some(&escape_data),
        );
        assert_eq!(status, 403);

        // 6. Pause/stop when idle returns 409 Conflict.
        let (status, _, _) = send_http(
            addr,
            "POST",
            "/api/record/stop",
            &[("Authorization", &auth)],
            Some("{}"),
        );
        assert_eq!(status, 409);

        server.shutdown();
    }

    #[test]
    fn studio_flow_cards_yaml_roundtrip_preflight_csv_pii_and_ws_handshake() {
        let dir = TempDir::new("studio-flow-csv-ws");
        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some(dir.path().join("rpa.yaml")),
                port: 0,
                ..StudioConfig::default()
            },
            full_registry(),
        )
        .expect("start studio server");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // 1. Save a multi-context flow with unset `${env:...}` placeholders and verify offline preflight passes.
        let flow_yaml = r##"name: Multi Context RPA
vars:
  base_url: "${env:DA_STUDIO_UNSET_BASE_URL}"
  password: "${env:DA_STUDIO_UNSET_PW}"
steps:
  - browser.open:
      context: reg
      incognito: true
      url: "${base_url}/register"
  - browser.type:
      css: "#email"
      text: "alice@example.com"
  - browser.type:
      css: "#password"
      text: "${password}"
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##;
        let put_body = json!({ "path": "rpa.yaml", "yaml": flow_yaml }).to_string();
        let (status, _, body) = send_http(
            addr,
            "PUT",
            "/api/flow",
            &[("Authorization", &auth)],
            Some(&put_body),
        );
        assert_eq!(status, 200, "PUT /api/flow failed: {body}");
        let res: Value = serde_json::from_str(&body).expect("parse put response");
        assert_eq!(res["ok"], true);
        assert_eq!(res["saved"], true);
        assert_eq!(
            res["preflight"]["ok"], true,
            "preflight: {}",
            res["preflight"]
        );
        let mut doc = res["document"].clone();
        assert_eq!(doc["steps"].as_array().map(Vec::len), Some(4));

        // 2. Bind step 2 (`browser.type` email) to `${email}` via `POST /api/flow/render` and re-save.
        doc["steps"][1]["args"]["text"] = Value::String("${email}".to_string());
        doc["vars"]["email"] = Value::String("default@example.com".to_string());
        let render_body = json!({ "document": doc }).to_string();
        let (status, _, body) = send_http(
            addr,
            "POST",
            "/api/flow/render",
            &[("Authorization", &auth)],
            Some(&render_body),
        );
        assert_eq!(status, 200, "render failed: {body}");
        let rendered: Value = serde_json::from_str(&body).expect("parse render response");
        assert_eq!(rendered["ok"], true);
        assert_eq!(rendered["preflight"]["ok"], true);
        let rendered_yaml = rendered["yaml"].as_str().expect("rendered yaml");
        assert!(rendered_yaml.contains("${email}"));
        assert!(rendered_yaml.contains("incognito: true"));

        // 3. Invalid YAML reports structured `preflight.ok == false` errors.
        let bad_parse = json!({
            "yaml": "name: Broken\nsteps:\n  - nonexistent.step: {}\n"
        })
        .to_string();
        let (status, _, body) = send_http(
            addr,
            "POST",
            "/api/flow/parse",
            &[("Authorization", &auth)],
            Some(&bad_parse),
        );
        assert_eq!(status, 200);
        let bad_res: Value = serde_json::from_str(&body).expect("parse bad preflight");
        assert_eq!(bad_res["preflight"]["ok"], false);
        assert!(
            !bad_res["preflight"]["errors"]
                .as_array()
                .expect("errors")
                .is_empty()
        );

        // 4. Upload CSV dataset via `POST /api/data/preview` with `save: true` and verify PII redaction!
        let csv = "email,password,plan,url\nalice@example.com,super_secret_pw_1,pro,https://portal.example/u1\nbob@example.com,super_secret_pw_2,free,https://portal.example/u2\n";
        let preview_req = json!({
            "filename": "accounts.csv",
            "content": csv,
            "save": true
        })
        .to_string();
        let (status, _, body) = send_http(
            addr,
            "POST",
            "/api/data/preview",
            &[("Authorization", &auth)],
            Some(&preview_req),
        );
        assert_eq!(status, 200, "csv preview failed: {body}");
        assert!(
            !body.contains("super_secret_pw_1"),
            "password leaked in preview"
        );
        assert!(
            !body.contains("super_secret_pw_2"),
            "password leaked in preview"
        );
        assert!(
            !body.contains("alice@example.com"),
            "email PII leaked in preview"
        );
        let ds: Value = serde_json::from_str(&body).expect("parse csv preview");
        assert_eq!(ds["ok"], true);
        assert_eq!(ds["row_count"], 2);
        assert!(dir.path().join("accounts.csv").is_file());
        let cols = ds["columns"].as_array().expect("columns");
        assert!(
            cols.iter()
                .any(|c| c["name"] == "password" && c["secret"] == true)
        );
        assert!(
            cols.iter()
                .any(|c| c["name"] == "email" && c["secret"] == true)
        );
        assert!(
            cols.iter()
                .any(|c| c["name"] == "plan" && c["secret"] == false)
        );
        assert_eq!(ds["preview_rows"][0]["values"]["password"], "***");
        assert_eq!(ds["preview_rows"][0]["values"]["plan"], "pro");

        // 5. WebSocket `/ws/studio` rejects wrong token and accepts valid first-frame auth.
        let mut bad_ws_req = server
            .ws_url()
            .into_client_request()
            .expect("build ws request");
        bad_ws_req.headers_mut().insert(
            "Origin",
            format!("http://{}", addr).parse().expect("origin header"),
        );
        let (mut bad_ws, _) = tungstenite::connect(bad_ws_req).expect("connect bad ws");
        bad_ws
            .send(Message::Text(
                json!({ "type": "auth", "token": "bad-token" })
                    .to_string()
                    .into(),
            ))
            .expect("send bad auth");
        let msg = bad_ws.read().expect("read bad ws reply");
        assert!(msg.to_text().unwrap_or("").contains("unauthorized"));

        let mut ok_ws_req = server
            .ws_url()
            .into_client_request()
            .expect("build ok ws request");
        ok_ws_req.headers_mut().insert(
            "Origin",
            format!("http://{}", addr).parse().expect("origin header"),
        );
        let (mut ok_ws, _) = tungstenite::connect(ok_ws_req).expect("connect ok ws");
        ok_ws
            .send(Message::Text(
                json!({ "type": "auth", "token": server.token() })
                    .to_string()
                    .into(),
            ))
            .expect("send ok auth");
        let ready_msg = ok_ws.read().expect("read ready msg");
        let ready_val: Value =
            serde_json::from_str(ready_msg.to_text().expect("text")).expect("parse ready");
        assert_eq!(ready_val["type"], "ready");
        assert_eq!(ready_val["state"]["active_file"], "rpa.yaml");

        let _ = ok_ws.close(None);
        server.shutdown();
    }

    #[test]
    fn studio_cli_announces_json_and_exits_cleanly_on_stdin_eof() {
        let dir = TempDir::new("studio-cli-lifecycle");
        let mut child = Command::new(da())
            .args(["--output", "json", "studio", "--no-open", "--workspace"])
            .arg(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn da studio");

        let stdout = child.stdout.take().expect("take stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read announcement line");
        let announced: Value =
            serde_json::from_str(line.trim()).expect("parse studio announcement JSON");
        assert_eq!(announced["ok"], true);
        assert!(
            announced["ui_url"]
                .as_str()
                .is_some_and(|u| u.starts_with("http://127.0.0.1:") && u.contains("#token="))
        );

        // Close stdin -> server must shut down cleanly and exit 0.
        drop(child.stdin.take());
        let status = child.wait().expect("wait for da studio");
        assert!(status.success(), "expected clean exit 0, got {status:?}");
    }

    #[test]
    fn browser_recording_hud_mounts_in_closed_shadow_dom_and_ignores_hud_clicks() {
        // Spin up a tiny loopback HTML page for live headless browser recording with `show_hud: Some(true)`.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback page server");
        let page_addr = listener.local_addr().expect("page local addr");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking page listener");
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_bg = Arc::clone(&stop_srv);
        let srv = thread::spawn(move || {
            let html = r#"<!doctype html><html><body>
<h1 id="title">Studio HUD Test</h1>
<button id="real-btn" data-testid="real-btn" onclick="document.getElementById('status').textContent='clicked'">Click Me</button>
<div id="status">idle</div>
</body></html>"#;
            while !stop_srv_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = stream.read(&mut buf);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                            html.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                        let _ = stream.shutdown(Shutdown::Write);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TempDir::new("studio-live-hud");
        let out_path = dir.path().join("hud_flow.yaml");
        let stop_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = Arc::new(AtomicBool::new(false));
        let updates = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let updates_cb = Arc::clone(&updates);
        let stop_trigger = Arc::clone(&stop_flag);
        let paused_trigger = Arc::clone(&paused_flag);

        // Background thread flips pause -> resume -> stop shortly after browser opens,
        // verifying live pause/resume/stop control + State broadcasts without blocking.
        let driver = thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(15) {
                let started = updates_cb
                    .lock()
                    .map(|v| v.iter().any(|s| s == "recording"))
                    .unwrap_or(false);
                if started {
                    thread::sleep(Duration::from_millis(200));
                    paused_trigger.store(true, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(180));
                    paused_trigger.store(false, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(180));
                    stop_trigger.store(true, Ordering::SeqCst);
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            stop_trigger.store(true, Ordering::SeqCst);
        });

        let updates_rec = Arc::clone(&updates);
        let opts = BrowserRecordOptions {
            url: format!("http://{page_addr}/"),
            out_path: Some(out_path.clone()),
            headless: true,
            show_hud: Some(true),
            timeout_ms: Some(15_000),
            quiet: true,
            ..BrowserRecordOptions::default()
        };
        let ctrl = BrowserRecordControl {
            stop_flag,
            paused_flag,
            on_update: Some(Arc::new(move |u| {
                if let Ok(mut list) = updates_rec.lock() {
                    match u {
                        LiveRecordUpdate::State { status, paused, .. } => {
                            list.push(if paused { "paused".to_string() } else { status });
                        }
                        LiveRecordUpdate::Step { summary, .. } => {
                            list.push(format!("step:{summary}"));
                        }
                    }
                }
            })),
            disable_stdin_stop: true,
            ..BrowserRecordControl::default()
        };

        let result = record_browser_controlled(&opts, Some(ctrl));
        let _ = driver.join();
        stop_srv.store(true, Ordering::SeqCst);
        let _ = srv.join();

        let recorded = match result {
            Ok(r) => r,
            Err(err) if err.contains("Chrome") || err.contains("browser") => {
                // Skip gracefully only if no local Chrome/Edge binary is installed.
                return;
            }
            Err(err) => panic!("unexpected live HUD recording error: {err}"),
        };

        assert!(out_path.is_file(), "expected output YAML written");
        assert!(
            recorded.yaml.contains("browser.open:"),
            "expected browser.open in YAML:\n{}",
            recorded.yaml
        );
        // Zero spurious clicks from HUD injection.
        assert!(
            !recorded.yaml.contains("__da_record_hud_host"),
            "HUD host must never appear in recorded YAML:\n{}",
            recorded.yaml
        );
        let seen = updates.lock().expect("lock updates");
        assert!(
            seen.iter().any(|s| s == "recording"),
            "expected recording state update, got: {seen:?}"
        );
        assert!(
            seen.iter().any(|s| s == "paused"),
            "expected paused state update, got: {seen:?}"
        );
        assert!(
            seen.iter().any(|s| s == "stopped"),
            "expected stopped state update, got: {seen:?}"
        );
    }

    #[test]
    fn studio_handles_large_csv_upload_column_binding_preflight_and_ui_base64url_token_auth() {
        let dir = TempDir::new("studio-rework-regressions");
        std::fs::write(
            dir.path().join("flow.yaml"),
            "name: Initial\nsteps:\n  - browser.open:\n      url: \"http://127.0.0.1/\"\n",
        )
        .expect("seed initial flow");

        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some("flow.yaml".into()),
                port: 0,
                ..StudioConfig::default()
            },
            full_registry(),
        )
        .expect("start studio server");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // 1. B4: CSV upload >256 KiB (~340 KiB) succeeds on `POST /api/data/preview` with PII redaction,
        //    while raw content >2 MiB is still rejected.
        let mut large_csv = String::from("email,password,plan\n");
        for i in 0..4500 {
            large_csv.push_str(&format!(
                "user{i:05}@example.com,topsecret_pass_{i:05},plan_tier_enterprise_{i:05}\n"
            ));
        }
        assert!(
            large_csv.len() > 300 * 1024 && large_csv.len() < 2 * 1024 * 1024,
            "expected large CSV between 300 KiB and 2 MiB, got {} bytes",
            large_csv.len()
        );
        let large_req = json!({
            "filename": "large_accounts.csv",
            "content": large_csv,
            "save": false
        })
        .to_string();
        let (status, _, body) = send_http(
            addr,
            "POST",
            "/api/data/preview",
            &[("Authorization", &auth)],
            Some(&large_req),
        );
        assert_eq!(status, 200, "large CSV preview (>256 KiB) failed: {body}");
        assert!(
            !body.contains("topsecret_pass_00000"),
            "password leaked in large CSV preview"
        );
        assert!(
            !body.contains("user00000@example.com"),
            "email PII leaked in large CSV preview"
        );
        let ds: Value = serde_json::from_str(&body).expect("parse large csv response");
        assert_eq!(ds["ok"], true);
        assert_eq!(ds["row_count"], 4500);
        assert_eq!(ds["preview_rows"][0]["values"]["password"], "***");

        // Oversized (>2 MiB) raw CSV payload is rejected cleanly.
        let oversized = format!("plan\n{}", "a".repeat(2 * 1024 * 1024 + 64));
        let oversized_req = json!({
            "filename": "too_big.csv",
            "content": oversized,
            "save": false
        })
        .to_string();
        let (status, _, _) = send_http(
            addr,
            "POST",
            "/api/data/preview",
            &[("Authorization", &auth)],
            Some(&oversized_req),
        );
        assert_eq!(status, 400, "expected >2 MiB upload to be rejected");

        // 2. B5: Binding CSV columns with safe placeholder `vars:` declarations passes live preflight
        //    with zero errors and zero plaintext leakage.
        let bound_doc = json!({
            "name": "Bound Batch Flow",
            "vars": {
                "target_url": "http://127.0.0.1/",
                "email": "",
                "password": ""
            },
            "steps": [
                {
                    "id": "s1",
                    "action": "browser.open",
                    "args": { "url": "${target_url}" }
                },
                {
                    "id": "s2",
                    "action": "browser.type",
                    "args": { "css": "#email", "text": "${email}" }
                },
                {
                    "id": "s3",
                    "action": "browser.type",
                    "args": { "css": "#pw", "text": "${password}" }
                }
            ]
        });
        let render_req = json!({ "document": bound_doc }).to_string();
        let (status, _, body) = send_http(
            addr,
            "POST",
            "/api/flow/render",
            &[("Authorization", &auth)],
            Some(&render_req),
        );
        assert_eq!(status, 200, "bound column render failed: {body}");
        let rendered: Value = serde_json::from_str(&body).expect("parse bound render");
        assert_eq!(
            rendered["preflight"]["ok"], true,
            "bound CSV columns with placeholder vars must pass preflight: {rendered}"
        );
        assert!(
            rendered["preflight"]["errors"]
                .as_array()
                .expect("errors")
                .is_empty()
        );

        // 3. B1: Served `studio.html` uses Base64URL-capable token extraction (`URLSearchParams`)
        //    and authenticates cleanly in a real headless browser using `server.ui_url()`.
        let (status, _, html) = send_http(addr, "GET", "/", &[], None);
        assert_eq!(status, 200);
        assert!(
            html.contains("URLSearchParams") && html.contains("[A-Za-z0-9_-]"),
            "studio.html must extract Base64URL tokens via URLSearchParams"
        );
        assert!(
            !html.contains("[a-fA-F0-9]+"),
            "studio.html must not use hex-only token regex"
        );
        assert!(
            html.contains("state.doc.vars[colName]"),
            "studio.html column binding must initialize placeholder vars for preflight"
        );
        assert!(
            html.contains("ctx.connect = 'auto'")
                && html.contains("(String(c.connect || '').trim() || 'auto')"),
            "studio.html must initialize and submit `connect: 'auto'` when switching to connect mode"
        );

        // Dogfood `da` itself against `server.ui_url()` on real headless Chrome when available.
        let ui_url = server.ui_url();
        let smoke_yaml = format!(
            r##"name: Studio UI Base64URL Auth Smoke
steps:
  - browser.open:
      url: "{ui_url}"
      headless: true
    expect:
      - path: $.url
        equals: "http://{addr}/"
  - browser.read:
      css: "#capBadge"
    retry:
      timeout_ms: 8000
      interval_ms: 150
      until:
        - path: $.text
          contains: "浏览器录制：已就绪"
  - browser.read:
      css: "#statusText"
    expect:
      - path: $.text
        equals: "就绪"
  - browser.select:
      css: "#contextList .ctx-row:first-child select"
      value: "connect"
  - browser.read:
      css: "#contextList .ctx-row:first-child input:nth-of-type(3)"
    expect:
      - path: $.text
        equals: "auto"
"##
        );
        let parsed = case::parse(&smoke_yaml).expect("parse studio ui smoke case");
        let loaded = LoadedCase::new(dir.path().join("studio-ui-smoke.yaml"), parsed);
        let reg = full_registry();
        let bus = EventBus::new();
        let filters = Filters::default();
        let mut secrets = Secrets::new();
        let outcome = runner::run(
            std::slice::from_ref(&loaded),
            &reg,
            &bus,
            None,
            &filters,
            &mut secrets,
            1,
        );
        server.shutdown();

        match outcome {
            RunOutcome::Completed(report) => {
                let summary = report.summary();
                if summary.cases_passed == 0 {
                    let debug_report = format!("{report:#?}");
                    let chrome_missing = (debug_report.contains("Chrome")
                        || debug_report.contains("Chromium")
                        || debug_report.contains("could not find a browser"))
                        && std::env::var("DA_TEST_BROWSER").as_deref() != Ok("1");
                    if !chrome_missing {
                        panic!("studio UI Base64URL auth smoke failed:\n{debug_report}");
                    }
                }
            }
            other => panic!("unexpected studio UI smoke outcome: {other:?}"),
        }
    }

    const MOCK_STUDIO_OPTIMIZE_HOOK_RS: &str = r##"
use std::env;
use std::fs;
use std::io::{self, Read, Write};

fn main() {
    let response_path = env::args().nth(1).expect("missing response json path");
    let mut stdin_bytes = Vec::new();
    let _ = io::stdin().read_to_end(&mut stdin_bytes);
    let response = fs::read_to_string(&response_path).expect("read mock response json");
    let mut out = io::stdout().lock();
    out.write_all(response.trim().as_bytes()).expect("write stdout");
    out.write_all(b"\n").expect("write newline");
    out.flush().expect("flush stdout");
}
"##;

    fn mock_studio_optimize_hook_bin() -> &'static Path {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            let dir =
                std::env::temp_dir().join(format!("da-studio-opt-hook-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp dir for studio mock hook");
            let src = dir.join("mock_studio_opt_hook.rs");
            std::fs::write(&src, MOCK_STUDIO_OPTIMIZE_HOOK_RS).expect("write mock hook src");
            let ext = if cfg!(windows) { ".exe" } else { "" };
            let exe = dir.join(format!("mock_studio_opt_hook{ext}"));
            let status = Command::new("rustc")
                .arg("-O")
                .arg(&src)
                .arg("-o")
                .arg(&exe)
                .status()
                .expect("compile studio mock optimize hook");
            assert!(status.success(), "rustc failed compiling studio mock hook");
            exe
        })
    }

    #[test]
    fn studio_optimize_dry_run_diff_security_conflict_and_explicit_apply() {
        let dir = TempDir::new("studio-optimize-e2e");
        let baseline_yaml = r##"name: Redundant Flow
steps:
  - browser.open:
      url: "http://127.0.0.1:8080/login"
  - browser.click:
      css: "#noop-focus"
  - browser.click:
      testid: "submit-btn"
    expect:
      - path: $.ok
        equals: true
"##;
        let optimized_yaml = r##"name: Redundant Flow
steps:
  - browser.open:
      url: "http://127.0.0.1:8080/login"
  - browser.click:
      testid: "submit-btn"
    expect:
      - path: $.ok
        equals: true
"##;
        std::fs::write(dir.path().join("flow.yaml"), baseline_yaml).expect("write baseline flow");
        std::fs::write(
            dir.path().join("network.jsonl"),
            r#"{"timestamp_ms":1,"context":"default","target_id":"t1","method":"POST","url":"http://127.0.0.1:8080/api/submit","status":200}"#,
        )
        .expect("write network jsonl");

        let resp_path = dir.path().join("mock_opt_resp.json");
        let write_hook_resp = |yaml: &str| {
            let envelope = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "model": "mock-studio-opt-v1",
                    "summary": "Removed redundant focus click before submit",
                    "optimized_yaml": yaml,
                    "changes": [
                        {
                            "category": "prune_redundant_step",
                            "description": "Dropped unnecessary click on #noop-focus"
                        }
                    ],
                    "api_shortcut_suggestions": [
                        {
                            "method": "POST",
                            "url": "http://127.0.0.1:8080/api/submit",
                            "steps": [2],
                            "rationale": "Single POST endpoint evidenced by network.jsonl"
                        }
                    ]
                }
            });
            std::fs::write(
                &resp_path,
                serde_json::to_string(&envelope).expect("serialize mock resp"),
            )
            .expect("write mock resp");
        };
        write_hook_resp(optimized_yaml);

        let hook_bin = mock_studio_optimize_hook_bin();
        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some("flow.yaml".into()),
                port: 0,
                model_hook: Some(ModelHookSpec {
                    command: hook_bin.to_string_lossy().to_string(),
                    args: vec![resp_path.to_string_lossy().to_string()],
                }),
                model: None,
            },
            full_registry(),
        )
        .expect("start studio server with mock hook");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // 1. Security checks: HTTP `model_hook`, raw `api_key`, and workspace traversal rejected.
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/optimize",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "flow.yaml", "model_hook": { "command": "sh" } }).to_string()),
        );
        assert_eq!(st, 400);

        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/optimize",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "flow.yaml", "api_key": "sk-secret-raw" }).to_string()),
        );
        assert_eq!(st, 400);

        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/optimize",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "../escape.yaml" }).to_string()),
        );
        assert_eq!(st, 403);

        // 2. Dry-run `POST /api/optimize` returns diff + suggestions WITHOUT modifying disk!
        let (st, _, body) = send_http(
            addr,
            "POST",
            "/api/optimize",
            &[("Authorization", &auth)],
            Some(
                &json!({
                    "path": "flow.yaml",
                    "network_path": "network.jsonl",
                    "allow_api_shortcuts": false,
                    "verify": false
                })
                .to_string(),
            ),
        );
        assert_eq!(st, 200, "POST /api/optimize failed: {body}");
        // F2 regression check: status must already be `idle` the instant `/api/optimize` responds.
        let (st_state, _, state_after_opt) =
            send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
        assert_eq!(st_state, 200);
        let state_after_opt_val: Value =
            serde_json::from_str(&state_after_opt).expect("parse state after optimize");
        assert_eq!(
            state_after_opt_val["status"], "idle",
            "optimize guard must release before HTTP response flushes"
        );
        let opt: Value = serde_json::from_str(&body).expect("parse optimize response");
        assert_eq!(opt["ok"], true);
        assert_eq!(opt["dry_run"], true);
        assert_eq!(opt["wrote"], false);
        assert_eq!(opt["steps_before"], 3);
        assert_eq!(opt["steps_after"], 2);
        assert!(
            opt["diff"]
                .as_str()
                .is_some_and(|d| d.contains("-  - browser.click:") && d.contains("#noop-focus")),
            "expected unified diff showing pruned click:\n{}",
            opt["diff"]
        );
        assert_eq!(
            opt["api_shortcut_suggestions"]
                .as_array()
                .expect("suggestions")
                .len(),
            1
        );
        let base_sha = opt["base_sha256"]
            .as_str()
            .expect("base_sha256")
            .to_string();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("flow.yaml")).expect("read flow"),
            baseline_yaml,
            "dry-run optimize must NEVER touch disk"
        );

        // 3. Optimistic concurrency check: concurrent disk edit causes `409 Conflict` on apply.
        std::fs::write(
            dir.path().join("flow.yaml"),
            format!("{baseline_yaml}# concurrent edit\n"),
        )
        .expect("simulate concurrent edit");
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/optimize/apply",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "flow.yaml", "base_sha256": base_sha }).to_string()),
        );
        assert_eq!(st, 409, "stale base_sha256 must return 409 Conflict");

        // Restore original file and verify invalid YAML apply is rejected (`422`) without modifying disk.
        std::fs::write(dir.path().join("flow.yaml"), baseline_yaml).expect("restore baseline");
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/optimize/apply",
            &[("Authorization", &auth)],
            Some(
                &json!({
                    "path": "flow.yaml",
                    "base_sha256": base_sha,
                    "optimized_yaml": "name: Broken\nsteps:\n  - nonexistent.step: {}\n"
                })
                .to_string(),
            ),
        );
        assert_eq!(st, 422, "invalid candidate YAML must be rejected with 422");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("flow.yaml")).expect("read flow"),
            baseline_yaml
        );

        // 4. Valid explicit apply writes the optimized YAML to disk and passes preflight.
        let (st, _, body) = send_http(
            addr,
            "POST",
            "/api/optimize/apply",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "flow.yaml", "base_sha256": base_sha }).to_string()),
        );
        assert_eq!(st, 200, "POST /api/optimize/apply failed: {body}");
        let applied: Value = serde_json::from_str(&body).expect("parse apply response");
        assert_eq!(applied["ok"], true);
        assert_eq!(applied["preflight"]["ok"], true);
        let on_disk = std::fs::read_to_string(dir.path().join("flow.yaml")).expect("read disk");
        assert!(!on_disk.contains("#noop-focus"));
        assert!(on_disk.contains("testid: \"submit-btn\""));

        // 5. Tier 1 policy violation (unrequested `http.request` step) returns `422` and leaves disk untouched.
        let tier_violation_yaml = r##"name: Redundant Flow
steps:
  - http.request:
      method: POST
      url: "http://127.0.0.1:8080/api/submit"
    expect:
      - path: $.ok
        equals: true
"##;
        write_hook_resp(tier_violation_yaml);
        let (st, _, body) = send_http(
            addr,
            "POST",
            "/api/optimize",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "flow.yaml", "allow_api_shortcuts": false }).to_string()),
        );
        assert_eq!(st, 422, "Tier 1 violation must return 422: {body}");
        // F2 error-path regression check: status must be `idle` immediately after 422 response.
        let (st_state, _, state_after_err) =
            send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
        assert_eq!(st_state, 200);
        let state_after_err_val: Value =
            serde_json::from_str(&state_after_err).expect("parse state after optimize error");
        assert_eq!(state_after_err_val["status"], "idle");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("flow.yaml")).expect("read flow"),
            on_disk
        );

        server.shutdown();
    }

    #[cfg(feature = "http")]
    #[test]
    fn studio_batch_run_streams_ws_progress_redacts_pii_and_resumes_checkpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock api server");
        let api_port = listener.local_addr().expect("api addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop_api = Arc::new(AtomicBool::new(false));
        let fail_u2 = Arc::new(AtomicBool::new(true));

        let stop_bg = Arc::clone(&stop_api);
        let fail_u2_bg = Arc::clone(&fail_u2);
        let api_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let target = req.lines().next().unwrap_or("");
                        let (status, json_body) = if target.contains("/register/u2")
                            && fail_u2_bg.load(Ordering::SeqCst)
                        {
                            ("500 Internal Server Error", r#"{"ok":false}"#.to_string())
                        } else if target.contains("/register/u1") {
                            ("200 OK", r#"{"ok":true,"receipt":"REC-U1"}"#.to_string())
                        } else if target.contains("/register/u2") {
                            ("200 OK", r#"{"ok":true,"receipt":"REC-U2"}"#.to_string())
                        } else {
                            ("200 OK", r#"{"ok":true,"receipt":"REC-U3"}"#.to_string())
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                            json_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                        let _ = stream.shutdown(Shutdown::Write);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TempDir::new("studio-batch-resume");
        let flow_yaml = format!(
            r##"name: Batch HTTP Register
vars:
  id: ""
  email: ""
  password: ""
steps:
  - http.request:
      method: GET
      url: "http://127.0.0.1:{api_port}/register/${{id}}"
    save:
      receipt_id: $.body.receipt
    expect:
      - path: $.status
        equals: 200
"##
        );
        let csv = concat!(
            "id,email,password\n",
            "u1,alice_pii_secret@example.com,pw_secret_alpha_1\n",
            "u2,bob_pii_secret@example.com,pw_secret_beta_2\n",
            "u3,carol_pii_secret@example.com,pw_secret_gamma_3\n",
        );
        std::fs::write(dir.path().join("batch.yaml"), &flow_yaml).expect("write batch yaml");
        std::fs::write(dir.path().join("users.csv"), csv).expect("write users csv");

        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some("batch.yaml".into()),
                port: 0,
                ..StudioConfig::default()
            },
            full_registry(),
        )
        .expect("start studio server");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // Security & validation guards on `/api/run/start` and `/api/run/checkpoint`.
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/run/start",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "batch.yaml", "data_path": "../escape.csv" }).to_string()),
        );
        assert_eq!(st, 403);
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/run/start",
            &[("Authorization", &auth)],
            Some(&json!({ "path": "batch.yaml", "resume": true }).to_string()),
        );
        assert_eq!(st, 400);
        let (st, _, _) = send_http(
            addr,
            "GET",
            "/api/run/checkpoint?path=..%2Fescape.jsonl",
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(st, 403);

        // Connect authenticated WebSocket to observe live `run.progress` & `run.finished` events.
        let mut ws_req = server.ws_url().into_client_request().expect("build ws req");
        ws_req
            .headers_mut()
            .insert("Origin", format!("http://{addr}").parse().expect("origin"));
        let (mut ws, _) = tungstenite::connect(ws_req).expect("connect studio ws");
        ws.send(Message::Text(
            json!({ "type": "auth", "token": server.token() })
                .to_string()
                .into(),
        ))
        .expect("send ws auth");
        let ready = ws.read().expect("read ws ready");
        assert!(ready.to_text().unwrap_or("").contains("\"ready\""));

        // 1. First batch run: u1 & u3 pass, u2 fails (500).
        let start_req = json!({
            "path": "batch.yaml",
            "data_path": "users.csv",
            "checkpoint_path": "batch.checkpoint.jsonl",
            "resume": false,
            "row_key": "email",
            "export_vars": ["receipt_id"],
            "jobs": 1,
            "retries": 0
        })
        .to_string();
        let (st, _, body) = send_http(
            addr,
            "POST",
            "/api/run/start",
            &[("Authorization", &auth)],
            Some(&start_req),
        );
        assert_eq!(st, 200, "first batch start failed: {body}");
        let start_val: Value = serde_json::from_str(&body).expect("parse start");
        assert_eq!(start_val["total_rows"], 3);
        assert_eq!(start_val["scheduled_rows"], 3);
        let run1_id = start_val["run_id"]
            .as_u64()
            .expect("POST /api/run/start must return numeric run_id");
        assert!(run1_id >= 1);

        let mut saw_progress = false;
        let mut finished_msg: Option<Value> = None;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let msg = ws.read().expect("read ws event");
            let txt = msg.to_text().unwrap_or("");
            assert!(
                !txt.contains("alice_pii_secret")
                    && !txt.contains("bob_pii_secret")
                    && !txt.contains("pw_secret_"),
                "PII secret leaked in WS frame: {txt}"
            );
            let parsed: Value = serde_json::from_str(txt).expect("parse ws json");
            if parsed["type"] == "run.progress" {
                assert_eq!(parsed["run_id"].as_u64(), Some(run1_id));
                saw_progress = true;
            } else if parsed["type"] == "run.finished" {
                assert_eq!(parsed["run_id"].as_u64(), Some(run1_id));
                finished_msg = Some(parsed);
                break;
            }
        }
        assert!(saw_progress, "expected live run.progress WS frames");
        let fin = finished_msg.expect("expected run.finished WS frame");
        assert_eq!(fin["passed"], 2);
        assert_eq!(fin["failed"], 1);
        assert_eq!(fin["skipped_resumed"], 0);
        assert!(
            fin["latest_trace_dir"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected failure bundle path in run.finished: {fin}"
        );

        // Verify checkpoint file redacts PII and `GET /api/run/checkpoint` summarizes counts accurately.
        let ckpt_disk =
            std::fs::read_to_string(dir.path().join("batch.checkpoint.jsonl")).expect("read ckpt");
        assert!(
            !ckpt_disk.contains("alice_pii_secret")
                && !ckpt_disk.contains("bob_pii_secret")
                && !ckpt_disk.contains("pw_secret_"),
            "PII leaked into checkpoint file:\n{ckpt_disk}"
        );
        let (st, _, ckpt_body) = send_http(
            addr,
            "GET",
            "/api/run/checkpoint?path=batch.checkpoint.jsonl",
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(st, 200, "GET checkpoint failed: {ckpt_body}");
        let ckpt: Value = serde_json::from_str(&ckpt_body).expect("parse checkpoint");
        assert_eq!(ckpt["exists"], true);
        assert_eq!(ckpt["counts"]["total"], 3);
        assert_eq!(ckpt["counts"]["passed"], 2);
        assert_eq!(ckpt["counts"]["failed"], 1);

        // 2. Fix u2 on mock server and trigger one-click `--resume`: skips 2 passed rows, runs only u2!
        fail_u2.store(false, Ordering::SeqCst);
        let resume_req = json!({
            "path": "batch.yaml",
            "data_path": "users.csv",
            "checkpoint_path": "batch.checkpoint.jsonl",
            "resume": true,
            "row_key": "email",
            "export_vars": ["receipt_id"],
            "jobs": 1
        })
        .to_string();
        let (st, _, body) = send_http(
            addr,
            "POST",
            "/api/run/start",
            &[("Authorization", &auth)],
            Some(&resume_req),
        );
        assert_eq!(st, 200, "resume batch start failed: {body}");
        let res_start: Value = serde_json::from_str(&body).expect("parse resume start");
        assert_eq!(res_start["skipped_resumed"], 2);
        assert_eq!(res_start["scheduled_rows"], 1);
        let run2_id = res_start["run_id"]
            .as_u64()
            .expect("resume run must return run_id");
        assert!(run2_id > run1_id);

        let mut resumed_fin: Option<Value> = None;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let msg = ws.read().expect("read ws resume event");
            let parsed: Value =
                serde_json::from_str(msg.to_text().unwrap_or("")).expect("parse ws json");
            if parsed["type"] == "run.finished" {
                assert_eq!(parsed["run_id"].as_u64(), Some(run2_id));
                resumed_fin = Some(parsed);
                break;
            }
        }
        let fin2 = resumed_fin.expect("expected resumed run.finished");
        assert_eq!(fin2["passed"], 1);
        assert_eq!(fin2["failed"], 0);
        assert_eq!(fin2["skipped_resumed"], 2);

        let (st, _, ckpt_body2) = send_http(
            addr,
            "GET",
            "/api/run/checkpoint?path=batch.checkpoint.jsonl",
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(st, 200);
        let ckpt2: Value = serde_json::from_str(&ckpt_body2).expect("parse ckpt2");
        assert_eq!(ckpt2["counts"]["total"], 3);
        assert_eq!(ckpt2["counts"]["passed"], 3);
        assert_eq!(ckpt2["counts"]["failed"], 0);

        // 3. Resuming again when all rows already passed completes immediately with 0 scheduled rows.
        let (st, _, body3) = send_http(
            addr,
            "POST",
            "/api/run/start",
            &[("Authorization", &auth)],
            Some(&resume_req),
        );
        assert_eq!(st, 200);
        let fin3: Value = serde_json::from_str(&body3).expect("parse already-done resume");
        assert_eq!(fin3["status"], "completed");
        assert_eq!(fin3["skipped_resumed"], 3);
        assert_eq!(fin3["scheduled_rows"], 0);
        assert!(fin3["run_id"].as_u64().is_some_and(|id| id > run2_id));

        let _ = ws.close(None);
        server.shutdown();
        stop_api.store(true, Ordering::SeqCst);
        let _ = api_thread.join();
    }

    #[cfg(feature = "http")]
    #[test]
    fn studio_batch_run_supports_cooperative_stop_without_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow mock server");
        let api_port = listener.local_addr().expect("slow addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop_api = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_api);
        let api_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf);
                        thread::sleep(Duration::from_millis(220));
                        let body = r#"{"ok":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TempDir::new("studio-batch-stop");
        let flow_yaml = format!(
            r##"name: Slow Batch
vars:
  id: ""
steps:
  - http.request:
      method: GET
      url: "http://127.0.0.1:{api_port}/slow/${{id}}"
    expect:
      - path: $.status
        equals: 200
"##
        );
        let csv = "id\n1\n2\n3\n4\n5\n6\n";
        std::fs::write(dir.path().join("slow.yaml"), &flow_yaml).expect("write slow yaml");
        std::fs::write(dir.path().join("rows.csv"), csv).expect("write rows csv");

        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some("slow.yaml".into()),
                port: 0,
                ..StudioConfig::default()
            },
            full_registry(),
        )
        .expect("start studio server");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // Stopping when idle returns 409 Conflict.
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/run/stop",
            &[("Authorization", &auth)],
            Some("{}"),
        );
        assert_eq!(st, 409);

        let mut ws_req = server.ws_url().into_client_request().expect("build ws req");
        ws_req
            .headers_mut()
            .insert("Origin", format!("http://{addr}").parse().expect("origin"));
        let (mut ws, _) = tungstenite::connect(ws_req).expect("connect ws");
        ws.send(Message::Text(
            json!({ "type": "auth", "token": server.token() })
                .to_string()
                .into(),
        ))
        .expect("auth ws");
        let _ = ws.read().expect("ready");

        let (st, _, body) = send_http(
            addr,
            "POST",
            "/api/run/start",
            &[("Authorization", &auth)],
            Some(
                &json!({
                    "path": "slow.yaml",
                    "data_path": "rows.csv",
                    "checkpoint_path": "slow.checkpoint.jsonl",
                    "jobs": 1
                })
                .to_string(),
            ),
        );
        assert_eq!(st, 200, "slow batch start failed: {body}");

        // Wait for first case to start, verify N1 (busy 409 leaves no checkpoint file), then stop!
        let mut stopped_sent = false;
        let mut fin_msg: Option<Value> = None;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let msg = ws.read().expect("read ws");
            let parsed: Value =
                serde_json::from_str(msg.to_text().unwrap_or("")).expect("parse ws");
            if !stopped_sent && parsed["type"] == "run.progress" {
                let (busy_st, _, _) = send_http(
                    addr,
                    "POST",
                    "/api/run/start",
                    &[("Authorization", &auth)],
                    Some(
                        &json!({
                            "path": "slow.yaml",
                            "data_path": "rows.csv",
                            "checkpoint_path": "busy_rejected.checkpoint.jsonl",
                            "jobs": 1
                        })
                        .to_string(),
                    ),
                );
                assert_eq!(busy_st, 409, "concurrent batch run must return 409");
                assert!(
                    !dir.path().join("busy_rejected.checkpoint.jsonl").exists(),
                    "409 rejected batch start must not create checkpoint file on disk"
                );

                let (st, _, _) = send_http(
                    addr,
                    "POST",
                    "/api/run/stop",
                    &[("Authorization", &auth)],
                    Some("{}"),
                );
                assert_eq!(st, 200);
                stopped_sent = true;
            } else if parsed["type"] == "run.finished" {
                fin_msg = Some(parsed);
                break;
            }
        }
        assert!(stopped_sent, "expected to send /api/run/stop during run");
        let fin = fin_msg.expect("expected run.finished after cooperative stop");
        assert_eq!(fin["interrupted"], true);
        assert!(
            fin["completed"].as_u64().unwrap_or(99) < 6,
            "expected cooperative stop before all 6 rows finished: {fin}"
        );

        let (st, _, state_body) =
            send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
        assert_eq!(st, 200);
        let st_json: Value = serde_json::from_str(&state_body).expect("parse state");
        assert_eq!(st_json["status"], "idle");

        let _ = ws.close(None);
        server.shutdown();
        stop_api.store(true, Ordering::SeqCst);
        let _ = api_thread.join();
    }

    #[cfg(feature = "http")]
    #[test]
    fn studio_fast_batch_run_ui_never_wedges_and_preserves_results() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fast mock server");
        let api_port = listener.local_addr().expect("fast addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop_api = Arc::new(AtomicBool::new(false));
        let api_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop_api);
        let hits_bg = Arc::clone(&api_hits);
        let api_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf);
                        let body = r#"{"ok":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TempDir::new("studio-fast-batch-ui");
        let flow_yaml = format!(
            r##"name: Fast Row
vars:
  id: ""
steps:
  - http.request:
      method: GET
      url: "http://127.0.0.1:{api_port}/fast/${{id}}"
    expect:
      - path: $.status
        equals: 200
"##
        );
        std::fs::write(dir.path().join("fast.yaml"), &flow_yaml).expect("write fast yaml");
        std::fs::write(dir.path().join("one.csv"), "id\n1\n").expect("write one csv");

        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some("fast.yaml".into()),
                port: 0,
                ..StudioConfig::default()
            },
            full_registry(),
        )
        .expect("start studio server");
        let ui_url = server.ui_url();

        // Run real Studio UI in headless Chrome: execute a fast 1-row batch run TWICE back-to-back
        // and verify status returns to "就绪" with preserved row results (F1 regression guard).
        let smoke_yaml = format!(
            r##"name: Studio Fast Batch UI Regression
steps:
  - browser.open:
      url: "{ui_url}"
      headless: true
  - browser.read:
      css: "#capBadge"
    retry:
      timeout_ms: 8000
      interval_ms: 150
      until:
        - path: $.text
          contains: "浏览器录制：已就绪"
  - browser.click:
      css: "#stepsNav button[data-tab='run']"
  - browser.type:
      css: "#runDataPath"
      value: "one.csv"
  - browser.click:
      css: "#startBatchBtn"
  - browser.read:
      css: "#runRowsTableWrap"
    retry:
      timeout_ms: 8000
      interval_ms: 150
      until:
        - path: $.text
          contains: "Fast Row"
  - browser.read:
      css: "#statusText"
    retry:
      timeout_ms: 4000
      interval_ms: 100
      until:
        - path: $.text
          equals: "就绪"
  - browser.click:
      css: "#startBatchBtn"
  - browser.read:
      css: "#runActiveLabel"
    retry:
      timeout_ms: 8000
      interval_ms: 150
      until:
        - path: $.text
          contains: "已完成"
  - browser.read:
      css: "#statusText"
    expect:
      - path: $.text
        equals: "就绪"
  - browser.read:
      css: "#runRowsTableWrap"
    expect:
      - path: $.text
        contains: "Fast Row"
"##
        );
        let parsed = case::parse(&smoke_yaml).expect("parse fast batch ui smoke");
        let loaded = LoadedCase::new(dir.path().join("fast-batch-ui.yaml"), parsed);
        let reg = full_registry();
        let bus = EventBus::new();
        let filters = Filters::default();
        let mut secrets = Secrets::new();
        let outcome = runner::run(
            std::slice::from_ref(&loaded),
            &reg,
            &bus,
            None,
            &filters,
            &mut secrets,
            1,
        );

        server.shutdown();
        stop_api.store(true, Ordering::SeqCst);
        let _ = api_thread.join();

        match outcome {
            RunOutcome::Completed(report) => {
                let summary = report.summary();
                if summary.cases_passed == 0 {
                    let debug_report = format!("{report:#?}");
                    let chrome_missing = (debug_report.contains("Chrome")
                        || debug_report.contains("Chromium")
                        || debug_report.contains("could not find a browser"))
                        && std::env::var("DA_TEST_BROWSER").as_deref() != Ok("1");
                    if !chrome_missing {
                        panic!("studio fast batch UI regression failed:\n{debug_report}");
                    }
                } else {
                    assert!(
                        api_hits.load(Ordering::SeqCst) >= 2,
                        "expected two back-to-back batch runs to execute without wedging UI"
                    );
                }
            }
            other => panic!("unexpected studio fast batch UI outcome: {other:?}"),
        }
    }

    #[test]
    fn studio_desktop_windows_discovery_and_desktop_record_mode_guards() {
        let dir = TempDir::new("studio-desktop-ch3");
        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some("flow.yaml".into()),
                port: 0,
                ..StudioConfig::default()
            },
            full_registry(),
        )
        .expect("start studio server");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // 1. Auth & Origin guard on `GET /api/desktop/windows`.
        let (st, _, _) = send_http(addr, "GET", "/api/desktop/windows", &[], None);
        assert_eq!(st, 401);
        let (st, _, _) = send_http(
            addr,
            "GET",
            "/api/desktop/windows",
            &[("Authorization", &auth), ("Origin", "https://evil.example")],
            None,
        );
        assert_eq!(st, 403);

        // 2. Authorized `GET /api/desktop/windows` matches `GET /api/state` capability.
        let (st, _, body) = send_http(
            addr,
            "GET",
            "/api/desktop/windows",
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(st, 200, "GET /api/desktop/windows failed: {body}");
        let win_resp: Value = serde_json::from_str(&body).expect("parse windows response");
        assert_eq!(win_resp["ok"], true);
        let expected_available = cfg!(all(windows, feature = "desktop"));
        assert_eq!(win_resp["available"], expected_available);
        assert!(win_resp["windows"].is_array());

        let (st, _, state_body) =
            send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
        assert_eq!(st, 200);
        let state_json: Value = serde_json::from_str(&state_body).expect("parse state");
        assert_eq!(
            state_json["capabilities"]["desktop_live"],
            expected_available
        );

        // 3. Unknown recording mode rejected with `400 Bad Request`.
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/record/start",
            &[("Authorization", &auth)],
            Some(&json!({ "mode": "unknown_mode" }).to_string()),
        );
        assert_eq!(st, 400);

        // Browser mode also rejects directory `out_path` (`"."`) with `400 Bad Request`.
        let (st, _, _) = send_http(
            addr,
            "POST",
            "/api/record/start",
            &[("Authorization", &auth)],
            Some(
                &json!({
                    "mode": "browser",
                    "contexts": [{ "name": "main", "mode": "url", "url": "http://127.0.0.1:8080/" }],
                    "out_path": "."
                })
                .to_string(),
            ),
        );
        assert_eq!(st, 400);

        // 4. Desktop mode route checks.
        #[cfg(not(all(windows, feature = "desktop")))]
        {
            let (st, _, err_body) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(&json!({ "mode": "desktop", "out_path": "desk.yaml" }).to_string()),
            );
            assert_eq!(
                st, 400,
                "expected 400 when desktop_live unavailable: {err_body}"
            );
        }

        #[cfg(all(windows, feature = "desktop"))]
        {
            // Selected scope without target windows rejected (`400`).
            let (st, _, _) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "desktop",
                        "desktop_scope": "selected",
                        "desktop_windows": [],
                        "out_path": "desk.yaml"
                    })
                    .to_string(),
                ),
            );
            assert_eq!(st, 400);

            // Workspace traversal on `out_path` rejected (`403`).
            let (st, _, _) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "desktop",
                        "desktop_scope": "all",
                        "out_path": "../escape.yaml"
                    })
                    .to_string(),
                ),
            );
            assert_eq!(st, 403);

            // Workspace root `"."` and existing directory `out_path` rejected (`400`)
            // BEFORE spawning the recorder thread so `<parent>/assets` can never escape.
            let subdir = dir.path().join("subdir");
            std::fs::create_dir_all(&subdir).expect("create subdir");
            let parent_assets = dir
                .path()
                .parent()
                .map(|p| p.join("assets"))
                .expect("tempdir parent");
            let parent_assets_existed = parent_assets.exists();
            for bad_out in [".", "./", "subdir"] {
                let (st, _, body) = send_http(
                    addr,
                    "POST",
                    "/api/record/start",
                    &[("Authorization", &auth)],
                    Some(
                        &json!({
                            "mode": "desktop",
                            "desktop_scope": "all",
                            "out_path": bad_out
                        })
                        .to_string(),
                    ),
                );
                assert_eq!(
                    st, 400,
                    "expected 400 for desktop out_path `{bad_out}`: {body}"
                );
            }
            if !parent_assets_existed {
                assert!(
                    !parent_assets.exists(),
                    "rejected `out_path: \".\"` must never create assets outside workspace"
                );
            }
            let (st, _, sb) =
                send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
            assert_eq!(st, 200);
            let sj: Value = serde_json::from_str(&sb).expect("parse state");
            assert_eq!(
                sj["status"], "idle",
                "rejected out_path must not spawn recorder"
            );

            // Symlink/junction at `<workspace>/assets` pointing outside workspace rejected (`403`).
            let outside_dir = TempDir::new("studio-desktop-outside-assets");
            let ws_assets_link = dir.path().join("assets");
            let created_link =
                std::os::windows::fs::symlink_dir(outside_dir.path(), &ws_assets_link).is_ok()
                    || std::process::Command::new("cmd")
                        .args([
                            "/C",
                            "mklink",
                            "/J",
                            &ws_assets_link.to_string_lossy(),
                            &outside_dir.path().to_string_lossy(),
                        ])
                        .output()
                        .is_ok_and(|o| o.status.success());
            assert!(
                created_link,
                "Windows NTFS junction creation should succeed for sandbox escape test"
            );
            let (st, _, link_body) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "desktop",
                        "desktop_scope": "all",
                        "out_path": "desk.yaml"
                    })
                    .to_string(),
                ),
            );
            // Always clean up junction before asserting so TempDir teardown stays safe.
            let _ = std::fs::remove_dir(&ws_assets_link);
            assert_eq!(
                st, 403,
                "symlinked/junctioned out-of-workspace assets dir must be rejected with 403: {link_body}"
            );

            // Short-timeout desktop recording starts cleanly and returns to `idle` without hanging.
            let (st, _, start_body) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "desktop",
                        "desktop_scope": "all",
                        "out_path": "desk.yaml",
                        "timeout_ms": 120
                    })
                    .to_string(),
                ),
            );
            assert_eq!(
                st, 200,
                "POST /api/record/start desktop failed: {start_body}"
            );

            let deadline = Instant::now() + Duration::from_secs(6);
            let mut returned_idle = false;
            while Instant::now() < deadline {
                let (st2, _, sb) =
                    send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
                assert_eq!(st2, 200);
                let sj: Value = serde_json::from_str(&sb).expect("parse state poll");
                if sj["status"] == "idle" {
                    returned_idle = true;
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            assert!(
                returned_idle,
                "studio desktop recorder must return cleanly to idle after timeout"
            );
        }

        server.shutdown();
    }

    #[test]
    fn studio_mixed_recording_mode_validates_capabilities_contexts_scope_and_sandbox() {
        let dir = TempDir::new("studio-mixed-mode");
        let mut server = StudioServer::start(
            StudioConfig {
                workspace: dir.path().to_path_buf(),
                initial_file: Some("mixed.yaml".into()),
                port: 0,
                model_hook: None,
                model: None,
            },
            full_registry(),
        )
        .expect("start studio server");
        let addr = server.addr();
        let auth = format!("Bearer {}", server.token());

        // 1. UI HTML includes the mixed-recording toggle and `/api/state` exposes `mixed_live`.
        let (st_html, _, html) = send_http(addr, "GET", "/", &[], None);
        assert_eq!(st_html, 200);
        assert!(html.contains("recModeMixedBtn"));

        let (st, _, state_body) =
            send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
        assert_eq!(st, 200);
        let state_json: Value = serde_json::from_str(&state_body).expect("parse state");
        let expected_mixed = cfg!(all(windows, feature = "browser", feature = "desktop"));
        assert_eq!(state_json["capabilities"]["mixed_live"], expected_mixed);

        #[cfg(not(all(windows, feature = "browser", feature = "desktop")))]
        {
            let (st, _, err_body) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "mixed",
                        "contexts": [{ "name": "reg", "mode": "incognito", "url": "http://127.0.0.1:8080/" }],
                        "out_path": "mixed.yaml"
                    })
                    .to_string(),
                ),
            );
            assert_eq!(
                st, 400,
                "expected 400 when mixed_live unavailable: {err_body}"
            );
        }

        #[cfg(all(windows, feature = "browser", feature = "desktop"))]
        {
            let valid_ctx =
                json!([{ "name": "reg", "mode": "incognito", "url": "http://127.0.0.1:8080/" }]);

            // Empty browser contexts rejected (`400`).
            let (st, _, _) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({ "mode": "mixed", "contexts": [], "out_path": "mixed.yaml" })
                        .to_string(),
                ),
            );
            assert_eq!(st, 400);

            // Selected desktop scope without windows rejected (`400`).
            let (st, _, _) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "mixed",
                        "contexts": valid_ctx,
                        "desktop_scope": "selected",
                        "desktop_windows": [],
                        "out_path": "mixed.yaml"
                    })
                    .to_string(),
                ),
            );
            assert_eq!(st, 400);

            // Workspace traversal on `out_path` rejected (`403`).
            let (st, _, _) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "mixed",
                        "contexts": valid_ctx,
                        "out_path": "../escape.yaml"
                    })
                    .to_string(),
                ),
            );
            assert_eq!(st, 403);

            // Workspace root `"."` and directory `out_path` / `capture_network` rejected (`400`).
            let subdir = dir.path().join("subdir");
            std::fs::create_dir_all(&subdir).expect("create subdir");
            for bad_out in [".", "subdir"] {
                let (st, _, body) = send_http(
                    addr,
                    "POST",
                    "/api/record/start",
                    &[("Authorization", &auth)],
                    Some(
                        &json!({
                            "mode": "mixed",
                            "contexts": valid_ctx,
                            "out_path": bad_out
                        })
                        .to_string(),
                    ),
                );
                assert_eq!(st, 400, "bad_out={bad_out}: {body}");
            }
            let (st, _, _) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "mixed",
                        "contexts": valid_ctx,
                        "out_path": "mixed.yaml",
                        "capture_network": "."
                    })
                    .to_string(),
                ),
            );
            assert_eq!(st, 400);

            // Out-of-workspace NTFS junction at `<workspace>/assets` rejected (`403`) before spawn.
            let outside_dir = TempDir::new("studio-mixed-outside-assets");
            let ws_assets_link = dir.path().join("assets");
            let created_link =
                std::os::windows::fs::symlink_dir(outside_dir.path(), &ws_assets_link).is_ok()
                    || std::process::Command::new("cmd")
                        .args([
                            "/C",
                            "mklink",
                            "/J",
                            &ws_assets_link.to_string_lossy(),
                            &outside_dir.path().to_string_lossy(),
                        ])
                        .output()
                        .is_ok_and(|o| o.status.success());
            assert!(created_link, "junction creation should succeed");
            let (st, _, link_body) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "mixed",
                        "contexts": valid_ctx,
                        "out_path": "mixed.yaml"
                    })
                    .to_string(),
                ),
            );
            let _ = std::fs::remove_dir(&ws_assets_link);
            assert_eq!(
                st, 403,
                "mixed mode must reject out-of-workspace assets junction with 403: {link_body}"
            );

            // Verify Studio remained `idle` across all rejected starts.
            let (st, _, sb) =
                send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
            assert_eq!(st, 200);
            let sj: Value = serde_json::from_str(&sb).expect("parse state");
            assert_eq!(sj["status"], "idle");

            // Live short-timeout `mode: "mixed"` launch against a loopback page:
            // verifies real headless Chrome launch -> managed PID exclusion barrier ->
            // Windows desktop collector startup -> cooperative timeout teardown -> YAML write -> `idle`.
            let page_listener = TcpListener::bind("127.0.0.1:0").expect("bind mixed loopback page");
            let page_addr = page_listener.local_addr().expect("page addr");
            page_listener.set_nonblocking(true).expect("nonblocking");
            let stop_page = Arc::new(AtomicBool::new(false));
            let stop_page_bg = Arc::clone(&stop_page);
            let page_thread = thread::spawn(move || {
                while !stop_page_bg.load(Ordering::SeqCst) {
                    match page_listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 1024];
                            let _ = stream.read(&mut buf);
                            let html = "<!doctype html><html><head><title>MixedTest</title></head><body><h1>Mixed</h1></body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                                html.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                            let _ = stream.shutdown(Shutdown::Write);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });

            let (st, _, start_body) = send_http(
                addr,
                "POST",
                "/api/record/start",
                &[("Authorization", &auth)],
                Some(
                    &json!({
                        "mode": "mixed",
                        "contexts": [{ "name": "reg", "mode": "url", "url": format!("http://{page_addr}/") }],
                        "desktop_scope": "all",
                        "headless": true,
                        "show_hud": false,
                        "out_path": "live-mixed.yaml",
                        "timeout_ms": 600
                    })
                    .to_string(),
                ),
            );
            assert_eq!(st, 200, "POST /api/record/start mixed failed: {start_body}");

            let deadline = Instant::now() + Duration::from_secs(20);
            let mut returned_idle = false;
            while Instant::now() < deadline {
                let (st2, _, sb2) =
                    send_http(addr, "GET", "/api/state", &[("Authorization", &auth)], None);
                assert_eq!(st2, 200);
                let sj2: Value = serde_json::from_str(&sb2).expect("parse mixed state poll");
                if sj2["status"] == "idle" {
                    assert!(
                        sj2["last_error"].is_null(),
                        "unexpected mixed recording error: {sj2}"
                    );
                    returned_idle = true;
                    break;
                }
                thread::sleep(Duration::from_millis(80));
            }
            stop_page.store(true, Ordering::SeqCst);
            let _ = page_thread.join();
            assert!(
                returned_idle,
                "studio mixed recorder must return cleanly to idle after timeout"
            );
            let live_yaml = std::fs::read_to_string(dir.path().join("live-mixed.yaml"))
                .expect("read synthesized live-mixed.yaml");
            assert!(
                live_yaml.contains("browser.open:")
                    && live_yaml.contains(&format!("http://{page_addr}/")),
                "expected browser.open in live-mixed.yaml:\n{live_yaml}"
            );
        }

        server.shutdown();
    }
}
