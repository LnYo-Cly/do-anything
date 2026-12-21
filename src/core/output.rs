//! Renders run outcomes for people and for machines.
//!
//! This is the only place the JSON report is built, and the only place result
//! text is formatted, so the two views cannot drift apart.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::core::assert::AssertionReport;
use crate::core::case::{CaseError, CaseWarning, LoadedCase};
use crate::core::filter::{Available, MatchReason};
use crate::core::paths;
use crate::core::repeat::{RepeatClassification, RepeatOutcome, RepeatReport, RepeatedCaseReport};
use crate::core::report::{
    CaseReport, CaseStatus, HookReport, Problem, RunOutcome, StepReport, StepStatus, Summary,
};
use crate::core::secrets::Secrets;
use crate::core::strength::StrengthFinding;

/// How results are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// One line per case, assertion details on failure, then a summary line.
    Text,
    /// Exactly one JSON object.
    Json,
}

/// The text `da` writes to standard output and standard error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    /// Results.
    pub stdout: String,
    /// Diagnostics.
    pub stderr: String,
}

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

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

fn escape_md_cell(text: &str) -> String {
    text.replace(['\r', '\n'], " ").replace('|', "\\|")
}

fn escape_md_link(href: &str) -> String {
    href.replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29")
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

/// What `da lint` checked and what it found.
#[derive(Debug, Clone, Default)]
pub struct LintReport {
    /// Number of case files the paths expanded to.
    pub files: usize,
    /// Every problem found, across all files.
    pub errors: Vec<CaseError>,
    /// Every valid case that relies on something fragile.
    ///
    /// A warning never changes the verdict: lint still exits 0 for a case that
    /// only warns.
    pub warnings: Vec<CaseWarning>,
    /// Every case that parsed, so a reader can discover the classification
    /// values without running anything.
    pub cases: Vec<LintCase>,
    /// Optional baseline path when `--against` was supplied.
    pub against: Option<PathBuf>,
    /// Assertion-strength reductions found relative to `against`.
    pub strength_findings: Vec<StrengthFinding>,
    /// Non-empty reason supplied via `--allow-weaken`, when given.
    pub acknowledged_reason: Option<String>,
}

/// One parsed case of a lint report.
#[derive(Debug, Clone, Default)]
pub struct LintCase {
    /// File the case came from.
    pub file: PathBuf,
    /// Case name.
    pub name: String,
    /// Project the case declares.
    pub project: Option<String>,
    /// Suite the case declares.
    pub suite: Option<String>,
    /// Layer the case declares.
    pub layer: Option<String>,
    /// Tags the case declares.
    pub tags: Vec<String>,
}

impl LintCase {
    /// Copies the classification of a loaded case.
    pub fn new(loaded: &LoadedCase) -> Self {
        Self {
            file: loaded.path.clone(),
            name: loaded.case.name.clone(),
            project: loaded.case.project.clone(),
            suite: loaded.case.suite.clone(),
            layer: loaded.case.layer.clone(),
            tags: loaded.case.tags.clone(),
        }
    }
}

impl LintReport {
    /// Whether every checked case would pass the runner's preflight and any
    /// active `--against` strength gate.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
            && (self.strength_findings.is_empty() || self.acknowledged_reason.is_some())
    }
}

/// Renders a lint result.
pub fn render_lint(report: &LintReport, format: Format, secrets: &Secrets) -> Rendered {
    match format {
        Format::Json => Rendered {
            stdout: format!("{}\n", secrets.redact_json(&json_lint(report))),
            stderr: String::new(),
        },
        Format::Text => text_lint(report, secrets),
    }
}

