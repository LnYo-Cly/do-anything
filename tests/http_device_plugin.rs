//! End-to-end offline tests for the reference HTTP physical screen & device
//! `--plugin` (`da-plugin-http-device`).
//!
//! Runs the real `da` binary with the compiled `da-plugin-http-device` binary
//! against an in-process loopback `TcpListener` mock HTTP bridge (zero external
//! network calls or hardware).

#![cfg(feature = "plugin")]

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use support::TempDir;

/// Valid 1x1 RGBA PNG (67 bytes) so `da report` and `session/capture` parse IHDR cleanly.
const PNG_1X1: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn device_plugin() -> &'static str {
    env!("CARGO_BIN_EXE_da-plugin-http-device")
}

fn run_da(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(dir)
        .args(args)
        .env_remove("DA_DEVICE_URL")
        .env_remove("DA_DEVICE_TOKEN")
        .env_remove("DA_DEVICE_TIMEOUT_MS");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute `da` binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout must be JSON ({e})\nstdout: {}\nstderr: {}",
            stdout(output),
            stderr(output)
        )
    })
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test path must be UTF-8")
}

fn write_executable_script(dir: &TempDir, name: &str, unix: &str, windows: &str) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = windows;
        let path = dir.write(name, &format!("#!/bin/sh\n{unix}"));
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path_str(&path).to_string()
    }
    #[cfg(windows)]
    {
        let _ = unix;
        let path = dir.write(&format!("{name}.cmd"), &windows.replace('\n', "\r\n"));
        path_str(&path).to_string()
    }
}

#[derive(Clone, Default)]
struct MockConfig {
    expected_token: Option<String>,
    fail_health_first_n: usize,
    screenshot_as_json: bool,
    force_status_500: bool,
    delay_ms: u64,
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    auth: Option<String>,
    body: String,
}

struct MockDeviceServer {
    url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    screenshot_as_json: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockDeviceServer {
    fn start(cfg: MockConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback device mock");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");

        let requests = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
        let screenshot_as_json = Arc::new(AtomicBool::new(cfg.screenshot_as_json));
        let stop = Arc::new(AtomicBool::new(false));
        let health_calls = Arc::new(AtomicUsize::new(0));

        let reqs_bg = Arc::clone(&requests);
        let json_mode_bg = Arc::clone(&screenshot_as_json);
        let stop_bg = Arc::clone(&stop);
        let health_bg = Arc::clone(&health_calls);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        handle_connection(&mut stream, &cfg, &reqs_bg, &json_mode_bg, &health_bg);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://{addr}"),
            requests,
            screenshot_as_json,
            stop,
            handle: Some(handle),
        }
    }

    fn set_screenshot_json(&self, enabled: bool) {
        self.screenshot_as_json.store(enabled, Ordering::Relaxed);
    }

    fn take_requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Drop for MockDeviceServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    stream: &mut std::net::TcpStream,
    cfg: &MockConfig,
    requests: &Arc<Mutex<Vec<RecordedRequest>>>,
    screenshot_as_json: &Arc<AtomicBool>,
    health_calls: &Arc<AtomicUsize>,
) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut content_length = 0usize;
    let mut auth = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap_or(0);
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            }
        }
    }

    let mut body_buf = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body_buf);
    }
    let body = String::from_utf8_lossy(&body_buf).into_owned();

    if let Ok(mut list) = requests.lock() {
        list.push(RecordedRequest {
            method: method.clone(),
            path: path.clone(),
            auth: auth.clone(),
            body,
        });
    }

    if cfg.delay_ms > 0 {
        thread::sleep(Duration::from_millis(cfg.delay_ms));
    }

    if let Some(expected) = &cfg.expected_token {
        let wanted = format!("Bearer {expected}");
        if auth.as_deref() != Some(wanted.as_str()) {
            write_http_json(stream, "401 Unauthorized", &json!({"error": "bad token"}));
            return;
        }
    }

    if cfg.force_status_500 {
        write_http_json(
            stream,
            "500 Internal Server Error",
            &json!({"error": "hardware bridge fault"}),
        );
        return;
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/health") => {
            let count = health_calls.fetch_add(1, Ordering::Relaxed);
            if count < cfg.fail_health_first_n {
                write_http_json(
                    stream,
                    "503 Service Unavailable",
                    &json!({"ok": false, "booting": true}),
                );
            } else {
                write_http_json(
                    stream,
                    "200 OK",
                    &json!({"ok": true, "name": "embedded-panel", "width": 800, "height": 480}),
                );
            }
        }
        ("GET", "/screenshot") => {
            if screenshot_as_json.load(Ordering::Relaxed) {
                write_http_json(
                    stream,
                    "200 OK",
                    &json!({"png_base64": format!("data:image/png;base64,{PNG_1X1_B64}")}),
                );
            } else {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    PNG_1X1.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(PNG_1X1);
            }
        }
        ("POST", "/tap") | ("POST", "/swipe") | ("POST", "/input_text") | ("POST", "/key") => {
            write_http_json(stream, "200 OK", &json!({"ok": true}));
        }
        _ => {
            write_http_json(stream, "404 Not Found", &json!({"error": "not found"}));
        }
    }
}

