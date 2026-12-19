//! Optional multi-project workspace configuration (`da.yaml`).
//!
//! Zero-config single-file runs never touch this module. A workspace file is
//! loaded only when the caller passes `--config <FILE>`, or passes `--project`
//! without positional case paths while `./da.yaml` exists.
//!
//! Precedence is strictly:
//! `CLI (--var > --vars-file > flags) > project > defaults > case vars`.
//!
//! External plugins listed in `da.yaml` are never loaded silently from ambient
//! directories: callers must explicitly opt in with `--trust-config-plugins`
//! (or pass `--plugin <EXECUTABLE>` on the command line), and every trusted
//! workspace plugin is audited on stderr before registration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::core::case::{HookSteps, LifecycleHooks};
use crate::core::filter::Filters;
use crate::core::paths;

/// Conventional workspace file name discovered only when `--project` is passed
/// without positional paths.
pub const DEFAULT_CONFIG_FILE: &str = "da.yaml";

/// Currently supported `da.yaml` schema version.
pub const SUPPORTED_VERSION: u32 = 1;

/// Parsed, validated workspace configuration with all relative paths resolved
/// against the directory containing the config file.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceConfig {
    /// Path the workspace config was loaded from.
    pub path: PathBuf,
    /// Schema version (currently `1`).
    pub version: u32,
    /// Workspace-wide defaults inherited by every project.
    pub defaults: WorkspaceDefaults,
    /// Named projects in deterministic alphabetical order.
    pub projects: BTreeMap<String, ProjectConfig>,
}

/// Workspace-wide defaults shared across projects.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspaceDefaults {
    /// Default concurrent case worker count (`--jobs`).
    pub jobs: Option<usize>,
    /// Default retry attempts for failing/errored cases (`--retries`).
    pub retries: Option<usize>,
    /// Default fail-fast flag (`--bail`).
    pub bail: Option<bool>,
    /// Default failure bundle directory (`--bundle-dir`).
    pub bundle_dir: Option<PathBuf>,
    /// Default `--no-bundle` flag.
    pub no_bundle: Option<bool>,
    /// Default `--record` output directory.
    pub record: Option<PathBuf>,
    /// Default `--trace-steps` flag.
    pub trace_steps: Option<bool>,
    /// Variable files applied before `defaults.vars`, in declaration order.
    pub vars_files: Vec<PathBuf>,
    /// Inline default variables (applied after `defaults.vars_files`).
    pub vars: Vec<(String, String)>,
    /// Default suite filter.
    pub suite: Option<String>,
    /// Default layer filter.
    pub layer: Option<String>,
    /// Default inclusion tags.
    pub tags: Vec<String>,
    /// Default exclusion tags.
    pub skip_tags: Vec<String>,
    /// Workspace-level external plugins (resolved relative to config dir).
    pub plugins: Vec<PathBuf>,
    /// Workspace-level default lifecycle hooks (outermost around each project).
    pub hooks: LifecycleHooks,
}

/// One named project entry under `projects:` in `da.yaml`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectConfig {
    /// Case files or directories belonging to this project (resolved).
    pub paths: Vec<PathBuf>,
    /// Optional project-level `--jobs` override.
    pub jobs: Option<usize>,
    /// Optional project-level `--retries` override.
    pub retries: Option<usize>,
    /// Optional project-level `--bail` override.
    pub bail: Option<bool>,
    /// Optional project-level `--bundle-dir` override.
    pub bundle_dir: Option<PathBuf>,
    /// Optional project-level `--no-bundle` override.
    pub no_bundle: Option<bool>,
    /// Optional project-level `--record` override.
    pub record: Option<PathBuf>,
    /// Optional project-level `--trace-steps` override.
    pub trace_steps: Option<bool>,
    /// Project variable files applied after `defaults.vars` and before `project.vars`.
    pub vars_files: Vec<PathBuf>,
    /// Inline project variables (applied after `project.vars_files`).
    pub vars: Vec<(String, String)>,
    /// Project-level suite filter override.
    pub suite: Option<String>,
    /// Project-level layer filter override.
    pub layer: Option<String>,
    /// Project-level inclusion tags override.
    pub tags: Vec<String>,
    /// Project-level exclusion tags (unioned with defaults and CLI).
    pub skip_tags: Vec<String>,
    /// Path globs every case in this project covers for changed-file selection.
    pub covers: Vec<String>,
    /// Whether changed-file selection always keeps every case in this project.
    pub always_run: bool,
    /// Project-level external plugins (resolved relative to config dir).
    pub plugins: Vec<PathBuf>,
    /// Project-level lifecycle hooks (run inside `defaults.hooks` and outside file hooks).
    pub hooks: LifecycleHooks,
}

