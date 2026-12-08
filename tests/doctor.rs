//! Integration tests for `da doctor`, `--summary-md`, and `report.html` failure deep links.

#![allow(dead_code)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use serde_json::Value;
use support::TempDir;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .env_remove("DA_MODEL")
        .env_remove("DA_MODEL_HOOK")
        .output()
        .expect("failed to run da binary")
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

const DOCTOR_MOCK_HOOK_RS: &str = r##"
use std::env;
use std::io::{self, Read, Write};
use std::thread;
use std::time::Duration;

fn main() {
    let mut input = String::new();
    let _ = io::stdin().read_to_string(&mut input);
    let mode = env::args().nth(1).unwrap_or_else(|| "ok".to_string());
    match mode.as_str() {
        "sleep" => {
            thread::sleep(Duration::from_secs(5));
        }
        "fail" => {
            let _ = io::stderr().write_all(b"hook failed with secret-probe-key\n");
            std::process::exit(1);
        }
        _ => {
            let reply = r#"{"jsonrpc":"2.0","id":1,"result":{"passed":true,"rationale":"doctor ping ok","confidence":0.99,"model":"mock-doctor-v1","usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16}}}"#;
            let _ = io::stdout().write_all(reply.as_bytes());
            let _ = io::stdout().write_all(b"\n");
        }
    }
}
"##;

fn mock_hook_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("da-doctor-mock-hook-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create mock hook dir");
        let src = dir.join("mock_hook.rs");
        let exe = dir.join(if cfg!(windows) {
            "mock_hook.exe"
        } else {
            "mock_hook"
        });
        fs::write(&src, DOCTOR_MOCK_HOOK_RS).expect("write mock hook source");
        let status = Command::new("rustc")
            .args([
                "-C",
                "debuginfo=0",
                src.to_str().expect("utf8 src"),
                "-o",
                exe.to_str().expect("utf8 exe"),
            ])
            .status()
            .expect("invoke rustc for doctor mock hook");
        assert!(status.success(), "rustc failed to build doctor mock hook");
        exe
    })
    .clone()
}

#[test]
fn doctor_offline_drivers_and_model_checks_return_json_and_text() {
    let dir = TempDir::new("doctor-offline");
    let json_out = run_da(
        dir.path(),
        &[
            "--output", "json", "doctor", "--check", "drivers", "--check", "model",
        ],
    );
    assert_eq!(json_out.status.code(), Some(0));
    let payload = json_stdout(&json_out);
    assert_eq!(payload["ok"], true);
    assert!(payload["version"].is_string());
    assert!(payload["features"].is_array());
    let checks = payload["checks"].as_array().expect("checks array");
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["name"], "drivers");
    assert_eq!(checks[0]["status"], "ok");
    assert_eq!(checks[1]["name"], "model");
    assert_eq!(checks[1]["status"], "ok");

    let text_out = run_da(dir.path(), &["doctor", "--check", "drivers"]);
    assert_eq!(text_out.status.code(), Some(0));
    assert!(stdout(&text_out).contains("[OK] drivers:"));
}

#[test]
fn doctor_rejects_unknown_check_and_verify_without_model() {
    let dir = TempDir::new("doctor-usage");
    let bad_check = run_da(dir.path(), &["doctor", "--check", "bogus"]);
    assert_eq!(bad_check.status.code(), Some(2));
    assert!(stderr(&bad_check).contains("unknown doctor check"));

    let missing_model = run_da(
        dir.path(),
        &["--output", "json", "doctor", "--verify-model"],
    );
    assert_eq!(missing_model.status.code(), Some(2));
    let payload = json_stdout(&missing_model);
    assert_eq!(payload["ok"], false);
}

