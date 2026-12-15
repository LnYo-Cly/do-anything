//! End-to-end integration tests for the opt-in stateful `shell.*` driver.

mod support;

#[cfg(feature = "shell")]
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
#[cfg(feature = "shell")]
use std::time::{Duration, Instant};

use serde_json::Value;
#[cfg(feature = "shell")]
use serde_json::json;
use support::TempDir;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    run_da_with_env(dir, args, &[])
}

fn run_da_with_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(dir).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run the da binary")
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths must be valid UTF-8")
}

#[cfg(feature = "shell")]
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout must contain exactly one JSON value")
}

#[cfg(not(feature = "shell"))]
#[test]
fn schema_omits_shell_steps_when_feature_is_disabled() {
    let work = TempDir::new("shell-disabled-schema");
    let output = run_da_in(work.path(), &["--output", "json", "schema"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {:?}",
        stderr(&output)
    );
    let schema = json_stdout(&output);
    let defs = schema["$defs"].as_object().expect("$defs must be object");
    assert!(
        !defs.contains_key("shell.exec") && !defs.contains_key("shell.reset"),
        "shell steps must not be registered without `--features shell`: {:?}",
        defs.keys().collect::<Vec<_>>()
    );

    let case = work.write(
        "shell_unavailable.yaml",
        "name: Shell disabled\nsteps:\n  - shell.exec:\n      command: echo hi\n",
    );
    let run_out = run_da_in(work.path(), &["run", path_str(&case)]);
    assert_eq!(
        run_out.status.code(),
        Some(3),
        "unknown shell.exec step must fail case validation (exit 3), stderr: {:?}",
        stderr(&run_out)
    );
}

#[cfg(feature = "shell")]
fn yaml_escape(text: &str) -> String {
    serde_json::to_string(text).expect("string must serialize as JSON/YAML scalar")
}

#[cfg(feature = "shell")]
fn assert_no_secret_in_tree(dir: &Path, secret: &str, skip_case_yaml: bool) {
    if !dir.exists() {
        return;
    }
    let entries = fs::read_dir(dir).expect("read_dir must succeed");
    for entry in entries {
        let entry = entry.expect("dir entry must be readable");
        let path = entry.path();
        if path.is_dir() {
            assert_no_secret_in_tree(&path, secret, skip_case_yaml);
        } else if skip_case_yaml
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "case.yaml")
        {
            continue;
        } else if let Ok(bytes) = fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(secret),
                "secret leaked into `{}`: {}",
                path.display(),
                text
            );
        }
    }
}

