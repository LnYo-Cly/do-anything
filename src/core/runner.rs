//! Executes loaded cases against a registry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jsonpath_rust::JsonPath;
use serde_json::{Map, Value};
use serde_saphyr::Location;

use crate::core::assert::{self, AssertionReport};
use crate::core::bundle::{FailureBundles, StepPhase, StepTrace};
use crate::core::case::{
    self, CaseError, CaseErrorKind, CaseWarning, Expectation, LifecycleHooks, LoadedCase,
    Observation, OverlayRule, SavedValue, Step,
};
use crate::core::events::{Event, EventBus};
use crate::core::filter::{self, Filters};
use crate::core::observer::{Observer, ObserverError};
use crate::core::paths;
use crate::core::registry::{Registry, StepError};
use crate::core::report::{
    CaseReport, CaseStatus, HookPhase, HookReport, HookScopeKind, OverlayDismissal, Problem,
    ProblemKind, RunOutcome, RunReport, StepReport, StepStatus,
};
use crate::core::secrets::Secrets;
use crate::core::session::{SessionEvidence, Sessions};

/// File-level execution scope holding file variables, file lifecycle hooks,
/// and the cases declared in that file.
#[derive(Debug, Clone)]
pub struct FileScope {
    /// Path to the YAML case or suite file.
    pub path: PathBuf,
    /// Optional in-memory YAML source text for located diagnostics.
    pub source_yaml: Option<String>,
    /// File-level variables (after workspace/CLI variable overrides and `${env:...}` expansion).
    pub vars: BTreeMap<String, String>,
    /// File-level lifecycle hooks (`before_all`/`after_all`/`before_each`/`after_each`).
    pub hooks: LifecycleHooks,
    /// Cases declared in this file, in declaration order.
    pub cases: Vec<LoadedCase>,
}

/// Project-level execution scope grouping files that share project variables
/// and project lifecycle hooks (or a single anonymous default scope for
/// direct zero-config runs).
#[derive(Debug, Clone)]
pub struct ProjectScope {
    /// Project name shown in hook reports (empty for direct non-workspace runs).
    pub name: String,
    /// Source file where project hooks were declared (for located diagnostics).
    pub source_file: PathBuf,
    /// Base directory used for project-level `before_all` / `after_all` sessions.
    pub base_dir: Option<PathBuf>,
    /// Project-level variables (merged defaults, project, and CLI overrides).
    pub vars: BTreeMap<String, String>,
    /// Combined project lifecycle hooks (defaults outer + project inner).
    pub hooks: LifecycleHooks,
    /// File scopes belonging to this project, in deterministic order.
    pub files: Vec<FileScope>,
}

/// Cooperative cancellation signal shared between signal handlers and the runner.
///
/// Checking [`Self::is_cancelled`] is lock-free and domain-neutral; when
/// triggered, the runner stops starting new cases and main steps while still
/// executing `finally` blocks and closing open [`Sessions`] in reverse order.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// Creates an uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Signals cancellation to every worker sharing this token.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Result returned by an injected [`FailureHandler`] after a main step fails.
#[derive(Debug, Clone)]
pub struct RecoveryOutcome {
    /// Whether recovery resolved the failure so the step can succeed.
    pub healed: bool,
    /// Whether recovery already completed the step's intended action (`true`)
    /// or only cleared a prerequisite so the original step should be retried (`false`).
    pub step_completed: bool,
    /// Optional replacement JSON result when `step_completed` is `true`.
    pub result: Option<Value>,
}

/// Context passed to an injected [`FailureHandler`] when a main step fails
/// with `ProblemKind::Execution` or `ProblemKind::Timeout`.
pub struct FailureContext<'a> {
    /// Human-readable name of the running case.
    pub case_name: &'a str,
    /// 0-based index of the failing step within `steps`.
    pub step_index: usize,
    /// Total number of main steps in the case.
    pub total_steps: usize,
    /// The failing step definition.
    pub step: &'a Step,
    /// Redacted resolved arguments of the failing step, when available.
    pub resolved_args: Option<&'a Value>,
    /// The execution or timeout problem reported by the step.
    pub problem: &'a Problem,
    /// Active registry for executing recovery steps.
    pub registry: &'a Registry,
    /// Current case variables.
    pub vars: &'a BTreeMap<String, String>,
    /// Cooperative cancellation token.
    pub cancel: &'a CancelToken,
}

/// Domain-neutral recovery hook invoked on recoverable main-step failures.
pub trait FailureHandler: Send + Sync {
    /// Attempts bounded recovery for a failed main step.
    fn recover(
        &self,
        ctx: &FailureContext<'_>,
        sessions: &mut Sessions,
        secrets: &Mutex<&mut Secrets>,
    ) -> Result<RecoveryOutcome, Problem>;
}

/// Domain-neutral completion hook invoked immediately after each case finishes
/// (including failure/interruption) so durable progress ledgers can flush per row.
pub trait CaseCompletionSink: Send + Sync {
    /// Persists or observes the completion of one case execution.
    fn on_case_completed(
        &self,
        loaded: &LoadedCase,
        report: &CaseReport,
        secrets: &Secrets,
        interrupted: bool,
    ) -> Result<(), String>;
}

/// Execution policy options for [`run_configured`].
#[derive(Clone, Default)]
pub struct RunConfig {
    /// Maximum number of cases executed concurrently. Values below `1` run sequentially.
    pub jobs: usize,
    /// Stop scheduling remaining queued cases after any case fails or errors.
    pub bail: bool,
    /// Additional retry attempts for failing/errored cases after full session teardown.
    pub retries: usize,
    /// Optional cooperative cancellation token (such as a `Ctrl+C`/`SIGTERM` handler).
    pub cancel: Option<CancelToken>,
    /// Optional domain-neutral recovery handler invoked on main-step `Execution`/`Timeout` failures.
    pub failure_handler: Option<Arc<dyn FailureHandler>>,
    /// Optional per-case completion sink flushed immediately as each case finishes.
    pub completion_sink: Option<Arc<dyn CaseCompletionSink>>,
}

impl std::fmt::Debug for RunConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunConfig")
            .field("jobs", &self.jobs)
            .field("bail", &self.bail)
            .field("retries", &self.retries)
            .field("cancel", &self.cancel)
            .field("failure_handler", &self.failure_handler.is_some())
            .field("completion_sink", &self.completion_sink.is_some())
            .finish()
    }
}

/// Bounded sleep slice used when waiting inside `retry.until` with cancellation enabled.
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(25);

/// Maximum reactive `on_overlay` recovery cycles attempted for a single main step.
pub const MAX_OVERLAY_RECOVERIES_PER_STEP: usize = 2;

/// Built-in read-only runtime variables available to hooks and steps.
///
/// `worker_id` is the 0-based slot of the worker running the case, `worker_total`
/// is the number of concurrent worker slots and `case_index` is the 0-based
/// position of the case in the run. User `--var` and case `vars:` definitions
/// with the same name take precedence.
pub const BUILTIN_RUNTIME_VARS: [&str; 4] =
    ["worker_id", "worker_total", "case_index", "DA_WORKER_ID"];

/// Injects the built-in runtime variables for one case execution, keeping any
/// explicit user or case definition of the same name.
fn inject_runtime_vars(
    vars: &mut BTreeMap<String, String>,
    worker_id: usize,
    worker_total: usize,
    case_index: usize,
) {
    vars.entry("worker_id".to_string())
        .or_insert_with(|| worker_id.to_string());
    vars.entry("DA_WORKER_ID".to_string())
        .or_insert_with(|| worker_id.to_string());
    vars.entry("worker_total".to_string())
        .or_insert_with(|| worker_total.to_string());
    vars.entry("case_index".to_string())
        .or_insert_with(|| case_index.to_string());
}

/// Defines placeholder values for the built-in runtime variables so preflight
/// and `da lint` recognize them as defined without flagging them as undefined.
fn define_runtime_var_placeholders(vars: &mut BTreeMap<String, String>) {
    for name in BUILTIN_RUNTIME_VARS {
        vars.entry(name.to_string())
            .or_insert_with(|| "0".to_string());
    }
}

/// Validates every case, then runs the ones the filters select.
///
/// Validation covers step registration, argument schemas and variable
/// references, and it always covers every discovered case: a filter must not
/// let an invalid file escape the check. If anything is invalid no case runs at
/// all, because a partially executed run would make the result depend on case
/// order.
///
/// `secrets` collects every value that a `${env:NAME}` reference resolved.
/// Validation resolves the references of every case before the first case runs,
/// so the set is complete before the first failure bundle is written.
///
/// When `bundles` is given, every selected case that did not pass gets a
/// failure bundle before the run ends.
///
/// `jobs` is how many cases may run at the same time. One runs them one after
/// another; a value above the number of selected cases is the same as that
/// number, and a value below one is treated as one. Whatever the job count, a
/// case keeps its position in [`RunReport::cases`], so the output does not
/// depend on it. The events of one case stay in order, while events of
/// different cases may interleave.
pub fn run(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    bundles: Option<&mut FailureBundles>,
    filters: &Filters,
    secrets: &mut Secrets,
    jobs: usize,
) -> RunOutcome {
    run_with_record(cases, registry, bus, bundles, None, filters, secrets, jobs)
}

/// Bundle writers and step-trace options for one run.
#[derive(Default)]
pub struct RecordWriters<'a> {
    /// Failure-only bundle writer (`--bundle-dir` / default `.da/failures`).
    pub failures: Option<&'a mut FailureBundles>,
    /// Complete run record writer (`--record <DIRECTORY>`).
    pub record: Option<&'a mut FailureBundles>,
    /// Capture per-step session evidence after each executed step (`--trace-steps`).
    pub trace_steps: bool,
}

/// Runs the selected cases and writes every one of them to `record`.
///
/// `record` is the `--record` writer. Its presence makes the runner collect a
/// passing case's session evidence before the sessions close; `bundles` keeps
/// its own failure-only behavior. A case that fails may therefore be written
/// twice, once to each writer, from the same evidence. A writer error is
/// reported in [`RunReport::bundle_errors`] and never changes the verdict.
#[allow(clippy::too_many_arguments)] // The two writers are independent and must stay explicit.
pub fn run_with_record(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    bundles: Option<&mut FailureBundles>,
    record: Option<&mut FailureBundles>,
    filters: &Filters,
    secrets: &mut Secrets,
    jobs: usize,
) -> RunOutcome {
    run_with(
        cases,
        registry,
        bus,
        RecordWriters {
            failures: bundles,
            record,
            trace_steps: false,
        },
        filters,
        secrets,
        jobs,
    )
}

/// Runs the selected cases with explicit bundle writers and step-trace options.
pub fn run_with(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    writers: RecordWriters<'_>,
    filters: &Filters,
    secrets: &mut Secrets,
    jobs: usize,
) -> RunOutcome {
    run_configured(
        cases,
        registry,
        bus,
        writers,
        filters,
        secrets,
        &RunConfig {
            jobs,
            ..RunConfig::default()
        },
    )
}

/// Runs the selected cases with full execution controls (`jobs`, `bail`,
/// `retries`, and cooperative `cancel`).
pub fn run_configured(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    writers: RecordWriters<'_>,
    filters: &Filters,
    secrets: &mut Secrets,
    config: &RunConfig,
) -> RunOutcome {
    let errors = preflight(cases, registry, secrets);
    if !errors.is_empty() {
        return RunOutcome::Rejected { errors };
    }

    let selected: Vec<&LoadedCase> = cases
        .iter()
        .filter(|loaded| filters.matches(&loaded.case))
        .collect();
    if selected.is_empty() && !filters.is_empty() {
        return RunOutcome::NoMatch {
            message: filter::no_match_message(filters, &filter::Available::of(cases)),
        };
    }
    let filtered = cases.len() - selected.len();

    let started = Instant::now();
    bus.emit(Event::RunStarted {
        cases: selected.len(),
    });

    // One worker per job, but never more workers than cases: a worker takes the
    // next case with a single atomic increment, so no case runs twice and none
    // is skipped unless `--bail` or cooperative cancellation stopped dispatch.
    // The report of each executed case is stored at its own position, keeping
    // output independent of which worker finished first.
    let next = AtomicUsize::new(0);
    let collected = Mutex::new(Collected::new(selected.len()));
    let secrets = Mutex::new(secrets);
    let cancel = config.cancel.clone().unwrap_or_default();
    let bailed = AtomicBool::new(false);
    let trace_steps = writers.trace_steps && writers.record.is_some();
    let bundles = writers.failures.map(Mutex::new);
    let record = writers.record.map(Mutex::new);
    let workers = config.jobs.max(1).min(selected.len());
    // Each spawned worker claims one distinct slot id, so a case can read its
    // own `${worker_id}` without any two concurrent slots sharing a value.
    let next_worker = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let worker_id = next_worker.fetch_add(1, Ordering::AcqRel);
                loop {
                    if cancel.is_cancelled() || (config.bail && bailed.load(Ordering::Acquire)) {
                        break;
                    }
                    let Some(index) = take_next(&next, selected.len()) else {
                        break;
                    };
                    if cancel.is_cancelled() || (config.bail && bailed.load(Ordering::Acquire)) {
                        break;
                    }
                    run_one(
                        index,
                        worker_id,
                        workers,
                        selected[index],
                        registry,
                        bus,
                        BundleWriters {
                            failures: bundles.as_ref(),
                            record: record.as_ref(),
                            trace_steps,
                        },
                        &collected,
                        &secrets,
                        &cancel,
                        config.retries,
                        config.bail.then_some(&bailed),
                        config.failure_handler.as_deref(),
                        config.completion_sink.as_deref(),
                    );
                }
            });
        }
    });

    // A worker that panicked would have resumed its panic when the scope
    // ended, so every started slot is filled here.
    let Collected {
        reports,
        mut bundle_errors,
    } = collected
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Bundle errors keep the order of the cases they belong to, not the order
    // in which the workers happened to fail writing them.
    bundle_errors.sort_by_key(|(index, _)| *index);

    let finished_cases: Vec<CaseReport> = reports.into_iter().flatten().collect();
    let not_run = selected.len().saturating_sub(finished_cases.len());
    let interrupted = cancel.is_cancelled();
    let did_bail = config.bail && bailed.load(Ordering::Acquire) && not_run > 0;

    let report = RunReport {
        cases: finished_cases,
        hooks: Vec::new(),
        filtered,
        duration: started.elapsed(),
        bundle_errors: bundle_errors
            .into_iter()
            .map(|(_, message)| message)
            .collect(),
        interrupted,
        bailed: did_bail,
        not_run,
        skipped_resumed: 0,
        usage: None,
    };
    bus.emit(Event::RunFinished {
        summary: report.summary(),
        duration: report.duration,
    });
    RunOutcome::Completed(report)
}

/// Runs project and file scopes with 3-tier lifecycle hooks
/// (`project.before_all` -> `file.before_all` ->
///  (`project.before_each` -> `file.before_each` -> `case.steps` -> `case.finally` ->
///   `file.after_each` -> `project.after_each`) ->
///  `file.after_all` -> `project.after_all`).
///
/// When no project or file declares any lifecycle hooks, this delegates
/// directly to [`run_configured`] so zero-hook runs keep identical execution
/// semantics and zero overhead.
pub fn run_scoped(
    scopes: &[ProjectScope],
    registry: &Registry,
    bus: &EventBus,
    writers: RecordWriters<'_>,
    secrets: &mut Secrets,
    config: &RunConfig,
) -> RunOutcome {
    let errors = preflight_scopes(scopes, registry, secrets);
    if !errors.is_empty() {
        return RunOutcome::Rejected { errors };
    }

    let has_any_hooks = scopes.iter().any(|project| {
        !project.hooks.is_empty() || project.files.iter().any(|f| !f.hooks.is_empty())
    });
    if !has_any_hooks {
        let flat: Vec<LoadedCase> = scopes
            .iter()
            .flat_map(|project| project.files.iter())
            .flat_map(|file| file.cases.iter().cloned())
            .collect();
        return run_configured(
            &flat,
            registry,
            bus,
            writers,
            &Filters::default(),
            secrets,
            config,
        );
    }

    let total_cases: usize = scopes
        .iter()
        .flat_map(|project| project.files.iter())
        .map(|file| file.cases.len())
        .sum();
    let started = Instant::now();
    bus.emit(Event::RunStarted { cases: total_cases });

    let cancel = config.cancel.clone().unwrap_or_default();
    let bailed = AtomicBool::new(false);
    let trace_steps = writers.trace_steps && writers.record.is_some();
    let bundles = writers.failures.map(Mutex::new);
    let record = writers.record.map(Mutex::new);
    let secrets = Mutex::new(secrets);

    let mut all_cases = Vec::with_capacity(total_cases);
    let mut all_hooks = Vec::new();
    let mut all_bundle_errors = Vec::new();
    let mut next_global_index = 0usize;

    for project in scopes {
        let project_case_count: usize = project.files.iter().map(|f| f.cases.len()).sum();
        if project_case_count == 0 {
            continue;
        }
        if cancel.is_cancelled() || (config.bail && bailed.load(Ordering::Acquire)) {
            break;
        }

        let mut project_sessions = Sessions::new();
        if let Some(dir) = &project.base_dir {
            project_sessions.set_base_directory(dir);
        }
        let mut project_vars = project.vars.clone();
        let mut project_saved = BTreeMap::new();
        let mut project_failed = false;

        if !project.hooks.before_all.is_empty() {
            let hook_report = run_hook_block(
                HookScopeKind::Project,
                &project.name,
                HookPhase::BeforeAll,
                &project.hooks.before_all,
                &mut project_vars,
                Some(&mut project_saved),
                &mut project_sessions,
                registry,
                &secrets,
                Some(&cancel),
            );
            if hook_report.status != CaseStatus::Passed {
                project_failed = true;
                if config.bail && !cancel.is_cancelled() {
                    bailed.store(true, Ordering::Release);
                }
            }
            all_hooks.push(hook_report);
        }

        if !project_failed {
            for file in &project.files {
                if file.cases.is_empty() {
                    continue;
                }
                if cancel.is_cancelled() || (config.bail && bailed.load(Ordering::Acquire)) {
                    break;
                }

                let mut file_sessions = Sessions::new();
                if let Some(dir) = file.path.parent() {
                    file_sessions.set_base_directory(dir);
                }
                let mut file_vars = file.vars.clone();
                file_vars.extend(project_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
                let mut file_saved = BTreeMap::new();
                let mut file_failed = false;
                let file_target = paths::display(&file.path);

                if !file.hooks.before_all.is_empty() {
                    let hook_report = run_hook_block(
                        HookScopeKind::File,
                        &file_target,
                        HookPhase::BeforeAll,
                        &file.hooks.before_all,
                        &mut file_vars,
                        Some(&mut file_saved),
                        &mut file_sessions,
                        registry,
                        &secrets,
                        Some(&cancel),
                    );
                    if hook_report.status != CaseStatus::Passed {
                        file_failed = true;
                        if config.bail && !cancel.is_cancelled() {
                            bailed.store(true, Ordering::Release);
                        }
                    }
                    all_hooks.push(hook_report);
                }

                let base_global_index = next_global_index;
                next_global_index += file.cases.len();

                if !file_failed {
                    let mut inherited_saved = project_saved.clone();
                    inherited_saved.extend(file_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
                    let case_hooks = CaseHooks {
                        inherited_saved: &inherited_saved,
                        project_before_each: &project.hooks.before_each,
                        file_before_each: &file.hooks.before_each,
                        file_after_each: &file.hooks.after_each,
                        project_after_each: &project.hooks.after_each,
                    };

                    let next = AtomicUsize::new(0);
                    let collected = Mutex::new(Collected::new(file.cases.len()));
                    let workers = config.jobs.max(1).min(file.cases.len());
                    // Each spawned worker claims one distinct slot id, so a case
                    // can read its own `${worker_id}` without any two concurrent
                    // slots sharing a value.
                    let next_worker = AtomicUsize::new(0);
                    std::thread::scope(|scope| {
                        for _ in 0..workers {
                            scope.spawn(|| {
                                let worker_id = next_worker.fetch_add(1, Ordering::AcqRel);
                                loop {
                                    if cancel.is_cancelled()
                                        || (config.bail && bailed.load(Ordering::Acquire))
                                    {
                                        break;
                                    }
                                    let Some(local_index) = take_next(&next, file.cases.len())
                                    else {
                                        break;
                                    };
                                    if cancel.is_cancelled()
                                        || (config.bail && bailed.load(Ordering::Acquire))
                                    {
                                        break;
                                    }
                                    run_one_with_hooks(
                                        local_index,
                                        base_global_index + local_index,
                                        worker_id,
                                        workers,
                                        &file.cases[local_index],
                                        case_hooks,
                                        registry,
                                        bus,
                                        BundleWriters {
                                            failures: bundles.as_ref(),
                                            record: record.as_ref(),
                                            trace_steps,
                                        },
                                        &collected,
                                        &secrets,
                                        &cancel,
                                        config.retries,
                                        config.bail.then_some(&bailed),
                                        config.failure_handler.as_deref(),
                                        config.completion_sink.as_deref(),
                                    );
                                }
                            });
                        }
                    });

                    let Collected {
                        reports,
                        mut bundle_errors,
                    } = collected
                        .into_inner()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    bundle_errors.sort_by_key(|(index, _)| *index);
                    all_cases.extend(reports.into_iter().flatten());
                    all_bundle_errors.extend(bundle_errors.into_iter().map(|(_, message)| message));
                }

                // Exit file scope in strict reverse order: `file.after_all`
                // runs even after failure, timeout, `--bail`, or cancellation,
                // followed by closing all file-scoped sessions.
                let mut file_after_report = if !file.hooks.after_all.is_empty() {
                    Some(run_hook_block(
                        HookScopeKind::File,
                        &file_target,
                        HookPhase::AfterAll,
                        &file.hooks.after_all,
                        &mut file_vars,
                        None,
                        &mut file_sessions,
                        registry,
                        &secrets,
                        None,
                    ))
                } else {
                    None
                };
                let file_close_errors = file_sessions.close_all();
                finalize_after_all_close_errors(
                    &mut file_after_report,
                    file_close_errors,
                    HookScopeKind::File,
                    &file_target,
                );
                if let Some(hook_report) = file_after_report {
                    if hook_report.status != CaseStatus::Passed
                        && config.bail
                        && !cancel.is_cancelled()
                    {
                        bailed.store(true, Ordering::Release);
                    }
                    all_hooks.push(hook_report);
                }
            }
        }

        // Exit project scope in strict reverse order: `project.after_all`
        // runs even after failure, timeout, `--bail`, or cancellation,
        // followed by closing all project-scoped sessions.
        let mut project_after_report = if !project.hooks.after_all.is_empty() {
            Some(run_hook_block(
                HookScopeKind::Project,
                &project.name,
                HookPhase::AfterAll,
                &project.hooks.after_all,
                &mut project_vars,
                None,
                &mut project_sessions,
                registry,
                &secrets,
                None,
            ))
        } else {
            None
        };
        let project_close_errors = project_sessions.close_all();
        finalize_after_all_close_errors(
            &mut project_after_report,
            project_close_errors,
            HookScopeKind::Project,
            &project.name,
        );
        if let Some(hook_report) = project_after_report {
            if hook_report.status != CaseStatus::Passed && config.bail && !cancel.is_cancelled() {
                bailed.store(true, Ordering::Release);
            }
            all_hooks.push(hook_report);
        }
    }

    let not_run = total_cases.saturating_sub(all_cases.len());
    let interrupted = cancel.is_cancelled();
    let did_bail = config.bail && bailed.load(Ordering::Acquire) && not_run > 0;

    let report = RunReport {
        cases: all_cases,
        hooks: all_hooks,
        filtered: 0,
        duration: started.elapsed(),
        bundle_errors: all_bundle_errors,
        interrupted,
        bailed: did_bail,
        not_run,
        skipped_resumed: 0,
        usage: None,
    };
    bus.emit(Event::RunFinished {
        summary: report.summary(),
        duration: report.duration,
    });
    RunOutcome::Completed(report)
}

/// Attaches session `close_errors` to an `after_all` hook report (or creates a
/// synthetic teardown report when `after_all` was empty but closing a
/// `before_all` session failed).
fn finalize_after_all_close_errors(
    after_report: &mut Option<HookReport>,
    close_errors: Vec<String>,
    scope: HookScopeKind,
    target: &str,
) {
    if close_errors.is_empty() {
        return;
    }
    match after_report {
        Some(report) => {
            if report.status == CaseStatus::Passed {
                report.status = CaseStatus::Error;
                report.error = Some(Problem {
                    kind: ProblemKind::Environment,
                    message: close_error_message(&close_errors),
                });
            }
            report.close_errors = close_errors;
        }
        None => {
            let message = close_error_message(&close_errors);
            *after_report = Some(HookReport {
                scope,
                target: target.to_string(),
                phase: HookPhase::AfterAll,
                status: CaseStatus::Error,
                duration: Duration::ZERO,
                steps: Vec::new(),
                error: Some(Problem {
                    kind: ProblemKind::Environment,
                    message,
                }),
                close_errors,
            });
        }
    }
}

/// Runs one `before_all` or `after_all` hook step list against a scope's
/// variables and sessions.
///
/// `BeforeAll` stops on the first non-optional failure or cancellation (marking
/// remaining steps `Skipped`), while `AfterAll` always runs every teardown step
/// even after cancellation or earlier cleanup failures, preserving the first
/// problem.
#[allow(
    clippy::too_many_arguments,
    reason = "scope hook execution carries scope metadata, mutable vars/saved/sessions, registry, secrets, and optional cancellation"
)]
fn run_hook_block(
    scope: HookScopeKind,
    target: &str,
    phase: HookPhase,
    steps_def: &[Step],
    vars: &mut BTreeMap<String, String>,
    mut saved_out: Option<&mut BTreeMap<String, String>>,
    sessions: &mut Sessions,
    registry: &Registry,
    secrets: &Mutex<&mut Secrets>,
    cancel: Option<&CancelToken>,
) -> HookReport {
    let started = Instant::now();
    let stop_on_failure = phase == HookPhase::BeforeAll;
    let ctx = StepContext {
        case_index: 0,
        case_name: target,
        total_steps: steps_def.len(),
        registry,
        bus: None,
        secrets,
        cancel,
        failure_handler: None,
    };

    let mut step_reports = Vec::with_capacity(steps_def.len());
    let mut first_problem: Option<Problem> = None;

    for (position, step) in steps_def.iter().enumerate() {
        if stop_on_failure
            && first_problem.is_none()
            && cancel.is_some_and(CancelToken::is_cancelled)
        {
            first_problem = Some(interrupted_problem());
        }
        if stop_on_failure && first_problem.is_some() {
            step_reports.push(skipped_step_report(&step.action));
            continue;
        }
        let mut no_observations = Vec::new();
        let (report, problem) = run_one_step(
            &ctx,
            position,
            step,
            vars,
            &mut no_observations,
            sessions,
            None,
        );
        if problem.is_none()
            && let Some(out) = saved_out.as_deref_mut()
        {
            for saved in &step.save {
                if let Some(raw) = vars.get(&saved.name) {
                    out.insert(saved.name.clone(), raw.clone());
                }
            }
        }
        if first_problem.is_none()
            && let Some(problem) = problem
        {
            first_problem = Some(problem);
        }
        step_reports.push(report);
    }

    let status = match first_problem.as_ref().map(|problem| problem.kind) {
        None => CaseStatus::Passed,
        Some(ProblemKind::Assertion) => CaseStatus::Failed,
        Some(_) => CaseStatus::Error,
    };

    HookReport {
        scope,
        target: target.to_string(),
        phase,
        status,
        duration: started.elapsed(),
        steps: step_reports,
        error: first_problem,
        close_errors: Vec::new(),
    }
}