fn write_http_json(stream: &mut std::net::TcpStream, status: &str, body: &Value) {
    let payload = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

#[test]
fn http_device_schema_and_lint_validate_contract() {
    let work = TempDir::new("http-device-schema");

    let schema_out = run_da(
        work.path(),
        &["--output", "json", "schema", "--plugin", device_plugin()],
        &[],
    );
    assert_eq!(
        schema_out.status.code(),
        Some(0),
        "schema failed:\n{}",
        stderr(&schema_out)
    );
    let schema = json_stdout(&schema_out);
    for step in [
        "device.health",
        "device.screenshot",
        "device.tap",
        "device.swipe",
        "device.input_text",
        "device.key",
        "device.wait",
    ] {
        assert!(
            schema["$defs"].get(step).is_some(),
            "schema missing `{step}`"
        );
    }

    let bad_case = work.write(
        "bad.yaml",
        r#"name: Invalid device steps
steps:
  - device.health:
      url: "https://example.invalid"
  - device.wait:
      ms: 100
      health: true
  - device.wait:
      poll_ms: 100
  - device.tap:
      x: 10
"#,
    );
    let lint_out = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "lint",
            "--plugin",
            device_plugin(),
            path_str(&bad_case),
        ],
        &[],
    );
    assert_eq!(lint_out.status.code(), Some(3));
    let lint_json = json_stdout(&lint_out);
    let errors = lint_json["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 4, "expected 4 validation errors: {lint_json}");
}

