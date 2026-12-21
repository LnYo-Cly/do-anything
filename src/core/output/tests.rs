
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use super::*;
use crate::core::report::{ProblemKind, StepStatus};

fn failing_outcome() -> RunOutcome {
    RunOutcome::Completed(crate::core::report::RunReport {
        cases: vec![CaseReport {
            file: PathBuf::from("cases/login.yaml"),
            case_sha256: None,
            name: "Login".to_string(),
            project: Some("shop".to_string()),
            suite: Some("smoke".to_string()),
            layer: Some("api".to_string()),
            tags: vec!["smoke".to_string()],
            overridden_vars: Vec::new(),
            status: CaseStatus::Failed,
            duration: Duration::from_millis(3),
            before_each: Vec::new(),
            steps: vec![StepReport {
                name: "sample.call".to_string(),
                status: StepStatus::Failed,
                duration: Duration::from_millis(2),
                args: None,
                result: Some(json!({"status": 200})),
                target_bounds: None,
                saved: BTreeMap::new(),
                assertions: vec![AssertionReport {
                    path: "$.status".to_string(),
                    comparison: "equals".to_string(),
                    expected: json!(201),
                    actual: Some(json!(200)),
                    passed: false,
                    message: None,
                }],
                healed: false,
                overlays_dismissed: Vec::new(),
                error: Some(Problem {
                    kind: ProblemKind::Assertion,
                    message: "1 of 1 assertions failed".to_string(),
                }),
            }],
            finally: Vec::new(),
            after_each: Vec::new(),
            error: Some(Problem {
                kind: ProblemKind::Assertion,
                message: "1 of 1 assertions failed".to_string(),
            }),
            close_errors: Vec::new(),
            bundle: Some(PathBuf::from(".da/failures/17-42/0-Login")),
            local_only: false,
            local_only_reason: None,
            attempts: 1,
            flaky: false,
        }],
        hooks: Vec::new(),
        filtered: 2,
        duration: Duration::from_millis(4),
        bundle_errors: Vec::new(),
        interrupted: false,
        bailed: false,
        not_run: 0,
        skipped_resumed: 0,
        usage: None,
    })
}

/// A passing case whose first, optional step could not find its target.
fn optional_skip_outcome() -> RunOutcome {
    RunOutcome::Completed(crate::core::report::RunReport {
        cases: vec![CaseReport {
            file: PathBuf::from("cases/banner.yaml"),
            case_sha256: None,
            name: "Banner".to_string(),
            project: None,
            suite: None,
            layer: None,
            tags: Vec::new(),
            overridden_vars: Vec::new(),
            status: CaseStatus::Passed,
            duration: Duration::from_millis(5),
            before_each: Vec::new(),
            steps: vec![
                StepReport {
                    name: "sample.click".to_string(),
                    status: StepStatus::Skipped,
                    duration: Duration::from_millis(2),
                    args: None,
                    result: Some(json!({"found": false})),
                    target_bounds: None,
                    saved: BTreeMap::new(),
                    assertions: vec![AssertionReport {
                        path: "$.found".to_string(),
                        comparison: "equals".to_string(),
                        expected: json!(true),
                        actual: Some(json!(false)),
                        passed: false,
                        message: None,
                    }],
                    healed: false,
                    overlays_dismissed: Vec::new(),
                    error: Some(Problem {
                        kind: ProblemKind::Assertion,
                        message: "1 of 1 assertions failed".to_string(),
                    }),
                },
                StepReport {
                    name: "sample.after".to_string(),
                    status: StepStatus::Passed,
                    duration: Duration::from_millis(1),
                    args: None,
                    result: Some(json!({"ok": true})),
                    target_bounds: None,
                    saved: BTreeMap::new(),
                    assertions: Vec::new(),
                    healed: false,
                    overlays_dismissed: Vec::new(),
                    error: None,
                },
            ],
            finally: Vec::new(),
            after_each: Vec::new(),
            error: None,
            close_errors: Vec::new(),
            bundle: None,
            local_only: false,
            local_only_reason: None,
            attempts: 1,
            flaky: false,
        }],
        hooks: Vec::new(),
        filtered: 0,
        duration: Duration::from_millis(5),
        bundle_errors: Vec::new(),
        interrupted: false,
        bailed: false,
        not_run: 0,
        skipped_resumed: 0,
        usage: None,
    })
}

#[test]
fn a_skipped_optional_step_keeps_its_evidence_in_json() {
    let rendered = render(&optional_skip_outcome(), Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&rendered.stdout).expect("stdout must be JSON");

    let case = &value["cases"][0];
    assert_eq!(case["status"], "passed");
    assert_eq!(case["error"], Value::Null);
    assert_eq!(case["steps"][0]["status"], "skipped");
    assert_eq!(
        case["steps"][0]["error"]["kind"], "assertion",
        "the reason it was skipped must stay readable, got: {case}"
    );
    assert_eq!(case["steps"][0]["result"], json!({"found": false}));
    assert_eq!(case["steps"][0]["assertions"][0]["passed"], false);
    assert_eq!(case["steps"][0]["assertions"][0]["expected"], true);
    assert_eq!(value["summary"]["steps_skipped"], 1);
    assert_eq!(value["summary"]["cases_passed"], 1);
    assert_eq!(value["ok"], true);
}

