//! Integration tests for standalone `da repair` (Wave 3):
//! locator-only patching, secret placeholder preservation and prompt redaction,
//! assertion-failure refusal, anti-Goodhart `da lint --against` and fragile
//! `at:` fallback refusal, `--max-repairs` cap, zero-call unchanged fast path,
//! and fresh zero-token replay verification.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::support::TempDir;
use do_anything::core::case::{self, LoadedCase};
use do_anything::core::filter::Filters;
use do_anything::core::registry::{
    Registry, StepDefinition, StepError, allow_retry, disallow_retry, no_lint_warnings,
};
use do_anything::core::secrets::Secrets;
use do_anything::core::session::{MaskedViewportCapture, Session, SynthesizedTarget};
use do_anything::core::strength::{self, StrengthCheck};
use do_anything::exit::ExitCode;
use do_anything::repair::{self, RepairRequest};
use do_anything::session::model_hook::ModelHookSpec;
use serde_json::{Value, json};

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

/// Zero-dependency native Rust mock JSON-RPC 2.0 hook binary for `da repair` tests.
const MOCK_REPAIR_HOOK_RS: &str = r##"
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};

fn parse_kv(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

fn main() {
    let cfg_path = env::args().nth(1).expect("missing hook config path");
    let cfg = parse_kv(&fs::read_to_string(&cfg_path).expect("read config"));

    let mut input = String::new();
    io::stdin().read_to_string(&mut input).expect("read stdin");

    if let Some(log_path) = cfg.get("log_file") {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .expect("open log file");
        let _ = writeln!(f, "{}", input.trim());
    }

    let response = if input.contains("\"model/select_ref\"") {
        let selected = if input.contains("Promo code") || input.contains("browser.type") {
            cfg.get("select_type").map(String::as_str).unwrap_or("r_voucher")
        } else {
            cfg.get("select_click").map(String::as_str).unwrap_or("r_complete")
        };
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"ref":"{}","confidence":0.97,"model":"mock-repair-v1","usage":{{"prompt_tokens":120,"completion_tokens":18,"total_tokens":138}}}}}}"#,
            selected
        )
    } else if input.contains("\"model/locate\"") {
        let x = cfg.get("locate_x").map(String::as_str).unwrap_or("200");
        let y = cfg.get("locate_y").map(String::as_str).unwrap_or("150");
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"x":{},"y":{},"confidence":0.95,"model":"mock-locate-v1","usage":{{"prompt_tokens":200,"completion_tokens":20,"total_tokens":220}}}}}}"#,
            x, y
        )
    } else {
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unsupported method"}}"#.to_string()
    };

    let mut out = io::stdout().lock();
    out.write_all(response.as_bytes()).expect("write stdout");
    out.write_all(b"\n").expect("write newline");
    out.flush().expect("flush stdout");
}
"##;

fn mock_hook_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("da-repair-mock-hook-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir for mock hook");
        let src = dir.join("mock_repair_hook.rs");
        fs::write(&src, MOCK_REPAIR_HOOK_RS).expect("write mock hook source");
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let exe = dir.join(format!("mock_repair_hook{ext}"));
        let status = Command::new("rustc")
            .arg("-O")
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("compile mock repair hook with rustc");
        assert!(status.success(), "rustc failed compiling mock repair hook");
        exe
    })
}

fn write_hook_config(dir: &Path, name: &str, lines: &[(&str, String)]) -> PathBuf {
    let path = dir.join(name);
    let body = lines
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, body).expect("write hook config");
    path
}

#[derive(Clone, Default)]
struct FakeUiConfig {
    /// Whether snapshots return v2 candidates or stay empty (forces visual locate).
    expose_snapshot_candidates: bool,
    /// Whether `synthesize_at_point` resolves a DOM locator or returns `None` (canvas).
    point_synthesizes_locator: bool,
    /// Optional secret value reflected into `synthesize_ref` to test secret-leak refusal.
    reflect_secret_in_synth: Option<String>,
    /// Text returned by `browser.read` on `#s7-msg`.
    status_text_override: Option<String>,
    /// Coordinates accepted by `browser.click` with `at:`.
    canvas_target: Option<(i64, i64)>,
}

struct FakeUiSession {
    cfg: FakeUiConfig,
    typed_voucher: String,
    clicked_complete: bool,
}

