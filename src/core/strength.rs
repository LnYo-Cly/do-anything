//! Static assertion-strength comparison between candidate and baseline cases.
//!
//! An automated repair loop can make a failing suite pass by deleting cases,
//! removing assertions, loosening matchers, marking steps `optional: true`,
//! excluding cases via tags, widening retry budgets, or replacing structured
//! locators with fragile arguments that emit lint warnings. This module
//! compares parsed cases without running any step and reports every reduction
//! in contract strength.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::core::case::{self, Case, Expectation, LifecycleHooks, LoadedCase, Matcher, Step};
use crate::core::filter::Filters;
use crate::core::paths;
use crate::core::registry::Registry;
use crate::core::secrets::Secrets;

/// Weight of one preserved expectation path when aligning baseline and candidate steps.
const EXPECT_PATH_WEIGHT: u64 = 1_000;

/// One static contract-strength reduction detected against a baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrengthFinding {
    /// Candidate file (or baseline file when the entire case was deleted).
    pub file: PathBuf,
    /// Baseline file paired with this finding.
    pub baseline_file: PathBuf,
    /// Case name declared by the case.
    pub case_name: String,
    /// Machine-readable category identifier.
    pub kind: &'static str,
    /// Actionable description of what was weakened.
    pub message: String,
    /// Whether `--allow-weaken` explicitly acknowledged this finding.
    pub acknowledged: bool,
}

/// Lifecycle hook steps declared by a file or project scope, paired by owner.
///
/// Project-level hooks pair by project name. File-level hooks pair by owning
/// project (when the scope came from a workspace) and the file's path relative
/// to each input root. A scope is reported even when it declares no hooks, so
/// dropping a baseline hook is visible.
#[derive(Debug, Clone, Default)]
pub struct HookScope {
    /// Project name for project-level hooks; `None` for file-level hooks.
    pub project: Option<String>,
    /// Project that owns a workspace file-level hook scope; `None` for direct
    /// runs and for project-level scopes.
    pub owner: Option<String>,
    /// File that declares the hooks: a case file, or the workspace config.
    pub file: PathBuf,
    /// Variables visible to the hook steps, used to resolve fragile-step warnings.
    pub vars: BTreeMap<String, String>,
    /// Hook steps by lifecycle phase.
    pub hooks: LifecycleHooks,
}

/// Parameters for comparing candidate cases against a baseline set.
pub struct StrengthCheck<'a> {
    /// Baseline paths passed to `--against`.
    pub baseline_inputs: &'a [PathBuf],
    /// Parsed baseline cases.
    pub baseline_cases: &'a [LoadedCase],
    /// Candidate paths passed to `da lint`.
    pub candidate_inputs: &'a [PathBuf],
    /// Parsed candidate cases.
    pub candidate_cases: &'a [LoadedCase],
    /// File-level and project-level lifecycle hooks declared around the baseline cases.
    pub baseline_hooks: &'a [HookScope],
    /// File-level and project-level lifecycle hooks declared around the candidate cases.
    pub candidate_hooks: &'a [HookScope],
    /// Step registry used to evaluate step lint warnings.
    pub registry: &'a Registry,
    /// Active CLI filters (`--tag`, `--skip-tag`, `--project`, `--suite`, `--layer`).
    pub filters: &'a Filters,
    /// Whether `--allow-weaken <reason>` was supplied.
    pub acknowledged: bool,
}

/// Compares `candidate_cases` against `baseline_cases` and returns every
/// detected reduction in assertion or coverage strength.
pub fn compare_strength(check: &StrengthCheck<'_>, secrets: &mut Secrets) -> Vec<StrengthFinding> {
    let mut findings = Vec::new();
    let pairs = pair_cases(
        check.baseline_inputs,
        check.baseline_cases,
        check.candidate_inputs,
        check.candidate_cases,
    );

    for pair in pairs {
        match pair {
            CasePair::Deleted(baseline) => {
                findings.push(StrengthFinding {
                    file: baseline.path.clone(),
                    baseline_file: baseline.path.clone(),
                    case_name: baseline.case.name.clone(),
                    kind: "case_deleted",
                    message: format!(
                        "case `{}` present in baseline `{}` is missing from candidate cases",
                        baseline.case.name,
                        paths::display(&baseline.path)
                    ),
                    acknowledged: check.acknowledged,
                });
            }
            CasePair::Matched {
                baseline,
                candidate,
            } => {
                let site = FindingSite {
                    baseline_file: &baseline.path,
                    candidate_file: &candidate.path,
                    case_name: &candidate.case.name,
                    acknowledged: check.acknowledged,
                };
                compare_paired_case(
                    baseline,
                    candidate,
                    &site,
                    check.registry,
                    check.filters,
                    secrets,
                    &mut findings,
                );
            }
        }
    }

    compare_lifecycle_hooks(check, secrets, &mut findings);
    findings
}

/// Where a finding is reported: the paired files and the case or hook it belongs to.
struct FindingSite<'a> {
    baseline_file: &'a Path,
    candidate_file: &'a Path,
    case_name: &'a str,
    acknowledged: bool,
}

impl FindingSite<'_> {
    fn push(&self, findings: &mut Vec<StrengthFinding>, kind: &'static str, message: String) {
        findings.push(StrengthFinding {
            file: self.candidate_file.to_path_buf(),
            baseline_file: self.baseline_file.to_path_buf(),
            case_name: self.case_name.to_string(),
            kind,
            message,
            acknowledged: self.acknowledged,
        });
    }
}

enum CasePair<'a> {
    Matched {
        baseline: &'a LoadedCase,
        candidate: &'a LoadedCase,
    },
    Deleted(&'a LoadedCase),
}

