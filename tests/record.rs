//! Integration tests for `da record`.

mod support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use support::TempDir;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to execute da binary")
}

#[test]
fn record_from_events_coalesces_masks_secrets_and_passes_lint() {
    let temp = TempDir::new("record-from-events");
    let events_file = temp.path().join("events.jsonl");
    let out_yaml = temp.path().join("recorded-login.yaml");

    let jsonl = concat!(
        r##"{"kind":"open","url":"http://127.0.0.1:8080/login"}"##,
        "\n",
        r##"{"kind":"navigate","url":"http://127.0.0.1:8080/login"}"##,
        "\n",
        r##"{"kind":"click","locator":{"testid":"email","css":"#email"},"tag":"input","input_type":"email"}"##,
        "\n",
        r##"{"kind":"fill","locator":{"testid":"email","css":"#email"},"value":"a","sensitive":false}"##,
        "\n",
        r##"{"kind":"fill","locator":{"testid":"email","css":"#email"},"value":"alice@example.com","sensitive":false}"##,
        "\n",
        r##"{"kind":"click","locator":{"css":"#password"},"tag":"input","input_type":"password"}"##,
        "\n",
        r##"{"kind":"fill","locator":{"css":"#password"},"value":"UltraSecret!42","sensitive":true,"secret_hint":"login_password"}"##,
        "\n",
        r##"{"kind":"click","locator":{"css":"#plan"},"tag":"select"}"##,
        "\n",
        r##"{"kind":"select","locator":{"css":"#plan"},"value":"pro","label":"Pro"}"##,
        "\n",
        r##"{"kind":"click","locator":{"role":"button","name":"Sign in","text":"Sign in"},"tag":"button"}"##,
        "\n",
        r##"{"kind":"press","key":"Enter"}"##,
        "\n",
    );
    fs::write(&events_file, jsonl).expect("write events jsonl");

    let output = run_da_in(
        temp.path(),
        &[
            "--output",
            "json",
            "record",
            "--from-events",
            events_file.to_str().expect("utf8"),
            "--name",
            "Recorded Login",
            "--out",
            out_yaml.to_str().expect("utf8"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "da record failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(json["ok"], true);
    assert_eq!(json["raw_events"], 11);
    assert_eq!(json["step_count"], 6);
    assert_eq!(
        json["required_env_vars"],
        serde_json::json!(["LOGIN_PASSWORD"])
    );

    let yaml = fs::read_to_string(&out_yaml).expect("read recorded yaml");
    assert!(!yaml.contains("UltraSecret!42"), "plaintext secret leaked");
    assert!(yaml.contains("${env:LOGIN_PASSWORD}"));
    assert!(yaml.contains("testid: \"email\""));
    assert!(yaml.contains("text: \"alice@example.com\""));
    assert!(yaml.contains("- browser.select:"));
    assert!(yaml.contains("role: \"button\""));

    #[cfg(feature = "browser")]
    {
        let lint = Command::new(da())
            .current_dir(temp.path())
            .env("LOGIN_PASSWORD", "lint-placeholder")
            .args(["--output", "json", "lint", out_yaml.to_str().expect("utf8")])
            .output()
            .expect("failed to execute da lint");
        assert_eq!(
            lint.status.code(),
            Some(0),
            "da lint failed on recorded YAML:\nstdout: {}\nstderr: {}\nyaml:\n{yaml}",
            String::from_utf8_lossy(&lint.stdout),
            String::from_utf8_lossy(&lint.stderr)
        );
        let lint_json: Value = serde_json::from_slice(&lint.stdout).expect("lint json");
        let warnings = lint_json
            .get("warnings")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert_eq!(warnings, 0, "expected 0 lint warnings, got: {lint_json}");
    }
}

#[test]
fn record_cli_rejects_missing_or_conflicting_sources() {
    let temp = TempDir::new("record-usage");

    let missing = run_da_in(temp.path(), &["record"]);
    assert_eq!(missing.status.code(), Some(2));

    let conflict = run_da_in(
        temp.path(),
        &[
            "record",
            "--url",
            "http://127.0.0.1:8080",
            "--from-events",
            "events.jsonl",
        ],
    );
    assert_eq!(conflict.status.code(), Some(2));

    let ctx_url_conflict = run_da_in(
        temp.path(),
        &[
            "record",
            "--url",
            "http://127.0.0.1:8080",
            "--context",
            "reg=incognito:http://127.0.0.1:8080/reg",
        ],
    );
    assert_eq!(ctx_url_conflict.status.code(), Some(2));

    let ctx_connect_conflict = run_da_in(
        temp.path(),
        &[
            "record",
            "--connect",
            "http://127.0.0.1:9222",
            "--context",
            "reg=incognito:http://127.0.0.1:8080/reg",
        ],
    );
    assert_eq!(ctx_connect_conflict.status.code(), Some(2));

    let bad_ctx_spec = run_da_in(
        temp.path(),
        &["record", "--context", "reg=connect:http://127.0.0.1:9222"],
    );
    assert_eq!(bad_ctx_spec.status.code(), Some(2));

    let dup_ctx_name = run_da_in(
        temp.path(),
        &[
            "record",
            "--context",
            "reg=incognito:http://127.0.0.1:8080/a",
            "--context",
            "reg=incognito:http://127.0.0.1:8080/b",
        ],
    );
    assert_eq!(dup_ctx_name.status.code(), Some(2));

    let dup_ctx_profile = run_da_in(
        temp.path(),
        &[
            "record",
            "--context",
            "a=profile:corp|http://127.0.0.1:8080/a",
            "--context",
            "b=profile:corp|http://127.0.0.1:8080/b",
        ],
    );
    assert_eq!(dup_ctx_profile.status.code(), Some(2));

    #[cfg(not(feature = "browser"))]
    {
        let valid_ctx_no_browser = run_da_in(
            temp.path(),
            &[
                "record",
                "--context",
                "reg=incognito:http://127.0.0.1:8080/reg",
            ],
        );
        assert_eq!(valid_ctx_no_browser.status.code(), Some(4));
    }

    let net_from_events_conflict = run_da_in(
        temp.path(),
        &[
            "record",
            "--from-events",
            "events.jsonl",
            "--capture-network",
            "net.jsonl",
        ],
    );
    assert_eq!(net_from_events_conflict.status.code(), Some(2));
}

#[test]
fn record_multi_context_and_dataflow_from_events_passes_lint_with_zero_warnings() {
    let temp = TempDir::new("record-multi-ctx-dataflow");
    let events_file = temp.path().join("multi-events.jsonl");
    let out_yaml = temp.path().join("recorded-rpa.yaml");

    let jsonl = concat!(
        r##"{"kind":"open","context":"reg","incognito":true,"url":"http://127.0.0.1:8080/reg"}"##,
        "\n",
        r##"{"kind":"fill","locator":{"testid":"email"},"value":"user@example.com","sensitive":false}"##,
        "\n",
        r##"{"kind":"fill","locator":{"css":"#reg-password"},"value":"SecretPass!99","sensitive":true,"secret_hint":"reg_password"}"##,
        "\n",
        r##"{"kind":"click","locator":{"role":"button","name":"Register"}}"##,
        "\n",
        r##"{"kind":"open","context":"platform_a","connect":"http://127.0.0.1:9222","url":"http://127.0.0.1:8080/platform"}"##,
        "\n",
        r##"{"kind":"click","locator":{"role":"button","name":"Generate Link"}}"##,
        "\n",
        r##"{"kind":"switch_tab","url_contains":"/auth-popup"}"##,
        "\n",
        r##"{"kind":"copy","locator":{"testid":"auth-link"},"value":"http://127.0.0.1:8080/verify?code=AUTH-9988","hint":"auth_link","sensitive":false}"##,
        "\n",
        r##"{"kind":"read","var_name":"popup_url","field":"url","value":"http://127.0.0.1:8080/auth-popup"}"##,
        "\n",
        r##"{"kind":"switch_context","context":"reg"}"##,
        "\n",
        r##"{"kind":"navigate","url":"http://127.0.0.1:8080/verify?code=AUTH-9988"}"##,
        "\n",
        r##"{"kind":"read","locator":{"testid":"auth-code"},"var_name":"auth_code","field":"text","value":"CERT-CODE-42"}"##,
        "\n",
        r##"{"kind":"open","context":"browser_b","connect":"http://127.0.0.1:9223","url":"http://127.0.0.1:8080/records"}"##,
        "\n",
        r##"{"kind":"fill","locator":{"testid":"cert-input"},"value":"CERT-CODE-42","sensitive":false}"##,
        "\n",
        r##"{"kind":"click","locator":{"role":"button","name":"Save"}}"##,
        "\n",
    );
    fs::write(&events_file, jsonl).expect("write multi events jsonl");

    let output = run_da_in(
        temp.path(),
        &[
            "--output",
            "json",
            "record",
            "--from-events",
            events_file.to_str().expect("utf8"),
            "--name",
            "Recorded Multi-Context RPA",
            "--out",
            out_yaml.to_str().expect("utf8"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "da record failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(json["ok"], true);
    assert_eq!(
        json["required_env_vars"],
        serde_json::json!(["REG_PASSWORD"])
    );

    let yaml = fs::read_to_string(&out_yaml).expect("read recorded rpa yaml");
    assert!(!yaml.contains("SecretPass!99"), "secret leaked:\n{yaml}");
    assert!(yaml.contains("context: \"reg\""), "{yaml}");
    assert!(yaml.contains("incognito: true"), "{yaml}");
    assert!(yaml.contains("- browser.switch_tab:"), "{yaml}");
    assert!(yaml.contains("- browser.switch_context:"), "{yaml}");
    assert!(yaml.contains("auth_link: \"$.text\""), "{yaml}");
    assert!(yaml.contains("popup_url: \"$.url\""), "{yaml}");
    assert!(yaml.contains("url: \"${auth_link}\""), "{yaml}");
    assert!(yaml.contains("auth_code: \"$.text\""), "{yaml}");
    assert!(yaml.contains("text: \"${auth_code}\""), "{yaml}");

    #[cfg(feature = "browser")]
    {
        let lint = Command::new(da())
            .current_dir(temp.path())
            .env("REG_PASSWORD", "lint-placeholder")
            .args(["--output", "json", "lint", out_yaml.to_str().expect("utf8")])
            .output()
            .expect("failed to execute da lint");
        assert_eq!(
            lint.status.code(),
            Some(0),
            "da lint failed on multi-context recorded YAML:\nstdout: {}\nstderr: {}\nyaml:\n{yaml}",
            String::from_utf8_lossy(&lint.stdout),
            String::from_utf8_lossy(&lint.stderr)
        );
        let lint_json: Value = serde_json::from_slice(&lint.stdout).expect("lint json");
        let warnings = lint_json
            .get("warnings")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert_eq!(warnings, 0, "expected 0 lint warnings, got: {lint_json}");
    }
}

#[test]
fn record_desktop_from_events_masks_secrets_and_passes_lint() {
    let temp = TempDir::new("record-desktop-events");
    let events_file = temp.path().join("desktop-events.jsonl");
    let out_yaml = temp.path().join("recorded-desktop.yaml");

    let jsonl = concat!(
        r##"{"kind":"desktop_launch","command":"notepad.exe","args":["notes.txt"],"window_title_contains":"Notepad"}"##,
        "\n",
        r##"{"kind":"desktop_attach","executable":"notepad.exe","title_contains":"Notepad"}"##,
        "\n",
        r##"{"kind":"desktop_click","locator":{"automation_id":"pin_input"}}"##,
        "\n",
        r##"{"kind":"desktop_type","locator":{"automation_id":"pin_input"},"text":"998877","sensitive":true,"secret_hint":"erp_pin"}"##,
        "\n",
        r##"{"kind":"desktop_click","locator":{"role":"button","name":"Save","class_name":"WinBtn","within":{"role":"group","name":"Billing","nth":0},"nth":0}}"##,
        "\n",
        r##"{"kind":"desktop_click","locator":{"ocr":"Approve"}}"##,
        "\n",
        r##"{"kind":"desktop_click","locator":{"image":"templates/ok.png"}}"##,
        "\n",
        r##"{"kind":"desktop_press","key":"Enter"}"##,
        "\n",
        r##"{"kind":"desktop_wait","locator":{"ocr":"Saved"},"state":"visible"}"##,
        "\n",
    );
    fs::write(&events_file, jsonl).expect("write desktop events jsonl");

    let output = run_da_in(
        temp.path(),
        &[
            "--output",
            "json",
            "record",
            "--from-events",
            events_file.to_str().expect("utf8"),
            "--name",
            "Recorded Desktop Flow",
            "--out",
            out_yaml.to_str().expect("utf8"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "da record desktop failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(json["ok"], true);
    assert_eq!(json["raw_events"], 9);
    assert_eq!(json["step_count"], 8);
    assert_eq!(json["required_env_vars"], serde_json::json!(["ERP_PIN"]));

    let yaml = fs::read_to_string(&out_yaml).expect("read recorded desktop yaml");
    assert!(!yaml.contains("998877"), "plaintext desktop secret leaked");
    assert!(yaml.contains("command: \"notepad.exe\""));
    assert!(yaml.contains("window_title_contains: \"Notepad\""));
    assert!(yaml.contains("executable: \"notepad.exe\""));
    assert!(yaml.contains("class_name: \"WinBtn\""));
    assert!(yaml.contains("within:"));
    assert!(yaml.contains("name: \"Billing\""));
    assert!(yaml.contains("nth: 0"));
    assert!(yaml.contains("${env:ERP_PIN}"));

    #[cfg(feature = "desktop")]
    {
        let lint = Command::new(da())
            .current_dir(temp.path())
            .env("ERP_PIN", "lint-placeholder")
            .args(["--output", "json", "lint", out_yaml.to_str().expect("utf8")])
            .output()
            .expect("failed to execute da lint");
        assert_eq!(
            lint.status.code(),
            Some(0),
            "da lint failed on recorded desktop YAML:\nstdout: {}\nstderr: {}\nyaml:\n{yaml}",
            String::from_utf8_lossy(&lint.stdout),
            String::from_utf8_lossy(&lint.stderr)
        );
        let lint_json: Value = serde_json::from_slice(&lint.stdout).expect("lint json");
        let warnings = lint_json
            .get("warnings")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert_eq!(warnings, 0, "expected 0 lint warnings, got: {lint_json}");
    }
}

#[test]
fn record_desktop_read_button_variants_attach_coalescing_and_var_correlation() {
    let temp = TempDir::new("record-desktop-ch3");
    let events_file = temp.path().join("desktop-live-events.jsonl");
    let out_yaml = temp.path().join("desktop-live.yaml");

    let jsonl = concat!(
        r##"{"kind":"desktop_attach","executable":"WeChat.exe","title_contains":"WeChat"}"##,
        "\n",
        r##"{"kind":"desktop_attach","executable":"WeChat.exe","title_contains":"WeChat"}"##,
        "\n",
        r##"{"kind":"desktop_read","locator":{"automation_id":"auth_code_box","role":"Edit"},"field":"value","value":"AUTH-CODE-9921"}"##,
        "\n",
        r##"{"kind":"desktop_click","locator":{"image":"assets/rec-step-1.png"}}"##,
        "\n",
        r##"{"kind":"desktop_attach","executable":"Code.exe","title_contains":"Visual Studio Code"}"##,
        "\n",
        r##"{"kind":"desktop_click","locator":{"role":"ListItem","name":"config.yaml"},"button":"double"}"##,
        "\n",
        r##"{"kind":"desktop_click","locator":{"role":"Edit","name":"Editor"},"button":"right"}"##,
        "\n",
        r##"{"kind":"desktop_type","locator":{"automation_id":"token_input"},"text":"AUTH-CODE-9921"}"##,
        "\n",
        r##"{"kind":"desktop_type","locator":{"role":"Edit","name":"Account Password"},"text":"","sensitive":true,"secret_hint":"DESKTOP_PASSWORD"}"##,
        "\n",
        r##"{"kind":"desktop_press","key":"Ctrl+S"}"##,
        "\n",
    );
    fs::write(&events_file, jsonl).expect("write desktop live jsonl");

    let output = run_da_in(
        temp.path(),
        &[
            "--output",
            "json",
            "record",
            "--from-events",
            events_file.to_str().expect("utf8"),
            "--name",
            "WeChat To VSCode Flow",
            "--out",
            out_yaml.to_str().expect("utf8"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "da record desktop CH3 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    assert_eq!(json["ok"], true);
    assert_eq!(json["raw_events"], 10);
    assert_eq!(json["step_count"], 9);
    assert_eq!(
        json["required_env_vars"],
        serde_json::json!(["DESKTOP_PASSWORD"])
    );

    let yaml = fs::read_to_string(&out_yaml).expect("read ch3 yaml");
    assert_eq!(yaml.matches("executable: \"WeChat.exe\"").count(), 1);
    assert!(
        yaml.contains("desktop.read:"),
        "expected desktop.read:\n{yaml}"
    );
    assert!(
        yaml.contains("auth_code_box: \"$.value\""),
        "expected save value:\n{yaml}"
    );
    assert!(
        yaml.contains("text: \"${auth_code_box}\""),
        "expected var correlation:\n{yaml}"
    );
    assert!(
        !yaml.contains("AUTH-CODE-9921"),
        "raw correlated value should not be hardcoded:\n{yaml}"
    );
    assert!(
        yaml.contains("button: \"double\""),
        "expected double-click button:\n{yaml}"
    );
    assert!(
        yaml.contains("button: \"right\""),
        "expected right-click button:\n{yaml}"
    );
    assert!(
        yaml.contains("path: \"assets/rec-step-1.png\""),
        "expected visual crop path:\n{yaml}"
    );
    assert!(
        yaml.contains("${env:DESKTOP_PASSWORD}"),
        "expected password env var:\n{yaml}"
    );
    assert!(
        yaml.contains("key: \"Ctrl+S\""),
        "expected Ctrl+S shortcut:\n{yaml}"
    );

    #[cfg(feature = "desktop")]
    {
        let lint = Command::new(da())
            .current_dir(temp.path())
            .env("DESKTOP_PASSWORD", "lint-placeholder")
            .args(["--output", "json", "lint", out_yaml.to_str().expect("utf8")])
            .output()
            .expect("failed to run da lint");
        assert_eq!(
            lint.status.code(),
            Some(0),
            "da lint failed on CH3 desktop YAML:\nstdout: {}\nstderr: {}\nyaml:\n{yaml}",
            String::from_utf8_lossy(&lint.stdout),
            String::from_utf8_lossy(&lint.stderr)
        );
    }
}

#[test]
fn record_desktop_live_cli_flag_exits_cleanly_on_timeout_or_reports_unavailable() {
    let temp = TempDir::new("record-desktop-live-cli");
    let output = run_da_in(
        temp.path(),
        &[
            "--output",
            "json",
            "record",
            "--desktop-live",
            "--timeout-ms",
            "120",
        ],
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(output.status.code(), Some(0));
    #[cfg(all(windows, feature = "desktop"))]
    assert!(
        combined.contains("no recordable interactions") || combined.contains("UI Automation"),
        "unexpected Windows desktop-live output:\n{combined}"
    );
    #[cfg(not(all(windows, feature = "desktop")))]
    assert!(
        combined.contains("desktop") || combined.contains("Windows"),
        "expected capability hint when desktop-live is unavailable:\n{combined}"
    );
}

#[test]
fn record_mixed_from_events_correlates_browser_and_desktop_copies_with_zero_lint_warnings() {
    let temp = TempDir::new("record-mixed-ch4");
    let events_file = temp.path().join("mixed-events.jsonl");
    let out_yaml = temp.path().join("mixed-flow.yaml");

    let jsonl = concat!(
        r##"{"kind":"open","context":"reg","incognito":true,"url":"http://127.0.0.1:8080/register"}"##,
        "\n",
        r##"{"kind":"open","context":"platform_a","url":"http://127.0.0.1:8080/auth"}"##,
        "\n",
        r##"{"kind":"copy","locator":{"testid":"auth-link"},"value":"http://127.0.0.1:8080/verify?code=AUTH-7744","hint":"auth_link","sensitive":false}"##,
        "\n",
        r##"{"kind":"desktop_attach","executable":"WeChat.exe","title_contains":"WeChat"}"##,
        "\n",
        r##"{"kind":"desktop_type","locator":{"automation_id":"chatInput"},"text":"http://127.0.0.1:8080/verify?code=AUTH-7744","sensitive":false}"##,
        "\n",
        r##"{"kind":"desktop_attach","executable":"ErpClient.exe","title_contains":"Orders"}"##,
        "\n",
        r##"{"kind":"desktop_copy","locator":{"automation_id":"orderCodeBox"},"field":"value","value":"ORD-2026-9910","hint":"order_code","sensitive":false}"##,
        "\n",
        r##"{"kind":"switch_context","context":"reg"}"##,
        "\n",
        r##"{"kind":"navigate","url":"http://127.0.0.1:8080/verify?code=AUTH-7744"}"##,
        "\n",
        r##"{"kind":"fill","locator":{"testid":"order-input"},"value":"ORD-2026-9910","sensitive":false}"##,
        "\n",
        r##"{"kind":"desktop_attach","executable":"WeChat.exe","title_contains":"WeChat"}"##,
        "\n",
        r##"{"kind":"desktop_type","locator":{"automation_id":"receiptInput"},"text":"ORD-2026-9910","sensitive":false}"##,
        "\n",
    );
    fs::write(&events_file, jsonl).expect("write mixed events jsonl");

    let output = run_da_in(
        temp.path(),
        &[
            "--output",
            "json",
            "record",
            "--from-events",
            events_file.to_str().expect("utf8"),
            "--name",
            "Mixed Browser Desktop Flow",
            "--out",
            out_yaml.to_str().expect("utf8"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "da record mixed from-events failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let yaml = fs::read_to_string(&out_yaml).expect("read mixed yaml");
    assert!(
        yaml.contains("- browser.read:"),
        "missing promoted browser.read:\n{yaml}"
    );
    assert!(yaml.contains("auth_link: \"$.text\""), "{yaml}");
    assert!(
        yaml.contains("- desktop.read:"),
        "missing promoted desktop.read:\n{yaml}"
    );
    assert!(yaml.contains("order_code: \"$.value\""), "{yaml}");
    assert!(yaml.contains("url: \"${auth_link}\""), "{yaml}");
    assert!(yaml.contains("text: \"${auth_link}\""), "{yaml}");
    assert_eq!(
        yaml.matches("text: \"${order_code}\"").count(),
        2,
        "expected both browser and desktop consumers bound to order_code:\n{yaml}"
    );
    assert!(
        !yaml.contains("AUTH-7744") && !yaml.contains("ORD-2026-9910"),
        "hardcoded copied values should be replaced by variables:\n{yaml}"
    );

    #[cfg(all(feature = "browser", feature = "desktop"))]
    {
        let lint = Command::new(da())
            .current_dir(temp.path())
            .args(["--output", "json", "lint", out_yaml.to_str().expect("utf8")])
            .output()
            .expect("failed to run da lint");
        assert_eq!(
            lint.status.code(),
            Some(0),
            "da lint failed on mixed CH4 YAML:\nstdout: {}\nstderr: {}\nyaml:\n{yaml}",
            String::from_utf8_lossy(&lint.stdout),
            String::from_utf8_lossy(&lint.stderr)
        );
        let lint_json: Value = serde_json::from_slice(&lint.stdout).expect("lint json");
        let warnings = lint_json
            .get("warnings")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert_eq!(warnings, 0, "expected 0 lint warnings, got: {lint_json}");
    }
}

#[test]
fn record_mixed_cli_flag_combination_validates_and_enforces_conflicts() {
    let temp = TempDir::new("record-mixed-cli-flags");
    let events_file = temp.path().join("ev.jsonl");
    fs::write(&events_file, "").expect("write empty events");

    // 1. `--from-events` cannot be combined with `--desktop-live`.
    let out1 = run_da_in(
        temp.path(),
        &[
            "record",
            "--from-events",
            events_file.to_str().expect("utf8"),
            "--desktop-live",
        ],
    );
    assert_eq!(out1.status.code(), Some(2));

    // 2. Browser + legacy terminal-REPL `--desktop` (without `--desktop-live`) is rejected with guidance.
    let out2 = run_da_in(
        temp.path(),
        &[
            "record",
            "--url",
            "http://127.0.0.1:8080/",
            "--desktop",
            "notepad.exe",
        ],
    );
    assert_eq!(out2.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out2.stderr).contains("--desktop-live"),
        "expected guidance mentioning --desktop-live: {}",
        String::from_utf8_lossy(&out2.stderr)
    );

    // 3. Browser `--context` + `--desktop-live` parses and validates `--context` before running.
    let out3 = run_da_in(
        temp.path(),
        &[
            "record",
            "--context",
            "bad-spec-no-equals",
            "--desktop-live",
        ],
    );
    assert_eq!(out3.status.code(), Some(2));

    // 4. On builds where mixed recording is unavailable, `--url ... --desktop-live` reports capability clearly.
    #[cfg(not(all(windows, feature = "browser", feature = "desktop")))]
    {
        let out4 = run_da_in(
            temp.path(),
            &[
                "--output",
                "json",
                "record",
                "--url",
                "http://127.0.0.1:8080/",
                "--desktop-live",
                "--timeout-ms",
                "100",
            ],
        );
        assert_ne!(out4.status.code(), Some(0));
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out4.stdout),
            String::from_utf8_lossy(&out4.stderr)
        );
        assert!(
            combined.contains("mixed")
                || combined.contains("desktop")
                || combined.contains("Windows"),
            "expected mixed capability error:\n{combined}"
        );
    }
}
