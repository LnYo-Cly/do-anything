//! End-to-end tests for explicit opt-in `da run --allow-ai`:
//! - Strict 0-token default refusal without `--allow-ai`
//! - `da lint` validation + warning for `ai.judge` and `ai.extract`
//! - `ai.judge` (pass/fail) and `ai.extract` + `save` + secret redaction
//! - Hard `--ai-max-calls` budget enforcement
//! - Bounded `--on-failure ai-heal` recovery with `healed: true`, `da repair`
//!   hint, usage telemetry, and offline HTML report rendering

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

fn run_da(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(cwd).args(args);
    cmd.env_remove("DA_MODEL");
    cmd.env_remove("DA_MODEL_HOOK");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run da binary")
}

/// Zero-dependency native Rust mock JSON-RPC 2.0 model hook for `--allow-ai` tests.
const MOCK_AI_HOOK_RS: &str = r###"
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};

fn main() {
    let mode = env::args().nth(1).unwrap_or_else(|| "default".to_string());
    let log_path = env::args().nth(2);

    let mut stdin_text = String::new();
    let _ = io::stdin().read_to_string(&mut stdin_text);
    let trimmed = stdin_text.trim();

    let call_num = if let Some(path) = &log_path {
        let prev = fs::read_to_string(path).unwrap_or_default();
        let count = prev.lines().count() + 1;
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{trimmed}");
        }
        count
    } else {
        1
    };

    let response = if trimmed.contains("\"model/judge\"") {
        let secret_echo = env::var("MOCK_SECRET_ECHO").unwrap_or_default();
        if mode == "judge_fail" {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"passed":false,"rationale":"Sold out badge visible instead of red headphones","model":"mock-vlm-1","confidence":0.94,"usage":{{"input_tokens":100,"output_tokens":20,"total_tokens":120}}}}}}"#
            )
        } else {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"passed":true,"rationale":"Verified red headphones {secret_echo}","model":"mock-vlm-1","confidence":0.98,"usage":{{"input_tokens":110,"output_tokens":25,"total_tokens":135}}}}}}"#
            )
        }
    } else if trimmed.contains("\"model/extract\"") {
        let secret_echo = env::var("MOCK_SECRET_ECHO").unwrap_or_default();
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"data":{{"price":79,"currency":"USD","note":"ok {secret_echo}"}},"model":"mock-vlm-1","confidence":0.96,"usage":{{"input_tokens":90,"output_tokens":30,"total_tokens":120}}}}}}"#
        )
    } else if trimmed.contains("\"model/act_step\"") {
        if mode == "heal_click" {
            if call_num == 1 {
                r##"{"jsonrpc":"2.0","id":1,"result":{"status":"continue","summary":"Click renamed submit button #pay-v2","action":{"kind":"step","use":"browser.click","with":{"css":"#pay-v2"}},"model":"mock-healer-1","usage":{"input_tokens":150,"output_tokens":40,"total_tokens":190}}}"##.to_string()
            } else {
                r#"{"jsonrpc":"2.0","id":1,"result":{"status":"done","summary":"Clicked #pay-v2 and completed checkout","model":"mock-healer-1","usage":{"input_tokens":120,"output_tokens":25,"total_tokens":145}}}"#.to_string()
            }
        } else {
            r#"{"jsonrpc":"2.0","id":1,"result":{"status":"failed","summary":"Could not heal","reason":"unrecoverable","model":"mock-healer-1","usage":{"input_tokens":50,"output_tokens":10,"total_tokens":60}}}"#.to_string()
        }
    } else {
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown method"}}"#.to_string()
    };

    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{response}");
    let _ = out.flush();
}
"###;

fn mock_hook_binary() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("da-allow-ai-hook-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create mock hook dir");
        let src = dir.join("mock_hook.rs");
        let bin = dir.join(if cfg!(windows) {
            "mock_hook.exe"
        } else {
            "mock_hook"
        });
        fs::write(&src, MOCK_AI_HOOK_RS).expect("write mock hook source");
        let status = Command::new("rustc")
            .args([
                src.to_str().expect("utf-8"),
                "-o",
                bin.to_str().expect("utf-8"),
            ])
            .status()
            .expect("invoke rustc for mock hook");
        assert!(status.success(), "mock hook must compile");
        bin
    })
}

