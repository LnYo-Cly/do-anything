#![cfg(feature = "cli")]
//! End-to-end tests for multi-case suite files and 3-tier lifecycle hooks
//! (`before_all` / `after_all` / `before_each` / `after_each`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

fn da_bin() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("da-hooks-{}-{}-{label}", std::process::id(), id));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&full, content).expect("write fixture file");
        full
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Compiles a tiny cross-platform Rust helper executable so hook ordering,
/// variable emission, forced failures, and parallel `--jobs` barrier sync
/// behave identically across Windows, Linux, and macOS without shell quirks.
fn build_hook_helper(dir: &Path) -> String {
    let src = dir.join("hook_helper.rs");
    let exe_name = if cfg!(windows) {
        "hook_helper.exe"
    } else {
        "hook_helper"
    };
    let bin = dir.join(exe_name);
    fs::write(
        &src,
        r#"
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

fn append_line(log: &str, line: &str) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("open log");
    let buf = format!("{line}\n");
    f.write_all(buf.as_bytes()).expect("write log");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("append") => {
            append_line(&args[1], &args[2]);
            print!("{}", &args[2]);
        }
        Some("emit") => {
            append_line(&args[1], &args[2]);
            print!("{}", &args[3]);
        }
        Some("fail") => {
            append_line(&args[1], &args[2]);
            eprintln!("forced failure: {}", &args[2]);
            std::process::exit(1);
        }
        Some("barrier") => {
            let sync_dir = PathBuf::from(&args[1]);
            let log = &args[2];
            let id = &args[3];
            let peer = &args[4];
            fs::write(sync_dir.join(format!("{id}.ready")), b"1").expect("write ready");
            let peer_file = sync_dir.join(format!("{peer}.ready"));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !peer_file.exists() {
                if Instant::now() >= deadline {
                    eprintln!("barrier timeout waiting for peer `{peer}`");
                    std::process::exit(2);
                }
                thread::sleep(Duration::from_millis(10));
            }
            append_line(log, &format!("parallel:{id}"));
            print!("ok");
        }
        other => {
            eprintln!("unknown subcommand: {other:?}");
            std::process::exit(2);
        }
    }
}
"#,
    )
    .expect("write hook helper source");

    let status = Command::new("rustc")
        .arg("-O")
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("run rustc for hook helper");
    assert!(status.success(), "rustc must compile hook_helper");
    bin.to_string_lossy().replace('\\', "/")
}

fn run_da(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da_bin());
    cmd.current_dir(cwd).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("execute da binary")
}

fn read_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn three_tier_hooks_order_saved_vars_and_secret_redaction() {
    let tmp = TempDir::new("three-tier");
    let helper = build_hook_helper(tmp.path());
    let log_path = tmp.path().join("trace.log");
    let log = log_path.to_string_lossy().replace('\\', "/");
    let secret = "s3cr3t-hook-token-9981";
    let summary_path = tmp.path().join("summary.md");

    tmp.write(
        "da.yaml",
        &format!(
            r#"version: 1
defaults:
  jobs: 1
  vars:
    HELPER: "{helper}"
    LOG: "{log}"
    API_KEY: "${{env:DA_TEST_HOOK_SECRET}}"
  before_all:
    - cli.run:
        command: "${{HELPER}}"
        args: ["emit", "${{LOG}}", "defaults.before_all:${{API_KEY}}", "def_tok"]
      save:
        def_saved: $.stdout
  before_each:
    - cli.run:
        command: "${{HELPER}}"
        args: ["emit", "${{LOG}}", "defaults.before_each:${{proj_saved}}", "d_each"]
      save:
        def_each_saved: $.stdout
  after_each:
    - cli.run:
        command: "${{HELPER}}"
        args: ["append", "${{LOG}}", "defaults.after_each:${{case_saved}}"]
  after_all:
    - cli.run:
        command: "${{HELPER}}"
        args: ["append", "${{LOG}}", "defaults.after_all:${{def_saved}}"]
projects:
  web:
    paths:
      - suites/orders.yaml
    before_all:
      - cli.run:
          command: "${{HELPER}}"
          args: ["emit", "${{LOG}}", "project.before_all:${{def_saved}}", "proj_tok"]
        save:
          proj_saved: $.stdout
    before_each:
      - cli.run:
          command: "${{HELPER}}"
          args: ["emit", "${{LOG}}", "project.before_each:${{file_saved}}", "p_each"]
        save:
          proj_each_saved: $.stdout
    after_each:
      - cli.run:
          command: "${{HELPER}}"
          args: ["append", "${{LOG}}", "project.after_each:${{case_saved}}"]
    after_all:
      - cli.run:
          command: "${{HELPER}}"
          args: ["append", "${{LOG}}", "project.after_all:${{proj_saved}}"]
"#
        ),
    );

    tmp.write(
        "suites/orders.yaml",
        r#"name: Orders suite
suite: orders
before_all:
  - cli.run:
      command: "${HELPER}"
      args: ["emit", "${LOG}", "file.before_all:${proj_saved}", "file_tok"]
    save:
      file_saved: $.stdout
before_each:
  - cli.run:
      command: "${HELPER}"
      args: ["emit", "${LOG}", "file.before_each:${proj_each_saved}", "f_each"]
    save:
      file_each_saved: $.stdout
after_each:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "file.after_each:${case_saved}"]
after_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "file.after_all:${file_saved}"]
cases:
  - name: Create order
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["emit", "${LOG}", "case1:${def_saved}:${proj_saved}:${file_saved}:${def_each_saved}:${proj_each_saved}:${file_each_saved}", "c1_tok"]
        save:
          case_saved: $.stdout
        expect:
          - path: $.exit_code
            equals: 0
    finally:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "case1.finally:${case_saved}"]
  - name: Refund order
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["emit", "${LOG}", "case2:${file_saved}:${file_each_saved}", "c2_tok"]
        save:
          case_saved: $.stdout
        expect:
          - path: $.exit_code
            equals: 0