#[test]
fn text_names_an_optional_step_that_was_skipped() {
    let rendered = render(&optional_skip_outcome(), Format::Text, &Secrets::new());

    assert!(
        rendered
            .stdout
            .contains("  sample.click (optional): 1 of 1 assertions failed"),
        "got: {}",
        rendered.stdout
    );
    assert!(
        rendered
            .stdout
            .contains("    $.found equals true (actual false)"),
        "the failed assertion must stay visible, got: {}",
        rendered.stdout
    );
    assert!(
        rendered.stdout.contains("1 skipped"),
        "the summary must count the skipped step, got: {}",
        rendered.stdout
    );
    assert!(
        !rendered.stdout.contains("sample.after"),
        "a step that passed prints no line, got: {}",
        rendered.stdout
    );
}

#[test]
fn text_stays_quiet_about_a_step_that_never_ran() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("the fixture must be a completed run");
    };
    report.cases[0].steps.push(StepReport {
        name: "sample.never".to_string(),
        status: StepStatus::Skipped,
        duration: Duration::ZERO,
        args: None,
        result: None,
        target_bounds: None,
        saved: BTreeMap::new(),
        assertions: Vec::new(),
        healed: false,
        overlays_dismissed: Vec::new(),
        error: None,
    });
    let rendered = render(
        &RunOutcome::Completed(report),
        Format::Text,
        &Secrets::new(),
    );

    assert!(
        !rendered.stdout.contains("sample.never"),
        "an unexecuted step prints nothing, got: {}",
        rendered.stdout
    );
    assert!(
        !rendered.stdout.contains("(optional)"),
        "only a skipped optional step carries the note, got: {}",
        rendered.stdout
    );
}

#[test]
fn text_lists_the_path_the_expected_value_and_the_actual_value() {
    let rendered = render(&failing_outcome(), Format::Text, &Secrets::new());

    assert!(rendered.stderr.is_empty());
    assert!(
        rendered
            .stdout
            .contains("FAIL cases/login.yaml [Login] 3 ms")
    );
    assert!(
        rendered.stdout.contains("$.status equals 201 (actual 200)"),
        "got: {}",
        rendered.stdout
    );
    assert!(
        rendered
            .stdout
            .contains("  bundle: .da/failures/17-42/0-Login"),
        "the bundle path belongs under the failed case, got: {}",
        rendered.stdout
    );
    assert!(rendered.stdout.contains("Summary: 1 case"));
    assert!(
        rendered.stdout.contains("0 errors, 2 filtered"),
        "the summary must count the filtered cases, got: {}",
        rendered.stdout
    );
}

#[test]
fn json_is_one_object_with_the_documented_fields() {
    let rendered = render(&failing_outcome(), Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&rendered.stdout).expect("stdout must be JSON");

    assert_eq!(value["ok"], false);
    assert_eq!(value["summary"]["cases"], 1);
    assert_eq!(value["summary"]["filtered"], 2);
    assert_eq!(value["summary"]["cases_failed"], 1);
    assert_eq!(value["summary"]["steps_failed"], 1);
    assert_eq!(value["cases"][0]["project"], "shop");
    assert_eq!(value["cases"][0]["suite"], "smoke");
    assert_eq!(value["cases"][0]["layer"], "api");
    assert_eq!(value["cases"][0]["tags"], json!(["smoke"]));
    assert_eq!(value["cases"][0]["duration_ms"], 3);
    assert_eq!(value["cases"][0]["bundle"], ".da/failures/17-42/0-Login");
    assert_eq!(value["cases"][0]["steps"][0]["status"], "failed");
    assert_eq!(
        value["cases"][0]["steps"][0]["assertions"][0]["passed"],
        false
    );
    assert_eq!(
        value["cases"][0]["steps"][0]["assertions"][0]["actual"],
        200
    );
    assert_eq!(value["cases"][0]["steps"][0]["error"]["kind"], "assertion");
    assert_eq!(value["errors"], json!([]));
    assert_eq!(value["bundle_errors"], json!([]));
}

#[test]
fn reported_paths_use_forward_slashes_on_every_platform() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("the fixture must be a completed run");
    };
    report.cases[0].file = PathBuf::from(r"G:\cases\login.yaml");
    report.cases[0].bundle = Some(PathBuf::from(r"G:\cases\.da\failures\1-0-Login"));
    let outcome = RunOutcome::Completed(report);

    let json = render(&outcome, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["cases"][0]["file"], "G:/cases/login.yaml");
    assert_eq!(
        value["cases"][0]["bundle"],
        "G:/cases/.da/failures/1-0-Login"
    );

    let text = render(&outcome, Format::Text, &Secrets::new());
    assert!(
        !text.stdout.contains('\\'),
        "text output must not mix separators, got: {}",
        text.stdout
    );
}