/// Per-case lifecycle hooks inherited from enclosing project and file scopes.
#[derive(Clone, Copy)]
struct CaseHooks<'a> {
    inherited_saved: &'a BTreeMap<String, String>,
    project_before_each: &'a [Step],
    file_before_each: &'a [Step],
    file_after_each: &'a [Step],
    project_after_each: &'a [Step],
}

impl<'a> CaseHooks<'a> {
    fn empty(empty_map: &'a BTreeMap<String, String>) -> Self {
        Self {
            inherited_saved: empty_map,
            project_before_each: &[],
            file_before_each: &[],
            file_after_each: &[],
            project_after_each: &[],
        }
    }
}

fn skipped_step_report(action: &str) -> StepReport {
    StepReport {
        name: action.to_string(),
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
    }
}

/// What every worker produces and one thread reads after the scope.
struct Collected {
    /// One slot per selected case, filled at the case's discovery position.
    reports: Vec<Option<CaseReport>>,
    /// Bundles that could not be written, with the position of their case.
    bundle_errors: Vec<(usize, String)>,
}

impl Collected {
    fn new(cases: usize) -> Self {
        Self {
            reports: vec![None; cases],
            bundle_errors: Vec::new(),
        }
    }
}

/// The index of the next case to run, or `None` once every case was taken.
fn take_next(next: &AtomicUsize, total: usize) -> Option<usize> {
    let index = next.fetch_add(1, Ordering::Relaxed);
    (index < total).then_some(index)
}

/// Locks a mutex even when another thread panicked while holding it.
///
/// The state behind these locks is the report slots, the bundle writer and the
/// secret values; a panic has no bearing on any of them, and a second panic
/// would replace the run's result.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The two independent bundle writers of a run.
struct BundleWriters<'a> {
    failures: Option<&'a Mutex<&'a mut FailureBundles>>,
    record: Option<&'a Mutex<&'a mut FailureBundles>>,
    trace_steps: bool,
}

/// Returns whether a finished case error is caused by invalid input and should
/// never be retried under `--retries`.
fn is_non_retryable(report: &CaseReport) -> bool {
    if report
        .error
        .as_ref()
        .is_some_and(|problem| problem.kind == ProblemKind::InvalidInput)
    {
        return true;
    }
    report
        .before_each
        .iter()
        .chain(&report.steps)
        .chain(&report.finally)
        .chain(&report.after_each)
        .filter(|step| step.status != StepStatus::Skipped)
        .any(|step| {
            step.error
                .as_ref()
                .is_some_and(|problem| problem.kind == ProblemKind::InvalidInput)
        })
}

/// Runs one selected case (retrying after full teardown when `retries > 0`)
/// and stores its report at its own position.
#[allow(
    clippy::too_many_arguments,
    reason = "worker dispatch carries independent writers, shared collectors, cancellation, retry, and bail controls"
)]
fn run_one(
    index: usize,
    worker_id: usize,
    worker_total: usize,
    loaded: &LoadedCase,
    registry: &Registry,
    bus: &EventBus,
    writers: BundleWriters<'_>,
    collected: &Mutex<Collected>,
    secrets: &Mutex<&mut Secrets>,
    cancel: &CancelToken,
    retries: usize,
    bail_flag: Option<&AtomicBool>,
    failure_handler: Option<&dyn FailureHandler>,
    completion_sink: Option<&dyn CaseCompletionSink>,
) {
    let empty_saved = BTreeMap::new();
    run_one_with_hooks(
        index,
        index,
        worker_id,
        worker_total,
        loaded,
        CaseHooks::empty(&empty_saved),
        registry,
        bus,
        writers,
        collected,
        secrets,
        cancel,
        retries,
        bail_flag,
        failure_handler,
        completion_sink,
    );
}

#[allow(
    clippy::too_many_arguments,
    reason = "worker dispatch carries local/global positions, worker slot isolation, lifecycle hooks, writers, collectors, cancellation, retry, and bail controls"
)]
fn run_one_with_hooks(
    slot_index: usize,
    global_index: usize,
    worker_id: usize,
    worker_total: usize,
    loaded: &LoadedCase,
    hooks: CaseHooks<'_>,
    registry: &Registry,
    bus: &EventBus,
    writers: BundleWriters<'_>,
    collected: &Mutex<Collected>,
    secrets: &Mutex<&mut Secrets>,
    cancel: &CancelToken,
    retries: usize,
    bail_flag: Option<&AtomicBool>,
    failure_handler: Option<&dyn FailureHandler>,
    completion_sink: Option<&dyn CaseCompletionSink>,
) {
    bus.emit(Event::CaseStarted {
        case: global_index,
        name: loaded.case.name.clone(),
    });
    let case_started = Instant::now();
    let max_attempts = retries.saturating_add(1);
    let mut attempt = 0usize;
    let mut final_run: Option<CaseRun> = None;

    while attempt < max_attempts {
        attempt += 1;
        let run = run_case_with_hooks(
            global_index,
            worker_id,
            worker_total,
            loaded,
            hooks,
            registry,
            bus,
            secrets,
            writers.failures.is_some(),
            writers.record.is_some(),
            writers.trace_steps,
            cancel,
            failure_handler,
        );
        let should_retry = attempt < max_attempts
            && run.report.status != CaseStatus::Passed
            && !cancel.is_cancelled()
            && !is_non_retryable(&run.report);
        final_run = Some(run);
        if !should_retry {
            break;
        }
    }

    let Some(CaseRun {
        mut report,
        evidence,
        step_traces,
    }) = final_run
    else {
        return;
    };
    report.attempts = attempt;
    report.flaky = attempt > 1 && report.status == CaseStatus::Passed;
    if attempt > 1 {
        report.duration = case_started.elapsed();
    }

    if report.status != CaseStatus::Passed
        && let Some(writer) = writers.failures
    {
        // The bundle writer keeps one run directory and a staging counter, so
        // the workers take turns. The case directories themselves already
        // differ by position, so nothing else is shared.
        let mut writer = lock(writer);
        let secrets = lock(secrets);
        match writer.write_with_source(
            global_index,
            &report,
            loaded.source_yaml.as_deref(),
            &secrets,
            &evidence,
            &[],
        ) {
            Ok(directory) => report.bundle = Some(directory),
            Err(message) => lock(collected).bundle_errors.push((slot_index, message)),
        }
    }
    if let Some(writer) = writers.record {
        // A recording writer has one directory and a staging counter too, so
        // its workers take turns the same way.
        let mut writer = lock(writer);
        let secrets = lock(secrets);
        if let Err(message) = writer.write_with_source(
            global_index,
            &report,
            loaded.source_yaml.as_deref(),
            &secrets,
            &evidence,
            &step_traces,
        ) {
            lock(collected).bundle_errors.push((slot_index, message));
        }
    }
    if let Some(sink) = completion_sink {
        let secrets = lock(secrets);
        if let Err(message) =
            sink.on_case_completed(loaded, &report, &secrets, cancel.is_cancelled())
        {
            lock(collected).bundle_errors.push((slot_index, message));
        }
    }
    if report.status != CaseStatus::Passed
        && !cancel.is_cancelled()
        && let Some(flag) = bail_flag
    {
        flag.store(true, Ordering::Release);
    }
    bus.emit(Event::CaseFinished {
        case: global_index,
        name: report.name.clone(),
        status: report.status,
        duration: report.duration,
    });
    lock(collected).reports[slot_index] = Some(report);
}

/// Lightweight source location reference shared by case, file, and project
/// preflight checks.
#[derive(Clone, Copy)]
struct SourceRef<'a> {
    path: &'a Path,
    source_yaml: Option<&'a str>,
}

impl<'a> SourceRef<'a> {
    fn of_case(loaded: &'a LoadedCase) -> Self {
        Self {
            path: &loaded.path,
            source_yaml: loaded.source_yaml.as_deref(),
        }
    }
}

