//! Renders a run outcome for people and for machines.

use super::*;

/// Renders an outcome in the requested format.
///
/// Every string that leaves the process goes through `secrets` here, so a
/// value that came from the environment cannot reach the terminal even when a
/// step, an assertion or an error message carries it. A failure bundle applies
/// the same redaction before it writes its files.
/// Adds the run-level attestation fields to a rendered `--output json` run
/// document.
///
/// The added fields are redacted together with the document: a digest is
/// arbitrary hex, so it can contain a short secret or PII value by chance, and
/// an attestation must never be the way such a value leaves the process. A
/// document that is not a JSON object is returned unchanged.
pub fn with_run_attestation(
    rendered: &str,
    allow_ai: bool,
    cases_digest: &str,
    secrets: &Secrets,
) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(rendered) else {
        return rendered.to_string();
    };
    let Some(object) = value.as_object_mut() else {
        return rendered.to_string();
    };
    object.insert("allow_ai".to_string(), json!(allow_ai));
    object.insert("cases_digest".to_string(), json!(cases_digest));
    serde_json::to_string(&secrets.redact_json(&value)).unwrap_or_else(|_| rendered.to_string())
}

/// Renders an outcome in the requested format.
///
/// Every string that leaves the process goes through `secrets` here, so a
/// value that came from the environment cannot reach the terminal even when a
/// step, an assertion or an error message carries it. A failure bundle applies
/// the same redaction before it writes its files.
pub fn render(outcome: &RunOutcome, format: Format, secrets: &Secrets) -> Rendered {
    match format {
        Format::Json => Rendered {
            stdout: format!("{}\n", secrets.redact_json(&json_report(outcome))),
            // Diagnostics never go to standard output, so a bundle that could
            // not be written is repeated on standard error in both formats.
            stderr: match outcome {
                RunOutcome::Completed(report) => secrets.redact(&bundle_errors(report)),
                RunOutcome::Rejected { .. } => String::new(),
                RunOutcome::NoMatch { message } => format!("error: {}\n", secrets.redact(message)),
            },
        },
        Format::Text => text_report(outcome, secrets),
    }
}

