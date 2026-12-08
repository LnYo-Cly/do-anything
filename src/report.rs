//! An interactive, self-contained offline HTML report over recorded runs and sessions.
//!
//! Reads either:
//! - a recorded run or failure-bundle directory (one subdirectory per case with
//!   `meta.json` written last as the completeness marker and `report.json`), or
//! - an interactive exploration session directory (`.da/sessions/<id>/` with
//!   `state.json` and `steps.jsonl`), or a parent directory containing session
//!   and/or recorded-case subdirectories.
//!
//! Every user-supplied value that reaches the document is HTML-escaped and
//! scheme-neutralized (`://` → `&#58;//`). Screenshots are embedded as data URIs
//! only when their size and sharing rules allow it. One static inline `<script>`
//! provides offline timeline scrubbing, keyboard playback (`←`/`→`, `Space`,
//! `f`, `o`), SVG target-overlay toggling, and cross-layer detail tabs without
//! interpolating any untrusted data or making any network requests.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::core::output::{ReportSummary, SummaryCaseRow, render_report_summary_markdown};
use crate::core::paths;
use crate::exit::ExitCode;

/// Largest single screenshot embedded in a report.
pub const SINGLE_IMAGE_LIMIT: u64 = 2 * 1024 * 1024;
/// Largest total of screenshots embedded in one report.
pub const TOTAL_IMAGE_LIMIT: u64 = 10 * 1024 * 1024;

/// Bytes of a DOM snapshot shown before the rest is summarized.
const DOM_TEXT_LIMIT: usize = 64 * 1024;
/// Bytes of one other text evidence file shown in the report.
const EVIDENCE_TEXT_LIMIT: usize = 32 * 1024;
/// Log lines shown from one observation.
const MAX_LOG_LINES: usize = 200;

/// The offline policy carried by every report.
const CONTENT_SECURITY_POLICY: &str =
    "default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'unsafe-inline'";

/// A rendered report and the counts `da report` prints.
#[derive(Debug)]
pub struct Report {
    html: String,
    summary: ReportSummary,
    summary_rows: Vec<SummaryCaseRow>,
}

impl Report {
    /// The generated single-file document.
    pub fn html(&self) -> &str {
        &self.html
    }

    /// The counts and size of the document.
    pub fn summary(&self) -> &ReportSummary {
        &self.summary
    }

    /// Renders a concise Markdown summary suitable for PR comments and CI job summaries.
    pub fn summary_markdown(&self, report_link: Option<&str>) -> String {
        render_report_summary_markdown(&self.summary, &self.summary_rows, report_link)
    }

    /// Writes the document as UTF-8.
    pub fn write(&self, path: &Path) -> Result<(), ReportError> {
        fs::write(path, self.html.as_bytes()).map_err(|error| {
            ReportError::output(format!(
                "could not write the report `{}`: {error}",
                paths::display(path)
            ))
        })
    }
}

/// Derives a URL-safe ASCII slug for a case name used in `data-case-slug` deep links.
pub fn case_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_end_matches('-');
    if trimmed.is_empty() {
        "case".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// Returns the URL fragment that jumps directly to the last failed step of `case_index` (0-based).
pub fn failure_anchor(case_index: usize) -> String {
    format!("#case={}&step=last-error", case_index + 1)
}

/// Why a report could not be read or written.
#[derive(Debug)]
pub struct ReportError {
    message: String,
    exit_code: ExitCode,
}

impl ReportError {
    fn input(message: String) -> Self {
        Self {
            message,
            exit_code: ExitCode::Usage,
        }
    }

    fn output(message: String) -> Self {
        Self {
            message,
            exit_code: ExitCode::Environment,
        }
    }

    /// The message for standard error.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The exit code the command should return.
    pub fn exit_code(&self) -> ExitCode {
        self.exit_code
    }
}

impl std::fmt::Display for ReportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ReportError {}

/// Reads a record or session directory and renders its complete cases/sessions.
///
/// `shareable` suppresses every screenshot, as does a case whose `meta.json`
/// (or session state) marks `"local_only": true`.
pub fn build(directory: &Path, shareable: bool) -> Result<Report, ReportError> {
    let metadata = fs::metadata(directory).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ReportError::input(format!(
                "the record directory `{}` does not exist; run `da run --record <directory>` first, pass a completed `.da/failures/<run>` directory, or pass a `.da/sessions/<id>` session directory",
                paths::display(directory)
            ))
        } else {
            ReportError::input(format!(
                "could not read the record directory `{}`: {error}",
                paths::display(directory)
            ))
        }
    })?;
    if !metadata.is_dir() {
        return Err(ReportError::input(format!(
            "`{}` is not a directory",
            paths::display(directory)
        )));
    }

    let cases = read_cases(directory)?;
    if cases.is_empty() {
        return Err(ReportError::input(format!(
            "no complete case records or sessions in `{}`; every recorded case directory must contain `meta.json` (written last), or pass a session directory with `state.json`",
            paths::display(directory)
        )));
    }

    let mut budget = ImageBudget::default();
    let html = render_page(&cases, shareable, &mut budget);
    let summary = ReportSummary {
        cases: cases.len(),
        passed: cases
            .iter()
            .filter(|case| case.status() == "passed")
            .count(),
        failed: cases
            .iter()
            .filter(|case| case.status() == "failed")
            .count(),
        errored: cases
            .iter()
            .filter(|case| case.status() != "passed" && case.status() != "failed")
            .count(),
        steps: cases.iter().map(CaseRecord::steps).sum(),
        steps_skipped: cases.iter().map(CaseRecord::skipped_steps).sum(),
        images_embedded: budget.embedded,
        images_omitted: budget.omitted,
        bytes: html.len(),
    };
    let summary_rows: Vec<SummaryCaseRow> = cases
        .iter()
        .enumerate()
        .map(|(idx, case)| SummaryCaseRow {
            position: idx + 1,
            name: case.name(),
            file: case
                .report
                .get("file")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| paths::display(&case.directory)),
            status: case.status(),
            attempts: case
                .report
                .get("attempts")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(1),
            flaky: case
                .report
                .get("flaky")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            detail: case_record_detail(case),
        })
        .collect();
    Ok(Report {
        html,
        summary,
        summary_rows,
    })
}

fn case_record_detail(case: &CaseRecord) -> Option<String> {
    for key in ["steps", "finally"] {
        if let Some(steps) = case.report.get(key).and_then(Value::as_array) {
            for step in steps {
                if step.get("status").and_then(Value::as_str) == Some("skipped") {
                    continue;
                }
                let step_name = step.get("name").and_then(Value::as_str).unwrap_or("step");
                if let Some(msg) = step
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                {
                    let line = msg.lines().next().unwrap_or("").trim();
                    return Some(format!("{step_name}: {line}"));
                }
            }
        }
    }
    case.report
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(|msg| msg.lines().next().unwrap_or("").trim().to_string())
}

/// Aggregated model exploration telemetry across one case/session or the whole report.
#[derive(Debug, Default, Clone)]
struct ModelTelemetry {
    calls: usize,
    calls_by_action: BTreeMap<String, usize>,
    models: BTreeSet<String>,
    total_latency_ms: u64,
    max_latency_ms: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cached_tokens: u64,
    cache_creation_tokens: u64,
    reasoning_tokens: u64,
    has_usage: bool,
}

impl ModelTelemetry {
    fn merge(&mut self, other: &Self) {
        self.calls = self.calls.saturating_add(other.calls);
        for (action, count) in &other.calls_by_action {
            *self.calls_by_action.entry(action.clone()).or_insert(0) += *count;
        }
        for model in &other.models {
            self.models.insert(model.clone());
        }
        self.total_latency_ms = self.total_latency_ms.saturating_add(other.total_latency_ms);
        self.max_latency_ms = self.max_latency_ms.max(other.max_latency_ms);
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(other.cache_creation_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.has_usage |= other.has_usage;
    }

    fn collect_from_step(&mut self, step: &Value) {
        let Some(action) = step.get("name").and_then(Value::as_str) else {
            return;
        };
        // Only authoritative model diagnostic records (`model.*` / `model/*`)
        // contribute to aggregate telemetry; synthesized UI steps (`browser.*`,
        // `desktop.*`) may carry provenance fields copied from the model call
        // that chose them and must not be double-counted.
        if !is_model_diagnostic_action(action) {
            return;
        }
        let meta = extract_step_model_meta(step);
        let Some(meta) = meta else {
            return;
        };
        let call_count = model_call_count(action, step);
        self.calls = self.calls.saturating_add(call_count);
        *self.calls_by_action.entry(action.to_string()).or_insert(0) += call_count;
        if let Some(model) = meta.model {
            self.models.insert(model);
        }
        if let Some(lat) = meta.latency_ms {
            self.total_latency_ms = self.total_latency_ms.saturating_add(lat);
            let step_max = step
                .pointer("/result/max_model_latency_ms")
                .and_then(Value::as_u64)
                .unwrap_or(lat);
            self.max_latency_ms = self.max_latency_ms.max(step_max);
        }
        if let Some(usage) = meta.usage.as_ref() {
            let counts = parse_usage_counts(usage);
            if counts.any_present {
                self.has_usage = true;
                self.prompt_tokens = self.prompt_tokens.saturating_add(counts.prompt);
                self.completion_tokens = self.completion_tokens.saturating_add(counts.completion);
                self.total_tokens = self.total_tokens.saturating_add(counts.total);
                self.cached_tokens = self.cached_tokens.saturating_add(counts.cached);
                self.cache_creation_tokens = self
                    .cache_creation_tokens
                    .saturating_add(counts.cache_creation);
                self.reasoning_tokens = self.reasoning_tokens.saturating_add(counts.reasoning);
            }
        }
    }

    fn average_latency_ms(&self) -> u64 {
        if self.calls == 0 {
            0
        } else {
            self.total_latency_ms / u64::try_from(self.calls).unwrap_or(1)
        }
    }
}

fn is_model_diagnostic_action(action: &str) -> bool {
    action.starts_with("model.")
        || action.starts_with("model/")
        || action == "ai.judge"
        || action == "ai.extract"
}

fn model_call_count(action: &str, step: &Value) -> usize {
    if let Some(calls) = step
        .pointer("/result/model_calls")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
    {
        return calls;
    }
    if matches!(action, "model.act" | "model/act")
        && let Some(steps_taken) = step
            .pointer("/result/steps_taken")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
    {
        let status = step.pointer("/result/status").and_then(Value::as_str);
        return if status == Some("max_steps_exceeded") {
            steps_taken.max(1)
        } else {
            steps_taken.saturating_add(1)
        };
    }
    1
}

#[derive(Debug, Default)]
struct UsageCounts {
    prompt: u64,
    completion: u64,
    total: u64,
    cached: u64,
    cache_creation: u64,
    reasoning: u64,
    any_present: bool,
}

fn parse_usage_counts(usage: &Value) -> UsageCounts {
    let Some(obj) = usage.as_object() else {
        return UsageCounts::default();
    };
    let read_u64 = |keys: &[&str]| -> Option<u64> {
        for key in keys {
            if let Some(v) = obj.get(*key).and_then(Value::as_u64) {
                return Some(v);
            }
        }
        None
    };
    let prompt = read_u64(&["prompt_tokens", "input_tokens"]);
    let completion = read_u64(&["completion_tokens", "output_tokens"]);
    let total = read_u64(&["total_tokens"]);
    let cached = read_u64(&["cached_tokens", "cache_read_tokens"]).or_else(|| {
        obj.get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
    });
    let cache_creation = read_u64(&["cache_creation_tokens"]).or_else(|| {
        obj.get("prompt_tokens_details")
            .and_then(|d| d.get("cache_creation_tokens"))
            .and_then(Value::as_u64)
    });
    let reasoning = read_u64(&["reasoning_tokens"]).or_else(|| {
        obj.get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
    });

    let any_present = prompt.is_some()
        || completion.is_some()
        || total.is_some()
        || cached.is_some()
        || cache_creation.is_some()
        || reasoning.is_some();
    let p = prompt.unwrap_or(0);
    let c = completion.unwrap_or(0);
    let t = total.unwrap_or_else(|| p.saturating_add(c));
    UsageCounts {
        prompt: p,
        completion: c,
        total: t,
        cached: cached.unwrap_or(0),
        cache_creation: cache_creation.unwrap_or(0),
        reasoning: reasoning.unwrap_or(0),
        any_present,
    }
}

#[derive(Debug)]
struct StepModelMeta {
    model: Option<String>,
    latency_ms: Option<u64>,
    usage: Option<Value>,
    trace_id: Option<String>,
    confidence: Option<f64>,
}

fn extract_step_model_meta(step: &Value) -> Option<StepModelMeta> {
    let result = step.get("result");
    let model = step
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| result.and_then(|r| r.get("model")).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let latency_ms = step.get("latency_ms").and_then(Value::as_u64).or_else(|| {
        result
            .and_then(|r| r.get("latency_ms"))
            .and_then(Value::as_u64)
    });
    let usage = step
        .get("usage")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| {
            result
                .and_then(|r| r.get("usage"))
                .filter(|v| !v.is_null())
                .cloned()
        });
    let trace_id = step
        .get("trace_id")
        .and_then(Value::as_str)
        .or_else(|| {
            result
                .and_then(|r| r.get("trace_id"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let confidence = step.get("confidence").and_then(Value::as_f64).or_else(|| {
        result
            .and_then(|r| r.get("confidence"))
            .and_then(Value::as_f64)
    });

    if model.is_none()
        && latency_ms.is_none()
        && usage.is_none()
        && trace_id.is_none()
        && confidence.is_none()
    {
        return None;
    }
    Some(StepModelMeta {
        model,
        latency_ms,
        usage,
        trace_id,
        confidence,
    })
}

/// One complete case directory or interactive exploration session.
#[derive(Debug)]
struct CaseRecord {
    directory: PathBuf,
    meta: Value,
    report: Value,
    evidence: Vec<EvidenceFile>,
    step_traces: BTreeMap<(bool, usize), Vec<EvidenceFile>>,
    local_only: bool,
    local_only_reason: Option<String>,
    is_exploration: bool,
    telemetry: ModelTelemetry,
}

impl CaseRecord {
    fn name(&self) -> String {
        self.meta
            .get("case_name")
            .and_then(Value::as_str)
            .or_else(|| self.report.get("name").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| {
                self.directory
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "case".to_string())
            })
    }

    fn status(&self) -> String {
        self.report
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| self.meta.get("status").and_then(Value::as_str))
            .unwrap_or("unknown")
            .to_string()
    }

    fn step_count(&self, field: &str) -> usize {
        self.report
            .get(field)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    }

    fn steps(&self) -> usize {
        self.step_count("steps") + self.step_count("finally")
    }

    fn skipped_in(&self, field: &str) -> usize {
        self.report
            .get(field)
            .and_then(Value::as_array)
            .map_or(0, |steps| {
                steps
                    .iter()
                    .filter(|step| step.get("status").and_then(Value::as_str) == Some("skipped"))
                    .count()
            })
    }

    fn skipped_steps(&self) -> usize {
        self.skipped_in("steps") + self.skipped_in("finally")
    }

    fn meta_text(&self, field: &str) -> Option<String> {
        self.meta
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    /// Returns the most relevant `target_bounds` for case-level failure screenshots
    /// when per-step traces are absent: prefers the last failing/errored UI step,
    /// otherwise the last UI step with `target_bounds`.
    fn fallback_case_target_bounds(&self) -> Option<&Value> {
        let mut last_any: Option<&Value> = None;
        let mut last_failed: Option<&Value> = None;
        for field in ["steps", "finally"] {
            if let Some(steps) = self.report.get(field).and_then(Value::as_array) {
                for step in steps {
                    if let Some(bounds) = step.get("target_bounds").filter(|v| v.is_object()) {
                        last_any = Some(bounds);
                        let status = step
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if matches!(status, "failed" | "error") {
                            last_failed = Some(bounds);
                        }
                    }
                }
            }
        }
        last_failed.or(last_any)
    }
}

/// One file a session left in a case directory.
#[derive(Debug)]
struct EvidenceFile {
    group: String,
    name: String,
    path: PathBuf,
    len: u64,
    kind: EvidenceKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceKind {
    Image(&'static str),
    Dom,
    Text,
    Binary,
}

impl EvidenceFile {
    fn label(&self) -> String {
        format!("{}/{}", self.group, self.name)
    }
}

#[derive(Debug, Default)]
struct ImageBudget {
    total: u64,
    embedded: usize,
    omitted: usize,
}

impl ImageBudget {
    fn embed(&mut self, len: u64) -> Result<(), String> {
        if len > SINGLE_IMAGE_LIMIT {
            self.omitted += 1;
            return Err(format!(
                "{} bytes exceeds the 2 MiB single-image limit",
                thousands(len)
            ));
        }
        if self.total.saturating_add(len) > TOTAL_IMAGE_LIMIT {
            self.omitted += 1;
            return Err(
                "the 10 MiB total image budget was already used by earlier screenshots".to_string(),
            );
        }
        self.total += len;
        self.embedded += 1;
        Ok(())
    }

    fn omit(&mut self) {
        self.omitted += 1;
    }
}

/// Reads every complete recorded case (`meta.json`) or session (`state.json`).
fn read_cases(root: &Path) -> Result<Vec<CaseRecord>, ReportError> {
    if root.join("state.json").is_file() {
        return Ok(vec![read_session_record(root)?]);
    }
    if root.join("meta.json").is_file() && root.join("report.json").is_file() {
        return Ok(vec![read_recorded_case(root)?]);
    }

    let entries = fs::read_dir(root).map_err(|error| {
        ReportError::input(format!(
            "could not read the record directory `{}`: {error}",
            paths::display(root)
        ))
    })?;
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            ReportError::input(format!(
                "could not read an entry in `{}`: {error}",
                paths::display(root)
            ))
        })?;
        let path = entry.path();
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            && (path.join("meta.json").is_file() || path.join("state.json").is_file())
        {
            directories.push(path);
        }
    }
    directories.sort_by(|left, right| {
        match (case_position(left), case_position(right)) {
            (Some(left), Some(right)) => left.cmp(&right),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| left.file_name().cmp(&right.file_name()))
    });

    let mut cases = Vec::with_capacity(directories.len());
    for directory in directories {
        if directory.join("meta.json").is_file() {
            cases.push(read_recorded_case(&directory)?);
        } else if directory.join("state.json").is_file() {
            cases.push(read_session_record(&directory)?);
        }
    }
    Ok(cases)
}

fn read_recorded_case(directory: &Path) -> Result<CaseRecord, ReportError> {
    let meta = read_json(&directory.join("meta.json"))?;
    let report = read_json(&directory.join("report.json"))?;
    let local_only = meta
        .get("local_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let local_only_reason = meta
        .get("local_only_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .map(str::to_string);
    let evidence = read_evidence(directory)?;
    let step_traces = read_step_traces(directory)?;
    let telemetry = collect_report_telemetry(&report);
    let is_exploration = telemetry.calls > 0
        || meta
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k == "exploration");
    Ok(CaseRecord {
        directory: directory.to_path_buf(),
        meta,
        report,
        evidence,
        step_traces,
        local_only,
        local_only_reason,
        is_exploration,
        telemetry,
    })
}

fn read_session_record(directory: &Path) -> Result<CaseRecord, ReportError> {
    let state = read_json(&directory.join("state.json"))?;
    let session_id = state
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            directory
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "session".to_string())
        });

    let steps_path = directory.join("steps.jsonl");
    let mut step_values = Vec::new();
    let mut has_failed = false;
    let mut has_error = false;
    let mut total_duration_ms = 0_u64;

