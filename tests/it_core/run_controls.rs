//! End-to-end tests for `--bail`, `--retries`, and graceful interruption controls.

#![allow(dead_code)]

#[cfg(feature = "cli")]
use std::fs;
#[cfg(feature = "http")]
use std::io::{Read, Write};
#[cfg(feature = "http")]
use std::net::{Shutdown, TcpListener};
use std::path::Path;
use std::process::{Command, Output};
#[cfg(feature = "http")]
use std::sync::Arc;
#[cfg(feature = "http")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(any(feature = "http", all(unix, feature = "cli")))]
use std::thread;
#[cfg(any(feature = "http", all(unix, feature = "cli")))]
use std::time::Duration;

#[cfg(any(feature = "cli", feature = "http"))]
use crate::support::TempDir;
use do_anything::core::registry::{StepDefinition, disallow_retry, no_lint_warnings};
use do_anything::core::runner::CancelToken;
use do_anything::exit::ExitCode;
use do_anything::sdk::{CaseBuilder, Da, StepBuilder};
use serde_json::{Value, json};

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to execute da binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_str(&stdout(output)).unwrap_or_else(|error| {
        panic!(
            "stdout must be JSON: {error}\nstdout:\n{}\nstderr:\n{}",
            stdout(output),
            stderr(output)
        )
    })
}

#[cfg(feature = "cli")]
#[test]
fn retries_and_repeat_cannot_be_combined() {
    let dir = TempDir::new("retries-repeat-conflict");
    let case_path = dir.write(
        "pass.yaml",
        &format!(
            "name: Pass\nsteps:\n  - cli.run:\n      command: '{}'\n      args: [\"--version\"]\n",
            da()
        ),
    );
    let output = run_da(
        dir.path(),
        &[
            "run",
            case_path.to_str().expect("utf8 path"),
            "--retries",
            "1",
            "--repeat",
            "2",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("--retries") && stderr(&output).contains("--repeat"),
        "expected conflict hint in stderr, got: {}",
        stderr(&output)
    );
}

#[cfg(feature = "cli")]
#[test]
fn bail_stops_after_first_failing_case_and_reports_not_run() {
    let dir = TempDir::new("bail-cli");
    let cases = dir.path().join("cases");
    fs::create_dir_all(&cases).expect("create cases dir");
    fs::write(
        cases.join("01-fail.yaml"),
        format!(
            "name: FirstFail\nsteps:\n  - cli.run:\n      command: '{}'\n      args: [\"--version\"]\n    expect:\n      - path: $.exit_code\n        equals: 99\n",
            da()
        ),
    )
    .expect("write 01-fail");
    fs::write(
        cases.join("02-pass.yaml"),
        format!(
            "name: SecondPass\nsteps:\n  - cli.run:\n      command: '{}'\n      args: [\"--version\"]\n",
            da()
        ),
    )
    .expect("write 02-pass");
    fs::write(
        cases.join("03-pass.yaml"),
        format!(
            "name: ThirdPass\nsteps:\n  - cli.run:\n      command: '{}'\n      args: [\"--version\"]\n",
            da()
        ),
    )
    .expect("write 03-pass");

    let json_out = run_da(
        dir.path(),
        &["--output", "json", "run", "cases", "--bail", "--no-bundle"],
    );
    assert_eq!(json_out.status.code(), Some(1));
    let payload = json_stdout(&json_out);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["bailed"], true);
    assert_eq!(payload["summary"]["cases"], 1);
    assert_eq!(payload["summary"]["cases_failed"], 1);
    assert_eq!(payload["summary"]["not_run"], 2);
    assert_eq!(
        payload["cases"].as_array().map(Vec::len),
        Some(1),
        "remaining queued cases must not execute after --bail"
    );

    let text_out = run_da(dir.path(), &["run", "cases", "--bail", "--no-bundle"]);
    assert_eq!(text_out.status.code(), Some(1));
    let text = stdout(&text_out);
    assert!(
        text.contains("2 not run") && text.contains("[bailed]"),
        "expected bail summary markers, got: {text}"
    );
}

