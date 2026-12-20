//! Selecting cases by the classification they declare and by the changed
//! repository paths their `covers` globs match.
//!
//! Filters are domain-neutral: they compare strings the case declares and know
//! nothing about what a project, suite, layer or tag means, and path matching
//! is plain string globbing with no Git or filesystem dependency.

use std::collections::BTreeSet;

use glob::{MatchOptions, Pattern};

use crate::core::case::{Case, LoadedCase};

/// Criteria that select which cases run.
///
/// Within one field the values are alternatives; different fields must all
/// match. `skip_tag` always wins over the other fields. When `changed_files`
/// is non-empty, a case is kept only when it declares `always_run`, one of its
/// `covers` globs matches a changed path, or it declares no `covers` globs and
/// `include_uncovered` is set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    /// Projects to run. Empty means every project.
    pub project: Vec<String>,
    /// Suites to run. Empty means every suite.
    pub suite: Vec<String>,
    /// Layers to run. Empty means every layer.
    pub layer: Vec<String>,
    /// Tags to run. Empty means every tag.
    pub tag: Vec<String>,
    /// Tags that exclude a case, whatever the other fields say.
    pub skip_tag: Vec<String>,
    /// Normalized repo-relative changed paths. Empty disables changed-file selection.
    pub changed_files: Vec<String>,
    /// Whether changed-file selection was explicitly requested. An explicit
    /// zero-line diff still selects only `always_run`/uncovered cases.
    pub changed_selection: bool,
    /// Keep cases that declare no `covers` globs when changed-file selection is active.
    pub include_uncovered: bool,
}

/// Why selection kept a case when changed-file filtering is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchReason {
    /// One `covers` glob matched one changed path.
    ChangedPath {
        /// The normalized changed path, using `/` separators.
        path: String,
        /// The normalized `covers` glob that matched it.
        glob: String,
    },
    /// The case or its workspace project declares `always_run: true`.
    AlwaysRun,
    /// The case declares no `covers` globs and `--include-uncovered` is set.
    Uncovered,
}

/// Matching options shared by every `covers` glob: case-sensitive, with `*`
/// and `?` confined to one path segment and only `**` crossing `/`.
const GLOB_OPTIONS: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

impl Filters {
    /// Whether no filter was given, so every case runs.
    pub fn is_empty(&self) -> bool {
        self.project.is_empty()
            && self.suite.is_empty()
            && self.layer.is_empty()
            && self.tag.is_empty()
            && self.skip_tag.is_empty()
            && !self.has_changed_file_filter()
    }

    /// Whether changed-file selection is active, including an explicit empty list.
    pub fn has_changed_file_filter(&self) -> bool {
        self.changed_selection || !self.changed_files.is_empty()
    }

    /// A copy with only the changed-file selection criteria.
    ///
    /// `da lint` uses this so classification filters (`--project`, `--suite`,
    /// `--layer`, `--tag`, `--skip-tag`) stay the `--against` strength guard
    /// instead of removing cases from the lint report.
    pub fn changed_file_only(&self) -> Self {
        Self {
            project: Vec::new(),
            suite: Vec::new(),
            layer: Vec::new(),
            tag: Vec::new(),
            skip_tag: Vec::new(),
            changed_files: self.changed_files.clone(),
            changed_selection: self.changed_selection,
            include_uncovered: self.include_uncovered,
        }
    }

    /// Whether the filters select `case`.
    pub fn matches(&self, case: &Case) -> bool {
        self.selection_reasons(case).is_some()
    }

    /// Why the filters select `case`, or `None` when they exclude it.
    ///
    /// Without changed files every classification match selects the case and
    /// the reasons are empty. With changed files the reasons name each matched
    /// path and glob, or `always_run` / `uncovered`.
    pub fn selection_reasons(&self, case: &Case) -> Option<Vec<MatchReason>> {
        if !self.classification_matches(case) {
            return None;
        }
        if !self.has_changed_file_filter() {
            return Some(Vec::new());
        }
        let mut reasons = Vec::new();
        for changed in &self.changed_files {
            for glob in &case.covers {
                if glob_matches(glob, changed) {
                    reasons.push(MatchReason::ChangedPath {
                        path: changed.clone(),
                        glob: glob.clone(),
                    });
                }
            }
        }
        if case.always_run {
            reasons.push(MatchReason::AlwaysRun);
        }
        if reasons.is_empty() && case.covers.is_empty() && self.include_uncovered {
            reasons.push(MatchReason::Uncovered);
        }
        if reasons.is_empty() {
            None
        } else {
            Some(reasons)
        }
    }