    if steps_path.is_file() {
        let content = fs::read_to_string(&steps_path).map_err(|error| {
            ReportError::input(format!(
                "could not read `{}`: {error}",
                paths::display(&steps_path)
            ))
        })?;
        for (line_idx, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let raw: Value = serde_json::from_str(trimmed).map_err(|error| {
                ReportError::input(format!(
                    "`{}` line {} is not valid JSON: {error}",
                    paths::display(&steps_path),
                    line_idx + 1
                ))
            })?;
            let status = raw
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("passed");
            match status {
                "failed" => has_failed = true,
                "error" => has_error = true,
                _ => {}
            }
            let duration_ms = raw.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
            total_duration_ms = total_duration_ms.saturating_add(duration_ms);

            let mut step = Map::new();
            step.insert(
                "name".to_string(),
                json!(raw.get("action").and_then(Value::as_str).unwrap_or("step")),
            );
            step.insert("status".to_string(), json!(status));
            step.insert("duration_ms".to_string(), json!(duration_ms));
            if let Some(args) = raw.get("raw_args") {
                step.insert("args".to_string(), args.clone());
            }
            if let Some(result) = raw.get("result")
                && !result.is_null()
            {
                step.insert("result".to_string(), result.clone());
            }
            if let Some(tb) = raw.get("target_bounds")
                && !tb.is_null()
            {
                step.insert("target_bounds".to_string(), tb.clone());
            }
            if let Some(save) = raw.get("save").and_then(Value::as_object)
                && !save.is_empty()
            {
                step.insert("saved".to_string(), Value::Object(save.clone()));
            }
            if let Some(err_text) = raw.get("error").and_then(Value::as_str) {
                step.insert(
                    "error".to_string(),
                    json!({
                        "kind": if status == "failed" { "assertion" } else { "execution" },
                        "message": err_text,
                    }),
                );
            }
            for key in [
                "model",
                "latency_ms",
                "usage",
                "trace_id",
                "confidence",
                "used_ref",
                "synthesized_locator",
                "fragile",
            ] {
                if let Some(val) = raw.get(key)
                    && !val.is_null()
                {
                    step.insert(key.to_string(), val.clone());
                }
            }
            step_values.push(Value::Object(step));
        }
    }

    let status = if has_error {
        "error"
    } else if has_failed {
        "failed"
    } else {
        "passed"
    };

    let (local_only, local_only_reason) = detect_session_local_only(&state);

    let mut meta = json!({
        "kind": "exploration",
        "case_name": format!("Session {session_id}"),
        "suite": "exploration",
        "status": status,
        "local_only": local_only,
    });
    if let Some(reason) = &local_only_reason {
        meta["local_only_reason"] = json!(reason);
    }
    if let Some(model_cfg) = state
        .get("model")
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
    {
        meta["configured_model"] = json!(model_cfg);
    }

    let report = json!({
        "name": format!("Session {session_id}"),
        "status": status,
        "duration_ms": total_duration_ms,
        "steps": step_values,
        "finally": [],
    });

    let mut evidence = read_evidence(directory)?;
    evidence.extend(read_session_root_images(directory)?);
    let step_traces = read_step_traces(directory)?;
    let telemetry = collect_report_telemetry(&report);

    Ok(CaseRecord {
        directory: directory.to_path_buf(),
        meta,
        report,
        evidence,
        step_traces,
        local_only,
        local_only_reason,
        is_exploration: true,
        telemetry,
    })
}

fn detect_session_local_only(state: &Value) -> (bool, Option<String>) {
    if state
        .get("local_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let reason = state
            .get("local_only_reason")
            .and_then(Value::as_str)
            .map(str::to_string);
        return (true, reason);
    }
    if let Some(handles) = state.get("handles").and_then(Value::as_object) {
        let mut reasons = Vec::new();
        for (kind, handle) in handles {
            if let Some(reason) = handle
                .get("local_only_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                reasons.push(reason.to_string());
                continue;
            }
            if handle
                .get("connect")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                reasons.push(format!("{kind} attached to an external browser endpoint"));
            } else if handle
                .get("profile_name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                reasons.push(format!("{kind} used a persistent local profile"));
            }
        }
        if !reasons.is_empty() {
            return (true, Some(reasons.join("; ")));
        }
    }
    (false, None)
}

fn read_session_root_images(directory: &Path) -> Result<Vec<EvidenceFile>, ReportError> {
    let entries = fs::read_dir(directory).map_err(|error| {
        ReportError::input(format!(
            "could not read the session directory `{}`: {error}",
            paths::display(directory)
        ))
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            ReportError::input(format!(
                "could not read an entry in `{}`: {error}",
                paths::display(directory)
            ))
        })?;
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let path = entry.path();
        if let Some(mime) = image_mime(&path) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            files.push(EvidenceFile {
                group: "session".to_string(),
                name,
                path,
                len,
                kind: EvidenceKind::Image(mime),
            });
        }
    }
    files.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(files)
}

fn collect_report_telemetry(report: &Value) -> ModelTelemetry {
    let mut telemetry = ModelTelemetry::default();
    for field in ["steps", "finally"] {
        if let Some(steps) = report.get(field).and_then(Value::as_array) {
            for step in steps {
                telemetry.collect_from_step(step);
            }
        }
    }
    telemetry
}

fn read_json(path: &Path) -> Result<Value, ReportError> {
    let text = fs::read_to_string(path).map_err(|error| {
        ReportError::input(format!(
            "could not read `{}`: {error}",
            paths::display(path)
        ))
    })?;
    serde_json::from_str(&text).map_err(|error| {
        ReportError::input(format!(
            "`{}` is not valid JSON: {error}",
            paths::display(path)
        ))
    })
}

fn case_position(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let digits = name.split('-').next()?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn read_evidence(case: &Path) -> Result<Vec<EvidenceFile>, ReportError> {
    read_evidence_groups(case, &["trace"])
}

fn read_step_traces(
    case: &Path,
) -> Result<BTreeMap<(bool, usize), Vec<EvidenceFile>>, ReportError> {
    let mut traces = BTreeMap::new();
    let trace_root = case.join("trace");
    if !trace_root.is_dir() {
        return Ok(traces);
    }
    for (is_finally, phase_name) in [(false, "steps"), (true, "finally")] {
        let phase_dir = trace_root.join(phase_name);
        if !phase_dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&phase_dir).map_err(|error| {
            ReportError::input(format!(
                "could not read the trace directory `{}`: {error}",
                paths::display(&phase_dir)
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                ReportError::input(format!(
                    "could not read a trace entry in `{}`: {error}",
                    paths::display(&phase_dir)
                ))
            })?;
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let Some(step_index) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<usize>().ok())
            else {
                continue;
            };
            let files = read_evidence_groups(&entry.path(), &[])?;
            if !files.is_empty() {
                traces.insert((is_finally, step_index), files);
            }
        }
    }
    Ok(traces)
}

fn read_evidence_groups(
    parent: &Path,
    skip_dirs: &[&str],
) -> Result<Vec<EvidenceFile>, ReportError> {
    let entries = fs::read_dir(parent).map_err(|error| {
        ReportError::input(format!(
            "could not read the case directory `{}`: {error}",
            paths::display(parent)
        ))
    })?;
    let mut groups = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            ReportError::input(format!(
                "could not read an entry in `{}`: {error}",
                paths::display(parent)
            ))
        })?;
        let name = entry.file_name();
        if skip_dirs.iter().any(|skip| name == *skip) {
            continue;
        }
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            groups.push(entry.path());
        }
    }
    groups.sort();

    let mut files = Vec::new();
    for group in groups {
        let group_name = group
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "evidence".to_string());
        let entries = fs::read_dir(&group).map_err(|error| {
            ReportError::input(format!(
                "could not read the evidence directory `{}`: {error}",
                paths::display(&group)
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                ReportError::input(format!(
                    "could not read an evidence entry in `{}`: {error}",
                    paths::display(&group)
                ))
            })?;
            if !entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let len = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            let kind = if let Some(mime) = image_mime(&path) {
                EvidenceKind::Image(mime)
            } else if name == "dom.html" {
                EvidenceKind::Dom
            } else if is_text_name(&name) {
                EvidenceKind::Text
            } else {
                EvidenceKind::Binary
            };
            files.push(EvidenceFile {
                group: group_name.clone(),
                name,
                path,
                len,
                kind,
            });
        }
    }
    files.sort_by(|left, right| {
        left.group
            .cmp(&right.group)
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(files)
}

fn image_mime(path: &Path) -> Option<&'static str> {
    let mut file = File::open(path).ok()?;
    let mut header = [0_u8; 12];
    let read = file.read(&mut header).ok()?;
    let header = &header[..read];
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if header.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Parses PNG pixel dimensions from an in-memory PNG buffer (IHDR chunk).
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width > 0 && height > 0 {
        Some((width, height))
    } else {
        None
    }
}

fn is_text_name(name: &str) -> bool {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "txt" | "log" | "html" | "htm" | "json" | "md" | "csv"
    )
}

fn render_page(cases: &[CaseRecord], shareable: bool, budget: &mut ImageBudget) -> String {
    let mut html = String::with_capacity(64 * 1024);
    html.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    html.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    let _ = writeln!(
        html,
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{CONTENT_SECURITY_POLICY}\">"
    );
    html.push_str("<title>da run evidence report</title>\n<style>\n");
    html.push_str(STYLE);
    html.push_str(TRACE_STYLE);
    html.push_str(INTERACTIVE_STYLE);
    html.push_str("</style>\n</head>\n<body>\n<main>\n<header class=\"hero\">\n");

    let mut total_telemetry = ModelTelemetry::default();
    let any_exploration = cases.iter().any(|case| case.is_exploration);
    let any_deterministic = cases.iter().any(|case| !case.is_exploration);
    for case in cases {
        total_telemetry.merge(&case.telemetry);
    }

    html.push_str("<div class=\"hero-top\"><p class=\"eyebrow\">da evidence report</p>");
    if any_exploration && any_deterministic {
        html.push_str(
            "<span class=\"mode-badge exploration\">Mixed: Exploration + 0-token Deterministic Replay</span>",
        );
    } else if any_exploration {
        html.push_str("<span class=\"mode-badge exploration\">Exploration Run (da session)</span>");
    } else {
        html.push_str(
            "<span class=\"mode-badge deterministic\">Deterministic Replay · 0 tokens (da run)</span>",
        );
    }
    html.push_str("</div>\n<h1>Run evidence</h1>\n");

    if shareable {
        html.push_str(
            "<p class=\"lede\">This report is shareable: screenshots are not embedded. It is one self-contained offline HTML file with zero network requests.</p>\n",
        );
    } else {
        html.push_str(
            "<p class=\"lede\">Self-contained offline replay viewer with step frames, target overlays, and cross-layer evidence. Makes no network requests. Keys: <kbd>&larr;</kbd>/<kbd>&rarr;</kbd> step, <kbd>Space</kbd> play/pause, <kbd>z</kbd> zoom, <kbd>o</kbd> overlays, <kbd>f</kbd> failures only.</p>\n",
        );
    }

    html.push_str("<div class=\"metrics\">\n");
    let passed = cases
        .iter()
        .filter(|case| case.status() == "passed")
        .count();
    let failed = cases
        .iter()
        .filter(|case| case.status() == "failed")
        .count();
    let errored = cases.len() - passed - failed;
    let steps: usize = cases.iter().map(CaseRecord::steps).sum();
    let skipped: usize = cases.iter().map(CaseRecord::skipped_steps).sum();
    metric(&mut html, &cases.len().to_string(), "cases");
    metric(&mut html, &passed.to_string(), "passed");
    metric(&mut html, &failed.to_string(), "failed");
    metric(&mut html, &errored.to_string(), "errors");
    metric(&mut html, &steps.to_string(), "steps");
    metric(&mut html, &skipped.to_string(), "skipped steps");
    html.push_str("</div>\n");

    if total_telemetry.calls > 0 {
        render_telemetry_summary(&mut html, &total_telemetry, "Model exploration telemetry");
    }
    html.push_str("</header>\n");

    for (index, case) in cases.iter().enumerate() {
        render_case(&mut html, index, case, shareable, budget);
    }

    html.push_str("<footer class=\"footer\">Generated by <code>da report</code>. ");
    html.push_str(
        "Every recorded case contained <code>meta.json</code> (or session <code>state.json</code>). ",
    );
    html.push_str(
        "Screenshots are embedded only when the size and sharing rules allow it.</footer>\n",
    );
    html.push_str("</main>\n<script>\n");
    html.push_str(VIEWER_SCRIPT);
    html.push_str("\n</script>\n</body>\n</html>\n");
    html
}

fn metric(html: &mut String, value: &str, label: &str) {
    let _ = writeln!(
        html,
        "<div class=\"metric\"><strong>{}</strong><span>{}</span></div>",
        escape_text(value),
        escape_text(label)
    );
}

fn render_telemetry_summary(html: &mut String, telemetry: &ModelTelemetry, heading: &str) {
    let _ = writeln!(
        html,
        "<section class=\"telemetry-panel\" aria-label=\"{}\">\n<div class=\"telemetry-head\"><h3>{}</h3><span class=\"note\">Exploration-only · <code>da run</code> replays stay 0-token deterministic</span></div>\n<div class=\"telemetry-grid\">",
        escape_text(heading),
        escape_text(heading),
    );
    metric(html, &telemetry.calls.to_string(), "model calls");
    metric(
        html,
        &format!("{} ms", thousands(telemetry.total_latency_ms)),
        "total model latency",
    );
    metric(
        html,
        &format!(
            "{} / {} ms",
            thousands(telemetry.average_latency_ms()),
            thousands(telemetry.max_latency_ms)
        ),
        "avg / max latency",
    );
    if telemetry.has_usage {
        metric(html, &thousands(telemetry.total_tokens), "total tokens");
        metric(
            html,
            &format!(
                "{} / {}",
                thousands(telemetry.prompt_tokens),
                thousands(telemetry.completion_tokens)
            ),
            "prompt / completion",
        );
        let cache_label = if telemetry.reasoning_tokens > 0 {
            format!(
                "{} cached · {} reasoning",
                thousands(telemetry.cached_tokens),
                thousands(telemetry.reasoning_tokens)
            )
        } else if telemetry.cache_creation_tokens > 0 {
            format!(
                "{} read · {} write",
                thousands(telemetry.cached_tokens),
                thousands(telemetry.cache_creation_tokens)
            )
        } else {
            thousands(telemetry.cached_tokens)
        };
        metric(html, &cache_label, "cache / reasoning tokens");
    }
    html.push_str("</div>\n");

    if !telemetry.models.is_empty() || !telemetry.calls_by_action.is_empty() {
        html.push_str("<p class=\"chips telemetry-chips\">");
        for model in &telemetry.models {
            let _ = write!(html, "<span>model: {}</span>", escape_text(model));
        }
        for (action, count) in &telemetry.calls_by_action {
            let _ = write!(html, "<span>{}: {}</span>", escape_text(action), count);
        }
        html.push_str("</p>\n");
    }
    html.push_str("</section>\n");
}

fn render_case(
    html: &mut String,
    index: usize,
    case: &CaseRecord,
    shareable: bool,
    budget: &mut ImageBudget,
) {
    let status = case.status();
    let status_class = status_class(&status);
    let case_id = format!("case-{}", index + 1);
    let slug = case_slug(&case.name());
    let main_steps = case
        .report
        .get("steps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let finally_steps = case
        .report
        .get("finally")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total_steps = main_steps.len() + finally_steps.len();
    let case_mode_cls = if total_steps > 0 { " focus-mode" } else { "" };
    let _ = write!(
        html,
        "<section class=\"case{case_mode_cls}\" id=\"{case_id}\" data-case-id=\"{case_id}\" data-case-index=\"{index}\" data-case-slug=\"{slug}\" data-case-status=\"{}\">\n<header class=\"case-head\">\n<div class=\"status {status_class}\">{}</div>\n<div class=\"case-title\"><h2>{}</h2>\n",
        escape_text(&status),
        escape_text(&status.to_uppercase()),
        escape_text(&case.name())
    );
    let mut chips = Vec::new();
    if case.is_exploration {
        chips.push("exploration run".to_string());
    } else {
        chips.push("deterministic da run · 0 tokens".to_string());
    }
    let attempts = case
        .report
        .get("attempts")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let is_flaky = case
        .report
        .get("flaky")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_flaky {
        chips.push(format!("flaky · passed on attempt {attempts}"));
    } else if attempts > 1 {
        chips.push(format!("{attempts} attempts"));
    }
    for field in ["project", "suite", "layer", "configured_model"] {
        if let Some(value) = case.meta_text(field) {
            chips.push(escape_text(&format!("{field}: {value}")));
        }
    }
    if let Some(tags) = case.meta.get("tags").and_then(Value::as_array) {
        for tag in tags.iter().filter_map(Value::as_str) {
            chips.push(escape_text(&format!("tag: {tag}")));
        }
    }
    if case.local_only {
        chips.push("local_only".to_string());
    }
    if !chips.is_empty() {
        html.push_str("<p class=\"chips\">");
        for chip in chips {
            let _ = write!(html, "<span>{chip}</span>");
        }
        html.push_str("</p>");
    }
    html.push_str("</div></header>\n");

    if case.local_only {
        let detail = case
            .local_only_reason
            .as_deref()
            .unwrap_or("session used unmanaged external state");
        let _ = writeln!(
            html,
            "<p class=\"note\"><strong>Local-only evidence:</strong> kept local only ({}).</p>",
            escape_text(detail)
        );
    }

    if case.telemetry.calls > 0 {
        render_telemetry_summary(html, &case.telemetry, "Session / case model telemetry");
    }

    if let Some(problem) = case.report.get("error").and_then(Value::as_object) {
        html.push_str("<p class=\"problem\"><strong>Case problem:</strong> ");
        html.push_str(&escape_text(&problem_text(problem)));
        html.push_str("</p>\n");
    }
    if let Some(close_errors) = case.report.get("close_errors").and_then(Value::as_array)
        && !close_errors.is_empty()
    {
        html.push_str("<div class=\"problem\"><strong>Close errors:</strong><ul>");
        for error in close_errors.iter().filter_map(Value::as_str) {
            let _ = write!(html, "<li>{}</li>", escape_text(error));
        }
        html.push_str("</ul></div>\n");
    }

    if total_steps > 0 {
        html.push_str("<div class=\"replay-workspace\">\n<div class=\"replay-main\">\n");
        render_replay_stage(html, main_steps, finally_steps);
        render_timeline_bar(html, main_steps, finally_steps);
        html.push_str("</div>\n<aside class=\"replay-sidebar\">\n");
        render_step_list_panel(html, main_steps, finally_steps);
        html.push_str("<div class=\"steps-wrap\">\n");
        if !main_steps.is_empty() {
            html.push_str("<div class=\"steps\">\n");
            for (position, step) in main_steps.iter().enumerate() {
                render_step(
                    html, false, position, position, step, case, shareable, budget,
                );
            }
            html.push_str("</div>\n");
        }
        if !finally_steps.is_empty() {
            html.push_str("<div class=\"steps finally\"><h3>Cleanup (finally)</h3>\n");
            for (position, step) in finally_steps.iter().enumerate() {
                render_step(
                    html,
                    true,
                    position,
                    main_steps.len() + position,
                    step,
                    case,
                    shareable,
                    budget,
                );
            }
            html.push_str("</div>\n");
        }
        html.push_str("</div>\n</aside>\n</div>\n");
    } else if case.report.get("steps").and_then(Value::as_array).is_some() {
        html.push_str("<p class=\"note\">This case recorded no steps.</p>\n");
    }

    render_case_evidence(html, case, shareable, budget);
    html.push_str("</section>\n");
}

#[derive(Debug, Clone, Copy)]
struct TargetFocus {
    x_pct: f64,
    y_pct: f64,
    zoomable: bool,
}

fn extract_target_focus_with_fallback(
    bounds: &Value,
    fallback_dims: Option<(u32, u32)>,
) -> Option<TargetFocus> {
    let (vw, vh) = bounds
        .get("viewport")
        .and_then(|vp| {
            let w = vp.get("width").and_then(Value::as_f64)?;
            let h = vp.get("height").and_then(Value::as_f64)?;
            (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some((w, h))
        })
        .or_else(|| fallback_dims.map(|(w, h)| (f64::from(w), f64::from(h))))?;
    if !vw.is_finite() || !vh.is_finite() || vw <= 0.0 || vh <= 0.0 {
        return None;
    }

    if let (Some(from), Some(to)) = (bounds.get("from"), bounds.get("to"))
        && let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
            from.get("x").and_then(Value::as_f64),
            from.get("y").and_then(Value::as_f64),
            to.get("x").and_then(Value::as_f64),
            to.get("y").and_then(Value::as_f64),
        )
        && fx.is_finite()
        && fy.is_finite()
        && tx.is_finite()
        && ty.is_finite()
    {
        return Some(TargetFocus {
            x_pct: ((tx / vw) * 100.0).clamp(0.0, 100.0),
            y_pct: ((ty / vh) * 100.0).clamp(0.0, 100.0),
            zoomable: false,
        });
    }

    let (px, py) = bounds
        .get("point")
        .and_then(|p| {
            Some((
                p.get("x").and_then(Value::as_f64)?,
                p.get("y").and_then(Value::as_f64)?,
            ))
        })
        .or_else(|| {
            let x = bounds.get("x").and_then(Value::as_f64)?;
            let y = bounds.get("y").and_then(Value::as_f64)?;
            let w = bounds.get("width").and_then(Value::as_f64).unwrap_or(0.0);
            let h = bounds.get("height").and_then(Value::as_f64).unwrap_or(0.0);
            Some((x + w / 2.0, y + h / 2.0))
        })?;

    if !px.is_finite() || !py.is_finite() {
        return None;
    }

    Some(TargetFocus {
        x_pct: ((px / vw) * 100.0).clamp(0.0, 100.0),
        y_pct: ((py / vh) * 100.0).clamp(0.0, 100.0),
        zoomable: true,
    })
}

fn duration_track_weight(duration_ms: u64) -> u64 {
    let scaled = 12.0 + ((duration_ms as f64) + 1.0).log10() * 24.0;
    scaled.round().clamp(12.0, 120.0) as u64
}

fn step_action_kind(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".click")
        || lower.ends_with("/click")
        || lower.ends_with(".tap")
        || lower.ends_with(".tap_on")
        || lower.ends_with(".long_press")
    {
        "click"
    } else if lower.ends_with(".type")
        || lower.ends_with(".fill")
        || lower.ends_with(".input_text")
        || lower.ends_with("/type")
        || lower.ends_with("/fill")
    {
        "type"
    } else if lower.ends_with(".drag") || lower.ends_with("/drag") || lower.ends_with(".swipe") {
        "drag"
    } else if lower.ends_with(".hover") || lower.ends_with("/hover") {
        "hover"
    } else if lower.ends_with(".select") || lower.ends_with("/select") {
        "select"
    } else if lower.ends_with(".press") || lower.ends_with("/press") {
        "press"
    } else if lower.ends_with(".scroll") || lower.ends_with("/scroll") {
        "scroll"
    } else if lower.ends_with(".open") || lower.ends_with(".goto") || lower.ends_with(".launch") {
        "open"
    } else if lower.ends_with(".wait") {
        "wait"
    } else if lower.ends_with(".read") || lower.ends_with(".snapshot") || lower.ends_with(".dump") {
        "read"
    } else {
        "step"
    }
}

