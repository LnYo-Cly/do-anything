//! Embedded Rust fluent SDK over `do-anything`'s engine and interactive session runtime.
//!
//! This module gives Rust developers and `cargo test` suites a concise,
//! strongly-typed entry point over [`Registry`], [`runner`], [`crate::report`],
//! and [`crate::session::handle`] without spawning the `da` binary or adding
//! extra crates.
//!
//! Two execution styles share the same registry, drivers, secret redaction,
//! and assertion matchers:
//!
//! - **Deterministic cases and suites** via [`Da`], [`CaseBuilder`],
//!   [`StepBuilder`], and [`RetryBuilder`] (plus typed builders such as
//!   `HttpStep`, `DbQueryStep`, `RedisStep`, `CliStep`, `ProcStartStep`, and
//!   `BrowserOpenStep` when their Cargo features are enabled).
//! - **Stateful interactive and hybrid sessions** via [`Da::session`] and
//!   [`LiveSession`], supporting step-by-step execution, YAML skeleton replay
//!   with optional bounded local AI heal, exploration export to deterministic
//!   YAML, and RAII cleanup on drop.
//!
//! # Example
//!
//! ```rust
//! use do_anything::core::registry::{
//!     StepDefinition, allow_retry, no_lint_warnings,
//! };
//! use do_anything::sdk::{CaseBuilder, Da, StepBuilder};
//! use serde_json::{Value, json};
//!
//! let da = Da::empty()
//!     .register_step(StepDefinition {
//!         name: "app.order",
//!         description: "Creates a sample order.",
//!         args_schema: json!({"type": "object"}),
//!         validate: |_| Ok(()),
//!         check_retry: allow_retry,
//!         lint_warnings: no_lint_warnings,
//!         run: |args, _| {
//!             Ok(json!({
//!                 "id": "ord-42",
//!                 "status": "paid",
//!                 "total": args["qty"].as_i64().unwrap_or(0) * 10,
//!             }))
//!         },
//!     })?;
//!
//! let result = da.run_case(
//!     CaseBuilder::new("order flow")
//!         .step(
//!             StepBuilder::new("app.order", json!({ "qty": 3 }))
//!                 .expect_eq("$.status", "paid")
//!                 .expect_gt("$.total", 0)
//!                 .expect_matches("$", json!({ "status": "paid", "total": 30 }))
//!                 .save("order_id", "$.id"),
//!         ),
//! )?;
//!
//! result.ensure_passed()?;
//! assert_eq!(
//!     result.cases()[0].steps[0].saved.get("order_id").map(String::as_str),
//!     Some("ord-42"),
//! );
//! # Ok::<(), do_anything::sdk::SdkError>(())
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use serde_saphyr::Location;

use crate::core::bundle::FailureBundles;
use crate::core::case::{
    self, Case, CaseError, CaseWarning, DEFAULT_RETRY_INTERVAL_MS, Expectation, LoadedCase,
    Matcher, Observation, RetryPolicy, SavedValue, Step,
};
use crate::core::events::{Event, EventBus};
use crate::core::filter::Filters;
use crate::core::observer::ObserverDefinition;
use crate::core::output::{self, Format, ReportSummary};
use crate::core::paths;
use crate::core::registry::{
    DynamicObserverDefinition, DynamicStepDefinition, Registry, StepDefinition,
};
use crate::core::report::{CaseReport, RunOutcome, RunReport, Summary};
use crate::core::runner::{self, CancelToken, RecordWriters, RunConfig};
use crate::core::secrets::Secrets;
use crate::drivers;
use crate::exit::ExitCode;
use crate::report::{self as html_report, ReportError};
use crate::session::export::ExportOptions;
use crate::session::model_hook::{
    BuiltinModelSpec, CoordMode, DEFAULT_HOOK_TIMEOUT_MS, ModelHookSpec,
};
use crate::session::store::StoredObservation;
use crate::session::{
    self, ActRequest, DEFAULT_ACT_MAX_STEPS, DEFAULT_IDLE_TIMEOUT_MS,
    DEFAULT_REPLAY_HEAL_MAX_STEPS, ExtractRequest, JudgeRequest, ReplayOnFailure, ReplayRequest,
    SessionRequest, SessionResponse, StepInput,
};

/// Errors returned by the embedded Rust SDK.
#[derive(Debug)]
pub enum SdkError {
    /// Registering a built-in, custom, or dynamic step/observer failed.
    Registry(String),
    /// Loading an external plugin executable failed.
    #[cfg(feature = "plugin")]
    Plugin {
        /// Human-readable diagnostic from plugin loading.
        message: String,
        /// Exit code matching the failure category.
        exit_code: ExitCode,
    },
    /// A programmatically built case, YAML string, vars file, or option is invalid.
    InvalidCase(String),
    /// A run did not pass (`Rejected`, `NoMatch`, failed assertion, timeout, or error).
    RunFailed {
        /// Exit code matching the highest-precedence failure in the run.
        exit_code: ExitCode,
        /// Secret-redacted human-readable diagnostic report.
        diagnostic: String,
    },
    /// An interactive session command returned a non-success exit code.
    Session {
        /// Exit code returned by the session handler.
        exit_code: ExitCode,
        /// Structured error kind from the session payload, if present.
        kind: String,
        /// Secret-redacted error message.
        message: String,
        /// Full secret-redacted JSON payload returned by the session handler.
        payload: Value,
    },
    /// Building or writing an offline HTML report failed.
    Report(ReportError),
}

impl SdkError {
    /// Returns the `da` exit code corresponding to this error.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Registry(_) | Self::InvalidCase(_) => ExitCode::InvalidCase,
            #[cfg(feature = "plugin")]
            Self::Plugin { exit_code, .. } => *exit_code,
            Self::RunFailed { exit_code, .. } => *exit_code,
            Self::Session { exit_code, .. } => *exit_code,
            Self::Report(error) => error.exit_code(),
        }
    }
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registry(message) => write!(f, "registry error: {message}"),
            #[cfg(feature = "plugin")]
            Self::Plugin { message, .. } => write!(f, "plugin error: {message}"),
            Self::InvalidCase(message) => write!(f, "invalid case: {message}"),
            Self::RunFailed { diagnostic, .. } => f.write_str(diagnostic),
            Self::Session { kind, message, .. } => write!(f, "session error ({kind}): {message}"),
            Self::Report(error) => write!(f, "report error: {error}"),
        }
    }
}

