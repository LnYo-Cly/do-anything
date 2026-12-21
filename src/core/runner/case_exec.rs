//! Executes one case: steps, retries and teardown.

use super::*;

/// One case's report and the evidence its sessions returned.
pub(crate) struct CaseRun {
    pub(crate) report: CaseReport,
    pub(crate) evidence: Vec<SessionEvidence>,
    pub(crate) step_traces: Vec<StepTrace>,
}

pub(crate) fn interrupted_problem() -> Problem {
    Problem {
        kind: ProblemKind::Execution,
        message: "run interrupted by signal".to_string(),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "per-case execution carries lifecycle hooks, evidence flags, cancellation token, and optional failure handler"
)]
pub(crate) fn run_case_with_hooks(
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