fn compact_text(raw: &str, max_chars: usize) -> String {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        if let Some(ch) = chars.next() {
            out.push(ch);
        } else {
            return out;
        }
    }
    if chars.next().is_some() {
        out.push_str("...");
    }
    out
}

fn strip_scheme(url: &str) -> &str {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
}

fn locator_label(args: &Map<String, Value>, include_text: bool) -> Option<(String, bool)> {
    for key in ["name", "label", "placeholder"] {
        if let Some(s) = args.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some((compact_text(s, 44), true));
        }
    }
    if include_text
        && let Some(s) = args.get("text").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        return Some((compact_text(s, 44), true));
    }
    if let Some(s) = args.get("testid").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        return Some((compact_text(s, 44), true));
    }
    if let Some(s) = args.get("css").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        return Some((compact_text(s, 40), false));
    }
    if let Some(s) = args.get("ref").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        return Some((format!("ref {}", compact_text(s, 16)), false));
    }
    if let Some(at) = args.get("at").and_then(Value::as_object)
        && let (Some(x), Some(y)) = (
            at.get("x").and_then(Value::as_f64),
            at.get("y").and_then(Value::as_f64),
        )
    {
        return Some((
            format!("({}, {})", format_svg_num(x), format_svg_num(y)),
            false,
        ));
    }
    if let Some(s) = args.get("role").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        return Some((compact_text(s, 24), false));
    }
    None
}

fn android_locator_label(args: Option<&Map<String, Value>>) -> Option<(String, bool)> {
    let args = args?;
    let nth_suffix = args
        .get("nth")
        .and_then(Value::as_u64)
        .map_or_else(String::new, |idx| format!(" [{idx}]"));
    for key in ["text", "contains", "content_desc"] {
        if let Some(s) = args.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            if nth_suffix.is_empty() {
                return Some((compact_text(s, 44), true));
            }
            return Some((format!("\"{}\"{nth_suffix}", compact_text(s, 40)), false));
        }
    }
    for key in ["resource_id", "class"] {
        if let Some(s) = args.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            let short = if key == "class" {
                s.trim().rsplit('.').next().unwrap_or(s.trim())
            } else {
                s.trim()
            };
            return Some((format!("{}{nth_suffix}", compact_text(short, 40)), false));
        }
    }
    None
}

fn first_png_header_dims(files: &[EvidenceFile]) -> Option<(u32, u32)> {
    let file = files
        .iter()
        .find(|f| matches!(f.kind, EvidenceKind::Image("image/png")))?;
    let mut f = File::open(&file.path).ok()?;
    let mut header = [0_u8; 24];
    f.read_exact(&mut header).ok()?;
    png_dimensions(&header)
}

fn format_target(target: (String, bool)) -> String {
    if target.1 {
        format!("\"{}\"", target.0)
    } else {
        target.0
    }
}

