//! Renders `da list` results.

use super::*;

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
