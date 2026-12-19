//! End-to-end tests for `da list`, `covers:` path selection and changed-file filters.

#![cfg(feature = "cli")]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::support::TempDir;
use serde_json::Value;

/// The binary under test, as an absolute path.
fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run the da binary")
}

fn run_da_with_stdin(dir: &Path, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(da())
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn the da binary");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for the da binary")
}

fn exit_code(output: &Output) -> Option<i32> {
    output.status.code()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths must be valid UTF-8")
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout must contain exactly one JSON value: {error}\nstdout: {}\nstderr: {}",
            stdout(output),
            stderr(output)
        )
    })
}

/// A case that would fail preflight (unknown step) and only list may accept.
fn undiscovered_step_case(name: &str, classification: &str) -> String {
    format!("name: {name}\n{classification}steps:\n  - never.registered: {{}}\n")
}

/// A passing case that uses a registered step.
fn passing_case(name: &str, classification: &str) -> String {
    format!(
        "name: {name}\n{classification}steps:\n  - cli.run:\n      command: '{}'\n      args: [\"--version\"]\n",
        da()
    )
}

fn case_names(value: &Value) -> Vec<String> {
    value["cases"]
        .as_array()
        .expect("cases must be an array")
        .iter()
        .map(|case| {
            case["name"]
                .as_str()
                .expect("every case has a name")
                .to_string()
        })
        .collect()
}

#[test]
fn list_json_reports_selected_cases_without_validating_or_running_steps() {
    let work = TempDir::new("selection-list-json");
    work.write(
        "orders.yaml",
        &undiscovered_step_case(
            "place order",
            "project: shop\nsuite: smoke\nlayer: api\ntags: [smoke, fast]\ncovers:\n  - \"src/orders/**\"\n",
        ),
    );
    work.write(
        "docs.yaml",
        &undiscovered_step_case("docs page", "project: shop\nsuite: docs\nlayer: docs\n"),
    );

    let output = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-file",
            "src/orders/create.rs",
        ],
    );

    assert_eq!(
        exit_code(&output),
        Some(0),
        "list must succeed without preflight or step execution; stdout: {} stderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let payload = json_stdout(&output);
    assert_eq!(payload["ok"], Value::Bool(true));
    assert_eq!(payload["total_discovered"], 2);
    assert_eq!(payload["selected_count"], 1);
    assert_eq!(payload["filtered_count"], 1);
    assert_eq!(payload["uncovered_count"], 1);
    assert_eq!(case_names(&payload), vec!["place order".to_string()]);

    let case = &payload["cases"][0];
    assert_eq!(case["project"], "shop");
    assert_eq!(case["suite"], "smoke");
    assert_eq!(case["layer"], "api");
    assert_eq!(case["tags"], serde_json::json!(["smoke", "fast"]));
    assert_eq!(case["covers"], serde_json::json!(["src/orders/**"]));
    assert!(
        case["file"]
            .as_str()
            .is_some_and(|file| file.ends_with("orders.yaml")),
        "got: {case}"
    );
    assert_eq!(
        case["matched_by"],
        serde_json::json!([
            {"kind": "changed_path", "path": "src/orders/create.rs", "glob": "src/orders/**"}
        ])
    );
    assert_eq!(
        payload["available"]["projects"],
        serde_json::json!(["shop"])
    );
    assert_eq!(
        payload["available"]["tags"],
        serde_json::json!(["fast", "smoke"])
    );
}

