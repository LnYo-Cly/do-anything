//! Renders `da run --repeat N` results.

use super::*;

/// Builds the redacted JSON value for a `da run --repeat N` (`N > 1`) outcome.
pub fn repeat_json(outcome: &RepeatOutcome, secrets: &Secrets) -> Value {
    secrets.redact_json(&raw_repeat_json(outcome))
}

/// Renders a `da run --repeat N` (`N > 1`) outcome in text or JSON format.
pub fn render_repeat(outcome: &RepeatOutcome, format: Format, secrets: &Secrets) -> Rendered {
    match format {
        Format::Json => Rendered {
            stdout: format!("{}\n", repeat_json(outcome, secrets)),
            stderr: match outcome {
                RepeatOutcome::Completed(report) => secrets.redact(&repeat_bundle_errors(report)),
                RepeatOutcome::Rejected { .. } => String::new(),
                RepeatOutcome::NoMatch { message, .. } => {
                    format!("error: {}\n", secrets.redact(message))
                }
            },
        },
        Format::Text => text_repeat(outcome, secrets),
    }
}

/// Renders a compact, secret-redacted Markdown summary for a [`RepeatOutcome`].
///
/// Used for `--summary-md` on `--repeat` and `--repeat-failures` runs; the
/// per-case table lists every case that is not `stable_pass`.
pub fn render_repeat_summary_markdown(outcome: &RepeatOutcome, secrets: &Secrets) -> String {
    let mut md = String::new();
    match outcome {
        RepeatOutcome::Rejected { errors, .. } => {
            md.push_str("## do-anything Summary — REJECTED\n\n");
            md.push_str(&format!(
                "Validation rejected **{}** {} before execution.\n\n",
                errors.len(),
                noun(errors.len(), "error", "errors")
            ));
            md.push_str("| File | Kind | Message |\n| --- | --- | --- |\n");
            for error in errors {
                md.push_str(&format!(
                    "| `{}` | `{}` | {} |\n",
                    escape_md_cell(&paths::display(&error.file)),
                    escape_md_cell(error.kind.as_str()),
                    escape_md_cell(&first_line(&error.message)),
                ));
            }
        }
        RepeatOutcome::NoMatch { message, .. } => {
            md.push_str("## do-anything Summary — NO MATCH\n\n");
            md.push_str(&format!("{}\n", first_line(message)));
        }
        RepeatOutcome::Completed(report) => {
            let s = report.summary();
            let verdict = if report.interrupted {
                "INTERRUPTED"
            } else if outcome.is_ok() {
                "PASS"
            } else {
                "FAIL"
            };
            md.push_str(&format!("## do-anything Summary — {verdict}\n\n"));
            md.push_str(
                "| Cases | Stable pass | Flaky | Stable fail | Filtered | Attempts | Passed attempts | Duration |\n",
            );
            md.push_str("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
            md.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} ms |\n",
                s.cases,
                s.stable_pass,
                s.flaky,
                s.stable_fail,
                s.filtered,
                s.total_attempts,
                s.passed_attempts,
                millis(report.duration),
            ));

            let rows: Vec<&RepeatedCaseReport> = report
                .cases
                .iter()
                .filter(|case| case.classification != RepeatClassification::StablePass)
                .collect();
            if !rows.is_empty() {
                md.push_str("\n### Cases\n\n");
                md.push_str("| Classification | File | Case | Passed | Attempts | Detail |\n");
                md.push_str("| --- | --- | --- | ---: | ---: | --- |\n");
                for case in rows {
                    let detail = case
                        .attempts
                        .iter()
                        .find_map(|attempt| attempt.error.as_ref())
                        .map(|problem| first_line(&problem.message))
                        .unwrap_or_else(|| "-".to_string());
                    md.push_str(&format!(
                        "| `{}` | `{}` | `{}` | {} | {} | {} |\n",
                        escape_md_cell(case.classification.as_str()),
                        escape_md_cell(&paths::display(&case.file)),
                        escape_md_cell(&case.name),
                        case.passed_runs,
                        case.repeat_count,
                        escape_md_cell(&detail),
                    ));
                }
            }
        }
    }
    secrets.redact(&md)
}

fn repeat_bundle_errors(report: &RepeatReport) -> String {
    let mut stderr = String::new();
    for error in &report.bundle_errors {
        stderr.push_str(&format!("error: {error}\n"));
    }
    stderr
}