fn step_hint(registry: &Registry) -> String {
    let names = registry.names();
    if names.is_empty() {
        "no steps are registered; build with a driver feature enabled".to_string()
    } else {
        format!(
            "registered steps: {}",
            names
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// Checks everything that must hold before any case runs.
///
/// `da lint` calls the same function, so a case that lint accepts is a case
/// the runner would not reject. Validation does not execute a step.
pub fn preflight(
    cases: &[LoadedCase],
    registry: &Registry,
    secrets: &mut Secrets,
) -> Vec<CaseError> {
    let hint = step_hint(registry);
    let mut errors = Vec::new();

    for loaded in cases {
        let mut vars = loaded.case.vars.clone();
        define_runtime_var_placeholders(&mut vars);
        check_loaded_case(loaded, &mut vars, registry, secrets, &hint, &mut errors);
    }

    errors
}

/// Checks every step, variable reference, and hook across all 3 tiers
/// (`project.before_all` -> `file.before_all` -> `project.before_each` ->
/// `file.before_each` -> `case.{observe, on_overlay, steps, finally}` ->
/// `file.after_each` -> `project.after_each` -> `file.after_all` ->
/// `project.after_all`) before execution begins.
pub fn preflight_scopes(
    scopes: &[ProjectScope],
    registry: &Registry,
    secrets: &mut Secrets,
) -> Vec<CaseError> {
    let hint = step_hint(registry);
    let mut raw_errors = Vec::new();

    for project in scopes {
        let project_src = SourceRef {
            path: &project.source_file,
            source_yaml: None,
        };
        let mut project_vars = project.vars.clone();
        let mut project_saved = BTreeMap::new();
        for (index, step) in project.hooks.before_all.iter().enumerate() {
            let label = format!("before_all step {}", index + 1);
            check_step(
                project_src,
                &label,
                step,
                registry,
                &mut project_vars,
                secrets,
                &hint,
                &mut raw_errors,
            );
            for saved in &step.save {
                project_saved.insert(saved.name.clone(), format!("${{{}}}", saved.name));
            }
        }

        for file in &project.files {
            let file_src = SourceRef {
                path: &file.path,
                source_yaml: file.source_yaml.as_deref(),
            };
            let mut file_vars = file.vars.clone();
            file_vars.extend(project_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
            let mut file_saved = BTreeMap::new();
            for (index, step) in file.hooks.before_all.iter().enumerate() {
                let label = format!("before_all step {}", index + 1);
                check_step(
                    file_src,
                    &label,
                    step,
                    registry,
                    &mut file_vars,
                    secrets,
                    &hint,
                    &mut raw_errors,
                );
                for saved in &step.save {
                    file_saved.insert(saved.name.clone(), format!("${{{}}}", saved.name));
                }
            }

            for loaded in &file.cases {
                let mut vars = loaded.case.vars.clone();
                vars.extend(project_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
                vars.extend(file_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
                define_runtime_var_placeholders(&mut vars);

                for (index, step) in project.hooks.before_each.iter().enumerate() {
                    let label = format!("before_each step {}", index + 1);
                    check_step(
                        project_src,
                        &label,
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &hint,
                        &mut raw_errors,
                    );
                }
                for (index, step) in file.hooks.before_each.iter().enumerate() {
                    let label = format!("before_each step {}", index + 1);
                    check_step(
                        file_src,
                        &label,
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &hint,
                        &mut raw_errors,
                    );
                }

                check_loaded_case(loaded, &mut vars, registry, secrets, &hint, &mut raw_errors);

                for (index, step) in file.hooks.after_each.iter().enumerate() {
                    let label = format!("after_each step {}", index + 1);
                    check_step(
                        file_src,
                        &label,
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &hint,
                        &mut raw_errors,
                    );
                }
                for (index, step) in project.hooks.after_each.iter().enumerate() {
                    let label = format!("after_each step {}", index + 1);
                    check_step(
                        project_src,
                        &label,
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &hint,
                        &mut raw_errors,
                    );
                }
            }

            for (index, step) in file.hooks.after_all.iter().enumerate() {
                let label = format!("after_all step {}", index + 1);
                check_step(
                    file_src,
                    &label,
                    step,
                    registry,
                    &mut file_vars,
                    secrets,
                    &hint,
                    &mut raw_errors,
                );
            }
        }

        for (index, step) in project.hooks.after_all.iter().enumerate() {
            let label = format!("after_all step {}", index + 1);
            check_step(
                project_src,
                &label,
                step,
                registry,
                &mut project_vars,
                secrets,
                &hint,
                &mut raw_errors,
            );
        }
    }

    let mut seen = BTreeSet::new();
    let mut errors = Vec::with_capacity(raw_errors.len());
    for error in raw_errors {
        if seen.insert((error.file.clone(), error.message.clone())) {
            errors.push(error);
        }
    }
    errors
}

fn check_loaded_case(
    loaded: &LoadedCase,
    vars: &mut BTreeMap<String, String>,
    registry: &Registry,
    secrets: &mut Secrets,
    hint: &str,
    errors: &mut Vec<CaseError>,
) {
    let src = SourceRef::of_case(loaded);
    // Observations are declared before the steps and resolve when the case
    // starts, so they are checked first against the pre-step variables.
    for observation in &loaded.case.observe {
        if let Err(error) = check_observation(src, observation, registry, vars, secrets) {
            errors.push(error);
        }
    }
    // `on_overlay` rules may trigger on any main step (including step 1), so
    // they validate against the case's initial variables only.
    for rule in &loaded.case.on_overlay {
        let mut rule_vars = vars.clone();
        check_step(
            src,
            &format!("on_overlay `{}` when", rule.name),
            &rule.when,
            registry,
            &mut rule_vars,
            secrets,
            hint,
            errors,
        );
        for (step_index, step) in rule.do_steps.iter().enumerate() {
            check_step(
                src,
                &format!("on_overlay `{}` do step {}", rule.name, step_index + 1),
                step,
                registry,
                &mut rule_vars,
                secrets,
                hint,
                errors,
            );
        }
    }
    for (index, step) in loaded.case.steps.iter().enumerate() {
        let label = format!("step {}", index + 1);
        check_step(src, &label, step, registry, vars, secrets, hint, errors);
    }
    for (index, step) in loaded.case.finally.iter().enumerate() {
        let label = format!("finally step {}", index + 1);
        check_step(src, &label, step, registry, vars, secrets, hint, errors);
    }
}

/// Every warning the registry reports for `cases`.
///
/// Warnings share discovery and interpolation with [`preflight`] but never make
/// a case invalid: a case is still rejected only by [`preflight`]. `da lint`
/// calls both and prints the warnings beside its result, so a step that is valid
/// but fragile can say so without failing CI.
pub fn preflight_warnings(
    cases: &[LoadedCase],
    registry: &Registry,
    secrets: &mut Secrets,
) -> Vec<CaseWarning> {
    let mut warnings = Vec::new();
    for loaded in cases {
        let mut vars = loaded.case.vars.clone();
        define_runtime_var_placeholders(&mut vars);
        check_loaded_case_warnings(loaded, &mut vars, registry, secrets, &mut warnings);
    }
    warnings
}

/// Every warning the registry reports across all 3 lifecycle tiers.
pub fn preflight_warnings_scopes(
    scopes: &[ProjectScope],
    registry: &Registry,
    secrets: &mut Secrets,
) -> Vec<CaseWarning> {
    let mut raw_warnings = Vec::new();

    for project in scopes {
        let project_src = SourceRef {
            path: &project.source_file,
            source_yaml: None,
        };
        let mut project_vars = project.vars.clone();
        let mut project_saved = BTreeMap::new();
        for (index, step) in project.hooks.before_all.iter().enumerate() {
            check_step_warnings(
                project_src,
                &format!("before_all step {}", index + 1),
                step,
                registry,
                &mut project_vars,
                secrets,
                &mut raw_warnings,
            );
            for saved in &step.save {
                project_saved.insert(saved.name.clone(), format!("${{{}}}", saved.name));
            }
        }

        for file in &project.files {
            let file_src = SourceRef {
                path: &file.path,
                source_yaml: file.source_yaml.as_deref(),
            };
            let mut file_vars = file.vars.clone();
            file_vars.extend(project_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
            let mut file_saved = BTreeMap::new();
            for (index, step) in file.hooks.before_all.iter().enumerate() {
                check_step_warnings(
                    file_src,
                    &format!("before_all step {}", index + 1),
                    step,
                    registry,
                    &mut file_vars,
                    secrets,
                    &mut raw_warnings,
                );
                for saved in &step.save {
                    file_saved.insert(saved.name.clone(), format!("${{{}}}", saved.name));
                }
            }

            for loaded in &file.cases {
                let mut vars = loaded.case.vars.clone();
                vars.extend(project_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
                vars.extend(file_saved.iter().map(|(k, v)| (k.clone(), v.clone())));
                define_runtime_var_placeholders(&mut vars);

                for (index, step) in project.hooks.before_each.iter().enumerate() {
                    check_step_warnings(
                        project_src,
                        &format!("before_each step {}", index + 1),
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &mut raw_warnings,
                    );
                }
                for (index, step) in file.hooks.before_each.iter().enumerate() {
                    check_step_warnings(
                        file_src,
                        &format!("before_each step {}", index + 1),
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &mut raw_warnings,
                    );
                }

                check_loaded_case_warnings(loaded, &mut vars, registry, secrets, &mut raw_warnings);

                for (index, step) in file.hooks.after_each.iter().enumerate() {
                    check_step_warnings(
                        file_src,
                        &format!("after_each step {}", index + 1),
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &mut raw_warnings,
                    );
                }
                for (index, step) in project.hooks.after_each.iter().enumerate() {
                    check_step_warnings(
                        project_src,
                        &format!("after_each step {}", index + 1),
                        step,
                        registry,
                        &mut vars,
                        secrets,
                        &mut raw_warnings,
                    );
                }
            }

            for (index, step) in file.hooks.after_all.iter().enumerate() {
                check_step_warnings(
                    file_src,
                    &format!("after_all step {}", index + 1),
                    step,
                    registry,
                    &mut file_vars,
                    secrets,
                    &mut raw_warnings,
                );
            }
        }

        for (index, step) in project.hooks.after_all.iter().enumerate() {
            check_step_warnings(
                project_src,
                &format!("after_all step {}", index + 1),
                step,
                registry,
                &mut project_vars,
                secrets,
                &mut raw_warnings,
            );
        }
    }

    let mut seen = BTreeSet::new();
    let mut warnings = Vec::with_capacity(raw_warnings.len());
    for warning in raw_warnings {
        if seen.insert((warning.file.clone(), warning.message.clone())) {
            warnings.push(warning);
        }
    }
    warnings
}

fn check_loaded_case_warnings(
    loaded: &LoadedCase,
    vars: &mut BTreeMap<String, String>,
    registry: &Registry,
    secrets: &mut Secrets,
    warnings: &mut Vec<CaseWarning>,
) {
    let src = SourceRef::of_case(loaded);
    for rule in &loaded.case.on_overlay {
        let mut rule_vars = vars.clone();
        check_step_warnings(
            src,
            &format!("on_overlay `{}` when", rule.name),
            &rule.when,
            registry,
            &mut rule_vars,
            secrets,
            warnings,
        );
        for (step_index, step) in rule.do_steps.iter().enumerate() {
            check_step_warnings(
                src,
                &format!("on_overlay `{}` do step {}", rule.name, step_index + 1),
                step,
                registry,
                &mut rule_vars,
                secrets,
                warnings,
            );
        }
    }
    for (index, step) in loaded.case.steps.iter().enumerate() {
        check_step_warnings(
            src,
            &format!("step {}", index + 1),
            step,
            registry,
            vars,
            secrets,
            warnings,
        );
    }
    for (index, step) in loaded.case.finally.iter().enumerate() {
        check_step_warnings(
            src,
            &format!("finally step {}", index + 1),
            step,
            registry,
            vars,
            secrets,
            warnings,
        );
    }
}

/// Collects the warnings of one step, keeping its `save` names visible to the
/// steps after it exactly like [`check_step`] does.
fn check_step_warnings(
    src: SourceRef<'_>,
    label: &str,
    step: &Step,
    registry: &Registry,
    vars: &mut BTreeMap<String, String>,
    secrets: &mut Secrets,
    warnings: &mut Vec<CaseWarning>,
) {
    // A step whose arguments do not resolve, or do not satisfy its own
    // contract, already reported an error. Warning about it would only repeat
    // the same case twice.
    if let Ok(args) = case::interpolate(&step.args, vars, secrets)
        && let Some(definition) = registry.get(&step.action)
        && definition.validate(&args).is_ok()
    {
        for warning in definition.lint_warnings(&args) {
            warnings.push(CaseWarning {
                file: src.path.to_path_buf(),
                message: render_at(
                    src,
                    step.args_location,
                    format!("{label}: `{}` {warning}", step.action),
                ),
            });
        }
    }
    for saved in &step.save {
        vars.insert(saved.name.clone(), format!("${{{}}}", saved.name));
    }
}

#[allow(clippy::too_many_arguments)] // Preflight helper threads the shared validation inputs without duplicating hook, `steps`, and `finally` checks.
fn check_step(
    src: SourceRef<'_>,
    label: &str,
    step: &Step,
    registry: &Registry,
    vars: &mut BTreeMap<String, String>,
    secrets: &mut Secrets,
    hint: &str,
    errors: &mut Vec<CaseError>,
) {
    match case::interpolate(&step.args, vars, secrets) {
        Err(error) => errors.push(positioned(
            src,
            step.location_of(&error.pointer),
            format!("{label}: {}", error.message),
        )),
        Ok(args) => match registry.get(&step.action) {
            None => errors.push(positioned(
                src,
                step.location,
                format!(
                    "{label}: `{}` is not a registered step; {hint}",
                    step.action
                ),
            )),
            Some(definition) => {
                if let Err(error) = definition.validate_step(&args) {
                    let (kind, message) = match error {
                        StepError::InvalidArguments(message) | StepError::Execution(message) => {
                            (CaseErrorKind::InvalidInput, message)
                        }
                        StepError::Environment(message) => (CaseErrorKind::Environment, message),
                        StepError::Timeout(message) => (CaseErrorKind::Timeout, message),
                    };
                    // Arguments are validated as one mapping, so the
                    // mapping start is the node the message names.
                    errors.push(positioned_with_kind(
                        src,
                        step.args_location,
                        format!("{label}: `{}` {message}", step.action),
                        kind,
                    ));
                }
                if step.retry.is_some()
                    && let Err(message) = definition.check_retry(&args)
                {
                    errors.push(positioned(
                        src,
                        step.retry_location,
                        format!("{label}: `{}` {message}", step.action),
                    ));
                }
            }
        },
    }
    for saved in &step.save {
        vars.insert(saved.name.clone(), format!("${{{}}}", saved.name));
    }
}

/// The names an unknown observer message can offer.
fn observer_hint(registry: &Registry) -> String {
    let names = registry.observer_names();
    if names.is_empty() {
        "no observers are registered; build with a feature that provides one".to_string()
    } else {
        format!(
            "registered observers: {}",
            names
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// Checks one declared observation: its arguments expand, its observer exists
/// and its arguments satisfy that observer.
///
/// Every message points at the node in the case file it belongs to, because the
/// parser kept the location and the user has to edit it there.
fn check_observation(
    src: SourceRef<'_>,
    observation: &Observation,
    registry: &Registry,
    vars: &BTreeMap<String, String>,
    secrets: &mut Secrets,
) -> Result<(), CaseError> {
    let name = &observation.name;
    let args = case::interpolate(&observation.args, vars, secrets).map_err(|error| {
        positioned(
            src,
            observation.args_location,
            format!("observation `{name}`: {}", error.message),
        )
    })?;
    let Some(definition) = registry.observer(&observation.kind) else {
        return Err(positioned(
            src,
            observation.location,
            format!(
                "observation `{name}`: `{}` is not a registered observer; {}",
                observation.kind,
                observer_hint(registry)
            ),
        ));
    };
    definition.validate(&args).map_err(|message| {
        positioned(
            src,
            observation.args_location,
            format!("observation `{name}`: `{}` {message}", observation.kind),
        )
    })
}

/// Renders a message at the place in the file it belongs to.
fn render_at(src: SourceRef<'_>, location: Location, message: String) -> String {
    if let Some(text) = src.source_yaml {
        if location.line() == 0 && location.column() == 0 {
            return message;
        }
        return case::render_problem(text, location, message);
    }
    match std::fs::read_to_string(src.path) {
        Ok(text) => case::render_problem(&text, location, message),
        Err(_) => format!(
            "line {} column {}: {message}",
            location.line(),
            location.column()
        ),
    }
}

/// Renders one case error at the place in the file it belongs to.
fn positioned(src: SourceRef<'_>, location: Location, message: String) -> CaseError {
    positioned_with_kind(src, location, message, CaseErrorKind::InvalidInput)
}

fn positioned_with_kind(
    src: SourceRef<'_>,
    location: Location,
    message: String,
    kind: CaseErrorKind,
) -> CaseError {
    CaseError {
        file: src.path.to_path_buf(),
        message: render_at(src, location, message),
        kind,
    }
}

/// One case's report and the evidence its sessions returned.
struct CaseRun {
    report: CaseReport,
    evidence: Vec<SessionEvidence>,
    step_traces: Vec<StepTrace>,
}

fn interrupted_problem() -> Problem {
    Problem {
        kind: ProblemKind::Execution,
        message: "run interrupted by signal".to_string(),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "per-case execution carries lifecycle hooks, evidence flags, cancellation token, and optional failure handler"
)]
fn run_case_with_hooks(
    index: usize,
    worker_id: usize,
    worker_total: usize,
    loaded: &LoadedCase,
    hooks: CaseHooks<'_>,
    registry: &Registry,
    bus: &EventBus,
    secrets: &Mutex<&mut Secrets>,
    collect_failure_evidence: bool,
    collect_passing_evidence: bool,
    collect_step_evidence: bool,
    cancel: &CancelToken,
    failure_handler: Option<&dyn FailureHandler>,
) -> CaseRun {
    let started = Instant::now();
    let mut vars = loaded.case.vars.clone();
    inject_runtime_vars(&mut vars, worker_id, worker_total, index);
    vars.extend(
        hooks
            .inherited_saved
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    // One set of resources belongs to this case and to no other. It is created
    // here, on the worker that runs the case, so `--jobs` cannot share it.
    let mut sessions = Sessions::new();
    if let Some(directory) = loaded.path.parent() {
        sessions.set_base_directory(directory);
    }

    let before_total = hooks.project_before_each.len() + hooks.file_before_each.len();
    let mut before_each_reports = Vec::with_capacity(before_total);
    let mut steps = Vec::with_capacity(loaded.case.steps.len());
    let mut step_traces = Vec::new();
    let mut stopped: Option<Problem> = None;

    let before_ctx = StepContext {
        case_index: index,
        case_name: &loaded.case.name,
        total_steps: before_total,
        registry,
        bus: Some(bus),
        secrets,
        cancel: Some(cancel),
        failure_handler: None,
    };

    // 1. Project `before_each` (entered immediately so `project.after_each`
    //    unwinds even if `project.before_each` fails partway through).
    let mut next_step_idx = 0usize;
    let mut no_obs_before = Vec::new();
    for step in hooks.project_before_each {
        if stopped.is_none() && cancel.is_cancelled() {
            stopped = Some(interrupted_problem());
        }
        if stopped.is_some() {
            before_each_reports.push(skipped_step_report(&step.action));
            next_step_idx += 1;
            continue;
        }
        let (report, problem) = run_one_step(
            &before_ctx,
            next_step_idx,
            step,
            &mut vars,
            &mut no_obs_before,
            &mut sessions,
            None,
        );
        if let Some(problem) = problem {
            stopped = Some(problem);
        }
        before_each_reports.push(report);
        next_step_idx += 1;
    }

    // 2. File `before_each` (entered only if `project.before_each` succeeded).
    let entered_file_each = stopped.is_none() && !cancel.is_cancelled();
    for step in hooks.file_before_each {
        if entered_file_each && stopped.is_none() && cancel.is_cancelled() {
            stopped = Some(interrupted_problem());
        }
        if !entered_file_each || stopped.is_some() {
            before_each_reports.push(skipped_step_report(&step.action));
            next_step_idx += 1;
            continue;
        }
        let (report, problem) = run_one_step(
            &before_ctx,
            next_step_idx,
            step,
            &mut vars,
            &mut no_obs_before,
            &mut sessions,
            None,
        );
        if let Some(problem) = problem {
            stopped = Some(problem);
        }
        before_each_reports.push(report);
        next_step_idx += 1;
    }

    // 3. Case body (`observe` -> `steps` -> `finally`), entered only when both
    //    `project.before_each` and `file.before_each` passed.
    let entered_case_body = stopped.is_none();
    let mut observations = if entered_case_body {
        match create_observations(&loaded.case.observe, registry, &vars, secrets) {
            Ok(observations) => observations,
            Err(problem) => {
                stopped = Some(problem);
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let ctx = StepContext {
        case_index: index,
        case_name: &loaded.case.name,
        total_steps: loaded.case.steps.len(),
        registry,
        bus: Some(bus),
        secrets,
        cancel: Some(cancel),
        failure_handler,
    };
    let cleanup_ctx = StepContext {
        case_index: index,
        case_name: &loaded.case.name,
        total_steps: loaded.case.finally.len()
            + hooks.file_after_each.len()
            + hooks.project_after_each.len(),
        registry,
        bus: Some(bus),
        secrets,
        // Cleanup steps (`finally`, `after_each`) must run even after the
        // first Ctrl+C so teardown releases external state cleanly before
        // sessions close.
        cancel: None,
        failure_handler: None,
    };

    let mut overlay_counts = vec![0usize; loaded.case.on_overlay.len()];

    for (position, step) in loaded.case.steps.iter().enumerate() {
        if stopped.is_none() && cancel.is_cancelled() {
            stopped = Some(interrupted_problem());
        }
        if stopped.is_some() {
            steps.push(skipped_step_report(&step.action));
            next_step_idx += 1;
            continue;
        }

        let overlay_state = (!loaded.case.on_overlay.is_empty()).then_some((
            loaded.case.on_overlay.as_slice(),
            overlay_counts.as_mut_slice(),
        ));
        let (report, problem) = run_one_step(
            &ctx,
            next_step_idx,
            step,
            &mut vars,
            &mut observations,
            &mut sessions,
            overlay_state,
        );
        if collect_step_evidence {
            let captured = sessions.collect_step_evidence();
            if !captured.is_empty() {
                step_traces.push(StepTrace {
                    phase: StepPhase::Steps,
                    index: position,
                    evidence: captured,
                });
            }
        }
        if let Some(problem) = problem {
            stopped = Some(problem);
        }
        steps.push(report);
        next_step_idx += 1;
    }

    // Lock in the failure scene before `finally` / `after_each` run whenever
    // `before_each` or main `steps` did not pass and evidence will be written:
    // cleanup actions must never overwrite the original failure state.
    let main_failed = stopped.is_some();
    let mut evidence = if main_failed && (collect_failure_evidence || collect_passing_evidence) {
        Some(sessions.collect_evidence())
    } else {
        None
    };

    let mut finally_reports = Vec::with_capacity(loaded.case.finally.len());
    let mut cleanup_error: Option<Problem> = None;
    if entered_case_body {
        for (position, step) in loaded.case.finally.iter().enumerate() {
            let (report, problem) = run_one_step(
                &cleanup_ctx,
                next_step_idx,
                step,
                &mut vars,
                &mut observations,
                &mut sessions,
                None,
            );
            if collect_step_evidence {
                let captured = sessions.collect_step_evidence();
                if !captured.is_empty() {
                    step_traces.push(StepTrace {
                        phase: StepPhase::Finally,
                        index: position,
                        evidence: captured,
                    });
                }
            }
            if cleanup_error.is_none()
                && let Some(problem) = problem
            {
                cleanup_error = Some(problem);
            }
            finally_reports.push(report);
            next_step_idx += 1;
        }
    } else {
        for step in &loaded.case.finally {
            finally_reports.push(skipped_step_report(&step.action));
            next_step_idx += 1;
        }
    }

    // 4. Reverse per-case teardown: `file.after_each` (only if file-case scope
    //    was entered), then `project.after_each` (always entered).
    let mut after_each_reports =
        Vec::with_capacity(hooks.file_after_each.len() + hooks.project_after_each.len());
    let mut no_obs_after = Vec::new();
    if entered_file_each {
        for step in hooks.file_after_each {
            let (report, problem) = run_one_step(
                &cleanup_ctx,
                next_step_idx,
                step,
                &mut vars,
                &mut no_obs_after,
                &mut sessions,
                None,
            );
            if cleanup_error.is_none()
                && let Some(problem) = problem
            {
                cleanup_error = Some(problem);
            }
            after_each_reports.push(report);
            next_step_idx += 1;
        }
    } else {
        for step in hooks.file_after_each {
            after_each_reports.push(skipped_step_report(&step.action));
            next_step_idx += 1;
        }
    }
    for step in hooks.project_after_each {
        let (report, problem) = run_one_step(
            &cleanup_ctx,
            next_step_idx,
            step,
            &mut vars,
            &mut no_obs_after,
            &mut sessions,
            None,
        );
        if cleanup_error.is_none()
            && let Some(problem) = problem
        {
            cleanup_error = Some(problem);
        }
        after_each_reports.push(report);
        next_step_idx += 1;
    }

    // When main `steps` passed, evidence could not be captured before teardown;
    // collect it after `finally`/`after_each` if a cleanup step failed or
    // `--record` asks for every case, right before sessions close.
    let mut error = stopped.or(cleanup_error);
    let status_before_close = match error.as_ref().map(|problem| problem.kind) {
        None => CaseStatus::Passed,
        Some(ProblemKind::Assertion) => CaseStatus::Failed,
        Some(_) => CaseStatus::Error,
    };
    let evidence = evidence.take().unwrap_or_else(|| {
        if (collect_failure_evidence && status_before_close != CaseStatus::Passed)
            || collect_passing_evidence
        {
            sessions.collect_evidence()
        } else {
            Vec::new()
        }
    });

    let local_only_reason = sessions.local_only_reason();
    let local_only = local_only_reason.is_some();

    // Every session belongs to this case and is closed here, whatever path the
    // case took. `close_all` removes a session before closing it, so a failing
    // close cannot be attempted twice.
    let close_errors = sessions.close_all();

    let mut status = status_before_close;
    // A case that already failed or errored keeps its own verdict; the close
    // errors are attached to the report without replacing the problem. A case
    // that would otherwise pass becomes an environment error, because a
    // resource that could not be released is an environment problem, not a
    // test result.
    if !close_errors.is_empty() && status == CaseStatus::Passed {
        status = CaseStatus::Error;
        error = Some(Problem {
            kind: ProblemKind::Environment,
            message: close_error_message(&close_errors),
        });
    }

    CaseRun {
        report: CaseReport {
            file: loaded.path.clone(),
            case_sha256: loaded.case_sha256.clone(),
            name: loaded.case.name.clone(),
            project: loaded.case.project.clone(),
            suite: loaded.case.suite.clone(),
            layer: loaded.case.layer.clone(),
            tags: loaded.case.tags.clone(),
            overridden_vars: loaded.overridden_vars.clone(),
            status,
            duration: started.elapsed(),
            before_each: before_each_reports,
            steps,
            finally: finally_reports,
            after_each: after_each_reports,
            error,
            close_errors,
            bundle: None,
            local_only,
            local_only_reason,
            attempts: 1,
            flaky: false,
        },
        evidence,
        step_traces,
    }
}

/// Shared execution context passed to [`run_one_step`].
struct StepContext<'a, 'b> {
    case_index: usize,
    case_name: &'a str,
    total_steps: usize,
    registry: &'a Registry,
    bus: Option<&'a EventBus>,
    secrets: &'a Mutex<&'b mut Secrets>,
    cancel: Option<&'a CancelToken>,
    failure_handler: Option<&'a dyn FailureHandler>,
}

/// Runs one step from a hook, `steps`, or `finally`, emitting events when inside
/// a case and returning its report plus any non-skipped problem that should
/// affect the scope verdict.
#[allow(
    clippy::too_many_arguments,
    reason = "optional reactive overlay state is threaded only for main steps, never finally or nested overlay handlers"
)]
fn run_one_step(
    ctx: &StepContext<'_, '_>,
    step_index: usize,
    step: &Step,
    vars: &mut BTreeMap<String, String>,
    observations: &mut [ObservationSlot],
    sessions: &mut Sessions,
    mut overlays: Option<(&[OverlayRule], &mut [usize])>,
) -> (StepReport, Option<Problem>) {
    if let Some(bus) = ctx.bus {
        bus.emit(Event::StepStarted {
            case: ctx.case_index,
            step: step_index,
            name: step.action.clone(),
        });
    }
    let step_started = Instant::now();
    let _ = sessions.take_target_bounds();
    let mut report = StepReport {
        name: step.action.clone(),
        status: StepStatus::Passed,
        duration: Duration::ZERO,
        args: None,
        result: None,
        target_bounds: None,
        saved: BTreeMap::new(),
        assertions: Vec::new(),
        healed: false,
        overlays_dismissed: Vec::new(),
        error: None,
    };

    let mut outcome = execute_step(
        step,
        ctx.registry,
        vars,
        ctx.secrets,
        observations,
        sessions,
        ctx.cancel,
        &mut report.args,
        &mut report.saved,
    );

    // 1. Deterministic 0-token reactive `on_overlay` recovery runs first (zero
    //    happy-path overhead because probes run only after a main step fails
    //    with `Execution` or `Timeout`).
    if let Some((rules, counts)) = overlays.as_mut() {
        for _ in 0..MAX_OVERLAY_RECOVERIES_PER_STEP {
            let Err(problem) = &outcome else {
                break;
            };
            if ctx.cancel.is_some_and(CancelToken::is_cancelled)
                || !matches!(problem.kind, ProblemKind::Execution | ProblemKind::Timeout)
            {
                break;
            }
            let Some(dismissal) = try_dismiss_overlay(ctx, rules, counts, vars, sessions) else {
                break;
            };
            let dismissed = dismissal.dismissed;
            report.overlays_dismissed.push(dismissal);
            if ctx.cancel.is_some_and(CancelToken::is_cancelled) {
                outcome = Err(interrupted_problem());
                break;
            }
            if !dismissed {
                break;
            }
            // Clear stale target bounds from overlay dismissal steps before retrying
            // the obstructed main step.
            let _ = sessions.take_target_bounds();
            report.saved.clear();
            outcome = execute_step(
                step,
                ctx.registry,
                vars,
                ctx.secrets,
                observations,
                sessions,
                ctx.cancel,
                &mut report.args,
                &mut report.saved,
            );
        }
    }

    // 2. If the step is still failing after deterministic overlay recovery,
    //    invoke the opt-in failure handler (`--allow-ai --on-failure ai-heal`).
    if let Err(problem) = &outcome
        && matches!(problem.kind, ProblemKind::Execution | ProblemKind::Timeout)
        && !ctx.cancel.is_some_and(CancelToken::is_cancelled)
        && let Some(handler) = ctx.failure_handler
    {
        let fallback_cancel = CancelToken::new();
        let failure_ctx = FailureContext {
            case_name: ctx.case_name,
            step_index,
            total_steps: ctx.total_steps,
            step,
            resolved_args: report.args.as_ref(),
            problem,
            registry: ctx.registry,
            vars,
            cancel: ctx.cancel.unwrap_or(&fallback_cancel),
        };
        match handler.recover(&failure_ctx, sessions, ctx.secrets) {
            Ok(recovery) if recovery.healed => {
                if recovery.step_completed && step.expect.is_empty() && step.save.is_empty() {
                    report.healed = true;
                    outcome = Ok((
                        recovery
                            .result
                            .unwrap_or_else(|| serde_json::json!({"healed": true})),
                        Vec::new(),
                    ));
                } else {
                    let _ = sessions.take_target_bounds();
                    report.saved.clear();
                    let retried = execute_step(
                        step,
                        ctx.registry,
                        vars,
                        ctx.secrets,
                        observations,
                        sessions,
                        ctx.cancel,
                        &mut report.args,
                        &mut report.saved,
                    );
                    match retried {
                        Ok(retried_ok) => {
                            report.healed = true;
                            outcome = Ok(retried_ok);
                        }
                        Err(retry_err) => {
                            if recovery.step_completed
                                && let Some(replacement) = recovery.result
                            {
                                match evaluate_and_save(step, replacement, vars) {
                                    Ok(evaluated) => {
                                        if !evaluated.saved.is_empty() {
                                            let secrets = lock(ctx.secrets);
                                            report.saved =
                                                redact_saved_map(&evaluated.saved, &secrets);
                                        }
                                        report.healed = true;
                                        outcome = Ok((evaluated.result, evaluated.assertions));
                                    }
                                    Err(eval_err) => {
                                        outcome = Err(eval_err);
                                    }
                                }
                            } else {
                                outcome = Err(retry_err);
                            }
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(recovery_problem) => {
                outcome = Err(recovery_problem);
            }
        }
    }

    match outcome {
        Ok((result, assertions)) => {
            let failed = assertions.iter().filter(|item| !item.passed).count();
            if failed == 0 {
                report.status = StepStatus::Passed;
            } else {
                report.status = StepStatus::Failed;
                report.error = Some(Problem {
                    kind: ProblemKind::Assertion,
                    message: format!("{failed} of {} assertions failed", assertions.len()),
                });
            }
            report.result = Some(result);
            report.assertions = assertions;
        }
        Err(problem) => {
            report.status = StepStatus::Error;
            report.error = Some(problem);
        }
    }
    report.target_bounds = sessions
        .take_target_bounds()
        .map(|bounds| lock(ctx.secrets).redact_json(&bounds))
        .filter(|bounds| crate::core::report::validate_target_bounds(bounds).is_ok());

    // An optional step that ran (or could not expand an un-saved variable)
    // is allowed to be absent: it becomes `skipped` and the case continues.
    // The problem stays in the report so a reader still sees why. Only an
    // environment or input error (or cooperative signal interruption) means
    // the case cannot go on.
    let interrupted = ctx.cancel.is_some_and(CancelToken::is_cancelled);
    let skipped = !interrupted && apply_optional_skip(&mut report, step.optional);

    report.duration = step_started.elapsed();
    if let Some(bus) = ctx.bus {
        bus.emit(Event::StepFinished {
            case: ctx.case_index,
            step: step_index,
            name: report.name.clone(),
            status: report.status,
            duration: report.duration,
        });
    }
    let problem = if skipped { None } else { report.error.clone() };
    (report, problem)
}

/// Probes declared `on_overlay` rules in declaration order and executes the
/// first matching rule's `do` steps.
///
/// Returns `None` if no whitelisted rule matches (leaving undeclared errors
/// untouched) or if all rules have exhausted their `max_triggers` budget.
fn try_dismiss_overlay(
    ctx: &StepContext<'_, '_>,
    rules: &[OverlayRule],
    counts: &mut [usize],
    vars: &BTreeMap<String, String>,
    sessions: &mut Sessions,
) -> Option<OverlayDismissal> {
    for (idx, rule) in rules.iter().enumerate() {
        if ctx.cancel.is_some_and(CancelToken::is_cancelled) {
            return None;
        }
        if counts.get(idx).copied().unwrap_or(0) >= rule.max_triggers {
            continue;
        }
        let rule_started = Instant::now();
        let mut probe_vars = vars.clone();
        let mut ignored_args = None;
        let mut ignored_saved = BTreeMap::new();
        let matched = match execute_step(
            &rule.when,
            ctx.registry,
            &mut probe_vars,
            ctx.secrets,
            &mut [],
            sessions,
            ctx.cancel,
            &mut ignored_args,
            &mut ignored_saved,
        ) {
            Ok((_, assertions)) => assertions.iter().all(|item| item.passed),
            Err(_) => false,
        };
        if !matched {
            continue;
        }

        if let Some(count) = counts.get_mut(idx) {
            *count = count.saturating_add(1);
        }

        let mut action_vars = vars.clone();
        for do_step in &rule.do_steps {
            if ctx.cancel.is_some_and(CancelToken::is_cancelled) {
                return Some(OverlayDismissal {
                    rule: rule.name.clone(),
                    dismissed: false,
                    duration: rule_started.elapsed(),
                    error: Some(interrupted_problem().message),
                });
            }
            let mut do_args = None;
            let mut do_saved = BTreeMap::new();
            let step_problem = match execute_step(
                do_step,
                ctx.registry,
                &mut action_vars,
                ctx.secrets,
                &mut [],
                sessions,
                ctx.cancel,
                &mut do_args,
                &mut do_saved,
            ) {
                Ok((_, assertions)) => {
                    let failed = assertions.iter().filter(|item| !item.passed).count();
                    if failed == 0 {
                        None
                    } else {
                        Some(Problem {
                            kind: ProblemKind::Assertion,
                            message: format!(
                                "{}: {failed} of {} assertions failed",
                                do_step.action,
                                assertions.len()
                            ),
                        })
                    }
                }
                Err(problem) => Some(problem),
            };
            if let Some(problem) = step_problem {
                let optional_skippable = do_step.optional
                    && matches!(
                        problem.kind,
                        ProblemKind::Assertion | ProblemKind::Execution | ProblemKind::Timeout
                    );
                if !optional_skippable {
                    return Some(OverlayDismissal {
                        rule: rule.name.clone(),
                        dismissed: false,
                        duration: rule_started.elapsed(),
                        error: Some(format!("{}: {}", do_step.action, problem.message)),
                    });
                }
            }
        }

        return Some(OverlayDismissal {
            rule: rule.name.clone(),
            dismissed: true,
            duration: rule_started.elapsed(),
            error: None,
        });
    }
    None
}

/// The one problem a case reports when its sessions could not be closed.
fn close_error_message(errors: &[String]) -> String {
    if let [message] = errors {
        return message.clone();
    }
    format!(
        "{} sessions could not be closed: {}",
        errors.len(),
        errors.join("; ")
    )
}

/// One declared observation, ready to start and collect around every step.
struct ObservationSlot {
    /// Name the case gave the observation.
    name: String,
    /// Registered observer name, reported in an error.
    kind: String,
    /// The observation of this case.
    observer: Box<dyn Observer>,
}

/// Creates the observation of one case from its `observe:` entries.
///
/// The arguments are resolved here, once, so every step observes the same
/// target; a value saved by a step is not available to an observation.
fn create_observations(
    declared: &[Observation],
    registry: &Registry,
    vars: &BTreeMap<String, String>,
    secrets: &Mutex<&mut Secrets>,
) -> Result<Vec<ObservationSlot>, Problem> {
    create_observations_with(declared, registry, |raw| {
        let mut guard = lock(secrets);
        case::interpolate(raw, vars, &mut guard).map_err(|error| error.message)
    })
}

fn create_observations_with(
    declared: &[Observation],
    registry: &Registry,
    mut resolve_args: impl FnMut(&Value) -> Result<Value, String>,
) -> Result<Vec<ObservationSlot>, Problem> {
    let mut slots = Vec::with_capacity(declared.len());
    for observation in declared {
        let args = resolve_args(&observation.args).map_err(|message| Problem {
            kind: ProblemKind::InvalidInput,
            message: format!("observation `{}`: {message}", observation.name),
        })?;
        let Some(definition) = registry.observer(&observation.kind) else {
            return Err(Problem {
                kind: ProblemKind::InvalidInput,
                message: format!(
                    "observation `{}`: `{}` is not a registered observer",
                    observation.name, observation.kind
                ),
            });
        };
        let observer = definition.create(&args).map_err(|error| Problem {
            kind: problem_kind_of(&error),
            message: format!(
                "observation `{}` (`{}`): {}",
                observation.name,
                definition.name,
                error.message()
            ),
        })?;
        slots.push(ObservationSlot {
            name: observation.name.clone(),
            kind: definition.name.to_string(),
            observer,
        });
    }
    Ok(slots)
}

/// The category of a problem an observer reported.
fn problem_kind_of(error: &ObserverError) -> ProblemKind {
    match error {
        ObserverError::InvalidArguments(_) => ProblemKind::InvalidInput,
        ObserverError::Environment(_) => ProblemKind::Environment,
    }
}

/// A step's arguments and the observations collected around it.
#[allow(
    clippy::too_many_arguments,
    reason = "records resolved args and saved variables alongside step outcome without losing them on error"
)]
fn execute_step(
    step: &Step,
    registry: &Registry,
    vars: &mut BTreeMap<String, String>,
    secrets: &Mutex<&mut Secrets>,
    observations: &mut [ObservationSlot],
    sessions: &mut Sessions,
    cancel: Option<&CancelToken>,
    resolved_args: &mut Option<Value>,
    saved_vars: &mut BTreeMap<String, String>,
) -> Result<(Value, Vec<AssertionReport>), Problem> {
    let definition = registry.get(&step.action).ok_or_else(|| Problem {
        kind: ProblemKind::InvalidInput,
        message: format!("`{}` is not a registered step", step.action),
    })?;

    // Validation resolved every environment reference of every case before the
    // first case ran, so this records nothing new; it still takes the lock,
    // because interpolation is the only place that decides what is a secret.
    // The lock is held while the arguments are expanded and never while a step
    // runs, so one slow step cannot hold the others up.
    let args = {
        let mut secrets = lock(secrets);
        let expanded =
            case::interpolate(&step.args, vars, &mut secrets).map_err(|error| Problem {
                kind: ProblemKind::Execution,
                message: error.message,
            })?;
        *resolved_args =
            Some(secrets.redact_json(&registry.redact_step_args(&step.action, &expanded)));
        expanded
    };

    let Some(policy) = &step.retry else {
        let result = run_attempt(&definition, &args, observations, sessions)?;
        let evaluated = evaluate_and_save(step, result, vars)?;
        if !evaluated.saved.is_empty() {
            let secrets = lock(secrets);
            *saved_vars = redact_saved_map(&evaluated.saved, &secrets);
        }
        return Ok((evaluated.result, evaluated.assertions));
    };

    if let Err(message) = definition.check_retry(&args) {
        return Err(Problem {
            kind: ProblemKind::InvalidInput,
            message: format!("`{}` {message}", step.action),
        });
    }

    let deadline = Instant::now().checked_add(Duration::from_millis(policy.timeout_ms));
    let interval = Duration::from_millis(policy.interval_ms);
    loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(interrupted_problem());
        }
        match run_attempt(&definition, &args, observations, sessions) {
            Ok(result) => {
                let until_assertions = evaluate_all(&policy.until, &result);
                if until_assertions.iter().all(|item| item.passed) {
                    let mut assertions = until_assertions;
                    assertions.extend(evaluate_all(&step.expect, &result));
                    if assertions.iter().all(|item| item.passed) {
                        let saved = save_values(&step.save, &result, vars)?;
                        let secrets = lock(secrets);
                        *saved_vars = redact_saved_map(&saved, &secrets);
                    }
                    return Ok((result, assertions));
                }
                match wait_before_next_attempt_cancelable(deadline, interval, cancel) {
                    RetryWait::Continue => {}
                    RetryWait::Expired => return Ok((result, until_assertions)),
                    RetryWait::Cancelled => return Err(interrupted_problem()),
                }
            }
            Err(problem) => {
                if matches!(problem.kind, ProblemKind::Execution | ProblemKind::Timeout) {
                    match wait_before_next_attempt_cancelable(deadline, interval, cancel) {
                        RetryWait::Continue => continue,
                        RetryWait::Expired => return Err(problem),
                        RetryWait::Cancelled => return Err(interrupted_problem()),
                    }
                }
                return Err(problem);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryWait {
    Continue,
    Expired,
    Cancelled,
}

fn wait_before_next_attempt_cancelable(
    deadline: Option<Instant>,
    interval: Duration,
    cancel: Option<&CancelToken>,
) -> RetryWait {
    let Some(token) = cancel else {
        return if wait_before_next_attempt(deadline, interval) {
            RetryWait::Continue
        } else {
            RetryWait::Expired
        };
    };
    if token.is_cancelled() {
        return RetryWait::Cancelled;
    }
    if let Some(deadline) = deadline
        && deadline.saturating_duration_since(Instant::now()) <= interval
    {
        return RetryWait::Expired;
    }
    let wake_at = Instant::now() + interval;
    loop {
        if token.is_cancelled() {
            return RetryWait::Cancelled;
        }
        let now = Instant::now();
        if now >= wake_at {
            break;
        }
        std::thread::sleep((wake_at - now).min(CANCEL_POLL_SLICE));
    }
    if token.is_cancelled() {
        RetryWait::Cancelled
    } else if deadline.is_none_or(|deadline| Instant::now() < deadline) {
        RetryWait::Continue
    } else {
        RetryWait::Expired
    }
}

/// Sleeps `interval` before starting another attempt only when time remains
/// strictly before `deadline` afterwards.
///
/// An already in-flight attempt is never canceled when `deadline` passes; if
/// no further attempt can start within budget, its completed failed result or
/// error is kept.
fn wait_before_next_attempt(deadline: Option<Instant>, interval: Duration) -> bool {
    wait_before_next_attempt_with(deadline, interval, std::thread::sleep)
}

fn wait_before_next_attempt_with(
    deadline: Option<Instant>,
    interval: Duration,
    sleep: impl FnOnce(Duration),
) -> bool {
    if let Some(deadline) = deadline
        && deadline.saturating_duration_since(Instant::now()) <= interval
    {
        return false;
    }
    sleep(interval);
    deadline.is_none_or(|deadline| Instant::now() < deadline)
}

fn run_attempt(
    definition: &crate::core::registry::StepRef<'_>,
    args: &Value,
    observations: &mut [ObservationSlot],
    sessions: &mut Sessions,
) -> Result<Value, Problem> {
    // Every observation starts before the step, so what it reports is the
    // change this one attempt made.
    for slot in observations.iter_mut() {
        slot.observer
            .start(sessions)
            .map_err(|error| observer_problem(slot, &error))?;
    }

    match definition.run(args, sessions) {
        Ok(result) => {
            // Collection happens before assertions are evaluated: an `until` or
            // `expect` entry that names `$.observed.<name>` must see the values of this
            // attempt.
            let observed = collect_observations(observations, sessions)?;
            Ok(merge_observations(result, observed))
        }
        Err(error) => {
            // Drain stateful observers after retryable or optional-skipped failures so
            // buffered events cannot leak into the next attempt or step. On fatal step
            // errors (`Environment` / `InvalidArguments`) the case stops immediately, so
            // preserve the original step error instead of masking it with a broken observer.
            if matches!(error, StepError::Execution(_) | StepError::Timeout(_)) {
                let _ = collect_observations(observations, sessions)?;
            }
            Err(problem_from_step_error(error))
        }
    }
}

struct EvaluatedStep {
    result: Value,
    assertions: Vec<AssertionReport>,
    saved: BTreeMap<String, String>,
}

/// Evaluates `step.expect` against `result` and applies `step.save` to `vars`
/// when every assertion passes.
fn evaluate_and_save(
    step: &Step,
    result: Value,
    vars: &mut BTreeMap<String, String>,
) -> Result<EvaluatedStep, Problem> {
    let assertions = evaluate_all(&step.expect, &result);

    // A case that already failed an assertion is not allowed to change the
    // variables that later steps would see.
    let saved = if assertions.iter().all(|item| item.passed) {
        save_values(&step.save, &result, vars)?
    } else {
        BTreeMap::new()
    };

    Ok(EvaluatedStep {
        result,
        assertions,
        saved,
    })
}

fn collect_observations(
    observations: &mut [ObservationSlot],
    sessions: &mut Sessions,
) -> Result<Map<String, Value>, Problem> {
    let mut observed = Map::new();
    for slot in observations.iter_mut() {
        let value = slot
            .observer
            .collect(sessions)
            .map_err(|error| observer_problem(slot, &error))?;
        observed.insert(slot.name.clone(), value);
    }
    Ok(observed)
}

fn evaluate_all(expectations: &[Expectation], result: &Value) -> Vec<AssertionReport> {
    expectations
        .iter()
        .map(|expectation| assert::evaluate(expectation, result))
        .collect()
}

/// Executes a single interactive step against `registry` and `sessions`,
/// returning a [`StepReport`] with the same shape as `da run`.
pub fn run_single_step(
    step: &Step,
    registry: &Registry,
    vars: &mut BTreeMap<String, String>,
    secrets: &mut Secrets,
    sessions: &mut Sessions,
) -> StepReport {
    run_single_step_with_observations(step, &[], registry, vars, secrets, sessions)
}

/// Executes a single interactive step with attached observers, collecting
/// `observed.<name>` before `expect` and `save` and redacting step outputs.
pub fn run_single_step_with_observations(
    step: &Step,
    observations: &[Observation],
    registry: &Registry,
    vars: &mut BTreeMap<String, String>,
    secrets: &mut Secrets,
    sessions: &mut Sessions,
) -> StepReport {
    run_interactive_step_inner(step, observations, registry, vars, secrets, sessions, false)
}

/// Executes one step from a replayed YAML case inside a live interactive
/// session, supporting declared `retry:` policies alongside `expect`, `save`,
/// `optional`, and observations.
pub fn run_replay_step_with_observations(
    step: &Step,
    observations: &[Observation],
    registry: &Registry,
    vars: &mut BTreeMap<String, String>,
    secrets: &mut Secrets,
    sessions: &mut Sessions,
) -> StepReport {
    run_interactive_step_inner(step, observations, registry, vars, secrets, sessions, true)
}

fn run_interactive_step_inner(
    step: &Step,
    observations: &[Observation],
    registry: &Registry,
    vars: &mut BTreeMap<String, String>,
    secrets: &mut Secrets,
    sessions: &mut Sessions,
    allow_retry: bool,
) -> StepReport {
    let started = Instant::now();
    let _ = sessions.take_target_bounds();
    let mut report = StepReport {
        name: step.action.clone(),
        status: StepStatus::Passed,
        duration: Duration::ZERO,
        args: None,
        result: None,
        target_bounds: None,
        saved: BTreeMap::new(),
        assertions: Vec::new(),
        healed: false,
        overlays_dismissed: Vec::new(),
        error: None,
    };

    let outcome: Result<EvaluatedStep, Problem> = (|| {
        let definition = registry.get(&step.action).ok_or_else(|| Problem {
            kind: ProblemKind::InvalidInput,
            message: format!("`{}` is not a registered step", step.action),
        })?;
        if step.retry.is_some() && !allow_retry {
            return Err(Problem {
                kind: ProblemKind::InvalidInput,
                message: format!(
                    "`{}` cannot use `retry` in `da session step`: polling runs only in case files, so send one attempt or move the step into a case",
                    step.action
                ),
            });
        }
        let args = case::interpolate(&step.args, vars, secrets).map_err(|error| Problem {
            kind: ProblemKind::InvalidInput,
            message: error.message,
        })?;
        report.args = Some(secrets.redact_json(&registry.redact_step_args(&step.action, &args)));
        let validation = if sessions.is_interactive() {
            registry.validate_step_for_session(&step.action, &args)
        } else {
            definition.validate_step(&args)
        };
        validation.map_err(|error| match error {
            StepError::InvalidArguments(message) => Problem {
                kind: ProblemKind::InvalidInput,
                message: format!("`{}` {message}", step.action),
            },
            other => problem_from_step_error(other),
        })?;
        let mut slots = if observations.is_empty() {
            Vec::new()
        } else {
            let empty_vars = BTreeMap::new();
            create_observations_with(observations, registry, |raw| {
                case::interpolate(raw, &empty_vars, secrets).map_err(|error| error.message)
            })?
        };
        let Some(policy) = &step.retry else {
            let result = run_attempt(&definition, &args, &mut slots, sessions)?;
            return evaluate_and_save(step, result, vars);
        };
        if let Err(message) = definition.check_retry(&args) {
            return Err(Problem {
                kind: ProblemKind::InvalidInput,
                message: format!("`{}` {message}", step.action),
            });
        }
        let deadline = Instant::now().checked_add(Duration::from_millis(policy.timeout_ms));
        let interval = Duration::from_millis(policy.interval_ms);
        loop {
            match run_attempt(&definition, &args, &mut slots, sessions) {
                Ok(result) => {
                    let until_assertions = evaluate_all(&policy.until, &result);
                    if until_assertions.iter().all(|item| item.passed) {
                        let mut assertions = until_assertions;
                        assertions.extend(evaluate_all(&step.expect, &result));
                        let saved = if assertions.iter().all(|item| item.passed) {
                            save_values(&step.save, &result, vars)?
                        } else {
                            BTreeMap::new()
                        };
                        return Ok(EvaluatedStep {
                            result,
                            assertions,
                            saved,
                        });
                    }
                    if !wait_before_next_attempt(deadline, interval) {
                        return Ok(EvaluatedStep {
                            result,
                            assertions: until_assertions,
                            saved: BTreeMap::new(),
                        });
                    }
                }
                Err(problem) => {
                    if matches!(problem.kind, ProblemKind::Execution | ProblemKind::Timeout)
                        && wait_before_next_attempt(deadline, interval)
                    {
                        continue;
                    }
                    return Err(problem);
                }
            }
        }
    })();

    match outcome {
        Ok(evaluated) => {
            let failed = evaluated
                .assertions
                .iter()
                .filter(|item| !item.passed)
                .count();
            if failed == 0 {
                report.status = StepStatus::Passed;
            } else {
                report.status = StepStatus::Failed;
                report.error = Some(Problem {
                    kind: ProblemKind::Assertion,
                    message: format!(
                        "{failed} of {} assertions failed",
                        evaluated.assertions.len()
                    ),
                });
            }
            report.result = Some(secrets.redact_json(&evaluated.result));
            report.saved = redact_saved_map(&evaluated.saved, secrets);
            report.assertions = evaluated.assertions;
        }
        Err(problem) => {
            report.status = StepStatus::Error;
            report.error = Some(problem);
        }
    }
    report.target_bounds = sessions
        .take_target_bounds()
        .map(|bounds| secrets.redact_json(&bounds))
        .filter(|bounds| crate::core::report::validate_target_bounds(bounds).is_ok());
    apply_optional_skip(&mut report, step.optional);

    report.duration = started.elapsed();
    report
}

/// Stateful per-case step executor preserving `vars`, `observe`, `retry`,
/// `expect`, `save`, `optional`, and session resources across calls.
///
/// Shares the exact step semantics of `da run` while letting a caller inspect
/// each step outcome before advancing to the next step.
pub struct CaseStepRunner<'a> {
    registry: &'a Registry,
    bus: EventBus,
    vars: BTreeMap<String, String>,
    observations: Vec<ObservationSlot>,
    sessions: Sessions,
}

impl<'a> CaseStepRunner<'a> {
    /// Initializes variables, base directory, and declared observations for one case.
    pub fn start(
        loaded: &LoadedCase,
        registry: &'a Registry,
        secrets: &mut Secrets,
    ) -> Result<Self, Problem> {
        let vars = loaded.case.vars.clone();
        let mut sessions = Sessions::new();
        if let Some(directory) = loaded.path.parent() {
            sessions.set_base_directory(directory);
        }
        let secrets_mutex = Mutex::new(secrets);
        let observations =
            create_observations(&loaded.case.observe, registry, &vars, &secrets_mutex)?;
        Ok(Self {
            registry,
            bus: EventBus::new(),
            vars,
            observations,
            sessions,
        })
    }

    /// Runs one step against the live case state with full `retry`/`observe`/`expect`/`save` semantics.
    pub fn run_step(
        &mut self,
        step_index: usize,
        step: &Step,
        secrets: &mut Secrets,
    ) -> (StepReport, Option<Problem>) {
        let secrets_mutex = Mutex::new(secrets);
        let ctx = StepContext {
            case_index: 0,
            case_name: "",
            total_steps: step_index + 1,
            registry: self.registry,
            bus: Some(&self.bus),
            secrets: &secrets_mutex,
            cancel: None,
            failure_handler: None,
        };
        run_one_step(
            &ctx,
            step_index,
            step,
            &mut self.vars,
            &mut self.observations,
            &mut self.sessions,
            None,
        )
    }

    /// Mutable access to the case's live sessions.
    pub fn sessions_mut(&mut self) -> &mut Sessions {
        &mut self.sessions
    }

    /// Current live case variables (including values saved by earlier steps).
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// Closes all open sessions owned by this case, returning any close errors.
    pub fn close(mut self) -> Vec<String> {
        self.sessions.close_all()
    }
}

fn apply_optional_skip(report: &mut StepReport, optional: bool) -> bool {
    let skipped = optional
        && report.error.as_ref().is_some_and(|problem| {
            matches!(
                problem.kind,
                ProblemKind::Assertion | ProblemKind::Execution | ProblemKind::Timeout
            )
        });
    if skipped {
        report.status = StepStatus::Skipped;
    }
    skipped
}

/// Adds the collected values to a step result as `observed.<name>`.
///
/// Every built-in step returns a JSON object, which is what the contract
/// promises. A step of a plugin that returns another value keeps it under
/// `value`, so the observations are not lost and the original result is still
/// reachable at `$.value`.
fn merge_observations(result: Value, observed: Map<String, Value>) -> Value {
    if observed.is_empty() {
        return result;
    }
    match result {
        Value::Object(mut entries) => {
            entries.insert("observed".to_string(), Value::Object(observed));
            Value::Object(entries)
        }
        other => {
            let mut wrapped = Map::new();
            wrapped.insert("value".to_string(), other);
            wrapped.insert("observed".to_string(), Value::Object(observed));
            Value::Object(wrapped)
        }
    }
}

/// The problem an observer that failed around a step produces.
///
/// The message names the observation and the observer kind, because the user
/// chooses the first and may not know which one the second is.
fn observer_problem(slot: &ObservationSlot, error: &ObserverError) -> Problem {
    Problem {
        kind: problem_kind_of(error),
        message: format!(
            "observer `{}` (`{}`): {}",
            slot.name,
            slot.kind,
            error.message()
        ),
    }
}

fn save_values(
    saves: &[SavedValue],
    result: &Value,
    vars: &mut BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, Problem> {
    let mut entries = Vec::with_capacity(saves.len());
    for saved in saves {
        let selected = result.query(&saved.path).map_err(|error| Problem {
            kind: ProblemKind::Execution,
            message: format!("could not save `{}`: {error}", saved.name),
        })?;
        match selected.as_slice() {
            [value] => {
                entries.push((saved.name.clone(), variable_text(value)));
            }
            [] => {
                return Err(Problem {
                    kind: ProblemKind::Execution,
                    message: format!(
                        "could not save `{}`: `{}` matched no value",
                        saved.name, saved.path
                    ),
                });
            }
            values => {
                return Err(Problem {
                    kind: ProblemKind::Execution,
                    message: format!(
                        "could not save `{}`: `{}` matched {} values, expected one",
                        saved.name,
                        saved.path,
                        values.len()
                    ),
                });
            }
        }
    }
    let mut saved_map = BTreeMap::new();
    for (name, value) in entries {
        vars.insert(name.clone(), value.clone());
        saved_map.insert(name, value);
    }
    Ok(saved_map)
}

fn redact_saved_map(
    saved: &BTreeMap<String, String>,
    secrets: &Secrets,
) -> BTreeMap<String, String> {
    saved
        .iter()
        .map(|(k, v)| (secrets.redact(k), secrets.redact(v)))
        .collect()
}

fn variable_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn problem_from_step_error(error: StepError) -> Problem {
    match error {
        StepError::InvalidArguments(message) => Problem {
            kind: ProblemKind::InvalidInput,
            message,
        },
        StepError::Environment(message) => Problem {
            kind: ProblemKind::Environment,
            message,
        },
        StepError::Timeout(message) => Problem {
            kind: ProblemKind::Timeout,
            message,
        },
        StepError::Execution(message) => Problem {
            kind: ProblemKind::Execution,
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::case::Case;
    use crate::core::observer::Observer;
    use crate::core::registry::StepDefinition;
    use crate::core::session::{Evidence, Session};
    use serde_json::json;

    /// An observer that reports the arguments it was created with.
    struct Echo(Value);

    impl Observer for Echo {
        fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
            Ok(())
        }

        fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
            Ok(self.0.clone())
        }
    }

    /// An observer that cannot collect, as a file that cannot be read would.
    struct Broken;

    impl Observer for Broken {
        fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
            Ok(())
        }

        fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
            Err(ObserverError::Environment(
                "could not read `app.log`".to_string(),
            ))
        }
    }

    fn test_case(name: &str, steps: Vec<Step>) -> Case {
        Case {
            name: name.to_string(),
            vars: BTreeMap::new(),
            project: None,
            suite: None,
            layer: None,
            tags: Vec::new(),
            covers: Vec::new(),
            always_run: false,
            observe: Vec::new(),
            on_overlay: Vec::new(),
            steps,
            finally: Vec::new(),
        }
    }

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.echo",
                description: "Returns the `value` argument.",
                args_schema: json!({"type": "object"}),
                validate: |args: &Value| {
                    if args.get("value").is_some() {
                        Ok(())
                    } else {
                        Err("invalid arguments: `value` is required".to_string())
                    }
                },
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |args: &Value, _sessions| {
                    Ok(args.get("value").cloned().unwrap_or(Value::Null))
                },
            })
            .expect("the test step must register");
        registry
            .register(StepDefinition {
                name: "test.fail",
                description: "Fails the environment.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| {
                    Err(StepError::Environment(
                        "the target refused the connection".to_string(),
                    ))
                },
            })
            .expect("the failing test step must register");
        registry
            .register(StepDefinition {
                name: "test.wait",
                description: "Waits `ms` milliseconds, then returns `value`.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |args: &Value, _sessions| {
                    let millis = args.get("ms").and_then(Value::as_u64).unwrap_or(0);
                    std::thread::sleep(Duration::from_millis(millis));
                    Ok(args.get("value").cloned().unwrap_or(Value::Null))
                },
            })
            .expect("the waiting test step must register");
        registry
            .register(StepDefinition {
                name: "test.scalar",
                description: "Returns a number.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| Ok(json!(5)),
            })
            .expect("the scalar test step must register");
        registry
            .register(StepDefinition {
                name: "test.execution",
                description: "Fails its own work.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| {
                    Err(StepError::Execution(
                        "the step could not finish its work".to_string(),
                    ))
                },
            })
            .expect("the failing test step must register");
        registry
            .register(StepDefinition {
                name: "test.timeout",
                description: "Exceeds its time budget.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| {
                    Err(StepError::Timeout(
                        "the step did not finish within 10 ms".to_string(),
                    ))
                },
            })
            .expect("the timing-out test step must register");
        registry
            .register(StepDefinition {
                name: "test.invalid",
                description: "Refuses its arguments at run time.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| {
                    Err(StepError::InvalidArguments(
                        "invalid arguments: `value` is required".to_string(),
                    ))
                },
            })
            .expect("the invalid test step must register");
        registry
            .register_observer(crate::core::observer::ObserverDefinition {
                name: "test.watch",
                description: "Reports its arguments.",
                args_schema: json!({"type": "object"}),
                validate: |args: &Value| {
                    if args.get("note").is_some() {
                        Ok(())
                    } else {
                        Err("invalid arguments: `note` is required".to_string())
                    }
                },
                create: |args| Ok(Box::new(Echo(args.clone()))),
            })
            .expect("the echoing observer must register");
        registry
            .register_observer(crate::core::observer::ObserverDefinition {
                name: "test.broken",
                description: "Cannot collect.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                create: |_| Ok(Box::new(Broken)),
            })
            .expect("the broken observer must register");
        registry
    }

    fn observation(name: &str, kind: &str, args: Value) -> crate::core::case::Observation {
        crate::core::case::Observation {
            name: name.to_string(),
            kind: kind.to_string(),
            args,
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
        }
    }

    /// A step that takes time, so a case can be made to finish after a later one.
    fn wait(millis: u64, value: Value) -> Step {
        Step {
            action: "test.wait".to_string(),
            args: json!({ "ms": millis, "value": value }),
            expect: Vec::new(),
            optional: false,
            retry: None,
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        }
    }

    fn echo(value: Value, expect: Vec<crate::core::case::Expectation>) -> Step {
        Step {
            action: "test.echo".to_string(),
            args: json!({ "value": value }),
            expect,
            optional: false,
            retry: None,
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        }
    }

    fn loaded(steps: Vec<Step>) -> Vec<LoadedCase> {
        vec![LoadedCase::new(
            "case.yaml".into(),
            test_case("case", steps),
        )]
    }

    /// A step that calls one of the test steps that fails without arguments.
    fn failing(action: &str) -> Step {
        Step {
            action: action.to_string(),
            args: json!({}),
            optional: false,
            retry: None,
            expect: Vec::new(),
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        }
    }

    /// The same step, marked as optional.
    fn optional(mut step: Step) -> Step {
        step.optional = true;
        step
    }

    /// The single case of a run that must have completed.
    fn one_case(outcome: RunOutcome) -> CaseReport {
        let RunOutcome::Completed(mut report) = outcome else {
            panic!("the run must complete, got: {outcome:?}");
        };
        assert_eq!(report.cases.len(), 1, "{report:?}");
        report.cases.remove(0)
    }

    #[test]
    fn a_passing_case_returns_success() {
        let bus = EventBus::new();
        let outcome = run(
            &loaded(vec![echo(json!(1), Vec::new())]),
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
        assert!(outcome.is_ok());
    }

    #[test]
    fn a_failed_assertion_stops_the_case_and_skips_the_rest() {
        let bus = EventBus::new();
        let mut failing = echo(json!("wrong"), Vec::new());
        failing.expect = vec![crate::core::case::Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("right")),
        }];
        let outcome = run(
            &loaded(vec![failing, echo(json!(1), Vec::new())]),
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        assert_eq!(report.cases[0].status, CaseStatus::Failed);
        assert_eq!(report.cases[0].steps[0].status, StepStatus::Failed);
        assert_eq!(report.cases[0].steps[1].status, StepStatus::Skipped);
    }

    #[test]
    fn an_optional_step_that_fails_an_assertion_is_skipped_and_the_case_continues() {
        let mut failing = echo(json!("wrong"), Vec::new());
        failing.optional = true;
        failing.expect = vec![crate::core::case::Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("right")),
        }];

        let outcome = run(
            &loaded(vec![failing, echo(json!("after"), Vec::new())]),
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::Success,
            "a skipped optional step must not fail the run: {outcome:?}"
        );
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        assert_eq!(report.summary().steps_skipped, 1);
        assert_eq!(report.summary().steps_passed, 1);
        let case = &report.cases[0];
        assert_eq!(case.status, CaseStatus::Passed);
        let skipped = &case.steps[0];
        assert_eq!(skipped.status, StepStatus::Skipped);
        assert_eq!(
            skipped.error.as_ref().map(|problem| problem.kind),
            Some(ProblemKind::Assertion),
            "the problem stays in the report for a reader"
        );
        assert_eq!(skipped.result, Some(json!("wrong")));
        assert_eq!(skipped.assertions.len(), 1);
        assert!(!skipped.assertions[0].passed);
        assert_eq!(
            case.steps[1].status,
            StepStatus::Passed,
            "the step after a skipped optional step must run"
        );
        assert_eq!(case.steps[1].result, Some(json!("after")));
    }

    #[test]
    fn an_optional_step_that_cannot_finish_is_skipped() {
        for action in ["test.execution", "test.timeout"] {
            let outcome = run(
                &loaded(vec![
                    optional(failing(action)),
                    echo(json!("after"), Vec::new()),
                ]),
                &registry(),
                &EventBus::new(),
                None,
                &Filters::default(),
                &mut Secrets::new(),
                1,
            );

            assert_eq!(
                outcome.exit_code(),
                crate::exit::ExitCode::Success,
                "`{action}` on an optional step must be skipped: {outcome:?}"
            );
            let case = one_case(outcome);
            assert_eq!(case.status, CaseStatus::Passed, "{action}");
            assert_eq!(case.steps[0].status, StepStatus::Skipped, "{action}");
            assert!(
                case.steps[0].error.is_some(),
                "`{action}`: the cause must stay in the report"
            );
            assert_eq!(case.steps[1].status, StepStatus::Passed, "{action}");
            assert_eq!(case.steps[1].result, Some(json!("after")), "{action}");
        }
    }

    #[test]
    fn an_optional_step_with_an_environment_error_stops_the_case() {
        let outcome = run(
            &loaded(vec![
                optional(failing("test.fail")),
                echo(json!("after"), Vec::new()),
            ]),
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::Environment,
            "an environment error must not be skipped: {outcome:?}"
        );
        let case = one_case(outcome);
        assert_eq!(case.status, CaseStatus::Error);
        assert_eq!(case.steps[0].status, StepStatus::Error);
        assert_eq!(
            case.error.as_ref().map(|problem| problem.kind),
            Some(ProblemKind::Environment)
        );
        assert_eq!(
            case.steps[1].status,
            StepStatus::Skipped,
            "the case must stop after an environment error"
        );
        assert_eq!(case.steps[1].result, None);
    }

    #[test]
    fn an_optional_step_with_invalid_input_stops_the_case() {
        let outcome = run(
            &loaded(vec![
                optional(failing("test.invalid")),
                echo(json!("after"), Vec::new()),
            ]),
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::InvalidCase,
            "invalid input must not be skipped: {outcome:?}"
        );
        let case = one_case(outcome);
        assert_eq!(case.status, CaseStatus::Error);
        assert_eq!(case.steps[0].status, StepStatus::Error);
        assert_eq!(case.steps[1].status, StepStatus::Skipped);
    }

    #[test]
    fn a_step_without_optional_keeps_its_old_outcome() {
        for (action, exit) in [
            ("test.execution", crate::exit::ExitCode::TestFailure),
            ("test.timeout", crate::exit::ExitCode::Timeout),
            ("test.fail", crate::exit::ExitCode::Environment),
            ("test.invalid", crate::exit::ExitCode::InvalidCase),
        ] {
            let outcome = run(
                &loaded(vec![failing(action), echo(json!("after"), Vec::new())]),
                &registry(),
                &EventBus::new(),
                None,
                &Filters::default(),
                &mut Secrets::new(),
                1,
            );

            assert_eq!(outcome.exit_code(), exit, "`{action}`: {outcome:?}");
            let case = one_case(outcome);
            assert_eq!(case.status, CaseStatus::Error, "`{action}`");
            assert_eq!(case.steps[0].status, StepStatus::Error, "`{action}`");
            assert_eq!(case.steps[1].status, StepStatus::Skipped, "`{action}`");
        }
    }

    #[test]
    fn an_environment_error_wins_over_a_failed_assertion() {
        let bus = EventBus::new();
        let mut failing = echo(json!("wrong"), Vec::new());
        failing.expect = vec![crate::core::case::Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("right")),
        }];
        let broken = Step {
            action: "test.fail".to_string(),
            args: json!({}),
            expect: Vec::new(),
            optional: false,
            retry: None,
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        };
        let mut cases = loaded(vec![failing]);
        cases.push(LoadedCase::new(
            "other.yaml".into(),
            test_case("other", vec![broken]),
        ));

        let outcome = run(
            &cases,
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Environment);
    }

    #[test]
    fn invalid_arguments_reject_the_run_before_any_step_runs() {
        let mut bad = echo(json!(1), Vec::new());
        bad.args = json!({});
        let mut cases = loaded(vec![bad]);
        cases.push(LoadedCase::new(
            "other.yaml".into(),
            test_case("other", vec![echo(json!(1), Vec::new())]),
        ));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = std::sync::Arc::clone(&seen);
        let mut bus = EventBus::new();
        bus.subscribe(move |event| {
            recorder
                .lock()
                .expect("the recording mutex is poisoned")
                .push(format!("{event:?}"));
        });

        let outcome = run(
            &cases,
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::InvalidCase);
        let RunOutcome::Rejected { errors } = outcome else {
            panic!("the run must be rejected");
        };
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].message.contains("value"),
            "got: {}",
            errors[0].message
        );
        assert!(
            seen.lock()
                .expect("the recording mutex is poisoned")
                .is_empty(),
            "no event may be emitted when the run is rejected"
        );
    }

    #[test]
    fn listeners_see_every_event_in_run_order() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = std::sync::Arc::clone(&seen);
        let mut bus = EventBus::new();
        bus.subscribe(move |event| {
            let label = match event {
                Event::RunStarted { .. } => "run started".to_string(),
                Event::CaseStarted { .. } => "case started".to_string(),
                Event::StepStarted { name, .. } => format!("step started {name}"),
                Event::StepFinished { name, .. } => format!("step finished {name}"),
                Event::CaseFinished { .. } => "case finished".to_string(),
                Event::RunFinished { .. } => "run finished".to_string(),
            };
            recorder
                .lock()
                .expect("the recording mutex is poisoned")
                .push(label);
        });

        let outcome = run(
            &loaded(vec![echo(json!(1), Vec::new()), echo(json!(2), Vec::new())]),
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert!(outcome.is_ok());
        assert_eq!(
            *seen.lock().expect("the recording mutex is poisoned"),
            vec![
                "run started",
                "case started",
                "step started test.echo",
                "step finished test.echo",
                "step started test.echo",
                "step finished test.echo",
                "case finished",
                "run finished",
            ]
        );
    }

    #[test]
    fn saved_values_feed_later_steps_and_failures_are_reported() {
        let bus = EventBus::new();
        let mut first = echo(json!({"token": "abc"}), Vec::new());
        first.save = vec![SavedValue {
            name: "token".to_string(),
            path: "$.token".to_string(),
        }];
        let second = Step {
            action: "test.echo".to_string(),
            args: json!({ "value": "${token}" }),
            expect: vec![crate::core::case::Expectation {
                path: "$".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!("abc")),
            }],
            optional: false,
            retry: None,
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        };

        let outcome = run(
            &loaded(vec![first, second]),
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert!(outcome.is_ok(), "{outcome:?}");
    }

    /// Counts how often the runner asks one kind of session for evidence.
    static EVIDENCE_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct CountingSession;

    impl Session for CountingSession {
        fn close(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
            EVIDENCE_CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(vec![
                Evidence::text("notes.txt", "the session was asked").expect("the name is valid"),
            ])
        }
    }

    /// A second counter, because Rust runs tests in one module concurrently.
    static RECORD_EVIDENCE_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct RecordCountingSession;

    impl Session for RecordCountingSession {
        fn close(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
            RECORD_EVIDENCE_CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(vec![
                Evidence::text("notes.txt", "the session was asked").expect("the name is valid"),
            ])
        }
    }

    #[test]
    fn session_evidence_is_collected_only_for_a_failed_case_with_bundles() {
        let dir = std::env::temp_dir().join(format!("da-runner-evidence-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
        let source = dir.join("case.yaml");
        std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

        let mut registry = registry();
        registry
            .register(StepDefinition {
                name: "test.session",
                description: "Opens a session that counts its evidence requests.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, sessions| {
                    sessions
                        .get_or_create("test.session", || Ok(CountingSession))
                        .map_err(StepError::Environment)?;
                    Ok(json!({"opened": true}))
                },
            })
            .expect("the session step must register");

        let session_step = |expect| Step {
            action: "test.session".to_string(),
            args: json!({}),
            expect,
            optional: false,
            retry: None,
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        };
        let failing_expectation = || {
            vec![crate::core::case::Expectation {
                path: "$.opened".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(false)),
            }]
        };

        let mut cases = loaded(vec![session_step(Vec::new())]);
        cases[0].path = source.clone();
        EVIDENCE_CALLS.store(0, Ordering::SeqCst);
        let mut bundles = FailureBundles::new(dir.join("passing-failures"));
        let outcome = run(
            &cases,
            &registry,
            &EventBus::new(),
            Some(&mut bundles),
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            EVIDENCE_CALLS.load(Ordering::SeqCst),
            0,
            "a passing case must not ask for evidence, even when bundles are enabled"
        );

        let mut failing = loaded(vec![session_step(failing_expectation())]);
        failing[0].path = source.clone();
        EVIDENCE_CALLS.store(0, Ordering::SeqCst);
        let outcome = run(
            &failing,
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::TestFailure,
            "{outcome:?}"
        );
        assert_eq!(
            EVIDENCE_CALLS.load(Ordering::SeqCst),
            0,
            "`--no-bundle` must not ask for evidence"
        );

        EVIDENCE_CALLS.store(0, Ordering::SeqCst);
        let mut bundles = FailureBundles::new(dir.join("failures"));
        let outcome = run(
            &failing,
            &registry,
            &EventBus::new(),
            Some(&mut bundles),
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        assert_eq!(
            EVIDENCE_CALLS.load(Ordering::SeqCst),
            1,
            "a failing case with bundles must ask once"
        );
        let bundle = report.cases[0]
            .bundle
            .as_ref()
            .expect("the failed case must get a bundle");
        assert_eq!(
            std::fs::read_to_string(bundle.join("test.session/notes.txt"))
                .expect("the evidence must be written"),
            "the session was asked"
        );
        assert!(report.bundle_errors.is_empty(), "{report:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recording_collects_evidence_for_a_passing_case_and_an_ordinary_run_does_not() {
        let dir = std::env::temp_dir().join(format!("da-runner-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
        let source = dir.join("case.yaml");
        std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

        let mut registry = registry();
        registry
            .register(StepDefinition {
                name: "test.session",
                description: "Opens a session that counts its evidence requests.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, sessions| {
                    sessions
                        .get_or_create("test.session", || Ok(RecordCountingSession))
                        .map_err(StepError::Environment)?;
                    Ok(json!({"opened": true}))
                },
            })
            .expect("the session step must register");

        let mut cases = loaded(vec![Step {
            action: "test.session".to_string(),
            args: json!({}),
            optional: false,
            retry: None,
            expect: Vec::new(),
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        }]);
        cases[0].path = source;

        RECORD_EVIDENCE_CALLS.store(0, Ordering::SeqCst);
        let mut record = FailureBundles::record(dir.join("record"));
        let outcome = run_with_record(
            &cases,
            &registry,
            &EventBus::new(),
            None,
            Some(&mut record),
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            RECORD_EVIDENCE_CALLS.load(Ordering::SeqCst),
            1,
            "a recorded passing case must ask for evidence once"
        );

        let recorded: Vec<_> = std::fs::read_dir(dir.join("record"))
            .expect("the record directory must exist")
            .map(|entry| entry.expect("the entry must be readable").path())
            .collect();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(recorded[0].join("meta.json"))
                .expect("the recorded meta must be readable"),
        )
        .expect("the recorded meta must be JSON");
        assert_eq!(meta["status"], json!("passed"));
        assert_eq!(
            std::fs::read_to_string(recorded[0].join("test.session/notes.txt"))
                .expect("the recorded evidence must be readable"),
            "the session was asked"
        );

        RECORD_EVIDENCE_CALLS.store(0, Ordering::SeqCst);
        let outcome = run(
            &cases,
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            RECORD_EVIDENCE_CALLS.load(Ordering::SeqCst),
            0,
            "an ordinary passing run must not collect evidence"
        );
        assert!(
            !dir.join("record/test.session").exists(),
            "the ordinary run must not write into the record"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_and_failure_bundle_are_written_independently() {
        let dir =
            std::env::temp_dir().join(format!("da-runner-record-both-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
        let source = dir.join("case.yaml");
        std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

        let mut failing = echo(json!("wrong"), Vec::new());
        failing.expect = vec![crate::core::case::Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("right")),
        }];
        let mut cases = loaded(vec![failing]);
        cases[0].path = source;

        let mut bundles = FailureBundles::new(dir.join("failures"));
        let mut record = FailureBundles::record(dir.join("record"));
        let outcome = run_with_record(
            &cases,
            &registry(),
            &EventBus::new(),
            Some(&mut bundles),
            Some(&mut record),
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        let bundle = report.cases[0]
            .bundle
            .as_ref()
            .expect("the failing case must keep its failure bundle");
        assert!(bundle.starts_with(dir.join("failures")), "{bundle:?}");
        assert!(bundle.join("meta.json").is_file());
        let recorded: Vec<_> = std::fs::read_dir(dir.join("record"))
            .expect("the record directory must exist")
            .map(|entry| entry.expect("the entry must be readable").path())
            .collect();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert!(recorded[0].join("meta.json").is_file());
        assert!(report.bundle_errors.is_empty(), "{report:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_failing_case_gets_a_bundle() {
        let dir = std::env::temp_dir().join(format!("da-runner-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
        let source = dir.join("failing.yaml");
        std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

        let mut failing = echo(json!("wrong"), Vec::new());
        failing.expect = vec![crate::core::case::Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("right")),
        }];
        let mut cases = loaded(vec![failing]);
        cases[0].path = source;
        cases.push(LoadedCase::new(
            "other.yaml".into(),
            test_case("other", vec![echo(json!(1), Vec::new())]),
        ));

        let mut bundles = FailureBundles::new(dir.join("failures"));
        let bus = EventBus::new();
        let outcome = run(
            &cases,
            &registry(),
            &bus,
            Some(&mut bundles),
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        let bundle = report.cases[0]
            .bundle
            .as_ref()
            .expect("the failed case must get a bundle");
        assert!(bundle.join("meta.json").is_file(), "{bundle:?}");
        assert!(report.cases[1].bundle.is_none());
        assert!(report.bundle_errors.is_empty(), "{report:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_select_which_cases_run_and_count_the_rest() {
        let mut cases = loaded(vec![echo(json!(1), Vec::new())]);
        cases[0].case.project = Some("shop".to_string());
        cases[0].case.layer = Some("api".to_string());
        cases[0].case.tags = vec!["smoke".to_string()];
        let mut excluded = LoadedCase::new(
            "other.yaml".into(),
            test_case("other", vec![echo(json!(2), Vec::new())]),
        );
        excluded.case.layer = Some("cli".to_string());
        cases.push(excluded);
        let filters = Filters {
            project: vec!["shop".to_string()],
            layer: vec!["api".to_string()],
            tag: vec!["smoke".to_string()],
            ..Filters::default()
        };

        let outcome = run(
            &cases,
            &registry(),
            &EventBus::new(),
            None,
            &filters,
            &mut Secrets::new(),
            1,
        );

        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        assert_eq!(report.cases.len(), 1);
        assert_eq!(report.cases[0].name, "case");
        assert_eq!(report.cases[0].layer.as_deref(), Some("api"));
        assert_eq!(report.cases[0].tags, vec!["smoke".to_string()]);
        assert_eq!(report.filtered, 1);
        assert_eq!(report.summary().filtered, 1);
    }

    #[test]
    fn filters_that_select_nothing_are_reported_with_the_available_values() {
        let mut cases = loaded(vec![echo(json!(1), Vec::new())]);
        cases[0].case.layer = Some("api".to_string());
        cases[0].case.tags = vec!["smoke".to_string()];
        let filters = Filters {
            tag: vec!["missing".to_string()],
            ..Filters::default()
        };

        let outcome = run(
            &cases,
            &registry(),
            &EventBus::new(),
            None,
            &filters,
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Usage);
        let RunOutcome::NoMatch { message } = outcome else {
            panic!("the run must report that nothing matched");
        };
        assert!(message.contains("--tag \"missing\""), "got: {message}");
        assert!(message.contains("`smoke`"), "got: {message}");
    }

    #[test]
    fn a_filter_does_not_hide_an_invalid_case() {
        let mut cases = loaded(vec![echo(json!(1), Vec::new())]);
        cases[0].case.layer = Some("api".to_string());
        let mut broken = LoadedCase::new(
            "broken.yaml".into(),
            test_case(
                "broken",
                vec![Step {
                    action: "no.such.step".to_string(),
                    args: json!({}),
                    expect: Vec::new(),
                    optional: false,
                    retry: None,
                    save: Vec::new(),
                    location: Location::UNKNOWN,
                    args_location: Location::UNKNOWN,
                    retry_location: Location::UNKNOWN,
                    arg_locations: Vec::new(),
                }],
            ),
        );
        broken.case.layer = Some("cli".to_string());
        cases.push(broken);
        let filters = Filters {
            layer: vec!["api".to_string()],
            ..Filters::default()
        };

        let outcome = run(
            &cases,
            &registry(),
            &EventBus::new(),
            None,
            &filters,
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::InvalidCase);
        let RunOutcome::Rejected { errors } = outcome else {
            panic!("the invalid case must reject the run");
        };
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].file.ends_with("broken.yaml"),
            "got: {:?}",
            errors[0].file
        );
    }

    #[test]
    fn cases_that_finish_in_another_order_are_reported_in_discovery_order() {
        // The first case waits longest, so under four jobs the last one
        // finishes first: a report collected as the cases finish would come out
        // in the opposite order.
        let mut cases = Vec::new();
        for (name, millis) in [("a", 400_u64), ("b", 200), ("c", 100), ("d", 0)] {
            cases.push(LoadedCase::new(
                format!("{name}.yaml").into(),
                test_case(name, vec![wait(millis, json!(name))]),
            ));
        }

        let finished = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorder = std::sync::Arc::clone(&finished);
        let mut bus = EventBus::new();
        bus.subscribe(move |event| {
            if let Event::CaseFinished { case, .. } = event {
                recorder
                    .lock()
                    .expect("the recording mutex is poisoned")
                    .push(*case);
            }
        });

        let outcome = run(
            &cases,
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            4,
        );

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_ne!(
            *finished.lock().expect("the recording mutex is poisoned"),
            vec![0, 1, 2, 3],
            "the cases must finish out of order, or this test proves nothing"
        );
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        let names: Vec<&str> = report.cases.iter().map(|case| case.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["a", "b", "c", "d"],
            "the report must follow the discovery order, not the completion order"
        );
    }

    #[test]
    fn a_job_count_outside_the_range_still_runs_every_case_once() {
        let cases: Vec<LoadedCase> = ["a", "b", "c"]
            .into_iter()
            .map(|name| {
                LoadedCase::new(
                    format!("{name}.yaml").into(),
                    test_case(name, vec![echo(json!(1), Vec::new())]),
                )
            })
            .collect();

        for jobs in [usize::MAX, 4, 1, 0] {
            let outcome = run(
                &cases,
                &registry(),
                &EventBus::new(),
                None,
                &Filters::default(),
                &mut Secrets::new(),
                jobs,
            );
            let RunOutcome::Completed(report) = outcome else {
                panic!("the run must complete with {jobs} jobs");
            };
            assert_eq!(report.cases.len(), 3, "with {jobs} jobs");
            for case in &report.cases {
                assert_eq!(case.steps.len(), 1, "with {jobs} jobs: {case:?}");
            }
            for name in ["a", "b", "c"] {
                let count = report.cases.iter().filter(|case| case.name == name).count();
                assert_eq!(count, 1, "`{name}` must run exactly once with {jobs} jobs");
            }
        }
    }

    #[test]
    fn one_case_keeps_its_events_in_order_when_cases_run_at_the_same_time() {
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorder = std::sync::Arc::clone(&seen);
        let mut bus = EventBus::new();
        bus.subscribe(move |event| {
            if let Event::StepStarted { case, step, .. } | Event::StepFinished { case, step, .. } =
                event
            {
                recorder
                    .lock()
                    .expect("the recording mutex is poisoned")
                    .push((*case, *step));
            }
        });
        let cases: Vec<LoadedCase> = (0..3)
            .map(|index| {
                LoadedCase::new(
                    format!("case-{index}.yaml").into(),
                    test_case(
                        &format!("case {index}"),
                        vec![wait(20, json!(1)), wait(10, json!(2))],
                    ),
                )
            })
            .collect();

        let outcome = run(
            &cases,
            &registry(),
            &bus,
            None,
            &Filters::default(),
            &mut Secrets::new(),
            3,
        );

        assert!(outcome.is_ok(), "{outcome:?}");
        let seen = seen.lock().expect("the recording mutex is poisoned");
        for case in 0..3 {
            let steps: Vec<usize> = seen
                .iter()
                .filter(|(recorded, _)| *recorded == case)
                .map(|(_, step)| *step)
                .collect();
            assert_eq!(
                steps,
                vec![0, 0, 1, 1],
                "case {case} must see its own steps in order, whatever the other cases do"
            );
        }
    }

    #[test]
    fn every_failing_case_of_a_parallel_run_gets_its_own_complete_bundle() {
        let dir =
            std::env::temp_dir().join(format!("da-runner-parallel-bundles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the fixture directory must be created");

        let mut cases = Vec::new();
        for index in 0..3 {
            let source = dir.join(format!("case-{index}.yaml"));
            std::fs::write(&source, "name: case\nsteps: []\n")
                .expect("the case file must be written");
            let mut failing = echo(json!("wrong"), Vec::new());
            failing.expect = vec![crate::core::case::Expectation {
                path: "$".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!("right")),
            }];
            cases.push(LoadedCase::new(
                source,
                test_case(&format!("case {index}"), vec![failing]),
            ));
        }

        let mut bundles = FailureBundles::new(dir.join("failures"));
        let outcome = run(
            &cases,
            &registry(),
            &EventBus::new(),
            Some(&mut bundles),
            &Filters::default(),
            &mut Secrets::new(),
            3,
        );

        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        assert!(report.bundle_errors.is_empty(), "{report:?}");
        let mut directories = std::collections::BTreeSet::new();
        for case in &report.cases {
            let bundle = case
                .bundle
                .as_ref()
                .expect("every failing case must get a bundle");
            assert!(bundle.join("meta.json").is_file(), "{bundle:?}");
            assert!(bundle.join("report.json").is_file(), "{bundle:?}");
            directories.insert(
                bundle
                    .file_name()
                    .expect("a bundle directory has a name")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        assert_eq!(
            directories,
            ["0-case-0", "1-case-1", "2-case-2"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn run_one_case(case: Case) -> RunOutcome {
        let registry = registry();
        run(
            &[LoadedCase::new("case.yaml".into(), case)],
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        )
    }

    #[test]
    fn observations_are_merged_into_the_result_before_the_assertions() {
        let mut case = test_case(
            "observed",
            vec![echo(
                json!(1),
                vec![crate::core::case::Expectation {
                    path: "$.observed.app_log.note".to_string(),
                    matcher: crate::core::case::Matcher::Equals(json!("hello")),
                }],
            )],
        );
        case.observe = vec![observation(
            "app_log",
            "test.watch",
            json!({"note": "hello"}),
        )];

        let outcome = run_one_case(case);

        assert!(outcome.is_ok(), "{outcome:?}");
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        let result = report.cases[0].steps[0]
            .result
            .as_ref()
            .expect("a passed step keeps its result");
        assert_eq!(result["value"], json!(1), "the step result must be kept");
        assert_eq!(
            result["observed"]["app_log"]["note"],
            json!("hello"),
            "the observation must be merged under `observed`"
        );
    }

    #[test]
    fn a_result_that_is_not_an_object_keeps_the_observation_under_value() {
        let mut case = test_case(
            "scalar",
            vec![Step {
                action: "test.scalar".to_string(),
                args: json!({}),
                expect: vec![
                    crate::core::case::Expectation {
                        path: "$.value".to_string(),
                        matcher: crate::core::case::Matcher::Equals(json!(5)),
                    },
                    crate::core::case::Expectation {
                        path: "$.observed.app_log.note".to_string(),
                        matcher: crate::core::case::Matcher::Equals(json!("hello")),
                    },
                ],
                optional: false,
                retry: None,
                save: Vec::new(),
                location: Location::UNKNOWN,
                args_location: Location::UNKNOWN,
                retry_location: Location::UNKNOWN,
                arg_locations: Vec::new(),
            }],
        );
        case.observe = vec![observation(
            "app_log",
            "test.watch",
            json!({"note": "hello"}),
        )];

        let outcome = run_one_case(case);

        assert!(outcome.is_ok(), "{outcome:?}");
    }

    #[test]
    fn an_observer_that_cannot_collect_makes_the_step_an_environment_error() {
        let mut case = test_case("broken", vec![echo(json!(1), Vec::new())]);
        case.observe = vec![observation("app_log", "test.broken", json!({}))];

        let outcome = run_one_case(case);

        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::Environment,
            "{outcome:?}"
        );
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete");
        };
        let problem = report.cases[0].steps[0]
            .error
            .as_ref()
            .expect("the step must carry the observer's problem");
        assert_eq!(problem.kind, ProblemKind::Environment);
        assert!(problem.message.contains("app_log"), "{problem:?}");
        assert!(problem.message.contains("test.broken"), "{problem:?}");
        assert!(problem.message.contains("app.log"), "{problem:?}");
    }

    #[test]
    fn an_unknown_observation_rejects_the_run_before_any_step_runs() {
        let mut case = test_case("unknown", vec![echo(json!(1), Vec::new())]);
        case.observe = vec![observation("app_log", "test.missing", json!({}))];

        let outcome = run_one_case(case);

        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::InvalidCase,
            "{outcome:?}"
        );
        let RunOutcome::Rejected { errors } = outcome else {
            panic!("the run must be rejected");
        };
        assert!(
            errors[0].message.contains("test.missing"),
            "{:?}",
            errors[0]
        );
        assert!(
            errors[0]
                .message
                .contains("registered observers: `test.broken`, `test.watch`"),
            "the message must list the registered observers, got: {:?}",
            errors[0]
        );
    }

    #[test]
    fn observation_arguments_that_do_not_validate_reject_the_run() {
        let mut case = test_case("arguments", vec![echo(json!(1), Vec::new())]);
        case.observe = vec![observation("app_log", "test.watch", json!({}))];

        let outcome = run_one_case(case);

        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::InvalidCase,
            "{outcome:?}"
        );
        let RunOutcome::Rejected { errors } = outcome else {
            panic!("the run must be rejected");
        };
        assert!(errors[0].message.contains("app_log"), "{:?}", errors[0]);
        assert!(errors[0].message.contains("note"), "{:?}", errors[0]);
    }

    #[test]
    fn retry_rejects_steps_whose_check_retry_refuses_in_preflight() {
        let mut step = echo(json!("hi"), Vec::new());
        step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!("hi")),
            }],
            timeout_ms: 500,
            interval_ms: 20,
        });
        let outcome = run(
            &loaded(vec![step]),
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::InvalidCase);
        let RunOutcome::Rejected { errors } = outcome else {
            panic!("check_retry failure must reject before running");
        };
        assert!(errors[0].message.contains("test.echo"), "{:?}", errors[0]);
        assert!(
            errors[0].message.contains("cannot use `retry`"),
            "{:?}",
            errors[0]
        );
    }

    #[test]
    fn retry_retries_execution_and_timeout_errors_then_passes_and_isolates_observations() {
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        static OBSERVER_CALLS: AtomicUsize = AtomicUsize::new(0);

        struct AttemptObserver(usize);

        impl Observer for AttemptObserver {
            fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
                self.0 = OBSERVER_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(())
            }

            fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
                Ok(json!({ "attempt": self.0 }))
            }
        }

        let mut reg = registry();
        reg.register(StepDefinition {
            name: "test.flaky",
            description: "Fails execution, then timeout, then returns ready.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::allow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| {
                let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                match n {
                    1 => Err(StepError::Execution("not ready yet".to_string())),
                    2 => Err(StepError::Timeout("timed out once".to_string())),
                    3 => Ok(json!({ "ready": false, "attempt": n })),
                    _ => Ok(json!({ "ready": true, "attempt": n })),
                }
            },
        })
        .expect("flaky step must register");
        reg.register_observer(crate::core::observer::ObserverDefinition {
            name: "test.attempt",
            description: "Records attempt number.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            create: |_| Ok(Box::new(AttemptObserver(0))),
        })
        .expect("attempt observer must register");

        ATTEMPTS.store(0, Ordering::SeqCst);
        OBSERVER_CALLS.store(0, Ordering::SeqCst);

        let mut step = failing("test.flaky");
        step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![
                Expectation {
                    path: "$.ready".to_string(),
                    matcher: crate::core::case::Matcher::Equals(json!(true)),
                },
                Expectation {
                    path: "$.observed.snap.attempt".to_string(),
                    matcher: crate::core::case::Matcher::Equals(json!(4)),
                },
            ],
            timeout_ms: 2000,
            interval_ms: 10,
        });
        step.expect = vec![Expectation {
            path: "$.attempt".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(4)),
        }];
        step.save = vec![SavedValue {
            name: "attempts".to_string(),
            path: "$.attempt".to_string(),
        }];

        let mut case = test_case("retry", vec![step, echo(json!("${attempts}"), Vec::new())]);
        case.observe = vec![observation("snap", "test.attempt", json!({}))];

        let outcome = run(
            &[LoadedCase::new("retry.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert!(outcome.is_ok(), "{outcome:?}");
        let report = one_case(outcome);
        assert_eq!(report.steps[0].assertions.len(), 3);
        assert!(report.steps[0].assertions.iter().all(|a| a.passed));
        let result = report.steps[0]
            .result
            .as_ref()
            .expect("step result must be recorded");
        assert_eq!(result["observed"]["snap"]["attempt"], json!(4));
        assert_eq!(
            report.steps[1].result.as_ref().map(|v| &v["value"]),
            Some(&json!("4"))
        );
    }

    #[test]
    fn retry_aborts_immediately_on_invalid_arguments_and_environment_errors() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);

        let mut reg = registry();
        for (name, fail_env) in [("test.retry_env", true), ("test.retry_invalid", false)] {
            let step_def = if fail_env {
                StepDefinition {
                    name,
                    description: "Fails environment.",
                    args_schema: json!({"type": "object"}),
                    validate: |_| Ok(()),
                    check_retry: crate::core::registry::allow_retry,
                    lint_warnings: crate::core::registry::no_lint_warnings,
                    run: |_, _| {
                        CALLS.fetch_add(1, Ordering::SeqCst);
                        Err(StepError::Environment("down".to_string()))
                    },
                }
            } else {
                StepDefinition {
                    name,
                    description: "Fails invalid arguments.",
                    args_schema: json!({"type": "object"}),
                    validate: |_| Ok(()),
                    check_retry: crate::core::registry::allow_retry,
                    lint_warnings: crate::core::registry::no_lint_warnings,
                    run: |_, _| {
                        CALLS.fetch_add(1, Ordering::SeqCst);
                        Err(StepError::InvalidArguments("bad arg".to_string()))
                    },
                }
            };
            reg.register(step_def).expect("test step must register");
        }

        for (action, expected_exit) in [
            ("test.retry_env", crate::exit::ExitCode::Environment),
            ("test.retry_invalid", crate::exit::ExitCode::InvalidCase),
        ] {
            CALLS.store(0, Ordering::SeqCst);
            let mut step = failing(action);
            step.retry = Some(crate::core::case::RetryPolicy {
                until: vec![Expectation {
                    path: "$".to_string(),
                    matcher: crate::core::case::Matcher::Exists(true),
                }],
                timeout_ms: 2000,
                interval_ms: 10,
            });

            let outcome = run(
                &loaded(vec![step]),
                &reg,
                &EventBus::new(),
                None,
                &Filters::default(),
                &mut Secrets::new(),
                1,
            );

            assert_eq!(outcome.exit_code(), expected_exit, "{action}");
            assert_eq!(
                CALLS.load(Ordering::SeqCst),
                1,
                "{action} must stop after the first fatal error"
            );
        }
    }

    /// A session-backed event buffer modeling observers that only drain in `collect`.
    struct BufferedEvents(Vec<String>);

    impl Session for BufferedEvents {
        fn close(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    struct DrainingObserver;

    impl Observer for DrainingObserver {
        fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
            // Deliberately leaves any uncollected entries untouched, matching
            // observers whose `collect` drains the step's completed events.
            Ok(())
        }

        fn collect(&mut self, sessions: &mut Sessions) -> Result<Value, ObserverError> {
            let events = match sessions
                .get::<BufferedEvents>("test.buffered")
                .map_err(ObserverError::Environment)?
            {
                Some(buffer) => std::mem::take(&mut buffer.0),
                None => Vec::new(),
            };
            Ok(json!({ "events": events }))
        }
    }

    #[test]
    fn retry_discards_stateful_observer_state_from_failed_execution_and_timeout_attempts() {
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

        let mut reg = registry();
        reg.register(StepDefinition {
            name: "test.buffered_flaky",
            description: "Records buffered events across execution, timeout, and ready attempts.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::allow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, sessions| {
                let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                let buffer = sessions
                    .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                    .map_err(StepError::Environment)?;
                match n {
                    1 => {
                        buffer.0.push("attempt-1-exec".to_string());
                        Err(StepError::Execution("not ready yet".to_string()))
                    }
                    2 => {
                        buffer.0.push("attempt-2-timeout".to_string());
                        Err(StepError::Timeout("timed out once".to_string()))
                    }
                    3 => {
                        buffer.0.push("attempt-3-ok".to_string());
                        Ok(json!({ "ready": true, "attempt": n }))
                    }
                    _ => panic!("unexpected extra attempt {n}"),
                }
            },
        })
        .expect("buffered flaky step must register");
        reg.register_observer(crate::core::observer::ObserverDefinition {
            name: "test.draining",
            description: "Drains buffered events on collect.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            create: |_| Ok(Box::new(DrainingObserver)),
        })
        .expect("draining observer must register");

        ATTEMPTS.store(0, Ordering::SeqCst);

        let mut step = failing("test.buffered_flaky");
        step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$.ready".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(true)),
            }],
            timeout_ms: 2000,
            interval_ms: 10,
        });
        step.expect = vec![Expectation {
            path: "$.observed.buf.events".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(["attempt-3-ok"])),
        }];

        let mut case = test_case("retry-drains-observer", vec![step]);
        case.observe = vec![observation("buf", "test.draining", json!({}))];

        let outcome = run(
            &[LoadedCase::new("retry-drain.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 3);
        let report = one_case(outcome);
        let result = report.steps[0]
            .result
            .as_ref()
            .expect("step result must be recorded");
        assert_eq!(
            result["observed"]["buf"]["events"],
            json!(["attempt-3-ok"]),
            "failed attempt events must never leak into the final observation: {result}"
        );
    }

    #[test]
    fn optional_skipped_step_discards_observer_state_before_next_step() {
        let mut reg = registry();
        reg.register(StepDefinition {
            name: "test.emit_and_fail",
            description: "Emits a buffered event then fails execution.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, sessions| {
                let buffer = sessions
                    .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                    .map_err(StepError::Environment)?;
                buffer.0.push("stale-optional".to_string());
                Err(StepError::Execution("optional failure".to_string()))
            },
        })
        .expect("emit-and-fail step must register");
        reg.register(StepDefinition {
            name: "test.emit_and_ok",
            description: "Emits a buffered event then succeeds.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, sessions| {
                let buffer = sessions
                    .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                    .map_err(StepError::Environment)?;
                buffer.0.push("second-step-ok".to_string());
                Ok(json!({ "ok": true }))
            },
        })
        .expect("emit-and-ok step must register");
        reg.register_observer(crate::core::observer::ObserverDefinition {
            name: "test.draining",
            description: "Drains buffered events on collect.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            create: |_| Ok(Box::new(DrainingObserver)),
        })
        .expect("draining observer must register");

        let mut first = failing("test.emit_and_fail");
        first.optional = true;
        let mut second = failing("test.emit_and_ok");
        second.expect = vec![Expectation {
            path: "$.observed.buf.events".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(["second-step-ok"])),
        }];

        let mut case = test_case("optional-drains-observer", vec![first, second]);
        case.observe = vec![observation("buf", "test.draining", json!({}))];

        let outcome = run(
            &[LoadedCase::new("optional-drain.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert!(outcome.is_ok(), "{outcome:?}");
        let report = one_case(outcome);
        assert_eq!(report.steps[0].status, StepStatus::Skipped);
        let result = report.steps[1]
            .result
            .as_ref()
            .expect("second step result must be recorded");
        assert_eq!(
            result["observed"]["buf"]["events"],
            json!(["second-step-ok"])
        );
    }

    #[test]
    fn retry_aborts_immediately_if_observer_collect_fails_after_retryable_step_error() {
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

        let mut reg = registry();
        reg.register(StepDefinition {
            name: "test.retry_exec",
            description: "Fails execution.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::allow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| {
                ATTEMPTS.fetch_add(1, Ordering::SeqCst);
                Err(StepError::Execution("not ready".to_string()))
            },
        })
        .expect("test step must register");

        ATTEMPTS.store(0, Ordering::SeqCst);
        let mut step = failing("test.retry_exec");
        step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$".to_string(),
                matcher: crate::core::case::Matcher::Exists(true),
            }],
            timeout_ms: 2000,
            interval_ms: 10,
        });
        let mut case = test_case("broken-collect-aborts-retry", vec![step]);
        case.observe = vec![observation("app_log", "test.broken", json!({}))];

        let outcome = run(
            &[LoadedCase::new("broken-retry.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Environment);
        assert_eq!(
            ATTEMPTS.load(Ordering::SeqCst),
            1,
            "observer environment failure must stop retry after attempt 1"
        );
    }

    #[test]
    fn retry_stops_without_starting_new_attempt_when_interval_exceeds_remaining_budget() {
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        static OBSERVER_CALLS: AtomicUsize = AtomicUsize::new(0);

        struct AttemptObserver(usize);

        impl Observer for AttemptObserver {
            fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
                self.0 = OBSERVER_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(())
            }

            fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
                Ok(json!({ "attempt": self.0 }))
            }
        }

        let mut reg = registry();
        reg.register(StepDefinition {
            name: "test.count_until",
            description: "Fails until on attempt 1 and succeeds on attempt 2.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::allow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| {
                let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({ "ready": n >= 2, "attempt": n }))
            },
        })
        .expect("count_until step must register");
        reg.register(StepDefinition {
            name: "test.count_error",
            description: "Emits buffered event and fails with Execution/Timeout.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::allow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |args, sessions| {
                let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                let buffer = sessions
                    .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                    .map_err(StepError::Environment)?;
                buffer.0.push(format!("failed-attempt-{n}"));
                if args.get("timeout").and_then(Value::as_bool) == Some(true) {
                    Err(StepError::Timeout(format!("timed out on attempt {n}")))
                } else {
                    Err(StepError::Execution(format!("exec error on attempt {n}")))
                }
            },
        })
        .expect("count_error step must register");
        reg.register(StepDefinition {
            name: "test.emit_and_ok",
            description: "Emits a buffered event then succeeds.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, sessions| {
                let buffer = sessions
                    .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                    .map_err(StepError::Environment)?;
                buffer.0.push("second-step-ok".to_string());
                Ok(json!({ "ok": true }))
            },
        })
        .expect("emit_and_ok step must register");
        reg.register_observer(crate::core::observer::ObserverDefinition {
            name: "test.attempt",
            description: "Records attempt number.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            create: |_| Ok(Box::new(AttemptObserver(0))),
        })
        .expect("attempt observer must register");
        reg.register_observer(crate::core::observer::ObserverDefinition {
            name: "test.draining",
            description: "Drains buffered events on collect.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            create: |_| Ok(Box::new(DrainingObserver)),
        })
        .expect("draining observer must register");

        // 1. Failed `until`: keeps attempt 1's failed result and does not start attempt 2.
        ATTEMPTS.store(0, Ordering::SeqCst);
        OBSERVER_CALLS.store(0, Ordering::SeqCst);
        let mut step = failing("test.count_until");
        step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$.ready".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(true)),
            }],
            timeout_ms: 150,
            interval_ms: 1000,
        });
        let mut case = test_case("interval-exceeds-budget-until", vec![step]);
        case.observe = vec![observation("snap", "test.attempt", json!({}))];

        let outcome = run(
            &[LoadedCase::new("until-over.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
        let report = one_case(outcome);
        assert_eq!(report.steps[0].status, StepStatus::Failed);
        assert_eq!(
            report.steps[0].result.as_ref().map(|v| &v["attempt"]),
            Some(&json!(1))
        );
        assert_eq!(
            report.steps[0]
                .result
                .as_ref()
                .map(|v| &v["observed"]["snap"]["attempt"]),
            Some(&json!(1))
        );

        // 2. Non-optional Execution and Timeout errors: keeps the last error and stops at 1 attempt.
        for (is_timeout, expected_exit, expected_kind, expected_msg) in [
            (
                false,
                crate::exit::ExitCode::TestFailure,
                ProblemKind::Execution,
                "exec error on attempt 1",
            ),
            (
                true,
                crate::exit::ExitCode::Timeout,
                ProblemKind::Timeout,
                "timed out on attempt 1",
            ),
        ] {
            ATTEMPTS.store(0, Ordering::SeqCst);
            let mut err_step = failing("test.count_error");
            err_step.args = json!({ "timeout": is_timeout });
            err_step.retry = Some(crate::core::case::RetryPolicy {
                until: vec![Expectation {
                    path: "$".to_string(),
                    matcher: crate::core::case::Matcher::Exists(true),
                }],
                timeout_ms: 150,
                interval_ms: 1000,
            });
            let mut case = test_case("interval-exceeds-budget-non-optional-error", vec![err_step]);
            case.observe = vec![observation("buf", "test.draining", json!({}))];

            let outcome = run(
                &[LoadedCase::new("err-over-non-opt.yaml".into(), case)],
                &reg,
                &EventBus::new(),
                None,
                &Filters::default(),
                &mut Secrets::new(),
                1,
            );
            assert_eq!(outcome.exit_code(), expected_exit);
            assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
            let report = one_case(outcome);
            assert_eq!(report.steps[0].status, StepStatus::Error);
            let error = report.steps[0].error.as_ref().expect("last error kept");
            assert_eq!(error.kind, expected_kind);
            assert_eq!(error.message, expected_msg);
        }

        // 3. Optional Execution and Timeout errors: keeps last error, skips step, drains observer.
        for is_timeout in [false, true] {
            ATTEMPTS.store(0, Ordering::SeqCst);
            let mut err_step = failing("test.count_error");
            err_step.args = json!({ "timeout": is_timeout });
            err_step.optional = true;
            err_step.retry = Some(crate::core::case::RetryPolicy {
                until: vec![Expectation {
                    path: "$".to_string(),
                    matcher: crate::core::case::Matcher::Exists(true),
                }],
                timeout_ms: 150,
                interval_ms: 1000,
            });
            let mut next = failing("test.emit_and_ok");
            next.expect = vec![Expectation {
                path: "$.observed.buf.events".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(["second-step-ok"])),
            }];
            let mut case = test_case("interval-exceeds-budget-error", vec![err_step, next]);
            case.observe = vec![observation("buf", "test.draining", json!({}))];

            let outcome = run(
                &[LoadedCase::new("err-over.yaml".into(), case)],
                &reg,
                &EventBus::new(),
                None,
                &Filters::default(),
                &mut Secrets::new(),
                1,
            );
            assert!(outcome.is_ok(), "{outcome:?}");
            assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
            let report = one_case(outcome);
            assert_eq!(report.steps[0].status, StepStatus::Skipped);
            let expected_kind = if is_timeout {
                ProblemKind::Timeout
            } else {
                ProblemKind::Execution
            };
            assert_eq!(
                report.steps[0].error.as_ref().map(|e| e.kind),
                Some(expected_kind)
            );
            assert_eq!(
                report.steps[1]
                    .result
                    .as_ref()
                    .map(|v| &v["observed"]["buf"]["events"]),
                Some(&json!(["second-step-ok"]))
            );
        }
    }

    #[test]
    fn retry_allows_already_in_flight_attempt_to_finish_after_deadline() {
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

        let mut reg = registry();
        reg.register(StepDefinition {
            name: "test.slow_once",
            description: "Sleeps longer than retry.timeout_ms and returns `ready`.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::allow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |args, sessions| {
                let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                std::thread::sleep(Duration::from_millis(60));
                let buffer = sessions
                    .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                    .map_err(StepError::Environment)?;
                buffer.0.push(format!("in-flight-{n}"));
                let ready = args.get("ready").and_then(Value::as_bool).unwrap_or(false);
                Ok(json!({ "ready": ready || n >= 2, "attempt": n }))
            },
        })
        .expect("slow_once step must register");
        reg.register_observer(crate::core::observer::ObserverDefinition {
            name: "test.draining",
            description: "Drains buffered events on collect.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            create: |_| Ok(Box::new(DrainingObserver)),
        })
        .expect("draining observer must register");

        // In-flight attempt started within budget passes `until` after deadline -> passes.
        ATTEMPTS.store(0, Ordering::SeqCst);
        let mut passing = failing("test.slow_once");
        passing.args = json!({ "ready": true });
        passing.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$.ready".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(true)),
            }],
            timeout_ms: 25,
            interval_ms: 10,
        });
        passing.expect = vec![Expectation {
            path: "$.observed.buf.events".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(["in-flight-1"])),
        }];
        passing.save = vec![SavedValue {
            name: "attempt".to_string(),
            path: "$.attempt".to_string(),
        }];
        let mut pass_case = test_case(
            "in-flight-pass",
            vec![passing, echo(json!("${attempt}"), Vec::new())],
        );
        pass_case.observe = vec![observation("buf", "test.draining", json!({}))];

        let pass_outcome = run(
            &[LoadedCase::new("in-flight-pass.yaml".into(), pass_case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert!(pass_outcome.is_ok(), "{pass_outcome:?}");
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
        let pass_report = one_case(pass_outcome);
        assert_eq!(
            pass_report.steps[1].result.as_ref().map(|v| &v["value"]),
            Some(&json!("1"))
        );

        // In-flight attempt started within budget fails `until` after deadline -> fails with attempt 1.
        ATTEMPTS.store(0, Ordering::SeqCst);
        let mut failing_step = failing("test.slow_once");
        failing_step.args = json!({ "ready": false });
        failing_step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$.ready".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(true)),
            }],
            timeout_ms: 25,
            interval_ms: 10,
        });
        let fail_outcome = run(
            &loaded(vec![failing_step]),
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(fail_outcome.exit_code(), crate::exit::ExitCode::TestFailure);
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
        let fail_report = one_case(fail_outcome);
        assert_eq!(
            fail_report.steps[0].result.as_ref().map(|v| &v["attempt"]),
            Some(&json!(1))
        );
        assert_eq!(
            fail_report.steps[0].result.as_ref().map(|v| &v["ready"]),
            Some(&json!(false))
        );
    }

    #[test]
    fn retry_wait_stops_when_sleep_exhausts_remaining_budget() {
        let now = Instant::now();

        let mut slept = false;
        assert!(
            !wait_before_next_attempt_with(
                Some(now + Duration::from_millis(50)),
                Duration::from_millis(100),
                |_| slept = true,
            ),
            "interval >= remaining must stop without sleeping"
        );
        assert!(!slept);

        let mut slept = false;
        assert!(
            wait_before_next_attempt_with(
                Some(now + Duration::from_millis(500)),
                Duration::from_millis(20),
                |_| slept = true,
            ),
            "remaining > interval with time left after sleep must allow another attempt"
        );
        assert!(slept);

        let mut slept = false;
        let tight_deadline = Instant::now() + Duration::from_millis(40);
        assert!(
            !wait_before_next_attempt_with(Some(tight_deadline), Duration::from_millis(10), |_| {
                slept = true;
                std::thread::sleep(Duration::from_millis(60));
            },),
            "sleep exhausting the remaining budget must prevent starting a new attempt"
        );
        assert!(slept);
    }

    #[test]
    fn run_single_step_persists_saved_vars_on_pass_only() {
        let reg = registry();
        let mut vars = BTreeMap::new();
        let mut secrets = Secrets::new();
        let mut sessions = Sessions::new();
        sessions.set_interactive(true);

        let pass_step = crate::core::case::parse_single_step(
            r#"{"use":"test.echo","with":{"value":"hello"},"expect":[{"path":"$","equals":"hello"}],"save":{"greeting":"$"}}"#,
        )
        .expect("step must parse");
        let report = run_single_step(&pass_step, &reg, &mut vars, &mut secrets, &mut sessions);
        assert_eq!(report.status, StepStatus::Passed);
        assert_eq!(vars.get("greeting").map(String::as_str), Some("hello"));

        let fail_step = crate::core::case::parse_single_step(
            r#"{"use":"test.echo","with":{"value":"bad"},"expect":[{"path":"$","equals":"good"}],"save":{"greeting":"$"}}"#,
        )
        .expect("step must parse");
        let report = run_single_step(&fail_step, &reg, &mut vars, &mut secrets, &mut sessions);
        assert_eq!(report.status, StepStatus::Failed);
        assert_eq!(
            vars.get("greeting").map(String::as_str),
            Some("hello"),
            "failed assertion must not overwrite saved variable"
        );
    }

    #[test]
    fn run_single_step_rejects_a_retry_policy_instead_of_ignoring_it() {
        let reg = registry();
        let mut vars = BTreeMap::new();
        let mut secrets = Secrets::new();
        let mut sessions = Sessions::new();
        sessions.set_interactive(true);

        let step = crate::core::case::parse_single_step(
            r#"{"use":"test.echo","with":{"value":"hello"},"retry":{"until":[{"path":"$","equals":"hello"}],"timeout_ms":50}}"#,
        )
        .expect("step must parse");
        assert!(
            step.retry.is_some(),
            "the shared parser must keep the policy for case mode"
        );

        let report = run_single_step(&step, &reg, &mut vars, &mut secrets, &mut sessions);
        assert_eq!(report.status, StepStatus::Error);
        let error = report.error.expect("rejection must carry its message");
        assert_eq!(error.kind, ProblemKind::InvalidInput);
        assert!(
            error
                .message
                .contains("cannot use `retry` in `da session step`"),
            "the limitation must be named: {}",
            error.message
        );
        assert!(
            vars.is_empty(),
            "a rejected step must not save variables or run an attempt"
        );
    }

    #[test]
    fn run_single_step_optional_skips_execution_and_keeps_invalid_input_error() {
        let reg = registry();
        let mut vars = BTreeMap::new();
        let mut secrets = Secrets::new();
        let mut sessions = Sessions::new();
        sessions.set_interactive(true);

        let optional_exec =
            crate::core::case::parse_single_step("test.execution: {}\noptional: true\n")
                .expect("optional execution step must parse");
        let exec_report =
            run_single_step(&optional_exec, &reg, &mut vars, &mut secrets, &mut sessions);
        assert_eq!(exec_report.status, StepStatus::Skipped);
        assert_eq!(
            exec_report.error.as_ref().map(|e| e.kind),
            Some(ProblemKind::Execution)
        );

        let optional_invalid =
            crate::core::case::parse_single_step("test.invalid: {}\noptional: true\n")
                .expect("optional invalid step must parse");
        let invalid_report = run_single_step(
            &optional_invalid,
            &reg,
            &mut vars,
            &mut secrets,
            &mut sessions,
        );
        assert_eq!(invalid_report.status, StepStatus::Error);
        assert_eq!(
            invalid_report.error.as_ref().map(|e| e.kind),
            Some(ProblemKind::InvalidInput)
        );
    }

    #[test]
    fn dynamic_step_validator_timeout_and_environment_preserve_problem_kind() {
        use crate::core::registry::{DynamicStepDefinition, disallow_retry, no_lint_warnings};

        let mut reg = Registry::new();
        reg.register_dynamic(DynamicStepDefinition {
            name: "dyn.timeout".to_string(),
            description: "Timeout during validation.".to_string(),
            args_schema: json!({"type": "object"}),
            validate: std::sync::Arc::new(|_| Err(StepError::Timeout("timed out".to_string()))),
            validate_session: None,
            check_retry: std::sync::Arc::new(disallow_retry),
            lint_warnings: std::sync::Arc::new(no_lint_warnings),
            run: std::sync::Arc::new(|_, _| Ok(json!({}))),
        })
        .expect("register dyn.timeout");
        reg.register_dynamic(DynamicStepDefinition {
            name: "dyn.env".to_string(),
            description: "Environment error during validation.".to_string(),
            args_schema: json!({"type": "object"}),
            validate: std::sync::Arc::new(|_| {
                Err(StepError::Environment("broken pipe".to_string()))
            }),
            validate_session: None,
            check_retry: std::sync::Arc::new(disallow_retry),
            lint_warnings: std::sync::Arc::new(no_lint_warnings),
            run: std::sync::Arc::new(|_, _| Ok(json!({}))),
        })
        .expect("register dyn.env");

        let timeout_step =
            crate::core::case::parse_single_step("dyn.timeout: {}\n").expect("parse dyn.timeout");
        let env_step =
            crate::core::case::parse_single_step("dyn.env: {}\n").expect("parse dyn.env");

        let timeout_outcome = run(
            &[LoadedCase::new(
                "timeout.yaml".into(),
                test_case("timeout", vec![timeout_step.clone()]),
            )],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(timeout_outcome.exit_code(), crate::exit::ExitCode::Timeout);

        let env_outcome = run(
            &[LoadedCase::new(
                "env.yaml".into(),
                test_case("env", vec![env_step.clone()]),
            )],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(env_outcome.exit_code(), crate::exit::ExitCode::Environment);

        let mut vars = BTreeMap::new();
        let mut secrets = Secrets::new();
        let mut sessions = Sessions::new();
        sessions.set_interactive(true);

        let single_timeout =
            run_single_step(&timeout_step, &reg, &mut vars, &mut secrets, &mut sessions);
        assert_eq!(
            single_timeout.error.as_ref().map(|e| e.kind),
            Some(ProblemKind::Timeout)
        );
        let single_env = run_single_step(&env_step, &reg, &mut vars, &mut secrets, &mut sessions);
        assert_eq!(
            single_env.error.as_ref().map(|e| e.kind),
            Some(ProblemKind::Environment)
        );
    }

    #[test]
    fn finally_steps_run_in_order_and_can_chain_saved_variables() {
        let mut main_create = echo(json!("created-id"), Vec::new());
        main_create.save = vec![SavedValue {
            name: "created".to_string(),
            path: "$".to_string(),
        }];
        let mut fin_one = echo(json!("fin-${created}"), Vec::new());
        fin_one.save = vec![SavedValue {
            name: "fin_val".to_string(),
            path: "$".to_string(),
        }];
        let fin_two = echo(json!("after-${fin_val}"), Vec::new());

        let mut case = test_case("finally-vars", vec![main_create]);
        case.finally = vec![fin_one, fin_two];

        let outcome = run(
            &[LoadedCase::new("finally-vars.yaml".into(), case)],
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        let report = one_case(outcome);
        assert_eq!(report.finally.len(), 2);
        assert_eq!(
            report.finally[1].result,
            Some(json!("after-fin-created-id"))
        );
    }

    #[test]
    fn finally_unwritten_save_variable_errors_unless_optional_and_never_skips_later_finally() {
        let mut main_fail = failing("test.execution");
        main_fail.save = vec![SavedValue {
            name: "resource_id".to_string(),
            path: "$.id".to_string(),
        }];

        let non_optional_cleanup = echo(json!("${resource_id}"), Vec::new());
        let mut optional_cleanup = echo(json!("${resource_id}"), Vec::new());
        optional_cleanup.optional = true;
        let final_cleanup = echo(json!("always"), Vec::new());

        let mut case = test_case("finally-unwritten-save", vec![main_fail]);
        case.finally = vec![non_optional_cleanup, optional_cleanup, final_cleanup];

        let loaded_case = vec![LoadedCase::new("finally-unwritten.yaml".into(), case)];
        assert!(
            preflight(&loaded_case, &registry(), &mut Secrets::new()).is_empty(),
            "preflight must allow finally steps to reference main step save variables"
        );

        let outcome = run(
            &loaded_case,
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
        let report = one_case(outcome);
        assert_eq!(report.status, CaseStatus::Error);
        assert_eq!(report.finally.len(), 3);
        assert_eq!(report.finally[0].status, StepStatus::Error);
        assert!(
            report.finally[0].error.as_ref().is_some_and(
                |e| e.kind == ProblemKind::Execution && e.message.contains("resource_id")
            ),
            "got: {:?}",
            report.finally[0]
        );
        assert_eq!(report.finally[1].status, StepStatus::Skipped);
        assert_eq!(report.finally[2].status, StepStatus::Passed);
        assert_eq!(report.finally[2].result, Some(json!("always")));
    }

    #[test]
    fn preflight_warnings_collect_step_warnings_without_rejecting_the_case() {
        let mut registry = registry();
        registry
            .register(StepDefinition {
                name: "test.fragile",
                description: "Valid but fragile.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: |args: &Value| {
                    vec![format!(
                        "is fragile because `{}`",
                        args.get("why").and_then(Value::as_str).unwrap_or("unknown")
                    )]
                },
                run: |_, _| Ok(Value::Null),
            })
            .expect("the fragile test step must register");
        let fragile = Step {
            action: "test.fragile".to_string(),
            args: json!({"why": "coordinates"}),
            expect: Vec::new(),
            optional: false,
            retry: None,
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        };
        let loaded_case = loaded(vec![fragile, echo(json!("ok"), Vec::new())]);
        let mut secrets = Secrets::new();

        assert!(
            preflight(&loaded_case, &registry, &mut Secrets::new()).is_empty(),
            "a warning must never reject a case"
        );
        let warnings = preflight_warnings(&loaded_case, &registry, &mut secrets);

        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
        assert_eq!(warnings[0].file, std::path::PathBuf::from("case.yaml"));
        assert!(
            warnings[0].message.contains("`test.fragile`"),
            "got: {}",
            warnings[0].message
        );
        assert!(
            warnings[0]
                .message
                .contains("is fragile because `coordinates`"),
            "got: {}",
            warnings[0].message
        );
        assert!(
            warnings[0].message.contains("line"),
            "a warning must name its location, got: {}",
            warnings[0].message
        );
        assert!(
            preflight_warnings(&loaded_case, &registry, &mut Secrets::new())
                .iter()
                .all(|warning| !warning.message.contains("test.echo")),
            "a step without a warning hook must not warn"
        );
    }

    #[test]
    fn single_step_with_observations_collects_before_expect_and_save_and_redacts() {
        struct StubObserver(String);
        impl Observer for StubObserver {
            fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
                Ok(())
            }

            fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
                Ok(json!({ "line": self.0 }))
            }
        }

        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.echo",
                description: "echo input",
                args_schema: json!({"type": "object"}),
                validate: |_args| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |args, _sessions| Ok(json!({ "reply": args["msg"] })),
            })
            .expect("register test.echo");
        registry
            .register_observer(crate::core::observer::ObserverDefinition {
                name: "test.obs",
                description: "stub observer",
                args_schema: json!({"type": "object"}),
                validate: |_args| Ok(()),
                create: |args| {
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ObserverError::InvalidArguments("needs text".to_string()))?;
                    Ok(Box::new(StubObserver(text.to_string())))
                },
            })
            .expect("register test.obs");

        let mut vars = BTreeMap::new();
        vars.insert("saved_prior".to_string(), "should-not-leak".to_string());
        let mut secrets = Secrets::new();
        secrets.record("s3cr3t-obs");

        let step = Step {
            action: "test.echo".to_string(),
            args: json!({ "msg": "s3cr3t-obs" }),
            expect: vec![
                Expectation {
                    path: "$.observed.probe.line".to_string(),
                    matcher: crate::core::case::Matcher::Contains(json!("observed-ok")),
                },
                Expectation {
                    path: "$.reply".to_string(),
                    matcher: crate::core::case::Matcher::Contains(json!("s3cr3t-obs")),
                },
            ],
            save: vec![crate::core::case::SavedValue {
                name: "obs_line".to_string(),
                path: "$.observed.probe.line".to_string(),
            }],
            retry: None,
            optional: false,
            location: serde_saphyr::Location::UNKNOWN,
            args_location: serde_saphyr::Location::UNKNOWN,
            retry_location: serde_saphyr::Location::UNKNOWN,
            arg_locations: Vec::new(),
        };
        let observations = vec![Observation {
            name: "probe".to_string(),
            kind: "test.obs".to_string(),
            args: json!({ "text": "observed-ok s3cr3t-obs" }),
            location: serde_saphyr::Location::UNKNOWN,
            args_location: serde_saphyr::Location::UNKNOWN,
        }];

        let mut sessions = Sessions::new();
        let report = run_single_step_with_observations(
            &step,
            &observations,
            &registry,
            &mut vars,
            &mut secrets,
            &mut sessions,
        );

        assert_eq!(report.status, StepStatus::Passed);
        assert_eq!(report.args, Some(json!({ "msg": "***" })));
        assert_eq!(
            report.result,
            Some(json!({
                "reply": "***",
                "observed": {
                    "probe": { "line": "observed-ok ***" }
                }
            }))
        );
        assert_eq!(
            report.saved.get("obs_line").map(String::as_str),
            Some("observed-ok ***")
        );
        assert_eq!(
            vars.get("obs_line").map(String::as_str),
            Some("observed-ok s3cr3t-obs")
        );
    }

    #[test]
    fn cancel_token_skips_remaining_steps_runs_finally_and_closes_sessions_in_reverse() {
        use crate::core::session::Session;
        use std::sync::OnceLock;

        static EVENTS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
        static TOKEN: OnceLock<Mutex<Option<CancelToken>>> = OnceLock::new();
        let events = EVENTS.get_or_init(|| Mutex::new(Vec::new()));
        lock(events).clear();

        struct OrderedSession(&'static str);
        impl Session for OrderedSession {
            fn close(&mut self) -> Result<(), String> {
                lock(EVENTS.get().expect("events")).push(format!("close:{}", self.0));
                Ok(())
            }
        }

        let cancel = CancelToken::new();
        *lock(TOKEN.get_or_init(|| Mutex::new(None))) = Some(cancel.clone());

        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.open_and_cancel",
                description: "opens two sessions and cancels the token",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_args, sessions| {
                    let _ = sessions
                        .get_or_create("first", || Ok(OrderedSession("first")))
                        .map_err(StepError::Environment)?;
                    let _ = sessions
                        .get_or_create("second", || Ok(OrderedSession("second")))
                        .map_err(StepError::Environment)?;
                    lock(EVENTS.get().expect("events")).push("step:first".to_string());
                    if let Some(tok) = lock(TOKEN.get().expect("token")).as_ref() {
                        tok.cancel();
                    }
                    Ok(json!({ "ok": true }))
                },
            })
            .expect("register open_and_cancel");
        registry
            .register(StepDefinition {
                name: "test.never_runs",
                description: "must be skipped after cancellation",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_args, _sessions| {
                    lock(EVENTS.get().expect("events")).push("step:never_runs".to_string());
                    Ok(json!({ "ok": true }))
                },
            })
            .expect("register never_runs");
        registry
            .register(StepDefinition {
                name: "test.cleanup",
                description: "finally cleanup step",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_args, _sessions| {
                    lock(EVENTS.get().expect("events")).push("finally:cleanup".to_string());
                    Ok(json!({ "cleaned": true }))
                },
            })
            .expect("register cleanup");

        let case_a = load_case_text(
            "cases/a.yaml",
            "name: First\nsteps:\n  - test.open_and_cancel: {}\n  - test.never_runs: {}\nfinally:\n  - test.cleanup: {}\n",
        );
        let case_b = load_case_text(
            "cases/b.yaml",
            "name: Second\nsteps:\n  - test.never_runs: {}\n",
        );
        let outcome = run_configured(
            &[case_a, case_b],
            &registry,
            &EventBus::new(),
            RecordWriters::default(),
            &Filters::default(),
            &mut Secrets::new(),
            &RunConfig {
                jobs: 1,
                bail: false,
                retries: 2,
                cancel: Some(cancel),
                failure_handler: None,
                completion_sink: None,
            },
        );

        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Interrupted);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed interrupted report");
        };
        assert!(report.interrupted);
        assert_eq!(report.cases.len(), 1, "second queued case must not start");
        assert_eq!(report.not_run, 1);
        assert_eq!(
            report.cases[0].attempts, 1,
            "interruption must not trigger retries"
        );
        assert_eq!(report.cases[0].status, CaseStatus::Error);
        assert_eq!(report.cases[0].steps[0].status, StepStatus::Passed);
        assert_eq!(report.cases[0].steps[1].status, StepStatus::Skipped);
        assert_eq!(report.cases[0].finally[0].status, StepStatus::Passed);
        assert_eq!(
            *lock(events),
            vec![
                "step:first".to_string(),
                "finally:cleanup".to_string(),
                "close:second".to_string(),
                "close:first".to_string(),
            ]
        );
    }

    #[test]
    fn cancel_token_interrupts_retry_polling_promptly() {
        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.poll",
                description: "always returns pending",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::allow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_args, _sessions| Ok(json!({ "ready": false })),
            })
            .expect("register poll");

        let case = load_case_text(
            "cases/poll.yaml",
            "name: Poll\nsteps:\n  - test.poll: {}\n    retry:\n      timeout_ms: 10000\n      interval_ms: 5000\n      until:\n        - path: $.ready\n          equals: true\n",
        );
        let cancel = CancelToken::new();
        let bg = cancel.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            bg.cancel();
        });

        let started = Instant::now();
        let outcome = run_configured(
            &[case],
            &registry,
            &EventBus::new(),
            RecordWriters::default(),
            &Filters::default(),
            &mut Secrets::new(),
            &RunConfig {
                jobs: 1,
                bail: false,
                retries: 0,
                cancel: Some(cancel),
                failure_handler: None,
                completion_sink: None,
            },
        );
        let elapsed = started.elapsed();
        handle.join().expect("join background cancel thread");

        assert!(
            elapsed < Duration::from_secs(2),
            "cancel should wake retry polling promptly, took {elapsed:?}"
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Interrupted);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed report");
        };
        assert!(report.interrupted);
        assert_eq!(report.cases[0].status, CaseStatus::Error);
    }

    #[test]
    fn bail_stops_scheduling_queued_cases_and_tracks_not_run() {
        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.check",
                description: "returns pass argument",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |args, _sessions| Ok(json!({ "ok": args["ok"] })),
            })
            .expect("register check");

        let c1 = load_case_text(
            "cases/1.yaml",
            "name: FailFirst\nsteps:\n  - test.check: { ok: false }\n    expect:\n      - path: $.ok\n        equals: true\n",
        );
        let c2 = load_case_text(
            "cases/2.yaml",
            "name: SkippedSecond\nsteps:\n  - test.check: { ok: true }\n    expect:\n      - path: $.ok\n        equals: true\n",
        );
        let c3 = load_case_text(
            "cases/3.yaml",
            "name: SkippedThird\nsteps:\n  - test.check: { ok: true }\n    expect:\n      - path: $.ok\n        equals: true\n",
        );

        let outcome = run_configured(
            &[c1, c2, c3],
            &registry,
            &EventBus::new(),
            RecordWriters::default(),
            &Filters::default(),
            &mut Secrets::new(),
            &RunConfig {
                jobs: 1,
                bail: true,
                retries: 0,
                cancel: None,
                failure_handler: None,
                completion_sink: None,
            },
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed report");
        };
        assert!(report.bailed);
        assert!(!report.interrupted);
        assert_eq!(report.cases.len(), 1);
        assert_eq!(report.not_run, 2);
        assert_eq!(report.summary().not_run, 2);
    }

    #[test]
    fn retries_recover_flaky_case_after_clean_teardown_and_skip_invalid_input() {
        use crate::core::session::Session;
        use std::sync::OnceLock;

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        static CLOSES: AtomicUsize = AtomicUsize::new(0);
        static INVALID_CALLS: AtomicUsize = AtomicUsize::new(0);
        static LOCK_GUARD: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = lock(LOCK_GUARD.get_or_init(|| Mutex::new(())));
        CALLS.store(0, Ordering::SeqCst);
        CLOSES.store(0, Ordering::SeqCst);
        INVALID_CALLS.store(0, Ordering::SeqCst);

        struct CountingSession;
        impl Session for CountingSession {
            fn close(&mut self) -> Result<(), String> {
                CLOSES.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.flaky",
                description: "fails first attempt and passes second",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_args, sessions| {
                    let _ = sessions
                        .get_or_create("counting", || Ok(CountingSession))
                        .map_err(StepError::Environment)?;
                    let attempt = CALLS.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(json!({ "ok": attempt >= 2 }))
                },
            })
            .expect("register flaky");
        registry
            .register(StepDefinition {
                name: "test.invalid_runtime",
                description: "returns InvalidArguments at runtime",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_args, _sessions| {
                    INVALID_CALLS.fetch_add(1, Ordering::SeqCst);
                    Err(StepError::InvalidArguments("bad runtime arg".to_string()))
                },
            })
            .expect("register invalid_runtime");

        let flaky_case = load_case_text(
            "cases/flaky.yaml",
            "name: Flaky\nsteps:\n  - test.flaky: {}\n    expect:\n      - path: $.ok\n        equals: true\n",
        );
        let follow_up = load_case_text(
            "cases/follow.yaml",
            "name: FollowUp\nsteps:\n  - test.flaky: {}\n    expect:\n      - path: $.ok\n        equals: true\n",
        );

        let outcome = run_configured(
            &[flaky_case, follow_up],
            &registry,
            &EventBus::new(),
            RecordWriters::default(),
            &Filters::default(),
            &mut Secrets::new(),
            &RunConfig {
                jobs: 1,
                bail: true,
                retries: 2,
                cancel: None,
                failure_handler: None,
                completion_sink: None,
            },
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed report");
        };
        assert!(!report.bailed, "recovered flaky case must not trigger bail");
        assert_eq!(report.not_run, 0);
        assert_eq!(report.cases[0].status, CaseStatus::Passed);
        assert_eq!(report.cases[0].attempts, 2);
        assert!(report.cases[0].flaky);
        assert_eq!(report.cases[1].status, CaseStatus::Passed);
        assert_eq!(report.cases[1].attempts, 1);
        assert!(!report.cases[1].flaky);
        assert_eq!(report.summary().cases_passed, 2);
        assert_eq!(report.summary().cases_flaky, 1);
        assert_eq!(
            CLOSES.load(Ordering::SeqCst),
            3,
            "every attempt must close its own session cleanly"
        );

        let invalid_case = load_case_text(
            "cases/invalid.yaml",
            "name: Invalid\nsteps:\n  - test.invalid_runtime: {}\n",
        );
        let invalid_outcome = run_configured(
            &[invalid_case],
            &registry,
            &EventBus::new(),
            RecordWriters::default(),
            &Filters::default(),
            &mut Secrets::new(),
            &RunConfig {
                jobs: 1,
                bail: false,
                retries: 3,
                cancel: None,
                failure_handler: None,
                completion_sink: None,
            },
        );
        assert_eq!(
            invalid_outcome.exit_code(),
            crate::exit::ExitCode::InvalidCase
        );
        let RunOutcome::Completed(invalid_report) = invalid_outcome else {
            panic!("expected completed report");
        };
        assert_eq!(invalid_report.cases[0].attempts, 1);
        assert_eq!(INVALID_CALLS.load(Ordering::SeqCst), 1);
    }

    fn load_case_text(path: &str, yaml: &str) -> LoadedCase {
        let parsed = case::parse(yaml).expect("test case YAML must parse");
        LoadedCase {
            path: std::path::PathBuf::from(path),
            case_sha256: None,
            source_yaml: Some(yaml.to_string()),
            overridden_vars: Vec::new(),
            case: parsed,
            data_row: None,
        }
    }

    #[test]
    fn on_overlay_recovers_reactively_with_zero_happy_path_cost_and_strict_bounds() {
        use crate::core::registry::{StepDefinition, disallow_retry};
        use std::sync::atomic::AtomicUsize;

        static PROBE_CALLS: AtomicUsize = AtomicUsize::new(0);
        static DISMISS_CALLS: AtomicUsize = AtomicUsize::new(0);
        static OVERLAY_ACTIVE: AtomicUsize = AtomicUsize::new(0);
        static UNDECLARED_BLOCKER: AtomicUsize = AtomicUsize::new(0);
        static FAIL_DO: AtomicUsize = AtomicUsize::new(0);

        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "ui.click",
                description: "Clicks a target unless blocked by an overlay.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: |_| Vec::new(),
                run: |args: &Value, _sessions: &mut Sessions| {
                    if let Some(kind) = args.get("force_error").and_then(Value::as_str) {
                        return match kind {
                            "env" => Err(StepError::Environment("target lost".to_string())),
                            "assertion_payload" => Ok(json!({"ok": false})),
                            _ => Err(StepError::Execution("blocked".to_string())),
                        };
                    }
                    if UNDECLARED_BLOCKER.load(Ordering::SeqCst) > 0 {
                        return Err(StepError::Execution(
                            "click intercepted by undeclared modal".to_string(),
                        ));
                    }
                    if OVERLAY_ACTIVE.load(Ordering::SeqCst) > 0 {
                        return Err(StepError::Timeout(
                            "timed out: click intercepted by overlay".to_string(),
                        ));
                    }
                    Ok(json!({"clicked": true}))
                },
            })
            .expect("register ui.click");
        registry
            .register(StepDefinition {
                name: "ui.probe",
                description: "Checks if a declared overlay is visible.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: |_| Vec::new(),
                run: |_args: &Value, _sessions: &mut Sessions| {
                    PROBE_CALLS.fetch_add(1, Ordering::SeqCst);
                    if OVERLAY_ACTIVE.load(Ordering::SeqCst) > 0 {
                        Ok(json!({"visible": true}))
                    } else {
                        Err(StepError::Execution("overlay absent".to_string()))
                    }
                },
            })
            .expect("register ui.probe");
        registry
            .register(StepDefinition {
                name: "ui.dismiss",
                description: "Dismisses one layer of overlay.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: |_| Vec::new(),
                run: |_args: &Value, _sessions: &mut Sessions| {
                    DISMISS_CALLS.fetch_add(1, Ordering::SeqCst);
                    if FAIL_DO.load(Ordering::SeqCst) > 0 {
                        return Err(StepError::Execution("close button detached".to_string()));
                    }
                    OVERLAY_ACTIVE.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!({"closed": true}))
                },
            })
            .expect("register ui.dismiss");

        let yaml = r#"