#[test]
fn http_device_run_auth_redaction_and_report_e2e() {
    let secret = "super-secret-device-token-9942";
    let secret_input = "pin-884129-private";
    let server = MockDeviceServer::start(MockConfig {
        expected_token: Some(secret.to_string()),
        fail_health_first_n: 2,
        screenshot_as_json: false,
        force_status_500: false,
        delay_ms: 0,
    });

    let work = TempDir::new("http-device-e2e");
    let case = work.write(
        "device-flow.yaml",
        &format!(
            r#"name: Physical screen HTTP bridge flow
steps:
  - device.wait:
      url: "{url}"
      token: "${{env:MY_DEVICE_SECRET}}"
      health: true
      poll_ms: 50
      timeout_ms: 5000
    expect:
      - path: $.ok
        equals: true
      - path: $.attempts
        gte: 3
  - device.health: {{}}
    expect:
      - path: $.health.name
        equals: embedded-panel
      - path: $.viewport.width
        equals: 800
  - device.screenshot:
      path: shots/raw.png
    expect:
      - path: $.bytes
        equals: 67
      - path: $.width
        equals: 1
  - device.tap:
      x: 320
      y: 240
      duration_ms: 80
    expect:
      - path: $.x
        equals: 320
  - device.swipe:
      from_x: 100
      from_y: 400
      to_x: 100
      to_y: 80
      duration_ms: 250
    expect:
      - path: $.to.y
        equals: 80
  - device.input_text:
      text: "{secret_input}"
    expect:
      - path: $.characters
        equals: 18
  - device.key:
      key: Enter
    expect:
      - path: $.key
        equals: Enter
  - device.wait:
      ms: 15
    expect:
      - path: $.waited_ms
        gte: 1
"#,
            url = server.url,
        ),
    );

    let record_dir = work.path().join("evidence");
    let report_html = work.path().join("report.html");
    let run_out = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            device_plugin(),
            "--record",
            path_str(&record_dir),
            "--trace-steps",
            path_str(&case),
        ],
        &[("MY_DEVICE_SECRET", secret)],
    );
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "device run failed:\nstdout: {}\nstderr: {}",
        stdout(&run_out),
        stderr(&run_out)
    );

    let raw_out = stdout(&run_out);
    assert!(
        !raw_out.contains(secret),
        "Bearer token must never appear in stdout: {raw_out}"
    );
    let parsed_run = json_stdout(&run_out);
    let input_step = parsed_run["cases"][0]["steps"]
        .as_array()
        .expect("steps array")
        .iter()
        .find(|s| s["name"] == "device.input_text")
        .expect("device.input_text step");
    assert!(
        !input_step["result"].to_string().contains(secret_input),
        "typed text must never be echoed in step result: {input_step}"
    );
    assert_eq!(input_step["result"]["characters"], json!(18));
    assert!(work.path().join("shots").join("raw.png").is_file());

    // Verify JSON base64 screenshot mode as well.
    server.set_screenshot_json(true);
    let json_shot_case = work.write(
        "json-shot.yaml",
        &format!(
            r#"name: JSON base64 screenshot
steps:
  - device.screenshot:
      url: "{url}"
      path: shots/from-json.png
    expect:
      - path: $.bytes
        equals: 67
"#,
            url = server.url,
        ),
    );
    let json_shot_out = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            device_plugin(),
            "--no-bundle",
            path_str(&json_shot_case),
        ],
        &[("DA_DEVICE_TOKEN", secret)],
    );
    assert_eq!(
        json_shot_out.status.code(),
        Some(0),
        "JSON screenshot run failed:\n{}\n{}",
        stdout(&json_shot_out),
        stderr(&json_shot_out)
    );
    assert_eq!(
        std::fs::read(work.path().join("shots").join("from-json.png")).expect("read png"),
        PNG_1X1
    );

    // Render offline HTML report and confirm screenshots + target_bounds + redaction.
    let rep_out = run_da(
        work.path(),
        &[
            "report",
            path_str(&record_dir),
            "-o",
            path_str(&report_html),
        ],
        &[],
    );
    assert_eq!(
        rep_out.status.code(),
        Some(0),
        "report failed: {}",
        stderr(&rep_out)
    );
    let html = std::fs::read_to_string(&report_html).expect("read report.html");
    assert!(
        html.contains("data:image/png;base64,"),
        "report must embed device screenshots"
    );
    assert!(
        html.contains("320"),
        "report must include tap target_bounds"
    );
    assert!(
        !html.contains(secret),
        "report must never leak Bearer token"
    );

    let recorded = server.take_requests();
    assert!(
        recorded
            .iter()
            .any(|r| r.method == "POST" && r.path == "/tap" && r.body.contains("320"))
    );
    assert!(
        recorded
            .iter()
            .any(|r| r.method == "POST" && r.path == "/swipe" && r.body.contains("250"))
    );
    assert!(
        recorded.iter().any(|r| r.method == "POST"
            && r.path == "/input_text"
            && r.body.contains(secret_input))
    );
    assert!(
        recorded
            .iter()
            .any(|r| r.method == "POST" && r.path == "/key" && r.body.contains("Enter"))
    );
    assert!(
        recorded
            .iter()
            .all(|r| r.auth.as_deref() == Some(&format!("Bearer {secret}")))
    );
}