#[cfg(feature = "shell")]
#[test]
fn schema_declares_shell_steps_and_agrees_with_validate() {
    let work = TempDir::new("shell-schema");
    let output = run_da_in(work.path(), &["--output", "json", "schema"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {:?}",
        stderr(&output)
    );
    let schema = json_stdout(&output);
    let defs = schema["$defs"].as_object().expect("$defs must be object");
    assert!(
        defs.contains_key("shell.exec"),
        "`shell.exec` must be present in $defs"
    );
    assert!(
        defs.contains_key("shell.reset"),
        "`shell.reset` must be present in $defs"
    );

    let validator = jsonschema::validator_for(&schema).expect("da schema must compile");
    let valid_case = json!({
        "name": "Shell schema valid",
        "steps": [
            {
                "shell.exec": {
                    "command": "echo ok",
                    "cwd": "subdir",
                    "env": { "FOO": "bar" },
                    "stdin": "hello\n",
                    "timeout_ms": 5000,
                    "max_output_bytes": 4096,
                    "shell": "sh"
                }
            },
            {
                "shell.reset": {}
            }
        ]
    });
    assert!(
        validator.is_valid(&valid_case),
        "valid shell case must satisfy da schema: {valid_case}"
    );

    for (label, invalid_step) in [
        ("empty command", json!({ "shell.exec": { "command": "" } })),
        (
            "zero timeout_ms",
            json!({ "shell.exec": { "command": "echo hi", "timeout_ms": 0 } }),
        ),
        (
            "zero max_output_bytes",
            json!({ "shell.exec": { "command": "echo hi", "max_output_bytes": 0 } }),
        ),
        (
            "empty shell",
            json!({ "shell.exec": { "command": "echo hi", "shell": "" } }),
        ),
        (
            "unknown exec field",
            json!({ "shell.exec": { "command": "echo hi", "extra": true } }),
        ),
        (
            "unknown reset field",
            json!({ "shell.reset": { "force": true } }),
        ),
    ] {
        let invalid_case = json!({
            "name": "Shell schema invalid",
            "steps": [invalid_step]
        });
        assert!(
            !validator.is_valid(&invalid_case),
            "da schema must reject `{label}`: {invalid_case}"
        );
    }
}

#[cfg(feature = "shell")]
#[test]
fn pipes_redirects_and_chaining_work_with_clean_stdout_and_stderr() {
    let work = TempDir::new("shell-pipes");
    let cmd = if cfg!(windows) {
        "Write-Output 'alpha' | Out-File -Encoding utf8 -NoNewline piped.txt; \
         $c = (Get-Content -Raw piped.txt).ToUpper(); \
         Write-Output \"OUT:$c\"; \
         [Console]::Error.WriteLine('ERR:diagnostic')"
    } else {
        "printf 'alpha' | tee piped.txt >/dev/null && \
         printf 'OUT:%s\n' \"$(tr a-z A-Z < piped.txt)\" && \
         printf 'ERR:diagnostic\n' >&2"
    };

    let case = work.write(
        "pipes.yaml",
        &format!(
            "name: Pipes and redirects\nsteps:\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.truncated\n        equals: false\n      - path: $.stdout\n        contains: \"OUT:ALPHA\"\n      - path: $.stderr\n        contains: \"ERR:diagnostic\"\n",
            yaml_escape(cmd)
        ),
    );

    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let result = &report["cases"][0]["steps"][0]["result"];
    let out = result["stdout"].as_str().expect("stdout must be string");
    let err = result["stderr"].as_str().expect("stderr must be string");
    assert!(
        !out.contains("__DA_SHELL_MARK_"),
        "stdout must stay free of state markers: {out:?}"
    );
    assert!(
        !err.contains("__DA_SHELL_MARK_"),
        "stderr must stay free of state markers: {err:?}"
    );
    assert!(
        result["duration_ms"].is_u64(),
        "duration_ms must be integer: {result}"
    );
    assert!(
        work.path().join("piped.txt").is_file(),
        "redirect target file must exist"
    );
}

#[cfg(feature = "shell")]
#[test]
fn persistent_cwd_and_env_survive_across_calls_and_reset_clears_state() {
    let work = TempDir::new("shell-stateful");
    fs::create_dir_all(work.path().join("sub_a").join("nested"))
        .expect("nested dirs must be created");

    let (step1_cmd, step2_cmd, step3_cmd, step5_cmd) = if cfg!(windows) {
        (
            "Set-Location sub_a; $env:DA_PERSIST_VAR = 'alpha_123'; $env:DA_DROP_ME = 'initial'; Write-Output 's1'",
            "Write-Output \"S2:$($env:DA_PERSIST_VAR):$($env:DA_DROP_ME)\"; Set-Location nested; Remove-Item Env:DA_DROP_ME",
            "Write-Output \"S3:$($env:DA_PERSIST_VAR):[$($env:DA_DROP_ME)]:$((Get-Location).ProviderPath)\"",
            "Write-Output \"S5:[$($env:DA_PERSIST_VAR)]:$((Get-Location).ProviderPath)\"",
        )
    } else {
        (
            "cd sub_a && export DA_PERSIST_VAR=alpha_123 && export DA_DROP_ME=initial && printf 's1\n'",
            "printf 'S2:%s:%s\n' \"$DA_PERSIST_VAR\" \"$DA_DROP_ME\" && cd nested && unset DA_DROP_ME",
            "printf 'S3:%s:[%s]:%s\n' \"$DA_PERSIST_VAR\" \"${DA_DROP_ME:-}\" \"$(pwd)\"",
            "printf 'S5:[%s]:%s\n' \"${DA_PERSIST_VAR:-}\" \"$(pwd)\"",
        )
    };

    let case = work.write(
        "stateful.yaml",
        &format!(
            "name: Stateful shell session\nsteps:\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 0\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.stdout\n        contains: \"S2:alpha_123:initial\"\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.stdout\n        contains: \"S3:alpha_123:[]:\"\n  - shell.reset: {{}}\n    expect:\n      - path: $.reset\n        equals: true\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.stdout\n        contains: \"S5:[]:\"\n",
            yaml_escape(step1_cmd),
            yaml_escape(step2_cmd),
            yaml_escape(step3_cmd),
            yaml_escape(step5_cmd),
        ),
    );

    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let steps = report["cases"][0]["steps"]
        .as_array()
        .expect("steps must be array");
    let cwd1 = steps[0]["result"]["cwd"].as_str().expect("step 1 cwd");
    let cwd2 = steps[1]["result"]["cwd"].as_str().expect("step 2 cwd");
    let cwd3 = steps[2]["result"]["cwd"].as_str().expect("step 3 cwd");
    let cwd_reset = steps[3]["result"]["cwd"].as_str().expect("reset cwd");
    let cwd5 = steps[4]["result"]["cwd"].as_str().expect("step 5 cwd");

    assert!(
        cwd1.ends_with("/sub_a"),
        "step 1 cwd must be sub_a: {cwd1:?}"
    );
    assert!(
        cwd2.ends_with("/sub_a/nested"),
        "step 2 cwd must be sub_a/nested: {cwd2:?}"
    );
    assert!(
        cwd3.ends_with("/sub_a/nested"),
        "step 3 cwd must persist sub_a/nested: {cwd3:?}"
    );
    assert!(
        !cwd_reset.contains("sub_a"),
        "reset must return to initial cwd: {cwd_reset:?}"
    );
    assert_eq!(
        cwd5, cwd_reset,
        "post-reset shell.exec must run in initial cwd"
    );
}

#[cfg(feature = "shell")]
#[test]
fn explicit_cwd_and_env_act_as_non_clobbering_overrides() {
    let work = TempDir::new("shell-override");
    let sub1 = work.path().join("sub1");
    let sub2 = work.path().join("sub2");
    fs::create_dir_all(&sub1).expect("sub1 must exist");
    fs::create_dir_all(&sub2).expect("sub2 must exist");

    let (step1_cmd, step2_cmd, step3_cmd) = if cfg!(windows) {
        (
            "Set-Location sub1; $env:MY_KEY = 'persisted'",
            "Write-Output \"OVR:$($env:MY_KEY):$($env:ONE_SHOT)\"",
            "Write-Output \"AFTER:$($env:MY_KEY):[$($env:ONE_SHOT)]\"",
        )
    } else {
        (
            "cd sub1 && export MY_KEY=persisted",
            "printf 'OVR:%s:%s\n' \"$MY_KEY\" \"$ONE_SHOT\"",
            "printf 'AFTER:%s:[%s]\n' \"$MY_KEY\" \"${ONE_SHOT:-}\"",
        )
    };

    let case = work.write(
        "override.yaml",
        &format!(
            "name: Explicit overrides\nsteps:\n  - shell.exec:\n      command: {}\n  - shell.exec:\n      command: {}\n      cwd: {}\n      env:\n        MY_KEY: override_val\n        ONE_SHOT: temp_once\n    expect:\n      - path: $.stdout\n        contains: \"OVR:override_val:temp_once\"\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.stdout\n        contains: \"AFTER:persisted:[]\"\n",
            yaml_escape(step1_cmd),
            yaml_escape(step2_cmd),
            yaml_escape(path_str(&sub2)),
            yaml_escape(step3_cmd),
        ),
    );

    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let steps = report["cases"][0]["steps"]
        .as_array()
        .expect("steps must be array");
    let cwd2 = steps[1]["result"]["cwd"].as_str().expect("step 2 cwd");
    let cwd3 = steps[2]["result"]["cwd"].as_str().expect("step 3 cwd");
    assert!(
        cwd2.ends_with("/sub2"),
        "override step must report sub2: {cwd2:?}"
    );
    assert!(
        cwd3.ends_with("/sub1"),
        "subsequent step must remain in persisted sub1: {cwd3:?}"
    );
}

#[cfg(feature = "shell")]
#[test]
fn stdin_pipes_utf8_text_into_shell_command() {
    let work = TempDir::new("shell-stdin");
    let cmd = if cfg!(windows) {
        "$data = [Console]::In.ReadToEnd(); Write-Output \"IN:$($data.Trim())\""
    } else {
        "data=$(cat); printf 'IN:%s\n' \"$data\""
    };

    let case = work.write(
        "stdin.yaml",
        &format!(
            "name: Stdin piping\nsteps:\n  - shell.exec:\n      command: {}\n      stdin: \"hello-utf8-你好\"\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.stdout\n        contains: \"IN:hello-utf8-你好\"\n",
            yaml_escape(cmd)
        ),
    );

    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
}

#[cfg(feature = "shell")]
#[test]
fn non_zero_exit_code_is_returned_cleanly_and_preserves_state() {
    let work = TempDir::new("shell-nonzero");
    fs::create_dir_all(work.path().join("sub1")).expect("sub1 must exist");

    let (step1_cmd, step2_cmd) = if cfg!(windows) {
        (
            "Set-Location sub1; $env:AFTER_FAIL = 'kept'; [Console]::Error.WriteLine('failed softly'); exit 7",
            "Write-Output \"KEPT:$($env:AFTER_FAIL)\"",
        )
    } else {
        (
            "cd sub1 && export AFTER_FAIL=kept && printf 'failed softly\n' >&2 && exit 7",
            "printf 'KEPT:%s\n' \"$AFTER_FAIL\"",
        )
    };

    let case = work.write(
        "nonzero.yaml",
        &format!(
            "name: Non-zero exit code\nsteps:\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 7\n      - path: $.stderr\n        contains: \"failed softly\"\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.stdout\n        contains: \"KEPT:kept\"\n",
            yaml_escape(step1_cmd),
            yaml_escape(step2_cmd),
        ),
    );

    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let cwd2 = report["cases"][0]["steps"][1]["result"]["cwd"]
        .as_str()
        .expect("step 2 cwd");
    assert!(
        cwd2.ends_with("/sub1"),
        "cwd change before non-zero exit must persist: {cwd2:?}"
    );
}

#[cfg(feature = "shell")]
#[test]
fn timeout_kills_sleeping_process_tree_and_returns_timeout_error() {
    let work = TempDir::new("shell-timeout");
    let cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 30"
    } else {
        "sleep 30"
    };

    let case = work.write(
        "timeout.yaml",
        &format!(
            "name: Timeout kill\nsteps:\n  - shell.exec:\n      command: {}\n      timeout_ms: 400\n",
            yaml_escape(cmd)
        ),
    );

    let started = Instant::now();
    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    let elapsed = started.elapsed();

    assert_eq!(
        output.status.code(),
        Some(5),
        "timeout must exit with code 5; stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "timed-out shell process tree must be killed promptly, took {elapsed:?}"
    );
    let report = json_stdout(&output);
    assert_eq!(report["cases"][0]["steps"][0]["status"], "error");
    assert_eq!(
        report["cases"][0]["steps"][0]["error"]["kind"], "timeout",
        "expected timeout error kind: {report}"
    );
}