"#,
    );

    let out = run_da(
        tmp.path(),
        &[
            "--output",
            "json",
            "run",
            "--config",
            "da.yaml",
            "--no-bundle",
            "--summary-md",
            summary_path.to_str().expect("summary path"),
        ],
        &[("DA_TEST_HOOK_SECRET", secret)],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains(secret) && !stderr.contains(secret),
        "env secret must be redacted from CLI output"
    );
    let summary_md = fs::read_to_string(&summary_path).expect("read summary md");
    assert!(
        !summary_md.contains(secret),
        "env secret must be redacted from summary markdown"
    );

    let json: Value = serde_json::from_str(&stdout).expect("valid JSON output");
    assert_eq!(json["ok"], true);
    assert_eq!(json["cases"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        json["cases"][0]["before_each"].as_array().map(Vec::len),
        Some(3),
        "defaults + project + file before_each"
    );
    assert_eq!(
        json["cases"][0]["after_each"].as_array().map(Vec::len),
        Some(3),
        "file + project + defaults after_each"
    );
    let hooks = json["hooks"].as_array().expect("hooks array");
    assert_eq!(hooks.len(), 4);
    assert_eq!(hooks[0]["scope"], "project");
    assert_eq!(hooks[0]["phase"], "before_all");
    assert_eq!(hooks[1]["scope"], "file");
    assert_eq!(hooks[1]["phase"], "before_all");
    assert_eq!(hooks[2]["scope"], "file");
    assert_eq!(hooks[2]["phase"], "after_all");
    assert_eq!(hooks[3]["scope"], "project");
    assert_eq!(hooks[3]["phase"], "after_all");

    let trace = read_lines(&log_path);
    assert_eq!(
        trace,
        vec![
            format!("defaults.before_all:{secret}"),
            "project.before_all:def_tok".to_string(),
            "file.before_all:proj_tok".to_string(),
            "defaults.before_each:proj_tok".to_string(),
            "project.before_each:file_tok".to_string(),
            "file.before_each:p_each".to_string(),
            "case1:def_tok:proj_tok:file_tok:d_each:p_each:f_each".to_string(),
            "case1.finally:c1_tok".to_string(),
            "file.after_each:c1_tok".to_string(),
            "project.after_each:c1_tok".to_string(),
            "defaults.after_each:c1_tok".to_string(),
            "defaults.before_each:proj_tok".to_string(),
            "project.before_each:file_tok".to_string(),
            "file.before_each:p_each".to_string(),
            "case2:file_tok:f_each".to_string(),
            "file.after_each:c2_tok".to_string(),
            "project.after_each:c2_tok".to_string(),
            "defaults.after_each:c2_tok".to_string(),
            "file.after_all:file_tok".to_string(),
            "project.after_all:proj_tok".to_string(),
            "defaults.after_all:def_tok".to_string(),
        ]
    );
}