impl Session for FakeUiSession {
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn snapshot(
        &mut self,
        _scope_ref: Option<&str>,
        _max_depth: Option<usize>,
        _max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        if !self.cfg.expose_snapshot_candidates {
            return Ok(Some(json!({ "elements": [] })));
        }
        Ok(Some(json!({
            "elements": [
                { "ref": "r_voucher", "role": "textbox", "name": "Voucher", "interactive": true },
                { "ref": "r_complete", "role": "button", "name": "Complete Purchase", "interactive": true }
            ]
        })))
    }

    fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
        // Minimal valid 1x1 PNG header bytes.
        let png = vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222,
        ];
        Ok(Some(MaskedViewportCapture {
            png,
            width: 800,
            height: 600,
        }))
    }

    fn synthesize_ref(&mut self, ref_id: &str) -> Result<Option<SynthesizedTarget>, String> {
        if let Some(secret) = &self.cfg.reflect_secret_in_synth {
            return Ok(Some(SynthesizedTarget {
                locator: json!({ "role": "button", "name": format!("Confirm {secret}") }),
                fragile: false,
            }));
        }
        match ref_id {
            "r_voucher" => Ok(Some(SynthesizedTarget {
                locator: json!({ "role": "textbox", "name": "Voucher" }),
                fragile: false,
            })),
            "r_complete" => Ok(Some(SynthesizedTarget {
                locator: json!({ "role": "button", "name": "Complete Purchase" }),
                fragile: false,
            })),
            _ => Ok(None),
        }
    }

    fn synthesize_at_point(
        &mut self,
        _x: f64,
        _y: f64,
    ) -> Result<Option<SynthesizedTarget>, String> {
        if self.cfg.point_synthesizes_locator {
            Ok(Some(SynthesizedTarget {
                locator: json!({ "role": "button", "name": "Complete Purchase" }),
                fragile: false,
            }))
        } else {
            Ok(None)
        }
    }
}