fn text_lint(report: &LintReport, secrets: &Secrets) -> Rendered {
    let mut stdout = String::new();
    for error in &report.errors {
        // The parser's message carries a source snippet with its own line
        // breaks. Text output keeps it as written: the caret line is what makes
        // the reported location readable, and every error still starts with its
        // file name at the beginning of a line.
        stdout.push_str(&format!(
            "{}: {}\n",
            paths::display(&error.file),
            error.message
        ));
    }
    if report.acknowledged_reason.is_none() {
        for finding in &report.strength_findings {
            stdout.push_str(&format!(
                "{}: strength [{}]: {}\n",
                paths::display(&finding.file),
                finding.kind,
                finding.message
            ));
        }
    }
    let total_warnings = if report.acknowledged_reason.is_some() {
        report.warnings.len() + report.strength_findings.len()
    } else {
        report.warnings.len()
    };
    let unacknowledged_strength = if report.acknowledged_reason.is_none() {
        report.strength_findings.len()
    } else {
        0
    };

    let mut counts = format!(
        "{} {}",
        report.errors.len(),
        noun(report.errors.len(), "error", "errors")
    );
    if total_warnings > 0 {
        counts.push_str(&format!(
            ", {} {}",
            total_warnings,
            noun(total_warnings, "warning", "warnings")
        ));
    }
    if unacknowledged_strength > 0 {
        counts.push_str(&format!(
            ", {} {}",
            unacknowledged_strength,
            noun(
                unacknowledged_strength,
                "strength reduction",
                "strength reductions"
            )
        ));
    }
    stdout.push_str(&format!(
        "Checked {} {}: {counts}.\n",
        report.files,
        noun(report.files, "file", "files"),
    ));

    // Warnings leave the process on standard error, leaving standard output as
    // the result a caller reads. They still name file and location so a reader
    // can find the step that triggered them.
    let mut stderr = String::new();
    for warning in &report.warnings {
        stderr.push_str(&format!(
            "{}: warning: {}\n",
            paths::display(&warning.file),
            warning.message
        ));
    }
    if let Some(reason) = &report.acknowledged_reason {
        for finding in &report.strength_findings {
            stderr.push_str(&format!(
                "{}: warning [acknowledged: {reason}] [{}]: {}\n",
                paths::display(&finding.file),
                finding.kind,
                finding.message
            ));
        }
    }
    Rendered {
        stdout: secrets.redact(&stdout),
        stderr: secrets.redact(&stderr),
    }
}

fn json_lint(report: &LintReport) -> Value {
    let mut value = json!({
        "ok": report.is_ok(),
        "files": report.files,
        "errors": report
            .errors
            .iter()
            .map(|error| {
                json!({
                    "file": paths::display(&error.file),
                    "message": error.message,
                })
            })
            .collect::<Vec<Value>>(),
        "cases": report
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
                })
            })
            .collect::<Vec<Value>>(),
    });
    let mut warning_items: Vec<Value> = report
        .warnings
        .iter()
        .map(|warning| {
            json!({
                "file": paths::display(&warning.file),
                "message": warning.message,
            })
        })
        .collect();
    if let Some(reason) = &report.acknowledged_reason {
        for finding in &report.strength_findings {
            warning_items.push(json!({
                "file": paths::display(&finding.file),
                "baseline_file": paths::display(&finding.baseline_file),
                "case_name": finding.case_name,
                "kind": finding.kind,
                "message": finding.message,
                "acknowledged": true,
                "acknowledged_reason": reason,
            }));
        }
    }
    // No warnings means no `warnings` key: a case that never warned keeps
    // exactly the object earlier releases wrote.
    if !warning_items.is_empty()
        && let Some(entries) = value.as_object_mut()
    {
        entries.insert("warnings".to_string(), Value::Array(warning_items));
    }
    if let Some(against) = &report.against
        && let Some(entries) = value.as_object_mut()
    {
        entries.insert("against".to_string(), json!(paths::display(against)));
        entries.insert(
            "strength_findings".to_string(),
            Value::Array(
                report
                    .strength_findings
                    .iter()
                    .map(|finding| {
                        let mut item = Map::new();
                        item.insert("file".to_string(), json!(paths::display(&finding.file)));
                        item.insert(
                            "baseline_file".to_string(),
                            json!(paths::display(&finding.baseline_file)),
                        );
                        item.insert("case_name".to_string(), json!(finding.case_name));
                        item.insert("kind".to_string(), json!(finding.kind));
                        item.insert("message".to_string(), json!(finding.message));
                        item.insert("acknowledged".to_string(), json!(finding.acknowledged));
                        Value::Object(item)
                    })
                    .collect(),
            ),
        );
        if let Some(reason) = &report.acknowledged_reason {
            entries.insert("acknowledged_reason".to_string(), json!(reason));
        } else {
            entries.insert("acknowledged_reason".to_string(), Value::Null);
        }
    }
    value
}