#[test]
fn a_bundle_that_could_not_be_written_is_reported_without_changing_the_verdict() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("the fixture must be a completed run");
    };
    report
        .bundle_errors
        .push("could not write the bundle".to_string());
    report.cases[0].bundle = None;
    let outcome = RunOutcome::Completed(report);

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);

    let text = render(&outcome, Format::Text, &Secrets::new());
    assert!(
        text.stderr.contains("could not write the bundle"),
        "got: {}",
        text.stderr
    );
    assert!(!text.stdout.contains("bundle:"), "got: {}", text.stdout);

    let json = render(&outcome, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["bundle_errors"][0], "could not write the bundle");
    assert_eq!(value["cases"][0]["bundle"], Value::Null);
    assert!(
        json.stderr.contains("could not write the bundle"),
        "got: {}",
        json.stderr
    );
}

#[test]
fn rejected_input_is_reported_on_stderr_and_as_json_errors() {
    let outcome = RunOutcome::Rejected {
        errors: vec![crate::core::case::CaseError::invalid(
            PathBuf::from("broken.yaml"),
            "line 2: unknown field",
        )],
    };

    let text = render(&outcome, Format::Text, &Secrets::new());
    assert!(text.stdout.is_empty());
    assert!(text.stderr.contains("broken.yaml"), "got: {}", text.stderr);

    let json = render(&outcome, Format::Json, &Secrets::new());
    assert!(json.stderr.is_empty());
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["cases"], json!([]));
    assert_eq!(value["errors"][0]["file"], "broken.yaml");
}

#[test]
fn a_filter_that_matches_nothing_is_a_diagnostic_and_a_json_error() {
    let outcome = RunOutcome::NoMatch {
        message: "no case matched --tag \"missing\"; the discovered cases use tags: `smoke`"
            .to_string(),
    };

    let text = render(&outcome, Format::Text, &Secrets::new());
    assert!(text.stdout.is_empty());
    assert!(
        text.stderr.contains("--tag \"missing\""),
        "got: {}",
        text.stderr
    );

    let json = render(&outcome, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["summary"]["cases"], 0);
    assert_eq!(value["cases"], json!([]));
    assert_eq!(value["errors"], json!([]));
    assert!(
        value["filter_error"]
            .as_str()
            .is_some_and(|message| message.contains("`smoke`")),
        "got: {value}"
    );
    assert!(
        json.stderr.contains("--tag \"missing\""),
        "got: {}",
        json.stderr
    );
}

#[test]
fn lint_text_puts_one_error_per_line_and_ends_with_a_summary() {
    let report = LintReport {
        warnings: Vec::new(),
        files: 2,
        errors: vec![
            CaseError::invalid(PathBuf::from("a.yaml"), "line 2: unknown field"),
            CaseError::invalid(PathBuf::from("b.yaml"), "step 1: undefined variable"),
        ],
        cases: Vec::new(),
        ..LintReport::default()
    };

    let rendered = render_lint(&report, Format::Text, &Secrets::new());

    assert!(rendered.stderr.is_empty());
    assert_eq!(
        rendered.stdout,
        "a.yaml: line 2: unknown field\nb.yaml: step 1: undefined variable\nChecked 2 files: 2 errors.\n"
    );
}

#[test]
fn lint_text_prints_warnings_on_stderr_and_counts_them() {
    let report = LintReport {
        warnings: vec![crate::core::case::CaseWarning {
            file: PathBuf::from("coords.yaml"),
            message: "line 7 column 5: step 2: `browser.click` uses explicit coordinates"
                .to_string(),
        }],
        files: 1,
        errors: Vec::new(),
        cases: Vec::new(),
        ..LintReport::default()
    };

    let rendered = render_lint(&report, Format::Text, &Secrets::new());

    assert_eq!(
        rendered.stdout, "Checked 1 file: 0 errors, 1 warning.\n",
        "the summary must count a warning that never fails the case"
    );
    assert_eq!(
        rendered.stderr,
        "coords.yaml: warning: line 7 column 5: step 2: `browser.click` uses explicit coordinates\n"
    );
}