fn text_report(outcome: &RunOutcome, secrets: &Secrets) -> Rendered {
    let report = match outcome {
        RunOutcome::Completed(report) => report,
        RunOutcome::NoMatch { message } => {
            return Rendered {
                stdout: String::new(),
                stderr: format!("error: {}\n", secrets.redact(message)),
            };
        }
        RunOutcome::Rejected { errors } => {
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
        let status_label = if case.flaky {
            "FLAKY"
        } else {
            label(case.status)
        };
        let attempt_suffix = if case.flaky {
            format!(" (passed on attempt {})", case.attempts)
        } else if case.attempts > 1 {
            format!(" ({} attempts)", case.attempts)
        } else {
            String::new()
        };
        stdout.push_str(&format!(
            "{status_label} {} [{}] {} ms{attempt_suffix}\n",
            paths::display(&case.file),
            case.name,
            millis(case.duration)
        ));
        for step in &case.before_each {
            render_step_text(&mut stdout, step, "before_each ", Some(&case.file));
        }
        for step in &case.steps {
            render_step_text(&mut stdout, step, "", Some(&case.file));
        }
        for step in &case.finally {
            render_step_text(&mut stdout, step, "finally ", Some(&case.file));
        }
        for step in &case.after_each {
            render_step_text(&mut stdout, step, "after_each ", Some(&case.file));
        }
        for close_error in &case.close_errors {
            stdout.push_str(&format!("  close: {close_error}\n"));
        }
        if let Some(bundle) = &case.bundle {
            stdout.push_str(&format!("  bundle: {}\n", paths::display(bundle)));
        }
        if case.local_only {
            let reason = case
                .local_only_reason
                .as_deref()
                .unwrap_or("session holds unmanaged external state");
            stdout.push_str(&format!(
                "  local-only: evidence is kept local only ({reason})\n"
            ));
        }
    }

    for hook in &report.hooks {
        stdout.push_str(&format!(
            "HOOK {} [{} {} {}] {} ms\n",
            label(hook.status),
            hook.scope.as_str(),
            hook.target,
            hook.phase.as_str(),
            millis(hook.duration),
        ));
        for step in &hook.steps {
            render_step_text(&mut stdout, step, "", None);
        }
        for close_error in &hook.close_errors {
            stdout.push_str(&format!("  close: {close_error}\n"));
        }
    }

    let projects = project_summaries(report);
    if !projects.is_empty() {
        stdout.push_str("Projects:\n");
        for project in &projects {
            let mut counts = format!(
                "{} passed, {} failed, {} errors",
                project.cases_passed, project.cases_failed, project.cases_errored
            );
            if project.cases_flaky > 0 {
                counts.push_str(&format!(", {} flaky", project.cases_flaky));
            }
            stdout.push_str(&format!(
                "  {}: {} {} ({counts}), {} ms\n",
                project.project,
                project.cases,
                noun(project.cases, "case", "cases"),
                millis(project.duration),
            ));
        }
    }

    let summary = report.summary();
    let mut case_counts = format!(
        "{} passed, {} failed, {} errors, {} filtered",
        summary.cases_passed, summary.cases_failed, summary.cases_errored, summary.filtered,
    );
    if summary.cases_flaky > 0 {
        case_counts.push_str(&format!(", {} flaky", summary.cases_flaky));
    }
    if summary.skipped_resumed > 0 {
        case_counts.push_str(&format!(", {} skipped (resumed)", summary.skipped_resumed));
    }
    if summary.not_run > 0 {
        case_counts.push_str(&format!(", {} not run", summary.not_run));
    }
    let mut status_tags = String::new();
    if report.bailed {
        status_tags.push_str(" [bailed]");
    }
    if report.interrupted {
        status_tags.push_str(" [interrupted]");
    }
    let usage_suffix = match &report.usage {
        Some(usage) if usage.calls > 0 => format!(
            ", model: {} {} ({} tokens)",
            usage.calls,
            noun(usage.calls, "call", "calls"),
            usage.total_tokens,
        ),
        _ => String::new(),
    };
    stdout.push_str(&format!(
        "Summary: {} {} ({case_counts}), {} {} ({} passed, {} failed, {} errors, {} skipped), {} ms{usage_suffix}{status_tags}\n",
        summary.cases,
        noun(summary.cases, "case", "cases"),
        summary.steps,
        noun(summary.steps, "step", "steps"),
        summary.steps_passed,
        summary.steps_failed,
        summary.steps_errored,
        summary.steps_skipped,
        millis(report.duration),
    ));

    Rendered {
        stdout: secrets.redact(&stdout),
        stderr: secrets.redact(&bundle_errors(report)),
    }
}

/// Renders one step's diagnostic lines (its problem and any failed assertions).
fn render_step_text(
    stdout: &mut String,
    step: &StepReport,
    prefix: &str,
    case_file: Option<&std::path::Path>,
) {
    for dismissal in &step.overlays_dismissed {
        if dismissal.dismissed {
            stdout.push_str(&format!(
                "  {prefix}{} [overlay dismissed: {} ({} ms)]\n",
                step.name,
                dismissal.rule,
                millis(dismissal.duration)
            ));
        } else if let Some(error) = &dismissal.error {
            stdout.push_str(&format!(
                "  {prefix}{} [overlay failed: {} ({} ms): {error}]\n",
                step.name,
                dismissal.rule,
                millis(dismissal.duration)
            ));
        } else {
            stdout.push_str(&format!(
                "  {prefix}{} [overlay failed: {} ({} ms)]\n",
                step.name,
                dismissal.rule,
                millis(dismissal.duration)
            ));
        }
    }
    if step.healed {
        let repair_hint = case_file.map_or_else(
            || "run `da repair` to solidify to 0-token YAML".to_string(),
            |file| {
                format!(
                    "run `da repair {}` to solidify to 0-token YAML",
                    paths::display(file)
                )
            },
        );
        stdout.push_str(&format!(
            "  {prefix}{} [healed — {repair_hint}]\n",
            step.name
        ));
    }
    if let Some(problem) = &step.error {
        // A skipped step keeps the problem that skipped it. The note says the
        // case went on, so a reader does not take the line for a failure of the
        // run. A step that never ran has no problem and still prints nothing.
        let note = if step.status == StepStatus::Skipped {
            " (optional)"
        } else {
            ""
        };
        stdout.push_str(&format!(
            "  {prefix}{}{note}: {}\n",
            step.name, problem.message
        ));
    }
    for assertion in &step.assertions {
        if !assertion.passed {
            stdout.push_str(&format!("    {}\n", describe(assertion)));
        }
    }
}

/// Renders the bundles that could not be written as diagnostics.
fn bundle_errors(report: &crate::core::report::RunReport) -> String {
    let mut stderr = String::new();
    for error in &report.bundle_errors {
        stderr.push_str(&format!("error: {error}\n"));
    }
    stderr
}


fn json_report(outcome: &RunOutcome) -> Value {
    let mut object = Map::new();
    object.insert("ok".to_string(), Value::Bool(outcome.is_ok()));

    let (summary, duration, bundle_errors) = match outcome {
        RunOutcome::Completed(report) => (
            report.summary(),
            report.duration,
            report.bundle_errors.as_slice(),
        ),
        RunOutcome::Rejected { .. } | RunOutcome::NoMatch { .. } => {
            (Summary::default(), std::time::Duration::ZERO, &[][..])
        }
    };
    object.insert("summary".to_string(), summary_value(&summary, duration));
    object.insert(
        "bundle_errors".to_string(),
        Value::Array(
            bundle_errors
                .iter()
                .map(|error| Value::String(error.clone()))
                .collect(),
        ),
    );

    match outcome {
        RunOutcome::Completed(report) => {
            if report.bailed {
                object.insert("bailed".to_string(), Value::Bool(true));
            }
            if report.interrupted {
                object.insert("interrupted".to_string(), Value::Bool(true));
            }
            let projects = project_summaries(report);
            if !projects.is_empty() {
                object.insert(
                    "projects".to_string(),
                    Value::Array(projects.iter().map(project_summary_value).collect()),
                );
            }
            if let Some(usage) = &report.usage
                && usage.calls > 0
            {
                object.insert(
                    "usage".to_string(),
                    json!({
                        "calls": usage.calls,
                        "input_tokens": usage.input_tokens,
                        "output_tokens": usage.output_tokens,
                        "total_tokens": usage.total_tokens,
                    }),
                );
            }
            object.insert(
                "cases".to_string(),
                Value::Array(report.cases.iter().map(case_json).collect()),
            );
            if !report.hooks.is_empty() {
                object.insert(
                    "hooks".to_string(),
                    Value::Array(report.hooks.iter().map(hook_json).collect()),
                );
            }
            object.insert("errors".to_string(), Value::Array(Vec::new()));
        }
        RunOutcome::Rejected { errors } => {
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
                                "kind": error.kind.as_str(),
                            })
                        })
                        .collect(),
                ),
            );
        }
        RunOutcome::NoMatch { message } => {
            object.insert("cases".to_string(), Value::Array(Vec::new()));
            object.insert("errors".to_string(), Value::Array(Vec::new()));
            // The filters are valid but selected nothing, so this is neither a
            // case error nor a test failure; the message says what to change.
            object.insert("filter_error".to_string(), Value::String(message.clone()));
        }
    }

    Value::Object(object)
}