/// Renders a JSON Schema value for standard output.
pub fn render_schema(schema: &Value, format: Format) -> Rendered {
    let text = match format {
        Format::Json => schema.to_string(),
        // A person reads this mode, so make the nesting visible. Serializing a
        // `Value` cannot fail in practice; the compact form is a safe fallback.
        Format::Text => serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string()),
    };
    Rendered {
        stdout: format!("{text}\n"),
        stderr: String::new(),
    }
}

/// One selected case of a `da list` report.
#[derive(Debug, Clone, Default)]
pub struct ListCase {
    /// File the case came from.
    pub file: PathBuf,
    /// Case name.
    pub name: String,
    /// Project the case declares or inherits from its workspace project.
    pub project: Option<String>,
    /// Suite the case declares.
    pub suite: Option<String>,
    /// Layer the case declares.
    pub layer: Option<String>,
    /// Tags the case declares.
    pub tags: Vec<String>,
    /// Effective `covers` globs (workspace project plus case).
    pub covers: Vec<String>,
    /// Why the changed-file or classification filters selected the case.
    pub matched_by: Vec<MatchReason>,
}

/// What `da list` discovered and selected without running a step.
#[derive(Debug, Clone, Default)]
pub struct ListReport {
    /// Number of case files the inputs expanded to.
    pub files: usize,
    /// Cases discovered before any filter.
    pub total_discovered: usize,
    /// Cases that matched every active filter.
    pub selected_count: usize,
    /// Discovered cases the filters excluded.
    pub filtered_count: usize,
    /// Discovered cases without `covers` globs and without `always_run`.
    pub uncovered_count: usize,
    /// Selected cases in discovery order.
    pub cases: Vec<ListCase>,
    /// Classification values every discovered case declares.
    pub available: Available,
    /// Problems loading or parsing case files.
    pub errors: Vec<CaseError>,
    /// Message when `selected_count` is zero and `--allow-empty` was not passed.
    pub no_match: Option<String>,
}

impl ListReport {
    /// Whether the command selected cases (or was allowed to select none) and
    /// loaded every file without error.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty() && self.no_match.is_none()
    }
}

/// Renders a `da list` result.
pub fn render_list(report: &ListReport, format: Format, secrets: &Secrets) -> Rendered {
    match format {
        Format::Json => Rendered {
            stdout: format!("{}\n", secrets.redact_json(&json_list(report))),
            stderr: report
                .no_match
                .as_ref()
                .map(|message| format!("error: {}\n", secrets.redact(message)))
                .unwrap_or_default(),
        },
        Format::Text => text_list(report, secrets),
    }
}

