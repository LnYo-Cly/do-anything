//! End-to-end tests for optional multi-project workspace configuration (`da.yaml`).

#![cfg(feature = "cli")]

mod support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use support::TempDir;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn da_yaml_cmd() -> String {
    da().replace('\\', "/")
}

fn run_da(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(cwd).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run da binary")
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write fixture file");
}

#[cfg(feature = "cli")]
#[test]
fn zero_config_single_file_run_ignores_ambient_da_yaml() {
    let dir = TempDir::new("ws-zero-config");
    // Place an intentionally broken da.yaml with plugins right in cwd.
    write_file(
        &dir.path().join("da.yaml"),
        "version: 999\nprojects:\n  broken:\n    paths: [missing]\n",
    );
    let da_cmd = da_yaml_cmd();
    let case_path = dir.path().join("single.yaml");
    write_file(
        &case_path,
        &format!(
            r#"name: Zero config case
steps:
  - cli.run:
      command: "{da_cmd}"
      args: ["--version"]
    expect:
      - path: $.exit_code
        equals: 0
"#
        ),
    );

    let out = run_da(
        dir.path(),
        &["--output", "json", "run", "--no-bundle", "single.yaml"],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "single-file run must ignore ambient da.yaml: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(payload["ok"], Value::Bool(true));
    assert!(
        payload.get("projects").is_none(),
        "single untagged run must omit `projects` for backward compatibility"
    );
}

#[cfg(feature = "cli")]
#[test]
fn workspace_config_precedence_project_grouping_filtering_and_secret_redaction() {
    let dir = TempDir::new("ws-multi-project");
    let ws_dir = dir.path().join("workspace");

    write_file(
        &ws_dir.join("vars/base.yaml"),
        "ORIGIN: defaults-file\nTIER: defaults-file\nSHARED_KEY: ${env:WS_TEST_SECRET}\n",
    );
    write_file(
        &ws_dir.join("vars/api.yaml"),
        "ORIGIN: project-file\nAPI_ONLY: from-api-file\n",
    );
    write_file(
        &ws_dir.join("vars/cli.yaml"),
        "CLI_FILE_VAR: from-cli-file\n",
    );

    let da_cmd = da_yaml_cmd();
    // Project `api`: tests CLI > project inline > project file > defaults inline > defaults file > case vars.
    write_file(
        &ws_dir.join("cases/api/ok.yaml"),
        &format!(
            r#"name: API precedence check
tags: [smoke]
vars:
  ORIGIN: case-default
  TIER: case-default
  CLI_WIN: case-default
steps:
  - cli.run:
      command: "{da_cmd}"
      args: ["--version"]
    expect:
      - path: $.exit_code
        equals: 0
  - cli.run:
      command: "{da_cmd}"
      args:
        - "--output"
        - "json"
        - "lint"
        - "--var"
        - "A=${{ORIGIN}}"
        - "--var"
        - "B=${{TIER}}"
        - "--var"
        - "C=${{CLI_WIN}}"
        - "--var"
        - "D=${{CLI_FILE_VAR}}"
        - "--var"
        - "E=${{SHARED_KEY}}"
        - "cases/web/home.yaml"
    expect:
      - path: $.exit_code
        equals: 0
"#
        ),
    );
    // Filtered out by defaults.skip_tags: [manual].
    write_file(
        &ws_dir.join("cases/api/manual.yaml"),
        &format!(
            r#"name: Manual API case
tags: [smoke, manual]
steps:
  - cli.run:
      command: "{da_cmd}"
      args: ["--version"]
"#
        ),
    );

    // Project `web`: runs in second project so multi-project grouping activates.
    write_file(
        &ws_dir.join("cases/web/home.yaml"),
        &format!(
            r#"name: Web smoke check
tags: [web-smoke]
steps:
  - cli.run:
      command: "{da_cmd}"
      args: ["--version"]
    expect:
      - path: $.exit_code
        equals: 0
"#
        ),
    );

    write_file(
        &ws_dir.join("da.yaml"),
        r#"version: 1
defaults:
  jobs: 2
  vars_file: vars/base.yaml
  vars:
    TIER: defaults-inline
    CLI_WIN: defaults-inline
  skip_tags:
    - manual
projects:
  api:
    paths:
      - cases/api
    vars_file: vars/api.yaml
    vars:
      ORIGIN: project-inline
      CLI_WIN: project-inline
    tags:
      - smoke
  web:
    paths:
      - cases/web
    tags:
      - web-smoke
"#,
    );

    let summary_md = dir.path().join("summary.md");
    let out = run_da(
        &ws_dir,
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            "--config",
            "da.yaml",
            "--vars-file",
            "vars/cli.yaml",
            "--var",
            "CLI_WIN=from-cli-var",
            "--summary-md",
            summary_md.to_str().expect("utf-8"),
        ],
        &[("WS_TEST_SECRET", "s3cr3t-ws-token-999")],
    );
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "workspace run must pass: stdout={stdout_text} stderr={stderr_text}"
    );
    assert!(
        !stdout_text.contains("s3cr3t-ws-token-999"),
        "env secret from workspace vars_file must be redacted in stdout"
    );

    let payload: Value = serde_json::from_str(&stdout_text).expect("valid json");
    assert_eq!(payload["ok"], Value::Bool(true));
    assert_eq!(payload["summary"]["cases"], 2);
    assert_eq!(payload["summary"]["filtered"], 1);

    // Check resolved args on step 2 of `api` case for exact precedence!
    let api_case = payload["cases"]
        .as_array()
        .expect("cases array")
        .iter()
        .find(|c| c["project"] == "api")
        .expect("api case must be stamped with project=api");
    let step2_args = api_case["steps"][1]["args"]["args"]
        .as_array()
        .expect("args array");
    let joined: Vec<&str> = step2_args.iter().filter_map(Value::as_str).collect();
    assert!(joined.contains(&"A=project-inline"), "got {joined:?}");
    assert!(joined.contains(&"B=defaults-inline"), "got {joined:?}");
    assert!(joined.contains(&"C=from-cli-var"), "got {joined:?}");
    assert!(joined.contains(&"D=from-cli-file"), "got {joined:?}");
    assert!(
        joined.contains(&"E=***"),
        "secret must be redacted in step args, got {joined:?}"
    );

    // Check multi-project JSON grouping.
    let projects = payload["projects"]
        .as_array()
        .expect("multi-project JSON must include `projects` breakdown");
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0]["project"], "api");
    assert_eq!(projects[0]["cases_passed"], 1);
    assert_eq!(projects[1]["project"], "web");
    assert_eq!(projects[1]["cases_passed"], 1);

    // Check Markdown summary project breakdown table.
    let md = fs::read_to_string(&summary_md).expect("read summary.md");
    assert!(md.contains("### Projects"), "summary.md={md}");
    assert!(md.contains("| `api` | 1 | 1 |"), "summary.md={md}");
    assert!(md.contains("| `web` | 1 | 1 |"), "summary.md={md}");

    // Check text output `Projects:` breakdown.
    let text_out = run_da(
        &ws_dir,
        &[
            "--output",
            "text",
            "run",
            "--no-bundle",
            "--config",
            "da.yaml",
            "--vars-file",
            "vars/cli.yaml",
            "--var",
            "CLI_WIN=from-cli-var",
        ],
        &[("WS_TEST_SECRET", "s3cr3t-ws-token-999")],
    );
    assert_eq!(text_out.status.code(), Some(0));
    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(text_stdout.contains("Projects:\n"), "text={text_stdout}");
    assert!(
        text_stdout.contains("  api: 1 case (1 passed"),
        "text={text_stdout}"
    );
    assert!(
        text_stdout.contains("  web: 1 case (1 passed"),
        "text={text_stdout}"
    );

    // Check implicit `./da.yaml` discovery when `--project web` is passed without paths.
    let implicit_out = run_da(
        &ws_dir,
        &["--output", "json", "run", "--no-bundle", "--project", "web"],
        &[("WS_TEST_SECRET", "s3cr3t-ws-token-999")],
    );
    assert_eq!(
        implicit_out.status.code(),
        Some(0),
        "implicit ./da.yaml with --project must succeed: stderr={}",
        String::from_utf8_lossy(&implicit_out.stderr)
    );
    let implicit_json: Value = serde_json::from_slice(&implicit_out.stdout).expect("valid json");
    assert_eq!(implicit_json["summary"]["cases"], 1);
    assert_eq!(implicit_json["cases"][0]["project"], "web");

    // Check unknown `--project` fails with exit 2 and names available projects.
    let unknown_out = run_da(
        &ws_dir,
        &[
            "run",
            "--no-bundle",
            "--config",
            "da.yaml",
            "--project",
            "ios",
        ],
        &[],
    );
    assert_eq!(unknown_out.status.code(), Some(2));
    let unknown_err = String::from_utf8_lossy(&unknown_out.stderr);
    assert!(
        unknown_err.contains("ios") && unknown_err.contains("api") && unknown_err.contains("web"),
        "stderr={unknown_err}"
    );

    // Check `da lint --config da.yaml` validates all projects and stamps project metadata.
    let lint_out = run_da(
        &ws_dir,
        &[
            "--output",
            "json",
            "lint",
            "--config",
            "da.yaml",
            "--vars-file",
            "vars/cli.yaml",
        ],
        &[("WS_TEST_SECRET", "s3cr3t-ws-token-999")],
    );
    assert_eq!(
        lint_out.status.code(),
        Some(0),
        "lint --config must pass: stdout={} stderr={}",
        String::from_utf8_lossy(&lint_out.stdout),
        String::from_utf8_lossy(&lint_out.stderr)
    );
    let lint_json: Value = serde_json::from_slice(&lint_out.stdout).expect("valid json");
    assert_eq!(lint_json["ok"], Value::Bool(true));
    assert_eq!(lint_json["files"], 3);
    assert!(
        lint_json["cases"]
            .as_array()
            .expect("cases")
            .iter()
            .any(|c| c["project"] == "api")
            && lint_json["cases"]
                .as_array()
                .expect("cases")
                .iter()
                .any(|c| c["project"] == "web")
    );
}