name: Reactive overlay test
on_overlay:
  - name: promo
    max_triggers: 2
    when:
      ui.probe: {}
      expect:
        - path: $.visible
          equals: true
    do:
      - ui.dismiss: {}
steps:
  - ui.click: {}
    expect:
      - path: $.clicked
        equals: true
"#;
        let case = load_case_text("cases/overlay.yaml", yaml);

        // 1. Happy path: zero overhead (probe never called).
        PROBE_CALLS.store(0, Ordering::SeqCst);
        DISMISS_CALLS.store(0, Ordering::SeqCst);
        OVERLAY_ACTIVE.store(0, Ordering::SeqCst);
        UNDECLARED_BLOCKER.store(0, Ordering::SeqCst);
        FAIL_DO.store(0, Ordering::SeqCst);
        let outcome = run(
            std::slice::from_ref(&case),
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
        assert_eq!(
            PROBE_CALLS.load(Ordering::SeqCst),
            0,
            "happy path must never evaluate on_overlay probes"
        );

        // 2. Stacked 2 overlays dismissed reactively on one step (within max_triggers=2 and per-step cap=2).
        OVERLAY_ACTIVE.store(2, Ordering::SeqCst);
        let outcome = run(
            std::slice::from_ref(&case),
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
        assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 2);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed report");
        };
        assert_eq!(report.cases[0].steps[0].overlays_dismissed.len(), 2);
        assert!(
            report.cases[0].steps[0]
                .overlays_dismissed
                .iter()
                .all(|d| d.rule == "promo" && d.dismissed)
        );

        // 3. 3rd stacked overlay hits bound (max_triggers=2 / per-step cap=2) and fails cleanly.
        DISMISS_CALLS.store(0, Ordering::SeqCst);
        OVERLAY_ACTIVE.store(3, Ordering::SeqCst);
        let outcome = run(
            std::slice::from_ref(&case),
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Timeout);
        assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 2);

        // 4. Undeclared error dialog is NEVER suppressed.
        OVERLAY_ACTIVE.store(0, Ordering::SeqCst);
        UNDECLARED_BLOCKER.store(1, Ordering::SeqCst);
        DISMISS_CALLS.store(0, Ordering::SeqCst);
        let outcome = run(
            std::slice::from_ref(&case),
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
        assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 0);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed report");
        };
        assert!(report.cases[0].steps[0].overlays_dismissed.is_empty());
        assert!(
            report.cases[0].steps[0]
                .error
                .as_ref()
                .is_some_and(|e| e.message.contains("undeclared modal"))
        );

        // 5. Environment error, assertion failure, and `finally` never run probes.
        UNDECLARED_BLOCKER.store(0, Ordering::SeqCst);
        OVERLAY_ACTIVE.store(1, Ordering::SeqCst);
        PROBE_CALLS.store(0, Ordering::SeqCst);
        let non_overlay_case = load_case_text(
            "cases/no-probe.yaml",
            r#"
name: Non-recoverable and finally
on_overlay:
  - name: promo
    when:
      ui.probe: {}
    do:
      - ui.dismiss: {}
steps:
  - ui.click:
      force_error: env
finally:
  - ui.click: {}
"#,
        );
        let outcome = run(
            &[non_overlay_case],
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Environment);
        assert_eq!(
            PROBE_CALLS.load(Ordering::SeqCst),
            0,
            "environment errors and finally steps must never trigger on_overlay"
        );

        // 6. Failed `do` step records `dismissed: false` and preserves failure without looping.
        OVERLAY_ACTIVE.store(1, Ordering::SeqCst);
        FAIL_DO.store(1, Ordering::SeqCst);
        DISMISS_CALLS.store(0, Ordering::SeqCst);
        let outcome = run(
            std::slice::from_ref(&case),
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Timeout);
        assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 1);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed report");
        };
        assert_eq!(report.cases[0].steps[0].overlays_dismissed.len(), 1);
        assert!(!report.cases[0].steps[0].overlays_dismissed[0].dismissed);
        assert!(
            report.cases[0].steps[0].overlays_dismissed[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("close button detached"))
        );

        // 7. Preflight rejects unknown steps and unknown variables inside `on_overlay`.
        let bad_case = load_case_text(
            "cases/bad-overlay.yaml",
            r#"
name: Bad overlay
on_overlay:
  - name: bad-rule
    when:
      unknown.probe: {}
    do:
      - ui.dismiss:
          label: "${missing_var}"
steps:
  - ui.click: {}
"#,
        );
        let errors = preflight(&[bad_case], &registry, &mut Secrets::new());
        assert_eq!(errors.len(), 2, "got: {errors:?}");
        assert!(errors[0].message.contains("on_overlay `bad-rule` when"));
        assert!(
            errors[1]
                .message
                .contains("on_overlay `bad-rule` do step 1")
        );
    }

    #[test]
    fn scoped_three_tier_hooks_order_var_flow_and_cancel_reverse_teardown() {
        use crate::core::session::Session;

        struct TraceSession {
            label: String,
            log: Arc<Mutex<Vec<String>>>,
        }

        impl Session for TraceSession {
            fn close(&mut self) -> Result<(), String> {
                self.log
                    .lock()
                    .expect("log lock")
                    .push(format!("close:{}", self.label));
                Ok(())
            }
        }

        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let cancel = CancelToken::new();

        let mut registry = Registry::new();
        {
            let log = Arc::clone(&log);
            let cancel_trigger = cancel.clone();
            let _ = registry.register_dynamic(crate::core::registry::DynamicStepDefinition {
                name: "hook.mark".to_string(),
                description: "Record an execution marker, optional session, optional cancel/error"
                    .to_string(),
                args_schema: serde_json::json!({
                    "type": "object",
                    "required": ["label"],
                    "properties": {
                        "label": { "type": "string" },
                        "open_session": { "type": "string" },
                        "emit": { "type": "string" },
                        "trigger_cancel": { "type": "boolean" },
                        "fail": { "type": "boolean" }
                    },
                    "additionalProperties": false
                }),
                validate: Arc::new(|_| Ok(())),
                validate_session: None,
                check_retry: Arc::new(|_| Ok(())),
                lint_warnings: Arc::new(|_| Vec::new()),
                run: Arc::new(move |args, sessions| {
                    let label = args["label"].as_str().unwrap_or("").to_string();
                    log.lock().expect("log lock").push(label);
                    if let Some(sess_name) = args.get("open_session").and_then(Value::as_str) {
                        let s_log = Arc::clone(&log);
                        let s_label = sess_name.to_string();
                        let _ = sessions.get_or_create(
                            sess_name,
                            || -> Result<TraceSession, String> {
                                Ok(TraceSession {
                                    label: s_label,
                                    log: s_log,
                                })
                            },
                        );
                    }
                    if args
                        .get("trigger_cancel")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        cancel_trigger.cancel();
                    }
                    if args.get("fail").and_then(Value::as_bool).unwrap_or(false) {
                        return Err(StepError::Execution("forced failure".to_string()));
                    }
                    let emitted = args
                        .get("emit")
                        .and_then(Value::as_str)
                        .unwrap_or("ok")
                        .to_string();
                    Ok(serde_json::json!({ "value": emitted }))
                }),
            });
        }

        let parse_steps = |yaml: &str| -> Vec<Step> {
            let suite_yaml = format!("name: helper\nsteps:\n{yaml}");
            case::parse(&suite_yaml).expect("valid steps").steps
        };

        // 1. Happy path: verify exact 3-tier order, variable propagation, and session teardown.
        let suite_text = r#"
