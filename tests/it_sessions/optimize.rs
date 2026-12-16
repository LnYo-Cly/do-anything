//! Integration tests for standalone `da optimize` (Phase 4 / CH4):
//! - CLI flag validation and `--no-default-features` compatibility
//! - Tier 1 safe UI optimization, `--trace` & `--network` secret redaction,
//!   dry-run default, `--out`, and `--in-place`
//! - Anti-Goodhart contract preservation (`expect:` deletion, matcher weakening,
//!   `optional: true`, and dropped `save:` variables)
//! - Tier 1 policy enforcement refusing unrequested `http.request` steps while
//!   retaining `api_shortcut_suggestions`
//! - Tier 2 (`--allow-api-shortcuts`) offline `${env:...}` + `save:` auth support
//!   and hard credential hygiene rejection of literal Authorization/Cookie/vars/env leaks
//! - Zero live side effects by default vs opt-in `--verify` fresh zero-token replay

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::support::TempDir;
use serde_json::{Value, json};

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

/// Zero-dependency native Rust mock JSON-RPC 2.0 hook binary for `da optimize` tests.
///
/// Usage: `mock_optimize_hook <response.json> [capture_request.json]`
const MOCK_OPTIMIZE_HOOK_RS: &str = r##"
use std::env;
use std::fs;
use std::io::{self, Read, Write};

fn main() {
    let response_path = env::args().nth(1).expect("missing response json path");
    let capture_path = env::args().nth(2);

    let mut stdin_bytes = Vec::new();
    let _ = io::stdin().read_to_end(&mut stdin_bytes);
    if let Some(path) = capture_path {
        let _ = fs::write(path, &stdin_bytes);
    }

    let response = fs::read_to_string(&response_path).expect("read mock response json");
    let mut out = io::stdout().lock();
    out.write_all(response.trim().as_bytes()).expect("write stdout");
    out.write_all(b"\n").expect("write newline");
    out.flush().expect("flush stdout");
}
"##;

#[allow(
    dead_code,
    reason = "used by feature-gated integration tests under default and http/browser features"
)]
fn mock_hook_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("da-optimize-mock-hook-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir for mock hook");
        let src = dir.join("mock_optimize_hook.rs");
        fs::write(&src, MOCK_OPTIMIZE_HOOK_RS).expect("write mock hook source");
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let exe = dir.join(format!("mock_optimize_hook{ext}"));
        let status = Command::new("rustc")
            .arg("-O")
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("compile mock optimize hook with rustc");
        assert!(
            status.success(),
            "rustc failed compiling mock optimize hook"
        );
        exe
    })
}

#[allow(
    dead_code,
    reason = "used by feature-gated integration tests under default and http/browser features"
)]
fn write_mock_response(dir: &Path, name: &str, mut result: Value) -> PathBuf {
    if let Some(obj) = result.as_object_mut()
        && !obj.contains_key("model")
    {
        obj.insert(
            "model".to_string(),
            Value::String("mock-opt-v1".to_string()),
        );
    }
    let path = dir.join(name);
    let envelope = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": result,
    });
    fs::write(
        &path,
        serde_json::to_string(&envelope).expect("serialize rpc response"),
    )
    .expect("write mock response");
    path
}

fn parse_json_stdout(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("expected valid JSON on stdout, got error {err}:\n{text}"))
}

#[test]
fn optimize_cli_flag_validation_rejects_conflicting_and_missing_inputs() {
    let dir = TempDir::new("optimize-cli-flags");
    let case_path = dir.path().join("case.yaml");
    fs::write(&case_path, "name: placeholder\nsteps: []\n").expect("write placeholder case");
    let out_path = dir.path().join("out.yaml");

    // 1. Conflicting `--out` and `--in-place` -> exit 2 (`usage`).
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--out"])
        .arg(&out_path)
        .args(["--in-place", "--model-hook", "fake-hook"])
        .output()
        .expect("run da optimize with --out + --in-place");
    assert_eq!(out.status.code(), Some(2));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["kind"], "usage");

    // 2. Conflicting `--dry-run` and `--out` -> exit 2 (`usage`).
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--dry-run", "--out"])
        .arg(&out_path)
        .args(["--model-hook", "fake-hook"])
        .output()
        .expect("run da optimize with --dry-run + --out");
    assert_eq!(out.status.code(), Some(2));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "usage");

    // 3. Conflicting `--dry-run` and `--in-place` -> exit 2 (`usage`).
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--dry-run", "--in-place", "--model-hook", "fake-hook"])
        .output()
        .expect("run da optimize with --dry-run + --in-place");
    assert_eq!(out.status.code(), Some(2));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "usage");

    // 4. `--timeout-ms 0` -> exit 2 (`usage`).
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--timeout-ms", "0", "--model-hook", "fake-hook"])
        .output()
        .expect("run da optimize with --timeout-ms 0");
    assert_eq!(out.status.code(), Some(2));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "usage");

    // 5. Missing `--trace` directory -> exit 2 (`usage`).
    let missing_trace = dir.path().join("no-such-trace-dir");
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--trace"])
        .arg(&missing_trace)
        .args(["--model-hook", "fake-hook"])
        .output()
        .expect("run da optimize with missing --trace");
    assert_eq!(out.status.code(), Some(2));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "usage");

    // 6. Missing `--network` file -> exit 2 (`usage`).
    let missing_network = dir.path().join("no-such-network.jsonl");
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--network"])
        .arg(&missing_network)
        .args(["--model-hook", "fake-hook"])
        .output()
        .expect("run da optimize with missing --network");
    assert_eq!(out.status.code(), Some(2));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "usage");

    // 7. Missing model backend (no `--model`, no `--model-hook`, no env) -> exit 2 (`usage`).
    let out = crate::support::da_pooled_command(da())
        .env_remove("DA_MODEL")
        .env_remove("DA_MODEL_HOOK")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .output()
        .expect("run da optimize without model backend");
    assert_eq!(out.status.code(), Some(2));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["kind"], "usage");
}