#[test]
fn lint_json_reports_warnings_only_when_there_are_some() {
    let without = LintReport {
        files: 1,
        errors: Vec::new(),
        warnings: Vec::new(),
        cases: Vec::new(),
        ..LintReport::default()
    };
    let rendered = render_lint(&without, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&rendered.stdout).expect("stdout must be JSON");
    assert!(
        value.get("warnings").is_none(),
        "a report without warnings must keep the earlier object shape: {value}"
    );

    let with = LintReport {
        warnings: vec![crate::core::case::CaseWarning {
            file: PathBuf::from("coords.yaml"),
            message: "line 7 column 5: step 2: uses explicit coordinates".to_string(),
        }],
        ..without
    };
    let rendered = render_lint(&with, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&rendered.stdout).expect("stdout must be JSON");
    assert_eq!(
        value["warnings"],
        json!([{
            "file": "coords.yaml",
            "message": "line 7 column 5: step 2: uses explicit coordinates",
        }])
    );
    assert_eq!(value["ok"], true, "a warning never fails lint");
}

#[test]
fn lint_text_keeps_the_line_breaks_of_a_parser_message() {
    let report = LintReport {
        warnings: Vec::new(),
        files: 1,
        errors: vec![CaseError::invalid(
            PathBuf::from("broken.yaml"),
            "line 2 column 3: unclosed bracket\n --> <input>\n  |",
        )],
        cases: Vec::new(),
        ..LintReport::default()
    };

    let rendered = render_lint(&report, Format::Text, &Secrets::new());

    assert_eq!(
        rendered.stdout,
        "broken.yaml: line 2 column 3: unclosed bracket\n --> <input>\n  |\nChecked 1 file: 1 error.\n"
    );
}

#[test]
fn lint_json_has_ok_files_errors_and_the_case_classification() {
    let report = LintReport {
        warnings: Vec::new(),
        files: 1,
        errors: vec![CaseError::invalid(
            PathBuf::from("broken.yaml"),
            "line 2: unknown field",
        )],
        cases: vec![LintCase {
            file: PathBuf::from("cases/login.yaml"),
            name: "Login".to_string(),
            project: Some("shop".to_string()),
            suite: None,
            layer: Some("api".to_string()),
            tags: vec!["smoke".to_string()],
        }],
        ..LintReport::default()
    };

    let rendered = render_lint(&report, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&rendered.stdout).expect("stdout must be JSON");

    assert_eq!(
        value,
        json!({
            "ok": false,
            "files": 1,
            "errors": [{"file": "broken.yaml", "message": "line 2: unknown field"}],
            "cases": [{
                "file": "cases/login.yaml",
                "name": "Login",
                "project": "shop",
                "suite": null,
                "layer": "api",
                "tags": ["smoke"],
            }],
        })
    );
}

#[test]
fn lint_json_keeps_acknowledged_strength_findings_structured() {
    let report = LintReport {
        files: 1,
        against: Some(PathBuf::from("baseline/")),
        acknowledged_reason: Some("intentional spec update".to_string()),
        strength_findings: vec![crate::core::strength::StrengthFinding {
            file: PathBuf::from("cases/login.yaml"),
            baseline_file: PathBuf::from("baseline/login.yaml"),
            case_name: "Login".to_string(),
            kind: "retry_added",
            message: "step 1 (`sample.read`): added `retry` (timeout_ms: 60000)".to_string(),
            acknowledged: true,
        }],
        ..LintReport::default()
    };

    let rendered = render_lint(&report, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&rendered.stdout).expect("stdout must be JSON");
    assert_eq!(value["ok"], true);
    assert_eq!(value["against"], "baseline/");
    assert_eq!(value["acknowledged_reason"], "intentional spec update");
    assert_eq!(
        value["strength_findings"],
        json!([{
            "file": "cases/login.yaml",
            "baseline_file": "baseline/login.yaml",
            "case_name": "Login",
            "kind": "retry_added",
            "message": "step 1 (`sample.read`): added `retry` (timeout_ms: 60000)",
            "acknowledged": true,
        }])
    );
    assert!(
        value["strength_findings"][0]
            .get("acknowledged_reason")
            .is_none(),
        "the reason stays top-level instead of repeating on every finding: {value}"
    );

    // Without `--allow-weaken`, the same top-level keys exist with a null reason.
    let mut unacknowledged = LintReport {
        acknowledged_reason: None,
        ..report
    };
    for finding in &mut unacknowledged.strength_findings {
        finding.acknowledged = false;
    }
    let rendered = render_lint(&unacknowledged, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&rendered.stdout).expect("stdout must be JSON");
    assert_eq!(value["acknowledged_reason"], Value::Null);
    assert_eq!(value["strength_findings"][0]["acknowledged"], false);
}

#[test]
fn schema_text_is_pretty_and_json_is_compact() {
    let schema = json!({"type": "object", "properties": {"name": {"type": "string"}}});

    let text = render_schema(&schema, Format::Text);
    assert!(text.stderr.is_empty());
    assert!(
        text.stdout.contains("\n  \"type\""),
        "text mode must indent, got: {:?}",
        text.stdout
    );
    let parsed: Value = serde_json::from_str(&text.stdout).expect("stdout must be JSON");
    assert_eq!(parsed, schema);

    let compact = render_schema(&schema, Format::Json);
    assert_eq!(compact.stdout, format!("{schema}\n"));
}