#[test]
fn parallel_jobs_isolate_cases_between_file_before_all_and_after_all() {
    let tmp = TempDir::new("parallel-jobs");
    let helper = build_hook_helper(tmp.path());
    let sync_dir = tmp.path().join("sync");
    fs::create_dir_all(&sync_dir).expect("create sync dir");
    let sync = sync_dir.to_string_lossy().replace('\\', "/");
    let log_path = tmp.path().join("parallel.log");
    let log = log_path.to_string_lossy().replace('\\', "/");

    let suite_file = tmp.write(
        "suite.yaml",
        &format!(
            r#"vars:
  HELPER: "{helper}"
  SYNC: "{sync}"
  LOG: "{log}"
before_all:
  - cli.run:
      command: "${{HELPER}}"
      args: ["append", "${{LOG}}", "file.before_all"]
before_each:
  - cli.run:
      command: "${{HELPER}}"
      args: ["append", "${{LOG}}", "before_each:${{CASE_ID}}"]
after_each:
  - cli.run:
      command: "${{HELPER}}"
      args: ["append", "${{LOG}}", "after_each:${{CASE_ID}}"]
after_all:
  - cli.run:
      command: "${{HELPER}}"
      args: ["append", "${{LOG}}", "file.after_all"]
cases:
  - name: Worker A
    vars:
      CASE_ID: "a"
    steps:
      - cli.run:
          command: "${{HELPER}}"
          args: ["barrier", "${{SYNC}}", "${{LOG}}", "a", "b"]
        expect:
          - path: $.exit_code
            equals: 0
  - name: Worker B
    vars:
      CASE_ID: "b"
    steps:
      - cli.run:
          command: "${{HELPER}}"
          args: ["barrier", "${{SYNC}}", "${{LOG}}", "b", "a"]
        expect:
          - path: $.exit_code
            equals: 0
"#
        ),
    );

    let out = run_da(
        tmp.path(),
        &[
            "--output",
            "json",
            "run",
            "--jobs",
            "2",
            "--no-bundle",
            suite_file.to_str().expect("suite path"),
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let trace = read_lines(&log_path);
    assert_eq!(trace.first().map(String::as_str), Some("file.before_all"));
    assert_eq!(trace.last().map(String::as_str), Some("file.after_all"));
    assert!(trace.iter().any(|l| l == "parallel:a"), "{trace:?}");
    assert!(trace.iter().any(|l| l == "parallel:b"), "{trace:?}");
    assert!(trace.iter().any(|l| l == "before_each:a"), "{trace:?}");
    assert!(trace.iter().any(|l| l == "before_each:b"), "{trace:?}");
    assert!(trace.iter().any(|l| l == "after_each:a"), "{trace:?}");
    assert!(trace.iter().any(|l| l == "after_each:b"), "{trace:?}");
}

#[test]
fn reverse_teardown_on_before_all_before_each_failure_and_bail() {
    // 1. Failing `project.before_all` skips files & cases while still unwinding
    //    `project.after_all` -> `defaults.after_all` and surfacing hooks in `--summary-md`.
    let tmp1 = TempDir::new("fail-before-all");
    let helper1 = build_hook_helper(tmp1.path());
    let log1_path = tmp1.path().join("trace1.log");
    let log1 = log1_path.to_string_lossy().replace('\\', "/");
    let summary1 = tmp1.path().join("summary1.md");

    tmp1.write(
        "da.yaml",
        &format!(
            r#"version: 1
defaults:
  vars:
    HELPER: "{helper1}"
    LOG: "{log1}"
  before_all:
    - cli.run:
        command: "${{HELPER}}"
        args: ["append", "${{LOG}}", "defaults.before_all"]
  after_all:
    - cli.run:
        command: "${{HELPER}}"
        args: ["append", "${{LOG}}", "defaults.after_all"]
projects:
  api:
    paths:
      - suite.yaml
    before_all:
      - cli.run:
          command: "${{HELPER}}"
          args: ["fail", "${{LOG}}", "project.before_all.boom"]
        expect:
          - path: $.exit_code
            equals: 0
    after_all:
      - cli.run:
          command: "${{HELPER}}"
          args: ["append", "${{LOG}}", "project.after_all"]
"#
        ),
    );
    tmp1.write(
        "suite.yaml",
        r#"before_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "file.before_all.never"]
after_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "file.after_all.never"]
cases:
  - name: Never runs 1
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "case1.never"]
  - name: Never runs 2
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "case2.never"]
"#,
    );

    let out1 = run_da(
        tmp1.path(),
        &[
            "--output",
            "json",
            "run",
            "--config",
            "da.yaml",
            "--no-bundle",
            "--summary-md",
            summary1.to_str().expect("summary1"),
        ],
        &[],
    );
    assert_eq!(
        out1.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out1.stdout)
    );
    let json1: Value = serde_json::from_slice(&out1.stdout).expect("valid JSON");
    assert_eq!(json1["ok"], false);
    assert_eq!(json1["summary"]["cases"], 0);
    assert_eq!(json1["summary"]["not_run"], 2);
    assert_eq!(
        read_lines(&log1_path),
        vec![
            "defaults.before_all",
            "project.before_all.boom",
            "project.after_all",
            "defaults.after_all",
        ]
    );
    let md1 = fs::read_to_string(&summary1).expect("read summary1");
    assert!(md1.contains("### Failing Lifecycle Hooks"), "{md1}");
    assert!(md1.contains("`before_all`"), "{md1}");

    // 2. Failing `file.before_each` skips case steps & `finally`, unwinds
    //    `file.after_each` -> `project.after_each`, and under `--bail` stops
    //    case 2 while still running `file.after_all` -> `project.after_all`.
    let tmp2 = TempDir::new("fail-before-each-bail");
    let helper2 = build_hook_helper(tmp2.path());
    let log2_path = tmp2.path().join("trace2.log");
    let log2 = log2_path.to_string_lossy().replace('\\', "/");

    tmp2.write(
        "da.yaml",
        &format!(
            r#"version: 1
defaults:
  jobs: 1
  vars:
    HELPER: "{helper2}"
    LOG: "{log2}"
projects:
  api:
    paths:
      - suite.yaml
    before_each:
      - cli.run:
          command: "${{HELPER}}"
          args: ["append", "${{LOG}}", "project.before_each"]
    after_each:
      - cli.run:
          command: "${{HELPER}}"
          args: ["append", "${{LOG}}", "project.after_each"]
    after_all:
      - cli.run:
          command: "${{HELPER}}"
          args: ["append", "${{LOG}}", "project.after_all"]
"#
        ),
    );
    tmp2.write(
        "suite.yaml",
        r#"before_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "file.before_all"]
before_each:
  - cli.run:
      command: "${HELPER}"
      args: ["fail", "${LOG}", "file.before_each.boom"]
    expect:
      - path: $.exit_code
        equals: 0
after_each:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "file.after_each"]
after_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "file.after_all"]
cases:
  - name: First failing in before_each
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "case1.step.never"]
    finally:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "case1.finally.never"]
  - name: Bailed second case
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "case2.never"]
"#,
    );

    let out2 = run_da(
        tmp2.path(),
        &[
            "--output",
            "json",
            "run",
            "--config",
            "da.yaml",
            "--bail",
            "--no-bundle",
        ],
        &[],
    );
    assert_eq!(
        out2.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out2.stdout)
    );
    let json2: Value = serde_json::from_slice(&out2.stdout).expect("valid JSON");
    assert_eq!(json2["bailed"], true);
    assert_eq!(json2["summary"]["cases"], 1);
    assert_eq!(json2["summary"]["not_run"], 1);
    assert_eq!(
        read_lines(&log2_path),
        vec![
            "file.before_all",
            "project.before_each",
            "file.before_each.boom",
            "file.after_each",
            "project.after_each",
            "file.after_all",
            "project.after_all",
        ]
    );
}