fn first_assertion_summary(step: &Value) -> Option<String> {
    let first = step.get("assertions").and_then(Value::as_array)?.first()?;
    let cmp = first
        .get("comparison")
        .and_then(Value::as_str)
        .unwrap_or("matches");
    let expected = first.get("expected")?;
    let val = match expected {
        Value::String(s) if !s.trim().is_empty() => format!("\"{}\"", compact_text(s, 36)),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    Some(format!("Check {cmp} {val}"))
}

fn summarize_step(step: &Value) -> String {
    let name = step.get("name").and_then(Value::as_str).unwrap_or("step");
    let args = step.get("args").and_then(Value::as_object);

    match name {
        "browser.open" | "browser.goto" => {
            if let Some(url) = args.and_then(|a| a.get("url")).and_then(Value::as_str)
                && !url.trim().is_empty()
            {
                return format!("Open {}", compact_text(strip_scheme(url.trim()), 56));
            }
            "Open page".to_string()
        }
        "browser.click" | "desktop.click" => {
            if let Some(target) = args.and_then(|a| locator_label(a, true)) {
                format!("Click {}", format_target(target))
            } else {
                "Click".to_string()
            }
        }
        "browser.type" | "browser.fill" | "desktop.type" => {
            let typed = args
                .and_then(|a| a.get("text").or_else(|| a.get("value")))
                .and_then(Value::as_str)
                .map(|s| compact_text(s, 32))
                .filter(|s| !s.is_empty());
            let target = args.and_then(|a| locator_label(a, false));
            match (typed, target) {
                (Some(val), Some(tgt)) => format!("Type \"{val}\" into {}", format_target(tgt)),
                (Some(val), None) => format!("Type \"{val}\""),
                (None, Some(tgt)) => format!("Type into {}", format_target(tgt)),
                (None, None) => "Type text".to_string(),
            }
        }
        "browser.drag" | "desktop.drag" => {
            let from = args
                .and_then(|a| a.get("from"))
                .and_then(Value::as_object)
                .and_then(|o| locator_label(o, true))
                .map(format_target);
            let to = args
                .and_then(|a| a.get("to"))
                .and_then(Value::as_object)
                .and_then(|o| locator_label(o, true))
                .map(format_target);
            match (from, to) {
                (Some(f), Some(t)) => format!("Drag {f} -> {t}"),
                _ => "Drag".to_string(),
            }
        }
        "browser.hover" => {
            if let Some(target) = args.and_then(|a| locator_label(a, true)) {
                format!("Hover {}", format_target(target))
            } else {
                "Hover".to_string()
            }
        }
        "browser.select" => {
            let opt = args
                .and_then(|a| a.get("label").or_else(|| a.get("value")))
                .and_then(Value::as_str)
                .map(|s| compact_text(s, 32))
                .filter(|s| !s.is_empty());
            match opt {
                Some(val) => format!("Select \"{val}\""),
                None => "Select option".to_string(),
            }
        }
        "browser.press" | "desktop.press" => {
            if let Some(key) = args.and_then(|a| a.get("key")).and_then(Value::as_str)
                && !key.trim().is_empty()
            {
                return format!("Press {}", compact_text(key, 24));
            }
            "Press key".to_string()
        }
        "browser.scroll" => {
            if let Some(dir) = args
                .and_then(|a| a.get("direction"))
                .and_then(Value::as_str)
            {
                format!("Scroll {}", compact_text(dir, 20))
            } else if let Some(target) = args.and_then(|a| locator_label(a, true)) {
                format!("Scroll to {}", format_target(target))
            } else {
                "Scroll".to_string()
            }
        }
        "browser.wait" => {
            if let Some(text) = args.and_then(|a| a.get("text")).and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                return format!("Wait for \"{}\"", compact_text(text, 40));
            }
            if let Some(target) = args.and_then(|a| locator_label(a, false)) {
                return format!("Wait for {}", format_target(target));
            }
            if let Some(ms) = args.and_then(|a| a.get("ms")).and_then(Value::as_u64) {
                return format!("Wait {ms} ms");
            }
            "Wait".to_string()
        }
        "browser.read" => {
            if let Some(check) = first_assertion_summary(step) {
                return check;
            }
            if let Some(target) = args.and_then(|a| locator_label(a, true)) {
                format!("Read {}", format_target(target))
            } else {
                "Read page".to_string()
            }
        }
        "browser.snapshot" => "Capture page snapshot".to_string(),
        "browser.screenshot" | "android.screenshot" | "desktop.screenshot" => {
            "Capture screenshot".to_string()
        }
        "android.launch" => {
            if let Some(pkg) = args
                .and_then(|a| a.get("package").or_else(|| a.get("activity")))
                .and_then(Value::as_str)
                && !pkg.trim().is_empty()
            {
                return format!("Launch {}", compact_text(pkg.trim(), 48));
            }
            "Launch app".to_string()
        }
        "android.tap" => {
            if let Some(a) = args
                && let (Some(x), Some(y)) = (
                    a.get("x").and_then(Value::as_f64),
                    a.get("y").and_then(Value::as_f64),
                )
            {
                return format!("Tap ({}, {})", format_svg_num(x), format_svg_num(y));
            }
            "Tap screen".to_string()
        }
        "android.tap_on" => {
            if let Some(target) = android_locator_label(args) {
                format!("Tap {}", format_target(target))
            } else {
                "Tap element".to_string()
            }
        }
        "android.swipe" => {
            if let Some(a) = args
                && let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
                    a.get("from_x").and_then(Value::as_f64),
                    a.get("from_y").and_then(Value::as_f64),
                    a.get("to_x").and_then(Value::as_f64),
                    a.get("to_y").and_then(Value::as_f64),
                )
            {
                return format!(
                    "Swipe ({}, {}) -> ({}, {})",
                    format_svg_num(fx),
                    format_svg_num(fy),
                    format_svg_num(tx),
                    format_svg_num(ty)
                );
            }
            "Swipe".to_string()
        }
        "android.input_text" => {
            if let Some(val) = args
                .and_then(|a| a.get("text"))
                .and_then(Value::as_str)
                .map(|s| compact_text(s, 32))
                .filter(|s| !s.is_empty())
            {
                return format!("Type \"{val}\"");
            }
            "Type text".to_string()
        }
        "android.press" => {
            if let Some(key) = args.and_then(|a| a.get("key")).and_then(Value::as_str)
                && !key.trim().is_empty()
            {
                return format!("Press {}", compact_text(key, 24));
            }
            "Press key".to_string()
        }
        "android.wait" => {
            if let Some(target) = android_locator_label(args) {
                return format!("Wait for {}", format_target(target));
            }
            if let Some(ms) = args.and_then(|a| a.get("ms")).and_then(Value::as_u64) {
                return format!("Wait {ms} ms");
            }
            "Wait".to_string()
        }
        "android.read" => {
            if let Some(check) = first_assertion_summary(step) {
                return check;
            }
            if let Some(target) = android_locator_label(args) {
                format!("Read {}", format_target(target))
            } else {
                "Read element".to_string()
            }
        }
        "android.dump" => {
            if let Some(target) = android_locator_label(args) {
                format!("Dump {}", format_target(target))
            } else {
                "Dump UI tree".to_string()
            }
        }
        "android.devices" => "List Android devices".to_string(),
        "android.stop" => {
            if let Some(pkg) = args.and_then(|a| a.get("package")).and_then(Value::as_str)
                && !pkg.trim().is_empty()
            {
                return format!("Stop {}", compact_text(pkg.trim(), 48));
            }
            "Stop app".to_string()
        }
        "android.clear" => {
            if let Some(pkg) = args.and_then(|a| a.get("package")).and_then(Value::as_str)
                && !pkg.trim().is_empty()
            {
                return format!("Clear data {}", compact_text(pkg.trim(), 44));
            }
            "Clear app data".to_string()
        }
        "android.forward" => {
            let reverse = args
                .and_then(|a| a.get("reverse"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let remove = args
                .and_then(|a| a.get("remove"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let local = args.and_then(|a| a.get("local")).and_then(Value::as_str);
            let remote = args.and_then(|a| a.get("remote")).and_then(Value::as_str);
            match (reverse, remove, local, remote) {
                (true, true, _, Some(r)) => format!("Remove reverse {r}"),
                (false, true, Some(l), _) => format!("Remove forward {l}"),
                (true, false, Some(l), Some(r)) => format!("Reverse {r} -> {l}"),
                (false, false, Some(l), Some(r)) => format!("Forward {l} -> {r}"),
                _ => "Port forward".to_string(),
            }
        }
        "android.long_press" => {
            if let Some(target) = android_locator_label(args) {
                format!("Long press {}", format_target(target))
            } else if let Some(a) = args
                && let (Some(x), Some(y)) = (
                    a.get("x").and_then(Value::as_f64),
                    a.get("y").and_then(Value::as_f64),
                )
            {
                format!("Long press ({}, {})", format_svg_num(x), format_svg_num(y))
            } else {
                "Long press".to_string()
            }
        }
        "http.request" => {
            let method = args
                .and_then(|a| a.get("method"))
                .and_then(Value::as_str)
                .unwrap_or("GET");
            if let Some(url) = args.and_then(|a| a.get("url")).and_then(Value::as_str)
                && !url.trim().is_empty()
            {
                return format!(
                    "{} {}",
                    method.to_ascii_uppercase(),
                    compact_text(strip_scheme(url.trim()), 48)
                );
            }
            name.to_string()
        }
        "db.query" => {
            if let Some(sql) = args.and_then(|a| a.get("sql")).and_then(Value::as_str)
                && !sql.trim().is_empty()
            {
                return format!("Query: {}", compact_text(sql, 48));
            }
            "Query database".to_string()
        }
        "cli.run" => {
            if let Some(cmd) = args.and_then(|a| a.get("command")).and_then(Value::as_str)
                && !cmd.trim().is_empty()
            {
                let bin = Path::new(cmd)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(cmd);
                return format!("Run {}", compact_text(bin, 40));
            }
            "Run command".to_string()
        }
        "model.act" | "model/act" => {
            if let Some(goal) = args.and_then(|a| a.get("goal")).and_then(Value::as_str)
                && !goal.trim().is_empty()
            {
                return format!("Model: {}", compact_text(goal, 48));
            }
            name.to_string()
        }
        "model.select_ref" | "model/select_ref" => {
            if let Some(query) = args.and_then(|a| a.get("query")).and_then(Value::as_str)
                && !query.trim().is_empty()
            {
                return format!("Model select: {}", compact_text(query, 44));
            }
            name.to_string()
        }
        "model.locate" | "model/locate" => {
            if let Some(query) = args.and_then(|a| a.get("query")).and_then(Value::as_str)
                && !query.trim().is_empty()
            {
                return format!("Model locate: {}", compact_text(query, 44));
            }
            name.to_string()
        }
        "model.judge" | "model/judge" => {
            if let Some(rubric) = args.and_then(|a| a.get("rubric")).and_then(Value::as_str)
                && !rubric.trim().is_empty()
            {
                return format!("Model check: {}", compact_text(rubric, 44));
            }
            name.to_string()
        }
        "ai.judge" => {
            if let Some(rubric) = args.and_then(|a| a.get("rubric")).and_then(Value::as_str)
                && !rubric.trim().is_empty()
            {
                return format!("AI judge: {}", compact_text(rubric, 44));
            }
            name.to_string()
        }
        "ai.extract" => {
            if let Some(query) = args.and_then(|a| a.get("query")).and_then(Value::as_str)
                && !query.trim().is_empty()
            {
                return format!("AI extract: {}", compact_text(query, 44));
            }
            name.to_string()
        }
        _ => compact_text(name, 64),
    }
}

fn render_replay_stage(html: &mut String, main_steps: &[Value], finally_steps: &[Value]) {
    let first = main_steps.first().or_else(|| finally_steps.first());
    let first_summary = first.map(summarize_step).unwrap_or_default();
    let first_tag = if !main_steps.is_empty() { "#1" } else { "F1" };
    let first_dur = first
        .and_then(|s| s.get("duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    html.push_str("<div class=\"replay-stage\" data-role=\"stage\">\n");
    html.push_str("<div class=\"stage-viewport\" data-role=\"stage-viewport\">\n");
    html.push_str(
        "<button type=\"button\" class=\"stage-live-badge\" data-action=\"play\" data-role=\"live-badge\" title=\"Play or pause replay (Space)\"><svg class=\"live-ring-icon\" viewBox=\"0 0 16 16\" aria-hidden=\"true\"><circle cx=\"8\" cy=\"8\" r=\"6.2\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.2\" stroke-dasharray=\"2.1 1.6\"/><circle cx=\"8\" cy=\"8\" r=\"3.4\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.4\"/><circle cx=\"8\" cy=\"8\" r=\"1.4\" fill=\"currentColor\"/></svg><span data-role=\"live-label\">LIVE</span></button>\n",
    );
    html.push_str(
        "<span class=\"stage-fallback-tag\" data-role=\"fallback-tag\" hidden>Previous frame</span>\n",
    );
    html.push_str("<div class=\"stage-zoom\" data-role=\"stage-zoom\">\n");
    html.push_str("<img class=\"stage-img\" data-role=\"stage-img\" alt=\"Active step frame\">\n");
    html.push_str("<div class=\"stage-overlay-host\" data-role=\"stage-overlay\"></div>\n");
    html.push_str(
        "<div class=\"stage-ripple\" data-role=\"stage-ripple\" aria-hidden=\"true\"></div>\n",
    );
    html.push_str(
        "<svg class=\"stage-cursor\" data-role=\"stage-cursor\" viewBox=\"0 0 24 24\" aria-hidden=\"true\"><path d=\"M5.5 3.2L18.4 12.1L12.6 13.3L15.3 19.3L12.9 20.4L10.2 14.4L5.5 18.2Z\"/></svg>\n",
    );
    html.push_str("</div>\n");
    html.push_str(
        "<div class=\"stage-placeholder\" data-role=\"stage-placeholder\" hidden>No screenshot recorded for this step</div>\n",
    );
    let _ = writeln!(
        html,
        "<div class=\"stage-caption\" data-role=\"stage-caption\"><span class=\"stage-step-tag\" data-role=\"stage-step-tag\">{first_tag}</span><span class=\"stage-summary\" data-role=\"stage-summary\">{}</span><span class=\"stage-meta\" data-role=\"stage-meta\">{} ms</span></div>",
        escape_text(&first_summary),
        thousands(first_dur)
    );
    html.push_str("</div>\n</div>\n");
}

fn render_timeline_bar(html: &mut String, main_steps: &[Value], finally_steps: &[Value]) {
    let total = main_steps.len() + finally_steps.len();
    html.push_str(
        "<div class=\"timeline-bar\" role=\"region\" aria-label=\"Step timeline playback\">\n",
    );
    html.push_str("<div class=\"timeline-controls\">");
    html.push_str("<button type=\"button\" class=\"tl-btn\" data-action=\"prev\" title=\"Previous step (Left Arrow)\">&larr; Prev</button>");
    html.push_str("<button type=\"button\" class=\"tl-btn tl-btn-primary\" data-action=\"play\" aria-pressed=\"false\" title=\"Play or pause replay (Space)\">Play</button>");
    html.push_str("<button type=\"button\" class=\"tl-btn\" data-action=\"next\" title=\"Next step (Right Arrow)\">Next &rarr;</button>");
    let _ = write!(
        html,
        "<span class=\"tl-counter\" data-role=\"counter\">Step 1 / {total}</span>"
    );
    html.push_str("<button type=\"button\" class=\"tl-btn\" data-action=\"cycle-speed\" title=\"Playback speed\">1x</button>");
    html.push_str("<button type=\"button\" class=\"tl-btn active\" data-action=\"toggle-zoom\" aria-pressed=\"true\" title=\"Toggle auto-zoom on target (z)\">Zoom: ON (z)</button>");
    html.push_str("<button type=\"button\" class=\"tl-btn active\" data-action=\"toggle-overlays\" aria-pressed=\"true\" title=\"Toggle target overlays (o)\">Overlays: ON (o)</button>");
    html.push_str("<button type=\"button\" class=\"tl-btn\" data-action=\"filter-failed\" aria-pressed=\"false\" title=\"Show only failed, errored, or warned steps (f)\">Failures only (f)</button>");
    html.push_str("<button type=\"button\" class=\"tl-btn\" data-action=\"toggle-focus\" aria-pressed=\"false\" title=\"Switch between replay view and all steps\">All steps</button>");
    html.push_str("</div>\n");

    html.push_str(
        "<div class=\"duration-track\" data-role=\"duration-track\" aria-label=\"Step durations\">",
    );
    for (idx, step) in main_steps.iter().enumerate() {
        render_duration_segment(html, idx, false, idx, step);
    }
    for (idx, step) in finally_steps.iter().enumerate() {
        render_duration_segment(html, main_steps.len() + idx, true, idx, step);
    }
    html.push_str("</div>\n");
    html.push_str("<div class=\"filmstrip\" data-role=\"filmstrip\" aria-label=\"Frames (hover to scrub)\" hidden></div>\n");
    html.push_str("<p class=\"note tl-empty\" data-role=\"empty-filter\" hidden>No failed, errored, or warned steps in this case.</p>\n</div>\n");
}

fn render_duration_segment(
    html: &mut String,
    global_idx: usize,
    is_finally: bool,
    local_idx: usize,
    step: &Value,
) {
    let status = step
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let duration = step.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
    let weight = duration_track_weight(duration);
    let failed = is_step_attention_worthy(step, status);
    let summary = summarize_step(step);
    let prefix = if is_finally {
        format!("F{}", local_idx + 1)
    } else {
        format!("#{}", local_idx + 1)
    };
    let active = if global_idx == 0 { " active" } else { "" };
    let title = format!("{prefix} {summary} ({} ms)", thousands(duration));
    let _ = write!(
        html,
        "<button type=\"button\" class=\"track-seg {}{active}\" data-step-idx=\"{global_idx}\" data-status=\"{}\" data-failed=\"{failed}\" style=\"flex:{weight} 1 0\" title=\"{}\" aria-label=\"{}\"></button>",
        status_class(status),
        status_class(status),
        escape_text(&title),
        escape_text(&title),
    );
}

fn render_step_list_panel(html: &mut String, main_steps: &[Value], finally_steps: &[Value]) {
    let total = main_steps.len() + finally_steps.len();
    html.push_str("<div class=\"step-list-panel\">\n");
    let _ = writeln!(
        html,
        "<div class=\"step-list-head\"><span>Steps ({total})</span><span class=\"step-list-hint\">Hover frames or click a step</span></div>"
    );
    html.push_str("<div class=\"timeline-strip\" role=\"tablist\" aria-label=\"Steps\">");
    for (idx, step) in main_steps.iter().enumerate() {
        render_timeline_pill(html, idx, false, idx, step);
    }
    for (idx, step) in finally_steps.iter().enumerate() {
        render_timeline_pill(html, main_steps.len() + idx, true, idx, step);
    }
    html.push_str("</div>\n</div>\n");
}

fn render_timeline_pill(
    html: &mut String,
    global_idx: usize,
    is_finally: bool,
    local_idx: usize,
    step: &Value,
) {
    let status = step
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = step.get("name").and_then(Value::as_str).unwrap_or("step");
    let duration = step.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
    let summary = summarize_step(step);
    let failed = is_step_attention_worthy(step, status);
    let prefix = if is_finally {
        format!("F{}", local_idx + 1)
    } else {
        format!("#{}", local_idx + 1)
    };
    let active = if global_idx == 0 { " active" } else { "" };
    let title = format!("{prefix} {summary} [{name}] · {} ms", thousands(duration));
    let _ = write!(
        html,
        "<button type=\"button\" class=\"tl-pill {}{active}\" data-step-idx=\"{global_idx}\" data-status=\"{}\" data-failed=\"{failed}\" title=\"{}\"><span class=\"tl-dot\" aria-hidden=\"true\"></span><span class=\"tl-num\">{prefix}</span><span class=\"tl-name\">{}</span><span class=\"tl-dur\">{} ms</span></button>",
        status_class(status),
        status_class(status),
        escape_text(&title),
        escape_text(&summary),
        thousands(duration),
    );
}

fn is_step_attention_worthy(step: &Value, status: &str) -> bool {
    matches!(status, "failed" | "error")
        || step
            .get("fragile")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || step
            .get("assertions")
            .and_then(Value::as_array)
            .is_some_and(|list| {
                list.iter()
                    .any(|a| !a.get("passed").and_then(Value::as_bool).unwrap_or(true))
            })
}

#[allow(clippy::too_many_arguments)]
fn render_step(
    html: &mut String,
    is_finally: bool,
    position: usize,
    global_idx: usize,
    step: &Value,
    case: &CaseRecord,
    shareable: bool,
    budget: &mut ImageBudget,
) {
    let status = step
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = step.get("name").and_then(Value::as_str).unwrap_or("step");
    let duration = step.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
    let summary = summarize_step(step);
    let action_kind = step_action_kind(name);
    let failed = is_step_attention_worthy(step, status);
    let active_cls = if global_idx == 0 { " active" } else { "" };
    let step_tag = if is_finally {
        format!("F{}", position + 1)
    } else {
        format!("#{}", position + 1)
    };
    let target_bounds = step.get("target_bounds").filter(|v| v.is_object());
    let fallback_dims = target_bounds
        .filter(|b| b.get("viewport").is_none())
        .and_then(|_| {
            case.step_traces
                .get(&(is_finally, position))
                .and_then(|files| first_png_header_dims(files))
        });
    let focus_attrs = target_bounds
        .and_then(|b| extract_target_focus_with_fallback(b, fallback_dims))
        .map_or_else(String::new, |f| {
            format!(
                " data-focus-x=\"{:.2}\" data-focus-y=\"{:.2}\" data-zoomable=\"{}\"",
                f.x_pct, f.y_pct, f.zoomable
            )
        });
    let _ = write!(
        html,
        "<article class=\"step {}{active_cls}\" data-step-idx=\"{global_idx}\" data-step-tag=\"{step_tag}\" data-status=\"{}\" data-failed=\"{failed}\" data-duration=\"{duration}\" data-action-kind=\"{action_kind}\" data-summary=\"{}\"{focus_attrs}>\n<header class=\"step-head\">\n<span class=\"step-index\">{step_tag}</span><h3>{}</h3>",
        status_class(status),
        status_class(status),
        escape_text(&summary),
        escape_text(&summary),
    );
    if summary != name {
        let _ = write!(
            html,
            "<code class=\"step-action\">{}</code>",
            escape_text(name)
        );
    }
    let _ = write!(
        html,
        "<span class=\"status {}\">{}</span><span class=\"duration\">{} ms</span>",
        status_class(status),
        escape_text(&status.to_uppercase()),
        thousands(duration)
    );
    if step.get("healed").and_then(Value::as_bool).unwrap_or(false) {
        html.push_str("<span class=\"chip-warn\">healed</span>");
    }
    if step
        .get("fragile")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        html.push_str("<span class=\"chip-warn\">fragile</span>");
    }
    if let Some(ref_id) = step.get("used_ref").and_then(Value::as_str) {
        let _ = write!(
            html,
            "<span class=\"chip-meta\">ref: {}</span>",
            escape_text(ref_id)
        );
    }
    let overlays_dismissed = step
        .get("overlays_dismissed")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty());
    if let Some(dismissals) = overlays_dismissed {
        let chip_label = if dismissals.len() == 1 {
            dismissals[0]
                .get("rule")
                .and_then(Value::as_str)
                .map_or_else(|| "overlay".to_string(), |rule| format!("overlay: {rule}"))
        } else {
            format!("{} overlays", dismissals.len())
        };
        let _ = write!(
            html,
            "<span class=\"chip-meta\">{}</span>",
            escape_text(&chip_label)
        );
    }
    html.push_str("\n</header>\n");

    if let Some(dismissals) = overlays_dismissed {
        html.push_str("<div class=\"card overlay-audit\"><h4>Overlays dismissed</h4><ul>");
        for dismissal in dismissals {
            let rule = dismissal
                .get("rule")
                .and_then(Value::as_str)
                .unwrap_or("overlay");
            let ok = dismissal
                .get("dismissed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dur = dismissal
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let state = if ok { "dismissed" } else { "failed" };
            let _ = write!(
                html,
                "<li><code>{}</code> — {} ({} ms)",
                escape_text(rule),
                state,
                thousands(dur)
            );
            if let Some(err) = dismissal.get("error").and_then(Value::as_str) {
                let _ = write!(html, ": {}", escape_text(err));
            }
            html.push_str("</li>");
        }
        html.push_str("</ul></div>\n");
    }

    if let Some(problem) = step.get("error").and_then(Value::as_object) {
        html.push_str("<p class=\"problem\">");
        html.push_str(&escape_text(&problem_text(problem)));
        html.push_str("</p>\n");
    }

    if let Some(bounds) = target_bounds {
        render_target_bounds_summary(html, bounds);
    }

    let assertions = step
        .get("assertions")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    let saved = step
        .get("saved")
        .and_then(Value::as_object)
        .filter(|s| !s.is_empty());
    let result = step.get("result").filter(|v| !v.is_null());
    let has_observed = result
        .and_then(|r| r.get("observed"))
        .and_then(Value::as_object)
        .is_some_and(|o| !o.is_empty());
    let has_data_layer = result.is_some_and(|r| {
        (r.get("headers").is_some_and(Value::is_object) && r.get("status").is_some())
            || (r.get("rows").and_then(Value::as_array).is_some()
                && r.get("columns").and_then(Value::as_array).is_some())
            || (r.get("exit_code").is_some()
                && (r.get("stdout").is_some() || r.get("stderr").is_some()))
    });
    let model_meta = extract_step_model_meta(step);
    let trace_files = case.step_traces.get(&(is_finally, position));
    let has_args = step.get("args").is_some_and(|a| !a.is_null());
    let has_raw = has_args || result.is_some();

    let mut available_tabs: Vec<(&'static str, &'static str)> = Vec::new();
    if assertions.is_some() {
        available_tabs.push(("assertions", "Assertions"));
    }
    if has_observed {
        available_tabs.push(("observed", "Observed"));
    }
    if has_data_layer || saved.is_some() {
        available_tabs.push(("data", "Data"));
    }
    if model_meta.is_some() {
        available_tabs.push(("model", "Model"));
    }
    if trace_files.is_some() {
        available_tabs.push(("trace", "Trace / Visual"));
    }
    if has_raw {
        available_tabs.push(("raw", "Raw"));
    }

    if available_tabs.len() > 1 {
        html.push_str("<div class=\"step-tabs\" role=\"tablist\">");
        html.push_str(
            "<button type=\"button\" class=\"tab-btn active\" data-tab=\"all\">All</button>",
        );
        for (id, label) in &available_tabs {
            let _ = write!(
                html,
                "<button type=\"button\" class=\"tab-btn\" data-tab=\"{id}\">{label}</button>"
            );
        }
        html.push_str("</div>\n");
    }

    if let Some(meta) = &model_meta {
        html.push_str("<div class=\"tab-panel\" data-tab-panel=\"model\">\n");
        render_step_model_card(html, meta);
        html.push_str("</div>\n");
    }

    if let Some(assertions) = assertions {
        html.push_str("<div class=\"tab-panel\" data-tab-panel=\"assertions\">\n");
        render_assertions(html, assertions);
        html.push_str("</div>\n");
    }

    if let Some(saved) = saved {
        html.push_str("<div class=\"tab-panel\" data-tab-panel=\"data\">\n");
        html.push_str("<div class=\"card saved\"><h4>Saved variables</h4><div class=\"table-wrap\"><table><thead><tr><th>Name</th><th>Value</th></tr></thead><tbody>");
        for (var_name, var_val) in saved {
            let _ = write!(
                html,
                "<tr><td><code>{}</code></td><td><code>{}</code></td></tr>",
                escape_text(var_name),
                escape_text(&display_value(var_val))
            );
        }
        html.push_str("</tbody></table></div></div>\n</div>\n");
    }

    if let Some(result) = result {
        if has_data_layer {
            html.push_str(
                "<div class=\"tab-panel\" data-tab-panel=\"data\">\n<div class=\"layers\">\n",
            );
            render_http(html, result);
            render_db(html, result);
            render_cli(html, result);
            html.push_str("</div>\n</div>\n");
        }
        if has_observed {
            html.push_str(
                "<div class=\"tab-panel\" data-tab-panel=\"observed\">\n<div class=\"layers\">\n",
            );
            render_observations(html, result);
            html.push_str("</div>\n</div>\n");
        }
    }

    if let Some(trace_files) = trace_files {
        html.push_str("<div class=\"tab-panel\" data-tab-panel=\"trace\">\n");
        render_evidence_files(
            html,
            trace_files,
            case,
            shareable,
            budget,
            target_bounds,
            EvidenceHeadings {
                images: "Step screenshots",
                doms: "Step DOM snapshots",
                texts: "Step text evidence",
                binaries: "Step binary evidence",
                wrapper_class: "step-evidence",
            },
        );
        html.push_str("</div>\n");
    }

    if has_raw {
        html.push_str("<div class=\"tab-panel\" data-tab-panel=\"raw\">\n");
        if let Some(args) = step.get("args")
            && !args.is_null()
        {
            html.push_str("<details class=\"raw\"><summary>Resolved arguments</summary><pre>");
            html.push_str(&escape_text(&pretty(args)));
            html.push_str("</pre></details>\n");
        }
        if let Some(result) = result {
            html.push_str("<details class=\"raw\"><summary>Raw step result</summary><pre>");
            html.push_str(&escape_text(&pretty(result)));
            html.push_str("</pre></details>\n");
        }
        html.push_str("</div>\n");
    }

    html.push_str("</article>\n");
}

fn render_step_model_card(html: &mut String, meta: &StepModelMeta) {
    html.push_str("<div class=\"card model-card\"><h4>Model telemetry</h4><p class=\"chips\">");
    if let Some(model) = &meta.model {
        let _ = write!(html, "<span>model: {}</span>", escape_text(model));
    }
    if let Some(lat) = meta.latency_ms {
        let _ = write!(html, "<span>latency: {} ms</span>", thousands(lat));
    }
    if let Some(conf) = meta.confidence {
        let _ = write!(html, "<span>confidence: {:.2}</span>", conf);
    }
    if let Some(tid) = &meta.trace_id {
        let _ = write!(html, "<span>trace: {}</span>", escape_text(tid));
    }
    if let Some(usage) = &meta.usage {
        let c = parse_usage_counts(usage);
        if c.any_present {
            let _ = write!(
                html,
                "<span>tokens: {} (in {}, out {}, cached {})</span>",
                thousands(c.total),
                thousands(c.prompt),
                thousands(c.completion),
                thousands(c.cached),
            );
            if c.reasoning > 0 {
                let _ = write!(html, "<span>reasoning: {}</span>", thousands(c.reasoning));
            }
        }
    }
    html.push_str("</p></div>\n");
}

fn render_target_bounds_summary(html: &mut String, bounds: &Value) {
    let mut parts = Vec::new();
    if let (Some(from), Some(to)) = (bounds.get("from"), bounds.get("to"))
        && let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
            from.get("x").and_then(Value::as_f64),
            from.get("y").and_then(Value::as_f64),
            to.get("x").and_then(Value::as_f64),
            to.get("y").and_then(Value::as_f64),
        )
    {
        parts.push(format!(
            "drag ({}, {}) &rarr; ({}, {})",
            format_svg_num(fx),
            format_svg_num(fy),
            format_svg_num(tx),
            format_svg_num(ty)
        ));
    } else {
        if let (Some(x), Some(y), Some(w), Some(h)) = (
            bounds.get("x").and_then(Value::as_f64),
            bounds.get("y").and_then(Value::as_f64),
            bounds.get("width").and_then(Value::as_f64),
            bounds.get("height").and_then(Value::as_f64),
        ) && (w > 0.0 || h > 0.0)
        {
            parts.push(format!(
                "box ({}, {}, {}&times;{})",
                format_svg_num(x),
                format_svg_num(y),
                format_svg_num(w),
                format_svg_num(h)
            ));
        }
        if let Some(pt) = bounds.get("point")
            && let (Some(px), Some(py)) = (
                pt.get("x").and_then(Value::as_f64),
                pt.get("y").and_then(Value::as_f64),
            )
        {
            parts.push(format!(
                "point ({}, {})",
                format_svg_num(px),
                format_svg_num(py)
            ));
        }
    }
    if let Some(vp) = bounds.get("viewport")
        && let (Some(vw), Some(vh)) = (
            vp.get("width").and_then(Value::as_u64),
            vp.get("height").and_then(Value::as_u64),
        )
    {
        parts.push(format!("viewport {vw}&times;{vh}"));
    }
    if !parts.is_empty() {
        let _ = writeln!(
            html,
            "<p class=\"target-meta\"><strong>Target geometry:</strong> {}</p>",
            parts.join(" &middot; ")
        );
    }
}

/// Renders an HTML5 inline SVG overlay for `target_bounds` over a screenshot.
///
/// Omits any XML namespace URL so the document stays free of cleartext URL schemes.
fn render_target_bounds_svg(html: &mut String, bounds: &Value, fallback_dims: Option<(u32, u32)>) {
    let vp = bounds
        .get("viewport")
        .and_then(|v| {
            let w = v.get("width").and_then(Value::as_u64)?;
            let h = v.get("height").and_then(Value::as_u64)?;
            (w > 0 && h > 0).then_some((w as f64, h as f64))
        })
        .or_else(|| fallback_dims.map(|(w, h)| (f64::from(w), f64::from(h))));
    let Some((vw, vh)) = vp else {
        return;
    };
    if !vw.is_finite() || !vh.is_finite() || vw <= 0.0 || vh <= 0.0 {
        return;
    }

    let _ = write!(
        html,
        "<svg class=\"shot-overlay\" viewBox=\"0 0 {} {}\" preserveAspectRatio=\"none\" aria-hidden=\"true\">",
        format_svg_num(vw),
        format_svg_num(vh),
    );

    let r_ring = (vw.min(vh) * 0.018).clamp(8.0, 22.0);
    let r_dot = (r_ring * 0.34).clamp(3.0, 7.0);
    let cross = r_ring * 0.85;

    if let (Some(from), Some(to)) = (bounds.get("from"), bounds.get("to"))
        && let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
            from.get("x").and_then(Value::as_f64),
            from.get("y").and_then(Value::as_f64),
            to.get("x").and_then(Value::as_f64),
            to.get("y").and_then(Value::as_f64),
        )
        && fx.is_finite()
        && fy.is_finite()
        && tx.is_finite()
        && ty.is_finite()
    {
        if let Some(fb) = bounds.get("from_bounds") {
            render_svg_rect(html, fb, "tb-box tb-drag-from");
        }
        if let Some(tb) = bounds.get("to_bounds") {
            render_svg_rect(html, tb, "tb-box tb-drag-to");
        }
        let _ = write!(
            html,
            "<line class=\"tb-drag-line\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/>",
            format_svg_num(fx),
            format_svg_num(fy),
            format_svg_num(tx),
            format_svg_num(ty),
        );
        let dx = tx - fx;
        let dy = ty - fy;
        let dist = dx.hypot(dy);
        if dist > 1.0 {
            let head_len = (r_ring * 1.1).min(dist * 0.4);
            let head_w = head_len * 0.55;
            let ux = dx / dist;
            let uy = dy / dist;
            let bx = tx - ux * head_len;
            let by = ty - uy * head_len;
            let p1x = bx - uy * head_w;
            let p1y = by + ux * head_w;
            let p2x = bx + uy * head_w;
            let p2y = by - ux * head_w;
            let _ = write!(
                html,
                "<polygon class=\"tb-drag-arrow\" points=\"{},{} {},{} {},{}\"/>",
                format_svg_num(tx),
                format_svg_num(ty),
                format_svg_num(p1x),
                format_svg_num(p1y),
                format_svg_num(p2x),
                format_svg_num(p2y),
            );
        }
        let _ = write!(
            html,
            "<circle class=\"tb-drag-start\" cx=\"{}\" cy=\"{}\" r=\"{}\"/>",
            format_svg_num(fx),
            format_svg_num(fy),
            format_svg_num(r_dot * 1.3),
        );
        let _ = write!(
            html,
            "<circle class=\"tb-ring\" cx=\"{}\" cy=\"{}\" r=\"{}\"/><circle class=\"tb-dot\" cx=\"{}\" cy=\"{}\" r=\"{}\"/>",
            format_svg_num(tx),
            format_svg_num(ty),
            format_svg_num(r_ring),
            format_svg_num(tx),
            format_svg_num(ty),
            format_svg_num(r_dot),
        );
    } else {
        render_svg_rect(html, bounds, "tb-box");
        let point = bounds
            .get("point")
            .and_then(|p| {
                Some((
                    p.get("x").and_then(Value::as_f64)?,
                    p.get("y").and_then(Value::as_f64)?,
                ))
            })
            .or_else(|| {
                let x = bounds.get("x").and_then(Value::as_f64)?;
                let y = bounds.get("y").and_then(Value::as_f64)?;
                let w = bounds.get("width").and_then(Value::as_f64).unwrap_or(0.0);
                let h = bounds.get("height").and_then(Value::as_f64).unwrap_or(0.0);
                Some((x + w / 2.0, y + h / 2.0))
            });
        if let Some((px, py)) = point
            && px.is_finite()
            && py.is_finite()
        {
            let _ = write!(
                html,
                "<circle class=\"tb-ring\" cx=\"{}\" cy=\"{}\" r=\"{}\"/><circle class=\"tb-dot\" cx=\"{}\" cy=\"{}\" r=\"{}\"/><line class=\"tb-cross\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/><line class=\"tb-cross\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/>",
                format_svg_num(px),
                format_svg_num(py),
                format_svg_num(r_ring),
                format_svg_num(px),
                format_svg_num(py),
                format_svg_num(r_dot),
                format_svg_num(px - cross),
                format_svg_num(py),
                format_svg_num(px + cross),
                format_svg_num(py),
                format_svg_num(px),
                format_svg_num(py - cross),
                format_svg_num(px),
                format_svg_num(py + cross),
            );
        }
    }

    html.push_str("</svg>");
}

fn render_svg_rect(html: &mut String, rect: &Value, class: &str) {
    let Some(x) = rect.get("x").and_then(Value::as_f64) else {
        return;
    };
    let Some(y) = rect.get("y").and_then(Value::as_f64) else {
        return;
    };
    let Some(w) = rect.get("width").and_then(Value::as_f64) else {
        return;
    };
    let Some(h) = rect.get("height").and_then(Value::as_f64) else {
        return;
    };
    if !x.is_finite()
        || !y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || (w <= 0.0 && h <= 0.0)
    {
        return;
    }
    let _ = write!(
        html,
        "<rect class=\"{class}\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"3\"/>",
        format_svg_num(x),
        format_svg_num(y),
        format_svg_num(w.max(0.0)),
        format_svg_num(h.max(0.0)),
    );
}

fn format_svg_num(value: f64) -> String {
    if !value.is_finite() {
        return "0".to_string();
    }
    let rounded = (value * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 1e-9 {
        format!("{}", rounded.round() as i64)
    } else {
        format!("{rounded:.2}")
    }
}

fn render_assertions(html: &mut String, assertions: &[Value]) {
    if assertions.is_empty() {
        return;
    }
    html.push_str("<div class=\"card assertions\"><h4>Assertions</h4><div class=\"table-wrap\"><table><thead><tr><th>Result</th><th>Path</th><th>Comparison</th><th>Expected</th><th>Actual</th><th>Message</th></tr></thead><tbody>");
    for assertion in assertions {
        let passed = assertion
            .get("passed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let _ = write!(
            html,
            "<tr><td><span class=\"assert {}\">{}</span></td><td><code>{}</code></td><td>{}</td><td><code>{}</code></td><td><code>{}</code></td><td>{}</td></tr>",
            if passed { "pass" } else { "fail" },
            if passed { "PASS" } else { "FAIL" },
            escape_text(assertion.get("path").and_then(Value::as_str).unwrap_or("")),
            escape_text(
                assertion
                    .get("comparison")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            escape_text(&json_or_missing(assertion.get("expected"))),
            escape_text(&json_or_missing(assertion.get("actual"))),
            escape_text(
                assertion
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            )
        );
    }
    html.push_str("</tbody></table></div></div>\n");
}

fn render_http(html: &mut String, result: &Value) {
    if !result.get("headers").is_some_and(Value::is_object) || result.get("status").is_none() {
        return;
    }
    html.push_str("<div class=\"card\"><h4>HTTP response</h4>");
    let _ = write!(
        html,
        "<p class=\"status-line\">Status <strong>{}</strong></p>",
        escape_text(&display_value(result.get("status").unwrap_or(&Value::Null)))
    );
    if let Some(headers) = result.get("headers").and_then(Value::as_object) {
        html.push_str("<div class=\"table-wrap\"><table><thead><tr><th>Header</th><th>Value</th></tr></thead><tbody>");
        for (name, value) in headers {
            let _ = write!(
                html,
                "<tr><td><code>{}</code></td><td>{}</td></tr>",
                escape_text(name),
                escape_text(&display_value(value))
            );
        }
        html.push_str("</tbody></table></div>");
    }
    if let Some(body) = result.get("body") {
        html.push_str("<details open><summary>Response body</summary><pre>");
        html.push_str(&escape_text(&pretty(body)));
        html.push_str("</pre></details>");
    }
    html.push_str("</div>\n");
}

fn render_db(html: &mut String, result: &Value) {
    let Some(rows) = result.get("rows").and_then(Value::as_array) else {
        return;
    };
    let Some(columns) = result.get("columns").and_then(Value::as_array) else {
        return;
    };
    html.push_str("<div class=\"card\"><h4>DB query</h4>");
    let row_count = result
        .get("row_count")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| u64::try_from(rows.len()).unwrap_or(u64::MAX));
    let truncated = result
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let _ = write!(
        html,
        "<p class=\"note\">{} row{}; truncated: {}</p>",
        row_count,
        if row_count == 1 { "" } else { "s" },
        if truncated { "yes" } else { "no" }
    );
    if rows.is_empty() {
        html.push_str("<p class=\"note\">No rows returned.</p>");
    } else {
        html.push_str("<div class=\"table-wrap\"><table><thead><tr>");
        for column in columns {
            let _ = write!(html, "<th>{}</th>", escape_text(&display_value(column)));
        }
        html.push_str("</tr></thead><tbody>");
        for row in rows {
            html.push_str("<tr>");
            for column in columns {
                let cell = row
                    .as_object()
                    .and_then(|object| object.get(display_value(column).as_str()))
                    .unwrap_or(&Value::Null);
                let _ = write!(
                    html,
                    "<td><code>{}</code></td>",
                    escape_text(&display_value(cell))
                );
            }
            html.push_str("</tr>");
        }
        html.push_str("</tbody></table></div>");
    }
    html.push_str("</div>\n");
}

fn render_cli(html: &mut String, result: &Value) {
    if result.get("exit_code").is_none()
        || (result.get("stdout").is_none() && result.get("stderr").is_none())
    {
        return;
    }
    html.push_str("<div class=\"card\"><h4>CLI output</h4>");
    let _ = write!(
        html,
        "<p class=\"status-line\">Exit code <strong>{}</strong></p>",
        escape_text(&display_value(
            result.get("exit_code").unwrap_or(&Value::Null)
        ))
    );
    for (label, field) in [("Standard output", "stdout"), ("Standard error", "stderr")] {
        if let Some(value) = result.get(field) {
            let _ = write!(
                html,
                "<h5>{}</h5><pre>{}</pre>",
                label,
                escape_text(&display_value(value))
            );
        }
    }
    html.push_str("</div>\n");
}

fn render_observations(html: &mut String, result: &Value) {
    let Some(observed) = result.get("observed").and_then(Value::as_object) else {
        return;
    };
    for (name, value) in observed {
        if let Some(requests) = value.get("requests").and_then(Value::as_array) {
            render_network(html, name, value, requests);
        } else if let Some(lines) = value.get("lines").and_then(Value::as_array) {
            render_log(html, name, value, lines);
        } else if let Some(events) = value.get("events").and_then(Value::as_array) {
            render_fs_watch(html, name, value, events);
        } else {
            let _ = writeln!(
                html,
                "<div class=\"card\"><h4>Observation <code>{}</code></h4><pre>{}</pre></div>",
                escape_text(name),
                escape_text(&pretty(value))
            );
        }
    }
}

fn render_fs_watch(html: &mut String, name: &str, value: &Value, events: &[Value]) {
    let truncated = value
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let _ = write!(
        html,
        "<div class=\"card\"><h4>Filesystem watch <code>{}</code></h4><p class=\"note\">{} event{}; truncated: {}</p>",
        escape_text(name),
        events.len(),
        if events.len() == 1 { "" } else { "s" },
        truncated
    );
    if events.is_empty() {
        html.push_str("<p class=\"note\">No filesystem event occurred while this step ran.</p>");
    } else {
        html.push_str("<div class=\"table-wrap\"><table><thead><tr><th>Kind</th><th>Path</th><th>Size</th></tr></thead><tbody>");
        for event in events {
            let _ = write!(
                html,
                "<tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td></tr>",
                escape_text(event.get("kind").and_then(Value::as_str).unwrap_or("")),
                escape_text(event.get("path").and_then(Value::as_str).unwrap_or("")),
                escape_text(&display_value(event.get("size").unwrap_or(&Value::Null))),
            );
        }
        html.push_str("</tbody></table></div>");
    }
    html.push_str("</div>\n");
}

fn render_network(html: &mut String, name: &str, value: &Value, requests: &[Value]) {
    let _ = write!(
        html,
        "<div class=\"card\"><h4>Network observations <code>{}</code></h4><p class=\"note\">{} request{}; pending: {}; dropped: {}</p>",
        escape_text(name),
        requests.len(),
        if requests.len() == 1 { "" } else { "s" },
        escape_text(&display_value(value.get("pending").unwrap_or(&Value::Null))),
        escape_text(&display_value(value.get("dropped").unwrap_or(&Value::Null)))
    );
    if requests.is_empty() {
        html.push_str("<p class=\"note\">No request finished while this step ran.</p>");
    } else {
        html.push_str("<div class=\"table-wrap\"><table><thead><tr><th>Method</th><th>URL</th><th>Status</th><th>Type</th><th>Error</th></tr></thead><tbody>");
        for request in requests {
            let _ = write!(
                html,
                "<tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape_text(request.get("method").and_then(Value::as_str).unwrap_or("")),
                escape_text(&display_value(request.get("url").unwrap_or(&Value::Null))),
                escape_text(&display_value(
                    request.get("status").unwrap_or(&Value::Null)
                )),
                escape_text(request.get("type").and_then(Value::as_str).unwrap_or("")),
                escape_text(&display_value(request.get("error").unwrap_or(&Value::Null)))
            );
        }
        html.push_str("</tbody></table></div>");
    }
    html.push_str("</div>\n");
}

fn render_log(html: &mut String, name: &str, value: &Value, lines: &[Value]) {
    let shown = lines.len().min(MAX_LOG_LINES);
    let _ = write!(
        html,
        "<div class=\"card\"><h4>Log lines <code>{}</code></h4><p class=\"note\">{} line{}; truncated: {}; limited: {}</p>",
        escape_text(name),
        lines.len(),
        if lines.len() == 1 { "" } else { "s" },
        value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        value
            .get("limited")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
    if shown == 0 {
        html.push_str("<p class=\"note\">No line was added while this step ran.</p>");
    } else {
        html.push_str("<pre>");
        for line in &lines[..shown] {
            html.push_str(&escape_text(&display_value(line)));
            html.push('\n');
        }
        html.push_str("</pre>");
        if shown < lines.len() {
            let _ = write!(
                html,
                "<p class=\"note\">{} more line(s) are not shown.</p>",
                lines.len() - shown
            );
        }
    }
    html.push_str("</div>\n");
}

struct EvidenceHeadings {
    images: &'static str,
    doms: &'static str,
    texts: &'static str,
    binaries: &'static str,
    wrapper_class: &'static str,
}

fn render_case_evidence(
    html: &mut String,
    case: &CaseRecord,
    shareable: bool,
    budget: &mut ImageBudget,
) {
    if case.evidence.is_empty() {
        return;
    }
    let fold = !case.step_traces.is_empty();
    let overlay_bounds = if case.step_traces.is_empty() {
        case.fallback_case_target_bounds()
    } else {
        None
    };
    if fold {
        let count = case.evidence.len();
        let _ = writeln!(
            html,
            "<details class=\"case-evidence-fold\"><summary>Final case artifacts ({count} file{})</summary>",
            if count == 1 { "" } else { "s" }
        );
    }
    render_evidence_files(
        html,
        &case.evidence,
        case,
        shareable,
        budget,
        overlay_bounds,
        EvidenceHeadings {
            images: "Interface evidence",
            doms: "DOM snapshots",
            texts: "Other text evidence",
            binaries: "Other binary evidence",
            wrapper_class: "case-evidence",
        },
    );
    if fold {
        html.push_str("</details>\n");
    }
}

fn render_evidence_files(
    html: &mut String,
    files: &[EvidenceFile],
    case: &CaseRecord,
    shareable: bool,
    budget: &mut ImageBudget,
    target_bounds: Option<&Value>,
    headings: EvidenceHeadings,
) {
    let class = headings.wrapper_class;
    let images: Vec<&EvidenceFile> = files
        .iter()
        .filter(|file| matches!(file.kind, EvidenceKind::Image(_)))
        .collect();
    if !images.is_empty() {
        let _ = write!(
            html,
            "<div class=\"{class} evidence-shots\"><h3>{}</h3><div class=\"screenshots\">",
            headings.images
        );
        for image in images {
            let reason = if shareable {
                Some(
                    "the report is shareable (`--shareable`), so screenshots are not embedded"
                        .to_string(),
                )
            } else if case.local_only {
                Some(match case.local_only_reason.as_deref() {
                    Some(reason) => format!(
                        "meta.json marks this case `local_only: true` ({}), so its screenshot is not embedded",
                        escape_text(reason)
                    ),
                    None => "meta.json marks this case `local_only: true`, so its screenshot is not embedded".to_string(),
                })
            } else if image.len > SINGLE_IMAGE_LIMIT {
                budget.omit();
                Some(format!(
                    "{} bytes exceeds the 2 MiB single-image limit",
                    thousands(image.len)
                ))
            } else {
                None
            };
            let label = escape_text(&image.label());
            if let Some(reason) = reason {
                if shareable || case.local_only {
                    budget.omit();
                }
                let _ = write!(
                    html,
                    "<p class=\"omission\"><strong>{label}</strong> ({} bytes): not embedded because {reason}.</p>",
                    thousands(image.len)
                );
                continue;
            }
            match fs::read(&image.path) {
                Ok(bytes) => match budget.embed(image.len) {
                    Ok(()) => {
                        if let EvidenceKind::Image(mime) = image.kind {
                            let png_dims = png_dimensions(&bytes);
                            html.push_str(
                                "<figure class=\"shot-stage\"><div class=\"shot-frame\">",
                            );
                            let _ = write!(
                                html,
                                "<img src=\"data:{mime};base64,{}\" alt=\"{label}\">",
                                base64_encode(&bytes),
                            );
                            if let Some(bounds) = target_bounds {
                                render_target_bounds_svg(html, bounds, png_dims);
                            }
                            let _ = write!(
                                html,
                                "</div><figcaption>{label} · {} bytes</figcaption></figure>",
                                thousands(image.len)
                            );
                        }
                    }
                    Err(reason) => {
                        let _ = write!(
                            html,
                            "<p class=\"omission\"><strong>{label}</strong> ({} bytes): not embedded because {reason}.</p>",
                            thousands(image.len)
                        );
                    }
                },
                Err(_) => {
                    budget.omit();
                    let _ = write!(
                        html,
                        "<p class=\"omission\"><strong>{label}</strong> ({} bytes): not embedded because the file could not be read.</p>",
                        thousands(image.len)
                    );
                }
            }
        }
        html.push_str("</div></div>\n");
    }

    let doms: Vec<&EvidenceFile> = files
        .iter()
        .filter(|file| file.kind == EvidenceKind::Dom)
        .collect();
    if !doms.is_empty() {
        let _ = write!(html, "<div class=\"{class}\"><h3>{}</h3>", headings.doms);
        for dom in doms {
            let _ = write!(
                html,
                "<article class=\"card\"><h4>{}</h4><p class=\"note\">{} bytes</p>",
                escape_text(&dom.label()),
                thousands(dom.len)
            );
            match read_limited(&dom.path, DOM_TEXT_LIMIT) {
                Ok((text, truncated)) => {
                    if truncated {
                        let _ = write!(
                            html,
                            "<p class=\"note\">Showing the first {} of {} bytes.</p>",
                            thousands(DOM_TEXT_LIMIT as u64),
                            thousands(dom.len)
                        );
                    }
                    html.push_str("<details><summary>Show DOM snapshot</summary><pre>");
                    html.push_str(&escape_text(&text));
                    html.push_str("</pre></details>");
                }
                Err(_) => html.push_str("<p class=\"note\">The snapshot could not be read.</p>"),
            }
            html.push_str("</article>");
        }
        html.push_str("</div>\n");
    }

    let texts: Vec<&EvidenceFile> = files
        .iter()
        .filter(|file| file.kind == EvidenceKind::Text)
        .collect();
    if !texts.is_empty() {
        let _ = write!(html, "<div class=\"{class}\"><h3>{}</h3>", headings.texts);
        for text in texts {
            let _ = write!(
                html,
                "<article class=\"card\"><h4>{}</h4><p class=\"note\">{} bytes</p>",
                escape_text(&text.label()),
                thousands(text.len)
            );
            match read_limited(&text.path, EVIDENCE_TEXT_LIMIT) {
                Ok((content, truncated)) => {
                    if truncated {
                        let _ = write!(
                            html,
                            "<p class=\"note\">Showing the first {} of {} bytes.</p>",
                            thousands(EVIDENCE_TEXT_LIMIT as u64),
                            thousands(text.len)
                        );
                    }
                    html.push_str("<pre>");
                    html.push_str(&escape_text(&content));
                    html.push_str("</pre>");
                }
                Err(_) => html.push_str("<p class=\"note\">The file could not be read.</p>"),
            }
            html.push_str("</article>");
        }
        html.push_str("</div>\n");
    }

    let binaries: Vec<&EvidenceFile> = files
        .iter()
        .filter(|file| file.kind == EvidenceKind::Binary)
        .collect();
    if !binaries.is_empty() {
        let _ = write!(
            html,
            "<div class=\"{class}\"><h3>{}</h3><ul class=\"binary-list\">",
            headings.binaries
        );
        for binary in binaries {
            let _ = write!(
                html,
                "<li><code>{}</code> · {} bytes · not embedded</li>",
                escape_text(&binary.label()),
                thousands(binary.len)
            );
        }
        html.push_str("</ul></div>\n");
    }
}

fn read_limited(path: &Path, limit: usize) -> Result<(String, bool), String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::with_capacity(limit.saturating_add(1));
    file.take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

fn problem_text(problem: &Map<String, Value>) -> String {
    let kind = problem
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("problem");
    let message = problem
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("no message");
    format!("{kind}: {message}")
}

fn status_class(status: &str) -> &'static str {
    match status {
        "passed" => "passed",
        "failed" => "failed",
        "error" => "error",
        "skipped" => "skipped",
        _ => "unknown",
    }
}

fn json_or_missing(value: Option<&Value>) -> String {
    value.map_or_else(|| "<missing>".to_string(), pretty)
}

fn display_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => pretty(other),
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(character);
    }
    grouped
}