impl std::error::Error for SdkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Report(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ReportError> for SdkError {
    fn from(error: ReportError) -> Self {
        Self::Report(error)
    }
}

/// Top-level embedded test runner and session client.
///
/// Construct one with [`Da::new`] to register every compiled-in driver and
/// observer, or with [`Da::empty`] when registering only custom Rust steps.
pub struct Da {
    registry: Registry,
    bus: EventBus,
    vars: Vec<(String, String)>,
    vars_files: Vec<PathBuf>,
    secrets: Secrets,
    filters: Filters,
    jobs: usize,
    bail: bool,
    retries: usize,
    cancel: Option<CancelToken>,
    failure_bundles_dir: Option<PathBuf>,
    record_dir: Option<PathBuf>,
    trace_steps: bool,
}

impl Da {
    /// Creates a runner with every compiled-in driver and observer registered.
    pub fn new() -> Result<Self, SdkError> {
        let mut registry = Registry::new();
        drivers::register(&mut registry).map_err(SdkError::Registry)?;
        drivers::register_observers(&mut registry).map_err(SdkError::Registry)?;
        Ok(Self::with_registry(registry))
    }

    /// Creates a runner with an empty [`Registry`].
    ///
    /// Useful for in-process custom steps or builds with `--no-default-features`.
    pub fn empty() -> Self {
        Self::with_registry(Registry::new())
    }

    /// Creates a runner backed by a caller-supplied [`Registry`].
    pub fn with_registry(registry: Registry) -> Self {
        Self {
            registry,
            bus: EventBus::new(),
            vars: Vec::new(),
            vars_files: Vec::new(),
            secrets: Secrets::new(),
            filters: Filters::default(),
            jobs: 1,
            bail: false,
            retries: 0,
            cancel: None,
            failure_bundles_dir: None,
            record_dir: None,
            trace_steps: false,
        }
    }

    /// Borrows the underlying step, observer, and session registry.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Registers an additional compiled-in or custom Rust [`StepDefinition`].
    pub fn register_step(mut self, definition: StepDefinition) -> Result<Self, SdkError> {
        self.registry
            .register(definition)
            .map_err(SdkError::Registry)?;
        Ok(self)
    }

    /// Registers a runtime-constructed [`DynamicStepDefinition`].
    pub fn register_dynamic_step(
        mut self,
        definition: DynamicStepDefinition,
    ) -> Result<Self, SdkError> {
        self.registry
            .register_dynamic(definition)
            .map_err(SdkError::Registry)?;
        Ok(self)
    }

    /// Registers an additional [`ObserverDefinition`].
    pub fn register_observer(mut self, definition: ObserverDefinition) -> Result<Self, SdkError> {
        self.registry
            .register_observer(definition)
            .map_err(SdkError::Registry)?;
        Ok(self)
    }

    /// Registers a runtime-constructed [`DynamicObserverDefinition`].
    pub fn register_dynamic_observer(
        mut self,
        definition: DynamicObserverDefinition,
    ) -> Result<Self, SdkError> {
        self.registry
            .register_observer_dynamic(definition)
            .map_err(SdkError::Registry)?;
        Ok(self)
    }

    /// Loads an external JSON-RPC 2.0 plugin executable into the registry.
    #[cfg(feature = "plugin")]
    pub fn plugin(mut self, path: impl AsRef<Path>) -> Result<Self, SdkError> {
        let paths = [path.as_ref().to_path_buf()];
        crate::plugin::register(&mut self.registry, &paths).map_err(|error| SdkError::Plugin {
            exit_code: error.exit_code(),
            message: error.message().to_string(),
        })?;
        Ok(self)
    }

    /// Adds a variable override (same precedence as CLI `--var`).
    pub fn var(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.push((name.into(), value.into()));
        self
    }

    /// Adds multiple variable overrides in order.
    pub fn vars<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in vars {
            self.vars.push((name.into(), value.into()));
        }
        self
    }

    /// Adds a secret variable override and registers its value for redaction.
    ///
    /// Unlike `${env:NAME}`, this lets Rust 2024 tests inject sensitive tokens
    /// without mutating process environment variables while keeping reports,
    /// JSON outputs, failure bundles, and HTML reports scrubbed.
    pub fn secret_var(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let value = value.into();
        self.secrets.record(&value);
        self.vars.push((name.into(), value));
        self
    }

    /// Registers an arbitrary sensitive string for redaction across outputs.
    pub fn secret(mut self, value: impl AsRef<str>) -> Self {
        self.secrets.record(value.as_ref());
        self
    }

    /// Adds a YAML variables file (same precedence as CLI `--vars-file`).
    pub fn vars_file(mut self, path: impl AsRef<Path>) -> Self {
        self.vars_files.push(path.as_ref().to_path_buf());
        self
    }

    /// Replaces the active case selection [`Filters`].
    pub fn filter(mut self, filters: Filters) -> Self {
        self.filters = filters;
        self
    }

    /// Restricts execution to cases matching one of the given projects.
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.filters.project.push(project.into());
        self
    }

    /// Restricts execution to cases matching one of the given suites.
    pub fn suite(mut self, suite: impl Into<String>) -> Self {
        self.filters.suite.push(suite.into());
        self
    }

    /// Restricts execution to cases matching one of the given layers.
    pub fn layer(mut self, layer: impl Into<String>) -> Self {
        self.filters.layer.push(layer.into());
        self
    }

    /// Restricts execution to cases carrying at least one of the given tags.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.filters.tag.push(tag.into());
        self
    }

    /// Excludes cases carrying the given tag.
    pub fn skip_tag(mut self, tag: impl Into<String>) -> Self {
        self.filters.skip_tag.push(tag.into());
        self
    }

    /// Sets how many cases may execute in parallel. Values below 1 run serially.
    pub fn jobs(mut self, jobs: usize) -> Self {
        self.jobs = jobs.max(1);
        self
    }

    /// Stops scheduling remaining queued cases after any case fails or errors.
    pub fn bail(mut self, enabled: bool) -> Self {
        self.bail = enabled;
        self
    }

    /// Retries failing or errored cases up to `retries` additional times after full session teardown.
    pub fn retries(mut self, retries: usize) -> Self {
        self.retries = retries;
        self
    }

    /// Attaches a cooperative [`CancelToken`] to interrupt a running suite cleanly.
    pub fn cancel_token(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// Enables failure-bundle writing into `dir` when any case fails or errors.
    pub fn failure_bundles(mut self, dir: impl AsRef<Path>) -> Self {
        self.failure_bundles_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Records complete evidence for every passing and failing case into `dir`.
    ///
    /// `dir` must not exist yet or must be empty when a run starts. Once the
    /// run finishes, call [`RunResult::write_html_report`] to render an offline
    /// HTML report.
    pub fn record(mut self, dir: impl AsRef<Path>) -> Self {
        self.record_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Captures per-step session evidence after each step when [`Self::record`] is enabled.
    pub fn trace_steps(mut self, enabled: bool) -> Self {
        self.trace_steps = enabled;
        self
    }

    /// Subscribes a synchronous progress listener to the run [`EventBus`].
    pub fn on_event<F>(mut self, listener: F) -> Self
    where
        F: Fn(&Event) + Send + Sync + 'static,
    {
        self.bus.subscribe(listener);
        self
    }

    /// Builds, validates, and runs one programmatically constructed case.
    pub fn run_case(&self, case: CaseBuilder) -> Result<RunResult, SdkError> {
        self.run_cases([case])
    }

    /// Builds, validates, and runs a collection of programmatically constructed cases.
    pub fn run_cases<I>(&self, cases: I) -> Result<RunResult, SdkError>
    where
        I: IntoIterator<Item = CaseBuilder>,
    {
        let mut loaded = Vec::new();
        for builder in cases {
            loaded.push(builder.build()?);
        }
        if loaded.is_empty() {
            return Err(SdkError::InvalidCase(
                "no cases provided; pass at least one case".to_string(),
            ));
        }
        self.run_loaded(loaded)
    }

    /// Parses, validates, and runs one inline YAML case string.
    pub fn run_yaml(&self, yaml: &str) -> Result<RunResult, SdkError> {
        self.run_yaml_named("<inline>.yaml", yaml)
    }

    /// Parses, validates, and runs one inline YAML case string with an explicit virtual path.
    ///
    /// Relative paths inside steps (such as SQLite files or uploads) resolve
    /// against the parent directory of `path`.
    pub fn run_yaml_named(
        &self,
        path: impl Into<PathBuf>,
        yaml: &str,
    ) -> Result<RunResult, SdkError> {
        let path = path.into();
        let parsed = case::parse(yaml).map_err(SdkError::InvalidCase)?;
        let loaded = LoadedCase {
            path,
            case: parsed,
            case_sha256: Some(crate::core::sha256::hex(yaml.as_bytes())),
            overridden_vars: Vec::new(),
            source_yaml: Some(yaml.to_string()),
            data_row: None,
        };
        self.run_loaded(vec![loaded])
    }

    /// Discovers, loads, validates, and runs a YAML case file or directory.
    pub fn run_path(&self, path: impl AsRef<Path>) -> Result<RunResult, SdkError> {
        self.run_paths(&[path.as_ref().to_path_buf()])
    }

    /// Discovers, loads, validates, and runs one or more YAML case files or directories.
    pub fn run_paths(&self, paths: &[PathBuf]) -> Result<RunResult, SdkError> {
        let mut secrets = self.secrets.clone();
        let (loaded, errors) = self.load_from_paths(paths, &mut secrets)?;
        if !errors.is_empty() {
            return Ok(RunResult {
                outcome: RunOutcome::Rejected { errors },
                secrets,
                record_dir: self.record_dir.clone(),
            });
        }
        self.execute_loaded(loaded, secrets)
    }

    /// Applies configured variable overrides, validates, and runs pre-loaded cases.
    pub fn run_loaded(&self, mut cases: Vec<LoadedCase>) -> Result<RunResult, SdkError> {
        let mut secrets = self.secrets.clone();
        let errors = self.prepare_loaded(&mut cases, &mut secrets)?;
        if !errors.is_empty() {
            return Ok(RunResult {
                outcome: RunOutcome::Rejected { errors },
                secrets,
                record_dir: self.record_dir.clone(),
            });
        }
        self.execute_loaded(cases, secrets)
    }

    /// Validates one programmatically constructed case without executing any step.
    pub fn lint_case(&self, case: CaseBuilder) -> Result<LintOutcome, SdkError> {
        self.lint_cases([case])
    }

    /// Validates multiple programmatically constructed cases without executing any step.
    pub fn lint_cases<I>(&self, cases: I) -> Result<LintOutcome, SdkError>
    where
        I: IntoIterator<Item = CaseBuilder>,
    {
        let mut loaded = Vec::new();
        for builder in cases {
            loaded.push(builder.build()?);
        }
        if loaded.is_empty() {
            return Err(SdkError::InvalidCase(
                "no cases provided; pass at least one case".to_string(),
            ));
        }
        self.lint_loaded(loaded)
    }

    /// Parses and validates an inline YAML case without executing any step.
    pub fn lint_yaml(&self, yaml: &str) -> Result<LintOutcome, SdkError> {
        let parsed = case::parse(yaml).map_err(SdkError::InvalidCase)?;
        self.lint_loaded(vec![LoadedCase::new(
            PathBuf::from("<inline>.yaml"),
            parsed,
        )])
    }

    /// Discovers, loads, and validates YAML case files or directories without executing steps.
    pub fn lint_paths(&self, paths: &[PathBuf]) -> Result<LintOutcome, SdkError> {
        let mut secrets = self.secrets.clone();
        let (loaded, mut errors) = self.load_from_paths(paths, &mut secrets)?;
        let mut preflight_errors = runner::preflight(&loaded, &self.registry, &mut secrets);
        errors.append(&mut preflight_errors);
        let warnings = runner::preflight_warnings(&loaded, &self.registry, &mut secrets);
        Ok(LintOutcome { errors, warnings })
    }

    /// Creates a stateful interactive session client backed by `sessions_dir`.
    pub fn session(&self, sessions_dir: impl AsRef<Path>) -> SessionClient<'_> {
        SessionClient::new(&self.registry, sessions_dir.as_ref().to_path_buf())
    }

    fn lint_loaded(&self, mut cases: Vec<LoadedCase>) -> Result<LintOutcome, SdkError> {
        let mut secrets = self.secrets.clone();
        let mut errors = self.prepare_loaded(&mut cases, &mut secrets)?;
        if errors.is_empty() {
            errors.extend(runner::preflight(&cases, &self.registry, &mut secrets));
        }
        let warnings = runner::preflight_warnings(&cases, &self.registry, &mut secrets);
        Ok(LintOutcome { errors, warnings })
    }

    fn load_from_paths(
        &self,
        paths: &[PathBuf],
        secrets: &mut Secrets,
    ) -> Result<(Vec<LoadedCase>, Vec<CaseError>), SdkError> {
        let files = match case::discover(paths) {
            Ok(files) => files,
            Err(error) => return Ok((Vec::new(), vec![error])),
        };
        if files.is_empty() {
            return Ok((
                Vec::new(),
                vec![CaseError::invalid(
                    paths.first().cloned().unwrap_or_default(),
                    "no `.yaml` or `.yml` case files found; pass a case file or a directory that contains one",
                )],
            ));
        }

        let mut loaded = Vec::with_capacity(files.len());
        let mut errors = Vec::new();
        for file in &files {
            match case::load_file(file) {
                Ok(case) => loaded.push(case),
                Err(error) => errors.push(error),
            }
        }
        let mut override_errors = self.prepare_loaded(&mut loaded, secrets)?;
        errors.append(&mut override_errors);
        Ok((loaded, errors))
    }

    fn prepare_loaded(
        &self,
        cases: &mut [LoadedCase],
        secrets: &mut Secrets,
    ) -> Result<Vec<CaseError>, SdkError> {
        let mut errors = Vec::new();
        let mut overrides = Vec::new();
        let mut overridden_names = BTreeSet::new();

        for path in &self.vars_files {
            let entries = case::load_vars_file(path).map_err(SdkError::InvalidCase)?;
            for (name, value) in entries {
                overridden_names.insert(name.clone());
                match case::expand_env(&value, secrets) {
                    Ok(expanded) => overrides.push((name, expanded)),
                    Err(message) => errors.push(CaseError::invalid(
                        path.clone(),
                        format!("variable `{name}`: {message}"),
                    )),
                }
            }
        }

        for (name, value) in &self.vars {
            overridden_names.insert(name.clone());
            overrides.push((name.clone(), value.clone()));
        }
        let overridden_vars: Vec<String> = overridden_names.into_iter().collect();

        for loaded in cases {
            if let Err(message) = case::expand_vars(&mut loaded.case.vars, secrets) {
                errors.push(CaseError::invalid(loaded.path.clone(), message));
                continue;
            }
            for (name, value) in &overrides {
                loaded.case.vars.insert(name.clone(), value.clone());
            }
            loaded.overridden_vars = overridden_vars.clone();
        }
        Ok(errors)
    }

    fn execute_loaded(
        &self,
        cases: Vec<LoadedCase>,
        mut secrets: Secrets,
    ) -> Result<RunResult, SdkError> {
        if let Some(dir) = &self.record_dir {
            check_record_directory(dir)?;
        }
        let mut failure_writer = self
            .failure_bundles_dir
            .as_ref()
            .map(|dir| FailureBundles::new(dir.clone()));
        let mut record_writer = self
            .record_dir
            .as_ref()
            .map(|dir| FailureBundles::record(dir.clone()));

        let outcome = runner::run_configured(
            &cases,
            &self.registry,
            &self.bus,
            RecordWriters {
                failures: failure_writer.as_mut(),
                record: record_writer.as_mut(),
                trace_steps: self.trace_steps,
            },
            &self.filters,
            &mut secrets,
            &RunConfig {
                jobs: self.jobs,
                bail: self.bail,
                retries: self.retries,
                cancel: self.cancel.clone(),
                failure_handler: None,
                completion_sink: None,
            },
        );
        Ok(RunResult {
            outcome,
            secrets,
            record_dir: self.record_dir.clone(),
        })
    }
}

/// Result of validating one or more cases without executing steps.
#[derive(Debug, Clone)]
pub struct LintOutcome {
    errors: Vec<CaseError>,
    warnings: Vec<CaseWarning>,
}

impl LintOutcome {
    /// Whether validation reported zero errors.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Preflight or load errors found across the checked cases.
    pub fn errors(&self) -> &[CaseError] {
        &self.errors
    }

    /// Non-fatal fragility warnings reported by registered steps.
    pub fn warnings(&self) -> &[CaseWarning] {
        &self.warnings
    }
}

/// Outcome of an embedded SDK run, paired with the collected [`Secrets`] for safe rendering.
#[derive(Debug, Clone)]
pub struct RunResult {
    outcome: RunOutcome,
    secrets: Secrets,
    record_dir: Option<PathBuf>,
}

impl RunResult {
    /// Whether every selected case ran and passed.
    pub fn is_ok(&self) -> bool {
        self.outcome.is_ok()
    }

    /// Returns the `da` exit code for this run.
    pub fn exit_code(&self) -> ExitCode {
        self.outcome.exit_code()
    }

    /// Borrows the underlying [`RunOutcome`].
    pub fn outcome(&self) -> &RunOutcome {
        &self.outcome
    }

    /// Borrows the [`RunReport`] when cases executed (`RunOutcome::Completed`).
    pub fn report(&self) -> Option<&RunReport> {
        match &self.outcome {
            RunOutcome::Completed(report) => Some(report),
            RunOutcome::Rejected { .. } | RunOutcome::NoMatch { .. } => None,
        }
    }

    /// Returns summary counts when cases executed.
    pub fn summary(&self) -> Option<Summary> {
        self.report().map(RunReport::summary)
    }

    /// Returns the executed case reports, or an empty slice if nothing ran.
    pub fn cases(&self) -> &[CaseReport] {
        self.report().map_or(&[], |report| report.cases.as_slice())
    }

    /// Finds the first executed [`CaseReport`] whose name equals `name`.
    pub fn case(&self, name: &str) -> Option<&CaseReport> {
        self.cases().iter().find(|case| case.name == name)
    }

    /// Renders a secret-redacted human-readable text report.
    pub fn to_text(&self) -> String {
        let rendered = output::render(&self.outcome, Format::Text, &self.secrets);
        match (rendered.stdout.is_empty(), rendered.stderr.is_empty()) {
            (false, true) => rendered.stdout,
            (true, false) => rendered.stderr,
            (false, false) => format!("{}{}", rendered.stdout, rendered.stderr),
            (true, true) => String::new(),
        }
    }

    /// Renders the secret-redacted JSON report produced by `da run --output json`.
    pub fn to_json(&self) -> Value {
        let rendered = output::render(&self.outcome, Format::Json, &self.secrets);
        serde_json::from_str(&rendered.stdout).unwrap_or_else(|_| {
            json!({
                "ok": self.is_ok(),
                "error": "could not serialize run report as JSON",
            })
        })
    }

    /// Returns `Ok(self)` when every case passed, or [`SdkError::RunFailed`] with a redacted report.
    pub fn ensure_passed(&self) -> Result<&Self, SdkError> {
        if self.is_ok() {
            Ok(self)
        } else {
            Err(SdkError::RunFailed {
                exit_code: self.exit_code(),
                diagnostic: self.to_text(),
            })
        }
    }

    /// Convenience assertion for `#[test]` functions.
    ///
    /// Panics with the secret-redacted failure report when `!self.is_ok()`.
    /// Non-test callers should use [`Self::ensure_passed`] instead.
    #[track_caller]
    pub fn assert_passed(&self) {
        assert!(
            self.is_ok(),
            "do-anything run failed (exit code {}):\n{}",
            self.exit_code() as u8,
            self.to_text()
        );
    }

    /// Builds and writes an offline self-contained HTML report from the directory
    /// configured via [`Da::record`].
    pub fn write_html_report(
        &self,
        output_path: impl AsRef<Path>,
        shareable: bool,
    ) -> Result<ReportSummary, SdkError> {
        let Some(record_dir) = &self.record_dir else {
            return Err(SdkError::InvalidCase(
                "cannot build an HTML report without a record directory; call `Da::record(dir)` before running".to_string(),
            ));
        };
        build_html_report(record_dir, output_path, shareable)
    }
}

/// Builds and writes an offline HTML report from a recorded run or session directory.
pub fn build_html_report(
    record_dir: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    shareable: bool,
) -> Result<ReportSummary, SdkError> {
    let report = html_report::build(record_dir.as_ref(), shareable)?;
    report.write(output_path.as_ref())?;
    Ok(*report.summary())
}

/// Fluent builder for one declarative test [`Case`].
#[derive(Debug, Clone)]
pub struct CaseBuilder {
    name: String,
    path: Option<PathBuf>,
    base_dir: Option<PathBuf>,
    vars: BTreeMap<String, String>,
    project: Option<String>,
    suite: Option<String>,
    layer: Option<String>,
    tags: Vec<String>,
    observe: Vec<(String, String, Value)>,
    steps: Vec<StepBuilder>,
    finally: Vec<StepBuilder>,
}

impl CaseBuilder {
    /// Starts a new case with the given human-readable `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            path: None,
            base_dir: None,
            vars: BTreeMap::new(),
            project: None,
            suite: None,
            layer: None,
            tags: Vec::new(),
            observe: Vec::new(),
            steps: Vec::new(),
            finally: Vec::new(),
        }
    }

    /// Sets the virtual file path shown in reports and used for relative step paths.
    pub fn path(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Sets the base directory against which relative step paths resolve.
    pub fn base_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.base_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Defines a case-level variable usable via `${name}`.
    pub fn var(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.insert(name.into(), value.into());
        self
    }

    /// Defines multiple case-level variables.
    pub fn vars<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in vars {
            self.vars.insert(name.into(), value.into());
        }
        self
    }

    /// Sets the optional `project` classification field.
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Sets the optional `suite` classification field.
    pub fn suite(mut self, suite: impl Into<String>) -> Self {
        self.suite = Some(suite.into());
        self
    }

    /// Sets the optional `layer` classification field.
    pub fn layer(mut self, layer: impl Into<String>) -> Self {
        self.layer = Some(layer.into());
        self
    }

    /// Adds one classification tag.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Adds multiple classification tags.
    pub fn tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags.extend(tags.into_iter().map(Into::into));
        self
    }

    /// Attaches an observer collected around every step (`$.observed.<name>`).
    pub fn observe(
        mut self,
        name: impl Into<String>,
        kind: impl Into<String>,
        args: Value,
    ) -> Self {
        self.observe.push((name.into(), kind.into(), args));
        self
    }

    /// Attaches a `log.file` observer for `path`.
    #[cfg(feature = "log")]
    pub fn observe_log(self, name: impl Into<String>, path: impl Into<String>) -> Self {
        self.observe(name, "log.file", json!({ "path": path.into() }))
    }

    /// Attaches an `fs.watch` observer for `path`.
    #[cfg(feature = "fs")]
    pub fn observe_fs(self, name: impl Into<String>, path: impl Into<String>) -> Self {
        self.observe(name, "fs.watch", json!({ "path": path.into() }))
    }

    /// Attaches a `browser.network` observer.
    #[cfg(feature = "browser")]
    pub fn observe_browser_network(self, name: impl Into<String>) -> Self {
        self.observe(name, "browser.network", json!({}))
    }

    /// Appends one step to the case's main `steps` sequence.
    pub fn step(mut self, step: impl Into<StepBuilder>) -> Self {
        self.steps.push(step.into());
        self
    }

    /// Appends one cleanup step executed in `finally` before sessions close.
    pub fn finally(mut self, step: impl Into<StepBuilder>) -> Self {
        self.finally.push(step.into());
        self
    }

    /// Renders this case as deterministic YAML after validating all case-format invariants.
    pub fn to_yaml(&self) -> Result<String, SdkError> {
        let loaded = self.clone().build()?;
        Ok(loaded.source_yaml.unwrap_or_default())
    }

    /// Validates all case-format invariants and builds a [`LoadedCase`].
    pub fn build(self) -> Result<LoadedCase, SdkError> {
        if self.name.trim().is_empty() {
            return Err(SdkError::InvalidCase(
                "case `name` must not be empty".to_string(),
            ));
        }
        validate_optional_label(self.project.as_deref(), "project")?;
        validate_optional_label(self.suite.as_deref(), "suite")?;
        validate_optional_label(self.layer.as_deref(), "layer")?;
        validate_tags(&self.tags)?;

        if self.steps.is_empty() {
            return Err(SdkError::InvalidCase(
                "the case has no steps; add at least one step via `CaseBuilder::step`".to_string(),
            ));
        }

        let mut observe = Vec::with_capacity(self.observe.len());
        let mut seen_obs = BTreeSet::new();
        for (name, kind, args) in self.observe {
            case::validate_observation_name(&name)
                .map_err(|msg| SdkError::InvalidCase(format!("observation `{name}`: {msg}")))?;
            if !seen_obs.insert(name.clone()) {
                return Err(SdkError::InvalidCase(format!(
                    "observation `{name}` is declared twice; keep each observation name once"
                )));
            }
            if !args.is_object() {
                return Err(SdkError::InvalidCase(format!(
                    "observation `{name}`: `{kind}` takes a JSON object of arguments, found {}",
                    case::kind_name(&args)
                )));
            }
            observe.push(Observation {
                name,
                kind,
                args,
                location: Location::UNKNOWN,
                args_location: Location::UNKNOWN,
            });
        }

        let mut steps = Vec::with_capacity(self.steps.len());
        for (index, step) in self.steps.into_iter().enumerate() {
            let label = format!("step {}", index + 1);
            steps.push(step.into_core_step(&label)?);
        }

        let mut finally = Vec::with_capacity(self.finally.len());
        for (index, step) in self.finally.into_iter().enumerate() {
            let label = format!("finally step {}", index + 1);
            finally.push(step.into_core_step(&label)?);
        }

        let path = match (self.path, self.base_dir) {
            (Some(path), _) => path,
            (None, Some(base_dir)) => base_dir.join(format!("{}.sdk.yaml", slugify(&self.name))),
            (None, None) => PathBuf::from(format!("<sdk>/{}.yaml", slugify(&self.name))),
        };

        let case = Case {
            name: self.name,
            vars: self.vars,
            project: self.project,
            suite: self.suite,
            layer: self.layer,
            tags: self.tags,
            covers: Vec::new(),
            always_run: false,
            observe,
            on_overlay: Vec::new(),
            steps,
            finally,
        };
        let yaml = render_case_yaml(&case);
        let case_sha256 = Some(crate::core::sha256::hex(yaml.as_bytes()));

        Ok(LoadedCase {
            path,
            case,
            case_sha256,
            overridden_vars: Vec::new(),
            source_yaml: Some(yaml),
            data_row: None,
        })
    }
}