before_all:
  - hook.mark:
      label: "file.before_all:${proj_tok}"
      open_session: "file_sess"
      emit: "ftok"
    save:
      file_tok: $.value
before_each:
  - hook.mark:
      label: "file.before_each:${pe_tok}"
after_each:
  - hook.mark:
      label: "file.after_each:${case_tok}"
after_all:
  - hook.mark:
      label: "file.after_all:${proj_tok}:${file_tok}"
cases:
  - name: First
    steps:
      - hook.mark:
          label: "case1.step:${proj_tok}:${file_tok}:${pe_tok}"
          open_session: "case1_sess"
          emit: "c1"
        save:
          case_tok: $.value
    finally:
      - hook.mark:
          label: "case1.finally:${case_tok}"
  - name: Second
    steps:
      - hook.mark:
          label: "case2.step:${file_tok}"
          emit: "c2"
        save:
          case_tok: $.value
"#;
        let parsed = case::parse_file(suite_text).expect("valid suite");
        let loaded_cases: Vec<LoadedCase> = parsed
            .cases
            .into_iter()
            .map(|c| {
                let mut lc = LoadedCase::new(PathBuf::from("suites/demo.yaml"), c);
                lc.source_yaml = Some(suite_text.to_string());
                lc
            })
            .collect();

        let project_hooks = LifecycleHooks {
            before_all: parse_steps(
                "  - hook.mark:\n      label: \"proj.before_all\"\n      open_session: \"proj_sess\"\n      emit: \"ptok\"\n    save:\n      proj_tok: $.value\n",
            ),
            after_all: parse_steps("  - hook.mark:\n      label: \"proj.after_all:${proj_tok}\"\n"),
            before_each: parse_steps(
                "  - hook.mark:\n      label: \"proj.before_each:${file_tok}\"\n      emit: \"petok\"\n    save:\n      pe_tok: $.value\n",
            ),
            after_each: parse_steps(
                "  - hook.mark:\n      label: \"proj.after_each:${case_tok}\"\n",
            ),
        };
        let scope = ProjectScope {
            name: "web".to_string(),
            source_file: PathBuf::from("da.yaml"),
            base_dir: None,
            vars: BTreeMap::new(),
            hooks: project_hooks.clone(),
            files: vec![FileScope {
                path: PathBuf::from("suites/demo.yaml"),
                source_yaml: Some(suite_text.to_string()),
                vars: BTreeMap::new(),
                hooks: parsed.hooks,
                cases: loaded_cases,
            }],
        };

        let outcome = run_scoped(
            std::slice::from_ref(&scope),
            &registry,
            &EventBus::new(),
            RecordWriters::default(),
            &mut Secrets::new(),
            &RunConfig {
                jobs: 1,
                ..RunConfig::default()
            },
        );
        assert!(outcome.is_ok(), "unexpected outcome: {outcome:?}");
        let events = log.lock().expect("log lock").clone();
        assert_eq!(
            events,
            vec![
                "proj.before_all",
                "file.before_all:ptok",
                "proj.before_each:ftok",
                "file.before_each:petok",
                "case1.step:ptok:ftok:petok",
                "case1.finally:c1",
                "file.after_each:c1",
                "proj.after_each:c1",
                "close:case1_sess",
                "proj.before_each:ftok",
                "file.before_each:petok",
                "case2.step:ftok",
                "file.after_each:c2",
                "proj.after_each:c2",
                "file.after_all:ptok:ftok",
                "close:file_sess",
                "proj.after_all:ptok",
                "close:proj_sess",
            ]
        );

        // 2. Cooperative cancellation mid-case unwinds all entered scopes in reverse order
        //    and skips remaining cases without entering them.
        log.lock().expect("log lock").clear();
        let cancel_suite_text = r#"
