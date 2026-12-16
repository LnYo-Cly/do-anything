//! Cross-driver zero-token local vision (`image:` template matching + `ocr:`)
//! integration tests for `browser.*` and `android.*`.
//!
//! Covers schema/lint validation, HiDPI `<canvas>` clicking/waiting/reading in
//! headless Chrome, and fake-`adb` Android visual targeting without external
//! network calls or model tokens.

#![cfg(any(feature = "browser", feature = "android"))]

use std::path::Path;
use std::process::Output;

use crate::support::TempDir;
use do_anything::drivers::vision::{RgbaImage, encode_png};
use serde_json::Value;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = crate::support::da_pooled_command(da());
    cmd.current_dir(dir).args(args);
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
    path.to_str().expect("path must be UTF-8")
}

/// Generates a synthetic high-contrast patterned badge RGBA buffer so ZNCC has
/// strong variance and zero ambiguity on uniform backgrounds.
fn make_patterned_badge(w: u32, h: u32) -> RgbaImage {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let border = x < 4 || y < 4 || x >= w - 4 || y >= h - 4;
            let diag = ((x + y) / 6).is_multiple_of(2);
            let center_dot =
                (x as i32 - (w as i32) / 2).abs() < 6 && (y as i32 - (h as i32) / 2).abs() < 6;
            let px = if border {
                [20, 40, 210, 255]
            } else if center_dot {
                [250, 230, 30, 255]
            } else if diag {
                [25, 185, 95, 255]
            } else {
                [240, 245, 250, 255]
            };
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&px);
        }
    }
    RgbaImage {
        width: w,
        height: h,
        rgba,
    }
}

#[cfg(feature = "browser")]
mod browser_vision {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;
    use std::time::Duration;

    fn require_browser() -> bool {
        std::env::var_os("DA_TEST_BROWSER").is_some_and(|v| v != "0" && !v.is_empty())
    }

