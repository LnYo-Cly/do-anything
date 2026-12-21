//! Renders `da compare` results.

use super::*;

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