#[test]
fn a_secret_is_redacted_in_text_and_json_output() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("the fixture must be a completed run");
    };
    report.cases[0].steps[0].result = Some(json!({"token": "s3cr3t-value"}));
    report.cases[0].steps[0].assertions[0].actual = Some(json!("s3cr3t-value"));
    report.cases[0].error = Some(Problem {
        kind: ProblemKind::Assertion,
        message: "s3cr3t-value did not match".to_string(),
    });
    let outcome = RunOutcome::Completed(report);
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-value");

    let text = render(&outcome, Format::Text, &secrets);
    assert!(!text.stdout.contains("s3cr3t-value"), "{}", text.stdout);
    assert!(text.stdout.contains("***"), "{}", text.stdout);

    let json = render(&outcome, Format::Json, &secrets);
    assert!(!json.stdout.contains("s3cr3t-value"), "{}", json.stdout);
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["cases"][0]["steps"][0]["result"]["token"], "***");
    assert_eq!(value["cases"][0]["error"]["message"], "*** did not match");
}

#[test]
fn a_rejected_run_redacts_its_error_messages() {
    let outcome = RunOutcome::Rejected {
        errors: vec![crate::core::case::CaseError::invalid(
            PathBuf::from("bad.yaml"),
            "`url` must start with a scheme, found `nope://s3cr3t-value`",
        )],
    };
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-value");

    let text = render(&outcome, Format::Text, &secrets);
    assert!(!text.stderr.contains("s3cr3t-value"), "{}", text.stderr);
    assert!(text.stderr.contains("***"), "{}", text.stderr);

    let json = render(&outcome, Format::Json, &secrets);
    assert!(!json.stdout.contains("s3cr3t-value"), "{}", json.stdout);
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert!(
        value["errors"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("***")),
        "got: {value}"
    );
}

#[test]
fn a_lint_error_is_redacted_in_text_and_json() {
    let report = LintReport {
        warnings: Vec::new(),
        files: 1,
        errors: vec![CaseError::invalid(
            PathBuf::from("bad.yaml"),
            "step 1: environment variable `s3cr3t-value` is not set",
        )],
        cases: Vec::new(),
        ..LintReport::default()
    };
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-value");

    let text = render_lint(&report, Format::Text, &secrets);
    assert!(!text.stdout.contains("s3cr3t-value"), "{}", text.stdout);
    assert!(text.stdout.contains("***"), "{}", text.stdout);

    let json = render_lint(&report, Format::Json, &secrets);
    assert!(!json.stdout.contains("s3cr3t-value"), "{}", json.stdout);
    assert!(json.stdout.contains("***"), "{}", json.stdout);
}

#[test]
fn json_and_text_render_finally_steps_and_redact_secrets() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("the fixture must be a completed run");
    };
    let without_finally = render(
        &RunOutcome::Completed(report.clone()),
        Format::Json,
        &Secrets::new(),
    );
    let without_value: Value =
        serde_json::from_str(&without_finally.stdout).expect("stdout must be JSON");
    assert!(
        without_value["cases"][0].get("finally").is_none(),
        "empty finally list should stay omitted for compatibility: {without_value}"
    );

    report.cases[0].finally = vec![
        StepReport {
            name: "sample.cleanup".to_string(),
            status: StepStatus::Error,
            duration: Duration::from_millis(2),
            args: None,
            result: Some(json!({ "token": "s3cr3t-value" })),
            target_bounds: None,
            saved: BTreeMap::new(),
            assertions: Vec::new(),
            healed: false,
            overlays_dismissed: Vec::new(),
            error: Some(Problem {
                kind: ProblemKind::Execution,
                message: "cleanup failed for s3cr3t-value".to_string(),
            }),
        },
        StepReport {
            name: "sample.optional_cleanup".to_string(),
            status: StepStatus::Skipped,
            duration: Duration::from_millis(1),
            args: None,
            result: None,
            target_bounds: None,
            saved: BTreeMap::new(),
            assertions: Vec::new(),
            healed: false,
            overlays_dismissed: Vec::new(),
            error: Some(Problem {
                kind: ProblemKind::Execution,
                message: "missing id".to_string(),
            }),
        },
    ];
    let outcome = RunOutcome::Completed(report);
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-value");

    let text = render(&outcome, Format::Text, &secrets);
    assert!(!text.stdout.contains("s3cr3t-value"), "{}", text.stdout);
    assert!(
        text.stdout
            .contains("  finally sample.cleanup: cleanup failed for ***"),
        "got: {}",
        text.stdout
    );
    assert!(
        text.stdout
            .contains("  finally sample.optional_cleanup (optional): missing id"),
        "got: {}",
        text.stdout
    );

    let json = render(&outcome, Format::Json, &secrets);
    assert!(!json.stdout.contains("s3cr3t-value"), "{}", json.stdout);
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["cases"][0]["finally"][0]["result"]["token"], "***");
    assert_eq!(
        value["cases"][0]["finally"][0]["error"]["message"],
        "cleanup failed for ***"
    );
    assert_eq!(value["cases"][0]["finally"][1]["status"], "skipped");
}

