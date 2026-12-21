//! Renders `da lint` and `da schema` results.

use super::*;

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