/// Fluent builder for one step, its assertions, saved variables, and retry policy.
#[derive(Debug, Clone)]
pub struct StepBuilder {
    action: String,
    args: Value,
    optional: bool,
    retry: Option<RetryBuilder>,
    expect: Vec<Expectation>,
    save: Vec<SavedValue>,
}

impl StepBuilder {
    /// Creates a step for any registered `action` and JSON object `args`.
    pub fn new(action: impl Into<String>, args: Value) -> Self {
        Self {
            action: action.into(),
            args,
            optional: false,
            retry: None,
            expect: Vec::new(),
            save: Vec::new(),
        }
    }

    /// Creates a step with an empty JSON object `{}` of arguments.
    pub fn action(action: impl Into<String>) -> Self {
        Self::new(action, Value::Object(Map::new()))
    }

    /// Sets or replaces a top-level argument field when `args` is a JSON object.
    pub fn arg(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        if let Value::Object(entries) = &mut self.args {
            entries.insert(key.into(), value.into());
        }
        self
    }

    /// Marks the step optional: assertion, execution, or timeout failures skip instead of failing the case.
    pub fn optional(mut self, optional: bool) -> Self {
        self.optional = optional;
        self
    }

    /// Attaches a polling [`RetryBuilder`] for read-only steps.
    pub fn retry(mut self, retry: RetryBuilder) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Saves the value selected by `json_path` into case variable `${name}`.
    pub fn save(mut self, name: impl Into<String>, json_path: impl Into<String>) -> Self {
        self.save.push(SavedValue {
            name: name.into(),
            path: json_path.into(),
        });
        self
    }

    /// Appends a raw [`Expectation`].
    pub fn expect(mut self, expectation: Expectation) -> Self {
        self.expect.push(expectation);
        self
    }