#[test]
fn local_only_case_prints_notice_and_emits_redacted_json_fields() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("the fixture must be a completed run");
    };
    report.cases[0].local_only = true;
    report.cases[0].local_only_reason =
        Some("external handle s3cr3t-value may hold unmanaged state".to_string());
    let outcome = RunOutcome::Completed(report);
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-value");

    let text = render(&outcome, Format::Text, &secrets);
    assert!(!text.stdout.contains("s3cr3t-value"), "{}", text.stdout);
    assert!(
        text.stdout.contains(
            "local-only: evidence is kept local only (external handle *** may hold unmanaged state)"
        ),
        "{}",
        text.stdout
    );

    let json = render(&outcome, Format::Json, &secrets);
    assert!(!json.stdout.contains("s3cr3t-value"), "{}", json.stdout);
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["cases"][0]["local_only"], true);
    assert_eq!(
        value["cases"][0]["local_only_reason"],
        "external handle *** may hold unmanaged state"
    );
}

#[test]
fn flaky_bailed_and_interrupted_fields_render_in_text_and_json() {
    let RunOutcome::Completed(mut report) = optional_skip_outcome() else {
        panic!("fixture must be completed");
    };
    report.cases[0].attempts = 2;
    report.cases[0].flaky = true;
    report.bailed = true;
    report.interrupted = true;
    report.not_run = 3;
    let outcome = RunOutcome::Completed(report);

    let text = render(&outcome, Format::Text, &Secrets::new());
    assert!(
        text.stdout
            .contains("FLAKY cases/banner.yaml [Banner] 5 ms (passed on attempt 2)"),
        "got: {}",
        text.stdout
    );
    assert!(
        text.stdout.contains("1 flaky, 3 not run")
            && text.stdout.contains("[bailed] [interrupted]"),
        "got: {}",
        text.stdout
    );

    let json = render(&outcome, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert_eq!(value["ok"], false, "interrupted run is not ok");
    assert_eq!(value["bailed"], true);
    assert_eq!(value["interrupted"], true);
    assert_eq!(value["summary"]["cases_flaky"], 1);
    assert_eq!(value["summary"]["not_run"], 3);
    assert_eq!(value["cases"][0]["attempts"], 2);
    assert_eq!(value["cases"][0]["flaky"], true);
}

#[test]
fn normal_run_omits_optional_flaky_bailed_and_interrupted_json_keys() {
    let outcome = optional_skip_outcome();
    let json = render(&outcome, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&json.stdout).expect("stdout must be JSON");
    assert!(value.get("bailed").is_none());
    assert!(value.get("interrupted").is_none());
    assert!(value["summary"].get("cases_flaky").is_none());
    assert!(value["summary"].get("not_run").is_none());
    assert!(value["cases"][0].get("attempts").is_none());
    assert!(value["cases"][0].get("flaky").is_none());
}

#[test]
fn run_summary_markdown_redacts_secrets_escapes_pipes_and_links_failures() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("fixture must be completed");
    };
    report.cases[0].name = "Login | s3cr3t-token".to_string();
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-token");
    let outcome = RunOutcome::Completed(report);

    let md = render_run_summary_markdown(&outcome, &secrets, Some("evidence/report.html"));
    assert!(!md.contains("s3cr3t-token"), "secret leaked in {md}");
    assert!(md.contains("## do-anything Summary — FAIL"), "{md}");
    assert!(md.contains("Login \\| ***"), "{md}");
    assert!(
        md.contains("[Jump to failure](evidence/report.html#case=1&step=last-error)"),
        "{md}"
    );
}

#[test]
fn report_summary_markdown_marks_flaky_and_omits_table_on_clean_pass() {
    let clean = ReportSummary {
        cases: 2,
        passed: 2,
        failed: 0,
        errored: 0,
        steps: 4,
        steps_skipped: 0,
        images_embedded: 0,
        images_omitted: 0,
        bytes: 1200,
    };
    let clean_md = render_report_summary_markdown(&clean, &[], Some("report.html"));
    assert!(clean_md.contains("PASS"), "{clean_md}");
    assert!(!clean_md.contains("Failing & Flaky Cases"), "{clean_md}");

    let flaky_rows = vec![SummaryCaseRow {
        position: 2,
        name: "Checkout".to_string(),
        file: "cases/checkout.yaml".to_string(),
        status: "passed".to_string(),
        attempts: 2,
        flaky: true,
        detail: Some("passed on attempt 2".to_string()),
    }];
    let flaky_md = render_report_summary_markdown(&clean, &flaky_rows, Some("report.html"));
    assert!(flaky_md.contains("PASS (FLAKY)"), "{flaky_md}");
    assert!(
        flaky_md.contains("FLAKY (2 attempts)")
            && flaky_md.contains("report.html#case=2&step=last-error"),
        "{flaky_md}"
    );
}

