//! Markdown summaries for `da run`, `da report` and failure bundles.

use super::*;

/// Counts and size of one rendered HTML report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportSummary {
    /// Complete case records the report contains.
    pub cases: usize,
    /// Cases that passed.
    pub passed: usize,
    /// Cases that failed an assertion.
    pub failed: usize,
    /// Cases that could not run to completion.
    pub errored: usize,
    /// Steps across every case.
    pub steps: usize,
    /// Steps that were skipped, including optional steps that did not finish.
    pub steps_skipped: usize,
    /// Screenshots embedded as data URIs.
    pub images_embedded: usize,
    /// Screenshots left out, with a reason in the report.
    pub images_omitted: usize,
    /// Size of the generated HTML in bytes.
    pub bytes: usize,
}

/// Compact per-case row used when rendering Markdown summaries from recorded reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryCaseRow {
    /// 1-based position in the report, matching `#case=<position>`.
    pub position: usize,
    /// Case name.
    pub name: String,
    /// Normalized display path of the case file.
    pub file: String,
    /// Status string (`passed`, `failed`, `error`).
    pub status: String,
    /// Number of attempts executed (`1` for normal single-attempt runs).
    pub attempts: usize,
    /// Whether the case passed only on a subsequent retry.
    pub flaky: bool,
    /// Concise first failure or error message, if any.
    pub detail: Option<String>,
}

/// Renders a compact, secret-redacted Markdown summary for a [`RunOutcome`].
///
/// Suitable for GitHub Actions job summaries, PR comments, and agent reads.
pub fn render_run_summary_markdown(
    outcome: &RunOutcome,
    secrets: &Secrets,
    report_link: Option<&str>,
) -> String {
    let mut md = String::new();
    match outcome {
        RunOutcome::Rejected { errors } => {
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
        RunOutcome::NoMatch { message } => {
            md.push_str("## do-anything Summary — NO MATCH\n\n");
            md.push_str(&format!("{}\n", first_line(message)));
        }
        RunOutcome::Completed(report) => {
            let summary = report.summary();
            let verdict = if report.interrupted {
                "INTERRUPTED"
            } else if outcome.is_ok() {
                if summary.cases_flaky > 0 {
                    "PASS (FLAKY)"
                } else {
                    "PASS"
                }
            } else if report.bailed {
                "FAIL (BAILED)"
            } else {
                "FAIL"
            };
            md.push_str(&format!("## do-anything Summary — {verdict}\n\n"));
            if summary.skipped_resumed > 0 {
                md.push_str(
                    "| Cases | Passed | Flaky | Failed | Errors | Filtered | Skipped (resumed) | Not run | Duration |\n",
                );
                md.push_str("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
                md.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} ms |\n",
                    summary.cases,
                    summary.cases_passed,
                    summary.cases_flaky,
                    summary.cases_failed,
                    summary.cases_errored,
                    summary.filtered,
                    summary.skipped_resumed,
                    summary.not_run,
                    millis(report.duration),
                ));
            } else {
                md.push_str(
                    "| Cases | Passed | Flaky | Failed | Errors | Filtered | Not run | Duration |\n",
                );
                md.push_str("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
                md.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} ms |\n",
                    summary.cases,
                    summary.cases_passed,
                    summary.cases_flaky,
                    summary.cases_failed,
                    summary.cases_errored,
                    summary.filtered,
                    summary.not_run,
                    millis(report.duration),
                ));
            }

            let projects = project_summaries(report);
            if !projects.is_empty() {
                md.push_str("\n### Projects\n\n");
                md.push_str("| Project | Cases | Passed | Flaky | Failed | Errors | Duration |\n");
                md.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");
                for project in &projects {
                    md.push_str(&format!(
                        "| `{}` | {} | {} | {} | {} | {} | {} ms |\n",
                        escape_md_cell(&project.project),
                        project.cases,
                        project.cases_passed,
                        project.cases_flaky,
                        project.cases_failed,
                        project.cases_errored,
                        millis(project.duration),
                    ));
                }
            }

            let rows: Vec<SummaryCaseRow> = report
                .cases
                .iter()
                .enumerate()
                .filter(|(_, case)| case.status != CaseStatus::Passed || case.flaky)
                .map(|(idx, case)| SummaryCaseRow {
                    position: idx + 1,
                    name: case.name.clone(),
                    file: paths::display(&case.file),
                    status: case.status.as_str().to_string(),
                    attempts: case.attempts,
                    flaky: case.flaky,
                    detail: case_summary_detail(case),
                })
                .collect();
            append_summary_rows(&mut md, &rows, report_link);

            let failing_hooks: Vec<&HookReport> = report
                .hooks
                .iter()
                .filter(|hook| hook.status != CaseStatus::Passed)
                .collect();
            if !failing_hooks.is_empty() {
                md.push_str("\n### Failing Lifecycle Hooks\n\n");
                md.push_str("| Status | Scope | Target | Phase | Detail |\n");
                md.push_str("| --- | --- | --- | --- | --- |\n");
                for hook in failing_hooks {
                    let detail = hook_summary_detail(hook);
                    md.push_str(&format!(
                        "| `{}` | `{}` | `{}` | `{}` | {} |\n",
                        escape_md_cell(label(hook.status)),
                        escape_md_cell(hook.scope.as_str()),
                        escape_md_cell(&hook.target),
                        escape_md_cell(hook.phase.as_str()),
                        escape_md_cell(detail.as_deref().unwrap_or("-")),
                    ));
                }
            }

            let healed_cases: Vec<&CaseReport> = report
                .cases
                .iter()
                .filter(|case| case.steps.iter().any(|step| step.healed))
                .collect();
            if !healed_cases.is_empty() {
                md.push_str("\n> **Healed steps detected.** Solidify drifted locators back to 0-token YAML with `da repair <case>`.\n");
            }
            if let Some(usage) = &report.usage
                && usage.calls > 0
            {
                md.push_str(&format!(
                    "\n> **Model usage:** {} {} ({} total tokens: {} input / {} output)\n",
                    usage.calls,
                    noun(usage.calls, "call", "calls"),
                    usage.total_tokens,
                    usage.input_tokens,
                    usage.output_tokens,
                ));
            }
        }
    }
    secrets.redact(&md)
}

