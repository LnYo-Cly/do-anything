//! End-to-end tests for reactive 0-token `on_overlay:` handlers.

mod support;

#[cfg(any(feature = "browser", feature = "cli"))]
use std::process::{Command, Output};

#[cfg(any(feature = "browser", feature = "cli"))]
use serde_json::Value;
#[cfg(any(feature = "browser", feature = "cli"))]
use support::TempDir;

#[cfg(any(feature = "browser", feature = "cli"))]
fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

#[cfg(any(feature = "browser", feature = "cli"))]
fn run_da(cwd: &std::path::Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("failed to run da binary")
}

#[cfg(feature = "cli")]
#[test]
fn lint_validates_on_overlay_rules_and_rejects_bad_rules() {
    let dir = TempDir::new("on-overlay-lint");
    let valid = dir.write(
        "valid.yaml",
        r#"
name: Valid overlay lint
vars:
  flag: "--version"
on_overlay:
  - name: version-probe
    max_triggers: 1
    when:
      cli.run:
        command: da
        args: ["${flag}"]
    do:
      - cli.run:
          command: da
          args: ["${flag}"]
steps:
  - cli.run:
      command: da
      args: ["${flag}"]
"#,
    );
    let out = run_da(dir.path(), &["lint", valid.to_str().expect("utf-8")]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "valid on_overlay must pass lint, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let bad = dir.write(
        "bad.yaml",
        r#"
name: Invalid overlay lint
on_overlay:
  - name: bad-rule
    when:
      no.such.step: {}
    do:
      - cli.run:
          command: da
steps:
  - cli.run:
      command: da
"#,
    );
    let bad_out = run_da(
        dir.path(),
        &["--output", "json", "lint", bad.to_str().expect("utf-8")],
    );
    assert_eq!(
        bad_out.status.code(),
        Some(3),
        "unknown step inside on_overlay must fail lint with exit 3"
    );
    let lint_json: Value = serde_json::from_slice(&bad_out.stdout).expect("valid lint JSON");
    assert_eq!(lint_json["ok"], false);
    let err_msg = lint_json["errors"][0]["message"]
        .as_str()
        .expect("lint error message");
    assert!(
        err_msg.contains("on_overlay `bad-rule` when"),
        "lint error must locate the failing overlay probe: {err_msg}"
    );
}