#[test]
fn multi_project_runs_emit_grouped_summaries_and_single_project_omits_them() {
    let RunOutcome::Completed(mut report) = optional_skip_outcome() else {
        panic!("fixture must be completed");
    };
    let mut second = report.cases[0].clone();
    report.cases[0].project = Some("api".to_string());
    second.name = "Web smoke".to_string();
    second.project = Some("web".to_string());
    second.status = CaseStatus::Failed;
    report.cases.push(second);

    let multi = RunOutcome::Completed(report.clone());
    let json = render(&multi, Format::Json, &Secrets::new());
    let value: Value = serde_json::from_str(&json.stdout).expect("valid json");
    let projects = value["projects"].as_array().expect("projects array");
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0]["project"], "api");
    assert_eq!(projects[0]["cases_passed"], 1);
    assert_eq!(projects[1]["project"], "web");
    assert_eq!(projects[1]["cases_failed"], 1);

    let text = render(&multi, Format::Text, &Secrets::new());
    assert!(text.stdout.contains("Projects:\n"), "{}", text.stdout);
    assert!(text.stdout.contains("  api: 1 case"), "{}", text.stdout);
    assert!(text.stdout.contains("  web: 1 case"), "{}", text.stdout);

    let md = render_run_summary_markdown(&multi, &Secrets::new(), None);
    assert!(md.contains("### Projects"), "{md}");
    assert!(md.contains("| `api` | 1 | 1 |"), "{md}");
    assert!(md.contains("| `web` | 1 | 0 | 0 | 1 |"), "{md}");

    // Single-project run omits `projects` everywhere.
    report.cases.pop();
    let single = RunOutcome::Completed(report);
    let single_json = render(&single, Format::Json, &Secrets::new());
    let single_val: Value = serde_json::from_str(&single_json.stdout).expect("valid json");
    assert!(single_val.get("projects").is_none());
}

#[test]
fn json_text_and_summary_md_render_healed_and_usage_only_when_present() {
    let RunOutcome::Completed(mut report) = optional_skip_outcome() else {
        panic!("fixture must be completed");
    };
    let baseline_json: Value = serde_json::from_str(
        &render(
            &RunOutcome::Completed(report.clone()),
            Format::Json,
            &Secrets::new(),
        )
        .stdout,
    )
    .expect("valid JSON");
    assert!(baseline_json.get("usage").is_none());
    assert!(
        baseline_json["cases"][0]["steps"][0]
            .get("healed")
            .is_none()
    );

    report.cases[0].steps[1].healed = true;
    report.usage = Some(crate::core::report::UsageTotals {
        calls: 3,
        input_tokens: 450,
        output_tokens: 90,
        total_tokens: 540,
    });
    let outcome = RunOutcome::Completed(report);

    let json_val: Value =
        serde_json::from_str(&render(&outcome, Format::Json, &Secrets::new()).stdout)
            .expect("valid JSON");
    assert_eq!(json_val["cases"][0]["steps"][1]["healed"], true);
    assert_eq!(json_val["usage"]["calls"], 3);
    assert_eq!(json_val["usage"]["input_tokens"], 450);
    assert_eq!(json_val["usage"]["output_tokens"], 90);
    assert_eq!(json_val["usage"]["total_tokens"], 540);

    let text = render(&outcome, Format::Text, &Secrets::new()).stdout;
    assert!(
        text.contains("[healed — run `da repair cases/banner.yaml`"),
        "{text}"
    );
    assert!(text.contains("model: 3 calls (540 tokens)"), "{text}");

    let md = render_run_summary_markdown(&outcome, &Secrets::new(), None);
    assert!(md.contains("Healed steps detected"), "{md}");
    assert!(
        md.contains("3 calls (540 total tokens: 450 input / 90 output)"),
        "{md}"
    );
}