fn pair_cases<'a>(
    baseline_inputs: &[PathBuf],
    baseline_cases: &'a [LoadedCase],
    candidate_inputs: &[PathBuf],
    candidate_cases: &'a [LoadedCase],
) -> Vec<CasePair<'a>> {
    // When both sides name one file directly, pair those two files even if
    // their filenames or declared case names differ.
    if baseline_inputs.len() == 1
        && candidate_inputs.len() == 1
        && baseline_cases.len() == 1
        && candidate_cases.len() == 1
        && !baseline_inputs[0].is_dir()
        && !candidate_inputs[0].is_dir()
    {
        return vec![CasePair::Matched {
            baseline: &baseline_cases[0],
            candidate: &candidate_cases[0],
        }];
    }

    let base_keys: Vec<(Option<&str>, String)> = baseline_cases
        .iter()
        .map(|loaded| case_pair_key(loaded, baseline_inputs))
        .collect();
    let cand_keys: Vec<(Option<&str>, String)> = candidate_cases
        .iter()
        .map(|loaded| case_pair_key(loaded, candidate_inputs))
        .collect();

    let mut cand_used = vec![false; candidate_cases.len()];
    let mut matched: Vec<Option<&'a LoadedCase>> = vec![None; baseline_cases.len()];

    // Pass 1: exact (relative_path, case_name) match.
    for (b_idx, baseline) in baseline_cases.iter().enumerate() {
        if let Some(c_idx) = candidate_cases.iter().enumerate().position(|(idx, cand)| {
            !cand_used[idx]
                && cand_keys[idx] == base_keys[b_idx]
                && cand.case.name == baseline.case.name
        }) {
            cand_used[c_idx] = true;
            matched[b_idx] = Some(&candidate_cases[c_idx]);
        }
    }

    // Pass 2: same relative file path when `name:` inside the file changed.
    for (b_idx, slot) in matched.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        if let Some(c_idx) = candidate_cases
            .iter()
            .enumerate()
            .position(|(idx, _)| !cand_used[idx] && cand_keys[idx] == base_keys[b_idx])
        {
            cand_used[c_idx] = true;
            *slot = Some(&candidate_cases[c_idx]);
        }
    }

    baseline_cases
        .iter()
        .zip(matched)
        .map(|(baseline, candidate)| match candidate {
            Some(candidate) => CasePair::Matched {
                baseline,
                candidate,
            },
            None => CasePair::Deleted(baseline),
        })
        .collect()
}

/// Pairs cases by declared project (workspace loaders fill it in) and relative
/// file path so same-named files from different projects cannot cross-match.
fn case_pair_key<'a>(loaded: &'a LoadedCase, roots: &[PathBuf]) -> (Option<&'a str>, String) {
    (
        loaded.case.project.as_deref(),
        relative_case_key(&loaded.path, roots),
    )
}

fn relative_case_key(file: &Path, roots: &[PathBuf]) -> String {
    let mut best: Option<&Path> = None;
    for root in roots {
        if root.is_dir()
            && let Ok(stripped) = file.strip_prefix(root)
            && best.is_none_or(|prev| stripped.as_os_str().len() < prev.as_os_str().len())
        {
            best = Some(stripped);
        }
    }
    if let Some(stripped) = best {
        return normalize_key(&paths::display(stripped));
    }
    file.file_name()
        .map(|name| normalize_key(&name.to_string_lossy()))
        .unwrap_or_else(|| normalize_key(&paths::display(file)))
}

fn normalize_key(raw: &str) -> String {
    let mut text = raw.replace('\\', "/");
    while let Some(rest) = text.strip_prefix("./") {
        text = rest.to_string();
    }
    text
}

#[allow(clippy::too_many_arguments)] // Keeps per-case comparison inputs explicit without an intermediate wrapper.
fn compare_paired_case(
    baseline: &LoadedCase,
    candidate: &LoadedCase,
    site: &FindingSite<'_>,
    registry: &Registry,
    filters: &Filters,
    secrets: &mut Secrets,
    findings: &mut Vec<StrengthFinding>,
) {
    check_filters(baseline, candidate, site, filters, findings);
    compare_observations(baseline, candidate, site, findings);
    compare_vars(baseline, candidate, site, secrets, findings);
    compare_overlays(baseline, candidate, site, registry, secrets, findings);

    let (base_step_warnings, base_finally_warnings) =
        collect_case_step_warnings(&baseline.case, registry, secrets);
    let (cand_step_warnings, cand_finally_warnings) =
        collect_case_step_warnings(&candidate.case, registry, secrets);

    compare_step_sequence(
        site,
        "step",
        &baseline.case.steps,
        &candidate.case.steps,
        &base_step_warnings,
        &cand_step_warnings,
        findings,
    );
    compare_step_sequence(
        site,
        "finally step",
        &baseline.case.finally,
        &candidate.case.finally,
        &base_finally_warnings,
        &cand_finally_warnings,
        findings,
    );
}

fn check_filters(
    baseline: &LoadedCase,
    candidate: &LoadedCase,
    site: &FindingSite<'_>,
    filters: &Filters,
    findings: &mut Vec<StrengthFinding>,
) {
    let base_tags: BTreeSet<&str> = baseline.case.tags.iter().map(String::as_str).collect();
    let cand_tags: BTreeSet<&str> = candidate.case.tags.iter().map(String::as_str).collect();

    // Any newly added tag that matches an active `--skip-tag` excludes the case.
    for skip in &filters.skip_tag {
        if !base_tags.contains(skip.as_str()) && cand_tags.contains(skip.as_str()) {
            site.push(
                findings,
                "filter_excluded",
                format!(
                    "case `{}` added tag `{skip}` matching `--skip-tag` exclusion",
                    candidate.case.name
                ),
            );
            return;
        }
    }

    if !filters.is_empty() && filters.matches(&baseline.case) && !filters.matches(&candidate.case) {
        site.push(
            findings,
            "filter_excluded",
            format!(
                "case `{}` matched baseline filters ({}) but candidate classification/tags exclude it",
                candidate.case.name,
                filters.describe()
            ),
        );
    }
}

fn compare_observations(
    baseline: &LoadedCase,
    candidate: &LoadedCase,
    site: &FindingSite<'_>,
    findings: &mut Vec<StrengthFinding>,
) {
    for base_obs in &baseline.case.observe {
        match candidate
            .case
            .observe
            .iter()
            .find(|observation| observation.name == base_obs.name)
        {
            None => site.push(
                findings,
                "observer_deleted",
                format!(
                    "observation `{}` (`{}`) was deleted",
                    base_obs.name, base_obs.kind
                ),
            ),
            Some(cand_obs) if cand_obs.kind != base_obs.kind => site.push(
                findings,
                "observer_changed",
                format!(
                    "observation `{}`: observer changed from `{}` to `{}`",
                    base_obs.name, base_obs.kind, cand_obs.kind
                ),
            ),
            Some(cand_obs) if cand_obs.args != base_obs.args => site.push(
                findings,
                "observer_changed",
                format!(
                    "observation `{}` (`{}`): observer arguments changed",
                    base_obs.name, base_obs.kind
                ),
            ),
            Some(_) => {}
        }
    }
}