/// Escapes text for HTML text and attribute values.
///
/// `:` after `//` is written as an entity, so the document never contains a
/// cleartext URL scheme even when the evidence quotes one. The reader still sees
/// the original text.
fn escape_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped.replace("://", "&#58;//")
}

/// Encodes bytes with the standard base64 alphabet and padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        encoded.push(ALPHABET[(first >> 2) as usize] as char);
        encoded.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            encoded.push(ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            encoded.push('=');
        }
        if chunk.len() > 2 {
            encoded.push(ALPHABET[(third & 0x3f) as usize] as char);
        } else {
            encoded.push('=');
        }
    }
    encoded
}

const STYLE: &str = r#":root{color-scheme:light;--paper:#f6f5f2;--panel:#fff;--soft:#f2f1ed;--ink:#1d1d1f;--muted:#6e6e73;--line:#e4e2dc;--accent:#9a5d2a;--pass:#237a47;--fail:#c9342b;--error:#b25c16;--blue:#0071e3}*{box-sizing:border-box}body{margin:0;background:var(--paper);color:var(--ink);font:14.5px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",system-ui,sans-serif;-webkit-font-smoothing:antialiased}main{max-width:1560px;margin:0 auto;padding:0 clamp(14px,2.2vw,28px) 48px}code{font-size:.88em;background:#eceae4;padding:.05rem .3rem;border-radius:4px;font-family:ui-monospace,SFMono-Regular,Consolas,monospace}pre{overflow:auto;background:var(--soft);border:1px solid var(--line);border-radius:8px;padding:.75rem;white-space:pre-wrap;word-break:break-word;font:12px/1.5 ui-monospace,SFMono-Regular,Consolas,monospace}h1,h2,h3,h4,h5{margin:0;line-height:1.25}.hero{padding:.95rem 0 .8rem;border-bottom:1px solid var(--line)}.eyebrow{text-transform:uppercase;letter-spacing:.12em;font-size:.7rem;color:var(--muted);font-weight:700;margin:0}.hero h1{font:700 clamp(1.35rem,2vw,1.75rem)/1.12 inherit;letter-spacing:-.02em;margin:.18rem 0}.lede{max-width:96ch;color:var(--muted);font-size:.84rem;margin:.2rem 0 .65rem}.metrics{display:grid;grid-template-columns:repeat(6,minmax(0,1fr));gap:8px}.metric{background:var(--panel);border:1px solid var(--line);border-radius:9px;padding:.4rem .65rem;display:flex;align-items:baseline;gap:.45rem}.metric strong{font:700 1.1rem/1 inherit;font-variant-numeric:tabular-nums;color:var(--ink)}.metric span{font-size:.76rem;color:var(--muted)}.case{padding:1.1rem 0 1.5rem;border-bottom:1px solid var(--line)}.case-head{display:flex;gap:.75rem;align-items:flex-start}.case-title{min-width:0}.case-title h2{font:700 1.2rem/1.22 inherit;letter-spacing:-.015em;overflow-wrap:anywhere}.status{display:inline-block;border:1px solid var(--line);border-radius:999px;padding:.16rem .55rem;font-size:.7rem;font-weight:700;letter-spacing:.04em;background:var(--soft);white-space:nowrap}.status.passed{color:var(--pass);border-color:#98cba9;background:#eaf6ee}.status.failed{color:var(--fail);border-color:#e2a29e;background:#fceceb}.status.error{color:var(--error);border-color:#dfb58a;background:#fbf1e6}.status.skipped{color:var(--muted);border-color:var(--line);background:var(--soft)}.chips{display:flex;flex-wrap:wrap;gap:5px;margin:.3rem 0 0}.chips span{font-size:.73rem;color:var(--muted);background:var(--panel);border:1px solid var(--line);border-radius:6px;padding:.06rem .42rem}.problem{background:#fceceb;border:1px solid #e2a29e;border-radius:8px;color:#7c1f1a;padding:.6rem .8rem;margin:.7rem 0;font-size:.86rem}.steps{display:grid;gap:12px;min-width:0}.step{background:var(--panel);border:1px solid var(--line);border-radius:12px;padding:.8rem .9rem;min-width:0;overflow:hidden}.step.failed{border-left:4px solid var(--fail)}.step.error{border-left:4px solid var(--error)}.step.passed{border-left:4px solid var(--pass)}.step.skipped{border-left:4px solid var(--line)}.step-head{display:flex;flex-wrap:wrap;gap:.45rem;align-items:center}.step-index{font:700 .78rem/1 ui-monospace,SFMono-Regular,Consolas,monospace;color:var(--muted)}.step-head h3{font-size:.94rem;font-weight:650;margin-right:auto;overflow-wrap:anywhere}.step-action{font-size:.72rem;color:var(--muted)}.duration{font-size:.76rem;color:var(--muted);font-variant-numeric:tabular-nums}.layers{display:grid;gap:10px;margin-top:.6rem;min-width:0}.card{background:var(--soft);border:1px solid var(--line);border-radius:9px;padding:.6rem .75rem;margin-top:.6rem;min-width:0;overflow:hidden}.card h4{font-size:.84rem;margin-bottom:.35rem}.card h5{font-size:.76rem;color:var(--muted);margin:.5rem 0 .25rem}.table-wrap{overflow-x:auto;max-width:100%}table{width:100%;border-collapse:collapse;font-size:.8rem}.assertions table{min-width:440px}th,td{text-align:left;padding:.3rem .42rem;border-bottom:1px solid var(--line);vertical-align:top}th{color:var(--muted);font-weight:600;white-space:nowrap}td code{word-break:break-word}.assert{display:inline-block;padding:.06rem .35rem;border-radius:4px;font-size:.7rem;font-weight:700}.assert.pass{background:#eaf6ee;color:var(--pass)}.assert.fail{background:#fceceb;color:var(--fail)}.raw{margin-top:.5rem}.raw summary,details summary{cursor:pointer;font-weight:600;color:var(--blue);font-size:.83rem}.case-evidence{margin-top:1rem}.case-evidence h3{font-size:.96rem;margin-bottom:.5rem}.case-evidence-fold{margin-top:1rem;background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:.65rem .85rem}.screenshots{display:grid;gap:12px}.screenshots figure{margin:0;background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:.5rem}.screenshots img{display:block;max-width:100%;height:auto;border-radius:6px}.screenshots figcaption{margin-top:.4rem;font-size:.78rem;color:var(--muted)}.omission{background:var(--soft);border:1px dashed var(--line);border-radius:8px;padding:.55rem .75rem;margin:.45rem 0;font-size:.84rem}.note{color:var(--muted);font-size:.84rem;margin:.35rem 0}.binary-list{margin:.4rem 0;padding-left:1.2rem}.footer{margin-top:1.5rem;color:var(--muted);font-size:.8rem}@media (max-width:720px){.metrics{grid-template-columns:repeat(2,minmax(0,1fr))}}"#;