#[test]
fn doctor_verify_model_with_local_hook_reports_usage_failure_and_timeout() {
    let dir = TempDir::new("doctor-hook");
    let hook = mock_hook_binary();
    let hook_str = hook.to_str().expect("utf8 hook path");

    let ok_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "doctor",
            "--check",
            "model",
            "--verify-model",
            "--model-hook",
            hook_str,
            "--model-hook-arg",
            "ok",
        ],
    );
    assert_eq!(ok_out.status.code(), Some(0), "stderr: {}", stderr(&ok_out));
    let payload = json_stdout(&ok_out);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["checks"][0]["status"], "ok");
    assert_eq!(payload["checks"][0]["usage"]["total_tokens"], 16);
    assert!(payload["checks"][0]["latency_ms"].is_number());

    let fail_out = Command::new(da())
        .current_dir(dir.path())
        .env("DA_DOCTOR_SECRET", "secret-probe-key")
        .env_remove("DA_MODEL")
        .env_remove("DA_MODEL_HOOK")
        .args([
            "--output",
            "json",
            "doctor",
            "--check",
            "model",
            "--verify-model",
            "--model-hook",
            hook_str,
            "--model-hook-arg",
            "fail",
            "--model-hook-arg",
            "${env:DA_DOCTOR_SECRET}",
        ])
        .output()
        .expect("run failing doctor hook");
    assert_eq!(fail_out.status.code(), Some(4));
    let fail_text = stdout(&fail_out);
    assert!(
        !fail_text.contains("secret-probe-key"),
        "secret must be redacted in doctor output: {fail_text}"
    );

    let timeout_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "doctor",
            "--check",
            "model",
            "--verify-model",
            "--timeout-ms",
            "150",
            "--model-hook",
            hook_str,
            "--model-hook-arg",
            "sleep",
        ],
    );
    assert_eq!(timeout_out.status.code(), Some(5));
}

#[cfg(feature = "cli")]
#[test]
fn run_and_report_write_summary_markdown_and_deep_link_anchors() {
    let dir = TempDir::new("summary-md-and-anchors");
    let cases = dir.path().join("cases");
    fs::create_dir_all(&cases).expect("create cases dir");
    fs::write(
        cases.join("01-pass.yaml"),
        format!(
            "name: Passing Case\nsteps:\n  - cli.run:\n      command: '{}'\n      args: [\"--version\"]\n",
            da()
        ),
    )
    .expect("write pass case");
    fs::write(
        cases.join("02-fail.yaml"),
        format!(
            "name: Failing Checkout\nsteps:\n  - cli.run:\n      command: '{}'\n      args: [\"--version\"]\n    expect:\n      - path: $.exit_code\n        equals: 42\n",
            da()
        ),
    )
    .expect("write fail case");

    let evidence = dir.path().join("evidence");
    let run_md = dir.path().join("run-summary.md");
    let run_out = run_da(
        dir.path(),
        &[
            "run",
            "cases",
            "--no-bundle",
            "--record",
            evidence.to_str().expect("utf8 evidence"),
            "--summary-md",
            run_md.to_str().expect("utf8 run md"),
            "--report-link",
            "https://ci.example.test/artifacts/report.html",
        ],
    );
    assert_eq!(run_out.status.code(), Some(1));
    let run_md_text = fs::read_to_string(&run_md).expect("read run-summary.md");
    assert!(
        run_md_text.contains("## do-anything Summary — FAIL"),
        "{run_md_text}"
    );
    assert!(run_md_text.contains("Failing Checkout"), "{run_md_text}");
    assert!(
        run_md_text.contains(
            "[Jump to failure](https://ci.example.test/artifacts/report.html#case=2&step=last-error)"
        ),
        "{run_md_text}"
    );

    let report_md = dir.path().join("report-summary.md");
    let report_out = run_da(
        dir.path(),
        &[
            "report",
            evidence.to_str().expect("utf8 evidence"),
            "--summary-md",
            report_md.to_str().expect("utf8 report md"),
        ],
    );
    assert_eq!(report_out.status.code(), Some(0));
    let report_md_text = fs::read_to_string(&report_md).expect("read report-summary.md");
    assert!(
        report_md_text.contains("[Jump to failure](report.html#case=2&step=last-error)"),
        "{report_md_text}"
    );

    let html = fs::read_to_string(evidence.join("report.html")).expect("read report.html");
    assert!(
        html.contains("data-case-id=\"case-2\""),
        "missing case-2 id"
    );
    assert!(
        html.contains("data-case-slug=\"failing-checkout\""),
        "missing case slug"
    );
    assert!(html.contains("applyHash"), "missing hash router");
    assert!(html.contains("last-error"), "missing last-error handler");
}