#[cfg(feature = "shell")]
#[test]
fn max_output_bytes_truncates_large_output_and_keeps_state_intact() {
    let work = TempDir::new("shell-truncate");
    fs::create_dir_all(work.path().join("after_trunc")).expect("subdir must exist");

    let (step1_cmd, step2_cmd) = if cfg!(windows) {
        (
            "Set-Location after_trunc; $env:AFTER_TRUNC = 'ok'; Write-Output ('A' * 32768)",
            "Write-Output \"TRUNC_STATE:$($env:AFTER_TRUNC)\"",
        )
    } else {
        (
            "cd after_trunc && export AFTER_TRUNC=ok && awk 'BEGIN { for (i=0; i<4096; i++) printf \"AAAAAAAA\" }'",
            "printf 'TRUNC_STATE:%s\n' \"$AFTER_TRUNC\"",
        )
    };

    let case = work.write(
        "truncate.yaml",
        &format!(
            "name: Output truncation\nsteps:\n  - shell.exec:\n      command: {}\n      max_output_bytes: 256\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.truncated\n        equals: true\n  - shell.exec:\n      command: {}\n    expect:\n      - path: $.exit_code\n        equals: 0\n      - path: $.stdout\n        contains: \"TRUNC_STATE:ok\"\n",
            yaml_escape(step1_cmd),
            yaml_escape(step2_cmd),
        ),
    );

    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let step1_result = &report["cases"][0]["steps"][0]["result"];
    let captured = step1_result["stdout"]
        .as_str()
        .expect("stdout must be string");
    assert!(
        captured.len() <= 256,
        "truncated stdout must not exceed max_output_bytes (256), got {} bytes",
        captured.len()
    );
    assert_eq!(step1_result["truncated"], Value::Bool(true));
    let cwd2 = report["cases"][0]["steps"][1]["result"]["cwd"]
        .as_str()
        .expect("step 2 cwd");
    assert!(
        cwd2.ends_with("/after_trunc"),
        "state capture must survive truncated stdout: {cwd2:?}"
    );
}