fn text_list(report: &ListReport, secrets: &Secrets) -> Rendered {
    let mut stdout = String::new();
    for error in &report.errors {
        stdout.push_str(&format!(
            "{}: {}\n",
            paths::display(&error.file),
            error.message
        ));
    }
    if report.no_match.is_some() {
        let stderr = report
            .no_match
            .as_deref()
            .map(|message| format!("error: {}\n", secrets.redact(message)))
            .unwrap_or_default();
        return Rendered {
            stdout: secrets.redact(&stdout),
            stderr,
        };
    }
    if report.errors.is_empty() {
        stdout.push_str(&format!(
            "{} of {} {} selected ({} filtered, {} uncovered).\n",
            report.selected_count,
            report.total_discovered,
            noun(report.total_discovered, "case", "cases"),
            report.filtered_count,
            report.uncovered_count,
        ));
        for case in &report.cases {
            let reasons = case
                .matched_by
                .iter()
                .map(describe_reason)
                .collect::<Vec<_>>()
                .join(", ");
            stdout.push_str(&format!(
                "  {}  [{}]  project={} suite={} layer={} tags=[{}] covers=[{}] matched_by=[{}]\n",
                case.name,
                paths::display(&case.file),
                case.project.as_deref().unwrap_or("none"),
                case.suite.as_deref().unwrap_or("none"),
                case.layer.as_deref().unwrap_or("none"),
                case.tags.join(", "),
                case.covers.join(", "),
                reasons,
            ));
        }
    }
    Rendered {
        stdout: secrets.redact(&stdout),
        stderr: String::new(),
    }
}

fn describe_reason(reason: &MatchReason) -> String {
    match reason {
        MatchReason::ChangedPath { path, glob } => format!("{path}={glob}"),
        MatchReason::AlwaysRun => "always_run".to_string(),
        MatchReason::Uncovered => "uncovered".to_string(),
    }
}

fn json_list(report: &ListReport) -> Value {
    let matched_by_json = |reasons: &[MatchReason]| -> Vec<Value> {
        reasons
            .iter()
            .map(|reason| match reason {
                MatchReason::ChangedPath { path, glob } => json!({
                    "kind": "changed_path",
                    "path": path,
                    "glob": glob,
                }),
                MatchReason::AlwaysRun => json!({"kind": "always_run"}),
                MatchReason::Uncovered => json!({"kind": "uncovered"}),
            })
            .collect()
    };
    let mut object = Map::new();
    object.insert("ok".to_string(), Value::Bool(report.is_ok()));
    object.insert(
        "total_discovered".to_string(),
        json!(report.total_discovered),
    );
    object.insert("selected_count".to_string(), json!(report.selected_count));
    object.insert("filtered_count".to_string(), json!(report.filtered_count));
    object.insert("uncovered_count".to_string(), json!(report.uncovered_count));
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
                        "covers": case.covers,
                        "matched_by": matched_by_json(&case.matched_by),
                    })
                })
                .collect(),
        ),
    );
    object.insert(
        "available".to_string(),
        json!({
            "projects": report.available.projects,
            "suites": report.available.suites,
            "layers": report.available.layers,
            "tags": report.available.tags,
        }),
    );
    if !report.errors.is_empty() {
        object.insert(
            "errors".to_string(),
            Value::Array(
                report
                    .errors
                    .iter()
                    .map(|error| {
                        json!({
                            "file": paths::display(&error.file),
                            "message": error.message,
                        })
                    })
                    .collect(),
            ),
        );
    }
    if let Some(message) = &report.no_match {
        object.insert(
            "error".to_string(),
            json!({"kind": "no_match", "message": message}),
        );
    }
    Value::Object(object)
}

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

/// Picks the singular or plural form for a count.
fn noun(count: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if count == 1 { singular } else { plural }
}

fn label(status: CaseStatus) -> &'static str {
    match status {
        CaseStatus::Passed => "PASS",
        CaseStatus::Failed => "FAIL",
        CaseStatus::Error => "ERROR",
    }
}

fn describe(assertion: &AssertionReport) -> String {
    let actual = assertion
        .actual
        .as_ref()
        .map_or_else(|| "<missing>".to_string(), compact);
    let mut line = format!(
        "{} {} {} (actual {})",
        assertion.path,
        assertion.comparison,
        compact(&assertion.expected),
        actual
    );
    if let Some(message) = &assertion.message {
        line.push_str(": ");
        line.push_str(message);
    }
    line
}

fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "<unprintable>".to_string())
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
struct ProjectSummary {
    project: String,
    cases: usize,
    cases_passed: usize,
    cases_flaky: usize,
    cases_failed: usize,
    cases_errored: usize,
    duration: Duration,
}

