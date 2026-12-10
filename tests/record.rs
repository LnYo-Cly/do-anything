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
