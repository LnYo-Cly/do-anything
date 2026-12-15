//! End-to-end offline tests for the reference iOS (WDA) and HarmonyOS (`hdc`)
//! mobile `--plugin` drivers and the visual/replay plugin host extensions.
//!
//! Drives the real `da` binary with the compiled `da-plugin-ios` and
//! `da-plugin-harmony` executables against an in-process loopback mock WDA HTTP
//! server and a fake `hdc` command script (zero external network or hardware).

#![cfg(feature = "plugin")]

use crate::support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Duration;

use crate::support::TempDir;
use serde_json::{Value, json};

/// Valid 1x1 PNG (67 bytes) so `da report` and `session/capture` parse IHDR cleanly.
const PNG_1X1: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn ios_plugin() -> &'static str {
    env!("CARGO_BIN_EXE_da-plugin-ios")
}

fn harmony_plugin() -> &'static str {
    env!("CARGO_BIN_EXE_da-plugin-harmony")
}

fn run_da(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(dir)
        .args(args)
        .env_remove("DA_IOS_WDA_URL")
        .env_remove("DA_HDC")
        .env_remove("DA_HARMONY_TARGET");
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

struct MockWdaServer {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWdaServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback WDA mock");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");

        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let reqs_bg = Arc::clone(&requests);
        let stop_bg = Arc::clone(&stop);

        // Minimal 1x1 PNG with dimensions 390x844 is not needed; PNG_1X1 is a
        // valid 1x1 PNG, and for realistic visual tests we encode a 390x844 IHDR
        // or use PNG_1X1 while `/source` reports 390x844! Actually `locate` checks
        // point inside captured PNG dimensions, so use PNG_1X1? Better: encode a
        // tiny valid 1000x2000 PNG or 400x800 PNG? Keep it tiny: 100x200 solid PNG
        // would need zlib; instead use coordinates inside (0..1, 0..1) OR pre-baked
        // valid 400x800 single-color PNG? Even simpler: WDA `session/capture`
        // returns explicit `width: 390, height: 844` (matching `/source` rects)!
        let png_b64 = support::base64_encode(PNG_1X1);

        let handle = thread::spawn(move || {
            let source_tree = json!({
                "value": {
                    "type": "XCUIElementTypeApplication",
                    "name": "ShopApp",
                    "rect": { "x": 0, "y": 0, "width": 390, "height": 844 },
                    "children": [
                        {
                            "type": "XCUIElementTypeSearchField",
                            "name": "search_input",
                            "label": "Search products",
                            "rect": { "x": 16, "y": 90, "width": 260, "height": 44 },
                            "isEnabled": true
                        },
                        {
                            "type": "XCUIElementTypeButton",
                            "name": "search_btn",
                            "label": "Search",
                            "rect": { "x": 284, "y": 90, "width": 90, "height": 44 },
                            "isEnabled": true
                        },
                        {
                            "type": "XCUIElementTypeButton",
                            "label": "Add to Cart",
                            "rect": { "x": 20, "y": 240, "width": 350, "height": 48 },
                            "isEnabled": true
                        },
                        {
                            "type": "XCUIElementTypeButton",
                            "label": "Add to Cart",
                            "rect": { "x": 20, "y": 340, "width": 350, "height": 48 },
                            "isEnabled": true
                        },
                        {
                            "type": "XCUIElementTypeSecureTextField",
                            "name": "password_field",
                            "label": "Password",
                            "value": "ios-top-secret-pw",
                            "rect": { "x": 20, "y": 460, "width": 350, "height": 44 },
                            "isEnabled": true
                        }
                    ]
                }
            });

            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).is_err() {
                            continue;
                        }
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("").to_string();
                        let path = parts.next().unwrap_or("").to_string();

                        let mut content_len = 0usize;
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0
                                || h == "\r\n"
                                || h == "\n"
                            {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body_buf = vec![0u8; content_len];
                        if content_len > 0 {
                            let _ = reader.read_exact(&mut body_buf);
                        }
                        let body_str = String::from_utf8_lossy(&body_buf).into_owned();
                        reqs_bg
                            .lock()
                            .expect("lock requests")
                            .push(format!("{method} {path} {body_str}").trim().to_string());

                        let resp_json = match (method.as_str(), path.as_str()) {
                            ("GET", "/status") => json!({
                                "value": {
                                    "ready": true,
                                    "os": { "name": "iOS", "version": "18.2" }
                                }
                            }),
                            ("POST", "/session") => json!({
                                "sessionId": "wda-sess-1",
                                "value": { "sessionId": "wda-sess-1" }
                            }),
                            ("GET", "/source?format=json") => source_tree.clone(),
                            ("GET", "/screenshot") => json!({ "value": png_b64 }),
                            _ => json!({ "value": null }),
                        };
                        let payload = resp_json.to_string();
                        let http_resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(http_resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://{addr}"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn logged(&self) -> Vec<String> {
        self.requests.lock().expect("lock requests").clone()
    }
}

impl Drop for MockWdaServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn ios_wda_plugin_supports_schema_lint_run_report_and_session_export() {
    let wda = MockWdaServer::start();
    let work = TempDir::new("mobile-ios-plugin");
    let env = [("DA_IOS_WDA_URL", wda.url.as_str())];

    // 1. Schema exposes the shared mobile contract under `ios.*`.
    let schema_out = run_da(
        work.path(),
        &["--output", "json", "schema", "--plugin", ios_plugin()],
        &env,
    );
    assert_eq!(
        schema_out.status.code(),
        Some(0),
        "schema: {}",
        stderr(&schema_out)
    );
    let schema = json_stdout(&schema_out);
    for step in [
        "ios.devices",
        "ios.launch",
        "ios.stop",
        "ios.dump",
        "ios.tap",
        "ios.tap_on",
        "ios.long_press",
        "ios.input_text",
        "ios.swipe",
        "ios.press",
        "ios.read",
        "ios.wait",
        "ios.screenshot",
    ] {
        assert!(
            schema["$defs"][step].is_object(),
            "missing `{step}` in schema"
        );
    }

    // 2. Static `da lint` refuses `ref:` inside YAML cases.
    let bad_ref = work.write(
        "bad-ref.yaml",
        "name: Static ref forbidden\nsteps:\n  - ios.tap_on:\n      ref: e1\n",
    );
    let bad_lint = run_da(
        work.path(),
        &["lint", "--plugin", ios_plugin(), path_str(&bad_ref)],
        &env,
    );
    assert_ne!(
        bad_lint.status.code(),
        Some(0),
        "static case must reject `ref:`"
    );

    // 3. Full `da run --record --trace-steps` + `da report` renders focus overlays.
    let case = work.write(
        "ios-e2e.yaml",
        r#"name: iOS WDA end-to-end flow
steps:
  - ios.devices: {}
    expect:
      - path: $.ready
        equals: true
      - path: $.os.name
        equals: iOS
  - ios.launch:
      bundle_id: com.example.shop
  - ios.dump:
      text: Add to Cart
      nth: 1
    expect:
      - path: $.target.center.y
        equals: 364
  - ios.tap_on:
      text: Add to Cart
      nth: 1
    expect:
      - path: $.center.y
        equals: 364
  - ios.long_press:
      resource_id: search_btn
      duration_ms: 900
  - ios.input_text:
      text: Headphones
    expect:
      - path: $.characters
        equals: 10
  - ios.swipe:
      from_x: 200
      from_y: 600
      to_x: 200
      to_y: 200
      duration_ms: 300
  - ios.press:
      key: home
  - ios.read:
      resource_id: password_field
    expect:
      - path: $.text
        equals: null
  - ios.wait:
      text: Search
      timeout_ms: 3000
  - ios.screenshot:
      path: shots/ios.png
  - ios.stop:
      bundle_id: com.example.shop
"#,
    );
    let rec_dir = work.path().join("ios-rec");
    let run_out = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            ios_plugin(),
            "--record",
            path_str(&rec_dir),
            "--trace-steps",
            path_str(&case),
        ],
        &env,
    );
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "ios run failed:\nstdout: {}\nstderr: {}",
        stdout(&run_out),
        stderr(&run_out)
    );
    assert!(work.path().join("shots").join("ios.png").is_file());

    let report_html = work.path().join("ios-report.html");
    let rep_out = run_da(
        work.path(),
        &["report", path_str(&rec_dir), "-o", path_str(&report_html)],
        &env,
    );
    assert_eq!(
        rep_out.status.code(),
        Some(0),
        "report failed: {}",
        stderr(&rep_out)
    );
    let html = std::fs::read_to_string(&report_html).expect("read ios report");
    assert!(
        html.contains("data:image/png;base64,"),
        "report must embed WDA step screenshots"
    );
    assert!(
        html.contains("data-focus-x="),
        "report must render focus markers from plugin `target_bounds`"
    );

    // 4. `da session` with visual mock hook: snapshot (password redacted) -> ref tap ->
    //    locate --click -> extract --screenshot -> export -> zero-token replay -> stop (DELETE session).
    let resp_dir = work.path().join("hook-resps");
    std::fs::create_dir_all(&resp_dir).expect("mkdir resp");
    std::fs::write(
        resp_dir.join("1.json"),
        json!({"jsonrpc":"2.0","id":1,"result":{"x":0.5,"y":0.5,"model":"mock-vlm"}}).to_string(),
    )
    .expect("write 1");
    std::fs::write(
        resp_dir.join("2.json"),
        json!({"jsonrpc":"2.0","id":1,"result":{"data":{"product":"Studio Pro","price":149.99},"model":"mock-vlm"}}).to_string(),
    )
    .expect("write 2");
    let counter_file = work.path().join("counter.txt");
    let resp_dir_str = path_str(&resp_dir);
    let counter_str = path_str(&counter_file);
    let hook = write_executable_script(
        &work,
        "mock-hook",
        &format!(
            "cat >/dev/null\nn=0\nif [ -f '{counter_str}' ]; then n=$(cat '{counter_str}'); fi\nn=$((n + 1))\necho $n > '{counter_str}'\ncat '{resp_dir_str}/'\"$n\"'.json'\n"
        ),
        &format!(
            "@echo off\nsetlocal enabledelayedexpansion\nset n=0\nif exist \"{counter_str}\" set /p n=<\"{counter_str}\"\nset /a n=n+1\n>\"{counter_str}\" echo !n!\ntype \"{resp_dir_str}\\!n!.json\"\n"
        ),
    );

    let sessions_dir = work.path().join("sessions");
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
            ios_plugin(),
            "--model-hook",
            &hook,
        ],
        &env,
    );
    assert_eq!(start.status.code(), Some(0), "start: {}", stdout(&start));
    let sid = json_stdout(&start)["session_id"]
        .as_str()
        .expect("sid")
        .to_string();

    let launch = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "step",
            &sid,
            "ios.launch",
            "--with",
            r#"{"bundle_id":"com.example.shop"}"#,
        ],
        &env,
    );
    assert_eq!(launch.status.code(), Some(0), "launch: {}", stdout(&launch));

    let snap = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "snapshot",
            &sid,
        ],
        &env,
    );
    assert_eq!(snap.status.code(), Some(0), "snap: {}", stdout(&snap));
    assert!(
        !stdout(&snap).contains("ios-top-secret-pw"),
        "secure field value must never leak into snapshot"
    );
    let elems = json_stdout(&snap)["snapshot"]["elements"]
        .as_array()
        .expect("elements")
        .clone();
    let add_ref = elems
        .iter()
        .find(|e| e["text"] == json!("Add to Cart"))
        .and_then(|e| e["ref"].as_str())
        .expect("Add to Cart ref")
        .to_string();

    let tap_ref = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "step",
            &sid,
            "ios.tap_on",
            "--with",
            &format!(r#"{{"ref":"{add_ref}"}}"#),
        ],
        &env,
    );
    assert_eq!(
        tap_ref.status.code(),
        Some(0),
        "tap_ref: {} {}",
        stdout(&tap_ref),
        stderr(&tap_ref)
    );

    let loc = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "locate",
            &sid,
            "--query",
            "opaque corner",
            "--click",
        ],
        &env,
    );
    assert_eq!(
        loc.status.code(),
        Some(0),
        "locate: {} {}",
        stdout(&loc),
        stderr(&loc)
    );

    let ext = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "extract",
            &sid,
            "--screenshot",
            "--query",
            "Extract product and price",
        ],
        &env,
    );
    assert_eq!(ext.status.code(), Some(0), "extract: {}", stdout(&ext));
    assert_eq!(json_stdout(&ext)["data"]["price"], json!(149.99));

    let exported = work.path().join("ios-exported.yaml");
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
            "iOS Exported Replay",
        ],
        &env,
    );
    assert_eq!(exp.status.code(), Some(0), "export: {}", stdout(&exp));
    let yaml_text = std::fs::read_to_string(&exported).expect("read exported yaml");
    assert!(
        !yaml_text.contains("ref:"),
        "exported iOS YAML must replace refs:\n{yaml_text}"
    );
    assert!(yaml_text.contains("ios.launch:"), "{yaml_text}");
    assert!(yaml_text.contains("Add to Cart"), "{yaml_text}");
    assert!(yaml_text.contains("ios.tap:"), "{yaml_text}");

    let replay = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            ios_plugin(),
            "--no-bundle",
            path_str(&exported),
        ],
        &env,
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "exported iOS YAML must replay deterministically:\n{}\n{}",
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

    let logged = wda.logged();
    assert!(
        logged
            .iter()
            .any(|r| r.starts_with("DELETE /session/wda-sess-1")),
        "closing iOS session must DELETE the WDA session: {logged:?}"
    );
}