#[cfg(feature = "cli")]
#[test]
fn preflight_validates_all_projects_before_executing_any_case() {
    let dir = TempDir::new("ws-preflight");
    let marker = dir.path().join("ran.txt");
    write_file(
        &dir.path().join("cases/a_ok/pass.yaml"),
        &format!(
            r#"name: Would run if preflight were skipped
steps:
  - cli.run:
      command: da
      args: ["schema"]
      save_file: {}
"#,
            marker.display()
        ),
    );
    // Actually make a_ok valid with a side effect if it ran, and z_broken invalid!
    let marker_str = marker.to_string_lossy().replace('\\', "/");
    let (cmd, args_yaml) = if cfg!(windows) {
        (
            "cmd",
            format!("[\"/C\", \"echo ran > \\\"{marker_str}\\\"\"]"),
        )
    } else {
        ("sh", format!("[\"-c\", \"echo ran > '{marker_str}'\"]"))
    };
    write_file(
        &dir.path().join("cases/a_ok/pass.yaml"),
        &format!(
            "name: Project A valid\nsteps:\n  - cli.run:\n      command: {cmd}\n      args: {args_yaml}\n"
        ),
    );
    write_file(
        &dir.path().join("cases/z_broken/bad.yaml"),
        "name: Project Z invalid\nsteps:\n  - nonexistent.step: {}\n",
    );
    write_file(
        &dir.path().join("da.yaml"),
        "version: 1\nprojects:\n  a_ok:\n    paths: [cases/a_ok]\n  z_broken:\n    paths: [cases/z_broken]\n",
    );

    let out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            "--config",
            "da.yaml",
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "invalid case in second project must exit 3"
    );
    assert!(
        !marker.exists(),
        "project a_ok must NOT execute when project z_broken fails static preflight"
    );
}