    /// Whether the project, suite, layer and tag criteria select `case`.
    fn classification_matches(&self, case: &Case) -> bool {
        matches_one(&self.project, case.project.as_deref())
            && matches_one(&self.suite, case.suite.as_deref())
            && matches_one(&self.layer, case.layer.as_deref())
            && (self.tag.is_empty() || case.tags.iter().any(|tag| self.tag.contains(tag)))
            && !case.tags.iter().any(|tag| self.skip_tag.contains(tag))
    }

    /// The filters as command-line options, for an error message.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        for value in &self.project {
            parts.push(format!("--project {}", quote(value)));
        }
        for value in &self.suite {
            parts.push(format!("--suite {}", quote(value)));
        }
        for value in &self.layer {
            parts.push(format!("--layer {}", quote(value)));
        }
        for value in &self.tag {
            parts.push(format!("--tag {}", quote(value)));
        }
        for value in &self.skip_tag {
            parts.push(format!("--skip-tag {}", quote(value)));
        }
        if self.has_changed_file_filter() {
            if self.changed_files.is_empty() {
                parts.push("--changed-file <none>".to_string());
            }
            for value in &self.changed_files {
                parts.push(format!("--changed-file {}", quote(value)));
            }
        }
        if self.include_uncovered {
            parts.push("--include-uncovered".to_string());
        }
        parts.join(" ")
    }
}

/// Whether `value` satisfies one field's alternatives.
///
/// An empty filter accepts everything; a case that does not declare the field
/// matches no filter for it, because there is nothing to compare.
fn matches_one(wanted: &[String], value: Option<&str>) -> bool {
    wanted.is_empty() || value.is_some_and(|value| wanted.iter().any(|want| want == value))
}

/// Normalizes a repo-relative path or a `covers` glob to `/` separators.
///
/// Backslashes become `/`, leading `./` segments are removed and surrounding
/// whitespace is trimmed, so Windows, Linux and macOS callers and case files
/// match identically.
pub fn normalize_path(input: &str) -> String {
    let trimmed = input.trim();
    let replaced = trimmed.replace('\\', "/");
    let mut path = replaced.as_str();
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    path.to_string()
}

/// Whether `case` declares no `covers` globs and is not `always_run`.
pub fn is_uncovered(case: &Case) -> bool {
    case.covers.is_empty() && !case.always_run
}

/// Whether `glob` matches the normalized relative `path`.
///
/// An invalid glob matches nothing, so selection fails closed.
pub fn glob_matches(glob: &str, path: &str) -> bool {
    let pattern = normalize_path(glob);
    match Pattern::new(&pattern) {
        Ok(compiled) => compiled.matches_with(path, GLOB_OPTIONS),
        Err(_) => false,
    }
}