#[test]
fn harmony_hdc_plugin_supports_schema_run_report_and_session_export() {
    let work = TempDir::new("mobile-harmony-plugin");
    let png_path = work.path().join("harmony.png");
    std::fs::write(&png_path, PNG_1X1).expect("write png");
    let layout_path = work.write(
        "layout.json",
        &json!({
            "attributes": { "type": "root", "bounds": "[0,0][1080,2340]" },
            "children": [
                {
                    "attributes": {
                        "type": "TextInput",
                        "id": "search_box",
                        "text": "",
                        "clickable": "true",
                        "bounds": "[40,180][820,280]"
                    }
                },
                {
                    "attributes": {
                        "type": "Button",
                        "text": "Buy",
                        "clickable": "true",
                        "bounds": "[40,400][1040,520]"
                    }
                },
                {
                    "attributes": {
                        "type": "Button",
                        "text": "Buy",
                        "clickable": "true",
                        "bounds": "[40,600][1040,720]"
                    }
                },
                {
                    "attributes": {
                        "type": "TextInput",
                        "id": "pin_box",
                        "text": "harmony-secret-pin",
                        "password": "true",
                        "clickable": "true",
                        "bounds": "[40,800][1040,900]"
                    }
                }
            ]
        })
        .to_string(),
    );
    let hdc_log = work.path().join("hdc.log");
    let png_str = path_str(&png_path);
    let layout_str = path_str(&layout_path);
    let log_str = path_str(&hdc_log);

    let fake_hdc = write_executable_script(
        &work,
        "fake-hdc",
        &format!(
            r#"printf '%s\n' "$*" >> '{log_str}'
case "$*" in
  *"list targets"*) printf 'harmony-dev-01\n'; exit 0 ;;
  *"shell cat "*) cat '{layout_str}'; exit 0 ;;
  *"file recv "*)
    for last; do dest="$last"; done
    cp '{png_str}' "$dest"
    exit 0 ;;
  *) exit 0 ;;