fn text_repeat(outcome: &RepeatOutcome, secrets: &Secrets) -> Rendered {
    let report = match outcome {
        RepeatOutcome::Completed(report) => report,
        RepeatOutcome::NoMatch { message, .. } => {
            return Rendered {
                stdout: String::new(),
                stderr: format!("error: {}\n", secrets.redact(message)),
            };
        }
        RepeatOutcome::Rejected { errors, .. } => {
            let mut stderr = String::new();
            for error in errors {
                stderr.push_str(&format!(
                    "error: {}: {}\n",
                    paths::display(&error.file),
                    error.message
                ));
            }
            return Rendered {
                stdout: String::new(),
                stderr: secrets.redact(&stderr),
            };
        }
    };

    let mut stdout = String::new();
    for case in &report.cases {
        stdout.push_str(&format!(
            "{} {} [{}] {}/{} passed ({} failed) {} ms\n",
            case.classification.label(),
            paths::display(&case.file),
            case.name,
            case.passed_runs,
            case.repeat_count,
            case.failed_runs,
            millis(case.duration),
        ));
        for (idx, attempt) in case.attempts.iter().enumerate() {
            let attempt_no = idx + 1;
            if let Some(problem) = &attempt.error {
                stdout.push_str(&format!(
                    "  attempt {attempt_no}: {} ({} ms): {}\n",
                    attempt.status.as_str(),
                    millis(attempt.duration),
                    problem.message
                ));
            } else {
                stdout.push_str(&format!(
                    "  attempt {attempt_no}: {} ({} ms)\n",
                    attempt.status.as_str(),
                    millis(attempt.duration),
                ));
            }
            for step in &attempt.steps {
                for assertion in &step.assertions {
                    if !assertion.passed {
                        stdout.push_str(&format!("    {}\n", describe(assertion)));
                    }
                }
            }
            if let Some(bundle) = &attempt.bundle {
                stdout.push_str(&format!("    bundle: {}\n", paths::display(bundle)));
            }
        }
    }

    let s = report.summary();
    let interrupted_tag = if report.interrupted {
        " [interrupted]"
    } else {
        ""
    };
    stdout.push_str(&format!(
        "Summary (repeat {}): {} {} ({} stable_pass, {} flaky, {} stable_fail, {} filtered), {}/{} attempts passed, {} ms{interrupted_tag}\n",
        s.repeat_count,
        s.cases,
        noun(s.cases, "case", "cases"),
        s.stable_pass,
        s.flaky,
        s.stable_fail,
        s.filtered,
        s.passed_attempts,
        s.total_attempts,
        millis(report.duration),
    ));

    Rendered {
        stdout: secrets.redact(&stdout),
        stderr: secrets.redact(&repeat_bundle_errors(report)),
    }
}

fn raw_repeat_json(outcome: &RepeatOutcome) -> Value {
    let mut object = Map::new();
    object.insert("ok".to_string(), Value::Bool(outcome.is_ok()));

    match outcome {
        RepeatOutcome::Completed(report) => {
            let s = report.summary();
            object.insert("repeat_count".to_string(), json!(report.repeat_count));
            if report.interrupted {
                object.insert("interrupted".to_string(), Value::Bool(true));
            }
            object.insert(
                "summary".to_string(),
                json!({
                    "repeat_count": s.repeat_count,
                    "cases": s.cases,
                    "filtered": s.filtered,
                    "stable_pass": s.stable_pass,
                    "stable_fail": s.stable_fail,
                    "flaky": s.flaky,
                    "total_attempts": s.total_attempts,
                    "passed_attempts": s.passed_attempts,
                    "failed_attempts": s.failed_attempts,
                    "duration_ms": millis(report.duration),
                }),
            );
            object.insert(
                "bundle_errors".to_string(),
                Value::Array(
                    report
                        .bundle_errors
                        .iter()
                        .map(|e| Value::String(e.clone()))
                        .collect(),
                ),
            );
            object.insert(
                "cases".to_string(),
                Value::Array(
                    report
                        .cases
                        .iter()
                        .map(|case| {
                            json!({
                                "file": paths::display(&case.file),
                                "name": case.name,
                                "project": case.project,
                                "suite": case.suite,
                                "layer": case.layer,
                                "tags": case.tags,
                                "classification": case.classification.as_str(),
                                "repeat_count": case.repeat_count,
                                "passed_runs": case.passed_runs,
                                "failed_runs": case.failed_runs,
                                "duration_ms": millis(case.duration),
                                "attempts": case
                                    .attempts
                                    .iter()
                                    .enumerate()
                                    .map(|(idx, attempt)| {
                                        let mut attempt_obj = case_json(attempt);
                                        if let Some(map) = attempt_obj.as_object_mut() {
                                            map.insert("attempt".to_string(), json!(idx + 1));
                                        }
                                        attempt_obj
                                    })
                                    .collect::<Vec<Value>>(),
                            })
                        })
                        .collect(),
                ),
            );
            object.insert("errors".to_string(), Value::Array(Vec::new()));
        }
        RepeatOutcome::Rejected {
            repeat_count,
            errors,
        } => {
            object.insert("repeat_count".to_string(), json!(repeat_count));
            object.insert(
                "summary".to_string(),
                json!({
                    "repeat_count": repeat_count,
                    "cases": 0,
                    "filtered": 0,
                    "stable_pass": 0,
                    "stable_fail": 0,
                    "flaky": 0,
                    "total_attempts": 0,
                    "passed_attempts": 0,
                    "failed_attempts": 0,
                    "duration_ms": 0,
                }),
            );
            object.insert("bundle_errors".to_string(), Value::Array(Vec::new()));
            object.insert("cases".to_string(), Value::Array(Vec::new()));
            object.insert(
                "errors".to_string(),
                Value::Array(
                    errors
                        .iter()
                        .map(|error| {
                            json!({
                                "file": paths::display(&error.file),
                                "message": error.message,
                                "kind": "invalid_input",
                            })
                        })
                        .collect(),
                ),
            );
        }
        RepeatOutcome::NoMatch {
            repeat_count,
            message,
        } => {
            object.insert("repeat_count".to_string(), json!(repeat_count));
            object.insert(
                "summary".to_string(),
                json!({
                    "repeat_count": repeat_count,
                    "cases": 0,
                    "filtered": 0,
                    "stable_pass": 0,
                    "stable_fail": 0,
                    "flaky": 0,
                    "total_attempts": 0,
                    "passed_attempts": 0,
                    "failed_attempts": 0,
                    "duration_ms": 0,
                }),
            );
            object.insert("bundle_errors".to_string(), Value::Array(Vec::new()));
            object.insert("cases".to_string(), Value::Array(Vec::new()));
            object.insert("errors".to_string(), Value::Array(Vec::new()));
            object.insert("filter_error".to_string(), Value::String(message.clone()));
        }
    }

    Value::Object(object)
}