before_all:
  - hook.mark:
      label: "file.before_all"
      open_session: "file_sess"
before_each:
  - hook.mark:
      label: "file.before_each"
after_each:
  - hook.mark:
      label: "file.after_each"
after_all:
  - hook.mark:
      label: "file.after_all"
cases:
  - name: Trigger cancel
    steps:
      - hook.mark:
          label: "case1.step1"
          open_session: "case1_sess"
          trigger_cancel: true
      - hook.mark:
          label: "case1.step2.never"
    finally:
      - hook.mark:
          label: "case1.finally"
  - name: Never started
    steps:
      - hook.mark:
          label: "case2.never"
"#;
        let parsed_cancel = case::parse_file(cancel_suite_text).expect("valid cancel suite");
        let cancel_cases: Vec<LoadedCase> = parsed_cancel
            .cases
            .into_iter()
            .map(|c| {
                let mut lc = LoadedCase::new(PathBuf::from("suites/cancel.yaml"), c);
                lc.source_yaml = Some(cancel_suite_text.to_string());
                lc
            })
            .collect();
        let cancel_scope = ProjectScope {
            name: "web".to_string(),
            source_file: PathBuf::from("da.yaml"),
            base_dir: None,
            vars: BTreeMap::new(),
            hooks: LifecycleHooks {
                before_all: parse_steps(
                    "  - hook.mark:\n      label: \"proj.before_all\"\n      open_session: \"proj_sess\"\n",
                ),
                after_all: parse_steps("  - hook.mark:\n      label: \"proj.after_all\"\n"),
                before_each: parse_steps("  - hook.mark:\n      label: \"proj.before_each\"\n"),
                after_each: parse_steps("  - hook.mark:\n      label: \"proj.after_each\"\n"),
            },
            files: vec![FileScope {
                path: PathBuf::from("suites/cancel.yaml"),
                source_yaml: Some(cancel_suite_text.to_string()),
                vars: BTreeMap::new(),
                hooks: parsed_cancel.hooks,
                cases: cancel_cases,
            }],
        };

        let outcome = run_scoped(
            &[cancel_scope],
            &registry,
            &EventBus::new(),
            RecordWriters::default(),
            &mut Secrets::new(),
            &RunConfig {
                jobs: 1,
                cancel: Some(cancel),
                ..RunConfig::default()
            },
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Interrupted);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed report");
        };
        assert!(report.interrupted);
        assert_eq!(report.cases.len(), 1);
        assert_eq!(report.not_run, 1);
        assert_eq!(
            *log.lock().expect("log lock"),
            vec![
                "proj.before_all",
                "file.before_all",
                "proj.before_each",
                "file.before_each",
                "case1.step1",
                "case1.finally",
                "file.after_each",
                "proj.after_each",
                "close:case1_sess",
                "file.after_all",
                "close:file_sess",
                "proj.after_all",
                "close:proj_sess",
            ]
        );
    }

    /// Records which worker slots were busy while a step ran, so a slot that
    /// ran two cases at once is detected as a collision.
    static SLOT_ACTIVE: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static SLOT_COLLISIONS: AtomicUsize = AtomicUsize::new(0);
    static SLOT_SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    /// The two slot tests share the statics above, so they must not overlap.
    static SLOT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn slot_registry() -> Registry {
        use crate::core::registry::{StepDefinition, disallow_retry};
        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.slot",
                description: "Occupies its worker slot for a moment.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: |_| Vec::new(),
                run: |args: &Value, _sessions: &mut Sessions| {
                    let worker = args
                        .get("worker")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    {
                        let mut active = SLOT_ACTIVE
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if active.contains(&worker) {
                            SLOT_COLLISIONS.fetch_add(1, Ordering::SeqCst);
                        }
                        active.push(worker.clone());
                    }
                    std::thread::sleep(Duration::from_millis(80));
                    SLOT_ACTIVE
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .retain(|slot| *slot != worker);
                    SLOT_SEEN
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(worker.clone());
                    Ok(json!({
                        "worker": worker,
                        "total": args.get("total").cloned().unwrap_or(Value::Null),
                        "da": args.get("da").cloned().unwrap_or(Value::Null),
                        "index": args.get("index").cloned().unwrap_or(Value::Null),
                    }))
                },
            })
            .expect("the slot test step must register");
        registry
    }

    fn slot_case(name: &str) -> LoadedCase {
        let yaml = format!(
            "name: {name}\nsteps:\n  - test.slot:\n      worker: \"${{worker_id}}\"\n      total: \"${{worker_total}}\"\n      da: \"${{DA_WORKER_ID}}\"\n      index: \"${{case_index}}\"\n"
        );
        load_case_text(&format!("cases/{name}.yaml"), &yaml)
    }

    #[test]
    fn parallel_workers_get_distinct_worker_ids_and_never_share_a_slot() {
        let _guard = SLOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let registry = slot_registry();
        SLOT_COLLISIONS.store(0, Ordering::SeqCst);
        SLOT_ACTIVE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        SLOT_SEEN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();

        let cases: Vec<LoadedCase> = (0..12)
            .map(|index| slot_case(&format!("slot-{index}")))
            .collect();
        let outcome = run(
            &cases,
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            4,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected a completed report");
        };
        assert_eq!(report.cases.len(), 12);

        let mut observed: Vec<String> = Vec::new();
        let mut indices: Vec<usize> = Vec::new();
        for case in &report.cases {
            let result = case.steps[0]
                .result
                .clone()
                .expect("the slot step must report a result");
            let worker = result["worker"].as_str().expect("worker").to_string();
            assert_eq!(result["total"].as_str(), Some("4"));
            assert_eq!(result["da"].as_str(), Some(worker.as_str()));
            indices.push(
                result["index"]
                    .as_str()
                    .expect("index")
                    .parse::<usize>()
                    .expect("case_index must be a number"),
            );
            observed.push(worker);
        }

        let mut sorted = observed.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(
            sorted,
            vec![
                "0".to_string(),
                "1".to_string(),
                "2".to_string(),
                "3".to_string()
            ],
            "every worker slot in 0..workers must be used exactly as a distinct id"
        );
        indices.sort_unstable();
        assert_eq!(
            indices,
            (0..12).collect::<Vec<usize>>(),
            "case_index must be the global 0-based position"
        );
        assert_eq!(
            SLOT_COLLISIONS.load(Ordering::SeqCst),
            0,
            "no two concurrently running cases may share a worker slot"
        );
        let seen = SLOT_SEEN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(seen.len(), 12);
    }

    #[test]
    fn explicit_case_var_wins_over_the_builtin_worker_id() {
        let _guard = SLOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let registry = slot_registry();
        SLOT_COLLISIONS.store(0, Ordering::SeqCst);
        SLOT_ACTIVE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        SLOT_SEEN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();

        let yaml = "name: overridden\nvars:\n  worker_id: \"custom\"\nsteps:\n  - test.slot:\n      worker: \"${worker_id}\"\n      total: \"${worker_total}\"\n      da: \"${DA_WORKER_ID}\"\n      index: \"${case_index}\"\n";
        let case = load_case_text("cases/overridden.yaml", yaml);
        let outcome = run(
            std::slice::from_ref(&case),
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
        let RunOutcome::Completed(report) = outcome else {
            panic!("expected a completed report");
        };
        let result = report.cases[0].steps[0]
            .result
            .clone()
            .expect("the slot step must report a result");
        assert_eq!(result["worker"].as_str(), Some("custom"));
        assert_eq!(result["da"].as_str(), Some("0"));
    }
}