#[test]
fn lint_validates_hooks_filter_skips_unselected_file_hooks_and_zero_token_gate_blocks_ai_hooks() {
    let tmp = TempDir::new("lint-filter-ai");
    let helper = build_hook_helper(tmp.path());
    let log_path = tmp.path().join("filter.log");
    let log = log_path.to_string_lossy().replace('\\', "/");

    // 1. Valid multi-case suite + workspace hooks referencing upstream saved vars pass `da lint`.
    tmp.write(
        "da.yaml",
        &format!(
            r#"version: 1
defaults:
  vars:
    HELPER: "{helper}"
    LOG: "{log}"
projects:
  demo:
    paths:
      - suites/
    before_all:
      - cli.run:
          command: "${{HELPER}}"
          args: ["emit", "${{LOG}}", "proj.before", "ptok"]
        save:
          proj_tok: $.stdout
"#
        ),
    );
    tmp.write(
        "suites/smoke.yaml",
        r#"before_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "smoke.before:${proj_tok}"]
after_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "smoke.after"]
cases:
  - name: Smoke check
    tags: [smoke]
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "smoke.case:${proj_tok}"]
"#,
    );
    tmp.write(
        "suites/slow.yaml",
        r#"before_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "slow.before.should_not_run"]
after_all:
  - cli.run:
      command: "${HELPER}"
      args: ["append", "${LOG}", "slow.after.should_not_run"]
cases:
  - name: Slow check
    tags: [slow]
    steps:
      - cli.run:
          command: "${HELPER}"
          args: ["append", "${LOG}", "slow.case.should_not_run"]
"#,
    );

    let lint_ok = run_da(
        tmp.path(),
        &["--output", "json", "lint", "--config", "da.yaml"],
        &[],
    );
    assert_eq!(
        lint_ok.status.code(),
        Some(0),
        "valid hooks must pass lint:\n{}",
        String::from_utf8_lossy(&lint_ok.stdout)
    );
    let lint_json: Value = serde_json::from_slice(&lint_ok.stdout).expect("valid lint JSON");
    assert_eq!(lint_json["ok"], true);
    assert_eq!(lint_json["files"], 2);
    assert_eq!(lint_json["cases"].as_array().map(Vec::len), Some(2));

    // 2. Filtering to `--tag smoke` skips `suites/slow.yaml` hooks completely.
    let run_filtered = run_da(
        tmp.path(),
        &[
            "--output",
            "json",
            "run",
            "--config",
            "da.yaml",
            "--tag",
            "smoke",
            "--no-bundle",
        ],
        &[],
    );
    assert_eq!(
        run_filtered.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run_filtered.stdout)
    );
    assert_eq!(
        read_lines(&log_path),
        vec![
            "proj.before",
            "smoke.before:ptok",
            "smoke.case:ptok",
            "smoke.after"
        ]
    );

    // 3. Invalid hook step & undefined variable are rejected by `da lint` with exit code 3.
    let bad_hook = tmp.write(
        "bad_hook.yaml",
        r#"before_all:
  - unknown.hook_step: {}
after_all:
  - cli.run:
      command: "${missing_hook_var}"
cases:
  - name: Good case
    steps:
      - cli.run:
          command: "da"
"#,
    );
    let lint_bad = run_da(
        tmp.path(),
        &[
            "--output",
            "json",
            "lint",
            bad_hook.to_str().expect("bad path"),
        ],
        &[],
    );
    assert_eq!(lint_bad.status.code(), Some(3));
    let bad_json: Value = serde_json::from_slice(&lint_bad.stdout).expect("bad lint JSON");
    assert_eq!(bad_json["ok"], false);
    assert_eq!(bad_json["errors"].as_array().map(Vec::len), Some(2));

    // 4. Default 0-token gate rejects `ai.*` steps declared inside lifecycle hooks with exit 2.
    let ai_hook = tmp.write(
        "ai_hook.yaml",
        r#"before_all:
  - ai.judge:
      rubric: "Page loaded cleanly"
cases:
  - name: Plain case
    steps:
      - cli.run:
          command: "da"
          args: ["--version"]
"#,
    );
    let run_ai_blocked = run_da(
        tmp.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            ai_hook.to_str().expect("ai hook path"),
        ],
        &[],
    );
    assert_eq!(
        run_ai_blocked.status.code(),
        Some(2),
        "0-token gate must block ai.* inside hooks with exit 2:\n{}",
        String::from_utf8_lossy(&run_ai_blocked.stderr)
    );
}