#[cfg(all(feature = "cli", feature = "plugin"))]
#[test]
fn workspace_plugins_require_explicit_trust_and_emit_audit_diagnostic() {
    let dir = TempDir::new("ws-plugin-trust");
    let plugin_bin = env!("CARGO_BIN_EXE_da-plugin-fixture");
    write_file(
        &dir.path().join("cases/plug/echo.yaml"),
        r#"name: Plugin echo via workspace
steps:
  - custom.echo:
      value: hello-workspace
    expect:
      - path: $.echo
        equals: hello-workspace
"#,
    );
    let escaped_plugin = plugin_bin.replace('\\', "/");
    write_file(
        &dir.path().join("da.yaml"),
        &format!(
            "version: 1\nprojects:\n  plug:\n    paths: [cases/plug]\n    plugins:\n      - \"{escaped_plugin}\"\n"
        ),
    );

    // Without `--trust-config-plugins`, execution must be refused with exit 2.
    let untrusted = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            "--config",
            "da.yaml",
        ],
        &[],
    );
    assert_eq!(untrusted.status.code(), Some(2));
    let untrusted_err = String::from_utf8_lossy(&untrusted.stderr);
    assert!(
        untrusted_err.contains("--trust-config-plugins"),
        "stderr={untrusted_err}"
    );

    // With `--trust-config-plugins`, plugin registers, runs, and emits an audit notice on stderr.
    let trusted = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            "--config",
            "da.yaml",
            "--trust-config-plugins",
        ],
        &[],
    );
    let trusted_out = String::from_utf8_lossy(&trusted.stdout);
    let trusted_err = String::from_utf8_lossy(&trusted.stderr);
    assert_eq!(
        trusted.status.code(),
        Some(0),
        "trusted workspace plugin run must pass: stdout={trusted_out} stderr={trusted_err}"
    );
    assert!(
        trusted_err.contains("loading trusted workspace plugin"),
        "expected audit notice on stderr, got: {trusted_err}"
    );
    let payload: Value = serde_json::from_str(&trusted_out).expect("valid json");
    assert_eq!(payload["ok"], Value::Bool(true));
}