#[test]
fn http_device_reports_auth_500_timeout_and_unreachable_errors_cleanly() {
    let work = TempDir::new("http-device-errors");

    // 1. Auth 401 never echoes the wrong token.
    let auth_server = MockDeviceServer::start(MockConfig {
        expected_token: Some("right-token".to_string()),
        ..Default::default()
    });
    let wrong_secret = "wrong-secret-token-7711";
    let case_401 = work.write(
        "auth-401.yaml",
        &format!(
            "name: Bad auth\nsteps:\n  - device.health:\n      url: \"{}\"\n      token: \"${{env:BAD_TOK}}\"\n",
            auth_server.url
        ),
    );
    let out_401 = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            device_plugin(),
            "--no-bundle",
            path_str(&case_401),
        ],
        &[("BAD_TOK", wrong_secret)],
    );
    assert_eq!(out_401.status.code(), Some(1));
    let txt_401 = stdout(&out_401);
    assert!(txt_401.contains("401"), "expected 401 error: {txt_401}");
    assert!(
        !txt_401.contains(wrong_secret),
        "must not leak token: {txt_401}"
    );

    // 2. HTTP 500 error.
    let err_server = MockDeviceServer::start(MockConfig {
        force_status_500: true,
        ..Default::default()
    });
    let case_500 = work.write(
        "err-500.yaml",
        &format!(
            "name: HTTP 500\nsteps:\n  - device.tap:\n      url: \"{}\"\n      x: 5\n      y: 5\n",
            err_server.url
        ),
    );
    let out_500 = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            device_plugin(),
            "--no-bundle",
            path_str(&case_500),
        ],
        &[],
    );
    assert_eq!(out_500.status.code(), Some(1));
    assert!(stdout(&out_500).contains("500"));

    // 3. Read timeout.
    let slow_server = MockDeviceServer::start(MockConfig {
        delay_ms: 800,
        ..Default::default()
    });
    let case_timeout = work.write(
        "timeout.yaml",
        &format!(
            "name: Timeout\nsteps:\n  - device.health:\n      url: \"{}\"\n      timeout_ms: 120\n",
            slow_server.url
        ),
    );
    let out_timeout = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            device_plugin(),
            "--no-bundle",
            path_str(&case_timeout),
        ],
        &[],
    );
    assert_eq!(out_timeout.status.code(), Some(1));
    assert!(
        stdout(&out_timeout)
            .to_ascii_lowercase()
            .contains("timed out"),
        "expected timeout diagnostic: {}",
        stdout(&out_timeout)
    );
}

#[test]
fn http_device_session_capture_locate_click_and_export() {
    let server = MockDeviceServer::start(MockConfig::default());
    let work = TempDir::new("http-device-session");
    let sessions_dir = work.path().join("sessions");

    let hook = write_executable_script(
        &work,
        "mock-locate-hook",
        r#"read -r line
printf '{"jsonrpc":"2.0","id":1,"result":{"found":true,"x":0,"y":0,"model":"mock-vlm","reason":"located target"}}\n'
"#,
        r#"@echo off
set /p line=
echo {"jsonrpc":"2.0","id":1,"result":{"found":true,"x":0,"y":0,"model":"mock-vlm","reason":"located target"}}
"#,
    );

    let env = [
        ("DA_DEVICE_URL", server.url.as_str()),
        ("DA_DEVICE_TOKEN", "session-secret-not-persisted"),
    ];

    let start = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "start",
            "--plugin",
            device_plugin(),
            "--model-hook",
            &hook,
        ],
        &env,
    );
    assert_eq!(start.status.code(), Some(0), "start: {}", stdout(&start));
    let sid = json_stdout(&start)["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let health = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "step",
            &sid,
            "device.health",
            "--with",
            "{}",
        ],
        &env,
    );
    assert_eq!(health.status.code(), Some(0), "health: {}", stdout(&health));

    // Verify persisted session state NEVER stores the Bearer token on disk.
    let state_text = std::fs::read_to_string(sessions_dir.join(&sid).join("state.json"))
        .expect("read state.json");
    assert!(
        !state_text.contains("session-secret-not-persisted"),
        "session state on disk must never store device token: {state_text}"
    );

    let locate = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "locate",
            &sid,
            "--click",
            "--query",
            "the start button",
        ],
        &env,
    );
    assert_eq!(
        locate.status.code(),
        Some(0),
        "locate --click failed:\nstdout: {}\nstderr: {}",
        stdout(&locate),
        stderr(&locate)
    );
    assert!(
        server
            .take_requests()
            .iter()
            .any(|r| r.method == "POST" && r.path == "/tap"),
        "locate --click must dispatch device.tap"
    );

    let exported = work.path().join("device-exported.yaml");
    let exp = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "export",
            &sid,
            "--out",
            path_str(&exported),
            "--name",
            "Device Exported Replay",
        ],
        &env,
    );
    assert_eq!(exp.status.code(), Some(0), "export: {}", stdout(&exp));
    let yaml_text = std::fs::read_to_string(&exported).expect("read exported yaml");
    assert!(yaml_text.contains("device.health:"), "{yaml_text}");
    assert!(yaml_text.contains("device.tap:"), "{yaml_text}");

    let replay = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            device_plugin(),
            "--no-bundle",
            path_str(&exported),
        ],
        &env,
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "exported device YAML must replay deterministically:\n{}\n{}",
        stdout(&replay),
        stderr(&replay)
    );

    let stop = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "stop",
            &sid,
        ],
        &env,
    );
    assert_eq!(stop.status.code(), Some(0), "stop: {}", stdout(&stop));
}