/// Explicit CLI overrides passed to `da run`, distinguishing unset flags from
/// user-supplied values so `CLI > project > defaults` holds cleanly.
#[derive(Debug, Clone, Default)]
pub struct CliRunOverrides {
    /// Explicit `--jobs N`, if passed on the command line.
    pub jobs: Option<usize>,
    /// Explicit `--retries N`, if passed on the command line.
    pub retries: Option<usize>,
    /// Whether `--bail` was passed on the command line.
    pub bail: bool,
    /// Explicit `--bundle-dir`, if passed.
    pub bundle_dir: Option<PathBuf>,
    /// Whether `--no-bundle` was passed.
    pub no_bundle: bool,
    /// Explicit `--record`, if passed.
    pub record: Option<PathBuf>,
    /// Whether `--trace-steps` was passed.
    pub trace_steps: bool,
    /// `--repeat N` count (`1` when omitted).
    pub repeat: usize,
}

/// Effective run-level execution controls after applying `CLI > project > defaults`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRunSettings {
    /// Concurrent case worker count (`>= 1`).
    pub jobs: usize,
    /// Retry attempts (`0` when unset or when `--repeat > 1` without explicit `--retries`).
    pub retries: usize,
    /// Whether to stop scheduling queued cases after the first failure/error.
    pub bail: bool,
    /// Failure bundle output directory override, if any.
    pub bundle_dir: Option<PathBuf>,
    /// Whether failure bundle generation is disabled.
    pub no_bundle: bool,
    /// Record output directory, if any.
    pub record: Option<PathBuf>,
    /// Whether per-step session trace capture is enabled.
    pub trace_steps: bool,
}