const TRACE_STYLE: &str = ".step-evidence{margin-top:.75rem}.step-evidence h3{font-size:.92rem;margin:.5rem 0 .35rem}.saved table td:first-child{font-weight:600}";

const INTERACTIVE_STYLE: &str = r#"
kbd{display:inline-block;padding:.06rem .34rem;font:600 .76em ui-monospace,SFMono-Regular,Consolas,monospace;background:var(--panel);border:1px solid var(--line);border-radius:4px;color:var(--ink)}
.hero-top{display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:.6rem}
.mode-badge{display:inline-block;padding:.18rem .65rem;border-radius:999px;font-size:.75rem;font-weight:700;letter-spacing:.02em;border:1px solid var(--line)}
.mode-badge.deterministic{background:#eaf6ee;border-color:#98cba9;color:var(--pass)}
.mode-badge.exploration{background:#eaf2fb;border-color:#a5c7ec;color:var(--blue)}
.telemetry-panel{margin-top:.85rem;background:var(--panel);border:1px solid var(--line);border-radius:12px;padding:.75rem .9rem}
.telemetry-head{display:flex;flex-wrap:wrap;align-items:baseline;justify-content:space-between;gap:.5rem;margin-bottom:.55rem}
.telemetry-head h3{font-size:.92rem;color:var(--blue)}
.telemetry-grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(145px,1fr));gap:8px}
.telemetry-grid .metric strong{font-size:1.15rem}
.telemetry-chips{margin-top:.5rem}

.replay-workspace{display:grid;grid-template-columns:minmax(0,1.72fr) minmax(330px,430px);gap:14px;align-items:start;margin-top:.85rem}
.replay-main{position:sticky;top:10px;min-width:0}
.replay-sidebar{display:flex;flex-direction:column;gap:10px;min-width:0}