fn compare_vars(
    baseline: &LoadedCase,
    candidate: &LoadedCase,
    site: &FindingSite<'_>,
    secrets: &Secrets,
    findings: &mut Vec<StrengthFinding>,
) {
    for (name, base_value) in &baseline.case.vars {
        // A value supplied by `--var`, `--vars-file` or workspace config is not
        // a case-file default, so an override difference is not a weakening.
        if baseline.overridden_vars.contains(name) || candidate.overridden_vars.contains(name) {
            continue;
        }
        match candidate.case.vars.get(name) {
            Some(cand_value) if cand_value == base_value => {}
            Some(cand_value) => {
                let message = secrets.redact(&format!(
                    "case variable `{name}` default changed from `{base_value}` to `{cand_value}`"
                ));
                site.push(findings, "case_var_changed", message);
            }
            None => {
                let message = secrets.redact(&format!(
                    "case variable `{name}` default was removed (baseline `{base_value}`)"
                ));
                site.push(findings, "case_var_changed", message);
            }
        }
    }
}

fn compare_overlays(
    baseline: &LoadedCase,
    candidate: &LoadedCase,
    site: &FindingSite<'_>,
    registry: &Registry,
    secrets: &mut Secrets,
    findings: &mut Vec<StrengthFinding>,
) {
    for base_rule in &baseline.case.on_overlay {
        let Some(cand_rule) = candidate
            .case
            .on_overlay
            .iter()
            .find(|rule| rule.name == base_rule.name)
        else {
            continue;
        };
        if cand_rule.max_triggers > base_rule.max_triggers {
            site.push(
                findings,
                "overlay_triggers_widened",
                format!(
                    "on_overlay rule `{}`: `max_triggers` raised from {} to {}",
                    cand_rule.name, base_rule.max_triggers, cand_rule.max_triggers
                ),
            );
        }
        if cand_rule.when.action != base_rule.when.action {
            site.push(
                findings,
                "overlay_changed",
                format!(
                    "on_overlay rule `{}`: trigger probe action changed from `{}` to `{}`",
                    cand_rule.name, base_rule.when.action, cand_rule.when.action
                ),
            );
        } else {
            compare_expectations(
                site,
                &format!("on_overlay rule `{}` `when`", cand_rule.name),
                "`when.expect`",
                &base_rule.when.expect,
                &cand_rule.when.expect,
                findings,
            );
        }
        let mut base_vars = baseline.case.vars.clone();
        let mut cand_vars = candidate.case.vars.clone();
        let base_warnings =
            collect_list_warnings(&base_rule.do_steps, &mut base_vars, registry, secrets);
        let cand_warnings =
            collect_list_warnings(&cand_rule.do_steps, &mut cand_vars, registry, secrets);
        compare_step_sequence(
            site,
            &format!("on_overlay `{}` do step", cand_rule.name),
            &base_rule.do_steps,
            &cand_rule.do_steps,
            &base_warnings,
            &cand_warnings,
            findings,
        );
    }
    for cand_rule in &candidate.case.on_overlay {
        if !baseline
            .case
            .on_overlay
            .iter()
            .any(|rule| rule.name == cand_rule.name)
        {
            site.push(
                findings,
                "overlay_added",
                format!(
                    "added on_overlay rule `{}` (max_triggers: {})",
                    cand_rule.name, cand_rule.max_triggers
                ),
            );
        }
    }
}

fn compare_lifecycle_hooks(
    check: &StrengthCheck<'_>,
    secrets: &mut Secrets,
    findings: &mut Vec<StrengthFinding>,
) {
    let empty_hooks = LifecycleHooks::default();
    let empty_vars = BTreeMap::new();
    let direct_single = check.baseline_inputs.len() == 1
        && check.candidate_inputs.len() == 1
        && !check.baseline_inputs[0].is_dir()
        && !check.candidate_inputs[0].is_dir();
    for base_scope in check.baseline_hooks {
        let key = hook_scope_key(base_scope, check.baseline_inputs, direct_single);
        let cand_scope = check
            .candidate_hooks
            .iter()
            .find(|scope| hook_scope_key(scope, check.candidate_inputs, direct_single) == key);
        let owner = hook_owner_label(base_scope);
        let case_name = format!("{owner} hooks");
        let site = FindingSite {
            baseline_file: &base_scope.file,
            candidate_file: cand_scope.map_or(&base_scope.file, |scope| &scope.file),
            case_name: &case_name,
            acknowledged: check.acknowledged,
        };
        let cand_hooks = cand_scope.map_or(&empty_hooks, |scope| &scope.hooks);
        let cand_vars = cand_scope.map_or(&empty_vars, |scope| &scope.vars);
        for (phase, base_steps, cand_steps) in [
            (
                "before_all",
                &base_scope.hooks.before_all,
                &cand_hooks.before_all,
            ),
            (
                "before_each",
                &base_scope.hooks.before_each,
                &cand_hooks.before_each,
            ),
            (
                "after_each",
                &base_scope.hooks.after_each,
                &cand_hooks.after_each,
            ),
            (
                "after_all",
                &base_scope.hooks.after_all,
                &cand_hooks.after_all,
            ),
        ] {
            if base_steps.is_empty() && cand_steps.is_empty() {
                continue;
            }
            let mut base_vars = base_scope.vars.clone();
            let base_warnings =
                collect_list_warnings(base_steps, &mut base_vars, check.registry, secrets);
            let mut cand_vars = cand_vars.clone();
            let cand_warnings =
                collect_list_warnings(cand_steps, &mut cand_vars, check.registry, secrets);
            compare_step_sequence(
                &site,
                &format!("{owner} {phase} step"),
                base_steps,
                cand_steps,
                &base_warnings,
                &cand_warnings,
                findings,
            );
        }
    }
}

/// Identity that pairs a baseline hook scope with its candidate scope.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HookScopeKey {
    Project(String),
    DirectFile,
    File {
        owner: Option<String>,
        relative: String,
    },
}

fn hook_scope_key(scope: &HookScope, roots: &[PathBuf], direct_single: bool) -> HookScopeKey {
    match &scope.project {
        Some(name) => HookScopeKey::Project(name.clone()),
        None if direct_single => HookScopeKey::DirectFile,
        None => HookScopeKey::File {
            owner: scope.owner.clone(),
            relative: relative_case_key(&scope.file, roots),
        },
    }
}

fn hook_owner_label(scope: &HookScope) -> String {
    match &scope.project {
        Some(name) => format!("project `{name}`"),
        None => format!("file `{}`", paths::display(&scope.file)),
    }
}

fn collect_case_step_warnings(
    case: &Case,
    registry: &Registry,
    secrets: &mut Secrets,
) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let mut vars = case.vars.clone();
    let steps = collect_list_warnings(&case.steps, &mut vars, registry, secrets);
    let finally = collect_list_warnings(&case.finally, &mut vars, registry, secrets);
    (steps, finally)
}