/// One ordered layer of variable overrides for a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VarLayer {
    /// A YAML variables file to load and `${env:...}`-expand.
    File(PathBuf),
    /// Inline `name: value` entries declared inside `source` (`da.yaml`),
    /// expanded via `${env:...}` during case loading.
    Inline {
        /// Config file the entries came from, for located error messages.
        source: PathBuf,
        /// `(name, raw_value)` entries in declaration order.
        entries: Vec<(String, String)>,
    },
    /// Literal CLI `--var NAME=VALUE` entries (not re-expanded for `${env:...}`).
    CliLiteral(Vec<(String, String)>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkspaceConfig {
    version: u32,
    #[serde(default)]
    defaults: RawWorkspaceDefaults,
    #[serde(default)]
    projects: BTreeMap<String, RawProjectConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkspaceDefaults {
    jobs: Option<usize>,
    retries: Option<usize>,
    bail: Option<bool>,
    bundle_dir: Option<PathBuf>,
    no_bundle: Option<bool>,
    record: Option<PathBuf>,
    trace_steps: Option<bool>,
    vars_file: Option<PathBuf>,
    #[serde(default)]
    vars_files: Vec<PathBuf>,
    #[serde(default)]
    vars: BTreeMap<String, Value>,
    suite: Option<String>,
    layer: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    skip_tags: Vec<String>,
    #[serde(default)]
    plugins: Vec<PathBuf>,
    #[serde(default)]
    before_all: Option<HookSteps>,
    #[serde(default)]
    after_all: Option<HookSteps>,
    #[serde(default)]
    before_each: Option<HookSteps>,
    #[serde(default)]
    after_each: Option<HookSteps>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProjectConfig {
    #[serde(default)]
    paths: Vec<PathBuf>,
    jobs: Option<usize>,
    retries: Option<usize>,
    bail: Option<bool>,
    bundle_dir: Option<PathBuf>,
    no_bundle: Option<bool>,
    record: Option<PathBuf>,
    trace_steps: Option<bool>,
    vars_file: Option<PathBuf>,
    #[serde(default)]
    vars_files: Vec<PathBuf>,
    #[serde(default)]
    vars: BTreeMap<String, Value>,
    suite: Option<String>,
    layer: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    skip_tags: Vec<String>,
    #[serde(default)]
    covers: Vec<String>,
    #[serde(default)]
    always_run: bool,
    #[serde(default)]
    plugins: Vec<PathBuf>,
    #[serde(default)]
    before_all: Option<HookSteps>,
    #[serde(default)]
    after_all: Option<HookSteps>,
    #[serde(default)]
    before_each: Option<HookSteps>,
    #[serde(default)]
    after_each: Option<HookSteps>,
}

impl WorkspaceConfig {
    /// Decides whether a command invocation should load a workspace config file.
    ///
    /// Rules:
    /// - `--config <FILE>` combined with positional paths is rejected as ambiguous.
    /// - `--config <FILE>` loads that file explicitly.
    /// - Positional paths without `--config` never read `./da.yaml` (preserving
    ///   100% zero-config single-file behavior).
    /// - Empty positional paths with `--project` loads `./da.yaml` if present.
    /// - Empty positional paths without `--config` or `./da.yaml` returns an error.
    pub fn discover(
        explicit_config: Option<&Path>,
        has_paths: bool,
        has_projects: bool,
        cwd: &Path,
    ) -> Result<Option<PathBuf>, String> {
        if let Some(config) = explicit_config {
            if has_paths {
                return Err(
                    "pass either positional case paths or `--config <FILE>`, not both".to_string(),
                );
            }
            return Ok(Some(config.to_path_buf()));
        }
        if has_paths {
            return Ok(None);
        }
        if has_projects {
            let candidate = cwd.join(DEFAULT_CONFIG_FILE);
            if candidate.is_file() {
                return Ok(Some(candidate));
            }
            return Err(format!(
                "no case paths provided and `{DEFAULT_CONFIG_FILE}` was not found in the current directory; pass case paths or `--config <FILE>`"
            ));
        }
        Err(format!(
            "no case paths provided; pass one or more case files/directories, `--config <FILE>`, or `--project <NAME>` with `{DEFAULT_CONFIG_FILE}`"
        ))
    }

    /// Reads, parses, validates, and resolves one `da.yaml` workspace file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let display = paths::display(path);
        let text = std::fs::read_to_string(path).map_err(|error| {
            format!("could not read workspace config `{display}`: {error}; check that the file exists and is UTF-8")
        })?;
        let raw: RawWorkspaceConfig = serde_saphyr::from_str(&text)
            .map_err(|error| format!("invalid workspace config `{display}`: {error}"))?;

        if raw.version != SUPPORTED_VERSION {
            return Err(format!(
                "unsupported workspace config version `{}` in `{display}`; expected `version: {SUPPORTED_VERSION}`",
                raw.version
            ));
        }
        if raw.projects.is_empty() {
            return Err(format!(
                "workspace config `{display}` must declare at least one entry under `projects:`"
            ));
        }

        let base_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let defaults = validate_defaults(raw.defaults, base_dir, &display)?;

        let mut projects = BTreeMap::new();
        for (name, raw_project) in raw.projects {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed != name {
                return Err(format!(
                    "workspace config `{display}`: project name `{name}` must be non-empty without leading or trailing whitespace"
                ));
            }
            let project = validate_project(&name, raw_project, base_dir, &display)?;
            projects.insert(name, project);
        }

        Ok(Self {
            path: path.to_path_buf(),
            version: raw.version,
            defaults,
            projects,
        })
    }

    /// Selects projects named by `--project`, or all declared projects when
    /// `requested` is empty. Unknown project names fail with the list of valid
    /// projects declared in the workspace config.
    pub fn select_projects(&self, requested: &[String]) -> Result<Vec<String>, String> {
        if requested.is_empty() {
            return Ok(self.projects.keys().cloned().collect());
        }
        let available: Vec<&str> = self.projects.keys().map(String::as_str).collect();
        let mut selected = Vec::new();
        let mut seen = BTreeSet::new();
        for name in requested {
            if !self.projects.contains_key(name) {
                return Err(format!(
                    "unknown project `{name}` in `{}`; available projects: {}",
                    paths::display(&self.path),
                    available.join(", ")
                ));
            }
            if seen.insert(name.clone()) {
                selected.push(name.clone());
            }
        }
        Ok(selected)
    }

    /// Collects deduplicated workspace plugin executables required by
    /// `defaults.plugins` and the selected projects, in deterministic order.
    pub fn selected_plugins(&self, selected_projects: &[String]) -> Vec<PathBuf> {
        let mut seen = BTreeSet::new();
        let mut result = Vec::new();
        for path in &self.defaults.plugins {
            if seen.insert(path.clone()) {
                result.push(path.clone());
            }
        }
        for name in selected_projects {
            if let Some(project) = self.projects.get(name) {
                for path in &project.plugins {
                    if seen.insert(path.clone()) {
                        result.push(path.clone());
                    }
                }
            }
        }
        result
    }

    /// Builds ordered variable layers for one project obeying
    /// `CLI (--var > --vars-file) > project (vars > vars_files) > defaults (vars > vars_files) > case`.
    pub fn var_layers_for(
        &self,
        project_name: &str,
        cli_vars_files: &[PathBuf],
        cli_inline_vars: &[(String, String)],
    ) -> Vec<VarLayer> {
        let mut layers = Vec::new();
        for file in &self.defaults.vars_files {
            layers.push(VarLayer::File(file.clone()));
        }
        if !self.defaults.vars.is_empty() {
            layers.push(VarLayer::Inline {
                source: self.path.clone(),
                entries: self.defaults.vars.clone(),
            });
        }
        if let Some(project) = self.projects.get(project_name) {
            for file in &project.vars_files {
                layers.push(VarLayer::File(file.clone()));
            }
            if !project.vars.is_empty() {
                layers.push(VarLayer::Inline {
                    source: self.path.clone(),
                    entries: project.vars.clone(),
                });
            }
        }
        for file in cli_vars_files {
            layers.push(VarLayer::File(file.clone()));
        }
        if !cli_inline_vars.is_empty() {
            layers.push(VarLayer::CliLiteral(cli_inline_vars.to_vec()));
        }
        layers
    }

    /// Computes effective case filters for one project (`CLI > project > defaults`
    /// for `suite`/`layer`/`tags`, and union for `skip_tags`).
    pub fn filters_for(&self, project_name: &str, cli: &Filters) -> Filters {
        let project = self.projects.get(project_name);

        let suite = if !cli.suite.is_empty() {
            cli.suite.clone()
        } else if let Some(s) = project.and_then(|p| p.suite.as_ref()) {
            vec![s.clone()]
        } else if let Some(s) = &self.defaults.suite {
            vec![s.clone()]
        } else {
            Vec::new()
        };

        let layer = if !cli.layer.is_empty() {
            cli.layer.clone()
        } else if let Some(l) = project.and_then(|p| p.layer.as_ref()) {
            vec![l.clone()]
        } else if let Some(l) = &self.defaults.layer {
            vec![l.clone()]
        } else {
            Vec::new()
        };

        let tag = if !cli.tag.is_empty() {
            cli.tag.clone()
        } else if let Some(tags) = project.filter(|p| !p.tags.is_empty()).map(|p| &p.tags) {
            tags.clone()
        } else {
            self.defaults.tags.clone()
        };

        let mut skip_tag = Vec::new();
        let mut seen_skip = BTreeSet::new();
        for src in [
            self.defaults.skip_tags.as_slice(),
            project.map_or(&[][..], |p| p.skip_tags.as_slice()),
            cli.skip_tag.as_slice(),
        ] {
            for item in src {
                if seen_skip.insert(item.clone()) {
                    skip_tag.push(item.clone());
                }
            }
        }

        Filters {
            project: cli.project.clone(),
            suite,
            layer,
            tag,
            skip_tag,
            changed_files: cli.changed_files.clone(),
            changed_selection: cli.has_changed_file_filter(),
            include_uncovered: cli.include_uncovered,
        }
    }

    /// Combines `defaults` hooks (outer) and `project` hooks (inner) into one
    /// effective project-tier [`LifecycleHooks`], keeping teardown strictly in
    /// reverse order (`project.after_*` before `defaults.after_*`).
    pub fn hooks_for(&self, project_name: &str) -> LifecycleHooks {
        let project = self.projects.get(project_name);
        let mut before_all = self.defaults.hooks.before_all.clone();
        let mut before_each = self.defaults.hooks.before_each.clone();
        let mut after_each = Vec::new();
        let mut after_all = Vec::new();
        if let Some(p) = project {
            before_all.extend(p.hooks.before_all.iter().cloned());
            before_each.extend(p.hooks.before_each.iter().cloned());
            after_each.extend(p.hooks.after_each.iter().cloned());
            after_all.extend(p.hooks.after_all.iter().cloned());
        }
        after_each.extend(self.defaults.hooks.after_each.iter().cloned());
        after_all.extend(self.defaults.hooks.after_all.iter().cloned());
        LifecycleHooks {
            before_all,
            after_all,
            before_each,
            after_each,
        }
    }

    /// Resolves run-level settings (`jobs`, `retries`, `bail`, bundle/record
    /// paths) with strict `CLI > project > defaults` precedence.
    ///
    /// When multiple projects are selected without a CLI `--jobs` override,
    /// the minimum declared project `jobs` wins so a serial hardware/device
    /// project (`jobs: 1`) is never forced concurrent.
    pub fn resolve_run_settings(
        &self,
        selected_projects: &[String],
        cli: &CliRunOverrides,
    ) -> ResolvedRunSettings {
        let selected_cfgs: Vec<&ProjectConfig> = selected_projects
            .iter()
            .filter_map(|name| self.projects.get(name))
            .collect();
        let single_project = if selected_cfgs.len() == 1 {
            selected_cfgs.first().copied()
        } else {
            None
        };

        let project_jobs = selected_cfgs.iter().filter_map(|p| p.jobs).min();
        let jobs = cli
            .jobs
            .or(project_jobs)
            .or(self.defaults.jobs)
            .unwrap_or(1);

        let project_retries = selected_cfgs.iter().filter_map(|p| p.retries).max();
        let retries = if let Some(explicit) = cli.retries {
            explicit
        } else if cli.repeat > 1 {
            0
        } else {
            project_retries.or(self.defaults.retries).unwrap_or(0)
        };

        let project_bail = selected_cfgs.iter().any(|p| p.bail == Some(true));
        let project_bail_false = single_project.is_some_and(|p| p.bail == Some(false));
        let bail = if cli.bail || project_bail {
            true
        } else if project_bail_false {
            false
        } else {
            self.defaults.bail.unwrap_or(false)
        };

        let no_bundle = if cli.no_bundle {
            true
        } else if let Some(flag) = single_project.and_then(|p| p.no_bundle) {
            flag
        } else {
            self.defaults.no_bundle.unwrap_or(false)
        };

        let bundle_dir = cli
            .bundle_dir
            .clone()
            .or_else(|| single_project.and_then(|p| p.bundle_dir.clone()))
            .or_else(|| self.defaults.bundle_dir.clone());

        let record = cli
            .record
            .clone()
            .or_else(|| single_project.and_then(|p| p.record.clone()))
            .or_else(|| self.defaults.record.clone());

        let trace_steps = if cli.trace_steps {
            true
        } else if let Some(flag) = single_project.and_then(|p| p.trace_steps) {
            flag
        } else {
            self.defaults.trace_steps.unwrap_or(false)
        };

        ResolvedRunSettings {
            jobs,
            retries,
            bail,
            bundle_dir,
            no_bundle,
            record,
            trace_steps,
        }
    }
}

fn validate_defaults(
    raw: RawWorkspaceDefaults,
    base_dir: &Path,
    display: &str,
) -> Result<WorkspaceDefaults, String> {
    if raw.jobs == Some(0) {
        return Err(format!(
            "workspace config `{display}`: `defaults.jobs` must be at least 1"
        ));
    }
    let suite = validate_optional_label(raw.suite, "defaults.suite", display)?;
    let layer = validate_optional_label(raw.layer, "defaults.layer", display)?;
    let tags = validate_label_list(raw.tags, "defaults.tags", display)?;
    let skip_tags = validate_label_list(raw.skip_tags, "defaults.skip_tags", display)?;
    let vars_files =
        collect_vars_files(raw.vars_file, raw.vars_files, base_dir, "defaults", display)?;
    let vars = convert_vars(raw.vars, "defaults.vars", display)?;
    let plugins = resolve_path_list(raw.plugins, base_dir, "defaults.plugins", display)?;

    Ok(WorkspaceDefaults {
        jobs: raw.jobs,
        retries: raw.retries,
        bail: raw.bail,
        bundle_dir: raw.bundle_dir.map(|p| resolve_path(base_dir, &p)),
        no_bundle: raw.no_bundle,
        record: raw.record.map(|p| resolve_path(base_dir, &p)),
        trace_steps: raw.trace_steps,
        vars_files,
        vars,
        suite,
        layer,
        tags,
        skip_tags,
        plugins,
        hooks: LifecycleHooks {
            before_all: raw.before_all.map(|h| h.0).unwrap_or_default(),
            after_all: raw.after_all.map(|h| h.0).unwrap_or_default(),
            before_each: raw.before_each.map(|h| h.0).unwrap_or_default(),
            after_each: raw.after_each.map(|h| h.0).unwrap_or_default(),
        },
    })
}

fn validate_project(
    name: &str,
    raw: RawProjectConfig,
    base_dir: &Path,
    display: &str,
) -> Result<ProjectConfig, String> {
    if raw.paths.is_empty() {
        return Err(format!(
            "workspace config `{display}`: `projects.{name}.paths` must contain at least one file or directory"
        ));
    }
    if raw.jobs == Some(0) {
        return Err(format!(
            "workspace config `{display}`: `projects.{name}.jobs` must be at least 1"
        ));
    }
    let paths = resolve_path_list(
        raw.paths,
        base_dir,
        &format!("projects.{name}.paths"),
        display,
    )?;
    let suite = validate_optional_label(raw.suite, &format!("projects.{name}.suite"), display)?;
    let layer = validate_optional_label(raw.layer, &format!("projects.{name}.layer"), display)?;
    let tags = validate_label_list(raw.tags, &format!("projects.{name}.tags"), display)?;
    let skip_tags = validate_label_list(
        raw.skip_tags,
        &format!("projects.{name}.skip_tags"),
        display,
    )?;
    let covers = validate_covers(raw.covers, &format!("projects.{name}.covers"), display)?;
    let vars_files = collect_vars_files(
        raw.vars_file,
        raw.vars_files,
        base_dir,
        &format!("projects.{name}"),
        display,
    )?;
    let vars = convert_vars(raw.vars, &format!("projects.{name}.vars"), display)?;
    let plugins = resolve_path_list(
        raw.plugins,
        base_dir,
        &format!("projects.{name}.plugins"),
        display,
    )?;

    Ok(ProjectConfig {
        paths,
        jobs: raw.jobs,
        retries: raw.retries,
        bail: raw.bail,
        bundle_dir: raw.bundle_dir.map(|p| resolve_path(base_dir, &p)),
        no_bundle: raw.no_bundle,
        record: raw.record.map(|p| resolve_path(base_dir, &p)),
        trace_steps: raw.trace_steps,
        vars_files,
        vars,
        suite,
        layer,
        tags,
        skip_tags,
        covers,
        always_run: raw.always_run,
        plugins,
        hooks: LifecycleHooks {
            before_all: raw.before_all.map(|h| h.0).unwrap_or_default(),
            after_all: raw.after_all.map(|h| h.0).unwrap_or_default(),
            before_each: raw.before_each.map(|h| h.0).unwrap_or_default(),
            after_each: raw.after_each.map(|h| h.0).unwrap_or_default(),
        },
    })
}

/// Validates and normalizes `covers` globs: non-empty, unique and compilable.
fn validate_covers(values: Vec<String>, field: &str, display: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(values.len());
    let mut seen = BTreeSet::new();
    for value in values {
        let normalized = crate::core::filter::normalize_path(&value);
        if normalized.is_empty() {
            return Err(format!(
                "workspace config `{display}`: `{field}` entries must not be empty"
            ));
        }
        if let Err(error) = crate::core::filter::validate_glob(&normalized) {
            return Err(format!(
                "workspace config `{display}`: `{field}` contains invalid glob `{value}`: {error}; use `/` separators and `*`, `?`, `**` or `[...]`"
            ));
        }
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    Ok(out)
}

fn resolve_path(base_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

fn resolve_path_list(
    raw: Vec<PathBuf>,
    base_dir: &Path,
    field: &str,
    display: &str,
) -> Result<Vec<PathBuf>, String> {
    let mut resolved = Vec::with_capacity(raw.len());
    for entry in raw {
        if entry.as_os_str().is_empty() || entry.to_str().is_some_and(|s| s.trim().is_empty()) {
            return Err(format!(
                "workspace config `{display}`: `{field}` entries must not be empty"
            ));
        }
        resolved.push(resolve_path(base_dir, &entry));
    }
    Ok(resolved)
}

fn collect_vars_files(
    single: Option<PathBuf>,
    many: Vec<PathBuf>,
    base_dir: &Path,
    scope: &str,
    display: &str,
) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    if let Some(one) = single {
        if one.as_os_str().is_empty() || one.to_str().is_some_and(|s| s.trim().is_empty()) {
            return Err(format!(
                "workspace config `{display}`: `{scope}.vars_file` must not be empty"
            ));
        }
        files.push(resolve_path(base_dir, &one));
    }
    files.extend(resolve_path_list(
        many,
        base_dir,
        &format!("{scope}.vars_files"),
        display,
    )?);
    Ok(files)
}

fn validate_optional_label(
    value: Option<String>,
    field: &str,
    display: &str,
) -> Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(text) => {
            if text.trim().is_empty() {
                return Err(format!(
                    "workspace config `{display}`: `{field}` must not be empty"
                ));
            }
            Ok(Some(text))
        }
    }
}

fn validate_label_list(
    values: Vec<String>,
    field: &str,
    display: &str,
) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(values.len());
    let mut seen = BTreeSet::new();
    for value in values {
        if value.trim().is_empty() {
            return Err(format!(
                "workspace config `{display}`: `{field}` entries must not be empty"
            ));
        }
        if seen.insert(value.clone()) {
            out.push(value);
        }
    }
    Ok(out)
}