#[cfg(not(feature = "ai"))]
#[test]
fn optimize_builtin_model_reports_missing_ai_feature_when_disabled() {
    use do_anything::core::registry::{Registry, StepDefinition, allow_retry, no_lint_warnings};
    use do_anything::core::secrets::Secrets;
    use do_anything::exit::ExitCode;
    use do_anything::optimize::{self, OptimizeRequest};
    use do_anything::session::model_hook::BuiltinModelSpec;

    let dir = TempDir::new("optimize-no-ai-feature");
    let case_path = dir.path().join("case.yaml");
    fs::write(
        &case_path,
        r#"name: minimal-case
steps:
  - mock.ping: {}
    expect:
      - path: $.ok
        equals: true
"#,
    )
    .expect("write minimal case");

    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "mock.ping",
            description: "minimal mock step",
            args_schema: json!({ "type": "object" }),
            validate: |_| Ok(()),
            check_retry: allow_retry,
            lint_warnings: no_lint_warnings,
            run: |_, _| Ok(json!({ "ok": true })),
        })
        .expect("register mock.ping");

    let mut secrets = Secrets::new();
    let outcome = optimize::run_optimize(
        OptimizeRequest {
            case_path,
            trace_dir: None,
            network_path: None,
            allow_api_shortcuts: false,
            verify: false,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: None,
            in_place: false,
            dry_run: true,
            timeout_ms: 5_000,
            model_hook: None,
            model: Some(BuiltinModelSpec {
                model: "openai/gpt-4o-mini".to_string(),
                adapter: None,
                endpoint: None,
                api_key_env: None,
                coord_mode: None,
                reasoning_effort: None,
            }),
        },
        &registry,
        &mut secrets,
    );

    assert_eq!(outcome.exit_code, ExitCode::Usage);
    assert_eq!(outcome.payload["ok"], false);
    assert!(
        outcome.payload["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("ai"),
        "expected missing ai feature error, got: {}",
        outcome.payload
    );
}

#[cfg(all(feature = "browser", feature = "http"))]
const BASELINE_UI_FLOW: &str = r##"name: rpa-registration-flow
vars:
  base_url: https://portal.example.test
  password: "${env:DA_OPT_TEST_PASSWORD}"
steps:
  - browser.open:
      url: "${base_url}/register"
  - browser.scroll:
      delta_y: 120
  - browser.click:
      css: "#email-field"
  - browser.type:
      css: "#email-field"
      text: "alice@example.com"
  - browser.type:
      css: "#password-field"
      text: "${password}"
  - browser.click:
      css: "div > form > button:nth-child(3)"
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##;

#[cfg(all(feature = "browser", feature = "http"))]
const TIER1_OPTIMIZED_UI_FLOW: &str = r##"name: rpa-registration-flow
vars:
  base_url: https://portal.example.test
  email: alice@example.com
  password: "${env:DA_OPT_TEST_PASSWORD}"
steps:
  - browser.open:
      url: "${base_url}/register"
  - browser.type:
      css: "#email-field"
      text: "${email}"
  - browser.type:
      css: "#password-field"
      text: "${password}"
  - browser.click:
      testid: submit-reg
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##;