    /// Asserts that `path` equals `expected`.
    pub fn expect_eq(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::Equals(expected.into()),
        })
    }

    /// Asserts that `path` does not equal `expected`.
    pub fn expect_ne(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::NotEquals(expected.into()),
        })
    }

    /// Asserts that the string or list at `path` contains `expected`.
    pub fn expect_contains(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::Contains(expected.into()),
        })
    }

    /// Asserts that `path` selects at least one value.
    pub fn expect_exists(self, path: impl Into<String>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::Exists(true),
        })
    }

    /// Asserts that `path` selects no value.
    pub fn expect_missing(self, path: impl Into<String>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::Exists(false),
        })
    }

    /// Asserts that the number at `path` is strictly greater than `expected`.
    pub fn expect_gt(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::GreaterThan(expected.into()),
        })
    }

    /// Asserts that the number at `path` is greater than or equal to `expected`.
    pub fn expect_gte(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::GreaterThanOrEqual(expected.into()),
        })
    }

    /// Asserts that the number at `path` is strictly less than `expected`.
    pub fn expect_lt(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::LessThan(expected.into()),
        })
    }

    /// Asserts that the number at `path` is less than or equal to `expected`.
    pub fn expect_lte(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::LessThanOrEqual(expected.into()),
        })
    }

    /// Asserts that the string, list, or object at `path` has length `len`.
    pub fn expect_len(self, path: impl Into<String>, len: usize) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::Length(len),
        })
    }

    /// Asserts that the object at `path` recursively contains every field in `subset`.
    pub fn expect_matches(self, path: impl Into<String>, subset: Value) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::Matches(subset),
        })
    }

    /// Asserts that at least one object in the list at `path` matches `subset`.
    pub fn expect_any_matches(self, path: impl Into<String>, subset: Value) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::AnyMatches(subset),
        })
    }

    /// Asserts that every object in the non-empty list at `path` matches `subset`.
    pub fn expect_all_match(self, path: impl Into<String>, subset: Value) -> Self {
        self.expect(Expectation {
            path: path.into(),
            matcher: Matcher::AllMatch(subset),
        })
    }

    /// Convenience constructor for an `http.request` GET step.
    #[cfg(feature = "http")]
    pub fn http_get(url: impl Into<String>) -> Self {
        HttpStep::get(url).into_step()
    }

    /// Convenience constructor for an `http.request` POST step.
    #[cfg(feature = "http")]
    pub fn http_post(url: impl Into<String>) -> Self {
        HttpStep::post(url).into_step()
    }

    /// Convenience constructor for an `http.request` step with a custom method.
    #[cfg(feature = "http")]
    pub fn http_request(method: impl Into<String>, url: impl Into<String>) -> Self {
        HttpStep::request(method, url).into_step()
    }

    /// Convenience constructor for a `cli.run` step.
    #[cfg(feature = "cli")]
    pub fn cli<I, S>(command: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        CliStep::new(command).args(args).into_step()
    }

    /// Convenience constructor for a read-only `db.query` step.
    #[cfg(feature = "db")]
    pub fn db_query(url: impl Into<String>, sql: impl Into<String>) -> Self {
        DbQueryStep::new(url, sql).into_step()
    }

    /// Convenience constructor for a read-only `redis.command` step.
    #[cfg(feature = "redis")]
    pub fn redis<I, S>(url: impl Into<String>, command: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        RedisStep::new(url, command).args(args).into_step()
    }

    /// Convenience constructor for a `proc.send` step.
    #[cfg(feature = "proc")]
    pub fn proc_send(name: impl Into<String>, input: impl Into<String>) -> Self {
        Self::new(
            "proc.send",
            json!({ "name": name.into(), "input": input.into() }),
        )
    }

    /// Convenience constructor for a `proc.wait_output` step.
    #[cfg(feature = "proc")]
    pub fn proc_wait_output(name: impl Into<String>, pattern: impl Into<String>) -> Self {
        Self::new(
            "proc.wait_output",
            json!({ "name": name.into(), "pattern": pattern.into() }),
        )
    }

    /// Convenience constructor for a `proc.stop` step.
    #[cfg(feature = "proc")]
    pub fn proc_stop(name: impl Into<String>) -> Self {
        Self::new("proc.stop", json!({ "name": name.into() }))
    }

    /// Convenience constructor for `browser.open`.
    #[cfg(feature = "browser")]
    pub fn browser_open(url: impl Into<String>) -> Self {
        BrowserOpenStep::new(url).into_step()
    }

    /// Convenience constructor for `browser.click` by CSS selector.
    #[cfg(feature = "browser")]
    pub fn browser_click_css(css: impl Into<String>) -> Self {
        Self::new("browser.click", json!({ "css": css.into() }))
    }

    /// Convenience constructor for `browser.click` by visible text.
    #[cfg(feature = "browser")]
    pub fn browser_click_text(text: impl Into<String>) -> Self {
        Self::new("browser.click", json!({ "text": text.into() }))
    }

    /// Convenience constructor for `browser.click` by `data-testid` value.
    #[cfg(feature = "browser")]
    pub fn browser_click_testid(testid: impl Into<String>) -> Self {
        Self::new("browser.click", json!({ "testid": testid.into() }))
    }

    /// Convenience constructor for `browser.click` by accessibility role and name.
    #[cfg(feature = "browser")]
    pub fn browser_click_role(role: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(
            "browser.click",
            json!({ "role": role.into(), "name": name.into() }),
        )
    }

    /// Convenience constructor for `browser.type` by CSS selector.
    #[cfg(feature = "browser")]
    pub fn browser_type_css(css: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(
            "browser.type",
            json!({ "css": css.into(), "text": text.into() }),
        )
    }

    /// Convenience constructor for `browser.type` by `data-testid` value.
    #[cfg(feature = "browser")]
    pub fn browser_type_testid(testid: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(
            "browser.type",
            json!({ "testid": testid.into(), "text": text.into() }),
        )
    }

    /// Convenience constructor for `browser.press`.
    #[cfg(feature = "browser")]
    pub fn browser_press(key: impl Into<String>) -> Self {
        Self::new("browser.press", json!({ "key": key.into() }))
    }

    /// Convenience constructor for `browser.wait` by CSS selector.
    #[cfg(feature = "browser")]
    pub fn browser_wait_css(css: impl Into<String>) -> Self {
        Self::new("browser.wait", json!({ "css": css.into() }))
    }

    /// Convenience constructor for `browser.wait` by visible text.
    #[cfg(feature = "browser")]
    pub fn browser_wait_text(text: impl Into<String>) -> Self {
        Self::new("browser.wait", json!({ "text": text.into() }))
    }

    /// Convenience constructor for `browser.wait` by URL substring.
    #[cfg(feature = "browser")]
    pub fn browser_wait_url(url_contains: impl Into<String>) -> Self {
        Self::new(
            "browser.wait",
            json!({ "url_contains": url_contains.into() }),
        )
    }

    /// Convenience constructor for `browser.read` by CSS selector.
    #[cfg(feature = "browser")]
    pub fn browser_read_css(css: impl Into<String>) -> Self {
        Self::new("browser.read", json!({ "css": css.into() }))
    }

    /// Convenience constructor for `browser.read` by `data-testid` value.
    #[cfg(feature = "browser")]
    pub fn browser_read_testid(testid: impl Into<String>) -> Self {
        Self::new("browser.read", json!({ "testid": testid.into() }))
    }

    /// Convenience constructor for `browser.screenshot`.
    #[cfg(feature = "browser")]
    pub fn browser_screenshot(path: impl Into<String>) -> Self {
        Self::new("browser.screenshot", json!({ "path": path.into() }))
    }

    /// Convenience constructor for `android.launch`.
    #[cfg(feature = "android")]
    pub fn android_launch(package: impl Into<String>) -> Self {
        Self::new("android.launch", json!({ "package": package.into() }))
    }

    /// Convenience constructor for `android.tap`.
    #[cfg(feature = "android")]
    pub fn android_tap(x: u32, y: u32) -> Self {
        Self::new("android.tap", json!({ "x": x, "y": y }))
    }

    /// Convenience constructor for `android.tap_on` by visible text.
    #[cfg(feature = "android")]
    pub fn android_tap_text(text: impl Into<String>) -> Self {
        Self::new("android.tap_on", json!({ "text": text.into() }))
    }

    /// Convenience constructor for `android.input_text`.
    #[cfg(feature = "android")]
    pub fn android_input_text(text: impl Into<String>) -> Self {
        Self::new("android.input_text", json!({ "text": text.into() }))
    }

    /// Convenience constructor for `android.press`.
    #[cfg(feature = "android")]
    pub fn android_press(key: impl Into<String>) -> Self {
        Self::new("android.press", json!({ "key": key.into() }))
    }

    /// Convenience constructor for `android.screenshot`.
    #[cfg(feature = "android")]
    pub fn android_screenshot(path: impl Into<String>) -> Self {
        Self::new("android.screenshot", json!({ "path": path.into() }))
    }

    /// Convenience constructor for `android.stop`.
    #[cfg(feature = "android")]
    pub fn android_stop(package: impl Into<String>) -> Self {
        Self::new("android.stop", json!({ "package": package.into() }))
    }

    /// Convenience constructor for `desktop.launch`.
    #[cfg(feature = "desktop")]
    pub fn desktop_launch(command: impl Into<String>) -> Self {
        Self::new("desktop.launch", json!({ "command": command.into() }))
    }

    /// Convenience constructor for `desktop.attach` by executable name.
    #[cfg(feature = "desktop")]
    pub fn desktop_attach_executable(executable: impl Into<String>) -> Self {
        Self::new("desktop.attach", json!({ "executable": executable.into() }))
    }

    /// Convenience constructor for `desktop.attach` by window title substring.
    #[cfg(feature = "desktop")]
    pub fn desktop_attach_title(title_contains: impl Into<String>) -> Self {
        Self::new(
            "desktop.attach",
            json!({ "title_contains": title_contains.into() }),
        )
    }

    /// Convenience constructor for `desktop.click` by accessibility name.
    #[cfg(feature = "desktop")]
    pub fn desktop_click_name(name: impl Into<String>) -> Self {
        Self::new("desktop.click", json!({ "name": name.into() }))
    }

    /// Convenience constructor for `desktop.type` targeting a control by accessibility name.
    #[cfg(feature = "desktop")]
    pub fn desktop_type_name(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(
            "desktop.type",
            json!({ "name": name.into(), "text": text.into() }),
        )
    }

    /// Convenience constructor for `desktop.press`.
    #[cfg(feature = "desktop")]
    pub fn desktop_press(key: impl Into<String>) -> Self {
        Self::new("desktop.press", json!({ "key": key.into() }))
    }

    /// Convenience constructor for `desktop.wait` by accessibility name.
    #[cfg(feature = "desktop")]
    pub fn desktop_wait_name(name: impl Into<String>) -> Self {
        Self::new("desktop.wait", json!({ "name": name.into() }))
    }

    /// Convenience constructor for `desktop.read` by accessibility name.
    #[cfg(feature = "desktop")]
    pub fn desktop_read_name(name: impl Into<String>) -> Self {
        Self::new("desktop.read", json!({ "name": name.into() }))
    }

    /// Convenience constructor for `desktop.screenshot`.
    #[cfg(feature = "desktop")]
    pub fn desktop_screenshot(path: impl Into<String>) -> Self {
        Self::new("desktop.screenshot", json!({ "path": path.into() }))
    }

    fn into_core_step(self, label: &str) -> Result<Step, SdkError> {
        if self.action.trim().is_empty() {
            return Err(SdkError::InvalidCase(format!(
                "{label}: step action name must not be empty"
            )));
        }
        if !self.args.is_object() {
            return Err(SdkError::InvalidCase(format!(
                "{label}: `{}` takes a JSON object of arguments, found {}",
                self.action,
                case::kind_name(&self.args)
            )));
        }
        if self.optional && !self.save.is_empty() {
            return Err(SdkError::InvalidCase(format!(
                "{label}: a step with `optional: true` cannot `save` variables; remove `optional` or `save`"
            )));
        }
        for (index, expectation) in self.expect.iter().enumerate() {
            validate_expectation(label, "`expect`", index + 1, expectation)?;
        }
        let mut saved_names = BTreeSet::new();
        for saved in &self.save {
            if saved.name.trim().is_empty() {
                return Err(SdkError::InvalidCase(format!(
                    "{label}: `save` variable name must not be empty"
                )));
            }
            if !saved_names.insert(saved.name.as_str()) {
                return Err(SdkError::InvalidCase(format!(
                    "{label}: `save` defines `{}` twice; keep each variable name once",
                    saved.name
                )));
            }
            case::validate_path(&saved.path).map_err(|message| {
                SdkError::InvalidCase(format!(
                    "{label}: the `save` path for `{}` is invalid: {message}",
                    saved.name
                ))
            })?;
        }
        let retry = match self.retry {
            Some(retry) => Some(retry.into_core_policy(label)?),
            None => None,
        };
        Ok(Step {
            action: self.action,
            args: self.args,
            optional: self.optional,
            retry,
            expect: self.expect,
            save: self.save,
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        })
    }

    fn into_session_envelope(self) -> Result<Value, SdkError> {
        let step = self.into_core_step("step 1")?;
        let mut map = Map::new();
        map.insert("use".to_string(), Value::String(step.action));
        map.insert("with".to_string(), step.args);
        if step.optional {
            map.insert("optional".to_string(), Value::Bool(true));
        }
        if let Some(retry) = step.retry {
            let until: Vec<Value> = retry.until.iter().map(expectation_to_json).collect();
            map.insert(
                "retry".to_string(),
                json!({
                    "until": until,
                    "timeout_ms": retry.timeout_ms,
                    "interval_ms": retry.interval_ms,
                }),
            );
        }
        if !step.expect.is_empty() {
            map.insert(
                "expect".to_string(),
                Value::Array(step.expect.iter().map(expectation_to_json).collect()),
            );
        }
        if !step.save.is_empty() {
            let mut save = Map::new();
            for item in step.save {
                save.insert(item.name, Value::String(item.path));
            }
            map.insert("save".to_string(), Value::Object(save));
        }
        Ok(Value::Object(map))
    }
}