#[test]
fn list_rejects_zero_matches_unless_allow_empty_is_passed() {
    let work = TempDir::new("selection-list-empty");
    work.write(
        "orders.yaml",
        &undiscovered_step_case("place order", "covers: [\"src/orders/**\"]\n"),
    );

    let refused = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-file",
            "docs/readme.md",
        ],
    );
    assert_eq!(
        exit_code(&refused),
        Some(2),
        "zero selected cases must fail closed; stdout: {} stderr: {}",
        stdout(&refused),
        stderr(&refused)
    );
    let payload = json_stdout(&refused);
    assert_eq!(payload["ok"], Value::Bool(false));
    assert_eq!(payload["selected_count"], 0);
    assert_eq!(payload["total_discovered"], 1);
    assert_eq!(payload["cases"], serde_json::json!([]));
    assert!(
        payload["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("no case matched")),
        "got: {payload}"
    );
    assert!(
        stderr(&refused).contains("no case matched"),
        "stderr: {}",
        stderr(&refused)
    );

    let allowed = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-file",
            "docs/readme.md",
            "--allow-empty",
        ],
    );
    assert_eq!(
        exit_code(&allowed),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&allowed),
        stderr(&allowed)
    );
    let payload = json_stdout(&allowed);
    assert_eq!(payload["ok"], Value::Bool(true));
    assert_eq!(payload["selected_count"], 0);
    assert_eq!(payload["filtered_count"], 1);
    assert_eq!(payload["cases"], serde_json::json!([]));
}

#[test]
fn list_selects_always_run_and_optionally_uncovered_cases() {
    let work = TempDir::new("selection-list-fallback");
    work.write(
        "always.yaml",
        &undiscovered_step_case("always runs", "always_run: true\n"),
    );
    work.write(
        "uncovered.yaml",
        &undiscovered_step_case("no covers", "layer: ui\n"),
    );
    work.write(
        "covered.yaml",
        &undiscovered_step_case("covered", "covers: [\"src/orders/**\"]\n"),
    );

    let only_always = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-file",
            "docs/readme.md",
        ],
    );
    assert_eq!(
        exit_code(&only_always),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&only_always),
        stderr(&only_always)
    );
    let payload = json_stdout(&only_always);
    assert_eq!(case_names(&payload), vec!["always runs".to_string()]);
    assert_eq!(
        payload["cases"][0]["matched_by"],
        serde_json::json!([{"kind": "always_run"}])
    );
    assert_eq!(payload["uncovered_count"], 1);

    let with_uncovered = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-file",
            "docs/readme.md",
            "--include-uncovered",
        ],
    );
    assert_eq!(
        exit_code(&with_uncovered),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&with_uncovered),
        stderr(&with_uncovered)
    );
    let payload = json_stdout(&with_uncovered);
    assert_eq!(
        case_names(&payload),
        vec!["always runs".to_string(), "no covers".to_string()]
    );
    assert_eq!(
        payload["cases"][1]["matched_by"],
        serde_json::json!([{"kind": "uncovered"}])
    );
}

#[test]
fn changed_files_from_file_stdin_and_windows_paths_normalize_to_forward_slashes() {
    let work = TempDir::new("selection-changed-sources");
    work.write(
        "orders.yaml",
        &undiscovered_step_case(
            "order source",
            "covers:\n  - \"src/orders/*.rs\"\n  - \"api/schema/*.json\"\n",
        ),
    );
    work.write(
        "changed.txt",
        "src\\orders\\create.rs\r\n\r\ndocs/readme.md\r\n",
    );

    let from_file = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-files-from",
            "changed.txt",
        ],
    );
    assert_eq!(
        exit_code(&from_file),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&from_file),
        stderr(&from_file)
    );
    let payload = json_stdout(&from_file);
    assert_eq!(
        payload["cases"][0]["matched_by"],
        serde_json::json!([
            {"kind": "changed_path", "path": "src/orders/create.rs", "glob": "src/orders/*.rs"}
        ])
    );

    let from_stdin = run_da_with_stdin(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-files-from",
            "-",
        ],
        "api/schema/order.json\n",
    );
    assert_eq!(
        exit_code(&from_stdin),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&from_stdin),
        stderr(&from_stdin)
    );
    let payload = json_stdout(&from_stdin);
    assert_eq!(
        payload["cases"][0]["matched_by"],
        serde_json::json!([
            {"kind": "changed_path", "path": "api/schema/order.json", "glob": "api/schema/*.json"}
        ])
    );

    // A single `*` never crosses a `/`: a nested changed file is not selected.
    let nested = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-file",
            "src/orders/nested/create.rs",
        ],
    );
    assert_eq!(
        exit_code(&nested),
        Some(2),
        "stdout: {} stderr: {}",
        stdout(&nested),
        stderr(&nested)
    );
}

