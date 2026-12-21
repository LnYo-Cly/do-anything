//! Project and file lifecycle hooks around a scoped run.

use super::*;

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
pub(crate) fn finalize_after_all_close_errors(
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
pub(crate) fn run_hook_block(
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
pub(crate) struct CaseHooks<'a> {
    pub(crate) inherited_saved: &'a BTreeMap<String, String>,
    pub(crate) project_before_each: &'a [Step],
    pub(crate) file_before_each: &'a [Step],
    pub(crate) file_after_each: &'a [Step],
    pub(crate) project_after_each: &'a [Step],
}

impl<'a> CaseHooks<'a> {
    pub(crate) fn empty(empty_map: &'a BTreeMap<String, String>) -> Self {
        Self {
            inherited_saved: empty_map,
            project_before_each: &[],
            file_before_each: &[],
            file_after_each: &[],
            project_after_each: &[],
        }
    }
}

pub(crate) fn skipped_step_report(action: &str) -> StepReport {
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
pub(crate) struct Collected {
    /// One slot per selected case, filled at the case's discovery position.
    pub(crate) reports: Vec<Option<CaseReport>>,
    /// Bundles that could not be written, with the position of their case.
    pub(crate) bundle_errors: Vec<(usize, String)>,
}

impl Collected {
    pub(crate) fn new(cases: usize) -> Self {
        Self {
            reports: vec![None; cases],
            bundle_errors: Vec::new(),
        }
    }
}

/// The index of the next case to run, or `None` once every case was taken.
pub(crate) fn take_next(next: &AtomicUsize, total: usize) -> Option<usize> {
    let index = next.fetch_add(1, Ordering::Relaxed);
    (index < total).then_some(index)
}

/// Locks a mutex even when another thread panicked while holding it.
///
/// The state behind these locks is the report slots, the bundle writer and the
/// secret values; a panic has no bearing on any of them, and a second panic
/// would replace the run's result.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The two independent bundle writers of a run.
pub(crate) struct BundleWriters<'a> {
    pub(crate) failures: Option<&'a Mutex<&'a mut FailureBundles>>,
    pub(crate) record: Option<&'a Mutex<&'a mut FailureBundles>>,
    pub(crate) trace_steps: bool,
}

/// Returns whether a finished case error is caused by invalid input and should
/// never be retried under `--retries`.
pub(crate) fn is_non_retryable(report: &CaseReport) -> bool {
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