/// Whether `glob` is a syntactically valid `covers` pattern.
pub fn validate_glob(glob: &str) -> Result<(), String> {
    let normalized = normalize_path(glob);
    Pattern::new(&normalized)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The classification values that the discovered cases actually use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Available {
    /// Every declared project, sorted.
    pub projects: BTreeSet<String>,
    /// Every declared suite, sorted.
    pub suites: BTreeSet<String>,
    /// Every declared layer, sorted.
    pub layers: BTreeSet<String>,
    /// Every declared tag, sorted.
    pub tags: BTreeSet<String>,
}

impl Available {
    /// Collects the classification of every loaded case.
    pub fn of(cases: &[LoadedCase]) -> Self {
        let mut available = Self::default();
        for loaded in cases {
            let case = &loaded.case;
            if let Some(project) = &case.project {
                available.projects.insert(project.clone());
            }
            if let Some(suite) = &case.suite {
                available.suites.insert(suite.clone());
            }
            if let Some(layer) = &case.layer {
                available.layers.insert(layer.clone());
            }
            for tag in &case.tags {
                available.tags.insert(tag.clone());
            }
        }
        available
    }
}

/// The message shown when the filters select no case.
///
/// It names the filters and every value that does exist, so a typo is visible
/// without running the cases one by one.
pub fn no_match_message(filters: &Filters, available: &Available) -> String {
    format!(
        "no case matched {}; the discovered cases use project: {}; suite: {}; layer: {}; tags: {}; check the spelling or remove a filter",
        filters.describe(),
        list(&available.projects),
        list(&available.suites),
        list(&available.layers),
        list(&available.tags),
    )
}

/// Like [`no_match_message`], and explains uncovered cases when changed-file
/// selection excluded every case.
pub fn no_match_message_with_uncovered(
    filters: &Filters,
    available: &Available,
    uncovered_count: usize,
) -> String {
    let mut message = no_match_message(filters, available);
    if filters.has_changed_file_filter() && uncovered_count > 0 {
        message.push_str(&format!(
            "; {uncovered_count} discovered case(s) declare no `covers` globs and are selected only with `--include-uncovered` or `always_run: true`"
        ));
    }
    message
}

fn list(values: &BTreeSet<String>) -> String {
    if values.is_empty() {
        "none".to_string()
    } else {
        values
            .iter()
            .map(|value| format!("`{value}`"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn quote(value: &str) -> String {
    format!("\"{value}\"")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;

    fn case_with(
        project: Option<&str>,
        suite: Option<&str>,
        layer: Option<&str>,
        tags: &[&str],
    ) -> Case {
        Case {
            name: "case".to_string(),
            vars: BTreeMap::new(),
            project: project.map(str::to_string),
            suite: suite.map(str::to_string),
            layer: layer.map(str::to_string),
            tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
            covers: Vec::new(),
            always_run: false,
            observe: Vec::new(),
            on_overlay: Vec::new(),
            steps: Vec::new(),
            finally: Vec::new(),
        }
    }

    fn case_with_covers(covers: &[&str], always_run: bool) -> Case {
        let mut case = case_with(None, None, None, &[]);
        case.covers = covers.iter().map(|cover| (*cover).to_string()).collect();
        case.always_run = always_run;
        case
    }

    fn loaded(case: Case) -> LoadedCase {
        LoadedCase::new(PathBuf::from("case.yaml"), case)
    }

    #[test]
    fn no_filters_select_every_case() {
        let filters = Filters::default();
        let case = case_with(None, None, None, &[]);

        assert!(filters.is_empty());
        assert!(filters.matches(&case));
    }

    #[test]
    fn values_of_one_field_are_alternatives() {
        let filters = Filters {
            layer: vec!["api".to_string(), "cli".to_string()],
            ..Filters::default()
        };

        assert!(filters.matches(&case_with(None, None, Some("api"), &[])));
        assert!(filters.matches(&case_with(None, None, Some("cli"), &[])));
        assert!(!filters.matches(&case_with(None, None, Some("ui"), &[])));
    }

    #[test]
    fn different_fields_must_all_match() {
        let filters = Filters {
            project: vec!["shop".to_string()],
            layer: vec!["api".to_string()],
            tag: vec!["smoke".to_string(), "fast".to_string()],
            ..Filters::default()
        };

        assert!(filters.matches(&case_with(Some("shop"), None, Some("api"), &["fast"])));
        assert!(!filters.matches(&case_with(Some("other"), None, Some("api"), &["fast"])));
        assert!(!filters.matches(&case_with(Some("shop"), None, Some("cli"), &["fast"])));
        assert!(!filters.matches(&case_with(Some("shop"), None, Some("api"), &["slow"])));
    }

    #[test]
    fn a_case_without_the_field_matches_no_filter_for_it() {
        let filters = Filters {
            project: vec!["shop".to_string()],
            ..Filters::default()
        };

        assert!(!filters.matches(&case_with(None, None, None, &[])));
    }

    #[test]
    fn a_tag_filter_needs_one_of_the_tags() {
        let filters = Filters {
            tag: vec!["smoke".to_string(), "fast".to_string()],
            ..Filters::default()
        };

        assert!(filters.matches(&case_with(None, None, None, &["slow", "smoke"])));
        assert!(!filters.matches(&case_with(None, None, None, &["slow"])));
        assert!(!filters.matches(&case_with(None, None, None, &[])));
    }

    #[test]
    fn a_skipped_tag_excludes_the_case_whatever_the_other_fields_say() {
        let filters = Filters {
            layer: vec!["api".to_string()],
            skip_tag: vec!["slow".to_string()],
            ..Filters::default()
        };

        assert!(filters.matches(&case_with(None, None, Some("api"), &["smoke"])));
        assert!(!filters.matches(&case_with(None, None, Some("api"), &["slow"])));
    }

    #[test]
    fn values_match_exactly_and_are_case_sensitive() {
        let filters = Filters {
            layer: vec!["api".to_string()],
            ..Filters::default()
        };

        assert!(!filters.matches(&case_with(None, None, Some("Api"), &[])));
        assert!(!filters.matches(&case_with(None, None, Some("api "), &[])));
    }

    #[test]
    fn available_collects_every_value_once_in_sorted_order() {
        let cases = vec![
            loaded(case_with(
                Some("shop"),
                Some("smoke"),
                Some("api"),
                &["smoke", "fast"],
            )),
            loaded(case_with(Some("billing"), None, Some("cli"), &["fast"])),
            loaded(case_with(None, None, None, &[])),
        ];

        let available = Available::of(&cases);

        assert_eq!(
            available.projects,
            BTreeSet::from(["billing".to_string(), "shop".to_string()])
        );
        assert_eq!(available.suites, BTreeSet::from(["smoke".to_string()]));
        assert_eq!(
            available.layers,
            BTreeSet::from(["api".to_string(), "cli".to_string()])
        );
        assert_eq!(
            available.tags,
            BTreeSet::from(["fast".to_string(), "smoke".to_string()])
        );
    }

    #[test]
    fn the_no_match_message_names_the_filters_and_the_available_values() {
        let filters = Filters {
            layer: vec!["api".to_string()],
            tag: vec!["smoke".to_string()],
            ..Filters::default()
        };
        let available = Available {
            projects: BTreeSet::from(["shop".to_string()]),
            suites: BTreeSet::new(),
            layers: BTreeSet::from(["cli".to_string()]),
            tags: BTreeSet::from(["fast".to_string()]),
        };

        let message = no_match_message(&filters, &available);

        assert!(message.contains("--layer \"api\""), "got: {message}");
        assert!(message.contains("--tag \"smoke\""), "got: {message}");
        assert!(message.contains("`shop`"), "got: {message}");
        assert!(message.contains("suite: none"), "got: {message}");
        assert!(message.contains("`cli`"), "got: {message}");
        assert!(message.contains("`fast`"), "got: {message}");
        assert!(message.contains("check the spelling"), "got: {message}");
    }

    #[test]
    fn a_description_lists_repeated_options_once_per_value() {
        let filters = Filters {
            project: vec!["shop".to_string(), "billing".to_string()],
            skip_tag: vec!["slow".to_string()],
            ..Filters::default()
        };

        assert_eq!(
            filters.describe(),
            "--project \"shop\" --project \"billing\" --skip-tag \"slow\""
        );
    }

    #[test]
    fn covers_globs_select_by_changed_path_with_explainable_reasons() {
        let filters = Filters {
            changed_files: vec!["src/orders/create.rs".to_string()],
            ..Filters::default()
        };
        let case = case_with_covers(&["src/orders/**", "src/orders/*.rs"], false);

        assert_eq!(
            filters.selection_reasons(&case),
            Some(vec![
                MatchReason::ChangedPath {
                    path: "src/orders/create.rs".to_string(),
                    glob: "src/orders/**".to_string(),
                },
                MatchReason::ChangedPath {
                    path: "src/orders/create.rs".to_string(),
                    glob: "src/orders/*.rs".to_string(),
                },
            ])
        );
        assert!(!filters.matches(&case_with_covers(&["src/billing/**"], false)));
    }

    #[test]
    fn single_star_stays_inside_one_segment_and_double_star_crosses_directories() {
        let filters = Filters {
            changed_files: vec![
                "src/orders/nested/create.rs".to_string(),
                "src/orders/create.rs".to_string(),
            ],
            ..Filters::default()
        };
        let shallow = case_with_covers(&["src/orders/*.rs"], false);
        let reasons = filters
            .selection_reasons(&shallow)
            .expect("shallow matches");
        assert_eq!(reasons.len(), 1);
        assert_eq!(
            reasons[0],
            MatchReason::ChangedPath {
                path: "src/orders/create.rs".to_string(),
                glob: "src/orders/*.rs".to_string(),
            }
        );

        let deep = case_with_covers(&["src/orders/**"], false);
        assert_eq!(filters.selection_reasons(&deep).map(|r| r.len()), Some(2));
    }

    #[test]
    fn always_run_and_include_uncovered_control_cases_without_covers() {
        let filters = Filters {
            changed_files: vec!["docs/readme.md".to_string()],
            ..Filters::default()
        };

        assert_eq!(
            filters.selection_reasons(&case_with_covers(&[], false)),
            None
        );
        assert_eq!(
            filters.selection_reasons(&case_with_covers(&[], true)),
            Some(vec![MatchReason::AlwaysRun])
        );

        let uncovered = Filters {
            include_uncovered: true,
            ..filters.clone()
        };
        assert_eq!(
            uncovered.selection_reasons(&case_with_covers(&[], false)),
            Some(vec![MatchReason::Uncovered])
        );
        assert_eq!(
            uncovered.selection_reasons(&case_with_covers(&["src/**"], false)),
            None
        );
    }

    #[test]
    fn skip_tag_still_wins_when_a_covers_glob_matches() {
        let filters = Filters {
            skip_tag: vec!["slow".to_string()],
            changed_files: vec!["src/orders/create.rs".to_string()],
            ..Filters::default()
        };
        let mut case = case_with(None, None, None, &["slow"]);
        case.covers = vec!["src/orders/**".to_string()];

        assert!(!filters.matches(&case));
    }

    #[test]
    fn path_normalization_makes_windows_paths_match_on_every_platform() {
        assert_eq!(
            normalize_path("src\\orders\\create.rs"),
            "src/orders/create.rs"
        );
        assert_eq!(
            normalize_path("  ./src/orders/create.rs \n"),
            "src/orders/create.rs"
        );
        assert!(glob_matches("src\\orders\\**", "src/orders/create.rs"));
        assert!(glob_matches("api/schema/*.json", "api/schema/order.json"));
        assert!(!glob_matches(
            "api/schema/*.json",
            "api/schema/nested/order.json"
        ));
        assert!(!glob_matches(
            "src/orders/[unclosed",
            "src/orders/create.rs"
        ));
        assert!(validate_glob("src/orders/[unclosed").is_err());
        assert!(validate_glob("src/orders/**").is_ok());
    }

    #[test]
    fn the_no_match_message_explains_uncovered_cases_for_changed_files() {
        let filters = Filters {
            changed_files: vec!["docs/readme.md".to_string()],
            ..Filters::default()
        };
        let available = Available::default();

        let message = no_match_message_with_uncovered(&filters, &available, 3);

        assert!(
            message.contains("--changed-file \"docs/readme.md\""),
            "got: {message}"
        );
        assert!(
            message.contains("3 discovered case(s) declare no `covers` globs"),
            "got: {message}"
        );
    }

    #[test]
    fn is_uncovered_counts_only_cases_without_covers_or_always_run() {
        assert!(is_uncovered(&case_with_covers(&[], false)));
        assert!(!is_uncovered(&case_with_covers(&["src/**"], false)));
        assert!(!is_uncovered(&case_with_covers(&[], true)));
    }

    #[test]
    fn an_explicit_empty_changed_selection_still_keeps_always_run_only() {
        let filters = Filters {
            changed_selection: true,
            ..Filters::default()
        };

        assert!(!filters.is_empty());
        assert!(filters.has_changed_file_filter());
        assert_eq!(
            filters.selection_reasons(&case_with_covers(&["src/**"], false)),
            None
        );
        assert_eq!(
            filters.selection_reasons(&case_with_covers(&[], false)),
            None
        );
        assert_eq!(
            filters.selection_reasons(&case_with_covers(&[], true)),
            Some(vec![MatchReason::AlwaysRun])
        );
        assert!(
            filters.describe().contains("--changed-file <none>"),
            "got: {}",
            filters.describe()
        );

        let with_uncovered = Filters {
            include_uncovered: true,
            ..filters
        };
        assert_eq!(
            with_uncovered.selection_reasons(&case_with_covers(&[], false)),
            Some(vec![MatchReason::Uncovered])
        );
    }

    #[test]
    fn changed_file_only_drops_classification_and_keeps_changed_selection() {
        let filters = Filters {
            project: vec!["shop".to_string()],
            suite: vec!["smoke".to_string()],
            layer: vec!["api".to_string()],
            tag: vec!["fast".to_string()],
            skip_tag: vec!["slow".to_string()],
            changed_files: vec!["src/orders/create.rs".to_string()],
            changed_selection: true,
            include_uncovered: true,
        };
        let changed = filters.changed_file_only();

        assert_eq!(
            changed,
            Filters {
                changed_files: vec!["src/orders/create.rs".to_string()],
                changed_selection: true,
                include_uncovered: true,
                ..Filters::default()
            }
        );
        let mut skipped_covered = case_with(None, None, None, &["slow"]);
        skipped_covered.covers = vec!["src/orders/**".to_string()];
        assert!(changed.matches(&skipped_covered));
        assert!(!filters.matches(&skipped_covered));
        assert_eq!(
            changed.selection_reasons(&case_with_covers(&["src/orders/**"], false)),
            Some(vec![MatchReason::ChangedPath {
                path: "src/orders/create.rs".to_string(),
                glob: "src/orders/**".to_string(),
            }])
        );
    }
}