/// Fluent builder for a read-only step's `retry` polling policy.
#[derive(Debug, Clone)]
pub struct RetryBuilder {
    until: Vec<Expectation>,
    timeout_ms: u64,
    interval_ms: u64,
}

impl RetryBuilder {
    /// Creates a retry policy with total time budget `timeout_ms` and the default poll interval.
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            until: Vec::new(),
            timeout_ms,
            interval_ms: DEFAULT_RETRY_INTERVAL_MS,
        }
    }

    /// Sets the wait between failed polling attempts, in milliseconds.
    pub fn interval_ms(mut self, interval_ms: u64) -> Self {
        self.interval_ms = interval_ms;
        self
    }

    /// Adds a raw [`Expectation`] that must hold before polling finishes.
    pub fn until(mut self, expectation: Expectation) -> Self {
        self.until.push(expectation);
        self
    }

    /// Polls until `path` equals `expected`.
    pub fn until_eq(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::Equals(expected.into()),
        })
    }

    /// Polls until `path` does not equal `expected`.
    pub fn until_ne(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::NotEquals(expected.into()),
        })
    }

    /// Polls until the string or list at `path` contains `expected`.
    pub fn until_contains(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::Contains(expected.into()),
        })
    }

    /// Polls until `path` selects at least one value.
    pub fn until_exists(self, path: impl Into<String>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::Exists(true),
        })
    }

    /// Polls until `path` selects no value.
    pub fn until_missing(self, path: impl Into<String>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::Exists(false),
        })
    }

    /// Polls until the number at `path` is strictly greater than `expected`.
    pub fn until_gt(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::GreaterThan(expected.into()),
        })
    }

    /// Polls until the number at `path` is greater than or equal to `expected`.
    pub fn until_gte(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::GreaterThanOrEqual(expected.into()),
        })
    }

    /// Polls until the number at `path` is strictly less than `expected`.
    pub fn until_lt(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::LessThan(expected.into()),
        })
    }

    /// Polls until the number at `path` is less than or equal to `expected`.
    pub fn until_lte(self, path: impl Into<String>, expected: impl Into<Value>) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::LessThanOrEqual(expected.into()),
        })
    }

    /// Polls until the string, list, or object at `path` has length `len`.
    pub fn until_len(self, path: impl Into<String>, len: usize) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::Length(len),
        })
    }

    /// Polls until the object at `path` recursively matches `subset`.
    pub fn until_matches(self, path: impl Into<String>, subset: Value) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::Matches(subset),
        })
    }

    /// Polls until at least one object in the list at `path` matches `subset`.
    pub fn until_any_matches(self, path: impl Into<String>, subset: Value) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::AnyMatches(subset),
        })
    }

    /// Polls until every object in the non-empty list at `path` matches `subset`.
    pub fn until_all_match(self, path: impl Into<String>, subset: Value) -> Self {
        self.until(Expectation {
            path: path.into(),
            matcher: Matcher::AllMatch(subset),
        })
    }

    fn into_core_policy(self, label: &str) -> Result<RetryPolicy, SdkError> {
        if self.until.is_empty() {
            return Err(SdkError::InvalidCase(format!(
                "{label}: `retry.until` requires at least one expectation"
            )));
        }
        if self.timeout_ms == 0 {
            return Err(SdkError::InvalidCase(format!(
                "{label}: `retry.timeout_ms` must be at least 1"
            )));
        }
        if self.interval_ms == 0 {
            return Err(SdkError::InvalidCase(format!(
                "{label}: `retry.interval_ms` must be at least 1"
            )));
        }
        for (index, expectation) in self.until.iter().enumerate() {
            validate_expectation(label, "`retry.until`", index + 1, expectation)?;
        }
        Ok(RetryPolicy {
            until: self.until,
            timeout_ms: self.timeout_ms,
            interval_ms: self.interval_ms,
        })
    }
}

/// Typed builder for an `http.request` step.
#[cfg(feature = "http")]
#[derive(Debug, Clone)]
pub struct HttpStep {
    method: String,
    url: String,
    headers: BTreeMap<String, String>,
    query: BTreeMap<String, String>,
    json_body: Option<Value>,
    raw_body: Option<String>,
    timeout_ms: Option<u64>,
}

#[cfg(feature = "http")]
impl HttpStep {
    /// Starts an HTTP request with an explicit method and URL.
    pub fn request(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: BTreeMap::new(),
            query: BTreeMap::new(),
            json_body: None,
            raw_body: None,
            timeout_ms: None,
        }
    }

    /// Starts a `GET` request.
    pub fn get(url: impl Into<String>) -> Self {
        Self::request("GET", url)
    }

    /// Starts a `POST` request.
    pub fn post(url: impl Into<String>) -> Self {
        Self::request("POST", url)
    }

    /// Starts a `PUT` request.
    pub fn put(url: impl Into<String>) -> Self {
        Self::request("PUT", url)
    }

    /// Starts a `PATCH` request.
    pub fn patch(url: impl Into<String>) -> Self {
        Self::request("PATCH", url)
    }

    /// Starts a `DELETE` request.
    pub fn delete(url: impl Into<String>) -> Self {
        Self::request("DELETE", url)
    }

    /// Adds a request header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Adds a URL query parameter.
    pub fn query(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.insert(name.into(), value.into());
        self
    }

    /// Sets a JSON request body (clears any raw text body).
    pub fn json(mut self, body: Value) -> Self {
        self.json_body = Some(body);
        self.raw_body = None;
        self
    }

    /// Sets a raw text request body (clears any JSON body).
    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.raw_body = Some(body.into());
        self.json_body = None;
        self
    }

    /// Sets the request timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Converts into a [`StepBuilder`] so assertions, saves, and retries can be chained.
    pub fn into_step(self) -> StepBuilder {
        self.into()
    }
}

#[cfg(feature = "http")]
impl From<HttpStep> for StepBuilder {
    fn from(step: HttpStep) -> Self {
        let mut args = Map::new();
        args.insert("method".to_string(), Value::String(step.method));
        args.insert("url".to_string(), Value::String(step.url));
        if !step.headers.is_empty() {
            let headers = step
                .headers
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            args.insert("headers".to_string(), Value::Object(headers));
        }
        if !step.query.is_empty() {
            let query = step
                .query
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            args.insert("query".to_string(), Value::Object(query));
        }
        if let Some(body) = step.json_body {
            args.insert("json".to_string(), body);
        }
        if let Some(body) = step.raw_body {
            args.insert("body".to_string(), Value::String(body));
        }
        if let Some(timeout_ms) = step.timeout_ms {
            args.insert("timeout_ms".to_string(), Value::from(timeout_ms));
        }
        StepBuilder::new("http.request", Value::Object(args))
    }
}

/// Typed builder for a `cli.run` step.
#[cfg(feature = "cli")]
#[derive(Debug, Clone)]
pub struct CliStep {
    command: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    stdin: Option<String>,
    timeout_ms: Option<u64>,
}

#[cfg(feature = "cli")]
impl CliStep {
    /// Starts a `cli.run` step executing `command` without a shell.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            stdin: None,
            timeout_ms: None,
        }
    }

    /// Appends one command-line argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends multiple command-line arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets the process working directory.
    pub fn cwd(mut self, cwd: impl AsRef<Path>) -> Self {
        self.cwd = Some(cwd.as_ref().to_path_buf());
        self
    }

    /// Sets one environment variable on the spawned process.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Sets UTF-8 text piped to standard input.
    pub fn stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    /// Sets the execution timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Converts into a [`StepBuilder`] so assertions and saves can be chained.
    pub fn into_step(self) -> StepBuilder {
        self.into()
    }
}

#[cfg(feature = "cli")]
impl From<CliStep> for StepBuilder {
    fn from(step: CliStep) -> Self {
        let mut args = Map::new();
        args.insert("command".to_string(), Value::String(step.command));
        if !step.args.is_empty() {
            args.insert(
                "args".to_string(),
                Value::Array(step.args.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(cwd) = step.cwd {
            args.insert("cwd".to_string(), Value::String(paths::display(&cwd)));
        }
        if !step.env.is_empty() {
            let env = step
                .env
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            args.insert("env".to_string(), Value::Object(env));
        }
        if let Some(stdin) = step.stdin {
            args.insert("stdin".to_string(), Value::String(stdin));
        }
        if let Some(timeout_ms) = step.timeout_ms {
            args.insert("timeout_ms".to_string(), Value::from(timeout_ms));
        }
        StepBuilder::new("cli.run", Value::Object(args))
    }
}

/// Typed builder for a read-only `db.query` step (SQLite, PostgreSQL, or opt-in MySQL).
#[cfg(feature = "db")]
#[derive(Debug, Clone)]
pub struct DbQueryStep {
    url: String,
    sql: String,
    params: Vec<Value>,
    max_rows: Option<u64>,
    timeout_ms: Option<u64>,
}

#[cfg(feature = "db")]
impl DbQueryStep {
    /// Starts a read-only SQL query step against `url`.
    pub fn new(url: impl Into<String>, sql: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            sql: sql.into(),
            params: Vec::new(),
            max_rows: None,
            timeout_ms: None,
        }
    }

    /// Appends one positional SQL bind parameter (string, number, bool, or null).
    pub fn param(mut self, value: impl Into<Value>) -> Self {
        self.params.push(value.into());
        self
    }

    /// Appends multiple positional SQL bind parameters.
    pub fn params<I, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = V>,
        V: Into<Value>,
    {
        self.params.extend(values.into_iter().map(Into::into));
        self
    }

    /// Caps the number of returned rows.
    pub fn max_rows(mut self, max_rows: u64) -> Self {
        self.max_rows = Some(max_rows);
        self
    }

    /// Sets the query timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Converts into a [`StepBuilder`] so assertions, saves, and retries can be chained.
    pub fn into_step(self) -> StepBuilder {
        self.into()
    }
}

#[cfg(feature = "db")]
impl From<DbQueryStep> for StepBuilder {
    fn from(step: DbQueryStep) -> Self {
        let mut args = Map::new();
        args.insert("url".to_string(), Value::String(step.url));
        args.insert("sql".to_string(), Value::String(step.sql));
        if !step.params.is_empty() {
            args.insert("params".to_string(), Value::Array(step.params));
        }
        if let Some(max_rows) = step.max_rows {
            args.insert("max_rows".to_string(), Value::from(max_rows));
        }
        if let Some(timeout_ms) = step.timeout_ms {
            args.insert("timeout_ms".to_string(), Value::from(timeout_ms));
        }
        StepBuilder::new("db.query", Value::Object(args))
    }
}

/// Typed builder for a read-only `redis.command` step.
#[cfg(feature = "redis")]
#[derive(Debug, Clone)]
pub struct RedisStep {
    url: String,
    command: String,
    args: Vec<String>,
    timeout_ms: Option<u64>,
}

#[cfg(feature = "redis")]
impl RedisStep {
    /// Starts an allowlisted read-only Redis or Valkey command against `url`.
    pub fn new(url: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            command: command.into(),
            args: Vec::new(),
            timeout_ms: None,
        }
    }

    /// Appends one command argument (such as a key name or field).
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends multiple command arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets the connection and command timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Converts into a [`StepBuilder`] so assertions, saves, and retries can be chained.
    pub fn into_step(self) -> StepBuilder {
        self.into()
    }
}

#[cfg(feature = "redis")]
impl From<RedisStep> for StepBuilder {
    fn from(step: RedisStep) -> Self {
        let mut args = Map::new();
        args.insert("url".to_string(), Value::String(step.url));
        args.insert("command".to_string(), Value::String(step.command));
        if !step.args.is_empty() {
            args.insert(
                "args".to_string(),
                Value::Array(step.args.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(timeout_ms) = step.timeout_ms {
            args.insert("timeout_ms".to_string(), Value::from(timeout_ms));
        }
        StepBuilder::new("redis.command", Value::Object(args))
    }
}

/// Typed builder for a long-lived `proc.start` step.
#[cfg(feature = "proc")]
#[derive(Debug, Clone)]
pub struct ProcStartStep {
    name: Option<String>,
    command: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    ready_pattern: Option<String>,
    ready_timeout_ms: Option<u64>,
}

#[cfg(feature = "proc")]
impl ProcStartStep {
    /// Starts a long-lived background process without a shell.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            name: None,
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            ready_pattern: None,
            ready_timeout_ms: None,
        }
    }

    /// Sets the logical process name referenced by `proc.send` / `proc.stop`.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Appends one command-line argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends multiple command-line arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets the process working directory.
    pub fn cwd(mut self, cwd: impl AsRef<Path>) -> Self {
        self.cwd = Some(cwd.as_ref().to_path_buf());
        self
    }

    /// Sets one environment variable on the spawned process.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Waits for `pattern` in stdout or stderr before continuing.
    pub fn ready_pattern(mut self, pattern: impl Into<String>) -> Self {
        self.ready_pattern = Some(pattern.into());
        self
    }

    /// Sets the readiness timeout in milliseconds.
    pub fn ready_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.ready_timeout_ms = Some(timeout_ms);
        self
    }