fn project_summaries(report: &crate::core::report::RunReport) -> Vec<ProjectSummary> {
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

fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Classification of one case between a baseline and candidate `--record` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareClassification {
    /// Passed in baseline and failed, errored, or timed out in candidate.
    Regressed,
    /// Failed, errored, or timed out in baseline and passed in candidate.
    Fixed,
    /// Did not pass in either baseline or candidate.
    StillFailing,
    /// Passed in both baseline and candidate.
    StillPassing,
    /// Absent in baseline and present in candidate.
    Added,
    /// Present in baseline and absent in candidate.
    Removed,
    /// Present in baseline and not executed by the candidate (`--partial`).
    NotRun,
}

impl CompareClassification {
    /// Machine-readable string used in JSON output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Regressed => "regressed",
            Self::Fixed => "fixed",
            Self::StillFailing => "still_failing",
            Self::StillPassing => "still_passing",
            Self::Added => "added",
            Self::Removed => "removed",
            Self::NotRun => "not_run",
        }
    }

    /// Uppercase prefix used in human-readable text output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Regressed => "REGRESSED",
            Self::Fixed => "FIXED",
            Self::StillFailing => "STILL_FAILING",
            Self::StillPassing => "STILL_PASSING",
            Self::Added => "ADDED",
            Self::Removed => "REMOVED",
            Self::NotRun => "NOT_RUN",
        }
    }
}

/// Step status counts for one recorded case execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepCounts {
    /// Total steps across `steps` and `finally`.
    pub total: usize,
    /// Steps with `"passed"` status.
    pub passed: usize,
    /// Steps with `"failed"` status.
    pub failed: usize,
    /// Steps with `"error"` status.
    pub errored: usize,
    /// Steps with `"skipped"` status.
    pub skipped: usize,
}

/// Assertion outcome counts for one recorded case or step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssertionCounts {
    /// Total evaluated assertions.
    pub total: usize,
    /// Assertions that passed.
    pub passed: usize,
    /// Assertions that failed.
    pub failed: usize,
}

/// Per-step difference between baseline and candidate executions of a case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepDiff {
    /// `"steps"` or `"finally"`.
    pub phase: &'static str,
    /// 1-based step number within `phase`.
    pub step_number: usize,
    /// Step name in baseline, when the step existed there.
    pub baseline_name: Option<String>,
    /// Step name in candidate, when the step existed there.
    pub candidate_name: Option<String>,
    /// Step status in baseline, when present.
    pub baseline_status: Option<String>,
    /// Step status in candidate, when present.
    pub candidate_status: Option<String>,
    /// Step duration in baseline (`ms`), when present.
    pub baseline_duration_ms: Option<u64>,
    /// Step duration in candidate (`ms`), when present.
    pub candidate_duration_ms: Option<u64>,
    /// Signed candidate minus baseline step duration (`ms`), when both exist.
    pub duration_delta_ms: Option<i64>,
    /// Assertion counts in baseline for this step.
    pub baseline_assertions: Option<AssertionCounts>,
    /// Assertion counts in candidate for this step.
    pub candidate_assertions: Option<AssertionCounts>,
    /// Candidate step error message, when present.
    pub candidate_error: Option<String>,
}