#[test]
fn workspace_project_covers_are_inherited_and_extended_by_cases() {
    let work = TempDir::new("selection-workspace");
    work.write(
        "da.yaml",
        r#"version: 1
projects:
  api:
    paths: [cases/api]
    covers: ["src/api/**"]
  web:
    paths: [cases/web]
    covers: ["web/src/**"]
"#,
    );
    work.write(
        "cases/api/orders.yaml",
        &undiscovered_step_case("api orders", "covers: [\"src/shared/**\"]\n"),
    );
    work.write(
        "cases/api/plain.yaml",
        &undiscovered_step_case("api plain", ""),
    );
    work.write(
        "cases/web/home.yaml",
        &undiscovered_step_case("web home", ""),
    );

    let shared = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            "--config",
            "da.yaml",
            "--changed-file",
            "src/shared/types.ts",
        ],
    );
    assert_eq!(
        exit_code(&shared),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&shared),
        stderr(&shared)
    );
    let payload = json_stdout(&shared);
    assert_eq!(case_names(&payload), vec!["api orders".to_string()]);
    assert_eq!(
        payload["cases"][0]["covers"],
        serde_json::json!(["src/api/**", "src/shared/**"])
    );
    assert_eq!(payload["cases"][0]["project"], "api");

    let inherited = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            "--config",
            "da.yaml",
            "--changed-file",
            "src/api/handler.rs",
        ],
    );
    assert_eq!(
        exit_code(&inherited),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&inherited),
        stderr(&inherited)
    );
    let payload = json_stdout(&inherited);
    assert_eq!(
        case_names(&payload),
        vec!["api orders".to_string(), "api plain".to_string()]
    );
    assert_eq!(
        payload["cases"][1]["matched_by"],
        serde_json::json!([
            {"kind": "changed_path", "path": "src/api/handler.rs", "glob": "src/api/**"}
        ])
    );

    let web = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            "--config",
            "da.yaml",
            "--project",
            "web",
            "--changed-file",
            "web/src/app.ts",
        ],
    );
    assert_eq!(
        exit_code(&web),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&web),
        stderr(&web)
    );
    let payload = json_stdout(&web);
    assert_eq!(case_names(&payload), vec!["web home".to_string()]);
}

#[test]
fn run_and_lint_share_the_changed_file_filters() {
    let work = TempDir::new("selection-run-lint");
    work.write(
        "orders.yaml",
        &passing_case("orders case", "covers: [\"src/orders/**\"]\n"),
    );
    work.write(
        "billing.yaml",
        &passing_case("billing case", "covers: [\"src/billing/**\"]\n"),
    );
    work.write("changed.txt", "src/orders/new.rs\n");

    let run = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(work.path()),
            "--no-bundle",
            "--changed-files-from",
            "changed.txt",
        ],
    );
    assert_eq!(
        exit_code(&run),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&run),
        stderr(&run)
    );
    let report = json_stdout(&run);
    assert_eq!(case_names(&report), vec!["orders case".to_string()]);
    assert_eq!(report["summary"]["filtered"], 1);

    let lint = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "lint",
            path_str(work.path()),
            "--changed-file",
            "src/orders/new.rs",
        ],
    );
    assert_eq!(
        exit_code(&lint),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&lint),
        stderr(&lint)
    );
    let report = json_stdout(&lint);
    assert_eq!(case_names(&report), vec!["orders case".to_string()]);
}

