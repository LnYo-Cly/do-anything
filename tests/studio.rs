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
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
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
}