/// Comparison result for one paired, added, or removed case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseComparison {
    /// Normalized `/` case file path.
    pub case_file: String,
    /// Case name.
    pub case_name: String,
    /// Outcome transition classification.
    pub classification: CompareClassification,
    /// Baseline status (`"passed"`, `"failed"`, `"error"`, `"timeout"`), when present.
    pub baseline_status: Option<String>,
    /// Candidate status, when present.
    pub candidate_status: Option<String>,
    /// Baseline bundle directory path, when present.
    pub baseline_bundle: Option<PathBuf>,
    /// Candidate bundle directory path, when present.
    pub candidate_bundle: Option<PathBuf>,
    /// Baseline `case_sha256` from `meta.json`, when present.
    pub baseline_sha256: Option<String>,
    /// Candidate `case_sha256` from `meta.json`, when present.
    pub candidate_sha256: Option<String>,
    /// `true` when paired `case_sha256` digests both exist and differ.
    pub case_changed: bool,
    /// Baseline case duration in milliseconds, when present.
    pub baseline_duration_ms: Option<u64>,
    /// Candidate case duration in milliseconds, when present.
    pub candidate_duration_ms: Option<u64>,
    /// Signed candidate minus baseline duration (`ms`), when paired.
    pub duration_delta_ms: Option<i64>,
    /// Baseline step counts, when present.
    pub baseline_steps: Option<StepCounts>,
    /// Candidate step counts, when present.
    pub candidate_steps: Option<StepCounts>,
    /// Baseline assertion counts, when present.
    pub baseline_assertions: Option<AssertionCounts>,
    /// Candidate assertion counts, when present.
    pub candidate_assertions: Option<AssertionCounts>,
    /// Individual steps whose presence, name, status, or assertion counts changed.
    pub step_diffs: Vec<StepDiff>,
}

/// Aggregate summary of a `da compare` invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompareSummary {
    /// Total compared cases (paired + added + removed).
    pub total: usize,
    /// Cases classified as `regressed`.
    pub regressed: usize,
    /// Cases classified as `fixed`.
    pub fixed: usize,
    /// Cases classified as `still_failing`.
    pub still_failing: usize,
    /// Cases classified as `still_passing`.
    pub still_passing: usize,
    /// Cases classified as `added`.
    pub added: usize,
    /// Cases classified as `removed`.
    pub removed: usize,
    /// Baseline cases the candidate never executed, classified as `not_run`
    /// under `--partial`.
    pub not_run: usize,
    /// Paired cases whose `case_sha256` changed.
    pub case_changed: usize,
    /// Sum of baseline case durations (`ms`).
    pub baseline_duration_ms: u64,
    /// Sum of candidate case durations (`ms`).
    pub candidate_duration_ms: u64,
    /// Signed candidate minus baseline total duration (`ms`).
    pub duration_delta_ms: i64,
}

/// Complete comparison between two `--record` directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareReport {
    /// Baseline record directory.
    pub baseline_dir: PathBuf,
    /// Candidate record directory.
    pub candidate_dir: PathBuf,
    /// Whether `--partial` classified baseline-only cases as `not_run`.
    pub partial: bool,
    /// `coverage_scope` attested by the candidate `manifest.json`, when present.
    pub coverage_scope: Option<String>,
    /// Aggregate classification counts.
    pub summary: CompareSummary,
    /// Deterministic per-case comparisons.
    pub cases: Vec<CaseComparison>,
}

impl CompareReport {
    /// Returns `true` when zero cases regressed.
    pub fn is_ok(&self) -> bool {
        self.summary.regressed == 0
    }
}

/// Renders a completed `da compare` report.
pub fn render_compare(report: &CompareReport, format: Format) -> Rendered {
    match format {
        Format::Json => Rendered {
            stdout: format!("{}\n", json_compare(report)),
            stderr: String::new(),
        },
        Format::Text => Rendered {
            stdout: text_compare(report),
            stderr: String::new(),
        },
    }
}

/// Renders an input/validation error from `da compare` in text or JSON mode.
pub fn render_compare_error(kind: &'static str, message: &str, format: Format) -> Rendered {
    match format {
        Format::Json => Rendered {
            stdout: format!(
                "{}\n",
                json!({
                    "ok": false,
                    "error": {
                        "kind": kind,
                        "message": message,
                    }
                })
            ),
            stderr: format!("error: {message}\n"),
        },
        Format::Text => Rendered {
            stdout: String::new(),
            stderr: format!("error: {message}\n"),
        },
    }
}