#[test]
fn lint_rejects_invalid_covers_and_schema_exports_the_fields() {
    let work = TempDir::new("selection-covers-validation");

    for (label, covers) in [
        ("blank", "covers: [\"  \"]\n"),
        ("duplicate", "covers: [\"src/**\", \"src/**\"]\n"),
        ("invalid", "covers: [\"src/[unclosed\"]\n"),
    ] {
        work.write("bad.yaml", &undiscovered_step_case("bad", covers));
        let lint = run_da_in(work.path(), &["--output", "json", "lint", "bad.yaml"]);
        assert_eq!(
            exit_code(&lint),
            Some(3),
            "{label}: stdout: {} stderr: {}",
            stdout(&lint),
            stderr(&lint)
        );
        let message = format!("{}{}", stdout(&lint), stderr(&lint));
        assert!(
            message.contains("`covers` contains"),
            "{label}: message must report the invalid `covers` entry: {message}"
        );
    }

    let schema = run_da_in(work.path(), &["--output", "json", "schema"]);
    assert_eq!(exit_code(&schema), Some(0), "stderr: {}", stderr(&schema));
    let schema = json_stdout(&schema);
    assert_eq!(schema["properties"]["covers"]["type"], "array");
    assert_eq!(schema["properties"]["covers"]["items"]["type"], "string");
    assert_eq!(schema["properties"]["covers"]["items"]["minLength"], 1);
    assert_eq!(schema["properties"]["always_run"]["type"], "boolean");
    assert_eq!(
        schema["properties"]["cases"]["items"]["properties"]["covers"]["type"],
        "array"
    );
    assert_eq!(
        schema["properties"]["cases"]["items"]["properties"]["always_run"]["type"],
        "boolean"
    );
}