#[test]
fn json_and_text_render_overlays_dismissed_only_when_present_and_redact_secrets() {
    let RunOutcome::Completed(mut report) = failing_outcome() else {
        panic!("fixture must be completed");
    };
    let without = render(
        &RunOutcome::Completed(report.clone()),
        Format::Json,
        &Secrets::new(),
    );
    let without_json: Value = serde_json::from_str(&without.stdout).expect("valid JSON");
    assert!(
        without_json["cases"][0]["steps"][0]
            .get("overlays_dismissed")
            .is_none(),
        "empty overlays_dismissed must stay omitted for compatibility"
    );

    report.cases[0].steps[0].overlays_dismissed = vec![
        crate::core::report::OverlayDismissal {
            rule: "promo-banner".to_string(),
            dismissed: true,
            duration: Duration::from_millis(18),
            error: None,
        },
        crate::core::report::OverlayDismissal {
            rule: "auth-sheet".to_string(),
            dismissed: false,
            duration: Duration::from_millis(9),
            error: Some("failed for s3cr3t-token".to_string()),
        },
    ];
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-token");
    let outcome = RunOutcome::Completed(report);

    let json_out = render(&outcome, Format::Json, &secrets);
    assert!(!json_out.stdout.contains("s3cr3t-token"));
    let val: Value = serde_json::from_str(&json_out.stdout).expect("valid JSON");
    let list = val["cases"][0]["steps"][0]["overlays_dismissed"]
        .as_array()
        .expect("overlays_dismissed array");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["rule"], "promo-banner");
    assert_eq!(list[0]["dismissed"], true);
    assert_eq!(list[0]["duration_ms"], 18);
    assert!(list[0].get("error").is_none());
    assert_eq!(list[1]["dismissed"], false);
    assert_eq!(list[1]["error"], "failed for ***");

    let text_out = render(&outcome, Format::Text, &secrets);
    assert!(!text_out.stdout.contains("s3cr3t-token"));
    assert!(
        text_out
            .stdout
            .contains("[overlay dismissed: promo-banner (18 ms)]"),
        "{}",
        text_out.stdout
    );
    assert!(
        text_out
            .stdout
            .contains("[overlay failed: auth-sheet (9 ms): failed for ***]"),
        "{}",
        text_out.stdout
    );
}

#[test]
fn json_text_and_summary_render_lifecycle_hooks_only_when_present_and_redact_secrets() {
    let RunOutcome::Completed(mut report) = optional_skip_outcome() else {
        panic!("fixture must be completed");
    };
    let without = render(
        &RunOutcome::Completed(report.clone()),
        Format::Json,
        &Secrets::new(),
    );
    let without_json: Value = serde_json::from_str(&without.stdout).expect("valid JSON");
    assert!(without_json.get("hooks").is_none());
    assert!(without_json["cases"][0].get("before_each").is_none());
    assert!(without_json["cases"][0].get("after_each").is_none());

    report.cases[0].before_each = vec![StepReport {
        name: "sample.setup".to_string(),
        status: StepStatus::Passed,
        duration: Duration::from_millis(4),
        args: None,
        result: None,
        target_bounds: None,
        saved: BTreeMap::new(),
        assertions: Vec::new(),
        healed: false,
        overlays_dismissed: Vec::new(),
        error: None,
    }];
    report.hooks = vec![HookReport {
        scope: crate::core::report::HookScopeKind::Project,
        target: "web".to_string(),
        phase: crate::core::report::HookPhase::BeforeAll,
        status: CaseStatus::Error,
        duration: Duration::from_millis(12),
        steps: vec![StepReport {
            name: "sample.seed".to_string(),
            status: StepStatus::Error,
            duration: Duration::from_millis(12),
            args: None,
            result: None,
            target_bounds: None,
            saved: BTreeMap::new(),
            assertions: Vec::new(),
            healed: false,
            overlays_dismissed: Vec::new(),
            error: Some(Problem {
                kind: ProblemKind::Execution,
                message: "seed failed with tok_secret_42".to_string(),
            }),
        }],
        error: Some(Problem {
            kind: ProblemKind::Execution,
            message: "seed failed with tok_secret_42".to_string(),
        }),
        close_errors: Vec::new(),
    }];

    let mut secrets = Secrets::new();
    secrets.record("tok_secret_42");
    let outcome = RunOutcome::Completed(report);

    let json_out = render(&outcome, Format::Json, &secrets);
    assert!(!json_out.stdout.contains("tok_secret_42"));
    let val: Value = serde_json::from_str(&json_out.stdout).expect("valid JSON");
    assert_eq!(val["ok"], false);
    assert_eq!(val["cases"][0]["before_each"][0]["name"], "sample.setup");
    assert_eq!(val["hooks"][0]["scope"], "project");
    assert_eq!(val["hooks"][0]["target"], "web");
    assert_eq!(val["hooks"][0]["phase"], "before_all");
    assert_eq!(val["hooks"][0]["error"]["message"], "seed failed with ***");

    let text_out = render(&outcome, Format::Text, &secrets);
    assert!(!text_out.stdout.contains("tok_secret_42"));
    assert!(
        text_out
            .stdout
            .contains("HOOK ERROR [project web before_all] 12 ms"),
        "{}",
        text_out.stdout
    );

    let md = render_run_summary_markdown(&outcome, &secrets, None);
    assert!(!md.contains("tok_secret_42"));
    assert!(md.contains("### Failing Lifecycle Hooks"), "{md}");
    assert!(md.contains("seed failed with ***"), "{md}");
}