#[cfg(feature = "browser")]
mod browser_overlay_tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    const PROMO_PAGE: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
  body { margin: 0; font-family: sans-serif; height: 100vh; display: flex; align-items: center; justify-content: center; }
  #checkout { padding: 16px 28px; font-size: 18px; }
  .backdrop {
    position: fixed; inset: 0; background: rgba(0,0,0,0.65);
    display: flex; align-items: center; justify-content: center; z-index: 999;
  }
  .dialog { background: #fff; padding: 24px; border-radius: 8px; }
</style>
</head>
<body>
  <button id="checkout" type="button" onclick="document.getElementById('status').textContent='checked-out'">Checkout</button>
  <div id="status">idle</div>
  <div id="promo-modal" class="backdrop">
    <div class="dialog">
      <p>Limited Time 20% Off</p>
      <button id="promo-close" type="button" onclick="document.getElementById('promo-modal').remove()">Close</button>
    </div>
  </div>
</body>
</html>
"#;

    const FATAL_MODAL_PAGE: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
  body { margin: 0; font-family: sans-serif; height: 100vh; display: flex; align-items: center; justify-content: center; }
  #checkout { padding: 16px 28px; font-size: 18px; }
  .backdrop {
    position: fixed; inset: 0; background: rgba(160,0,0,0.75);
    display: flex; align-items: center; justify-content: center; z-index: 999;
  }
  .dialog { background: #fff; padding: 24px; border-radius: 8px; }
</style>
</head>
<body>
  <button id="checkout" type="button" onclick="document.getElementById('status').textContent='checked-out'">Checkout</button>
  <div id="status">idle</div>
  <div id="fatal-error-modal" class="backdrop">
    <div class="dialog">
      <p>HTTP 500 Internal Server Error</p>
      <button id="fatal-close" type="button" onclick="document.getElementById('fatal-error-modal').remove()">Dismiss</button>
    </div>
  </div>
</body>
</html>
"#;

    fn serve_pages() -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let port = listener.local_addr().expect("local addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0_u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let body = if path == "/fatal" {
                            FATAL_MODAL_PAGE
                        } else {
                            PROMO_PAGE
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), stop, handle)
    }

    #[test]
    fn browser_on_overlay_dismisses_whitelisted_popup_and_never_suppresses_undeclared_error_modal()
    {
        let (base, stop, handle) = serve_pages();
        let dir = TempDir::new("on-overlay-browser");
        let record_dir = dir.path().join("record");
        let report_html = dir.path().join("report.html");

        let promo_case = dir.write(
            "promo.yaml",
            &format!(
                r##"
name: Checkout recovers from whitelisted promo modal
on_overlay:
  - name: promo-modal
    max_triggers: 2
    when:
      browser.wait:
        css: "#promo-modal"
        timeout_ms: 400
    do:
      - browser.click:
          css: "#promo-close"
steps:
  - browser.open:
      url: "{base}/promo"
  - browser.click:
      css: "#checkout"
      timeout_ms: 900
  - browser.read:
      css: "#status"
    expect:
      - path: $.text
        equals: checked-out
"##
            ),
        );

        let promo_out = run_da(
            dir.path(),
            &[
                "--output",
                "json",
                "run",
                "--record",
                record_dir.to_str().expect("utf-8"),
                promo_case.to_str().expect("utf-8"),
            ],
        );
        assert_eq!(
            promo_out.status.code(),
            Some(0),
            "whitelisted promo popup must be dismissed reactively and checkout must pass.\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&promo_out.stdout),
            String::from_utf8_lossy(&promo_out.stderr)
        );
        let parsed: Value =
            serde_json::from_slice(&promo_out.stdout).expect("valid JSON run output");
        let click_step = &parsed["cases"][0]["steps"][1];
        assert_eq!(click_step["name"], "browser.click");
        assert_eq!(click_step["status"], "passed");
        let dismissals = click_step["overlays_dismissed"]
            .as_array()
            .expect("overlays_dismissed must be recorded on obstructed step");
        assert_eq!(dismissals.len(), 1);
        assert_eq!(dismissals[0]["rule"], "promo-modal");
        assert_eq!(dismissals[0]["dismissed"], true);

        // Render offline HTML report and verify the overlay audit is visible.
        let rep_out = run_da(
            dir.path(),
            &[
                "report",
                record_dir.to_str().expect("utf-8"),
                "-o",
                report_html.to_str().expect("utf-8"),
            ],
        );
        assert_eq!(
            rep_out.status.code(),
            Some(0),
            "da report must succeed, stderr={}",
            String::from_utf8_lossy(&rep_out.stderr)
        );
        let html = fs::read_to_string(&report_html).expect("read report.html");
        assert!(
            html.contains("Overlays dismissed") && html.contains("promo-modal"),
            "report.html must display overlay dismissal audit"
        );

        // Undeclared fatal error modal must NOT be suppressed.
        let fatal_case = dir.write(
            "fatal.yaml",
            &format!(
                r##"
name: Undeclared fatal error modal is never suppressed
on_overlay:
  - name: promo-modal
    when:
      browser.wait:
        css: "#promo-modal"
        timeout_ms: 300
    do:
      - browser.click:
          css: "#promo-close"
steps:
  - browser.open:
      url: "{base}/fatal"
  - browser.click:
      css: "#checkout"
      timeout_ms: 800
"##
            ),
        );
        let fatal_out = run_da(
            dir.path(),
            &[
                "--output",
                "json",
                "run",
                fatal_case.to_str().expect("utf-8"),
            ],
        );
        assert_ne!(
            fatal_out.status.code(),
            Some(0),
            "undeclared fatal modal must fail the case, stdout={}",
            String::from_utf8_lossy(&fatal_out.stdout)
        );
        let fatal_json: Value =
            serde_json::from_slice(&fatal_out.stdout).expect("valid JSON output");
        assert!(
            fatal_json["cases"][0]["steps"][1]
                .get("overlays_dismissed")
                .is_none(),
            "undeclared modal must not record any dismissal: {fatal_json}"
        );

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }
}