fn convert_vars(
    raw: BTreeMap<String, Value>,
    field: &str,
    display: &str,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::with_capacity(raw.len());
    for (name, value) in raw {
        if name.trim().is_empty() {
            return Err(format!(
                "workspace config `{display}`: `{field}` contains an empty variable name"
            ));
        }
        let text = match value {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => {
                return Err(format!(
                    "workspace config `{display}`: `{field}.{name}` has no value; use a string, number, or boolean"
                ));
            }
            Value::Array(_) | Value::Object(_) => {
                return Err(format!(
                    "workspace config `{display}`: `{field}.{name}` must be a string, number, or boolean"
                ));
            }
        };
        out.push((name, text));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_temp(name: &str, content: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("da-workspace-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file = dir.join("da.yaml");
        std::fs::write(&file, content).expect("write config");
        (dir, file)
    }

    #[test]
    fn loads_resolves_relative_paths_and_applies_precedence() {
        let (dir, file) = write_temp(
            "precedence",
            r#"
version: 1
defaults:
  jobs: 2
  retries: 1
  bail: false
  vars_file: vars/base.yaml
  vars:
    PORT: 8080
    ENV: default
  skip_tags: [manual]
  plugins:
    - ./plugins/shared
projects:
  web:
    paths: [cases/web]
    jobs: 4
    retries: 2
    vars_file: vars/web.yaml
    vars:
      ENV: web
    layer: web
    tags: [smoke]
    skip_tags: [flaky]
    plugins:
      - ./plugins/web
  device:
    paths: [cases/device]
    jobs: 1
"#,
        );

        let cfg = WorkspaceConfig::load(&file).expect("valid config must load");
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.projects["web"].paths, vec![dir.join("cases/web")]);
        assert_eq!(
            cfg.selected_plugins(&["web".to_string()]),
            vec![dir.join("./plugins/shared"), dir.join("./plugins/web")]
        );

        // Single project settings: project overrides defaults, CLI overrides project.
        let web_only = cfg.resolve_run_settings(&["web".to_string()], &CliRunOverrides::default());
        assert_eq!(web_only.jobs, 4);
        assert_eq!(web_only.retries, 2);

        let cli_win = cfg.resolve_run_settings(
            &["web".to_string()],
            &CliRunOverrides {
                jobs: Some(8),
                retries: Some(0),
                bail: true,
                ..CliRunOverrides::default()
            },
        );
        assert_eq!(cli_win.jobs, 8);
        assert_eq!(cli_win.retries, 0);
        assert!(cli_win.bail);

        // Multi-project settings respect serial device project (`jobs: 1`).
        let both = cfg.resolve_run_settings(
            &["device".to_string(), "web".to_string()],
            &CliRunOverrides::default(),
        );
        assert_eq!(both.jobs, 1);

        // Variable layer order: defaults file -> defaults inline -> project file -> project inline -> CLI file -> CLI var.
        let layers = cfg.var_layers_for(
            "web",
            &[PathBuf::from("cli.yaml")],
            &[("ENV".to_string(), "cli".to_string())],
        );
        assert_eq!(layers.len(), 6);
        assert_eq!(layers[0], VarLayer::File(dir.join("vars/base.yaml")));
        assert!(matches!(layers[1], VarLayer::Inline { .. }));
        assert_eq!(layers[2], VarLayer::File(dir.join("vars/web.yaml")));
        assert!(matches!(layers[3], VarLayer::Inline { .. }));
        assert_eq!(layers[4], VarLayer::File(PathBuf::from("cli.yaml")));
        assert_eq!(
            layers[5],
            VarLayer::CliLiteral(vec![("ENV".to_string(), "cli".to_string())])
        );

        // Filters: CLI overrides layer/tag; skip_tag unions defaults + project + CLI.
        let filters = cfg.filters_for(
            "web",
            &Filters {
                skip_tag: vec!["wip".to_string()],
                ..Filters::default()
            },
        );
        assert_eq!(filters.layer, vec!["web"]);
        assert_eq!(filters.tag, vec!["smoke"]);
        assert_eq!(filters.skip_tag, vec!["manual", "flaky", "wip"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_unknown_version_fields_empty_projects_and_unknown_selection() {
        let (dir1, file1) = write_temp("bad-ver", "version: 2\nprojects:\n  a:\n    paths: [x]\n");
        assert!(WorkspaceConfig::load(&file1).is_err());
        let _ = std::fs::remove_dir_all(&dir1);

        let (dir2, file2) = write_temp(
            "bad-field",
            "version: 1\nunknown_key: true\nprojects:\n  a:\n    paths: [x]\n",
        );
        assert!(WorkspaceConfig::load(&file2).is_err());
        let _ = std::fs::remove_dir_all(&dir2);

        let (dir3, file3) = write_temp("empty-proj", "version: 1\nprojects: {}\n");
        assert!(WorkspaceConfig::load(&file3).is_err());
        let _ = std::fs::remove_dir_all(&dir3);

        let (dir4, file4) = write_temp("ok-sel", "version: 1\nprojects:\n  web:\n    paths: [x]\n");
        let cfg = WorkspaceConfig::load(&file4).expect("must load");
        let err = cfg
            .select_projects(&["ios".to_string()])
            .expect_err("unknown project must fail");
        assert!(err.contains("ios") && err.contains("web"), "err={err}");
        let _ = std::fs::remove_dir_all(&dir4);
    }

    #[test]
    fn project_covers_validate_and_filters_propagate_changed_files() {
        let (dir, file) = write_temp(
            "covers",
            "version: 1\nprojects:\n  api:\n    paths: [cases/api]\n    covers: [\"src\\\\api\\\\**\", \"src/api/**\"]\n    always_run: true\n",
        );
        let cfg = WorkspaceConfig::load(&file).expect("covers must load");
        let project = cfg.projects.get("api").expect("api project");
        assert_eq!(project.covers, vec!["src/api/**"]);
        assert!(project.always_run);
        let cli = Filters {
            changed_files: vec!["src/api/handler.rs".to_string()],
            include_uncovered: true,
            ..Filters::default()
        };
        let effective = cfg.filters_for("api", &cli);
        assert_eq!(effective.changed_files, vec!["src/api/handler.rs"]);
        assert!(effective.include_uncovered);
        let _ = std::fs::remove_dir_all(&dir);

        for (label, yaml) in [
            (
                "blank",
                "version: 1\nprojects:\n  api:\n    paths: [cases]\n    covers: [\"  \"]\n",
            ),
            (
                "invalid",
                "version: 1\nprojects:\n  api:\n    paths: [cases]\n    covers: [\"src/[bad\"]\n",
            ),
        ] {
            let (dir, file) = write_temp(&format!("covers-{label}"), yaml);
            let err = WorkspaceConfig::load(&file).expect_err("invalid covers must fail");
            assert!(err.contains("covers"), "{label}: err={err}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