#[cfg(feature = "http")]
#[test]
fn retries_recover_transient_http_failure_and_mark_case_flaky() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let server_stop = Arc::clone(&stop);
    let server_hits = Arc::clone(&hits);

    let server = thread::spawn(move || {
        while !server_stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 1024];
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.read(&mut buf);
                    let n = server_hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let response = if n == 1 {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"attempt\":1}"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"attempt\":2}"
                    };
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(Shutdown::Write);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = TempDir::new("retries-http-flaky");
    let bundle_dir = dir.path().join("bundles");
    let case_path = dir.write(
        "flaky-http.yaml",
        &format!(
            "name: Transient HTTP\nsteps:\n  - http.request:\n      url: http://127.0.0.1:{port}/flaky\n    expect:\n      - path: $.status\n        equals: 200\n"
        ),
    );

    let output = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8 path"),
            "--retries",
            "2",
            "--bundle-dir",
            bundle_dir.to_str().expect("utf8 bundle dir"),
        ],
    );
    stop.store(true, Ordering::Relaxed);
    server.join().expect("join server");

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let payload = json_stdout(&output);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["summary"]["cases_passed"], 1);
    assert_eq!(payload["summary"]["cases_flaky"], 1);
    assert_eq!(payload["cases"][0]["status"], "passed");
    assert_eq!(payload["cases"][0]["attempts"], 2);
    assert_eq!(payload["cases"][0]["flaky"], true);
    assert!(
        !bundle_dir.exists(),
        "recovered flaky case must not leave a failure bundle"
    );
}

#[cfg(feature = "http")]
#[test]
fn retries_exhausted_leaves_failure_bundle_and_reports_attempts() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let server_stop = Arc::clone(&stop);
    let server_hits = Arc::clone(&hits);

    let server = thread::spawn(move || {
        while !server_stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 1024];
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.read(&mut buf);
                    server_hits.fetch_add(1, Ordering::SeqCst);
                    let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail";
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(Shutdown::Write);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = TempDir::new("retries-exhausted");
    let bundle_dir = dir.path().join("bundles");
    let case_path = dir.write(
        "always-fail.yaml",
        &format!(
            "name: AlwaysFail\nsteps:\n  - http.request:\n      url: http://127.0.0.1:{port}/fail\n    expect:\n      - path: $.status\n        equals: 200\n"
        ),
    );

    let output = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8 path"),
            "--retries",
            "1",
            "--bundle-dir",
            bundle_dir.to_str().expect("utf8 bundle dir"),
        ],
    );
    stop.store(true, Ordering::Relaxed);
    server.join().expect("join server");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let payload = json_stdout(&output);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["cases"][0]["attempts"], 2);
    assert!(payload["cases"][0].get("flaky").is_none());
    assert!(bundle_dir.exists(), "exhausted failure must write a bundle");
}

#[test]
fn sdk_supports_bail_retries_and_cancel_token() {
    static SDK_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    SDK_ATTEMPTS.store(0, Ordering::SeqCst);

    let token = CancelToken::new();
    let da_runner = Da::empty()
        .register_step(StepDefinition {
            name: "sdk.flaky",
            description: "fails once then passes",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: |_args, _sessions| {
                let n = SDK_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({ "ok": n >= 2 }))
            },
        })
        .expect("register sdk.flaky")
        .retries(1)
        .bail(true)
        .cancel_token(token.clone());

    let make_case = || {
        CaseBuilder::new("SDK Flaky")
            .step(StepBuilder::new("sdk.flaky", json!({})).expect_eq("$.ok", true))
    };
    let result = da_runner.run_case(make_case()).expect("run sdk case");
    assert_eq!(result.exit_code(), ExitCode::Success);
    let report = result.report().expect("completed report");
    assert_eq!(report.cases[0].attempts, 2);
    assert!(report.cases[0].flaky);

    token.cancel();
    let cancelled = da_runner
        .run_case(make_case())
        .expect("run cancelled sdk case");
    assert_eq!(cancelled.exit_code(), ExitCode::Interrupted);
    assert!(cancelled.report().expect("report").interrupted);
}

#[cfg(all(unix, feature = "cli"))]
#[test]
fn sigint_runs_finally_and_exits_130() {
    let dir = TempDir::new("sigint-cleanup");
    let started_marker = dir.path().join("started.txt");
    let cleaned_marker = dir.path().join("cleaned.txt");
    let case_path = dir.write(
        "slow-with-finally.yaml",
        &format!(
            "name: SlowInterrupt\nsteps:\n  - cli.run:\n      command: sh\n      args: [\"-c\", \"touch '{}' && sleep 0.6\"]\n  - cli.run:\n      command: sh\n      args: [\"-c\", \"echo should-not-run\"]\nfinally:\n  - cli.run:\n      command: sh\n      args: [\"-c\", \"touch '{}'\"]\n",
            started_marker.display(),
            cleaned_marker.display(),
        ),
    );

    let mut child = Command::new(da())
        .current_dir(dir.path())
        .args(["run", case_path.to_str().expect("utf8 path"), "--no-bundle"])
        .spawn()
        .expect("spawn da");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !started_marker.exists() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(started_marker.exists(), "first step must start");

    let kill_status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("send SIGINT via kill");
    assert!(kill_status.success(), "kill -INT must succeed");

    let status = child.wait().expect("wait for da child");
    assert_eq!(status.code(), Some(130), "expected ExitCode::Interrupted");
    assert!(
        cleaned_marker.exists(),
        "finally cleanup step must run before process exit on SIGINT"
    );
}