    struct HtmlServer {
        url: String,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl HtmlServer {
        fn start(html: String) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind local html server");
            let addr = listener.local_addr().expect("local addr");
            listener.set_nonblocking(true).expect("nonblocking");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                            let mut line = String::new();
                            let _ = reader.read_line(&mut line);
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                                html.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url: format!("http://{addr}/canvas"),
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for HtmlServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn browser_vision_lint_accepts_valid_and_rejects_invalid_combinations() {
        let work = TempDir::new("browser-vision-lint");
        let valid = work.write(
            "valid.yaml",
            r#"name: Valid browser visual locators
steps:
  - browser.open:
      url: http://127.0.0.1/
  - browser.wait:
      image:
        path: badge.png
        threshold: 0.9
        region: { x: 0, y: 0, width: 400, height: 300 }
  - browser.click:
      image:
        path: badge.png
        offset: { x: 4, y: -2 }
        scales: [1.0, 2.0]
  - browser.click:
      ocr:
        text: Start Game
        exact: false
  - browser.read:
      ocr:
        region: { x: 10, y: 10, width: 200, height: 80 }
"#,
        );
        let ok = run_da(work.path(), &["lint", path_str(&valid)], &[]);
        assert_eq!(
            ok.status.code(),
            Some(0),
            "valid visual case must lint cleanly:\n{}\n{}",
            stdout(&ok),
            stderr(&ok)
        );

        let invalid = work.write(
            "invalid.yaml",
            r##"name: Invalid browser visual combinations
steps:
  - browser.click:
      css: "#btn"
      image:
        path: badge.png
  - browser.click:
      image:
        path: badge.png
      ocr:
        text: Play
  - browser.wait:
      url_contains: "/play"
      ocr:
        text: Play
  - browser.read:
      attribute: href
      ocr: {}
  - browser.click:
      ocr: {}
"##,
        );
        let bad = run_da(
            work.path(),
            &["--output", "json", "lint", path_str(&invalid)],
            &[],
        );
        assert_eq!(bad.status.code(), Some(3));
        let parsed = json_stdout(&bad);
        assert_eq!(
            parsed["errors"].as_array().map(Vec::len),
            Some(5),
            "expected 5 validation errors: {parsed}"
        );
    }

    #[test]
    fn browser_canvas_image_and_ocr_locators_handle_hidpi_dpr() {
        let work = TempDir::new("browser-canvas-vision");
        let badge = make_patterned_badge(48, 36);
        let badge_png = encode_png(&badge).expect("encode badge png");
        std::fs::write(work.path().join("badge.png"), &badge_png).expect("write badge.png");

        // Build an HTML page that paints the exact 48x36 patterned badge onto a
        // <canvas> at CSS (220, 140) and records every click coordinate in DOM
        // `#status` so we can assert exact HiDPI CSS click mapping.
        let html = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><style>
  html, body { margin: 0; padding: 0; background: #ffffff; }
  canvas { display: block; }
  #status { position: fixed; top: 8px; left: 8px; font: 14px monospace; color: #111; }
</style></head>
<body>
<canvas id="game" width="640" height="400" style="width:640px;height:400px"></canvas>
<div id="status">idle</div>
<script>
const canvas = document.getElementById('game');
const ctx = canvas.getContext('2d');
ctx.fillStyle = '#f8f9fa';
ctx.fillRect(0, 0, 640, 400);

// Paint the exact 48x36 patterned badge at CSS (220, 140)
const bx = 220, by = 140, bw = 48, bh = 36;
for (let y = 0; y < bh; y++) {
  for (let x = 0; x < bw; x++) {
    const border = x < 4 || y < 4 || x >= bw - 4 || y >= bh - 4;
    const diag = Math.floor((x + y) / 6) % 2 === 0;
    const dot = Math.abs(x - 24) < 6 && Math.abs(y - 18) < 6;
    ctx.fillStyle = border ? 'rgb(20,40,210)' : dot ? 'rgb(250,230,30)' : diag ? 'rgb(25,185,95)' : 'rgb(240,245,250)';
    ctx.fillRect(bx + x, by + y, 1, 1);
  }
}

// Paint high-contrast label text on canvas below the badge for local OCR
ctx.fillStyle = '#111111';
ctx.font = 'bold 34px Arial, sans-serif';
ctx.fillText('START GAME', 180, 270);

canvas.addEventListener('click', (e) => {
  const rect = canvas.getBoundingClientRect();
  const x = Math.round(e.clientX - rect.left);
  const y = Math.round(e.clientY - rect.top);
  const hitBadge = x >= bx && x <= bx + bw && y >= by && y <= by + bh;
  document.getElementById('status').textContent = hitBadge
    ? `hit-badge:${x},${y}`
    : `hit-other:${x},${y}`;
});
</script>
</body>
</html>"#
            .to_string();
        let server = HtmlServer::start(html);

        // Run under HiDPI device_scale_factor: 2 to prove physical-pixel match
        // converts back to exact CSS click coordinates!
        let case = work.write(
            "canvas-hidpi.yaml",
            &format!(
                r##"name: Canvas HiDPI image click
steps:
  - browser.open:
      url: "{url}"
      width: 640
      height: 400
      device_scale_factor: 2
  - browser.wait:
      image:
        path: badge.png
        threshold: 0.85
      timeout_ms: 8000
    expect:
      - path: $.image.score
        gte: 0.85
      - path: $.dpr
        gte: 1.9
  - browser.read:
      image:
        path: badge.png
        threshold: 0.85
    expect:
      - path: $.image.css_bounds.x
        gte: 215
      - path: $.image.css_bounds.x
        lte: 225
  - browser.click:
      image:
        path: badge.png
        threshold: 0.85
      timeout_ms: 8000
    expect:
      - path: $.x
        gte: 238
      - path: $.x
        lte: 250
      - path: $.y
        gte: 152
      - path: $.y
        lte: 164
  - browser.read:
      css: "#status"
    expect:
      - path: $.text
        contains: "hit-badge:"
"##,
                url = server.url,
            ),
        );

        let record_dir = work.path().join("rec");
        let out = run_da(
            work.path(),
            &[
                "--output",
                "json",
                "run",
                "--record",
                path_str(&record_dir),
                path_str(&case),
            ],
            &[],
        );
        if out.status.code() == Some(4) && !require_browser() {
            return;
        }
        assert_eq!(
            out.status.code(),
            Some(0),
            "HiDPI canvas vision run failed:\nstdout: {}\nstderr: {}",
            stdout(&out),
            stderr(&out)
        );

        let parsed = json_stdout(&out);
        let click_step = &parsed["cases"][0]["steps"][3];
        assert!(
            click_step["target_bounds"]["point"]["x"].as_f64().is_some(),
            "browser.click image must record target_bounds: {click_step}"
        );

        // If a local OCR engine is available on this runner, verify canvas OCR too.
        if do_anything::drivers::vision::ocr::probe_local_ocr().0 {
            let ocr_case = work.write(
                "canvas-ocr.yaml",
                &format!(
                    r##"name: Canvas local OCR read and click
steps:
  - browser.open:
      url: "{url}"
      width: 640
      height: 400
  - browser.read:
      ocr:
        region: {{ x: 140, y: 210, width: 320, height: 100 }}
    expect:
      - path: $.text
        contains: "START"
  - browser.click:
      ocr:
        text: "START"
      timeout_ms: 8000
    expect:
      - path: $.text
        contains: "START"
  - browser.read:
      css: "#status"
    expect:
      - path: $.text
        contains: "hit-other:"
"##,
                    url = server.url,
                ),
            );
            let ocr_out = run_da(
                work.path(),
                &[
                    "--output",
                    "json",
                    "run",
                    "--no-bundle",
                    path_str(&ocr_case),
                ],
                &[],
            );
            assert_eq!(
                ocr_out.status.code(),
                Some(0),
                "canvas OCR run failed:\nstdout: {}\nstderr: {}",
                stdout(&ocr_out),
                stderr(&ocr_out)
            );
        }
    }
}

#[cfg(feature = "android")]
mod android_vision {
    use super::*;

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

    #[test]
    fn android_vision_image_tap_read_and_wait_present_gone() {
        let work = TempDir::new("android-vision");
        let badge = make_patterned_badge(40, 32);
        let badge_png = encode_png(&badge).expect("encode badge");
        std::fs::write(work.path().join("badge.png"), &badge_png).expect("write badge.png");

        // Build a 320x240 scene with the badge placed at (180, 120), plus a blank
        // scene served after `input tap` so `android.wait { state: gone }` passes.
        let mut scene = RgbaImage {
            width: 320,
            height: 240,
            rgba: vec![245u8; 320 * 240 * 4],
        };
        let blank_png = encode_png(&scene).expect("encode blank");
        for y in 0..badge.height {
            for x in 0..badge.width {
                let src = ((y * badge.width + x) * 4) as usize;
                let dst = (((120 + y) * scene.width + (180 + x)) * 4) as usize;
                scene.rgba[dst..dst + 4].copy_from_slice(&badge.rgba[src..src + 4]);
            }
        }
        let scene_png = encode_png(&scene).expect("encode scene");
        let scene_path = work.path().join("scene.png");
        let blank_path = work.path().join("blank.png");
        let tapped_flag = work.path().join("tapped.flag");
        let tap_log = work.path().join("tap.log");
        std::fs::write(&scene_path, &scene_png).expect("write scene.png");
        std::fs::write(&blank_path, &blank_png).expect("write blank.png");

        let sp = path_str(&scene_path);
        let bp = path_str(&blank_path);
        let tf = path_str(&tapped_flag);
        let tl = path_str(&tap_log);

        let fake_adb = write_executable_script(
            &work,
            "fake-adb",
            &format!(
                r#"if [ "$1" = "devices" ]; then
  printf "List of devices attached\nemulator-5554\tdevice\n"
  exit 0
fi
if [ "$1" = "-s" ]; then
  shift 2
fi
if [ "$1" = "exec-out" ] && [ "$2" = "screencap" ]; then
  if [ -f "{tf}" ]; then
    cat "{bp}"
  else
    cat "{sp}"
  fi
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "input" ] && [ "$3" = "tap" ]; then
  echo "$4 $5" >> "{tl}"
  touch "{tf}"
  exit 0
fi
exit 0
"#
            ),
            &format!(
                r#"@echo off
if "%1"=="devices" (
  echo List of devices attached
  echo emulator-5554	device
  exit /b 0
)
if "%1"=="-s" (
  shift
  shift
)
if "%1"=="exec-out" (
  if exist "{tf}" (
    powershell -NoProfile -Command "[Console]::OpenStandardOutput().Write([IO.File]::ReadAllBytes('{bp}'), 0, ([IO.File]::ReadAllBytes('{bp}')).Length)"
  ) else (
    powershell -NoProfile -Command "[Console]::OpenStandardOutput().Write([IO.File]::ReadAllBytes('{sp}'), 0, ([IO.File]::ReadAllBytes('{sp}')).Length)"
  )
  exit /b 0
)
if "%1"=="shell" (
  if "%2"=="input" (
    if "%3"=="tap" (
      echo %4 %5>>"{tl}"
      echo ok>"{tf}"
      exit /b 0
    )
  )
)
exit /b 0
"#
            ),
        );

        let case = work.write(
            "android-visual.yaml",
            r#"name: Android zero-token image flow
steps:
  - android.wait:
      image:
        path: badge.png
        threshold: 0.9
      poll_ms: 50
      timeout_ms: 5000
    expect:
      - path: $.state
        equals: present
      - path: $.image.score
        gte: 0.95
  - android.read:
      image:
        path: badge.png
        threshold: 0.9
    expect:
      - path: $.center.x
        equals: 200
      - path: $.center.y
        equals: 136
  - android.tap_on:
      image:
        path: badge.png
        threshold: 0.9
    expect:
      - path: $.center.x
        equals: 200
      - path: $.center.y
        equals: 136
  - android.wait:
      image:
        path: badge.png
        threshold: 0.9
      state: gone
      poll_ms: 50
      timeout_ms: 5000
    expect:
      - path: $.state
        equals: gone
"#,
        );

        let out = run_da(
            work.path(),
            &["--output", "json", "run", "--no-bundle", path_str(&case)],
            &[("DA_ADB", fake_adb.as_str())],
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "android visual run failed:\nstdout: {}\nstderr: {}",
            stdout(&out),
            stderr(&out)
        );
        let parsed = json_stdout(&out);
        assert!(
            parsed["cases"][0]["steps"][2]["target_bounds"]["point"]["x"] == 200,
            "android.tap_on image must record target_bounds: {}",
            parsed["cases"][0]["steps"][2]
        );
        let logged = std::fs::read_to_string(&tap_log).expect("read tap log");
        assert!(
            logged.contains("200 136"),
            "expected tap at 200 136, got: {logged}"
        );
    }
}