    /// Converts into a [`StepBuilder`] so assertions and saves can be chained.
    pub fn into_step(self) -> StepBuilder {
        self.into()
    }
}

#[cfg(feature = "proc")]
impl From<ProcStartStep> for StepBuilder {
    fn from(step: ProcStartStep) -> Self {
        let mut args = Map::new();
        if let Some(name) = step.name {
            args.insert("name".to_string(), Value::String(name));
        }
        args.insert("command".to_string(), Value::String(step.command));
        if !step.args.is_empty() {
            args.insert(
                "args".to_string(),
                Value::Array(step.args.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(cwd) = step.cwd {
            args.insert("cwd".to_string(), Value::String(paths::display(&cwd)));
        }
        if !step.env.is_empty() {
            let env = step
                .env
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            args.insert("env".to_string(), Value::Object(env));
        }
        if let Some(pattern) = step.ready_pattern {
            args.insert("ready_pattern".to_string(), Value::String(pattern));
        }
        if let Some(timeout_ms) = step.ready_timeout_ms {
            args.insert("ready_timeout_ms".to_string(), Value::from(timeout_ms));
        }
        StepBuilder::new("proc.start", Value::Object(args))
    }
}

/// Typed builder for a `browser.open` step.
#[cfg(feature = "browser")]
#[derive(Debug, Clone)]
pub struct BrowserOpenStep {
    url: String,
    headless: Option<bool>,
    width: Option<u32>,
    height: Option<u32>,
    connect: Option<String>,
    allowed_origins: Option<Vec<String>>,
    profile: Option<String>,
    storage_state: Option<String>,
    timeout_ms: Option<u64>,
}

#[cfg(feature = "browser")]
impl BrowserOpenStep {
    /// Starts a `browser.open` step targeting `url`.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headless: None,
            width: None,
            height: None,
            connect: None,
            allowed_origins: None,
            profile: None,
            storage_state: None,
            timeout_ms: None,
        }
    }

    /// Runs Chrome headless (`true`) or with a visible window (`false`).
    pub fn headless(mut self, headless: bool) -> Self {
        self.headless = Some(headless);
        self
    }

    /// Sets the browser viewport dimensions in pixels.
    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.width = Some(width);
        self.height = Some(height);
        self
    }

    /// Connects to an existing loopback Chrome DevTools endpoint (or `"auto"`).
    pub fn connect(mut self, endpoint: impl Into<String>) -> Self {
        self.connect = Some(endpoint.into());
        self
    }

    /// Restricts navigation and redirects to the listed origins.
    pub fn allowed_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_origins = Some(origins.into_iter().map(Into::into).collect());
        self
    }

    /// Uses a persistent named browser profile under `.da/profiles/<name>`.
    pub fn profile(mut self, name: impl Into<String>) -> Self {
        self.profile = Some(name.into());
        self
    }

    /// Loads saved cookies and `localStorage` from a `browser.save_state` JSON file.
    pub fn storage_state(mut self, path: impl Into<String>) -> Self {
        self.storage_state = Some(path.into());
        self
    }

    /// Sets the navigation timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Converts into a [`StepBuilder`] so assertions and saves can be chained.
    pub fn into_step(self) -> StepBuilder {
        self.into()
    }
}

#[cfg(feature = "browser")]
impl From<BrowserOpenStep> for StepBuilder {
    fn from(step: BrowserOpenStep) -> Self {
        let mut args = Map::new();
        args.insert("url".to_string(), Value::String(step.url));
        if let Some(headless) = step.headless {
            args.insert("headless".to_string(), Value::Bool(headless));
        }
        if let Some(width) = step.width {
            args.insert("width".to_string(), Value::from(width));
        }
        if let Some(height) = step.height {
            args.insert("height".to_string(), Value::from(height));
        }
        if let Some(connect) = step.connect {
            args.insert("connect".to_string(), Value::String(connect));
        }
        if let Some(origins) = step.allowed_origins {
            args.insert(
                "allowed_origins".to_string(),
                Value::Array(origins.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(profile) = step.profile {
            args.insert("profile".to_string(), Value::String(profile));
        }
        if let Some(state) = step.storage_state {
            args.insert("storage_state".to_string(), Value::String(state));
        }
        if let Some(timeout_ms) = step.timeout_ms {
            args.insert("timeout_ms".to_string(), Value::from(timeout_ms));
        }
        StepBuilder::new("browser.open", Value::Object(args))
    }
}

/// Builder and manager for persistent interactive sessions (`da session`).
pub struct SessionClient<'a> {
    registry: &'a Registry,
    sessions_dir: PathBuf,
    base_dir: Option<PathBuf>,
    idle_timeout_ms: u64,
    observe: Vec<StoredObservation>,
    model_hook: Option<ModelHookSpec>,
    model: Option<BuiltinModelSpec>,
    plugins: Vec<String>,
    preview_frames: bool,
}

impl<'a> SessionClient<'a> {
    fn new(registry: &'a Registry, sessions_dir: PathBuf) -> Self {
        Self {
            registry,
            sessions_dir,
            base_dir: None,
            idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        }
    }

    /// Sets the base directory used to resolve relative paths during session steps.
    pub fn base_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.base_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Sets the session idle timeout in milliseconds.
    pub fn idle_timeout_ms(mut self, ms: u64) -> Self {
        self.idle_timeout_ms = ms;
        self
    }

    /// Registers an observer attached to every step in the started session.
    pub fn observe(
        mut self,
        name: impl Into<String>,
        kind: impl Into<String>,
        raw_args: Value,
    ) -> Self {
        self.observe.push(StoredObservation {
            name: name.into(),
            kind: kind.into(),
            raw_args,
        });
        self
    }

    /// Configures a built-in AI model backend for exploration and `ai-heal`.
    pub fn model(mut self, spec: BuiltinModelSpec) -> Self {
        self.model = Some(spec);
        self
    }

    /// Configures an external JSON-RPC model hook for exploration and `ai-heal`.
    pub fn model_hook(mut self, spec: ModelHookSpec) -> Self {
        self.model_hook = Some(spec);
        self
    }

    /// Records a plugin executable path to persist with the session.
    pub fn plugin(mut self, path: impl AsRef<Path>) -> Self {
        self.plugins.push(paths::display(path.as_ref()));
        self
    }

    /// Enables writing redacted `preview.png` frames after UI steps.
    pub fn preview_frames(mut self, enabled: bool) -> Self {
        self.preview_frames = enabled;
        self
    }

    /// Starts a new persistent session and returns a [`LiveSession`] handle.
    ///
    /// By default the returned [`LiveSession`] calls `SessionRequest::Stop` on
    /// drop so browser, desktop, or device leases are released even when a test
    /// returns early via `?` or panics.
    pub fn start(self) -> Result<LiveSession<'a>, SdkError> {
        let response = session::handle(
            SessionRequest::Start {
                sessions_dir: self.sessions_dir.clone(),
                idle_timeout_ms: self.idle_timeout_ms,
                observe: self.observe,
                model_hook: self.model_hook,
                model: self.model,
                plugins: self.plugins,
                preview_frames: self.preview_frames,
            },
            self.registry,
        );
        let response = check_session_response(response)?;
        let Some(id) = response
            .payload
            .get("session_id")
            .and_then(Value::as_str)
            .map(ToString::to_string)
        else {
            return Err(SdkError::Session {
                exit_code: ExitCode::Environment,
                kind: "protocol".to_string(),
                message: "session start response did not contain `session_id`".to_string(),
                payload: response.payload,
            });
        };
        let base_directory = self.base_dir.unwrap_or_else(default_base_dir);
        Ok(LiveSession {
            registry: self.registry,
            sessions_dir: self.sessions_dir,
            id,
            base_directory,
            auto_stop: true,
            stopped: false,
        })
    }

    /// Attaches to an existing session id without starting a new one.
    ///
    /// Attached sessions default to `auto_stop = false` so dropping the handle
    /// does not stop a session owned by another caller.
    pub fn attach(self, id: impl Into<String>) -> LiveSession<'a> {
        let base_directory = self.base_dir.unwrap_or_else(default_base_dir);
        LiveSession {
            registry: self.registry,
            sessions_dir: self.sessions_dir,
            id: id.into(),
            base_directory,
            auto_stop: false,
            stopped: false,
        }
    }

    /// Lists active sessions under `sessions_dir`.
    pub fn list(&self) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::List {
                sessions_dir: self.sessions_dir.clone(),
                idle_override_ms: None,
            },
            self.registry,
        ))
    }
}

/// Output of one step executed inside a [`LiveSession`].
#[derive(Debug, Clone)]
pub struct SessionStepOutput {
    /// Full response returned by [`crate::session::handle`].
    pub response: SessionResponse,
}

impl SessionStepOutput {
    /// Returns the JSON payload of the executed step (`payload["step"]`).
    pub fn step(&self) -> &Value {
        self.response.payload.get("step").unwrap_or(&Value::Null)
    }

    /// Returns the step's JSON result (`payload["step"]["result"]`), if present.
    pub fn result(&self) -> Option<&Value> {
        self.step().get("result")
    }

    /// Looks up a variable saved by `save:` during this step.
    pub fn saved(&self, name: &str) -> Option<&str> {
        self.step()
            .get("saved")
            .and_then(|saved| saved.get(name))
            .and_then(Value::as_str)
    }

    /// Returns the post-step interactive snapshot, if a UI driver produced one.
    pub fn snapshot(&self) -> Option<&Value> {
        self.response.payload.get("snapshot")
    }
}

/// Exported deterministic YAML case produced by [`LiveSession::export`].
#[derive(Debug, Clone)]
pub struct SessionExport {
    /// Case name written into the YAML document.
    pub case_name: String,
    /// Complete deterministic YAML case text.
    pub yaml: String,
    /// Number of steps exported into the YAML case.
    pub exported_steps: usize,
    /// Full JSON payload returned by `SessionRequest::Export`.
    pub payload: Value,
}

/// Active handle to a persistent `da session` instance.
pub struct LiveSession<'a> {
    registry: &'a Registry,
    sessions_dir: PathBuf,
    id: String,
    base_directory: PathBuf,
    auto_stop: bool,
    stopped: bool,
}