fn collect_list_warnings(
    steps: &[Step],
    vars: &mut BTreeMap<String, String>,
    registry: &Registry,
    secrets: &mut Secrets,
) -> Vec<Vec<String>> {
    let mut list = Vec::with_capacity(steps.len());
    for step in steps {
        let mut step_warnings = Vec::new();
        if let Ok(args) = case::interpolate(&step.args, vars, secrets)
            && let Some(definition) = registry.get(&step.action)
            && definition.validate(&args).is_ok()
        {
            step_warnings = definition.lint_warnings(&args);
        }
        for saved in &step.save {
            vars.insert(saved.name.clone(), format!("${{{}}}", saved.name));
        }
        list.push(step_warnings);
    }
    list
}

#[allow(clippy::too_many_arguments)] // Step-sequence comparison needs both step slices and their warning slices.
fn compare_step_sequence(
    site: &FindingSite<'_>,
    phase_label: &str,
    base_steps: &[Step],
    cand_steps: &[Step],
    base_warnings: &[Vec<String>],
    cand_warnings: &[Vec<String>],
    findings: &mut Vec<StrengthFinding>,
) {
    let anchors = lcs_step_anchors(base_steps, cand_steps);
    let mut prev_b = 0usize;
    let mut prev_c = 0usize;

    for (anchor_b, anchor_c) in anchors
        .into_iter()
        .chain(std::iter::once((base_steps.len(), cand_steps.len())))
    {
        let b_gap = anchor_b - prev_b;
        let c_gap = anchor_c - prev_c;
        // Pair only steps that still call the same action. A different action
        // in the same position is a deletion of the baseline step plus an
        // inserted candidate step, not a modification of the old contract.
        let mut paired = 0;
        while paired < b_gap.min(c_gap)
            && base_steps[prev_b + paired].action == cand_steps[prev_c + paired].action
        {
            paired += 1;
        }

        for offset in 0..paired {
            let b_idx = prev_b + offset;
            let c_idx = prev_c + offset;
            compare_paired_step(
                site,
                phase_label,
                c_idx,
                &base_steps[b_idx],
                &cand_steps[c_idx],
                &base_warnings[b_idx],
                &cand_warnings[c_idx],
                findings,
            );
        }

        for (b_idx, step) in base_steps
            .iter()
            .enumerate()
            .take(anchor_b)
            .skip(prev_b + paired)
        {
            site.push(
                findings,
                "step_deleted",
                format!(
                    "baseline {phase_label} {} (`{}`) was deleted",
                    b_idx + 1,
                    step.action
                ),
            );
        }

        for c_idx in (prev_c + paired)..anchor_c {
            for warning in &cand_warnings[c_idx] {
                site.push(
                    findings,
                    "fragile_warning_added",
                    format!(
                        "{phase_label} {} (`{}`): newly introduced fragile step argument: {warning}",
                        c_idx + 1,
                        cand_steps[c_idx].action
                    ),
                );
            }
        }

        if anchor_b < base_steps.len() && anchor_c < cand_steps.len() {
            compare_paired_step(
                site,
                phase_label,
                anchor_c,
                &base_steps[anchor_b],
                &cand_steps[anchor_c],
                &base_warnings[anchor_b],
                &cand_warnings[anchor_c],
                findings,
            );
        }

        prev_b = anchor_b + 1;
        prev_c = anchor_c + 1;
    }
}