fn text_compare(report: &CompareReport) -> String {
    let mut stdout = String::new();
    for case in &report.cases {
        let transition = match (&case.baseline_status, &case.candidate_status) {
            (Some(base), Some(cand)) => format!("{base} -> {cand}"),
            (None, Some(cand)) => format!("none -> {cand}"),
            (Some(base), None) => format!("{base} -> none"),
            (None, None) => "none -> none".to_string(),
        };
        let mut notes = Vec::new();
        if let Some(delta) = case.duration_delta_ms {
            notes.push(format!("{delta:+} ms"));
        } else if let Some(cand_ms) = case.candidate_duration_ms {
            notes.push(format!("{cand_ms} ms"));
        } else if let Some(base_ms) = case.baseline_duration_ms {
            notes.push(format!("{base_ms} ms"));
        }
        if case.case_changed {
            notes.push("case_changed".to_string());
        }
        let suffix = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join(", "))
        };
        stdout.push_str(&format!(
            "{} {} [{}] {transition}{suffix}\n",
            case.classification.label(),
            case.case_file,
            case.case_name
        ));
        for diff in &case.step_diffs {
            let phase_prefix = if diff.phase == "finally" {
                "finally step"
            } else {
                "step"
            };
            let name = diff
                .candidate_name
                .as_deref()
                .or(diff.baseline_name.as_deref())
                .unwrap_or("step");
            let base_status = diff.baseline_status.as_deref().unwrap_or("absent");
            let cand_status = diff.candidate_status.as_deref().unwrap_or("absent");
            let mut line = format!(
                "  {phase_prefix} {} {name}: {base_status} -> {cand_status}",
                diff.step_number
            );
            if let (Some(ba), Some(ca)) = (diff.baseline_assertions, diff.candidate_assertions)
                && (ba != ca)
            {
                line.push_str(&format!(
                    " (assertions {}/{} -> {}/{})",
                    ba.passed, ba.total, ca.passed, ca.total
                ));
            }
            if let Some(err) = &diff.candidate_error {
                line.push_str(": ");
                line.push_str(err);
            }
            line.push('\n');
            stdout.push_str(&line);
        }
        if matches!(
            case.classification,
            CompareClassification::Regressed | CompareClassification::StillFailing
        ) && let Some(bundle) = &case.candidate_bundle
        {
            stdout.push_str(&format!("  candidate bundle: {}\n", paths::display(bundle)));
        }
    }

    let s = &report.summary;
    stdout.push_str(&format!(
        "Summary: {} {} ({} regressed, {} fixed, {} still_failing, {} still_passing, {} added, {} removed, {} not_run, {} case_changed), {:+} ms\n",
        s.total,
        noun(s.total, "case", "cases"),
        s.regressed,
        s.fixed,
        s.still_failing,
        s.still_passing,
        s.added,
        s.removed,
        s.not_run,
        s.case_changed,
        s.duration_delta_ms,
    ));
    let scope = report
        .coverage_scope
        .as_deref()
        .unwrap_or(if report.partial { "partial" } else { "full" });
    stdout.push_str(&format!(
        "Coverage: {scope} ({})\n",
        if report.partial {
            "partial comparison"
        } else {
            "full comparison"
        }
    ));
    stdout
}

fn json_compare(report: &CompareReport) -> Value {
    let s = &report.summary;
    json!({
        "ok": report.is_ok(),
        "baseline_dir": paths::display(&report.baseline_dir),
        "candidate_dir": paths::display(&report.candidate_dir),
        "partial": report.partial,
        "coverage_scope": report.coverage_scope,
        "summary": {
            "total": s.total,
            "regressed": s.regressed,
            "fixed": s.fixed,
            "still_failing": s.still_failing,
            "still_passing": s.still_passing,
            "added": s.added,
            "removed": s.removed,
            "not_run": s.not_run,
            "case_changed": s.case_changed,
            "baseline_duration_ms": s.baseline_duration_ms,
            "candidate_duration_ms": s.candidate_duration_ms,
            "duration_delta_ms": s.duration_delta_ms,
        },
        "cases": report.cases.iter().map(case_comparison_value).collect::<Vec<Value>>(),
    })
}

