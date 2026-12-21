//! Integration tests for the run-level `manifest.json` attestation and the
//! fail-closed empty selection of `da run`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use crate::support::TempDir;
#[cfg(feature = "cli")]
use serde_json::Value;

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

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths must be valid UTF-8")
}

/// Builds a case whose only step shells out to the `da` binary, so the tests
/// below need the `cli` feature for `cli.run` to be a registered step.
#[cfg(feature = "cli")]
fn passing_case(da_escaped: &str, suite: &str, name: &str) -> String {
    format!(
        "name: {name}\nsuite: {suite}\nsteps:\n  - cli.run:\n      command: \"{da_escaped}\"\n      args: [\"--version\"]\n    expect:\n      - path: $.exit_code\n        equals: 0\n"
    )
}

#[test]
#[cfg(feature = "cli")]
fn recorded_run_writes_a_redacted_run_level_manifest() {
    let dir = TempDir::new("manifest-run");
    let cases = dir.path().join("cases");
    fs::create_dir_all(&cases).expect("cases dir");
    let da_escaped = da().replace('\\', "\\\\");
    fs::write(
        cases.join("health.yaml"),
        format!(
            "name: Secret manifest check\nvars:\n  tok: ${{env:DA_MANIFEST_SECRET}}\nsteps:\n  - cli.run:\n      command: \"{da_escaped}\"\n      args: [\"--version\"]\n      env:\n        SECRET_ECHO: ${{tok}}\n    expect:\n      - path: $.exit_code\n        equals: 0\n"
        ),
    )
    .expect("write case");

    let record = dir.path().join("record");
    let out = Command::new(da())
        .current_dir(dir.path())
        .env("DA_MANIFEST_SECRET", "ultra-secret-manifest-token-77")
        .args(["run", "cases", "--no-bundle", "--record", path_str(&record)])
        .output()
        .expect("run da");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let raw = fs::read_to_string(record.join("manifest.json")).expect("manifest must exist");
    assert!(
        !raw.contains("ultra-secret-manifest-token-77"),
        "secret leaked into the manifest: {raw}"
    );
    let manifest: Value = serde_json::from_str(&raw).expect("manifest must be JSON");
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["da_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["allow_ai"], false);
    assert_eq!(manifest["ai_calls"], 0);
    assert_eq!(manifest["coverage_scope"], "full");
    assert_eq!(manifest["case_count"], 1);
    assert_eq!(manifest["exit_code"], 0);
    assert_eq!(manifest["bailed"], false);
    assert_eq!(manifest["interrupted"], false);
    assert_eq!(manifest["summary"]["cases"], 1);
    assert_eq!(manifest["summary"]["passed"], 1);
    assert_eq!(manifest["filters"]["project"], serde_json::json!([]));
    assert_eq!(manifest["filters"]["suite"], serde_json::json!([]));
    let digest = manifest["cases_digest"].as_str().expect("digest string");
    assert_eq!(digest.len(), 64, "digest: {digest}");
    assert!(manifest.get("usage").is_none());

    // The staging file must never survive a completed run.
    let leftovers: Vec<String> = fs::read_dir(&record)
        .expect("record dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(".manifest-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging files left behind: {leftovers:?}"
    );
}

#[test]
#[cfg(feature = "cli")]
fn manifest_marks_a_filtered_run_as_partial_coverage() {
    let dir = TempDir::new("manifest-partial");
    let cases = dir.path().join("cases");
    fs::create_dir_all(&cases).expect("cases dir");
    let da_escaped = da().replace('\\', "\\\\");
    fs::write(
        cases.join("smoke.yaml"),
        passing_case(&da_escaped, "smoke", "Smoke case"),
    )
    .expect("write smoke case");
    fs::write(
        cases.join("deep.yaml"),
        passing_case(&da_escaped, "deep", "Deep case"),
    )
    .expect("write deep case");

    let record = dir.path().join("record");
    let out = run_da_in(
        dir.path(),
        &[
            "run",
            "cases",
            "--no-bundle",
            "--suite",
            "smoke",
            "--record",
            path_str(&record),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(record.join("manifest.json")).expect("manifest must exist"),
    )
    .expect("manifest must be JSON");
    assert_eq!(manifest["coverage_scope"], "partial");
    assert_eq!(manifest["filters"]["suite"], serde_json::json!(["smoke"]));
    assert_eq!(manifest["case_count"], 1);
    assert_eq!(manifest["summary"]["filtered"], 1);
}

#[test]
#[cfg(feature = "cli")]
fn run_json_output_exposes_allow_ai_and_cases_digest() {
    let dir = TempDir::new("manifest-json");
    let cases = dir.path().join("cases");
    fs::create_dir_all(&cases).expect("cases dir");
    let da_escaped = da().replace('\\', "\\\\");
    fs::write(
        cases.join("health.yaml"),
        passing_case(&da_escaped, "smoke", "Health"),
    )
    .expect("write case");

    let out = run_da_in(
        dir.path(),
        &["--output", "json", "run", "cases", "--no-bundle"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(value["allow_ai"], false);
    let digest = value["cases_digest"].as_str().expect("digest string");
    assert_eq!(digest.len(), 64, "digest: {digest}");
}

#[test]
fn empty_case_directory_fails_closed_without_filters() {
    let dir = TempDir::new("manifest-empty");
    let empty = dir.path().join("empty");
    fs::create_dir_all(&empty).expect("empty dir");

    let out = run_da_in(dir.path(), &["run", path_str(&empty), "--no-bundle"]);
    assert_ne!(
        out.status.code(),
        Some(0),
        "an empty selection must not look like a pass: stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).trim().is_empty(),
        "the failure must be diagnosable"
    );
}