/// Per-project totals emitted when a run executes cases across two or more
/// project groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectSummary {
    pub(crate) project: String,
    pub(crate) cases: usize,
    pub(crate) cases_passed: usize,
    pub(crate) cases_flaky: usize,
    pub(crate) cases_failed: usize,
    pub(crate) cases_errored: usize,
    pub(crate) duration: Duration,
}

pub(crate) fn project_summaries(report: &crate::core::report::RunReport) -> Vec<ProjectSummary> {
    let has_named = report.cases.iter().any(|case| case.project.is_some());
    if !has_named {
        return Vec::new();
    }
    let mut groups: BTreeMap<String, ProjectSummary> = BTreeMap::new();
    for case in &report.cases {
        let key = case
            .project
            .clone()
            .unwrap_or_else(|| "(unassigned)".to_string());
        let entry = groups.entry(key.clone()).or_insert_with(|| ProjectSummary {
            project: key,
            cases: 0,
            cases_passed: 0,
            cases_flaky: 0,
            cases_failed: 0,
            cases_errored: 0,
            duration: Duration::ZERO,
        });
        entry.cases += 1;
        entry.duration += case.duration;
        match case.status {
            CaseStatus::Passed => {
                entry.cases_passed += 1;
                if case.flaky {
                    entry.cases_flaky += 1;
                }
            }
            CaseStatus::Failed => entry.cases_failed += 1,
            CaseStatus::Error => entry.cases_errored += 1,
        }
    }
    if groups.len() < 2 {
        return Vec::new();
    }
    groups.into_values().collect()
}