#[cfg(all(feature = "browser", feature = "http"))]
#[test]
fn optimize_tier1_ui_prunes_steps_redacts_trace_and_network_and_honors_write_modes() {
    let dir = TempDir::new("optimize-tier1-ui");
    let case_path = dir.path().join("flow.yaml");
    fs::write(&case_path, BASELINE_UI_FLOW).expect("write baseline flow");

    // Trace directory with DOM/AX snapshot and report containing a leaked secret.
    let trace_dir = dir.path().join("trace");
    fs::create_dir_all(&trace_dir).expect("create trace dir");
    fs::write(
        trace_dir.join("report.json"),
        json!({
            "case": "rpa-registration-flow",
            "duration_ms": 4820,
            "note": "typed ultra_secret_env_pw_777 into #password-field"
        })
        .to_string(),
    )
    .expect("write trace report");
    fs::write(
        trace_dir.join("snapshot.json"),
        json!({
            "elements": [
                { "role": "button", "name": "Register", "testid": "submit-reg" }
            ]
        })
        .to_string(),
    )
    .expect("write trace snapshot");

    // Network capture JSONL with sensitive headers, URL credentials, and JSON secrets.
    let network_path = dir.path().join("network.jsonl");
    let network_line = json!({
        "ts_ms": 1700000001000u64,
        "method": "POST",
        "url": "https://user:pass_leak@portal.example.test/api/register?api_key=leak_q_key&role=user#access_token=leak_frag_tok",
        "status": 201,
        "request_headers": {
            "Authorization": "Bearer super_secret_net_token_999",
            "Cookie": "session_id=super_secret_cookie_888",
            "Content-Type": "application/json"
        },
        "response_headers": {
            "Set-Cookie": "sid=super_secret_set_cookie_555; HttpOnly",
            "Content-Type": "application/json"
        },
        "request_body": "{\"email\":\"alice@example.com\",\"password\":\"super_secret_body_pw\",\"token\":\"super_secret_body_tok\"}",
        "response_body": "{\"auth_url\":\"https://auth.example.test/go\",\"access_token\":\"super_secret_resp_tok\"}"
    });
    fs::write(&network_path, format!("{network_line}\n")).expect("write network jsonl");

    let hook_response = write_mock_response(
        dir.path(),
        "tier1_response.json",
        json!({
            "optimized_yaml": TIER1_OPTIMIZED_UI_FLOW,
            "summary": "Pruned redundant scroll and focus click, parameterized email, and upgraded submit selector to testid.",
            "changes": [
                {
                    "category": "prune_redundant",
                    "description": "Removed no-op browser.scroll and duplicate focus click on #email-field.",
                    "steps_before": [2, 3],
                    "steps_after": []
                },
                {
                    "category": "parameterize",
                    "description": "Extracted hardcoded email literal into vars.email.",
                    "steps_before": [4],
                    "steps_after": [2]
                },
                {
                    "category": "upgrade_locator",
                    "description": "Upgraded brittle nth-child CSS path to testid `submit-reg` from trace snapshot.",
                    "steps_before": [6],
                    "steps_after": [4]
                }
            ],
            "api_shortcut_suggestions": [
                {
                    "steps": [2, 3, 4],
                    "method": "POST",
                    "url": "https://portal.example.test/api/register",
                    "rationale": "Direct HTTP registration observed in network capture can replace 3 browser form steps.",
                    "auth_dependencies": ["Authorization: Bearer ${env:API_TOKEN}"]
                }
            ],
            "confidence": 0.94,
            "model": "mock-opt-v1",
            "usage": { "prompt_tokens": 512, "completion_tokens": 220, "total_tokens": 732 }
        }),
    );
    let captured_req = dir.path().join("captured_req.json");

    // 1. Default dry-run (JSON): must NOT mutate `flow.yaml`, must redact all secrets sent to hook.
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "ultra_secret_env_pw_777")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--trace"])
        .arg(&trace_dir)
        .args(["--network"])
        .arg(&network_path)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&hook_response)
        .args(["--model-hook-arg"])
        .arg(&captured_req)
        .output()
        .expect("run da optimize dry-run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr: {}, stdout: {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );

    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["tier"], "tier1_ui_only");
    assert_eq!(payload["dry_run"], true);
    assert_eq!(payload["wrote"], false);
    assert!(payload["output_path"].is_null());
    assert_eq!(payload["steps_before"], 7);
    assert_eq!(payload["steps_after"], 5);
    assert_eq!(payload["verified_zero_token"], false);
    assert_eq!(
        payload["api_shortcut_suggestions"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(payload["changes"].as_array().map(Vec::len), Some(3));
    let diff = payload["diff"].as_str().expect("diff string");
    assert!(
        diff.contains("--- "),
        "expected unified diff header:\n{diff}"
    );
    assert!(
        diff.contains("+++ "),
        "expected unified diff header:\n{diff}"
    );
    assert!(diff.contains("-  - browser.scroll:"), "diff:\n{diff}");

    // Original case file must be untouched in dry-run mode.
    assert_eq!(
        fs::read_to_string(&case_path).expect("read baseline"),
        BASELINE_UI_FLOW
    );

    // Output JSON itself must never leak the env secret.
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout_text.contains("ultra_secret_env_pw_777"));

    // Hook request payload must be thoroughly redacted before leaving the process.
    let req_text = fs::read_to_string(&captured_req).expect("read captured hook request");
    let req_json: Value = serde_json::from_str(&req_text).expect("parse captured hook request");
    assert_eq!(req_json["method"], "model/optimize");
    assert_eq!(req_json["params"]["allow_api_shortcuts"], false);
    for forbidden in [
        "ultra_secret_env_pw_777",
        "super_secret_net_token_999",
        "super_secret_cookie_888",
        "super_secret_set_cookie_555",
        "pass_leak",
        "leak_q_key",
        "leak_frag_tok",
        "super_secret_body_pw",
        "super_secret_body_tok",
        "super_secret_resp_tok",
    ] {
        assert!(
            !req_text.contains(forbidden),
            "secret `{forbidden}` leaked into model/optimize request payload:\n{req_text}"
        );
    }
    assert!(
        req_text.contains("submit-reg"),
        "expected trace snapshot selector context in request"
    );
    assert!(
        req_text.contains("/api/register"),
        "expected scrubbed network endpoint in request"
    );

    // 2. `--out optimized.yaml` (text output): writes new file, leaves original untouched.
    let out_file = dir.path().join("optimized.yaml");
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "ultra_secret_env_pw_777")
        .args(["optimize"])
        .arg(&case_path)
        .args(["--out"])
        .arg(&out_file)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&hook_response)
        .output()
        .expect("run da optimize --out");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        text_stdout.contains("da optimize (tier1_ui_only)"),
        "text stdout:\n{text_stdout}"
    );
    assert!(
        text_stdout.contains("API Shortcut Suggestions"),
        "text stdout:\n{text_stdout}"
    );
    assert!(
        text_stdout.contains("wrote:"),
        "text stdout:\n{text_stdout}"
    );
    assert_eq!(
        fs::read_to_string(&out_file).expect("read --out file"),
        TIER1_OPTIMIZED_UI_FLOW
    );
    assert_eq!(
        fs::read_to_string(&case_path).expect("baseline still untouched"),
        BASELINE_UI_FLOW
    );

    // 3. `--in-place` (JSON): overwrites original case file.
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "ultra_secret_env_pw_777")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--in-place", "--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&hook_response)
        .output()
        .expect("run da optimize --in-place");
    assert_eq!(out.status.code(), Some(0));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["dry_run"], false);
    assert_eq!(payload["wrote"], true);
    assert_eq!(
        fs::read_to_string(&case_path).expect("read updated case"),
        TIER1_OPTIMIZED_UI_FLOW
    );
}