fn lcs_step_anchors(base: &[Step], cand: &[Step]) -> Vec<(usize, usize)> {
    let m = base.len();
    let n = cand.len();
    if m == 0 || n == 0 {
        return Vec::new();
    }

    // Score each matched step heavily (1_000_000) so the common subsequence
    // length is always maximized first. The tie-breaker prefers a step that
    // kept the baseline's expectation paths: inserting an earlier setup step
    // with the same action must not make the later, still-asserted step look
    // deleted. At most 500 overlapping paths keep the tie-breaker below one
    // step's weight.
    const STEP_WEIGHT: u64 = 1_000_000;
    let mut dp = vec![vec![0u64; n + 1]; m + 1];

    for i in (0..m).rev() {
        for j in (0..n).rev() {
            let skip = dp[i + 1][j].max(dp[i][j + 1]);
            if base[i].action == cand[j].action {
                let bonus = expect_path_overlap(&base[i].expect, &cand[j].expect);
                let take = STEP_WEIGHT + bonus + dp[i + 1][j + 1];
                dp[i][j] = take.max(skip);
            } else {
                dp[i][j] = skip;
            }
        }
    }

    let mut anchors = Vec::new();
    let mut i = 0;
    let mut j = 0;
    while i < m && j < n {
        if base[i].action == cand[j].action {
            let bonus = expect_path_overlap(&base[i].expect, &cand[j].expect);
            if STEP_WEIGHT + bonus + dp[i + 1][j + 1] >= dp[i + 1][j].max(dp[i][j + 1]) {
                anchors.push((i, j));
                i += 1;
                j += 1;
                continue;
            }
        }
        if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    anchors
}

fn expect_path_overlap(base: &[Expectation], candidate: &[Expectation]) -> u64 {
    let overlap = base
        .iter()
        .filter(|baseline| candidate.iter().any(|step| step.path == baseline.path))
        .count();
    u64::try_from(overlap).unwrap_or(u64::MAX).min(500) * EXPECT_PATH_WEIGHT
}

#[allow(clippy::too_many_arguments)] // Paired step comparison checks optionality, retry, expectations, and warnings together.
fn compare_paired_step(
    site: &FindingSite<'_>,
    phase_label: &str,
    cand_index: usize,
    base_step: &Step,
    cand_step: &Step,
    base_warnings: &[String],
    cand_warnings: &[String],
    findings: &mut Vec<StrengthFinding>,
) {
    let step_desc = format!("{phase_label} {} (`{}`)", cand_index + 1, cand_step.action);

    if !base_step.optional && cand_step.optional {
        site.push(
            findings,
            "optional_added",
            format!("{step_desc}: added `optional: true` to a required step"),
        );
    }

    compare_expectations(
        site,
        &step_desc,
        "`expect`",
        &base_step.expect,
        &cand_step.expect,
        findings,
    );

    match (&base_step.retry, &cand_step.retry) {
        (Some(base_retry), Some(cand_retry)) => {
            if cand_retry.timeout_ms > base_retry.timeout_ms {
                site.push(
                    findings,
                    "retry_timeout_widened",
                    format!(
                        "{step_desc}: `retry.timeout_ms` widened from {} ms to {} ms",
                        base_retry.timeout_ms, cand_retry.timeout_ms
                    ),
                );
            }
            compare_expectations(
                site,
                &step_desc,
                "`retry.until`",
                &base_retry.until,
                &cand_retry.until,
                findings,
            );
        }
        (Some(base_retry), None) => {
            // Removing `retry` is safe only if every `retry.until` assertion
            // moved into immediate `expect` without weakening.
            compare_expectations(
                site,
                &step_desc,
                "`retry.until`",
                &base_retry.until,
                &cand_step.expect,
                findings,
            );
        }
        (None, Some(cand_retry)) => {
            // A new polling budget on a baseline step that had none can hide
            // latency regressions or race conditions behind a longer wait.
            site.push(
                findings,
                "retry_added",
                format!(
                    "{step_desc}: added `retry` (timeout_ms: {}) to a step that had no retry",
                    cand_retry.timeout_ms
                ),
            );
        }
        (None, None) => {}
    }

    if cand_warnings.len() > base_warnings.len() {
        for warning in cand_warnings {
            if !base_warnings.contains(warning) {
                site.push(
                    findings,
                    "fragile_warning_added",
                    format!("{step_desc}: introduced fragile step argument: {warning}"),
                );
            }
        }
        // Fallback when duplicate warning text increased count.
        if cand_warnings.iter().all(|w| base_warnings.contains(w)) {
            site.push(
                findings,
                "fragile_warning_added",
                format!(
                    "{step_desc}: fragile lint warnings increased from {} to {}",
                    base_warnings.len(),
                    cand_warnings.len()
                ),
            );
        }
    } else {
        for warning in cand_warnings {
            if !base_warnings.contains(warning) {
                site.push(
                    findings,
                    "fragile_warning_added",
                    format!("{step_desc}: introduced fragile step argument: {warning}"),
                );
            }
        }
    }
}

/// Shares expectation diffing between `expect` and `retry.until`.
fn compare_expectations(
    site: &FindingSite<'_>,
    step_desc: &str,
    list_name: &str,
    base_exps: &[Expectation],
    cand_exps: &[Expectation],
    findings: &mut Vec<StrengthFinding>,
) {
    let mut base_done = vec![false; base_exps.len()];
    let mut cand_used = vec![false; cand_exps.len()];

    // Pass 1: exact expectations remain unchanged.
    for (b_idx, base_exp) in base_exps.iter().enumerate() {
        if let Some(c_idx) = cand_exps
            .iter()
            .enumerate()
            .position(|(idx, cand_exp)| !cand_used[idx] && cand_exp == base_exp)
        {
            base_done[b_idx] = true;
            cand_used[c_idx] = true;
        }
    }

    // Pass 2: expectations targeting the same JSONPath.
    for (b_idx, base_exp) in base_exps.iter().enumerate() {
        if base_done[b_idx] {
            continue;
        }
        if let Some(c_idx) = cand_exps
            .iter()
            .enumerate()
            .position(|(idx, cand_exp)| !cand_used[idx] && cand_exp.path == base_exp.path)
        {
            base_done[b_idx] = true;
            cand_used[c_idx] = true;
            if let Some(detail) = matcher_weakened(&base_exp.matcher, &cand_exps[c_idx].matcher) {
                site.push(
                    findings,
                    "matcher_weakened",
                    format!(
                        "{step_desc}: {list_name} assertion on `{}` weakened ({detail})",
                        base_exp.path
                    ),
                );
            } else if let Some(detail) =
                matcher_value_changed(&base_exp.matcher, &cand_exps[c_idx].matcher)
            {
                site.push(
                    findings,
                    "expect_value_changed",
                    format!(
                        "{step_desc}: {list_name} assertion on `{}` expected value changed ({detail})",
                        base_exp.path
                    ),
                );
            }
        }
    }

    // Pass 3: baseline expectations whose path disappeared completely.
    for (b_idx, base_exp) in base_exps.iter().enumerate() {
        if base_done[b_idx] {
            continue;
        }
        site.push(
            findings,
            "assertion_deleted",
            format!(
                "{step_desc}: deleted {list_name} assertion on `{}` (`{}`)",
                base_exp.path,
                base_exp.matcher.comparison()
            ),
        );
    }
}

fn matcher_weakened(base: &Matcher, cand: &Matcher) -> Option<String> {
    use std::cmp::Ordering;

    use crate::core::assert::compare_json_numbers;

    match (base, cand) {
        (Matcher::Equals(_), other) if !matches!(other, Matcher::Equals(_)) => {
            Some(format!("`equals` -> `{}`", other.comparison()))
        }
        (
            Matcher::AllMatch(_),
            Matcher::AnyMatches(_) | Matcher::Exists(_) | Matcher::NotEquals(_),
        ) => Some(format!("`all_match` -> `{}`", cand.comparison())),
        (
            Matcher::Contains(_)
            | Matcher::Length(_)
            | Matcher::Matches(_)
            | Matcher::AnyMatches(_)
            | Matcher::GreaterThan(_)
            | Matcher::GreaterThanOrEqual(_)
            | Matcher::LessThan(_)
            | Matcher::LessThanOrEqual(_),
            Matcher::Exists(_) | Matcher::NotEquals(_),
        ) => Some(format!(
            "`{}` -> `{}`",
            base.comparison(),
            cand.comparison()
        )),
        (Matcher::Contains(Value::String(b)), Matcher::Contains(Value::String(c)))
            if b != c && b.contains(c.as_str()) =>
        {
            Some(format!(
                "`contains` substring shortened from {b:?} to {c:?}"
            ))
        }
        (Matcher::Matches(b), Matcher::Matches(c))
        | (Matcher::AnyMatches(b), Matcher::AnyMatches(c))
        | (Matcher::AllMatch(b), Matcher::AllMatch(c)) => subset_dropped_field(b, c, "")
            .map(|field| format!("`{}` dropped expected field `{field}`", base.comparison())),
        (Matcher::GreaterThan(b), Matcher::GreaterThan(c))
            if compare_json_numbers(c, b) == Some(Ordering::Less) =>
        {
            Some(format!("`gt` bound lowered from {b} to {c}"))
        }
        (Matcher::GreaterThan(b), Matcher::GreaterThanOrEqual(c))
            if matches!(
                compare_json_numbers(c, b),
                Some(Ordering::Less | Ordering::Equal)
            ) =>
        {
            Some(format!("`gt: {b}` -> `gte: {c}`"))
        }
        (Matcher::GreaterThanOrEqual(b), Matcher::GreaterThanOrEqual(c))
            if compare_json_numbers(c, b) == Some(Ordering::Less) =>
        {
            Some(format!("`gte` bound lowered from {b} to {c}"))
        }
        (Matcher::GreaterThanOrEqual(b), Matcher::GreaterThan(c))
            if compare_json_numbers(c, b) == Some(Ordering::Less) =>
        {
            Some(format!("`gte: {b}` -> `gt: {c}`"))
        }
        (Matcher::LessThan(b), Matcher::LessThan(c))
            if compare_json_numbers(c, b) == Some(Ordering::Greater) =>
        {
            Some(format!("`lt` bound raised from {b} to {c}"))
        }
        (Matcher::LessThan(b), Matcher::LessThanOrEqual(c))
            if matches!(
                compare_json_numbers(c, b),
                Some(Ordering::Greater | Ordering::Equal)
            ) =>
        {
            Some(format!("`lt: {b}` -> `lte: {c}`"))
        }
        (Matcher::LessThanOrEqual(b), Matcher::LessThanOrEqual(c))
            if compare_json_numbers(c, b) == Some(Ordering::Greater) =>
        {
            Some(format!("`lte` bound raised from {b} to {c}"))
        }
        (Matcher::LessThanOrEqual(b), Matcher::LessThan(c))
            if compare_json_numbers(c, b) == Some(Ordering::Greater) =>
        {
            Some(format!("`lte: {b}` -> `lt: {c}`"))
        }
        (Matcher::NotEquals(_), Matcher::Exists(_)) => Some("`not_equals` -> `exists`".to_string()),
        (Matcher::Exists(true), Matcher::Exists(false)) => {
            Some("`exists: true` -> `exists: false`".to_string())
        }
        (Matcher::Length(b), Matcher::Length(c)) if c < b => {
            Some(format!("`length` lowered from {b} to {c}"))
        }
        (
            Matcher::Length(b),
            Matcher::GreaterThanOrEqual(c)
            | Matcher::GreaterThan(c)
            | Matcher::LessThan(c)
            | Matcher::LessThanOrEqual(c),
        ) => Some(format!("`length: {b}` -> `{}: {c}`", cand.comparison())),
        (Matcher::Matches(_), Matcher::Contains(_)) => {
            Some(format!("`matches` -> `{}`", cand.comparison()))
        }
        _ => None,
    }
}

/// Reports an expectation whose expected value changed without a matcher
/// weakening, such as `equals: 200` -> `equals: 204`.
///
/// A deliberate specification change may be legitimate, but it must be visible
/// to reviewers instead of passing silently. The finding is advisory in kind
/// (`expect_value_changed`) so callers can tell it apart from `matcher_weakened`.
fn matcher_value_changed(base: &Matcher, cand: &Matcher) -> Option<String> {
    match (base, cand) {
        (Matcher::Equals(a), Matcher::Equals(b)) if a != b => {
            Some(format!("`equals` value changed from {a} to {b}"))
        }
        _ => None,
    }
}

fn subset_dropped_field(base: &Value, cand: &Value, prefix: &str) -> Option<String> {
    let (Value::Object(base_map), Value::Object(cand_map)) = (base, cand) else {
        return None;
    };
    for (key, base_val) in base_map {
        let field = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let Some(cand_val) = cand_map.get(key) else {
            return Some(field);
        };
        if let Some(dropped) = subset_dropped_field(base_val, cand_val, &field) {
            return Some(dropped);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::core::registry::{StepDefinition, StepError, allow_retry, no_lint_warnings};

    fn registry() -> Registry {
        let mut reg = Registry::new();
        reg.register(StepDefinition {
            name: "sample.read",
            description: "Reads a sample target.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: allow_retry,
            lint_warnings: |args| {
                if args.get("at").is_some() {
                    vec!["uses explicit coordinates `at`".to_string()]
                } else {
                    Vec::new()
                }
            },
            run: |_, _| Err(StepError::Execution("unused".to_string())),
        })
        .expect("sample.read must register");
        reg.register(StepDefinition {
            name: "sample.wait",
            description: "Waits for state.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: allow_retry,
            lint_warnings: no_lint_warnings,
            run: |_, _| Ok(Value::Null),
        })
        .expect("sample.wait must register");
        reg
    }

    fn loaded(path: &str, yaml: &str) -> LoadedCase {
        let case = case::parse(yaml).expect("fixture YAML must parse");
        LoadedCase::new(PathBuf::from(path), case)
    }

    #[test]
    fn inserting_a_wait_step_before_an_asserted_step_is_not_flagged() {
        let reg = registry();
        let base = loaded(
            "cases/flow.yaml",
            "name: Flow\nsteps:\n  - sample.read:\n      id: btn\n  - sample.read:\n      id: status\n    expect:\n      - path: $.text\n        equals: Saved\n",
        );
        let cand = loaded(
            "cases/flow.yaml",
            "name: Flow\nsteps:\n  - sample.read:\n      id: btn\n  - sample.wait:\n      id: status\n  - sample.read:\n      id: status\n    expect:\n      - path: $.text\n        equals: Saved\n",
        );
        let inputs = [PathBuf::from("cases/flow.yaml")];
        let mut secrets = Secrets::new();
        let findings = compare_strength(
            &StrengthCheck {
                baseline_inputs: &inputs,
                baseline_cases: &[base],
                candidate_inputs: &inputs,
                candidate_cases: &[cand],
                baseline_hooks: &[],
                candidate_hooks: &[],
                registry: &reg,
                filters: &Filters::default(),
                acknowledged: false,
            },
            &mut secrets,
        );
        assert!(findings.is_empty(), "got: {findings:?}");
    }

    #[test]
    fn detects_matcher_optional_retry_and_fragile_coordinate_weakenings() {
        let reg = registry();
        let base = loaded(
            "cases/flow.yaml",
            "name: Flow\nsteps:\n  - sample.read:\n      id: status\n    retry:\n      timeout_ms: 1000\n      until:\n        - path: $.ready\n          equals: true\n    expect:\n      - path: $.text\n        equals: Saved\n      - path: $.code\n        equals: 200\n",
        );
        let cand = loaded(
            "cases/flow.yaml",
            "name: Flow\nsteps:\n  - sample.read:\n      at: { x: 10, y: 20 }\n    optional: true\n    retry:\n      timeout_ms: 5000\n      until:\n        - path: $.ready\n          exists: true\n    expect:\n      - path: $.text\n        contains: Saved\n",
        );
        let inputs = [PathBuf::from("cases/flow.yaml")];
        let mut secrets = Secrets::new();
        let findings = compare_strength(
            &StrengthCheck {
                baseline_inputs: &inputs,
                baseline_cases: &[base],
                candidate_inputs: &inputs,
                candidate_cases: &[cand],
                baseline_hooks: &[],
                candidate_hooks: &[],
                registry: &reg,
                filters: &Filters::default(),
                acknowledged: false,
            },
            &mut secrets,
        );
        let kinds: Vec<&str> = findings.iter().map(|f| f.kind).collect();
        assert!(kinds.contains(&"optional_added"), "got: {findings:?}");
        assert!(
            kinds.contains(&"retry_timeout_widened"),
            "got: {findings:?}"
        );
        assert!(kinds.contains(&"matcher_weakened"), "got: {findings:?}");
        assert!(kinds.contains(&"assertion_deleted"), "got: {findings:?}");
        assert!(
            kinds.contains(&"fragile_warning_added"),
            "got: {findings:?}"
        );
    }

    #[test]
    fn replacing_a_step_action_reports_the_baseline_step_deleted() {
        let reg = registry();
        let base = loaded(
            "cases/flow.yaml",
            "name: Flow\nsteps:\n  - sample.wait:\n      id: ready\n",
        );
        let cand = loaded(
            "cases/flow.yaml",
            "name: Flow\nsteps:\n  - sample.read:\n      id: ready\n",
        );
        let inputs = [PathBuf::from("cases/flow.yaml")];
        let mut secrets = Secrets::new();
        let findings = compare_strength(
            &StrengthCheck {
                baseline_inputs: &inputs,
                baseline_cases: &[base],
                candidate_inputs: &inputs,
                candidate_cases: &[cand],
                baseline_hooks: &[],
                candidate_hooks: &[],
                registry: &reg,
                filters: &Filters::default(),
                acknowledged: false,
            },
            &mut secrets,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == "step_deleted"),
            "replacing an action must not hide the deleted step: {findings:?}"
        );
    }

    fn compare_one(reg: &Registry, base_yaml: &str, cand_yaml: &str) -> Vec<StrengthFinding> {
        let base = loaded("cases/flow.yaml", base_yaml);
        let cand = loaded("cases/flow.yaml", cand_yaml);
        let inputs = [PathBuf::from("cases/flow.yaml")];
        let mut secrets = Secrets::new();
        compare_strength(
            &StrengthCheck {
                baseline_inputs: &inputs,
                baseline_cases: &[base],
                candidate_inputs: &inputs,
                candidate_cases: &[cand],
                baseline_hooks: &[],
                candidate_hooks: &[],
                registry: reg,
                filters: &Filters::default(),
                acknowledged: false,
            },
            &mut secrets,
        )
    }

    #[test]
    fn detects_observer_vars_overlay_and_retry_additions() {
        let reg = registry();
        let base_yaml = "name: Flow\nvars:\n  port: '8080'\nobserve:\n  app_log:\n    sample.log:\n      path: app.log\non_overlay:\n  - name: promo\n    max_triggers: 1\n    when:\n      sample.read:\n        id: overlay\n    do:\n      - sample.wait:\n          id: dismiss\nsteps:\n  - sample.read:\n      id: status\n    expect:\n      - path: $.text\n        equals: Saved\n";
        let cand_yaml = "name: Flow\nvars:\n  port: '9090'\non_overlay:\n  - name: promo\n    max_triggers: 5\n    when:\n      sample.read:\n        id: overlay\n    do:\n      - sample.wait:\n          id: dismiss\n  - name: cookie\n    when:\n      sample.read:\n        id: cookie\n    do:\n      - sample.wait:\n          id: accept\nsteps:\n  - sample.read:\n      id: status\n    retry:\n      timeout_ms: 60000\n      until:\n        - path: $.text\n          equals: Saved\n    expect:\n      - path: $.text\n        equals: Saved\n";
        let findings = compare_one(&reg, base_yaml, cand_yaml);
        let kinds: Vec<&str> = findings.iter().map(|f| f.kind).collect();
        for expected in [
            "observer_deleted",
            "case_var_changed",
            "overlay_triggers_widened",
            "overlay_added",
            "retry_added",
        ] {
            assert!(
                kinds.contains(&expected),
                "missing `{expected}` in {findings:?}"
            );
        }
    }

    #[test]
    fn reports_changed_equals_value_as_expect_value_changed() {
        let reg = registry();
        let base_yaml = "name: Flow\nsteps:\n  - sample.read:\n      id: status\n    expect:\n      - path: $.code\n        equals: 200\n";
        let cand_yaml = "name: Flow\nsteps:\n  - sample.read:\n      id: status\n    expect:\n      - path: $.code\n        equals: 204\n";
        let findings = compare_one(&reg, base_yaml, cand_yaml);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == "expect_value_changed"),
            "got: {findings:?}"
        );
        assert!(
            !findings
                .iter()
                .any(|finding| finding.kind == "matcher_weakened"),
            "a value change is distinct from matcher weakening: {findings:?}"
        );
    }

    #[test]
    fn detects_weakened_lifecycle_hook_steps() {
        let reg = registry();
        let base_case = loaded(
            "cases/flow.yaml",
            "name: Flow\nsteps:\n  - sample.read:\n      id: status\n",
        );
        let cand_case = base_case.clone();
        let base_hooks = [HookScope {
            project: None,
            owner: None,
            file: PathBuf::from("cases/flow.yaml"),
            vars: BTreeMap::new(),
            hooks: LifecycleHooks {
                before_each: vec![case::parse_single_step(
                    "sample.read:\n  id: setup\nretry:\n  timeout_ms: 1000\n  until:\n    - path: $.ready\n      equals: true\n",
                )
                .expect("baseline hook step")],
                ..LifecycleHooks::default()
            },
        }];
        let cand_hooks = [HookScope {
            project: None,
            owner: None,
            file: PathBuf::from("cases/flow.yaml"),
            vars: BTreeMap::new(),
            hooks: LifecycleHooks {
                before_each: vec![case::parse_single_step(
                    "sample.read:\n  id: setup\nretry:\n  timeout_ms: 5000\n  until:\n    - path: $.ready\n      equals: true\n",
                )
                .expect("candidate hook step")],
                ..LifecycleHooks::default()
            },
        }];
        let inputs = [PathBuf::from("cases/flow.yaml")];
        let mut secrets = Secrets::new();
        let findings = compare_strength(
            &StrengthCheck {
                baseline_inputs: &inputs,
                baseline_cases: &[base_case],
                candidate_inputs: &inputs,
                candidate_cases: &[cand_case],
                baseline_hooks: &base_hooks,
                candidate_hooks: &cand_hooks,
                registry: &reg,
                filters: &Filters::default(),
                acknowledged: false,
            },
            &mut secrets,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == "retry_timeout_widened"
                    && finding.message.contains("before_each")),
            "got: {findings:?}"
        );
    }

    #[test]
    fn pairs_same_relative_cases_by_declared_project() {
        let reg = registry();
        let base_p1 = loaded(
            "baseline/p1/flow.yaml",
            "project: p1\nname: Alpha\nsteps:\n  - sample.read:\n      id: status\n    expect:\n      - path: $.text\n        equals: Saved\n",
        );
        let base_p2 = loaded(
            "baseline/p2/flow.yaml",
            "project: p2\nname: Beta\nsteps:\n  - sample.read:\n      id: status\n    expect:\n      - path: $.text\n        equals: Saved\n",
        );
        let cand_p1 = loaded(
            "candidate/p1/flow.yaml",
            "project: p1\nname: Beta\nsteps:\n  - sample.read:\n      id: status\n    expect:\n      - path: $.text\n        equals: Saved\n",
        );
        let cand_p2 = loaded(
            "candidate/p2/flow.yaml",
            "project: p2\nname: Alpha\nsteps:\n  - sample.read:\n      id: status\n    expect:\n      - path: $.text\n        exists: true\n",
        );
        let base_inputs = [PathBuf::from("baseline/p1"), PathBuf::from("baseline/p2")];
        let cand_inputs = [PathBuf::from("candidate/p1"), PathBuf::from("candidate/p2")];
        let mut secrets = Secrets::new();
        let findings = compare_strength(
            &StrengthCheck {
                baseline_inputs: &base_inputs,
                baseline_cases: &[base_p1, base_p2],
                candidate_inputs: &cand_inputs,
                candidate_cases: &[cand_p1, cand_p2],
                baseline_hooks: &[],
                candidate_hooks: &[],
                registry: &reg,
                filters: &Filters::default(),
                acknowledged: false,
            },
            &mut secrets,
        );
        assert_eq!(findings.len(), 1, "got: {findings:?}");
        let finding = &findings[0];
        assert_eq!(finding.kind, "matcher_weakened");
        let file = finding.file.to_string_lossy().replace('\\', "/");
        let baseline_file = finding.baseline_file.to_string_lossy().replace('\\', "/");
        assert!(file.ends_with("p2/flow.yaml"), "got: {finding:?}");
        assert!(
            baseline_file.ends_with("p2/flow.yaml"),
            "must pair p2 with p2, got: {finding:?}"
        );
    }

    #[test]
    fn detects_length_and_matches_to_contains_weakenings() {
        assert!(
            matcher_weakened(&Matcher::Length(5), &Matcher::Length(0)).is_some(),
            "a smaller `length` bound must be reported"
        );
        assert!(
            matcher_weakened(&Matcher::Length(5), &Matcher::GreaterThanOrEqual(json!(0))).is_some(),
            "`length` -> `gte` must be reported"
        );
        assert!(
            matcher_weakened(
                &Matcher::Matches(json!({"ok": true})),
                &Matcher::Contains(json!("ok"))
            )
            .is_some(),
            "`matches` -> `contains` must be reported"
        );
    }

    #[test]
    fn detects_weakening_of_numeric_subset_and_collection_matchers() {
        // Weakening transitions must be reported.
        assert!(
            matcher_weakened(
                &Matcher::Equals(json!(5)),
                &Matcher::GreaterThanOrEqual(json!(5))
            )
            .is_some()
        );
        assert!(
            matcher_weakened(
                &Matcher::Equals(json!({"a": 1})),
                &Matcher::Matches(json!({"a": 1}))
            )
            .is_some()
        );
        assert!(
            matcher_weakened(
                &Matcher::AllMatch(json!({"ok": true})),
                &Matcher::AnyMatches(json!({"ok": true}))
            )
            .is_some()
        );
        assert!(matcher_weakened(&Matcher::Length(3), &Matcher::Exists(true)).is_some());
        assert!(
            matcher_weakened(
                &Matcher::GreaterThan(json!(5)),
                &Matcher::GreaterThan(json!(3))
            )
            .is_some()
        );
        assert!(
            matcher_weakened(
                &Matcher::GreaterThan(json!(5)),
                &Matcher::GreaterThanOrEqual(json!(5))
            )
            .is_some()
        );
        assert!(
            matcher_weakened(
                &Matcher::GreaterThanOrEqual(json!(5)),
                &Matcher::GreaterThan(json!(4))
            )
            .is_some()
        );
        assert!(
            matcher_weakened(&Matcher::LessThan(json!(10)), &Matcher::LessThan(json!(20)))
                .is_some()
        );
        assert!(
            matcher_weakened(
                &Matcher::LessThan(json!(10)),
                &Matcher::LessThanOrEqual(json!(10))
            )
            .is_some()
        );
        assert!(
            matcher_weakened(
                &Matcher::LessThanOrEqual(json!(10)),
                &Matcher::LessThan(json!(11))
            )
            .is_some()
        );
        assert!(
            matcher_weakened(
                &Matcher::Matches(json!({"a": 1, "meta": {"b": 2, "c": 3}})),
                &Matcher::Matches(json!({"a": 1, "meta": {"b": 2}})),
            )
            .is_some_and(|msg| msg.contains("meta.c"))
        );

        // Tightening or equivalent transitions must not be reported.
        assert!(
            matcher_weakened(
                &Matcher::GreaterThan(json!(5)),
                &Matcher::GreaterThan(json!(10))
            )
            .is_none()
        );
        assert!(
            matcher_weakened(
                &Matcher::GreaterThanOrEqual(json!(5)),
                &Matcher::GreaterThan(json!(5))
            )
            .is_none()
        );
        assert!(
            matcher_weakened(&Matcher::LessThan(json!(10)), &Matcher::LessThan(json!(5))).is_none()
        );
        assert!(
            matcher_weakened(
                &Matcher::LessThanOrEqual(json!(10)),
                &Matcher::LessThan(json!(10))
            )
            .is_none()
        );
        assert!(
            matcher_weakened(
                &Matcher::AnyMatches(json!({"ok": true})),
                &Matcher::AllMatch(json!({"ok": true}))
            )
            .is_none()
        );
        assert!(
            matcher_weakened(
                &Matcher::Matches(json!({"a": 1})),
                &Matcher::Matches(json!({"a": 1, "b": 2})),
            )
            .is_none()
        );
    }
}