/// Renders a compact Markdown summary from a rendered [`ReportSummary`] and its
/// recorded case rows (already secret-redacted in recorded bundles).
pub fn render_report_summary_markdown(
    summary: &ReportSummary,
    rows: &[SummaryCaseRow],
    report_link: Option<&str>,
) -> String {
    let flaky_count = rows.iter().filter(|row| row.flaky).count();
    let verdict = if summary.failed == 0 && summary.errored == 0 {
        if flaky_count > 0 {
            "PASS (FLAKY)"
        } else {
            "PASS"
        }
    } else {
        "FAIL"
    };
    let mut md = String::new();
    md.push_str(&format!("## do-anything Report Summary — {verdict}\n\n"));
    md.push_str("| Cases | Passed | Flaky | Failed | Errors | Steps | Skipped |\n");
    md.push_str("| ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    md.push_str(&format!(
        "| {} | {} | {} | {} | {} | {} | {} |\n",
        summary.cases,
        summary.passed,
        flaky_count,
        summary.failed,
        summary.errored,
        summary.steps,
        summary.steps_skipped,
    ));

    let notable: Vec<SummaryCaseRow> = rows
        .iter()
        .filter(|row| row.status != "passed" || row.flaky)
        .cloned()
        .collect();
    append_summary_rows(&mut md, &notable, report_link);
    md
}