fn project_summary_value(summary: &ProjectSummary) -> Value {
    let mut object = Map::new();
    object.insert("project".to_string(), json!(summary.project));
    object.insert("cases".to_string(), json!(summary.cases));
    object.insert("cases_passed".to_string(), json!(summary.cases_passed));
    if summary.cases_flaky > 0 {
        object.insert("cases_flaky".to_string(), json!(summary.cases_flaky));
    }
    object.insert("cases_failed".to_string(), json!(summary.cases_failed));
    object.insert("cases_errored".to_string(), json!(summary.cases_errored));
    object.insert("duration_ms".to_string(), json!(millis(summary.duration)));
    Value::Object(object)
}

fn summary_value(summary: &Summary, duration: std::time::Duration) -> Value {
    let mut object = Map::new();
    object.insert("cases".to_string(), json!(summary.cases));
    object.insert("filtered".to_string(), json!(summary.filtered));
    if summary.skipped_resumed > 0 {
        object.insert(
            "skipped_resumed".to_string(),
            json!(summary.skipped_resumed),
        );
    }
    object.insert("cases_passed".to_string(), json!(summary.cases_passed));
    if summary.cases_flaky > 0 {
        object.insert("cases_flaky".to_string(), json!(summary.cases_flaky));
    }
    object.insert("cases_failed".to_string(), json!(summary.cases_failed));
    object.insert("cases_errored".to_string(), json!(summary.cases_errored));
    if summary.not_run > 0 {
        object.insert("not_run".to_string(), json!(summary.not_run));
    }
    object.insert("steps".to_string(), json!(summary.steps));
    object.insert("steps_passed".to_string(), json!(summary.steps_passed));
    object.insert("steps_failed".to_string(), json!(summary.steps_failed));
    object.insert("steps_errored".to_string(), json!(summary.steps_errored));
    object.insert("steps_skipped".to_string(), json!(summary.steps_skipped));
    object.insert("duration_ms".to_string(), json!(millis(duration)));
    Value::Object(object)
}