.replay-stage{background:var(--panel);border:1px solid var(--line);border-radius:14px;padding:8px;box-shadow:0 8px 24px rgba(29,29,31,.06)}
.stage-viewport{position:relative;overflow:hidden;border-radius:10px;background:#eeede8;display:flex;align-items:center;justify-content:center;cursor:pointer;user-select:none;min-height:220px}
.stage-zoom{position:relative;width:min(100%,calc(52vh * var(--stage-ratio-num,1.7778)));aspect-ratio:var(--stage-ratio,16 / 9);margin:0 auto;transform-origin:0 0;transition:transform .48s cubic-bezier(.22,1,.36,1);will-change:transform}
.stage-img{display:block;width:100%;height:100%;object-fit:contain}
.stage-overlay-host{position:absolute;inset:0;pointer-events:none}
.stage-overlay-host .shot-overlay{position:absolute;inset:0;width:100%;height:100%}
.stage-cursor{position:absolute;width:22px;height:22px;left:50%;top:50%;pointer-events:none;z-index:3;opacity:0;transform:translate(-5px,-3px) scale(calc(1 / var(--stage-scale,1)));transform-origin:5px 3px;transition:left .42s cubic-bezier(.22,1,.36,1),top .42s cubic-bezier(.22,1,.36,1),opacity .2s ease;filter:drop-shadow(0 2px 5px rgba(0,0,0,.4))}
.stage-cursor path{fill:#1d1d1f;stroke:#fff;stroke-width:1.6;stroke-linejoin:round}
.stage-ripple{position:absolute;width:36px;height:36px;margin:-18px 0 0 -18px;border-radius:999px;border:2.5px solid var(--blue);background:rgba(0,113,227,.18);pointer-events:none;z-index:2;opacity:0;transform:scale(.25)}
.stage-ripple.pulse{animation:da-ripple .62s cubic-bezier(.22,1,.36,1) forwards}
@keyframes da-ripple{0%{opacity:.95;transform:scale(.25)}100%{opacity:0;transform:scale(1.85)}}

.stage-live-badge{appearance:none;position:absolute;top:11px;left:11px;z-index:4;display:inline-flex;align-items:center;gap:5px;padding:4px 9px;border-radius:999px;border:1px solid rgba(255,255,255,.22);background:rgba(24,24,27,.68);backdrop-filter:blur(10px);color:#fff;font:700 11px/1 inherit;letter-spacing:.06em;cursor:pointer;transition:background-color .18s ease,border-color .18s ease}
.stage-live-badge:hover{background:rgba(24,24,27,.86)}
.stage-live-badge.playing{background:rgba(0,113,227,.86);border-color:rgba(255,255,255,.45)}
.live-ring-icon{width:13px;height:13px;display:block}
.stage-live-badge.playing .live-ring-icon{animation:da-spin 3s linear infinite}
@keyframes da-spin{from{transform:rotate(0deg)}to{transform:rotate(360deg)}}
.stage-fallback-tag{position:absolute;top:11px;right:11px;z-index:4;padding:4px 9px;border-radius:999px;background:rgba(24,24,27,.68);backdrop-filter:blur(10px);color:#e5e5ea;font:600 11px/1 inherit;pointer-events:none}
.stage-fallback-tag[hidden]{display:none}
.stage-placeholder{position:absolute;inset:0;display:flex;align-items:center;justify-content:center;color:var(--muted);font-size:.88rem;pointer-events:none}
.stage-placeholder[hidden]{display:none}
.stage-caption{position:absolute;left:11px;right:11px;bottom:11px;z-index:4;display:flex;align-items:center;gap:8px;padding:7px 11px;border-radius:10px;background:rgba(24,24,27,.74);backdrop-filter:blur(10px);color:#fff;font-size:.83rem;pointer-events:none}
.stage-step-tag{font:700 .75rem/1 ui-monospace,SFMono-Regular,Consolas,monospace;padding:3px 6px;border-radius:6px;background:rgba(255,255,255,.16);flex:0 0 auto}
.stage-summary{flex:1 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-weight:500}
.stage-meta{font:600 .75rem/1 ui-monospace,SFMono-Regular,Consolas,monospace;color:#d1d1d6;flex:0 0 auto}

.timeline-bar{margin-top:10px;background:var(--panel);border:1px solid var(--line);border-radius:12px;padding:10px 12px;box-shadow:0 2px 10px rgba(29,29,31,.04)}
.timeline-controls{display:flex;flex-wrap:wrap;gap:6px;align-items:center}
.tl-btn{appearance:none;background:var(--soft);border:1px solid var(--line);color:var(--ink);padding:.3rem .62rem;border-radius:7px;font:600 .78rem/1.2 inherit;cursor:pointer;transition:border-color .15s ease,background-color .15s ease,color .15s ease}
.tl-btn:hover{border-color:#b8b4aa;background:#eae8e1}
.tl-btn-primary{background:var(--ink);border-color:var(--ink);color:#fff}
.tl-btn-primary:hover{background:#323236;border-color:#323236}
.tl-btn.active{background:var(--blue);border-color:var(--blue);color:#fff}
.tl-btn.active:hover{background:#0062c4;border-color:#0062c4}
.tl-counter{font:600 .78rem/1 ui-monospace,SFMono-Regular,Consolas,monospace;color:var(--muted);padding:0 .3rem;margin-right:auto}

.duration-track{display:flex;align-items:center;gap:3px;margin-top:9px;padding:2px 0}
.track-seg{appearance:none;border:0;height:8px;min-width:8px;border-radius:999px;padding:0;cursor:pointer;background:#d6d4cd;transition:height .14s ease,background-color .14s ease,opacity .14s ease}
.track-seg.passed{background:#a5d4b5}
.track-seg.failed{background:#e29a95}
.track-seg.error{background:#e4b484}
.track-seg.skipped{background:#d8d6cf}
.track-seg:hover{opacity:.85;height:10px}
.track-seg.active{background:var(--blue);height:11px}
.track-seg.failed.active{background:var(--fail)}
.track-seg.error.active{background:var(--error)}
.track-seg[hidden]{display:none}

.filmstrip{display:flex;gap:7px;overflow-x:auto;padding:9px 2px 3px;margin-top:4px;border-top:1px solid var(--line)}
.filmstrip[hidden]{display:none}
.film-frame{appearance:none;flex:0 0 auto;width:98px;background:var(--soft);border:2px solid transparent;border-radius:8px;padding:3px;cursor:pointer;text-align:left;transition:transform .14s ease,border-color .14s ease,box-shadow .14s ease}
.film-frame:hover{transform:translateY(-2px);border-color:#9bc0e8}
.film-frame.active{border-color:var(--blue);background:#edf5fd;box-shadow:0 4px 12px rgba(0,113,227,.16)}
.film-frame[hidden]{display:none}
.film-thumb{position:relative;aspect-ratio:16 / 10;border-radius:5px;overflow:hidden;background:#1c1d21}
.film-thumb img{display:block;width:100%;height:100%;object-fit:cover}
.film-thumb.empty{display:flex;align-items:center;justify-content:center;color:#98989d;font-size:.68rem}
.film-meta{display:flex;align-items:center;justify-content:space-between;padding:3px 2px 1px;font:600 .7rem/1 ui-monospace,SFMono-Regular,Consolas,monospace;color:var(--muted)}
.film-dot{width:6px;height:6px;border-radius:999px;background:#b5b5ba}
.film-frame.passed .film-dot{background:var(--pass)}
.film-frame.failed .film-dot{background:var(--fail)}
.film-frame.error .film-dot{background:var(--error)}

.step-list-panel{background:var(--panel);border:1px solid var(--line);border-radius:12px;overflow:hidden}
.step-list-head{display:flex;align-items:center;justify-content:space-between;gap:8px;padding:8px 12px;background:var(--soft);border-bottom:1px solid var(--line);font-size:.78rem;font-weight:650;color:var(--ink)}
.step-list-hint{font-weight:500;color:var(--muted);font-size:.74rem}
.timeline-strip{display:flex;flex-direction:column;gap:3px;max-height:270px;overflow-y:auto;padding:6px}
.tl-pill{appearance:none;display:flex;align-items:center;gap:7px;width:100%;text-align:left;background:transparent;border:1px solid transparent;border-radius:8px;padding:6px 8px;font:500 .81rem/1.3 inherit;color:var(--ink);cursor:pointer;transition:background-color .12s ease,border-color .12s ease}
.tl-pill:hover{background:var(--soft)}
.tl-pill.active{background:#edf4fc;border-color:#b7d3f2;color:#0b3c72}
.tl-pill[hidden]{display:none}
.tl-dot{width:7px;height:7px;border-radius:999px;flex:0 0 auto;background:#b5b5ba}
.tl-pill.passed .tl-dot{background:var(--pass)}
.tl-pill.failed .tl-dot{background:var(--fail)}
.tl-pill.error .tl-dot{background:var(--error)}
.tl-pill.skipped .tl-dot{background:#c7c5be}
.tl-num{font:700 .74rem/1 ui-monospace,SFMono-Regular,Consolas,monospace;color:var(--muted);flex:0 0 auto}
.tl-name{flex:1 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.tl-dur{font:500 .72rem/1 ui-monospace,SFMono-Regular,Consolas,monospace;color:var(--muted);flex:0 0 auto;font-variant-numeric:tabular-nums}

.steps-wrap{min-width:0}
.steps.finally h3{font-size:.9rem;color:var(--muted);margin:.2rem 0 .45rem}
.step.active{border-color:#b7d3f2;box-shadow:0 2px 12px rgba(0,113,227,.08)}
.case.focus-mode .step:not(.active){display:none}
.case.focus-mode:not(.no-visual) .step:not([data-active-tab="trace"]) .step-evidence.evidence-shots .shot-stage{display:none}
.case.focus-mode:not(.no-visual) .step:not([data-active-tab="trace"]) .step-evidence.evidence-shots.shots-only{display:none}
.step[hidden]{display:none}
.steps.finally[hidden]{display:none}

.case.no-visual .replay-stage,.case.no-visual .filmstrip,.case.no-visual [data-action="toggle-zoom"]{display:none}
.case.focus-mode.no-visual .replay-workspace{grid-template-columns:1fr}
.case.focus-mode.no-visual .replay-main{position:static}
.case.focus-mode.no-visual .replay-sidebar{display:grid;grid-template-columns:minmax(260px,340px) minmax(0,1fr);gap:14px;align-items:start}
.case.focus-mode.no-visual .timeline-strip{max-height:60vh}

.case:not(.focus-mode) .replay-workspace{grid-template-columns:1fr}
.case:not(.focus-mode) .replay-main{position:sticky;top:0;z-index:8}
.case:not(.focus-mode) .replay-stage,.case:not(.focus-mode) .filmstrip,.case:not(.focus-mode) [data-action="toggle-zoom"]{display:none}
.case:not(.focus-mode) .timeline-strip{flex-direction:row;flex-wrap:nowrap;overflow-x:auto;max-height:none}
.case:not(.focus-mode) .tl-pill{width:auto;max-width:260px;flex:0 0 auto;background:var(--soft);border-color:var(--line)}
.case:not(.focus-mode) .tl-pill.active{background:#edf4fc;border-color:#b7d3f2}

.chip-warn{font-size:.72rem;font-weight:700;padding:.08rem .42rem;border-radius:5px;background:#fbf1e6;border:1px solid #dfb58a;color:var(--error)}
.chip-meta{font-size:.72rem;padding:.08rem .42rem;border-radius:5px;background:var(--soft);border:1px solid var(--line);color:var(--muted)}
.target-meta{font-size:.79rem;color:#2c527a;background:#edf4fc;border:1px solid #c5daf1;padding:.35rem .6rem;border-radius:7px;margin:.55rem 0 0}
.step-tabs{display:flex;flex-wrap:wrap;gap:4px;margin-top:.65rem;border-bottom:1px solid var(--line);padding-bottom:.4rem}
.tab-btn{appearance:none;background:transparent;border:1px solid transparent;border-radius:6px;padding:.2rem .55rem;font:600 .78rem/1.2 inherit;color:var(--muted);cursor:pointer}
.tab-btn:hover{color:var(--ink);background:var(--soft)}
.tab-btn.active{background:var(--soft);border-color:var(--line);color:var(--blue)}
.tab-panel[hidden]{display:none}
.shot-frame{position:relative;display:inline-block;max-width:100%;line-height:0}
.shot-frame img{display:block;max-width:100%;height:auto}
.shot-overlay{position:absolute;inset:0;width:100%;height:100%;pointer-events:none}
.hide-overlays .shot-overlay,.hide-overlays .stage-cursor,.hide-overlays .stage-ripple{display:none}
.tb-box{fill:rgba(217,56,41,.14);stroke:#d93829;stroke-width:2.5;vector-effect:non-scaling-stroke}
.tb-drag-from{fill:rgba(0,113,227,.14);stroke:#0071e3}
.tb-drag-to{fill:rgba(35,122,71,.14);stroke:#237a47}
.tb-ring{fill:rgba(217,56,41,.18);stroke:#d93829;stroke-width:2.5;vector-effect:non-scaling-stroke}
.tb-dot{fill:#d93829;stroke:#fff;stroke-width:1.5;vector-effect:non-scaling-stroke}
.tb-cross{stroke:#d93829;stroke-width:1.6;vector-effect:non-scaling-stroke}
.tb-drag-line{stroke:#d93829;stroke-width:2.5;stroke-dasharray:6 4;vector-effect:non-scaling-stroke}
.tb-drag-arrow{fill:#d93829}
.tb-drag-start{fill:#0071e3;stroke:#fff;stroke-width:1.5;vector-effect:non-scaling-stroke}
.model-card{background:#edf4fc;border-color:#c5daf1}

@media (max-width:1020px){
  .replay-workspace,.case.focus-mode.no-visual .replay-sidebar{grid-template-columns:1fr}
  .replay-main{position:static}
}
@media (prefers-reduced-motion:reduce){
  .stage-zoom,.stage-cursor,.track-seg,.film-frame{transition:none!important}
  .stage-ripple.pulse,.stage-live-badge.playing .live-ring-icon{animation:none!important}
}
"#;

const VIEWER_SCRIPT: &str = r#"(function(){
var cases=Array.prototype.slice.call(document.querySelectorAll('.case'));
if(!cases.length)return;
var speeds=[1,1.5,2,0.5];
var activeCase=cases[0];
var stateMap=new WeakMap();

cases.forEach(function(sec){
  var steps=Array.prototype.slice.call(sec.querySelectorAll('.step'));
  if(!steps.length)return;
  var pills=Array.prototype.slice.call(sec.querySelectorAll('.tl-pill'));
  var segs=Array.prototype.slice.call(sec.querySelectorAll('.track-seg'));
  var finallyWrap=sec.querySelector('.steps.finally');
  var counter=sec.querySelector('[data-role="counter"]');
  var emptyNote=sec.querySelector('[data-role="empty-filter"]');
  var playBtn=sec.querySelector('.timeline-bar [data-action="play"]');
  var liveBadge=sec.querySelector('[data-role="live-badge"]');
  var liveLabel=sec.querySelector('[data-role="live-label"]');
  var speedBtn=sec.querySelector('[data-action="cycle-speed"]');
  var zoomBtn=sec.querySelector('[data-action="toggle-zoom"]');
  var filterBtn=sec.querySelector('[data-action="filter-failed"]');
  var overlayBtn=sec.querySelector('[data-action="toggle-overlays"]');
  var focusBtn=sec.querySelector('[data-action="toggle-focus"]');
  var stageViewport=sec.querySelector('[data-role="stage-viewport"]');
  var stageZoom=sec.querySelector('[data-role="stage-zoom"]');
  var stageImg=sec.querySelector('[data-role="stage-img"]');
  var stageOverlay=sec.querySelector('[data-role="stage-overlay"]');
  var stageCursor=sec.querySelector('[data-role="stage-cursor"]');
  var stageRipple=sec.querySelector('[data-role="stage-ripple"]');
  var stagePlaceholder=sec.querySelector('[data-role="stage-placeholder"]');
  var fallbackTag=sec.querySelector('[data-role="fallback-tag"]');
  var stageTag=sec.querySelector('[data-role="stage-step-tag"]');
  var stageSummary=sec.querySelector('[data-role="stage-summary"]');
  var stageMeta=sec.querySelector('[data-role="stage-meta"]');
  var filmstrip=sec.querySelector('[data-role="filmstrip"]');

  // Mark screenshot-only step evidence wrappers so replay mode hides duplicate inline frames cleanly.
  steps.forEach(function(stepEl){
    var shotWrap=stepEl.querySelector('.step-evidence.evidence-shots');
    if(shotWrap&&shotWrap.querySelector('.shot-stage')&&!shotWrap.querySelector('.omission')){
      shotWrap.classList.add('shots-only');
    }
  });

  // Extract single-copy embedded image references without duplicating base64 payloads.
  var caseImg=sec.querySelector('.case-evidence .shot-frame img');
  var caseOverlay=sec.querySelector('.case-evidence .shot-frame .shot-overlay');
  var caseFallbackSrc=caseImg?caseImg.getAttribute('src'):null;
  var frames=[];
  var ownFrameCount=0;
  var lastSrc=null;
  for(var i=0;i<steps.length;i++){
    var img=steps[i].querySelector('.step-evidence .shot-frame img');
    var ov=steps[i].querySelector('.step-evidence .shot-frame .shot-overlay');
    var src=img?img.getAttribute('src'):null;
    if(src){
      ownFrameCount++;
      lastSrc=src;
      frames.push({src:src,overlay:ov,fallback:false});
    }else if(lastSrc){
      frames.push({src:lastSrc,overlay:null,fallback:true});
    }else if(caseFallbackSrc){
      frames.push({src:caseFallbackSrc,overlay:ownFrameCount===0?caseOverlay:null,fallback:true});
    }else{
      frames.push({src:null,overlay:null,fallback:false});
    }
  }
  var hasVisual=ownFrameCount>0||!!caseFallbackSrc;
  if(!hasVisual){
    sec.classList.add('no-visual');
  }

  // Hydrate hover-scrub filmstrip using existing embedded data URIs.
  var filmFrames=[];
  if(hasVisual&&filmstrip&&steps.length>=2){
    var frag=document.createDocumentFragment();
    for(var f=0;f<steps.length;f++){
      var btn=document.createElement('button');
      btn.type='button';
      var stCls=steps[f].getAttribute('data-status')||'unknown';
      var tag=steps[f].getAttribute('data-step-tag')||('#'+(f+1));
      var sum=steps[f].getAttribute('data-summary')||'';
      btn.className='film-frame '+stCls+(f===0?' active':'');
      btn.setAttribute('data-step-idx',String(f));
      btn.setAttribute('data-failed',steps[f].getAttribute('data-failed')||'false');
      btn.title=tag+' '+sum;
      var thumb=document.createElement('div');
      thumb.className='film-thumb'+(frames[f].src?'':' empty');
      if(frames[f].src){
        var timg=document.createElement('img');
        timg.src=frames[f].src;
        timg.alt=tag;
        thumb.appendChild(timg);
      }else{
        thumb.textContent=tag;
      }
      var meta=document.createElement('div');
      meta.className='film-meta';
      var num=document.createElement('span');
      num.textContent=tag;
      var dot=document.createElement('span');
      dot.className='film-dot';
      meta.appendChild(num);
      meta.appendChild(dot);
      btn.appendChild(thumb);
      btn.appendChild(meta);
      frag.appendChild(btn);
      filmFrames.push(btn);
    }
    filmstrip.appendChild(frag);
    filmstrip.hidden=false;
  }

  function applyStageRatio(){
    if(stageImg&&stageViewport&&stageImg.naturalWidth>0&&stageImg.naturalHeight>0){
      var ratio=Math.max(0.4,Math.min(3.0,stageImg.naturalWidth/stageImg.naturalHeight));
      stageViewport.style.setProperty('--stage-ratio',stageImg.naturalWidth+' / '+stageImg.naturalHeight);
      stageViewport.style.setProperty('--stage-ratio-num',ratio.toFixed(4));
    }
  }
  if(stageImg&&stageViewport){
    stageImg.addEventListener('load',applyStageRatio);
  }

  var st={
    sec:sec,steps:steps,pills:pills,segs:segs,filmFrames:filmFrames,frames:frames,
    hasVisual:hasVisual,index:0,failedOnly:false,focusMode:true,overlays:true,
    zoom:true,speedIdx:0,playing:false,timer:null
  };
  stateMap.set(sec,st);

  function visibleIndices(){
    var out=[];
    for(var i=0;i<st.steps.length;i++){
      if(!st.failedOnly||st.steps[i].getAttribute('data-failed')==='true')out.push(i);
    }
    return out;
  }
  function setPlayingUI(on){
    st.playing=on;
    if(playBtn){
      playBtn.classList.toggle('active',on);
      playBtn.setAttribute('aria-pressed',on?'true':'false');
      playBtn.textContent=on?'Pause':'Play';
    }
    if(liveBadge){
      liveBadge.classList.toggle('playing',on);
      liveBadge.setAttribute('aria-pressed',on?'true':'false');
    }
    if(liveLabel){
      liveLabel.textContent=on?'PLAYING':'LIVE';
    }
  }
  function stopPlay(){
    if(st.timer){clearTimeout(st.timer);st.timer=null;}
    setPlayingUI(false);
  }
  function updateStage(idx,fromScrub){
    if(!st.hasVisual||!stageViewport)return;
    var stepEl=st.steps[idx];
    var frame=st.frames[idx];
    var tag=stepEl.getAttribute('data-step-tag')||('#'+(idx+1));
    var summary=stepEl.getAttribute('data-summary')||'';
    var dur=parseInt(stepEl.getAttribute('data-duration'),10)||0;
    if(stageTag)stageTag.textContent=tag;
    if(stageSummary)stageSummary.textContent=summary;
    if(stageMeta)stageMeta.textContent=dur.toLocaleString()+' ms';
    if(fallbackTag)fallbackTag.hidden=!(frame&&frame.src&&frame.fallback);

    if(frame&&frame.src){
      if(stageImg){
        if(stageImg.getAttribute('src')!==frame.src)stageImg.setAttribute('src',frame.src);
        stageImg.hidden=false;
        if(stageImg.complete)applyStageRatio();
      }
      if(stagePlaceholder)stagePlaceholder.hidden=true;
    }else{
      if(stageImg)stageImg.hidden=true;
      if(stagePlaceholder){
        stagePlaceholder.textContent='No screenshot recorded for this step';
        stagePlaceholder.hidden=false;
      }
    }

    if(stageOverlay){
      stageOverlay.textContent='';
      if(frame&&!frame.fallback&&frame.overlay){
        stageOverlay.appendChild(frame.overlay.cloneNode(true));
      }
    }

    var fx=parseFloat(stepEl.getAttribute('data-focus-x'));
    var fy=parseFloat(stepEl.getAttribute('data-focus-y'));
    var zoomable=stepEl.getAttribute('data-zoomable')==='true';
    var kind=stepEl.getAttribute('data-action-kind')||'step';
    var hasPoint=!!(frame&&frame.src&&!frame.fallback&&!isNaN(fx)&&!isNaN(fy));

    if(stageZoom){
      if(st.zoom&&zoomable&&hasPoint){
        var z=1.38;
        var tx=Math.max(100-100*z,Math.min(0,50-fx*z));
        var ty=Math.max(100-100*z,Math.min(0,50-fy*z));
        stageZoom.style.transform='translate('+tx.toFixed(2)+'%,'+ty.toFixed(2)+'%) scale('+z+')';
        stageZoom.style.setProperty('--stage-scale',String(z));
      }else{
        stageZoom.style.transform='translate(0%,0%) scale(1)';
        stageZoom.style.setProperty('--stage-scale','1');
      }
    }

    if(stageCursor){
      if(hasPoint){
        stageCursor.style.left=fx.toFixed(2)+'%';
        stageCursor.style.top=fy.toFixed(2)+'%';
        stageCursor.style.opacity='1';
      }else{
        stageCursor.style.opacity='0';
      }
    }

    if(stageRipple){
      stageRipple.classList.remove('pulse');
      if(hasPoint&&!fromScrub&&(kind==='click'||kind==='type'||kind==='select')){
        stageRipple.style.left=fx.toFixed(2)+'%';
        stageRipple.style.top=fy.toFixed(2)+'%';
        void stageRipple.offsetWidth;
        stageRipple.classList.add('pulse');
      }
    }
  }

  function render(scroll,fromScrub){
    var vis=visibleIndices();
    for(var i=0;i<st.steps.length;i++){
      var show=!st.failedOnly||st.steps[i].getAttribute('data-failed')==='true';
      st.steps[i].hidden=!show;
      if(st.pills[i])st.pills[i].hidden=!show;
      if(st.segs[i])st.segs[i].hidden=!show;
      if(st.filmFrames[i])st.filmFrames[i].hidden=!show;
      st.steps[i].classList.remove('active');
      if(st.pills[i])st.pills[i].classList.remove('active');
      if(st.segs[i])st.segs[i].classList.remove('active');
      if(st.filmFrames[i])st.filmFrames[i].classList.remove('active');
    }
    if(emptyNote)emptyNote.hidden=vis.length>0;
    if(!vis.length){
      if(counter)counter.textContent='0 / '+st.steps.length;
      if(finallyWrap)finallyWrap.hidden=st.focusMode;
      if(stageImg)stageImg.hidden=true;
      if(stageOverlay)stageOverlay.textContent='';
      if(stageCursor)stageCursor.style.opacity='0';
      if(fallbackTag)fallbackTag.hidden=true;
      if(stageTag)stageTag.textContent='0';
      if(stageSummary)stageSummary.textContent='No matching steps';
      if(stageMeta)stageMeta.textContent='';
      if(stagePlaceholder){
        stagePlaceholder.textContent='No matching steps for the current filter';
        stagePlaceholder.hidden=false;
      }
      stopPlay();
      return;
    }
    if(vis.indexOf(st.index)===-1)st.index=vis[0];
    var pos=vis.indexOf(st.index)+1;
    var activeStep=st.steps[st.index];
    activeStep.classList.add('active');
    if(st.pills[st.index]){
      st.pills[st.index].classList.add('active');
      if(scroll&&!fromScrub&&st.pills[st.index].scrollIntoView){
        st.pills[st.index].scrollIntoView({block:'nearest',inline:'nearest'});
      }
    }
    if(st.segs[st.index])st.segs[st.index].classList.add('active');
    if(st.filmFrames[st.index]){
      st.filmFrames[st.index].classList.add('active');
      if(scroll&&!fromScrub&&st.filmFrames[st.index].scrollIntoView){
        st.filmFrames[st.index].scrollIntoView({block:'nearest',inline:'nearest'});
      }
    }
    if(finallyWrap){
      finallyWrap.hidden=st.focusMode&&!finallyWrap.contains(activeStep);
    }
    if(scroll&&!st.focusMode&&activeStep.scrollIntoView){
      activeStep.scrollIntoView({block:'nearest',behavior:'smooth'});
    }
    if(counter)counter.textContent='Step '+pos+' / '+vis.length;
    updateStage(st.index,!!fromScrub);
  }

  function move(delta){
    var vis=visibleIndices();
    if(!vis.length)return;
    var cur=vis.indexOf(st.index);
    if(cur<0)cur=0;
    var next=(cur+delta+vis.length)%vis.length;
    st.index=vis[next];
    render(true,false);
  }
  function scheduleNext(){
    if(!st.playing)return;
    var stepEl=st.steps[st.index];
    var dur=parseInt(stepEl.getAttribute('data-duration'),10)||0;
    var baseMs=Math.max(850,Math.min(2200,750+Math.round(dur*0.25)));
    var delay=Math.max(250,Math.round(baseMs/speeds[st.speedIdx]));
    st.timer=setTimeout(function(){
      if(!st.playing)return;
      var vis=visibleIndices();
      var cur=vis.indexOf(st.index);
      if(cur<0||cur>=vis.length-1){
        stopPlay();
        return;
      }
      st.index=vis[cur+1];
      render(true,false);
      scheduleNext();
    },delay);
  }
  function togglePlay(){
    if(st.playing){stopPlay();return;}
    var vis=visibleIndices();
    if(vis.length<2)return;
    if(vis.indexOf(st.index)>=vis.length-1){
      st.index=vis[0];
      render(true,false);
    }
    setPlayingUI(true);
    scheduleNext();
  }
  function cycleSpeed(){
    st.speedIdx=(st.speedIdx+1)%speeds.length;
    if(speedBtn)speedBtn.textContent=speeds[st.speedIdx]+'x';
  }
  function toggleZoom(){
    st.zoom=!st.zoom;
    if(zoomBtn){
      zoomBtn.classList.toggle('active',st.zoom);
      zoomBtn.setAttribute('aria-pressed',st.zoom?'true':'false');
      zoomBtn.textContent=st.zoom?'Zoom: ON (z)':'Zoom: OFF (z)';
    }
    updateStage(st.index,true);
  }
  function toggleFilter(){
    st.failedOnly=!st.failedOnly;
    if(filterBtn){
      filterBtn.classList.toggle('active',st.failedOnly);
      filterBtn.setAttribute('aria-pressed',st.failedOnly?'true':'false');
    }
    render(false,false);
  }
  function toggleOverlays(){
    st.overlays=!st.overlays;
    sec.classList.toggle('hide-overlays',!st.overlays);
    if(overlayBtn){
      overlayBtn.classList.toggle('active',st.overlays);
      overlayBtn.setAttribute('aria-pressed',st.overlays?'true':'false');
      overlayBtn.textContent=st.overlays?'Overlays: ON (o)':'Overlays: OFF (o)';
    }
  }
  function toggleFocus(){
    st.focusMode=!st.focusMode;
    sec.classList.toggle('focus-mode',st.focusMode);
    if(focusBtn){
      focusBtn.classList.toggle('active',!st.focusMode);
      focusBtn.setAttribute('aria-pressed',st.focusMode?'false':'true');
      focusBtn.textContent=st.focusMode?'All steps':'Replay view';
    }
    render(false,false);
  }

  function findLastError(){
    for(var j=steps.length-1;j>=0;j--){
      if(steps[j].getAttribute('data-failed')==='true')return j;
    }
    for(var k=0;k<steps.length;k++){
      var s=steps[k].getAttribute('data-status');
      if(s&&s!=='passed'&&s!=='skipped')return k;
    }
    return steps.length-1;
  }
  function jumpTo(idx,scroll){
    stopPlay();
    st.index=Math.max(0,Math.min(steps.length-1,idx));
    render(scroll,false);
  }

  st.move=move;st.togglePlay=togglePlay;st.toggleFilter=toggleFilter;
  st.toggleOverlays=toggleOverlays;st.toggleZoom=toggleZoom;
  st.findLastError=findLastError;st.jumpTo=jumpTo;

  if(filmstrip){
    filmstrip.addEventListener('mouseover',function(ev){
      var frameBtn=ev.target.closest('.film-frame');
      if(!frameBtn)return;
      activeCase=sec;
      var idx=parseInt(frameBtn.getAttribute('data-step-idx'),10);
      if(isNaN(idx)||idx===st.index)return;
      stopPlay();
      st.index=idx;
      render(false,true);
    });
  }

  if(stageViewport){
    stageViewport.addEventListener('click',function(ev){
      if(ev.target.closest('button'))return;
      activeCase=sec;
      togglePlay();
    });
  }

  sec.addEventListener('click',function(ev){
    activeCase=sec;
    var btn=ev.target.closest('button');
    if(!btn)return;
    var act=btn.getAttribute('data-action');
    if(act==='prev'){stopPlay();move(-1);return;}
    if(act==='next'){stopPlay();move(1);return;}
    if(act==='play'){togglePlay();return;}
    if(act==='cycle-speed'){cycleSpeed();return;}
    if(act==='toggle-zoom'){toggleZoom();return;}
    if(act==='filter-failed'){toggleFilter();return;}
    if(act==='toggle-overlays'){toggleOverlays();return;}
    if(act==='toggle-focus'){toggleFocus();return;}
    if(btn.classList.contains('tl-pill')||btn.classList.contains('track-seg')||btn.classList.contains('film-frame')){
      stopPlay();
      st.index=parseInt(btn.getAttribute('data-step-idx'),10)||0;
      render(true,false);
      return;
    }
    if(btn.classList.contains('tab-btn')){
      var stepEl=btn.closest('.step');
      if(!stepEl)return;
      var tab=btn.getAttribute('data-tab');
      stepEl.setAttribute('data-active-tab',tab);
      Array.prototype.forEach.call(stepEl.querySelectorAll('.tab-btn'),function(b){
        b.classList.toggle('active',b===btn);
      });
      Array.prototype.forEach.call(stepEl.querySelectorAll('.tab-panel'),function(p){
        p.hidden=tab!=='all'&&p.getAttribute('data-tab-panel')!==tab;
      });
    }
  });
  render(false,true);
});

function parseHashParams(raw){
  var trimmed=(raw||'').replace(/^#/,'').trim();
  if(!trimmed)return null;
  var out={};
  if(trimmed.indexOf('=')===-1){
    out.bare=trimmed;
    return out;
  }
  trimmed.split('&').forEach(function(part){
    var eq=part.indexOf('=');
    if(eq<0)return;
    var k=part.slice(0,eq).trim().toLowerCase();
    var v=part.slice(eq+1).trim();
    try{v=decodeURIComponent(v);}catch(_e){}
    if(k)out[k]=v;
  });
  return out;
}

function findCaseByParam(param){
  if(!param)return null;
  var low=param.toLowerCase();
  for(var i=0;i<cases.length;i++){
    var sec=cases[i];
    var cid=(sec.getAttribute('data-case-id')||'').toLowerCase();
    var slug=(sec.getAttribute('data-case-slug')||'').toLowerCase();
    if(cid===low||cid==='case-'+low||slug===low)return sec;
  }
  var num=parseInt(low,10);
  if(!isNaN(num)&&num>=1&&num<=cases.length)return cases[num-1];
  return null;
}

function firstFailingCase(){
  for(var i=0;i<cases.length;i++){
    var st=stateMap.get(cases[i]);
    if(!st)continue;
    for(var j=0;j<st.steps.length;j++){
      if(st.steps[j].getAttribute('data-failed')==='true')return cases[i];
    }
    var cs=(cases[i].getAttribute('data-case-status')||'').toLowerCase();
    if(cs&&cs!=='passed')return cases[i];
  }
  return cases[0];
}

function applyHash(){
  var params=parseHashParams(window.location.hash);
  if(!params)return;
  var stepParam=params.step||params['runner-step']||'';
  var caseParam=params['case']||params.bare||'';
  var targetSec=caseParam?findCaseByParam(caseParam):null;
  if(!targetSec&&stepParam)targetSec=firstFailingCase();
  if(!targetSec)return;
  activeCase=targetSec;
  var st=stateMap.get(targetSec);
  if(st&&stepParam){
    var low=stepParam.toLowerCase();
    if(low==='last-error'||low==='error'||low==='failed'){
      st.jumpTo(st.findLastError(),true);
    }else{
      var n=parseInt(low,10);
      if(!isNaN(n)){
        st.jumpTo(n>=1?n-1:0,true);
      }
    }
  }
  if(targetSec.scrollIntoView){
    targetSec.scrollIntoView({block:'start',behavior:'smooth'});
  }
}

window.addEventListener('hashchange',applyHash);
applyHash();

document.addEventListener('keydown',function(ev){
  var tag=(ev.target&&ev.target.tagName)||'';
  if(tag==='INPUT'||tag==='TEXTAREA'||tag==='SELECT'||(ev.target&&ev.target.isContentEditable))return;
  var st=stateMap.get(activeCase);
  if(!st)return;
  if(ev.key==='ArrowLeft'){ev.preventDefault();st.move(-1);}
  else if(ev.key==='ArrowRight'){ev.preventDefault();st.move(1);}
  else if(ev.key===' '||ev.code==='Space'){ev.preventDefault();st.togglePlay();}
  else if(ev.key==='f'||ev.key==='F'){ev.preventDefault();st.toggleFilter();}
  else if(ev.key==='o'||ev.key==='O'){ev.preventDefault();st.toggleOverlays();}
  else if(ev.key==='z'||ev.key==='Z'){ev.preventDefault();st.toggleZoom();}
});
})();"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_uses_standard_padding() {
        assert_eq!(base64_encode(b"M"), "TQ==");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b""), "");
    }

    #[test]
    fn escaping_covers_every_html_special_and_neutralizes_schemes() {
        let escaped = escape_text("<img src='https://evil.example/x?a=1&b=2'>");
        assert_eq!(
            escaped,
            "&lt;img src=&#39;https&#58;//evil.example/x?a=1&amp;b=2&#39;&gt;"
        );
    }

    #[test]
    fn a_case_position_is_read_from_its_directory_name() {
        assert_eq!(case_position(Path::new("0-login")), Some(0));
        assert_eq!(case_position(Path::new("12-login")), Some(12));
        assert_eq!(case_position(Path::new("login")), None);
        assert_eq!(case_position(Path::new("x-login")), None);
    }

    #[test]
    fn viewer_assets_contain_zero_cleartext_url_schemes() {
        assert!(!STYLE.contains("http://") && !STYLE.contains("https://"));
        assert!(!TRACE_STYLE.contains("http://") && !TRACE_STYLE.contains("https://"));
        assert!(!INTERACTIVE_STYLE.contains("http://") && !INTERACTIVE_STYLE.contains("https://"));
        assert!(!VIEWER_SCRIPT.contains("http://") && !VIEWER_SCRIPT.contains("https://"));
        assert!(!VIEWER_SCRIPT.contains("</script"));
    }

    #[test]
    fn svg_overlay_renders_box_reticle_and_drag_arrow_without_schemes() {
        let mut box_svg = String::new();
        render_target_bounds_svg(
            &mut box_svg,
            &json!({
                "x": 100,
                "y": 50,
                "width": 120,
                "height": 40,
                "point": { "x": 160, "y": 70 },
                "viewport": { "width": 1280, "height": 720 }
            }),
            None,
        );
        assert!(box_svg.contains("viewBox=\"0 0 1280 720\""), "{box_svg}");
        assert!(box_svg.contains("class=\"tb-box\""), "{box_svg}");
        assert!(box_svg.contains("class=\"tb-ring\""), "{box_svg}");
        assert!(!box_svg.contains("http://") && !box_svg.contains("https://"));

        let mut drag_svg = String::new();
        render_target_bounds_svg(
            &mut drag_svg,
            &json!({
                "x": 20,
                "y": 30,
                "width": 180,
                "height": 120,
                "from": { "x": 20, "y": 30 },
                "to": { "x": 200, "y": 150 },
                "viewport": { "width": 800, "height": 600 }
            }),
            None,
        );
        assert!(drag_svg.contains("class=\"tb-drag-line\""), "{drag_svg}");
        assert!(drag_svg.contains("class=\"tb-drag-arrow\""), "{drag_svg}");
        assert!(!drag_svg.contains("http://") && !drag_svg.contains("https://"));
    }

    #[test]
    fn telemetry_aggregates_tokens_cache_and_latency() {
        let mut t = ModelTelemetry::default();
        t.collect_from_step(&json!({
            "name": "model/select_ref",
            "model": "gpt-test",
            "latency_ms": 120,
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 50,
                "total_tokens": 550,
                "prompt_tokens_details": { "cached_tokens": 200 }
            }
        }));
        t.collect_from_step(&json!({
            "name": "model/judge",
            "model": "gpt-test",
            "latency_ms": 280,
            "usage": {
                "input_tokens": 800,
                "output_tokens": 80,
                "cache_read_tokens": 300,
                "reasoning_tokens": 40
            }
        }));
        assert_eq!(t.calls, 2);
        assert_eq!(t.total_latency_ms, 400);
        assert_eq!(t.average_latency_ms(), 200);
        assert_eq!(t.max_latency_ms, 280);
        assert_eq!(t.prompt_tokens, 1300);
        assert_eq!(t.completion_tokens, 130);
        assert_eq!(t.total_tokens, 1430);
        assert_eq!(t.cached_tokens, 500);
        assert_eq!(t.reasoning_tokens, 40);
    }

    #[test]
    fn summarize_step_produces_plain_readable_labels_without_cleartext_schemes() {
        let open = json!({
            "name": "browser.open",
            "args": { "url": "https://datatables.net/examples/zero_configuration.html" }
        });
        let open_summary = summarize_step(&open);
        assert!(open_summary.starts_with("Open "), "{open_summary}");
        assert!(
            open_summary.contains("datatables.net/examples/zero_configuration.html"),
            "{open_summary}"
        );
        assert!(!escape_text(&open_summary).contains("https://"));

        let click = json!({
            "name": "browser.click",
            "args": { "role": "button", "name": "Age: Activate to sort" }
        });
        assert_eq!(summarize_step(&click), "Click \"Age: Activate to sort\"");

        let typed = json!({
            "name": "browser.type",
            "args": { "role": "searchbox", "name": "Search:", "text": "Tokyo" }
        });
        assert_eq!(summarize_step(&typed), "Type \"Tokyo\" into \"Search:\"");

        let read_assert = json!({
            "name": "browser.read",
            "args": { "css": "#example tbody tr:first-child" },
            "assertions": [{ "path": "$.text", "comparison": "contains", "expected": "Shou Itou", "passed": true }]
        });
        assert!(
            summarize_step(&read_assert).contains("Shou Itou"),
            "{}",
            summarize_step(&read_assert)
        );

        let http_step = json!({
            "name": "http.request",
            "args": { "method": "post", "url": "https://api.example.test/v1/orders" }
        });
        assert_eq!(
            summarize_step(&http_step),
            "POST api.example.test/v1/orders"
        );

        let drag_step = json!({
            "name": "browser.drag",
            "args": { "from": { "name": "Card A" }, "to": { "name": "Done" } }
        });
        assert_eq!(summarize_step(&drag_step), "Drag \"Card A\" -> \"Done\"");

        let cli_step = json!({
            "name": "cli.run",
            "args": { "command": "/usr/local/bin/da" }
        });
        assert_eq!(summarize_step(&cli_step), "Run da");

        let model_step = json!({
            "name": "model.act",
            "args": { "goal": "Sort table by age" }
        });
        assert_eq!(summarize_step(&model_step), "Model: Sort table by age");

        assert_eq!(step_action_kind("browser.click"), "click");
        assert_eq!(step_action_kind("browser.type"), "type");
        assert_eq!(step_action_kind("browser.drag"), "drag");
        assert_eq!(step_action_kind("android.tap_on"), "click");
        assert_eq!(step_action_kind("android.long_press"), "click");
        assert_eq!(step_action_kind("android.swipe"), "drag");
        assert_eq!(step_action_kind("android.input_text"), "type");
        assert_eq!(step_action_kind("http.request"), "step");

        assert_eq!(
            summarize_step(&json!({
                "name": "android.launch",
                "args": { "package": "com.miui.calculator" }
            })),
            "Launch com.miui.calculator"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.tap_on",
                "args": { "content_desc": "plus" }
            })),
            "Tap \"plus\""
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.tap_on",
                "args": { "text": "Add to Cart", "nth": 1 }
            })),
            "Tap \"Add to Cart\" [1]"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.tap_on",
                "args": { "class": "android.widget.EditText", "nth": 0 }
            })),
            "Tap EditText [0]"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.read",
                "args": { "contains": "Studio Pro" }
            })),
            "Read \"Studio Pro\""
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.swipe",
                "args": { "from_x": 600, "from_y": 1800, "to_x": 600, "to_y": 1100 }
            })),
            "Swipe (600, 1800) -> (600, 1100)"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.press",
                "args": { "key": "back" }
            })),
            "Press back"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.read",
                "args": { "resource_id": "com.miui.calculator:id/result" }
            })),
            "Read com.miui.calculator:id/result"
        );
        assert_eq!(
            summarize_step(&json!({ "name": "android.devices", "args": {} })),
            "List Android devices"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.stop",
                "args": { "package": "com.android.settings" }
            })),
            "Stop com.android.settings"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.clear",
                "args": { "package": "com.example.app", "confirm": true }
            })),
            "Clear data com.example.app"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.forward",
                "args": { "local": "tcp:8080", "remote": "tcp:8080", "reverse": true }
            })),
            "Reverse tcp:8080 -> tcp:8080"
        );
        assert_eq!(
            summarize_step(&json!({
                "name": "android.long_press",
                "args": { "text": "Delete" }
            })),
            "Long press \"Delete\""
        );
    }

    #[test]
    fn extract_target_focus_normalizes_points_and_disables_zoom_for_drags() {
        let click_bounds = json!({
            "x": 300,
            "y": 140,
            "width": 100,
            "height": 40,
            "point": { "x": 350, "y": 160 },
            "viewport": { "width": 1000, "height": 800 }
        });
        let click_focus =
            extract_target_focus_with_fallback(&click_bounds, None).expect("focus for click");
        assert!((click_focus.x_pct - 35.0).abs() < 0.01);
        assert!((click_focus.y_pct - 20.0).abs() < 0.01);
        assert!(click_focus.zoomable);

        let fallback_bounds = json!({
            "point": { "x": 360, "y": 640 }
        });
        let fallback_focus =
            extract_target_focus_with_fallback(&fallback_bounds, Some((720, 1280)))
                .expect("focus via fallback dimensions");
        assert!((fallback_focus.x_pct - 50.0).abs() < 0.01);
        assert!((fallback_focus.y_pct - 50.0).abs() < 0.01);
        assert!(fallback_focus.zoomable);

        let drag_bounds = json!({
            "from": { "x": 100, "y": 100 },
            "to": { "x": 500, "y": 300 },
            "viewport": { "width": 1000, "height": 800 }
        });
        let drag_focus =
            extract_target_focus_with_fallback(&drag_bounds, None).expect("focus for drag");
        assert!((drag_focus.x_pct - 50.0).abs() < 0.01);
        assert!((drag_focus.y_pct - 37.5).abs() < 0.01);
        assert!(!drag_focus.zoomable);

        assert!(duration_track_weight(10_000) > duration_track_weight(100));
        assert!(duration_track_weight(100) > duration_track_weight(1));
        assert!(duration_track_weight(0) >= 12);
    }

    #[test]
    fn case_slug_failure_anchor_and_viewer_hash_routing_are_well_formed() {
        assert_eq!(case_slug("Login & Checkout Flow!"), "login-checkout-flow");
        assert_eq!(case_slug("   ---   "), "case");
        assert_eq!(failure_anchor(0), "#case=1&step=last-error");
        assert_eq!(failure_anchor(4), "#case=5&step=last-error");
        assert!(VIEWER_SCRIPT.contains("applyHash"));
        assert!(VIEWER_SCRIPT.contains("hashchange"));
        assert!(VIEWER_SCRIPT.contains("last-error"));
        assert!(VIEWER_SCRIPT.contains("runner-step"));
        assert!(VIEWER_SCRIPT.contains("data-case-slug"));
    }
}