#[cfg(feature = "shell")]
#[test]
fn invalid_arguments_and_missing_shell_fail_with_expected_exit_codes() {
    let work = TempDir::new("shell-errors");

    for (name, yaml) in [
        (
            "empty_cmd.yaml",
            "name: Empty command\nsteps:\n  - shell.exec:\n      command: \"\"\n",
        ),
        (
            "zero_timeout.yaml",
            "name: Zero timeout\nsteps:\n  - shell.exec:\n      command: echo hi\n      timeout_ms: 0\n",
        ),
        (
            "zero_max_bytes.yaml",
            "name: Zero max bytes\nsteps:\n  - shell.exec:\n      command: echo hi\n      max_output_bytes: 0\n",
        ),
        (
            "bad_reset.yaml",
            "name: Bad reset\nsteps:\n  - shell.reset:\n      unexpected: true\n",
        ),
    ] {
        let case = work.write(name, yaml);
        let out = run_da_in(work.path(), &["run", path_str(&case)]);
        assert_eq!(
            out.status.code(),
            Some(3),
            "{name} must fail validation with exit 3; stderr: {:?}",
            stderr(&out)
        );
    }

    let missing_shell = work.write(
        "missing_shell.yaml",
        "name: Missing shell\nsteps:\n  - shell.exec:\n      command: echo hi\n      shell: da-no-such-shell-bin-999\n",
    );
    let out = run_da_in(
        work.path(),
        &["--output", "json", "run", path_str(&missing_shell)],
    );
    assert_eq!(
        out.status.code(),
        Some(4),
        "missing shell binary must return environment error (exit 4); stdout: {}",
        stdout(&out)
    );
    let report = json_stdout(&out);
    let msg = report["cases"][0]["steps"][0]["error"]["message"]
        .as_str()
        .expect("error message");
    assert!(
        msg.contains("da-no-such-shell-bin-999"),
        "error message must name missing shell: {msg}"
    );

    let missing_cwd = work.write(
        "missing_cwd.yaml",
        "name: Missing cwd\nsteps:\n  - shell.exec:\n      command: echo hi\n      cwd: no_such_subdir_xyz\n",
    );
    let out = run_da_in(
        work.path(),
        &["--output", "json", "run", path_str(&missing_cwd)],
    );
    assert_eq!(
        out.status.code(),
        Some(4),
        "missing cwd must return environment error (exit 4); stdout: {}",
        stdout(&out)
    );
}