#[test]
fn default_run_is_strictly_zero_token_and_refuses_ai_steps_and_ai_heal_without_allow_ai() {
    let dir = TempDir::new("allow-ai-gate");
    let log_file = dir.path().join("hook.log");
    let hook = mock_hook_binary();

    let case_path = dir.write(
        "ai-case.yaml",
        r#"
name: AI judge case
steps:
  - ai.judge:
      rubric: "Page shows ok"
      screenshot: false
      evidence:
        status: ok
"#,
    );

    // 1. Plain `da run` refuses `ai.judge` with exit 2.
    let out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "default `da run` must refuse ai.* steps with exit 2, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).expect("usage error JSON");
    assert_eq!(body["ok"], false);
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("--allow-ai")),
        "error must explain --allow-ai: {body}"
    );

    // 2. `--on-failure ai-heal` without `--allow-ai` exits 2.
    let heal_refused = run_da(
        dir.path(),
        &[
            "run",
            "--on-failure",
            "ai-heal",
            case_path.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(heal_refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&heal_refused.stderr).contains("--allow-ai"),
        "stderr={}",
        String::from_utf8_lossy(&heal_refused.stderr)
    );

    // 3. `--model-hook` without `--allow-ai` exits 2 and never spawns the hook.
    let hook_refused = run_da(
        dir.path(),
        &[
            "run",
            "--model-hook",
            hook.to_str().expect("utf-8"),
            "--model-hook-arg",
            "default",
            "--model-hook-arg",
            log_file.to_str().expect("utf-8"),
            case_path.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(hook_refused.status.code(), Some(2));
    assert!(
        !log_file.exists(),
        "model hook must never be invoked without --allow-ai"
    );

    // 4. `--allow-ai` without `--model` or `--model-hook` exits 2.
    let no_model = run_da(
        dir.path(),
        &["run", "--allow-ai", case_path.to_str().expect("utf-8")],
        &[],
    );
    assert_eq!(no_model.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&no_model.stderr).contains("--model"),
        "stderr={}",
        String::from_utf8_lossy(&no_model.stderr)
    );
}

#[cfg(feature = "ai")]
#[test]
fn lint_validates_ai_steps_without_allow_ai_and_emits_runtime_warning() {
    let dir = TempDir::new("allow-ai-lint");
    let valid = dir.write(
        "valid.yaml",
        r#"
name: Valid AI case
steps:
  - ai.judge:
      rubric: "Shows confirmation"
  - ai.extract:
      query: "Extract price"
    save:
      price: $.data.price
"#,
    );
    let out = run_da(
        dir.path(),
        &["--output", "json", "lint", valid.to_str().expect("utf-8")],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "valid ai.* steps must pass lint, stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let val: Value = serde_json::from_slice(&out.stdout).expect("valid lint JSON");
    let warnings = val["warnings"].as_array().expect("lint warnings array");
    assert!(
        warnings.len() >= 2
            && warnings.iter().all(|w| {
                w["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("--allow-ai"))
            }),
        "da lint must warn that ai.* steps require --allow-ai: {val}"
    );

    let invalid = dir.write(
        "invalid.yaml",
        r#"
name: Invalid AI case
steps:
  - ai.judge:
      rubric: "   "
"#,
    );
    let bad = run_da(
        dir.path(),
        &["--output", "json", "lint", invalid.to_str().expect("utf-8")],
        &[],
    );
    assert_eq!(bad.status.code(), Some(3));
}

#[test]
fn allow_ai_runs_judge_extract_redacts_secrets_aggregates_usage_and_enforces_max_calls() {
    let dir = TempDir::new("allow-ai-exec");
    let log_file = dir.path().join("hook.log");
    let summary_md = dir.path().join("summary.md");
    let hook = mock_hook_binary();

    let case_path = dir.write(
        "extract-and-judge.yaml",
        r#"
name: Extract price and judge visually
vars:
  api_token: "${env:TEST_AI_SECRET}"
steps:
  - ai.judge:
      rubric: "Product shows red headphones"
      screenshot: false
      evidence:
        token: "${api_token}"
  - ai.extract:
      query: "Extract numeric price and currency"
      screenshot: false
      evidence:
        raw: "Total $79 USD"
    expect:
      - path: $.data.price
        equals: 79
      - path: $.data.currency
        equals: USD
    save:
      extracted_price: $.data.price
"#,
    );

    let out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--allow-ai",
            "--model-hook",
            hook.to_str().expect("utf-8"),
            "--model-hook-arg",
            "default",
            "--model-hook-arg",
            log_file.to_str().expect("utf-8"),
            "--ai-max-calls",
            "5",
            "--summary-md",
            summary_md.to_str().expect("utf-8"),
            case_path.to_str().expect("utf-8"),
        ],
        &[
            ("TEST_AI_SECRET", "super-secret-value-999"),
            ("MOCK_SECRET_ECHO", "super-secret-value-999"),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "allow-ai judge+extract must pass.\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        !stdout.contains("super-secret-value-999"),
        "secret leaked in JSON stdout: {stdout}"
    );
    let hook_log = fs::read_to_string(&log_file).expect("read hook log");
    assert!(
        !hook_log.contains("super-secret-value-999"),
        "secret leaked into model hook payload: {hook_log}"
    );

    let json: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["usage"]["calls"], 2);
    assert_eq!(json["usage"]["input_tokens"], 200);
    assert_eq!(json["usage"]["output_tokens"], 55);
    assert_eq!(json["usage"]["total_tokens"], 255);
    assert_eq!(
        json["cases"][0]["steps"][1]["saved"]["extracted_price"],
        "79"
    );

    let md = fs::read_to_string(&summary_md).expect("read summary.md");
    assert!(!md.contains("super-secret-value-999"));
    assert!(
        md.contains("2 calls (255 total tokens: 200 input / 55 output)"),
        "{md}"
    );

    // Hard `--ai-max-calls 1` budget must fail step 2 cleanly without invoking a 2nd hook call.
    let log_cap = dir.path().join("cap.log");
    let capped = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--allow-ai",
            "--model-hook",
            hook.to_str().expect("utf-8"),
            "--model-hook-arg",
            "default",
            "--model-hook-arg",
            log_cap.to_str().expect("utf-8"),
            "--ai-max-calls",
            "1",
            case_path.to_str().expect("utf-8"),
        ],
        &[("TEST_AI_SECRET", "super-secret-value-999")],
    );
    assert_eq!(capped.status.code(), Some(1));
    let cap_json: Value = serde_json::from_slice(&capped.stdout).expect("valid JSON");
    assert_eq!(cap_json["usage"]["calls"], 1);
    assert!(
        cap_json["cases"][0]["steps"][1]["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("--ai-max-calls")),
        "expected budget exhaustion message: {cap_json}"
    );
    assert_eq!(
        fs::read_to_string(&log_cap)
            .expect("read cap log")
            .lines()
            .count(),
        1,
        "hard cap must prevent 2nd external hook process from spawning"
    );

    // Failed `ai.judge` verdict fails the case cleanly with exit 1.
    let fail_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--allow-ai",
            "--model-hook",
            hook.to_str().expect("utf-8"),
            "--model-hook-arg",
            "judge_fail",
            case_path.to_str().expect("utf-8"),
        ],
        &[("TEST_AI_SECRET", "super-secret-value-999")],
    );
    assert_eq!(fail_out.status.code(), Some(1));
    let fail_json: Value = serde_json::from_slice(&fail_out.stdout).expect("valid JSON");
    assert!(
        fail_json["cases"][0]["steps"][0]["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("Sold out badge visible")),
        "judge failure rationale must surface: {fail_json}"
    );
}