esac
"#
        ),
        &format!(
            r#"@echo off
setlocal
set "ALL=%*"
echo %ALL%>> "{log_str}"
if not "%ALL%"=="%ALL:list targets=%" (
  echo harmony-dev-01
  exit /b 0
)
if not "%ALL%"=="%ALL:shell cat =%" (
  type "{layout_str}"
  exit /b 0
)
if not "%ALL%"=="%ALL:file recv =%" goto recv
exit /b 0

:recv
set "DEST="
for %%A in (%*) do set "DEST=%%~A"
copy /Y "{png_str}" "%DEST%" >nul
exit /b 0
"#
        ),
    );
    let env = [("DA_HDC", fake_hdc.as_str())];

    let case = work.write(
        "harmony-e2e.yaml",
        r#"name: HarmonyOS hdc end-to-end flow
steps:
  - harmony.devices: {}
    expect:
      - path: $.count
        equals: 1
      - path: $.devices[0].target
        equals: harmony-dev-01
  - harmony.launch:
      bundle: com.example.shop
      ability: EntryAbility
  - harmony.tap_on:
      text: Buy
      nth: 1
    expect:
      - path: $.center.y
        equals: 660
  - harmony.long_press:
      resource_id: search_box
  - harmony.input_text:
      text: Earbuds
    expect:
      - path: $.characters
        equals: 7
  - harmony.swipe:
      from_x: 540
      from_y: 1600
      to_x: 540
      to_y: 600
  - harmony.press:
      key: back
  - harmony.read:
      resource_id: pin_box
    expect:
      - path: $.text
        equals: null
  - harmony.wait:
      resource_id: search_box
      timeout_ms: 3000
  - harmony.screenshot:
      path: shots/harmony.png
  - harmony.stop:
      bundle: com.example.shop
"#,
    );
    let rec_dir = work.path().join("harmony-rec");
    let run_out = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            harmony_plugin(),
            "--record",
            path_str(&rec_dir),
            "--trace-steps",
            path_str(&case),
        ],
        &env,
    );
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "harmony run failed:\nstdout: {}\nstderr: {}",
        stdout(&run_out),
        stderr(&run_out)
    );
    assert!(work.path().join("shots").join("harmony.png").is_file());

    // Session snapshot + ref tap + deterministic export + zero-token replay.
    let sessions_dir = work.path().join("h-sessions");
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
            harmony_plugin(),
        ],
        &env,
    );
    assert_eq!(start.status.code(), Some(0), "start: {}", stdout(&start));
    let sid = json_stdout(&start)["session_id"]
        .as_str()
        .expect("sid")
        .to_string();

    let launch = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "step",
            &sid,
            "harmony.launch",
            "--with",
            r#"{"bundle":"com.example.shop","ability":"EntryAbility"}"#,
        ],
        &env,
    );
    assert_eq!(launch.status.code(), Some(0), "launch: {}", stdout(&launch));

    let snap = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "snapshot",
            &sid,
        ],
        &env,
    );
    assert_eq!(snap.status.code(), Some(0), "snap: {}", stdout(&snap));
    assert!(
        !stdout(&snap).contains("harmony-secret-pin"),
        "HarmonyOS password text must never leak into snapshot"
    );
    let elems = json_stdout(&snap)["snapshot"]["elements"]
        .as_array()
        .expect("elements")
        .clone();
    let buy_ref = elems
        .iter()
        .find(|e| e["text"] == json!("Buy"))
        .and_then(|e| e["ref"].as_str())
        .expect("Buy ref")
        .to_string();

    let tap_ref = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "step",
            &sid,
            "harmony.tap_on",
            "--with",
            &format!(r#"{{"ref":"{buy_ref}"}}"#),
        ],
        &env,
    );
    assert_eq!(tap_ref.status.code(), Some(0), "tap: {}", stdout(&tap_ref));

    let exported = work.path().join("harmony-exported.yaml");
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
            "HarmonyOS Exported Replay",
        ],
        &env,
    );
    assert_eq!(exp.status.code(), Some(0), "export: {}", stdout(&exp));
    let yaml_text = std::fs::read_to_string(&exported).expect("read yaml");
    assert!(!yaml_text.contains("ref:"), "{yaml_text}");
    assert!(yaml_text.contains("harmony.tap_on:"), "{yaml_text}");
    assert!(yaml_text.contains("text: Buy"), "{yaml_text}");

    let replay = run_da(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--plugin",
            harmony_plugin(),
            "--no-bundle",
            path_str(&exported),
        ],
        &env,
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "exported HarmonyOS YAML must replay:\n{}\n{}",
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
