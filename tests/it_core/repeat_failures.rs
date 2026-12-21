//! End-to-end tests for `da run --repeat-failures <N>` and the built-in
//! parallel worker variables.
//!
//! Every test runs the compiled binary. The cases that need a driver are gated
//! on the matching feature; nothing here reaches the network beyond loopback.

use std::path::Path;
use std::process::{Command, Output};

use crate::support::TempDir;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da(args: &[&str]) -> Output {
    let work = TempDir::new("repeat-failures-cwd");
    Command::new(da())
        .current_dir(work.path())
        .args(args)
        .output()
        .expect("failed to run the da binary")
}

fn exit_code(output: &Output) -> Option<i32> {
    output.status.code()
}

/// Only the driver-gated tests read standard output, so a build without
/// drivers must not compile this helper.
#[cfg(any(feature = "cli", feature = "http"))]
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths must be valid UTF-8")
}

#[test]
fn repeat_failures_is_mutually_exclusive_with_repeat_and_retries() {
    let dir = TempDir::new("repeat-failures-usage");
    let case = dir.write("a.yaml", "name: A\nsteps:\n  - unknown.step: {}\n");

    let with_repeat = run_da(&[
        "run",
        path_str(&case),
        "--repeat-failures",
        "3",
        "--repeat",
        "2",
    ]);
    assert_eq!(
        exit_code(&with_repeat),
        Some(2),
        "stderr: {}",
        stderr(&with_repeat)
    );
    assert!(
        stderr(&with_repeat).contains("--repeat-failures"),
        "stderr: {}",
        stderr(&with_repeat)
    );

    let with_retries = run_da(&[
        "run",
        path_str(&case),
        "--repeat-failures",
        "3",
        "--retries",
        "1",
    ]);
    assert_eq!(
        exit_code(&with_retries),
        Some(2),
        "stderr: {}",
        stderr(&with_retries)
    );

    let too_small = run_da(&["run", path_str(&case), "--repeat-failures", "1"]);
    assert_eq!(
        exit_code(&too_small),
        Some(2),
        "stderr: {}",
        stderr(&too_small)
    );

    let not_a_number = run_da(&["run", path_str(&case), "--repeat-failures", "abc"]);
    assert_eq!(
        exit_code(&not_a_number),
        Some(2),
        "stderr: {}",
        stderr(&not_a_number)
    );
}

#[cfg(feature = "cli")]
#[test]
fn lint_accepts_the_builtin_runtime_variables() {
    let dir = TempDir::new("repeat-failures-lint");
    let case = dir.write(
        "worker.yaml",
        "name: Worker\nsteps:\n  - cli.run:\n      command: echo\n      args:\n        - \"${worker_id}\"\n        - \"${worker_total}\"\n        - \"${case_index}\"\n        - \"${DA_WORKER_ID}\"\n",
    );

    let out = run_da(&["lint", path_str(&case)]);
    assert_eq!(
        exit_code(&out),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&out),
        stderr(&out)
    );
}