fn build_fake_browser_registry(_cfg: FakeUiConfig) -> Registry {
    let mut reg = Registry::new();

    reg.register(StepDefinition {
        name: "browser.open",
        description: "Opens fake v2 page.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: disallow_retry,
        lint_warnings: no_lint_warnings,
        run: |args, sessions| {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("http://fake/v2");
            let mut cfg = FakeUiConfig {
                expose_snapshot_candidates: !url.contains("no_snapshot=1"),
                point_synthesizes_locator: url.contains("point_synth=1"),
                reflect_secret_in_synth: None,
                status_text_override: None,
                canvas_target: None,
            };
            if let Some(rest) = url.split("reflect=").nth(1) {
                let val = rest.split('&').next().unwrap_or("");
                cfg.reflect_secret_in_synth = Some(val.to_string());
            }
            if let Some(rest) = url.split("status=").nth(1) {
                let val = rest.split('&').next().unwrap_or("");
                cfg.status_text_override = Some(val.to_string());
            }
            if url.contains("canvas=1") {
                cfg.canvas_target = Some((200, 150));
            }
            let _ = sessions.get_or_create("browser", move || {
                Ok(FakeUiSession {
                    cfg,
                    typed_voucher: String::new(),
                    clicked_complete: false,
                })
            });
            Ok(json!({ "url": url, "title": "Checkout v2" }))
        },
    })
    .expect("register browser.open");

    reg.register(StepDefinition {
        name: "browser.type",
        description: "Types into fake v2 textbox.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: disallow_retry,
        lint_warnings: |args| {
            if args.get("at").is_some() {
                vec!["uses explicit coordinates `at`".to_string()]
            } else {
                Vec::new()
            }
        },
        run: |args, sessions| {
            let Some(sess) = sessions
                .get::<FakeUiSession>("browser")
                .map_err(StepError::Environment)?
            else {
                return Err(StepError::Environment("no browser session".to_string()));
            };
            let role = args.get("role").and_then(Value::as_str);
            let name = args.get("name").and_then(Value::as_str);
            if role == Some("textbox") && name == Some("Voucher") {
                let typed = args
                    .get("value")
                    .or_else(|| args.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                sess.typed_voucher = typed.to_string();
                Ok(json!({ "typed": true }))
            } else {
                Err(StepError::Timeout(format!(
                    "no element matched role={role:?} name={name:?}"
                )))
            }
        },
    })
    .expect("register browser.type");

    reg.register(StepDefinition {
        name: "browser.click",
        description: "Clicks fake v2 button or canvas target.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: disallow_retry,
        lint_warnings: |args| {
            if args.get("at").is_some() {
                vec!["uses explicit coordinates `at`".to_string()]
            } else {
                Vec::new()
            }
        },
        run: |args, sessions| {
            let Some(sess) = sessions
                .get::<FakeUiSession>("browser")
                .map_err(StepError::Environment)?
            else {
                return Err(StepError::Environment("no browser session".to_string()));
            };
            if let Some(at) = args.get("at").and_then(Value::as_object) {
                let x = at.get("x").and_then(Value::as_i64).unwrap_or(-1);
                let y = at.get("y").and_then(Value::as_i64).unwrap_or(-1);
                if sess.cfg.canvas_target == Some((x, y)) {
                    sess.clicked_complete = true;
                    return Ok(json!({ "clicked": true }));
                }
                return Err(StepError::Execution(format!(
                    "canvas target missed at ({x}, {y})"
                )));
            }
            let role = args.get("role").and_then(Value::as_str);
            let name = args.get("name").and_then(Value::as_str);
            if role == Some("button") && name == Some("Complete Purchase") {
                sess.clicked_complete = true;
                Ok(json!({ "clicked": true }))
            } else {
                Err(StepError::Timeout(format!(
                    "no element matched role={role:?} name={name:?}"
                )))
            }
        },
    })
    .expect("register browser.click");

    reg.register(StepDefinition {
        name: "browser.read",
        description: "Reads fake status message.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: allow_retry,
        lint_warnings: no_lint_warnings,
        run: |args, sessions| {
            let Some(sess) = sessions
                .get::<FakeUiSession>("browser")
                .map_err(StepError::Environment)?
            else {
                return Err(StepError::Environment("no browser session".to_string()));
            };
            if args.get("css").and_then(Value::as_str) != Some("#s7-msg") {
                return Err(StepError::Timeout("status element not found".to_string()));
            }
            let text = if let Some(override_text) = &sess.cfg.status_text_override {
                override_text.clone()
            } else if sess.clicked_complete {
                format!("Purchased (v2) with {}", sess.typed_voucher)
            } else {
                "Idle".to_string()
            };
            Ok(json!({ "text": text }))
        },
    })
    .expect("register browser.read");

    reg
}

#[test]
fn repair_patches_broken_locators_preserves_secrets_and_passes_lint_against_and_zero_token_replay()
{
    let tmp = TempDir::new("repair-happy");
    let log_file = tmp.path().join("hook.log");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[
            ("log_file", log_file.display().to_string()),
            ("select_type", "r_voucher".to_string()),
            ("select_click", "r_complete".to_string()),
        ],
    );

    let secret_var = "DA_TEST_REPAIR_SECRET_HAPPY";
    let secret_val = "TOPSECRET_COUPON_8821";
    let prev = std::env::var(secret_var).ok();
    // SAFETY: unit test sets a uniquely named test env variable and restores it below.
    // Wait: `#![forbid(unsafe_code)]` is not on integration tests unless crate lints apply,
    // wait — in Rust 2024 `std::env::set_var` is `unsafe`! Avoid `set_var` completely:
    // pass the secret via `Secrets::insert` + `var_overrides` or test CLI via `Command::env`!
    let _ = (secret_var, secret_val, prev);

    // Put a `${env:PATH}`-like real env var? Better: test `${env:...}` via subprocess `Command::env`
    // in the CLI test, and here test `vars:` preservation + `--var` non-baking + `Secrets` redaction!
    let case_path = tmp.path().join("s7-v1.yaml");
    let out_path = tmp.path().join("s7-v2-repaired.yaml");
    fs::write(
        &case_path,
        r##"name: S7 Checkout Drift
tags:
  - checkout
  - web
vars:
  url: http://fake/v1
  coupon: SAVE20
steps:
  - browser.open:
      url: "${url}"
  - browser.type:
      role: textbox
      name: Promo code
      text: "${coupon}"
      clear: true
  - browser.click:
      role: button
      name: Place Order
  - browser.read:
      css: "#s7-msg"
    retry:
      timeout_ms: 1000
      until:
        - path: $.text
          contains: Purchased
    expect:
      - path: $.text
        contains: SAVE20
    save:
      final_msg: $.text
"##,
    )
    .expect("write v1 case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    secrets.record("SAVE20");

    let outcome = repair::run_repair(
        RepairRequest {
            case_path: case_path.clone(),
            var_overrides: vec![("url".to_string(), "http://fake/v2".to_string())],
            overridden_vars: vec!["url".to_string()],
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 5,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "repair failed: {} | payload={}",
        outcome.text,
        outcome.payload
    );
    assert_eq!(outcome.payload["ok"], json!(true));
    assert_eq!(outcome.payload["status"], json!("repaired"));
    assert_eq!(outcome.payload["total_repairs"], json!(2));
    assert_eq!(outcome.payload["model_calls"], json!(2));
    assert_eq!(outcome.payload["lint_against_passed"], json!(true));
    assert_eq!(outcome.payload["verified_zero_token"], json!(true));
    assert_eq!(outcome.payload["wrote"], json!(true));

    // Verify repaired file on disk.
    let repaired_text = fs::read_to_string(&out_path).expect("read repaired yaml");
    assert!(
        repaired_text.contains("name: Voucher"),
        "expected Voucher locator: {repaired_text}"
    );
    assert!(
        repaired_text.contains("name: Complete Purchase"),
        "expected Complete Purchase locator: {repaired_text}"
    );
    assert!(
        repaired_text.contains("url: http://fake/v1"),
        "CLI `--var url=...` override must NOT overwrite `vars:` in file: {repaired_text}"
    );
    assert!(
        repaired_text.contains("text: \"${coupon}\""),
        "typed placeholder must remain unexpanded: {repaired_text}"
    );
    assert!(
        repaired_text.contains("clear: true"),
        "non-locator args must be preserved: {repaired_text}"
    );
    assert!(
        repaired_text.contains("final_msg: \"$.text\""),
        "`save:` must be preserved: {repaired_text}"
    );
    assert!(
        !repaired_text.contains("\r\n"),
        "repaired YAML must use LF line endings"
    );

    // Verify hook log never received the secret value.
    let hook_log = fs::read_to_string(&log_file).expect("read hook log");
    assert!(
        !hook_log.contains("SAVE20"),
        "hook request must not leak secret payload: {hook_log}"
    );

    // Independent `da lint --against` check confirms 0 strength findings.
    let baseline = case::load_file(&case_path).expect("load baseline");
    let candidate = case::load_file(&out_path).expect("load candidate");
    let findings = strength::compare_strength(
        &StrengthCheck {
            baseline_inputs: std::slice::from_ref(&case_path),
            baseline_cases: &[baseline],
            candidate_inputs: std::slice::from_ref(&out_path),
            candidate_cases: &[candidate],
            baseline_hooks: &[],
            candidate_hooks: &[],
            registry: &reg,
            filters: &Filters::default(),
            acknowledged: false,
        },
        &mut secrets,
    );
    assert!(findings.is_empty(), "unexpected findings: {findings:?}");
}

#[test]
fn repair_refuses_assertion_failure_without_modifying_file() {
    let tmp = TempDir::new("repair-assertion");
    let log_file = tmp.path().join("hook.log");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[("log_file", log_file.display().to_string())],
    );
    let case_path = tmp.path().join("case.yaml");
    let out_path = tmp.path().join("repaired.yaml");
    fs::write(
        &case_path,
        r##"name: Assertion Regression
steps:
  - browser.open:
      url: "http://fake/v2?status=BROKEN_BACKEND"
  - browser.read:
      css: "#s7-msg"
    expect:
      - path: $.text
        equals: "Purchased (v2)"
"##,
    )
    .expect("write case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    let outcome = repair::run_repair(
        RepairRequest {
            case_path: case_path.clone(),
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 5,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(outcome.exit_code, ExitCode::TestFailure);
    assert_eq!(outcome.payload["ok"], json!(false));
    assert_eq!(outcome.payload["error"]["kind"], json!("assertion_failed"));
    assert!(
        !out_path.exists(),
        "output must not be written on assertion failure"
    );
    assert!(
        !log_file.exists(),
        "model hook must never be called on assertion failure"
    );
}

#[test]
fn repair_refuses_fragile_at_fallback_for_deterministic_locator() {
    let tmp = TempDir::new("repair-fragile-refused");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[
            ("locate_x", "200".to_string()),
            ("locate_y", "150".to_string()),
        ],
    );
    let case_path = tmp.path().join("case.yaml");
    let out_path = tmp.path().join("repaired.yaml");
    fs::write(
        &case_path,
        r#"name: Deterministic Must Not Downgrade
steps:
  - browser.open:
      url: "http://fake/v2?no_snapshot=1&canvas=1"
  - browser.click:
      role: button
      name: Place Order
"#,
    )
    .expect("write case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    let outcome = repair::run_repair(
        RepairRequest {
            case_path,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 5,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(outcome.exit_code, ExitCode::TestFailure);
    assert_eq!(
        outcome.payload["error"]["kind"],
        json!("fragile_fallback_refused")
    );
    assert!(
        !out_path.exists(),
        "must not write downgraded coordinate case"
    );
}

#[test]
fn repair_allows_at_coordinate_update_when_baseline_already_used_at() {
    let tmp = TempDir::new("repair-canvas-at");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[
            ("locate_x", "200".to_string()),
            ("locate_y", "150".to_string()),
        ],
    );
    let case_path = tmp.path().join("canvas.yaml");
    let out_path = tmp.path().join("canvas-repaired.yaml");
    fs::write(
        &case_path,
        r##"name: Canvas Coordinate Drift
steps:
  - browser.open:
      url: "http://fake/v2?no_snapshot=1&canvas=1"
  - browser.click:
      at:
        x: 10
        y: 10
        viewport:
          width: 800
          height: 600
  - browser.read:
      css: "#s7-msg"
    expect:
      - path: $.text
        contains: Purchased
"##,
    )
    .expect("write canvas case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    let outcome = repair::run_repair(
        RepairRequest {
            case_path,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 5,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "canvas at repair failed: {} | payload={}",
        outcome.text,
        outcome.payload
    );
    assert_eq!(outcome.payload["total_repairs"], json!(1));
    assert_eq!(outcome.payload["lint_against_passed"], json!(true));
    assert_eq!(outcome.payload["verified_zero_token"], json!(true));
    let text = fs::read_to_string(&out_path).expect("read repaired canvas yaml");
    let parsed = case::parse(&text).expect("repaired canvas yaml must parse");
    assert_eq!(parsed.steps[1].args["at"]["x"], json!(200), "got: {text}");
    assert_eq!(parsed.steps[1].args["at"]["y"], json!(150), "got: {text}");
}

#[test]
fn repair_refuses_synthesized_locator_containing_registered_secret() {
    let tmp = TempDir::new("repair-secret-in-dom");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[("select_click", "r_complete".to_string())],
    );
    let case_path = tmp.path().join("case.yaml");
    let out_path = tmp.path().join("repaired.yaml");
    fs::write(
        &case_path,
        r#"name: Secret Reflected In DOM
steps:
  - browser.open:
      url: "http://fake/v2?reflect=ULTRASECRET42"
  - browser.click:
      role: button
      name: Place Order
"#,
    )
    .expect("write case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    secrets.record("ULTRASECRET42");
    let outcome = repair::run_repair(
        RepairRequest {
            case_path,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 5,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(outcome.exit_code, ExitCode::TestFailure);
    assert_eq!(outcome.payload["error"]["kind"], json!("secret_in_locator"));
    assert!(
        !outcome.payload.to_string().contains("ULTRASECRET42"),
        "error payload must redact secret"
    );
    assert!(!out_path.exists());
}

#[test]
fn repair_already_passing_case_makes_zero_model_calls() {
    let tmp = TempDir::new("repair-unchanged");
    let log_file = tmp.path().join("hook.log");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[("log_file", log_file.display().to_string())],
    );
    let case_path = tmp.path().join("passing.yaml");
    let out_path = tmp.path().join("copied.yaml");
    let original = r##"name: Already Passing
steps:
  - browser.open:
      url: "http://fake/v2"
  - browser.type:
      role: textbox
      name: Voucher
      text: SAVE20
  - browser.click:
      role: button
      name: Complete Purchase
  - browser.read:
      css: "#s7-msg"
    expect:
      - path: $.text
        equals: "Purchased (v2) with SAVE20"
"##;
    fs::write(&case_path, original).expect("write passing case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    let outcome = repair::run_repair(
        RepairRequest {
            case_path,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 5,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(outcome.payload["status"], json!("unchanged"));
    assert_eq!(outcome.payload["total_repairs"], json!(0));
    assert_eq!(outcome.payload["model_calls"], json!(0));
    assert!(
        !log_file.exists(),
        "hook must not be invoked when case passes"
    );
    assert_eq!(
        fs::read_to_string(&out_path).expect("read copied"),
        original
    );
}

#[test]
fn repair_enforces_max_repairs_cap() {
    let tmp = TempDir::new("repair-cap");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[
            ("select_type", "r_voucher".to_string()),
            ("select_click", "r_complete".to_string()),
        ],
    );
    let case_path = tmp.path().join("two-broken.yaml");
    let out_path = tmp.path().join("out.yaml");
    fs::write(
        &case_path,
        r#"name: Two Broken Locators
steps:
  - browser.open:
      url: "http://fake/v2"
  - browser.type:
      role: textbox
      name: Promo code
      text: SAVE20
  - browser.click:
      role: button
      name: Place Order
"#,
    )
    .expect("write two-broken case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    let outcome = repair::run_repair(
        RepairRequest {
            case_path,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 1,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(outcome.exit_code, ExitCode::TestFailure);
    assert_eq!(
        outcome.payload["error"]["kind"],
        json!("max_repairs_exceeded")
    );
    assert!(!out_path.exists());
}

#[test]
fn repair_cli_usage_validation_and_help_work() {
    let tmp = TempDir::new("repair-cli");
    let case_path = tmp.path().join("sample.yaml");
    fs::write(&case_path, "name: Sample\nsteps: []\n").expect("write dummy");

    let help = crate::support::da_pooled_command(da())
        .args(["repair", "--help"])
        .output()
        .expect("run da repair --help");
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("--in-place"));
    assert!(stdout.contains("--max-repairs"));
    assert!(stdout.contains("--no-verify"));

    // Missing model config fails fast with usage exit code 2.
    let no_model = crate::support::da_pooled_command(da())
        .args(["--output", "json", "repair"])
        .arg(&case_path)
        .env_remove("DA_MODEL")
        .output()
        .expect("run da repair without model");
    assert_eq!(no_model.status.code(), Some(2));
    let parsed: Value = serde_json::from_slice(&no_model.stdout).expect("parse json");
    assert_eq!(parsed["ok"], json!(false));
    assert_eq!(parsed["error"]["kind"], json!("usage"));

    // Mutually exclusive `--in-place` and `--out` fails with usage exit code 2.
    let conflict = crate::support::da_pooled_command(da())
        .args(["--output", "json", "repair"])
        .arg(&case_path)
        .args(["--in-place", "--out"])
        .arg(tmp.path().join("other.yaml"))
        .args(["--model-hook", "dummy"])
        .output()
        .expect("run da repair conflict");
    assert_eq!(conflict.status.code(), Some(2));
}

#[test]
fn visual_locate_fallback_synthesizes_deterministic_locator_when_snapshot_empty() {
    let tmp = TempDir::new("repair-visual-synth");
    let cfg_path = write_hook_config(
        tmp.path(),
        "hook.cfg",
        &[
            ("locate_x", "200".to_string()),
            ("locate_y", "150".to_string()),
        ],
    );
    let case_path = tmp.path().join("case.yaml");
    let out_path = tmp.path().join("repaired.yaml");
    fs::write(
        &case_path,
        r##"name: Visual To Deterministic Fallback
steps:
  - browser.open:
      url: "http://fake/v2?no_snapshot=1&point_synth=1"
  - browser.click:
      role: button
      name: Place Order
  - browser.read:
      css: "#s7-msg"
    expect:
      - path: $.text
        contains: Purchased
"##,
    )
    .expect("write case");

    let reg = build_fake_browser_registry(FakeUiConfig::default());
    let mut secrets = Secrets::new();
    let outcome = repair::run_repair(
        RepairRequest {
            case_path,
            var_overrides: Vec::new(),
            overridden_vars: Vec::new(),
            out: Some(out_path.clone()),
            in_place: false,
            dry_run: false,
            max_repairs: 5,
            timeout_ms: 10_000,
            verify: true,
            som: false,
            deep_think: false,
            model_hook: Some(ModelHookSpec {
                command: mock_hook_binary().display().to_string(),
                args: vec![cfg_path.display().to_string()],
            }),
            model: None,
            coord_mode: None,
        },
        &reg,
        &mut secrets,
    );

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "visual fallback failed: {} | payload={}",
        outcome.text,
        outcome.payload
    );
    assert_eq!(outcome.payload["repairs"][0]["strategy"], json!("locate"));
    assert_eq!(
        outcome.payload["repairs"][0]["new_locator"],
        json!({ "role": "button", "name": "Complete Purchase" })
    );
    let _ = LoadedCase::new(
        out_path.clone(),
        case::parse(&fs::read_to_string(&out_path).expect("read out")).expect("parse out"),
    );
}