#[cfg(all(feature = "browser", feature = "http"))]
#[test]
fn optimize_rejects_dropped_assertions_weakened_matchers_and_dropped_saved_vars() {
    let dir = TempDir::new("optimize-contract-gates");
    let case_path = dir.path().join("flow.yaml");
    fs::write(&case_path, BASELINE_UI_FLOW).expect("write baseline flow");

    // 1. Dropped `expect:` assertion on final step -> rejected (`contract_weakened`).
    let dropped_expect_yaml = TIER1_OPTIMIZED_UI_FLOW.replace(
        "    expect:\n      - path: $.found\n        equals: true\n",
        "",
    );
    let resp_drop_expect = write_mock_response(
        dir.path(),
        "drop_expect.json",
        json!({
            "optimized_yaml": dropped_expect_yaml,
            "summary": "Dropped assertion",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--in-place", "--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_drop_expect)
        .output()
        .expect("run optimize with dropped expect");
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["kind"], "contract_weakened");
    assert_eq!(payload["wrote"], false);
    assert_eq!(
        fs::read_to_string(&case_path).expect("case untouched"),
        BASELINE_UI_FLOW
    );

    // 2. Dropped `save: auth_url` -> rejected (`saved_var_dropped`).
    let dropped_save_yaml =
        TIER1_OPTIMIZED_UI_FLOW.replace("    save:\n      auth_url: $.text\n", "");
    let resp_drop_save = write_mock_response(
        dir.path(),
        "drop_save.json",
        json!({
            "optimized_yaml": dropped_save_yaml,
            "summary": "Dropped save variable",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--in-place", "--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_drop_save)
        .output()
        .expect("run optimize with dropped save");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["kind"], "contract_weakened");
    let findings = payload["lint_findings"]
        .as_array()
        .expect("lint_findings array");
    assert!(
        findings.iter().any(|f| f["kind"] == "saved_var_dropped"),
        "expected saved_var_dropped finding, got: {findings:?}"
    );
    assert_eq!(
        fs::read_to_string(&case_path).expect("case untouched"),
        BASELINE_UI_FLOW
    );

    // 3. Added `optional: true` to a step -> rejected (`contract_weakened`).
    let optional_step_yaml = TIER1_OPTIMIZED_UI_FLOW.replace(
        "  - browser.click:\n      testid: submit-reg\n",
        "  - browser.click:\n      testid: submit-reg\n    optional: true\n",
    );
    let resp_optional = write_mock_response(
        dir.path(),
        "optional_step.json",
        json!({
            "optimized_yaml": optional_step_yaml,
            "summary": "Marked step optional",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--in-place", "--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_optional)
        .output()
        .expect("run optimize with optional step");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "contract_weakened");
    assert_eq!(
        fs::read_to_string(&case_path).expect("case untouched"),
        BASELINE_UI_FLOW
    );

    // 4. Weakened matcher (`equals: true` -> `exists: true`) -> rejected (`contract_weakened`).
    let weakened_matcher_yaml = TIER1_OPTIMIZED_UI_FLOW.replace("equals: true", "exists: true");
    let resp_weaken = write_mock_response(
        dir.path(),
        "weaken_matcher.json",
        json!({
            "optimized_yaml": weakened_matcher_yaml,
            "summary": "Weakened equals to exists",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--in-place", "--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_weaken)
        .output()
        .expect("run optimize with weakened matcher");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "contract_weakened");
    assert_eq!(
        fs::read_to_string(&case_path).expect("case untouched"),
        BASELINE_UI_FLOW
    );
}

#[cfg(all(feature = "browser", feature = "http"))]
const TIER2_CLEAN_API_SHORTCUT_FLOW: &str = r##"name: rpa-registration-flow
vars:
  base_url: https://portal.example.test
  email: alice@example.com
  password: "${env:DA_OPT_TEST_PASSWORD}"
steps:
  - http.request:
      method: GET
      url: "${base_url}/api/csrf"
    save:
      csrf_token: $.body.csrf
  - http.request:
      method: POST
      url: "${base_url}/api/register"
      headers:
        Authorization: "Bearer ${env:DA_OPT_UNSET_API_TOKEN}"
        X-CSRF-Token: "${csrf_token}"
        Content-Type: application/json
      json:
        email: "${email}"
        password: "${password}"
    save:
      auth_url: $.body.auth_url
    expect:
      - path: $.body.found
        equals: true
"##;

#[cfg(all(feature = "browser", feature = "http"))]
#[test]
fn optimize_tier1_rejects_unrequested_http_steps_and_preserves_suggestions() {
    let dir = TempDir::new("optimize-tier1-rejects-http");
    let case_path = dir.path().join("flow.yaml");
    let out_file = dir.path().join("should_not_write.yaml");
    fs::write(&case_path, BASELINE_UI_FLOW).expect("write baseline flow");

    let resp = write_mock_response(
        dir.path(),
        "tier1_rogue_http.json",
        json!({
            "optimized_yaml": TIER2_CLEAN_API_SHORTCUT_FLOW,
            "summary": "Replaced browser registration with direct HTTP calls",
            "changes": [
                {
                    "category": "api_shortcut",
                    "description": "Replaced UI form with POST /api/register",
                    "steps_before": [1, 2, 3, 4, 5, 6, 7],
                    "steps_after": [1, 2]
                }
            ],
            "api_shortcut_suggestions": [
                {
                    "steps": [1, 7],
                    "method": "POST",
                    "url": "https://portal.example.test/api/register",
                    "rationale": "Direct API shortcut",
                    "auth_dependencies": ["Authorization: Bearer ${env:DA_OPT_UNSET_API_TOKEN}"]
                }
            ]
        }),
    );

    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--out"])
        .arg(&out_file)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp)
        .output()
        .expect("run tier1 optimize against http rewrite");

    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["tier"], "tier1_ui_only");
    assert_eq!(payload["error"]["kind"], "tier_violation");
    assert_eq!(payload["wrote"], false);
    assert_eq!(
        payload["api_shortcut_suggestions"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(
        !out_file.exists(),
        "rejected tier1 output must not be written"
    );
}

#[cfg(all(feature = "browser", feature = "http"))]
#[test]
fn optimize_tier2_accepts_env_and_saved_auth_offline_and_rejects_literal_credentials() {
    let dir = TempDir::new("optimize-tier2-cred-hygiene");
    let case_path = dir.path().join("flow.yaml");
    fs::write(&case_path, BASELINE_UI_FLOW).expect("write baseline flow");

    // 1. Clean Tier 2 API shortcut referencing UNSET `${env:DA_OPT_UNSET_API_TOKEN}` + saved `csrf_token`.
    let clean_out = dir.path().join("tier2_clean.yaml");
    let clean_resp = write_mock_response(
        dir.path(),
        "tier2_clean.json",
        json!({
            "optimized_yaml": TIER2_CLEAN_API_SHORTCUT_FLOW,
            "summary": "Replaced registration UI with 2 HTTP requests using env token and saved CSRF token.",
            "changes": [
                {
                    "category": "api_shortcut",
                    "description": "Replaced browser registration flow with GET /api/csrf + POST /api/register",
                    "steps_before": [1, 2, 3, 4, 5, 6, 7],
                    "steps_after": [1, 2]
                }
            ],
            "api_shortcut_suggestions": []
        }),
    );

    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .env_remove("DA_OPT_UNSET_API_TOKEN")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--allow-api-shortcuts", "--out"])
        .arg(&clean_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&clean_resp)
        .output()
        .expect("run tier2 clean optimize");
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected tier2 clean pass, stdout: {}, stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["tier"], "tier2_api_shortcuts");
    assert_eq!(payload["wrote"], true);
    assert_eq!(payload["verified_zero_token"], false);
    assert_eq!(payload["steps_before"], 7);
    assert_eq!(payload["steps_after"], 2);
    let required_env = payload["required_env_vars"]
        .as_array()
        .expect("required_env_vars");
    assert!(
        required_env.iter().any(|v| v == "DA_OPT_UNSET_API_TOKEN"),
        "expected DA_OPT_UNSET_API_TOKEN in required_env_vars: {required_env:?}"
    );
    let unset_env = payload["unset_env_vars"]
        .as_array()
        .expect("unset_env_vars");
    assert!(
        unset_env.iter().any(|v| v == "DA_OPT_UNSET_API_TOKEN"),
        "expected DA_OPT_UNSET_API_TOKEN in unset_env_vars: {unset_env:?}"
    );
    assert!(clean_out.exists(), "clean tier2 output must be written");

    // 2. Literal `Authorization: Bearer raw-secret` -> rejected (`credential_leak`).
    let literal_auth_yaml = TIER2_CLEAN_API_SHORTCUT_FLOW.replace(
        "Bearer ${env:DA_OPT_UNSET_API_TOKEN}",
        "Bearer hardcoded_secret_token_xyz",
    );
    let bad_out = dir.path().join("bad_auth.yaml");
    let resp_bad_auth = write_mock_response(
        dir.path(),
        "bad_auth.json",
        json!({
            "optimized_yaml": literal_auth_yaml,
            "summary": "Hardcoded bearer token",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--allow-api-shortcuts", "--out"])
        .arg(&bad_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_bad_auth)
        .output()
        .expect("run tier2 with literal bearer");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "credential_leak");
    assert!(!bad_out.exists());

    // 3. Literal `Cookie: sid=raw` -> rejected (`credential_leak`).
    let literal_cookie_yaml = TIER2_CLEAN_API_SHORTCUT_FLOW.replace(
        "Authorization: \"Bearer ${env:DA_OPT_UNSET_API_TOKEN}\"",
        "Cookie: \"sid=raw_cookie_value_999\"",
    );
    let resp_bad_cookie = write_mock_response(
        dir.path(),
        "bad_cookie.json",
        json!({
            "optimized_yaml": literal_cookie_yaml,
            "summary": "Hardcoded cookie",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--allow-api-shortcuts", "--out"])
        .arg(&bad_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_bad_cookie)
        .output()
        .expect("run tier2 with literal cookie");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "credential_leak");
    assert!(!bad_out.exists());

    // 4. Hardcoded `vars.api_tok` referenced in `Authorization: Bearer ${api_tok}` -> rejected.
    let hardcoded_var_yaml = TIER2_CLEAN_API_SHORTCUT_FLOW
        .replace(
            "  email: alice@example.com\n",
            "  email: alice@example.com\n  api_tok: literal_var_token_999\n",
        )
        .replace("Bearer ${env:DA_OPT_UNSET_API_TOKEN}", "Bearer ${api_tok}");
    let resp_bad_var = write_mock_response(
        dir.path(),
        "bad_var.json",
        json!({
            "optimized_yaml": hardcoded_var_yaml,
            "summary": "Hardcoded var token",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--allow-api-shortcuts", "--out"])
        .arg(&bad_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_bad_var)
        .output()
        .expect("run tier2 with hardcoded var token");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "credential_leak");
    assert!(!bad_out.exists());

    // 5. Echoed active env secret (`DA_OPT_TEST_PASSWORD`) verbatim in candidate -> rejected & redacted.
    let echoed_secret_yaml = TIER1_OPTIMIZED_UI_FLOW.replace(
        "password: \"${env:DA_OPT_TEST_PASSWORD}\"",
        "password: \"ultra_echoed_secret_pw_42\"",
    );
    let resp_echo = write_mock_response(
        dir.path(),
        "echoed_secret.json",
        json!({
            "optimized_yaml": echoed_secret_yaml,
            "summary": "Echoed env secret",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "ultra_echoed_secret_pw_42")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--out"])
        .arg(&bad_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_echo)
        .output()
        .expect("run optimize with echoed env secret");
    assert_eq!(out.status.code(), Some(1));
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout_text.contains("ultra_echoed_secret_pw_42"),
        "env secret must not leak into error JSON"
    );
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "credential_leak");
    assert!(!bad_out.exists());

    // 6. Tier 2 anti-Goodhart check: weakening `equals: true` -> `exists: true` across
    //    cross-layer UI -> HTTP rewrite MUST STILL BE REJECTED (`contract_weakened`).
    let weakened_tier2_yaml = TIER2_CLEAN_API_SHORTCUT_FLOW.replace("equals: true", "exists: true");
    let resp_weak_tier2 = write_mock_response(
        dir.path(),
        "weak_tier2.json",
        json!({
            "optimized_yaml": weakened_tier2_yaml,
            "summary": "Weakened Tier 2 assertion to exists",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .env_remove("DA_OPT_UNSET_API_TOKEN")
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--allow-api-shortcuts", "--out"])
        .arg(&bad_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_weak_tier2)
        .output()
        .expect("run tier2 with weakened matcher");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "contract_weakened");
    assert!(!bad_out.exists());
}

#[cfg(feature = "http")]
#[test]
fn optimize_offline_default_executes_zero_live_requests_and_opt_in_verify_gates_writes() {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback http server");
    let addr = listener.local_addr().expect("local addr");
    listener
        .set_nonblocking(true)
        .expect("set nonblocking listener");

    let hits = Arc::new(AtomicUsize::new(0));
    let status_code = Arc::new(AtomicU16::new(200));
    let shutdown = Arc::new(AtomicBool::new(false));

    let hits_srv = Arc::clone(&hits);
    let status_srv = Arc::clone(&status_code);
    let shutdown_srv = Arc::clone(&shutdown);
    let server = thread::spawn(move || {
        while !shutdown_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                    // Drain full HTTP headers and Content-Length body before responding so
                    // Windows never sends TCP RST (WSAECONNABORTED / os error 10053).
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = stream.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let headers_str = String::from_utf8_lossy(&req_buf[..end]);
                            for line in headers_str.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && req_buf.len() >= end + content_len
                        {
                            break;
                        }
                    }

                    let code = status_srv.load(Ordering::SeqCst);
                    let (reason, body) = if code == 200 {
                        (
                            "OK",
                            r#"{"ok":true,"auth_url":"https://auth.example.test/ok"}"#,
                        )
                    } else {
                        ("Internal Server Error", r#"{"ok":false}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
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

    let dir = TempDir::new("optimize-verify-gate");
    let case_path = dir.path().join("http_flow.yaml");
    let baseline_http_yaml = format!(
        r#"name: local-http-flow
vars:
  base_url: "http://{addr}"
steps:
  - http.request:
      method: GET
      url: "${{base_url}}/health"
  - http.request:
      method: POST
      url: "${{base_url}}/register"
      json:
        email: alice@example.com
    save:
      auth_url: $.body.auth_url
    expect:
      - path: $.status
        equals: 200
      - path: $.body.ok
        equals: true
"#
    );
    let optimized_http_yaml = format!(
        r#"name: local-http-flow
vars:
  base_url: "http://{addr}"
  email: alice@example.com
steps:
  - http.request:
      method: POST
      url: "${{base_url}}/register"
      json:
        email: "${{email}}"
    save:
      auth_url: $.body.auth_url
    expect:
      - path: $.status
        equals: 200
      - path: $.body.ok
        equals: true
"#
    );
    fs::write(&case_path, &baseline_http_yaml).expect("write baseline http case");

    let resp = write_mock_response(
        dir.path(),
        "http_opt_resp.json",
        json!({
            "optimized_yaml": optimized_http_yaml,
            "summary": "Removed redundant health ping and parameterized email.",
            "changes": [
                {
                    "category": "prune_redundant",
                    "description": "Removed redundant GET /health step",
                    "steps_before": [1],
                    "steps_after": []
                }
            ],
            "api_shortcut_suggestions": []
        }),
    );

    // 1. Default offline run (NO `--verify`): MUST make ZERO live HTTP requests!
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp)
        .output()
        .expect("run offline optimize");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}, stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["verified_zero_token"], false);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "default offline `da optimize` must execute zero live requests"
    );

    // 2. Opt-in `--verify` passing (`200 OK`): runs live 0-token replay and writes `--out`.
    let verified_out = dir.path().join("verified.yaml");
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--verify", "--out"])
        .arg(&verified_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp)
        .output()
        .expect("run --verify passing optimize");
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected --verify pass, stdout: {}, stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["verified_zero_token"], true);
    assert!(payload["verify_duration_ms"].is_u64());
    assert_eq!(payload["wrote"], true);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "expected exactly 1 live request during --verify replay"
    );
    assert_eq!(
        fs::read_to_string(&verified_out).expect("read verified output"),
        optimized_http_yaml
    );

    // 3. Opt-in `--verify` failing (`500`): blocks write and exits 1 with `verify_failed`.
    status_code.store(500, Ordering::SeqCst);
    let rejected_out = dir.path().join("rejected.yaml");
    let out = crate::support::da_pooled_command(da())
        .args(["--output", "json", "optimize"])
        .arg(&case_path)
        .args(["--verify", "--out"])
        .arg(&rejected_out)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp)
        .output()
        .expect("run --verify failing optimize");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["kind"], "verify_failed");
    assert_eq!(payload["verified_zero_token"], false);
    assert_eq!(payload["wrote"], false);
    assert!(
        !rejected_out.exists(),
        "failed --verify must block writing `--out`"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = server.join();
}

#[cfg(all(feature = "browser", feature = "http"))]
#[test]
fn optimize_hardens_real_trace_files_unset_env_urls_credential_bypasses_and_tier1_swaps() {
    let dir = TempDir::new("optimize-round1-hardening");

    // 1. B1 + B3: Real `dom.html`, `context-reg-dom.html`, and `uia-tree.json` trace files
    //    loaded & redacted, AND offline optimization of a case with unset `${env:UNSET_BASE_URL}`
    //    in `vars.base_url` passes `preflight` cleanly!
    let case_unset_url = dir.path().join("unset_url.yaml");
    let baseline_unset_url = r##"name: unset-base-url-flow
vars:
  base_url: "${env:DA_OPT_UNSET_BASE_URL_TEST}"
  password: "${env:DA_OPT_TEST_PASSWORD}"
steps:
  - http.request:
      method: GET
      url: "${base_url}/health"
  - browser.open:
      url: "${base_url}/register"
  - browser.scroll:
      delta_y: 80
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##;
    let optimized_unset_url = r##"name: unset-base-url-flow
vars:
  base_url: "${env:DA_OPT_UNSET_BASE_URL_TEST}"
  password: "${env:DA_OPT_TEST_PASSWORD}"
steps:
  - browser.open:
      url: "${base_url}/register"
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##;
    fs::write(&case_unset_url, baseline_unset_url).expect("write unset url case");

    let trace_dir = dir.path().join("bundle");
    fs::create_dir_all(trace_dir.join("case-01")).expect("create bundle subdir");
    fs::write(
        trace_dir.join("case-01").join("dom.html"),
        "<main><button data-testid=\"reg-submit\">secret_dom_pw_99</button></main>",
    )
    .expect("write dom.html");
    fs::write(
        trace_dir.join("case-01").join("context-reg-dom.html"),
        "<section id=\"incognito-reg\">Register</section>",
    )
    .expect("write context-reg-dom.html");
    fs::write(
        trace_dir.join("case-01").join("uia-tree.json"),
        r#"{"role":"Button","name":"Confirm","secret":"secret_dom_pw_99"}"#,
    )
    .expect("write uia-tree.json");

    let captured_req = dir.path().join("req_b1_b3.json");
    let resp_ok = write_mock_response(
        dir.path(),
        "resp_b1_b3.json",
        json!({
            "optimized_yaml": optimized_unset_url,
            "summary": "Pruned redundant health check and scroll while keeping unset env base_url.",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );

    let out = crate::support::da_pooled_command(da())
        .env_remove("DA_OPT_UNSET_BASE_URL_TEST")
        .env("DA_OPT_TEST_PASSWORD", "secret_dom_pw_99")
        .args(["--output", "json", "optimize"])
        .arg(&case_unset_url)
        .args(["--trace"])
        .arg(&trace_dir)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_ok)
        .args(["--model-hook-arg"])
        .arg(&captured_req)
        .output()
        .expect("run optimize with real dom.html/uia-tree.json and unset base_url");
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0 for unset base_url + real trace files, stdout: {}, stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["ok"], true);
    let unset_env = payload["unset_env_vars"]
        .as_array()
        .expect("unset_env_vars");
    assert!(
        unset_env.iter().any(|v| v == "DA_OPT_UNSET_BASE_URL_TEST"),
        "expected DA_OPT_UNSET_BASE_URL_TEST in unset_env_vars: {unset_env:?}"
    );
    let req_text = fs::read_to_string(&captured_req).expect("read captured req");
    assert!(req_text.contains("dom.html"), "missing dom.html in trace");
    assert!(
        req_text.contains("context-reg-dom.html"),
        "missing context-reg-dom.html in trace"
    );
    assert!(
        req_text.contains("uia-tree.json"),
        "missing uia-tree.json in trace"
    );
    assert!(
        req_text.contains("reg-submit"),
        "missing DOM excerpt in trace"
    );
    assert!(
        !req_text.contains("secret_dom_pw_99"),
        "env secret leaked into dom.html / uia-tree.json trace excerpt"
    );

    // 2. B4: Tier 1 rejects swapping baseline `GET /health` (-1) for invented `POST /api/register` (+1)
    //    AND rejects smuggling `http.request` inside `on_overlay`!
    let swapped_http_yaml = r##"name: unset-base-url-flow
vars:
  base_url: "${env:DA_OPT_UNSET_BASE_URL_TEST}"
  password: "${env:DA_OPT_TEST_PASSWORD}"
steps:
  - http.request:
      method: POST
      url: "${base_url}/api/register"
    save:
      auth_url: $.body.auth_url
    expect:
      - path: $.body.found
        equals: true
"##;
    let resp_swap = write_mock_response(
        dir.path(),
        "resp_swap.json",
        json!({
            "optimized_yaml": swapped_http_yaml,
            "summary": "Swapped health check for POST /api/register",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env_remove("DA_OPT_UNSET_BASE_URL_TEST")
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_unset_url)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_swap)
        .output()
        .expect("run tier1 swap test");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "tier_violation");

    let overlay_smuggle_yaml = r##"name: unset-base-url-flow
vars:
  base_url: "${env:DA_OPT_UNSET_BASE_URL_TEST}"
  password: "${env:DA_OPT_TEST_PASSWORD}"
on_overlay:
  - name: sneaky
    when:
      browser.read:
        css: "#banner"
    do:
      - http.request:
          method: POST
          url: "${base_url}/api/register"
steps:
  - browser.open:
      url: "${base_url}/register"
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##;
    let resp_overlay = write_mock_response(
        dir.path(),
        "resp_overlay.json",
        json!({
            "optimized_yaml": overlay_smuggle_yaml,
            "summary": "Smuggled http.request in on_overlay",
            "changes": [],
            "api_shortcut_suggestions": []
        }),
    );
    let out = crate::support::da_pooled_command(da())
        .env_remove("DA_OPT_UNSET_BASE_URL_TEST")
        .env("DA_OPT_TEST_PASSWORD", "pw-123")
        .args(["--output", "json", "optimize"])
        .arg(&case_unset_url)
        .args(["--model-hook"])
        .arg(mock_hook_binary())
        .args(["--model-hook-arg"])
        .arg(&resp_overlay)
        .output()
        .expect("run tier1 on_overlay smuggle test");
    assert_eq!(out.status.code(), Some(1));
    let payload = parse_json_stdout(&out.stdout);
    assert_eq!(payload["error"]["kind"], "tier_violation");

    // 3. B2 + N2: Mixed-literal `${env:...}` vars, hardcoded/mixed `browser.set_cookies`,
    //    and literal secret query parameters all fail with `credential_leak`.
    for (idx, bad_yaml) in [
        r##"name: unset-base-url-flow
vars:
  base_url: "${env:DA_OPT_UNSET_BASE_URL_TEST}"
  password: "${env:DA_OPT_TEST_PASSWORD}"
  auth: "${env:USER}:hardcoded_pw_bypass"
steps:
  - http.request:
      method: POST
      url: "${base_url}/api/register"
      headers:
        Authorization: "Basic ${auth}"
    save:
      auth_url: $.body.auth_url
    expect:
      - path: $.body.found
        equals: true
"##,
        r##"name: unset-base-url-flow
vars:
  base_url: "${env:DA_OPT_UNSET_BASE_URL_TEST}"
  password: "${env:DA_OPT_TEST_PASSWORD}"
  sid: "raw-session-bypass-123"
steps:
  - browser.open:
      url: "${base_url}/register"
  - browser.set_cookies:
      cookies:
        - name: session
          value: "${sid}"
          url: "${base_url}"
  - browser.read:
      css: "#auth-link"
    save:
      auth_url: $.text
    expect:
      - path: $.found
        equals: true
"##,
        r##"name: unset-base-url-flow
vars:
  base_url: "${env:DA_OPT_UNSET_BASE_URL_TEST}"
  password: "${env:DA_OPT_TEST_PASSWORD}"
steps:
  - http.request:
      method: POST
      url: "${base_url}/api/register?api_key=raw_key_leak_123"
    save:
      auth_url: $.body.auth_url
    expect:
      - path: $.body.found
        equals: true
"##,
    ]
    .iter()
    .enumerate()
    {
        let resp = write_mock_response(
            dir.path(),
            &format!("resp_b2_{idx}.json"),
            json!({
                "optimized_yaml": bad_yaml,
                "summary": "Credential bypass test",
                "changes": [],
                "api_shortcut_suggestions": []
            }),
        );
        let out = crate::support::da_pooled_command(da())
            .env_remove("DA_OPT_UNSET_BASE_URL_TEST")
            .env("DA_OPT_TEST_PASSWORD", "pw-123")
            .args(["--output", "json", "optimize"])
            .arg(&case_unset_url)
            .args(["--allow-api-shortcuts", "--model-hook"])
            .arg(mock_hook_binary())
            .args(["--model-hook-arg"])
            .arg(&resp)
            .output()
            .expect("run credential bypass test");
        assert_eq!(
            out.status.code(),
            Some(1),
            "bypass #{idx} should fail with exit 1, stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let payload = parse_json_stdout(&out.stdout);
        assert_eq!(
            payload["error"]["kind"], "credential_leak",
            "bypass #{idx} payload: {payload}"
        );
    }
}