fn case_comparison_value(case: &CaseComparison) -> Value {
    let steps_delta = match (case.baseline_steps, case.candidate_steps) {
        (Some(b), Some(c)) => json!({
            "total": signed_usize_delta(b.total, c.total),
            "passed": signed_usize_delta(b.passed, c.passed),
            "failed": signed_usize_delta(b.failed, c.failed),
            "errored": signed_usize_delta(b.errored, c.errored),
            "skipped": signed_usize_delta(b.skipped, c.skipped),
        }),
        _ => Value::Null,
    };
    let assertions_delta = match (case.baseline_assertions, case.candidate_assertions) {
        (Some(b), Some(c)) => json!({
            "total": signed_usize_delta(b.total, c.total),
            "passed": signed_usize_delta(b.passed, c.passed),
            "failed": signed_usize_delta(b.failed, c.failed),
        }),
        _ => Value::Null,
    };

    json!({
        "case_file": case.case_file,
        "case_name": case.case_name,
        "classification": case.classification.as_str(),
        "baseline_status": case.baseline_status,
        "candidate_status": case.candidate_status,
        "baseline_bundle": case.baseline_bundle.as_ref().map(|p| paths::display(p)),
        "candidate_bundle": case.candidate_bundle.as_ref().map(|p| paths::display(p)),
        "baseline_sha256": case.baseline_sha256,
        "candidate_sha256": case.candidate_sha256,
        "case_changed": case.case_changed,
        "baseline_duration_ms": case.baseline_duration_ms,
        "candidate_duration_ms": case.candidate_duration_ms,
        "duration_delta_ms": case.duration_delta_ms,
        "steps": {
            "baseline": case.baseline_steps.map(step_counts_value),
            "candidate": case.candidate_steps.map(step_counts_value),
            "delta": steps_delta,
            "diffs": case.step_diffs.iter().map(step_diff_value).collect::<Vec<Value>>(),
        },
        "assertions": {
            "baseline": case.baseline_assertions.map(assertion_counts_value),
            "candidate": case.candidate_assertions.map(assertion_counts_value),
            "delta": assertions_delta,
        },
    })
}

fn step_counts_value(counts: StepCounts) -> Value {
    json!({
        "total": counts.total,
        "passed": counts.passed,
        "failed": counts.failed,
        "errored": counts.errored,
        "skipped": counts.skipped,
    })
}

fn assertion_counts_value(counts: AssertionCounts) -> Value {
    json!({
        "total": counts.total,
        "passed": counts.passed,
        "failed": counts.failed,
    })
}

fn step_diff_value(diff: &StepDiff) -> Value {
    json!({
        "phase": diff.phase,
        "step_number": diff.step_number,
        "baseline_name": diff.baseline_name,
        "candidate_name": diff.candidate_name,
        "baseline_status": diff.baseline_status,
        "candidate_status": diff.candidate_status,
        "baseline_duration_ms": diff.baseline_duration_ms,
        "candidate_duration_ms": diff.candidate_duration_ms,
        "duration_delta_ms": diff.duration_delta_ms,
        "baseline_assertions": diff.baseline_assertions.map(assertion_counts_value),
        "candidate_assertions": diff.candidate_assertions.map(assertion_counts_value),
        "candidate_error": diff.candidate_error,
    })
}

fn signed_usize_delta(before: usize, after: usize) -> i64 {
    let diff = i128::from(u64::try_from(after).unwrap_or(u64::MAX))
        - i128::from(u64::try_from(before).unwrap_or(u64::MAX));
    i64::try_from(diff).unwrap_or(if diff < 0 { i64::MIN } else { i64::MAX })
}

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

#[cfg(test)]
mod tests {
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
            text.stdout.contains("local-only: evidence is kept local only (external handle *** may hold unmanaged state)"),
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
}