impl<'a> LiveSession<'a> {
    /// Returns the session identifier.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the root directory storing session state.
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Returns the directory for this specific session (`<sessions_dir>/<id>`).
    pub fn session_dir(&self) -> PathBuf {
        self.sessions_dir.join(&self.id)
    }

    /// Controls whether dropping this handle automatically stops the session.
    pub fn auto_stop(mut self, enabled: bool) -> Self {
        self.auto_stop = enabled;
        self
    }

    /// Updates the base directory used to resolve relative paths in subsequent steps.
    pub fn set_base_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.base_directory = dir.as_ref().to_path_buf();
        self
    }

    /// Executes one fluently built step inside this live session.
    pub fn step(&self, step: impl Into<StepBuilder>) -> Result<SessionStepOutput, SdkError> {
        let envelope = step.into().into_session_envelope()?;
        let text = serde_json::to_string(&envelope).map_err(|error| {
            SdkError::InvalidCase(format!("could not serialize step envelope: {error}"))
        })?;
        let response = self.step_raw(text)?;
        Ok(SessionStepOutput { response })
    }

    /// Executes one raw YAML or JSON step string inside this live session.
    pub fn step_raw(&self, step_text: impl Into<String>) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Step {
                sessions_dir: self.sessions_dir.clone(),
                id: self.id.clone(),
                base_directory: self.base_directory.clone(),
                step: StepInput::Text(step_text.into()),
            },
            self.registry,
        ))
    }

    /// Captures the current interactive snapshot of the active UI session.
    pub fn snapshot(&self) -> Result<SessionResponse, SdkError> {
        self.snapshot_with(None, None, None)
    }

    /// Captures an interactive snapshot with optional `scope_ref`, `max_depth`, and `max_nodes`.
    pub fn snapshot_with(
        &self,
        scope_ref: Option<String>,
        max_depth: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Snapshot {
                sessions_dir: self.sessions_dir.clone(),
                id: self.id.clone(),
                scope_ref,
                max_depth,
                max_nodes,
            },
            self.registry,
        ))
    }

    /// Starts building a parameterized YAML replay inside this live session.
    pub fn replay(&self, case_path: impl AsRef<Path>) -> ReplayBuilder<'_, 'a> {
        ReplayBuilder {
            session: self,
            case_path: case_path.as_ref().to_path_buf(),
            vars: Vec::new(),
            vars_files: Vec::new(),
            from_step: None,
            until_step: None,
            on_failure: ReplayOnFailure::Stop,
            heal_max_steps: DEFAULT_REPLAY_HEAL_MAX_STEPS,
            screenshot: false,
            som: false,
            coord_mode: None,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        }
    }

    /// Starts building an autonomous bounded `act` request inside this live session.
    pub fn act(&self, goal: impl Into<String>) -> ActBuilder<'_, 'a> {
        ActBuilder {
            session: self,
            goal: goal.into(),
            max_steps: DEFAULT_ACT_MAX_STEPS,
            evidence: None,
            screenshot: false,
            som: false,
            coord_mode: None,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        }
    }

    /// Starts building a semantic `judge` evaluation inside this live session.
    pub fn judge(&self, rubric: impl Into<String>) -> JudgeBuilder<'_, 'a> {
        JudgeBuilder {
            session: self,
            rubric: rubric.into(),
            evidence: None,
            screenshot: false,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        }
    }

    /// Starts building a structured `extract` query inside this live session.
    pub fn extract(&self, query: impl Into<String>) -> ExtractBuilder<'_, 'a> {
        ExtractBuilder {
            session: self,
            query: query.into(),
            schema: None,
            evidence: None,
            screenshot: false,
            save: None,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        }
    }

    /// Pauses automated steps for human takeover.
    pub fn pause(&self, reason: Option<&str>) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Pause {
                sessions_dir: self.sessions_dir.clone(),
                id: self.id.clone(),
                reason: reason.map(ToString::to_string),
            },
            self.registry,
        ))
    }

    /// Resumes automated steps after a human pause.
    pub fn resume(&self) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Resume {
                sessions_dir: self.sessions_dir.clone(),
                id: self.id.clone(),
            },
            self.registry,
        ))
    }

    /// Exports the executed session steps as a deterministic YAML case.
    pub fn export(&self, options: ExportOptions) -> Result<SessionExport, SdkError> {
        self.export_inner(options, None)
    }

    /// Exports the executed session steps as a deterministic YAML case and writes it to `out_path`.
    pub fn export_to(
        &self,
        out_path: impl AsRef<Path>,
        options: ExportOptions,
    ) -> Result<SessionExport, SdkError> {
        self.export_inner(options, Some(out_path.as_ref().to_path_buf()))
    }

    fn export_inner(
        &self,
        options: ExportOptions,
        out_path: Option<PathBuf>,
    ) -> Result<SessionExport, SdkError> {
        let response = check_session_response(session::handle(
            SessionRequest::Export {
                sessions_dir: self.sessions_dir.clone(),
                id: self.id.clone(),
                options,
                out_path,
            },
            self.registry,
        ))?;
        let yaml = response
            .raw_yaml
            .or_else(|| {
                response
                    .payload
                    .get("yaml")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_default();
        let case_name = response
            .payload
            .get("case_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let exported_steps = response
            .payload
            .get("exported_steps")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        Ok(SessionExport {
            case_name,
            yaml,
            exported_steps,
            payload: response.payload,
        })
    }

    /// Stops the session explicitly, releasing all attached resources and disarming drop cleanup.
    pub fn stop(mut self) -> Result<SessionResponse, SdkError> {
        self.stopped = true;
        check_session_response(session::handle(
            SessionRequest::Stop {
                sessions_dir: self.sessions_dir.clone(),
                id: self.id.clone(),
            },
            self.registry,
        ))
    }
}

impl Drop for LiveSession<'_> {
    fn drop(&mut self) {
        if self.auto_stop && !self.stopped {
            self.stopped = true;
            let _ = session::handle(
                SessionRequest::Stop {
                    sessions_dir: self.sessions_dir.clone(),
                    id: self.id.clone(),
                },
                self.registry,
            );
        }
    }
}

/// Fluent builder for [`SessionRequest::Replay`].
pub struct ReplayBuilder<'s, 'a> {
    session: &'s LiveSession<'a>,
    case_path: PathBuf,
    vars: Vec<(String, String)>,
    vars_files: Vec<PathBuf>,
    from_step: Option<usize>,
    until_step: Option<usize>,
    on_failure: ReplayOnFailure,
    heal_max_steps: usize,
    screenshot: bool,
    som: bool,
    coord_mode: Option<CoordMode>,
    hook_override: Option<ModelHookSpec>,
    model_override: Option<BuiltinModelSpec>,
    reasoning_effort_override: Option<String>,
    timeout_ms: u64,
}

impl ReplayBuilder<'_, '_> {
    /// Adds one variable override for the replayed case.
    pub fn var(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.push((name.into(), value.into()));
        self
    }

    /// Adds a YAML variables file for the replayed case.
    pub fn vars_file(mut self, path: impl AsRef<Path>) -> Self {
        self.vars_files.push(path.as_ref().to_path_buf());
        self
    }

    /// Starts replaying at 1-based step `step`.
    pub fn from_step(mut self, step: usize) -> Self {
        self.from_step = Some(step);
        self
    }

    /// Stops replaying after 1-based step `step`.
    pub fn until_step(mut self, step: usize) -> Self {
        self.until_step = Some(step);
        self
    }

    /// Sets the failure handling policy (`Stop` or `AiHeal`).
    pub fn on_failure(mut self, policy: ReplayOnFailure) -> Self {
        self.on_failure = policy;
        self
    }

    /// Caps how many AI actions may run when healing a single failed step.
    pub fn heal_max_steps(mut self, max_steps: usize) -> Self {
        self.heal_max_steps = max_steps;
        self
    }

    /// Includes a masked viewport screenshot when healing.
    pub fn screenshot(mut self, enabled: bool) -> Self {
        self.screenshot = enabled;
        self
    }

    /// Enables Set-of-Mark overlays during AI heal.
    pub fn som(mut self, enabled: bool) -> Self {
        self.som = enabled;
        self
    }

    /// Overrides the coordinate mode during AI heal.
    pub fn coord_mode(mut self, mode: CoordMode) -> Self {
        self.coord_mode = Some(mode);
        self
    }

    /// Overrides the external model hook for this replay.
    pub fn model_hook(mut self, spec: ModelHookSpec) -> Self {
        self.hook_override = Some(spec);
        self
    }

    /// Overrides the built-in model backend for this replay.
    pub fn model(mut self, spec: BuiltinModelSpec) -> Self {
        self.model_override = Some(spec);
        self
    }

    /// Overrides the reasoning effort for this replay.
    pub fn reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort_override = Some(effort.into());
        self
    }

    /// Sets the per-model-call timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Executes the configured replay against the live session.
    pub fn run(self) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Replay(ReplayRequest {
                sessions_dir: self.session.sessions_dir.clone(),
                id: self.session.id.clone(),
                base_directory: self.session.base_directory.clone(),
                case_path: self.case_path,
                vars: self.vars,
                vars_files: self.vars_files,
                from_step: self.from_step,
                until_step: self.until_step,
                on_failure: self.on_failure,
                heal_max_steps: self.heal_max_steps,
                screenshot: self.screenshot,
                som: self.som,
                coord_mode: self.coord_mode,
                hook_override: self.hook_override,
                model_override: self.model_override,
                reasoning_effort_override: self.reasoning_effort_override,
                timeout_ms: self.timeout_ms,
            }),
            self.session.registry,
        ))
    }
}

/// Fluent builder for [`SessionRequest::Act`].
pub struct ActBuilder<'s, 'a> {
    session: &'s LiveSession<'a>,
    goal: String,
    max_steps: usize,
    evidence: Option<Value>,
    screenshot: bool,
    som: bool,
    coord_mode: Option<CoordMode>,
    hook_override: Option<ModelHookSpec>,
    model_override: Option<BuiltinModelSpec>,
    reasoning_effort_override: Option<String>,
    timeout_ms: u64,
}

impl ActBuilder<'_, '_> {
    /// Caps how many actions the model may execute.
    pub fn max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps;
        self
    }

    /// Attaches structured JSON evidence to the model prompt.
    pub fn evidence(mut self, evidence: Value) -> Self {
        self.evidence = Some(evidence);
        self
    }

    /// Includes a masked viewport screenshot in the model prompt.
    pub fn screenshot(mut self, enabled: bool) -> Self {
        self.screenshot = enabled;
        self
    }

    /// Enables Set-of-Mark overlays on screenshots.
    pub fn som(mut self, enabled: bool) -> Self {
        self.som = enabled;
        self
    }

    /// Overrides the coordinate mode for visual grounding.
    pub fn coord_mode(mut self, mode: CoordMode) -> Self {
        self.coord_mode = Some(mode);
        self
    }

    /// Overrides the external model hook for this call.
    pub fn model_hook(mut self, spec: ModelHookSpec) -> Self {
        self.hook_override = Some(spec);
        self
    }

    /// Overrides the built-in model backend for this call.
    pub fn model(mut self, spec: BuiltinModelSpec) -> Self {
        self.model_override = Some(spec);
        self
    }

    /// Overrides the reasoning effort for this call.
    pub fn reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort_override = Some(effort.into());
        self
    }

    /// Sets the per-model-call timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Executes the bounded autonomous action loop.
    pub fn run(self) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: self.session.sessions_dir.clone(),
                id: self.session.id.clone(),
                base_directory: self.session.base_directory.clone(),
                goal: self.goal,
                max_steps: self.max_steps,
                evidence: self.evidence,
                screenshot: self.screenshot,
                som: self.som,
                coord_mode: self.coord_mode,
                hook_override: self.hook_override,
                model_override: self.model_override,
                reasoning_effort_override: self.reasoning_effort_override,
                timeout_ms: self.timeout_ms,
            }),
            self.session.registry,
        ))
    }
}