/// Renders one case the way `--output json` shows it.
///
/// A failure bundle uses this for its `report.json`, so the bundle and the
/// command output cannot describe the same case differently.
pub fn case_json(case: &CaseReport) -> Value {
    let mut object = Map::new();
    object.insert("file".to_string(), json!(paths::display(&case.file)));
    object.insert("name".to_string(), json!(case.name));
    object.insert("project".to_string(), json!(case.project));
    object.insert("suite".to_string(), json!(case.suite));
    object.insert("layer".to_string(), json!(case.layer));
    object.insert("tags".to_string(), json!(case.tags));
    object.insert("status".to_string(), json!(case.status.as_str()));
    if case.attempts > 1 {
        object.insert("attempts".to_string(), json!(case.attempts));
    }
    if case.flaky {
        object.insert("flaky".to_string(), json!(true));
    }
    object.insert("duration_ms".to_string(), json!(millis(case.duration)));
    object.insert(
        "bundle".to_string(),
        json!(case.bundle.as_ref().map(|path| paths::display(path))),
    );
    if !case.before_each.is_empty() {
        object.insert(
            "before_each".to_string(),
            Value::Array(case.before_each.iter().map(step_value).collect()),
        );
    }
    object.insert(
        "steps".to_string(),
        Value::Array(case.steps.iter().map(step_value).collect()),
    );
    if !case.finally.is_empty() {
        object.insert(
            "finally".to_string(),
            Value::Array(case.finally.iter().map(step_value).collect()),
        );
    }
    if !case.after_each.is_empty() {
        object.insert(
            "after_each".to_string(),
            Value::Array(case.after_each.iter().map(step_value).collect()),
        );
    }
    object.insert(
        "error".to_string(),
        json!(case.error.as_ref().map(problem_value)),
    );
    object.insert("close_errors".to_string(), json!(case.close_errors));
    if case.local_only {
        object.insert("local_only".to_string(), json!(true));
        if let Some(reason) = &case.local_only_reason {
            object.insert("local_only_reason".to_string(), json!(reason));
        }
    }
    Value::Object(object)
}

fn hook_json(hook: &HookReport) -> Value {
    let mut object = Map::new();
    object.insert("scope".to_string(), json!(hook.scope.as_str()));
    object.insert("target".to_string(), json!(hook.target));
    object.insert("phase".to_string(), json!(hook.phase.as_str()));
    object.insert("status".to_string(), json!(hook.status.as_str()));
    object.insert("duration_ms".to_string(), json!(millis(hook.duration)));
    object.insert(
        "steps".to_string(),
        Value::Array(hook.steps.iter().map(step_value).collect()),
    );
    object.insert(
        "error".to_string(),
        json!(hook.error.as_ref().map(problem_value)),
    );
    object.insert("close_errors".to_string(), json!(hook.close_errors));
    Value::Object(object)
}

/// Renders one step report the way `report.json` shows it.
pub fn step_json(step: &StepReport) -> Value {
    step_value(step)
}

fn step_value(step: &StepReport) -> Value {
    let mut object = Map::new();
    object.insert("name".to_string(), json!(step.name));
    object.insert("status".to_string(), json!(step.status.as_str()));
    object.insert("duration_ms".to_string(), json!(millis(step.duration)));
    object.insert("args".to_string(), json!(step.args));
    object.insert("result".to_string(), json!(step.result));
    if let Some(target_bounds) = &step.target_bounds {
        object.insert("target_bounds".to_string(), target_bounds.clone());
    }
    object.insert("saved".to_string(), json!(step.saved));
    object.insert(
        "assertions".to_string(),
        json!(
            step.assertions
                .iter()
                .map(assertion_value)
                .collect::<Vec<Value>>()
        ),
    );
    if step.healed {
        object.insert("healed".to_string(), Value::Bool(true));
    }
    if !step.overlays_dismissed.is_empty() {
        object.insert(
            "overlays_dismissed".to_string(),
            Value::Array(
                step.overlays_dismissed
                    .iter()
                    .map(|dismissal| {
                        let mut item = Map::new();
                        item.insert("rule".to_string(), json!(dismissal.rule));
                        item.insert("dismissed".to_string(), json!(dismissal.dismissed));
                        item.insert("duration_ms".to_string(), json!(millis(dismissal.duration)));
                        if let Some(error) = &dismissal.error {
                            item.insert("error".to_string(), json!(error));
                        }
                        Value::Object(item)
                    })
                    .collect(),
            ),
        );
    }
    object.insert(
        "error".to_string(),
        json!(step.error.as_ref().map(problem_value)),
    );
    Value::Object(object)
}

fn assertion_value(assertion: &AssertionReport) -> Value {
    json!({
        "path": assertion.path,
        "comparison": assertion.comparison,
        "expected": assertion.expected,
        "actual": assertion.actual,
        "passed": assertion.passed,
        "message": assertion.message,
    })
}

fn problem_value(problem: &Problem) -> Value {
    json!({
        "kind": problem.kind.as_str(),
        "message": problem.message,
    })
}