fn append_summary_rows(md: &mut String, rows: &[SummaryCaseRow], report_link: Option<&str>) {
    if rows.is_empty() {
        return;
    }
    let clean_link = report_link.map(str::trim).filter(|s| !s.is_empty());
    md.push_str("\n### Failing & Flaky Cases\n\n");
    if clean_link.is_some() {
        md.push_str("| Status | Case | File | Detail | Report |\n");
        md.push_str("| --- | --- | --- | --- | --- |\n");
    } else {
        md.push_str("| Status | Case | File | Detail |\n");
        md.push_str("| --- | --- | --- | --- |\n");
    }
    for row in rows {
        let badge = if row.flaky {
            format!("FLAKY ({} attempts)", row.attempts)
        } else if row.attempts > 1 {
            format!("{} ({} attempts)", row.status.to_uppercase(), row.attempts)
        } else {
            row.status.to_uppercase()
        };
        let detail = row.detail.as_deref().unwrap_or("-");
        if let Some(base) = clean_link {
            let anchor = format!("#case={}&step=last-error", row.position);
            let href = format!("{}{anchor}", base.trim_end_matches('#'));
            md.push_str(&format!(
                "| `{}` | {} | `{}` | {} | [Jump to failure]({}) |\n",
                escape_md_cell(&badge),
                escape_md_cell(&row.name),
                escape_md_cell(&row.file),
                escape_md_cell(detail),
                escape_md_link(&href),
            ));
        } else {
            md.push_str(&format!(
                "| `{}` | {} | `{}` | {} |\n",
                escape_md_cell(&badge),
                escape_md_cell(&row.name),
                escape_md_cell(&row.file),
                escape_md_cell(detail),
            ));
        }
    }
}

fn case_summary_detail(case: &CaseReport) -> Option<String> {
    for step in case
        .before_each
        .iter()
        .chain(&case.steps)
        .chain(&case.finally)
        .chain(&case.after_each)
    {
        if step.status == StepStatus::Skipped {
            continue;
        }
        if let Some(assertion) = step.assertions.iter().find(|a| !a.passed) {
            return Some(format!("{}: {}", step.name, describe(assertion)));
        }
        if let Some(problem) = &step.error {
            return Some(format!("{}: {}", step.name, first_line(&problem.message)));
        }
    }
    if let Some(problem) = &case.error {
        return Some(first_line(&problem.message));
    }
    if let Some(close_err) = case.close_errors.first() {
        return Some(format!("close: {}", first_line(close_err)));
    }
    if case.flaky {
        return Some(format!("passed on attempt {}", case.attempts));
    }
    None
}

fn hook_summary_detail(hook: &HookReport) -> Option<String> {
    for step in &hook.steps {
        if step.status == StepStatus::Skipped {
            continue;
        }
        if let Some(assertion) = step.assertions.iter().find(|a| !a.passed) {
            return Some(format!("{}: {}", step.name, describe(assertion)));
        }
        if let Some(problem) = &step.error {
            return Some(format!("{}: {}", step.name, first_line(&problem.message)));
        }
    }
    if let Some(problem) = &hook.error {
        return Some(first_line(&problem.message));
    }
    if let Some(close_err) = hook.close_errors.first() {
        return Some(format!("close: {}", first_line(close_err)));
    }
    None
}


/// Renders the result of `da report`.
pub fn render_report(summary: &ReportSummary, path: &std::path::Path, format: Format) -> Rendered {
    match format {
        Format::Json => Rendered {
            stdout: format!(
                "{}\n",
                json!({
                    "ok": true,
                    "report": paths::display(path),
                    "cases": summary.cases,
                    "passed": summary.passed,
                    "failed": summary.failed,
                    "errors": summary.errored,
                    "steps": summary.steps,
                    "steps_skipped": summary.steps_skipped,
                    "images_embedded": summary.images_embedded,
                    "images_omitted": summary.images_omitted,
                    "bytes": summary.bytes,
                })
            ),
            stderr: String::new(),
        },
        Format::Text => Rendered {
            stdout: format!(
                "Report: {}\nCases: {} {} ({} passed, {} failed, {} errors), {} {} ({} skipped); images: {} embedded, {} omitted; {} bytes.\n",
                paths::display(path),
                summary.cases,
                noun(summary.cases, "case", "cases"),
                summary.passed,
                summary.failed,
                summary.errored,
                summary.steps,
                noun(summary.steps, "step", "steps"),
                summary.steps_skipped,
                summary.images_embedded,
                summary.images_omitted,
                summary.bytes,
            ),
            stderr: String::new(),
        },
    }
}