/// Fluent builder for [`SessionRequest::Judge`].
pub struct JudgeBuilder<'s, 'a> {
    session: &'s LiveSession<'a>,
    rubric: String,
    evidence: Option<Value>,
    screenshot: bool,
    hook_override: Option<ModelHookSpec>,
    model_override: Option<BuiltinModelSpec>,
    reasoning_effort_override: Option<String>,
    timeout_ms: u64,
}

impl JudgeBuilder<'_, '_> {
    /// Attaches structured JSON evidence to evaluate against the rubric.
    pub fn evidence(mut self, evidence: Value) -> Self {
        self.evidence = Some(evidence);
        self
    }

    /// Includes a masked viewport screenshot in the evaluation.
    pub fn screenshot(mut self, enabled: bool) -> Self {
        self.screenshot = enabled;
        self
    }

    /// Overrides the external model hook for this call.
    pub fn model_hook(mut self, spec: ModelHookSpec) -> Self {
        self.hook_override = Some(spec);
        self
    }

    /// Overrides the built-in model backend for this call.
    pub fn model(mut self, spec: BuiltinModelSpec) -> Self {
        self.model_override = Some(spec);
        self
    }

    /// Overrides the reasoning effort for this call.
    pub fn reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort_override = Some(effort.into());
        self
    }

    /// Sets the model timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Executes the semantic verdict request.
    pub fn run(self) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Judge(JudgeRequest {
                sessions_dir: self.session.sessions_dir.clone(),
                id: self.session.id.clone(),
                base_directory: self.session.base_directory.clone(),
                rubric: self.rubric,
                evidence: self.evidence,
                screenshot: self.screenshot,
                hook_override: self.hook_override,
                model_override: self.model_override,
                reasoning_effort_override: self.reasoning_effort_override,
                timeout_ms: self.timeout_ms,
            }),
            self.session.registry,
        ))
    }
}

/// Fluent builder for [`SessionRequest::Extract`].
pub struct ExtractBuilder<'s, 'a> {
    session: &'s LiveSession<'a>,
    query: String,
    schema: Option<Value>,
    evidence: Option<Value>,
    screenshot: bool,
    save: Option<String>,
    hook_override: Option<ModelHookSpec>,
    model_override: Option<BuiltinModelSpec>,
    reasoning_effort_override: Option<String>,
    timeout_ms: u64,
}

impl ExtractBuilder<'_, '_> {
    /// Constrains extracted output to a JSON Schema.
    pub fn schema(mut self, schema: Value) -> Self {
        self.schema = Some(schema);
        self
    }

    /// Attaches structured JSON evidence to extract from.
    pub fn evidence(mut self, evidence: Value) -> Self {
        self.evidence = Some(evidence);
        self
    }

    /// Includes a masked viewport screenshot in the extraction input.
    pub fn screenshot(mut self, enabled: bool) -> Self {
        self.screenshot = enabled;
        self
    }

    /// Saves the extracted value into a session variable.
    pub fn save(mut self, var_name: impl Into<String>) -> Self {
        self.save = Some(var_name.into());
        self
    }

    /// Overrides the external model hook for this call.
    pub fn model_hook(mut self, spec: ModelHookSpec) -> Self {
        self.hook_override = Some(spec);
        self
    }

    /// Overrides the built-in model backend for this call.
    pub fn model(mut self, spec: BuiltinModelSpec) -> Self {
        self.model_override = Some(spec);
        self
    }

    /// Overrides the reasoning effort for this call.
    pub fn reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort_override = Some(effort.into());
        self
    }

    /// Sets the model timeout in milliseconds.
    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Executes the structured extraction request.
    pub fn run(self) -> Result<SessionResponse, SdkError> {
        check_session_response(session::handle(
            SessionRequest::Extract(ExtractRequest {
                sessions_dir: self.session.sessions_dir.clone(),
                id: self.session.id.clone(),
                base_directory: self.session.base_directory.clone(),
                query: self.query,
                schema: self.schema,
                evidence: self.evidence,
                screenshot: self.screenshot,
                save: self.save,
                hook_override: self.hook_override,
                model_override: self.model_override,
                reasoning_effort_override: self.reasoning_effort_override,
                timeout_ms: self.timeout_ms,
            }),
            self.session.registry,
        ))
    }
}

fn check_session_response(response: SessionResponse) -> Result<SessionResponse, SdkError> {
    if response.exit_code == ExitCode::Success {
        return Ok(response);
    }
    let error_obj = response.payload.get("error").or_else(|| {
        response
            .payload
            .get("step")
            .and_then(|step| step.get("error"))
    });
    let kind = error_obj
        .and_then(|err| err.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("session_error")
        .to_string();
    let message = error_obj
        .and_then(|err| err.get("message"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| response.payload.to_string());
    Err(SdkError::Session {
        exit_code: response.exit_code,
        kind,
        message,
        payload: response.payload,
    })
}

fn default_base_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn check_record_directory(directory: &Path) -> Result<(), SdkError> {
    match std::fs::metadata(directory) {
        Ok(metadata) if !metadata.is_dir() => Err(SdkError::InvalidCase(format!(
            "`{}` is not a directory; choose an empty directory for `Da::record`",
            paths::display(directory)
        ))),
        Ok(_) => {
            let mut entries = std::fs::read_dir(directory).map_err(|error| {
                SdkError::InvalidCase(format!(
                    "could not read record directory `{}`: {error}",
                    paths::display(directory)
                ))
            })?;
            if entries.next().is_some() {
                return Err(SdkError::InvalidCase(format!(
                    "`{}` is not empty; choose an empty directory for `Da::record` or remove its contents first",
                    paths::display(directory)
                )));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SdkError::InvalidCase(format!(
            "could not inspect record directory `{}`: {error}",
            paths::display(directory)
        ))),
    }
}

fn validate_optional_label(value: Option<&str>, field: &str) -> Result<(), SdkError> {
    if let Some(text) = value
        && text.trim().is_empty()
    {
        return Err(SdkError::InvalidCase(format!(
            "`{field}` is empty; give it a non-empty value or omit it"
        )));
    }
    Ok(())
}

fn validate_tags(tags: &[String]) -> Result<(), SdkError> {
    let mut seen = BTreeSet::new();
    for tag in tags {
        if tag.trim().is_empty() {
            return Err(SdkError::InvalidCase(
                "`tags` contains an empty tag; give it a value or remove it".to_string(),
            ));
        }
        if !seen.insert(tag.as_str()) {
            return Err(SdkError::InvalidCase(format!(
                "`tags` contains `{tag}` twice; keep each tag once"
            )));
        }
    }
    Ok(())
}

fn validate_expectation(
    step_label: &str,
    section: &str,
    position: usize,
    expectation: &Expectation,
) -> Result<(), SdkError> {
    case::validate_path(&expectation.path).map_err(|message| {
        SdkError::InvalidCase(format!(
            "{step_label}: {section} assertion {position}: `{}` is not a valid JSON path: {message}",
            expectation.path
        ))
    })?;
    match &expectation.matcher {
        Matcher::Contains(expected) if !expected.is_string() && !expected.is_array() => {
            Err(SdkError::InvalidCase(format!(
                "{step_label}: {section} assertion {position}: `contains` compares a string or an array, found {}; use `equals` for other values",
                case::kind_name(expected)
            )))
        }
        Matcher::GreaterThan(expected)
        | Matcher::GreaterThanOrEqual(expected)
        | Matcher::LessThan(expected)
        | Matcher::LessThanOrEqual(expected)
            if !expected.is_number() =>
        {
            Err(SdkError::InvalidCase(format!(
                "{step_label}: {section} assertion {position}: `{}` takes a number, found {}",
                expectation.matcher.comparison(),
                case::kind_name(expected)
            )))
        }
        Matcher::Matches(expected)
        | Matcher::AnyMatches(expected)
        | Matcher::AllMatch(expected) => match expected {
            Value::Object(map) if map.is_empty() => Err(SdkError::InvalidCase(format!(
                "{step_label}: {section} assertion {position}: `{}` requires at least one field",
                expectation.matcher.comparison()
            ))),
            Value::Object(_) => Ok(()),
            other => Err(SdkError::InvalidCase(format!(
                "{step_label}: {section} assertion {position}: `{}` takes a JSON object of fields, found {}",
                expectation.matcher.comparison(),
                case::kind_name(other)
            ))),
        },
        _ => Ok(()),
    }
}

fn expectation_to_json(expectation: &Expectation) -> Value {
    let mut map = Map::new();
    map.insert("path".to_string(), Value::String(expectation.path.clone()));
    map.insert(
        expectation.matcher.comparison().to_string(),
        expectation.matcher.expected(),
    );
    Value::Object(map)
}

fn render_case_yaml(case: &Case) -> String {
    use crate::session::export::{format_key, format_scalar_string, write_yaml_value};

    let mut out = String::new();
    out.push_str(&format!("name: {}\n", format_scalar_string(&case.name)));
    if let Some(project) = &case.project {
        out.push_str(&format!("project: {}\n", format_scalar_string(project)));
    }
    if let Some(suite) = &case.suite {
        out.push_str(&format!("suite: {}\n", format_scalar_string(suite)));
    }
    if let Some(layer) = &case.layer {
        out.push_str(&format!("layer: {}\n", format_scalar_string(layer)));
    }
    if !case.tags.is_empty() {
        out.push_str("tags:\n");
        for tag in &case.tags {
            out.push_str(&format!("  - {}\n", format_scalar_string(tag)));
        }
    }
    if !case.vars.is_empty() {
        out.push_str("vars:\n");
        for (name, value) in &case.vars {
            out.push_str(&format!(
                "  {}: {}\n",
                format_key(name),
                format_scalar_string(value)
            ));
        }
    }
    if !case.observe.is_empty() {
        out.push_str("observe:\n");
        for obs in &case.observe {
            out.push_str(&format!("  {}:\n", format_key(&obs.name)));
            match &obs.args {
                Value::Object(map) if map.is_empty() => {
                    out.push_str(&format!("    {}: {{}}\n", format_key(&obs.kind)));
                }
                args => {
                    out.push_str(&format!("    {}:\n", format_key(&obs.kind)));
                    write_yaml_value(&mut out, args, 6);
                }
            }
        }
    }
    out.push_str("steps:\n");
    for step in &case.steps {
        render_step_yaml(&mut out, step);
    }
    if !case.finally.is_empty() {
        out.push_str("finally:\n");
        for step in &case.finally {
            render_step_yaml(&mut out, step);
        }
    }
    out
}

fn render_step_yaml(out: &mut String, step: &Step) {
    use crate::session::export::{format_key, format_scalar_string, write_yaml_value};

    match &step.args {
        Value::Object(map) if map.is_empty() => {
            out.push_str(&format!("  - {}: {{}}\n", format_key(&step.action)));
        }
        args => {
            out.push_str(&format!("  - {}:\n", format_key(&step.action)));
            write_yaml_value(out, args, 6);
        }
    }
    if step.optional {
        out.push_str("    optional: true\n");
    }
    if let Some(retry) = &step.retry {
        out.push_str("    retry:\n");
        out.push_str(&format!("      timeout_ms: {}\n", retry.timeout_ms));
        if retry.interval_ms != DEFAULT_RETRY_INTERVAL_MS {
            out.push_str(&format!("      interval_ms: {}\n", retry.interval_ms));
        }
        out.push_str("      until:\n");
        let until: Vec<Value> = retry.until.iter().map(expectation_to_json).collect();
        write_yaml_value(out, &Value::Array(until), 8);
    }
    if !step.expect.is_empty() {
        out.push_str("    expect:\n");
        let items: Vec<Value> = step.expect.iter().map(expectation_to_json).collect();
        write_yaml_value(out, &Value::Array(items), 6);
    }
    if !step.save.is_empty() {
        out.push_str("    save:\n");
        for saved in &step.save {
            out.push_str(&format!(
                "      {}: {}\n",
                format_key(&saved.name),
                format_scalar_string(&saved.path)
            ));
        }
    }
}

fn slugify(name: &str) -> String {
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
        trimmed.to_string()
    }
}