#[cfg(feature = "shell")]
#[test]
fn secrets_and_inline_credentials_are_redacted_in_output_and_failure_bundles() {
    const ENV_NAME: &str = "DA_TEST_SHELL_SECRET_TOKEN";
    const ENV_SECRET: &str = "s3cr3t-DA-SHELL-ENV-98765";
    const INLINE_SECRET: &str = "inline-tok-NEVER-LEAK-4321";

    let work = TempDir::new("shell-redact");
    let cmd = if cfg!(windows) {
        format!(
            "$env:API_TOKEN = '{INLINE_SECRET}'; Write-Output \"ECHO:$($env:MY_SECRET)\"; exit 0"
        )
    } else {
        format!("export API_TOKEN='{INLINE_SECRET}' && printf 'ECHO:%s\n' \"$MY_SECRET\"")
    };

    let case = work.write(
        "redact.yaml",
        &format!(
            "name: Shell secret redaction\nsteps:\n  - shell.exec:\n      command: {}\n      env:\n        MY_SECRET: ${{env:{ENV_NAME}}}\n        GITHUB_TOKEN: literal-gh-secret-5555\n    expect:\n      - path: $.exit_code\n        equals: 99\n",
            yaml_escape(&cmd)
        ),
    );

    let output = run_da_with_env(
        work.path(),
        &["--output", "json", "run", path_str(&case)],
        &[(ENV_NAME, ENV_SECRET)],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "intentional assertion failure must exit 1; stderr: {:?}",
        stderr(&output)
    );

    let out_text = stdout(&output);
    let err_text = stderr(&output);
    assert!(
        !out_text.contains(ENV_SECRET),
        "env secret leaked to stdout JSON: {out_text}"
    );
    assert!(
        !err_text.contains(ENV_SECRET),
        "env secret leaked to stderr: {err_text}"
    );
    assert!(
        !out_text.contains(INLINE_SECRET),
        "inline API_TOKEN leaked to stdout JSON: {out_text}"
    );
    assert!(
        !out_text.contains("literal-gh-secret-5555"),
        "sensitive env key GITHUB_TOKEN leaked to stdout JSON: {out_text}"
    );

    let failures_dir = work.path().join(".da").join("failures");
    assert!(
        failures_dir.is_dir(),
        "failed case must write failure bundle under .da/failures"
    );
    assert_no_secret_in_tree(&failures_dir, ENV_SECRET, false);
    assert_no_secret_in_tree(&failures_dir, INLINE_SECRET, true);
    assert_no_secret_in_tree(&failures_dir, "literal-gh-secret-5555", true);
}