#[cfg(feature = "browser")]
#[test]
fn allow_ai_on_failure_ai_heal_recovers_drifted_browser_selector_and_tags_report() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let page = r#"<!doctype html>
<html>
<body>
  <button id="pay-v2" type="button" onclick="document.getElementById('state').textContent='paid'">Pay Now</button>
  <div id="state">pending</div>
</body>
</html>"#;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let server = thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buf = [0_u8; 1024];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        page.len(),
                        page
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let dir = TempDir::new("allow-ai-heal");
    let hook = mock_hook_binary();
    let heal_log = dir.path().join("heal.log");
    let record_dir = dir.path().join("record");
    let report_html = dir.path().join("report.html");

    let case_path = dir.write(
        "drifted.yaml",
        &format!(
            r##"
name: Drifted selector healed by ai-heal
steps:
  - browser.open:
      url: "http://127.0.0.1:{port}/"
  - browser.click:
      css: "#pay-v1-broken"
      timeout_ms: 400
  - browser.read:
      css: "#state"
    expect:
      - path: $.text
        equals: paid
"##
        ),
    );

    let out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--allow-ai",
            "--on-failure",
            "ai-heal",
            "--heal-max-steps",
            "3",
            "--ai-max-calls",
            "5",
            "--model-hook",
            hook.to_str().expect("utf-8"),
            "--model-hook-arg",
            "heal_click",
            "--model-hook-arg",
            heal_log.to_str().expect("utf-8"),
            "--record",
            record_dir.to_str().expect("utf-8"),
            case_path.to_str().expect("utf-8"),
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "ai-heal must recover drifted selector and complete case.\nstdout={stdout}\nstderr={stderr}"
    );

    let json: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["cases"][0]["steps"][1]["healed"], true);
    assert_eq!(json["usage"]["calls"], 2);
    assert_eq!(json["usage"]["total_tokens"], 335);

    // Offline HTML report must show the `healed` chip.
    let rep = run_da(
        dir.path(),
        &[
            "report",
            record_dir.to_str().expect("utf-8"),
            "-o",
            report_html.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(rep.status.code(), Some(0));
    let html = fs::read_to_string(&report_html).expect("read report.html");
    assert!(
        html.contains("<span class=\"chip-warn\">healed</span>"),
        "report.html must display healed badge"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
}