#[test]
fn list_text_output_names_selected_cases() {
    let work = TempDir::new("selection-list-text");
    work.write(
        "orders.yaml",
        &undiscovered_step_case("place order", "covers: [\"src/orders/**\"]\n"),
    );

    let output = run_da_in(
        work.path(),
        &[
            "list",
            path_str(work.path()),
            "--changed-file",
            "src/orders/create.rs",
        ],
    );
    assert_eq!(
        exit_code(&output),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    assert!(text.contains("place order"), "got: {text}");
    assert!(text.contains("1 of 1"), "got: {text}");
    assert!(text.contains("src/orders/create.rs"), "got: {text}");
}

#[test]
fn explicit_zero_line_diff_keeps_changed_selection_active_for_list_run_and_lint() {
    let work = TempDir::new("selection-zero-line-diff");
    work.write(
        "covered.yaml",
        &passing_case("covered", "covers: [\"src/orders/**\"]\n"),
    );
    work.write(
        "fallback.yaml",
        &passing_case("fallback", "always_run: true\n"),
    );
    work.write("uncovered.yaml", &passing_case("uncovered", "layer: ui\n"));

    // `da list --changed-files-from -` with blank stdin is a zero-line diff:
    // only `always_run` is selected, and covered cases are not.
    let list = run_da_with_stdin(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-files-from",
            "-",
        ],
        "\n",
    );
    assert_eq!(
        exit_code(&list),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&list),
        stderr(&list)
    );
    let payload = json_stdout(&list);
    assert_eq!(case_names(&payload), vec!["fallback".to_string()]);
    assert_eq!(payload["selected_count"], 1);
    assert_eq!(payload["filtered_count"], 2);
    assert_eq!(payload["uncovered_count"], 1);
    assert_eq!(
        payload["cases"][0]["matched_by"],
        serde_json::json!([{"kind": "always_run"}])
    );

    let list_uncovered = run_da_with_stdin(
        work.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(work.path()),
            "--changed-files-from",
            "-",
            "--include-uncovered",
        ],
        "",
    );
    assert_eq!(
        exit_code(&list_uncovered),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&list_uncovered),
        stderr(&list_uncovered)
    );
    let payload = json_stdout(&list_uncovered);
    assert_eq!(
        case_names(&payload),
        vec!["fallback".to_string(), "uncovered".to_string()]
    );
    assert_eq!(
        payload["cases"][1]["matched_by"],
        serde_json::json!([{"kind": "uncovered"}])
    );

    // Without an always_run case, a zero-line diff selects nothing and fails
    // closed unless --allow-empty is passed.
    let only = TempDir::new("selection-zero-line-only");
    only.write(
        "covered.yaml",
        &passing_case("covered", "covers: [\"src/orders/**\"]\n"),
    );
    let refused = run_da_with_stdin(
        only.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(only.path()),
            "--changed-files-from",
            "-",
        ],
        "",
    );
    assert_eq!(
        exit_code(&refused),
        Some(2),
        "stdout: {} stderr: {}",
        stdout(&refused),
        stderr(&refused)
    );
    let payload = json_stdout(&refused);
    assert_eq!(payload["ok"], Value::Bool(false));
    assert_eq!(payload["selected_count"], 0);
    assert!(
        payload["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("--changed-file")),
        "got: {payload}"
    );

    let allowed = run_da_with_stdin(
        only.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(only.path()),
            "--changed-files-from",
            "-",
            "--allow-empty",
        ],
        "",
    );
    assert_eq!(
        exit_code(&allowed),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&allowed),
        stderr(&allowed)
    );
    let payload = json_stdout(&allowed);
    assert_eq!(payload["ok"], Value::Bool(true));
    assert_eq!(payload["selected_count"], 0);

    // A file with only blank lines behaves like blank stdin.
    only.write("empty.txt", "\r\n\n");
    let from_empty_file = run_da_in(
        only.path(),
        &[
            "--output",
            "json",
            "list",
            path_str(only.path()),
            "--changed-files-from",
            "empty.txt",
        ],
    );
    assert_eq!(
        exit_code(&from_empty_file),
        Some(2),
        "stdout: {} stderr: {}",
        stdout(&from_empty_file),
        stderr(&from_empty_file)
    );

    // `da lint` keeps the same active selection: only always_run is checked and
    // a covered-only directory fails closed on a zero-line diff.
    let lint = run_da_with_stdin(
        work.path(),
        &[
            "--output",
            "json",
            "lint",
            path_str(work.path()),
            "--changed-files-from",
            "-",
        ],
        "",
    );
    assert_eq!(
        exit_code(&lint),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&lint),
        stderr(&lint)
    );
    assert_eq!(
        case_names(&json_stdout(&lint)),
        vec!["fallback".to_string()]
    );
    let lint_only = run_da_with_stdin(
        only.path(),
        &[
            "--output",
            "json",
            "lint",
            path_str(only.path()),
            "--changed-files-from",
            "-",
        ],
        "",
    );
    assert_eq!(
        exit_code(&lint_only),
        Some(2),
        "stdout: {} stderr: {}",
        stdout(&lint_only),
        stderr(&lint_only)
    );

    // `da run` keeps the same active selection.
    let run = run_da_with_stdin(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(work.path()),
            "--no-bundle",
            "--changed-files-from",
            "-",
        ],
        "",
    );
    assert_eq!(
        exit_code(&run),
        Some(0),
        "stdout: {} stderr: {}",
        stdout(&run),
        stderr(&run)
    );
    let report = json_stdout(&run);
    assert_eq!(case_names(&report), vec!["fallback".to_string()]);
    assert_eq!(report["summary"]["filtered"], 2);

    let run_only = run_da_with_stdin(
        only.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(only.path()),
            "--no-bundle",
            "--changed-files-from",
            "-",
        ],
        "",
    );
    assert_eq!(
        exit_code(&run_only),
        Some(2),
        "stdout: {} stderr: {}",
        stdout(&run_only),
        stderr(&run_only)
    );
}