#[cfg(feature = "shell")]
#[test]
fn session_cli_persists_shell_cwd_and_env_across_processes() {
    let work = TempDir::new("shell-session-cli");
    fs::create_dir_all(work.path().join("workspace_dir")).expect("subdir must exist");

    let start = run_da_in(work.path(), &["--output", "json", "session", "start"]);
    assert_eq!(
        start.status.code(),
        Some(0),
        "session start stderr: {:?}",
        stderr(&start)
    );
    let start_json = json_stdout(&start);
    let session_id = start_json["session_id"]
        .as_str()
        .expect("session start must return session_id")
        .to_string();

    let (cmd1, cmd2) = if cfg!(windows) {
        (
            "Set-Location workspace_dir; $env:SESS_PERSIST = 'across_procs'",
            "Write-Output \"REATTACH:$($env:SESS_PERSIST)\"",
        )
    } else {
        (
            "cd workspace_dir && export SESS_PERSIST=across_procs",
            "printf 'REATTACH:%s\n' \"$SESS_PERSIST\"",
        )
    };

    let step1_payload = json!({ "shell.exec": { "command": cmd1 } }).to_string();
    let step1 = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "step",
            &session_id,
            "--step",
            &step1_payload,
        ],
    );
    assert_eq!(
        step1.status.code(),
        Some(0),
        "step 1 stdout: {}\nstderr: {}",
        stdout(&step1),
        stderr(&step1)
    );

    let step2_payload = json!({ "shell.exec": { "command": cmd2 } }).to_string();
    let step2 = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "step",
            &session_id,
            "--step",
            &step2_payload,
        ],
    );
    assert_eq!(
        step2.status.code(),
        Some(0),
        "step 2 stdout: {}\nstderr: {}",
        stdout(&step2),
        stderr(&step2)
    );
    let step2_json = json_stdout(&step2);
    let step2_out = step2_json["step"]["result"]["stdout"]
        .as_str()
        .expect("step 2 stdout");
    let step2_cwd = step2_json["step"]["result"]["cwd"]
        .as_str()
        .expect("step 2 cwd");
    assert!(
        step2_out.contains("REATTACH:across_procs"),
        "env var must survive detach/reattach: {step2_out:?}"
    );
    assert!(
        step2_cwd.ends_with("/workspace_dir"),
        "cwd must survive detach/reattach: {step2_cwd:?}"
    );

    let reset_payload = json!({ "shell.reset": {} }).to_string();
    let reset = run_da_in(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "step",
            &session_id,
            "--step",
            &reset_payload,
        ],
    );
    assert_eq!(
        reset.status.code(),
        Some(0),
        "reset stdout: {}\nstderr: {}",
        stdout(&reset),
        stderr(&reset)
    );
    let reset_json = json_stdout(&reset);
    assert_eq!(reset_json["step"]["result"]["reset"], Value::Bool(true));

    let stop = run_da_in(
        work.path(),
        &["--output", "json", "session", "stop", &session_id],
    );
    assert_eq!(
        stop.status.code(),
        Some(0),
        "session stop stderr: {:?}",
        stderr(&stop)
    );
}