#[cfg(feature = "http")]
mod server {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    /// A loopback server whose `/recover` route fails once and then passes.
    pub struct Server {
        port: u16,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Server {
        pub fn start() -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
            let port = listener.local_addr().expect("addr").port();
            listener.set_nonblocking(true).expect("nonblocking");

            let recover_hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let recover = Arc::clone(&recover_hits);
                            std::thread::spawn(move || {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                                let mut buf = Vec::new();
                                let mut chunk = [0u8; 2048];
                                loop {
                                    match stream.read(&mut chunk) {
                                        Ok(0) => break,
                                        Ok(read) => {
                                            buf.extend_from_slice(&chunk[..read]);
                                            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                                let req = String::from_utf8_lossy(&buf);
                                let first_line = req.lines().next().unwrap_or("");
                                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                                let (status_line, body) = match path {
                                    "/pass" => ("200 OK", r#"{"ok":true}"#.to_string()),
                                    "/fail" => {
                                        ("500 Internal Server Error", r#"{"ok":false}"#.to_string())
                                    }
                                    "/recover" => {
                                        // Fails the first time, passes afterwards.
                                        if recover.fetch_add(1, Ordering::SeqCst) == 0 {
                                            (
                                                "500 Internal Server Error",
                                                r#"{"ok":false}"#.to_string(),
                                            )
                                        } else {
                                            ("200 OK", r#"{"ok":true}"#.to_string())
                                        }
                                    }
                                    _ => ("404 Not Found", r#"{"ok":false}"#.to_string()),
                                };
                                let response = format!(
                                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(response.as_bytes());
                                let _ = stream.flush();
                            });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                stop,
                handle: Some(handle),
            }
        }

        pub fn base_url(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(feature = "http")]
fn http_case(name: &str, url: &str) -> String {
    format!(
        "name: {name}\nsteps:\n  - http.request:\n      url: {url}\n    expect:\n      - path: $.status\n        equals: 200\n"
    )
}

#[cfg(feature = "http")]
#[test]
fn a_green_suite_runs_every_case_exactly_once() {
    use serde_json::Value;

    let server = server::Server::start();
    let dir = TempDir::new("repeat-failures-green");
    let cases = dir.path().join("cases");
    std::fs::create_dir_all(&cases).expect("cases dir");
    std::fs::write(
        cases.join("01_pass.yaml"),
        http_case("Always passes", &format!("{}/pass", server.base_url())),
    )
    .expect("pass case");
    std::fs::write(
        cases.join("02_pass.yaml"),
        http_case("Also passes", &format!("{}/pass", server.base_url())),
    )
    .expect("second pass case");

    let record_dir = dir.path().join("recorded");
    let out = run_da(&[
        "--output",
        "json",
        "run",
        path_str(&cases),
        "--repeat-failures",
        "3",
        "--no-bundle",
        "--record",
        path_str(&record_dir),
    ]);
    assert_eq!(exit_code(&out), Some(0), "stderr: {}", stderr(&out));

    let value: Value = serde_json::from_slice(&out.stdout).expect("repeat JSON");
    assert_eq!(value["ok"], true);
    assert_eq!(value["repeat_count"], 3);
    assert_eq!(value["summary"]["cases"], 2);
    assert_eq!(value["summary"]["stable_pass"], 2);
    assert_eq!(value["summary"]["flaky"], 0);
    assert_eq!(value["summary"]["stable_fail"], 0);
    assert_eq!(
        value["summary"]["total_attempts"], 2,
        "a green first pass must cost exactly one execution per case"
    );
    assert_eq!(value["cases"][0]["classification"], "stable_pass");
    assert_eq!(
        value["cases"][0]["attempts"]
            .as_array()
            .expect("attempts")
            .len(),
        1
    );
    assert!(
        !record_dir.join("attempt-2").exists(),
        "no second attempt may be recorded for a green suite"
    );
}

#[cfg(feature = "http")]
#[test]
fn only_failing_cases_are_reclassified_and_flaky_stays_non_zero() {
    use serde_json::Value;

    let server = server::Server::start();
    let dir = TempDir::new("repeat-failures-classify");
    let cases = dir.path().join("cases");
    std::fs::create_dir_all(&cases).expect("cases dir");
    std::fs::write(
        cases.join("01_pass.yaml"),
        http_case("Always passes", &format!("{}/pass", server.base_url())),
    )
    .expect("pass case");
    std::fs::write(
        cases.join("02_recover.yaml"),
        http_case("Fails once", &format!("{}/recover", server.base_url())),
    )
    .expect("recovering case");
    std::fs::write(
        cases.join("03_fail.yaml"),
        http_case("Always fails", &format!("{}/fail", server.base_url())),
    )
    .expect("failing case");

    let record_dir = dir.path().join("recorded");
    let summary_md = dir.path().join("summary.md");
    let out = run_da(&[
        "--output",
        "json",
        "run",
        path_str(&cases),
        "--repeat-failures",
        "3",
        "--no-bundle",
        "--record",
        path_str(&record_dir),
        "--summary-md",
        path_str(&summary_md),
    ]);
    assert_eq!(exit_code(&out), Some(1), "stderr: {}", stderr(&out));

    let value: Value = serde_json::from_slice(&out.stdout).expect("repeat JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["summary"]["cases"], 3);
    assert_eq!(value["summary"]["stable_pass"], 1);
    assert_eq!(value["summary"]["flaky"], 1);
    assert_eq!(value["summary"]["stable_fail"], 1);
    assert_eq!(value["summary"]["total_attempts"], 7);

    let arr = value["cases"].as_array().expect("cases array");
    assert_eq!(arr[0]["classification"], "stable_pass");
    assert_eq!(arr[0]["attempts"].as_array().expect("attempts").len(), 1);
    assert_eq!(arr[1]["classification"], "flaky");
    assert_eq!(arr[1]["passed_runs"], 2);
    assert_eq!(arr[1]["failed_runs"], 1);
    assert_eq!(arr[2]["classification"], "stable_fail");
    assert_eq!(arr[2]["passed_runs"], 0);

    for attempt in 1..=3 {
        assert!(
            record_dir.join(format!("attempt-{attempt}")).is_dir(),
            "attempt-{attempt} evidence must be recorded"
        );
    }

    let md = std::fs::read_to_string(&summary_md).expect("summary markdown");
    assert!(md.contains("flaky"), "summary-md: {md}");
    assert!(md.contains("stable_fail"), "summary-md: {md}");
}

#[cfg(feature = "http")]
#[test]
fn text_output_reports_every_classification() {
    let server = server::Server::start();
    let dir = TempDir::new("repeat-failures-text");
    let cases = dir.path().join("cases");
    std::fs::create_dir_all(&cases).expect("cases dir");
    std::fs::write(
        cases.join("01_pass.yaml"),
        http_case("Always passes", &format!("{}/pass", server.base_url())),
    )
    .expect("pass case");
    std::fs::write(
        cases.join("02_recover.yaml"),
        http_case("Fails once", &format!("{}/recover", server.base_url())),
    )
    .expect("recovering case");
    std::fs::write(
        cases.join("03_fail.yaml"),
        http_case("Always fails", &format!("{}/fail", server.base_url())),
    )
    .expect("failing case");

    let text = run_da(&[
        "run",
        path_str(&cases),
        "--repeat-failures",
        "3",
        "--no-bundle",
    ]);
    assert_eq!(exit_code(&text), Some(1));
    let rendered = stdout(&text);
    assert!(rendered.contains("FLAKY"), "text: {rendered}");
    assert!(rendered.contains("STABLE_FAIL"), "text: {rendered}");
    assert!(rendered.contains("STABLE_PASS"), "text: {rendered}");
}

#[cfg(feature = "http")]
#[test]
fn repeat_failures_reclassifies_only_the_failing_data_rows() {
    use serde_json::Value;

    let server = server::Server::start();
    let dir = TempDir::new("repeat-failures-data");
    let case = dir.write(
        "row.yaml",
        &format!(
            "name: Row\nsteps:\n  - http.request:\n      url: {}/${{route}}\n    expect:\n      - path: $.status\n        equals: 200\n",
            server.base_url()
        ),
    );
    let rows = dir.write("rows.csv", "route\npass\nrecover\n");

    let out = run_da(&[
        "--output",
        "json",
        "run",
        path_str(&case),
        "--data",
        path_str(&rows),
        "--repeat-failures",
        "2",
        "--no-bundle",
    ]);
    assert_eq!(exit_code(&out), Some(1), "stderr: {}", stderr(&out));

    let value: Value = serde_json::from_slice(&out.stdout).expect("repeat JSON");
    assert_eq!(value["summary"]["cases"], 2, "value: {value}");
    assert_eq!(value["summary"]["stable_pass"], 1, "value: {value}");
    assert_eq!(value["summary"]["flaky"], 1, "value: {value}");
    assert_eq!(value["summary"]["stable_fail"], 0, "value: {value}");
    assert_eq!(
        value["summary"]["total_attempts"], 3,
        "the passing row runs once and the failing row twice: {value}"
    );
}

#[test]
fn repeat_failures_is_rejected_with_checkpoint_and_resume() {
    let dir = TempDir::new("repeat-failures-checkpoint");
    let case = dir.write("a.yaml", "name: A\nsteps:\n  - unknown.step: {}\n");
    let rows = dir.write("rows.csv", "id\n1\n");
    let checkpoint = dir.path().join("ckpt.jsonl");

    let with_checkpoint = run_da(&[
        "run",
        path_str(&case),
        "--data",
        path_str(&rows),
        "--checkpoint",
        path_str(&checkpoint),
        "--repeat-failures",
        "3",
    ]);
    assert_eq!(
        exit_code(&with_checkpoint),
        Some(2),
        "stderr: {}",
        stderr(&with_checkpoint)
    );
    assert!(
        stderr(&with_checkpoint).contains("--repeat-failures"),
        "stderr: {}",
        stderr(&with_checkpoint)
    );
}