#[cfg(all(feature = "shell", windows))]
#[test]
fn cmd_shell_override_supports_stateful_cwd_and_env() {
    let work = TempDir::new("shell-cmd-win");
    fs::create_dir_all(work.path().join("cmd_sub")).expect("cmd_sub must exist");

    let case = work.write(
        "cmd_stateful.yaml",
        "name: Windows cmd stateful\n\
         steps:\n\
         \x20 - shell.exec:\n\
         \x20     shell: cmd\n\
         \x20     command: \"cd cmd_sub && set CMD_VAR=from_cmd\"\n\
         \x20   expect:\n\
         \x20     - path: $.exit_code\n\
         \x20       equals: 0\n\
         \x20 - shell.exec:\n\
         \x20     shell: cmd\n\
         \x20     command: \"echo CMD:%CMD_VAR%\"\n\
         \x20   expect:\n\
         \x20     - path: $.exit_code\n\
         \x20       equals: 0\n\
         \x20     - path: $.stdout\n\
         \x20       contains: \"CMD:from_cmd\"\n",
    );

    let output = run_da_in(work.path(), &["--output", "json", "run", path_str(&case)]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let cwd2 = report["cases"][0]["steps"][1]["result"]["cwd"]
        .as_str()
        .expect("step 2 cwd");
    assert!(
        cwd2.ends_with("/cmd_sub"),
        "cmd.exe cwd must persist: {cwd2:?}"
    );
}
