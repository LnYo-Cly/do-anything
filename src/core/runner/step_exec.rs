//! Executes one step inside a running case.

use super::*;

/// Shared execution context passed to [`run_one_step`].
pub(crate) struct StepContext<'a, 'b> {
    pub(crate) case_index: usize,
    pub(crate) case_name: &'a str,
    pub(crate) total_steps: usize,
    pub(crate) registry: &'a Registry,
    pub(crate) bus: Option<&'a EventBus>,
    pub(crate) secrets: &'a Mutex<&'b mut Secrets>,
    pub(crate) cancel: Option<&'a CancelToken>,
    pub(crate) failure_handler: Option<&'a dyn FailureHandler>,
}

/// Runs one step from a hook, `steps`, or `finally`, emitting events when inside
/// a case and returning its report plus any non-skipped problem that should
/// affect the scope verdict.
#[allow(
    clippy::too_many_arguments,
    reason = "optional reactive overlay state is threaded only for main steps, never finally or nested overlay handlers"
)]
pub(crate) fn run_one_step(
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
pub(crate) fn try_dismiss_overlay(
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
pub(crate) fn close_error_message(errors: &[String]) -> String {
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
pub(crate) struct ObservationSlot {
    /// Name the case gave the observation.
    pub(crate) name: String,
    /// Registered observer name, reported in an error.
    pub(crate) kind: String,
    /// The observation of this case.
    pub(crate) observer: Box<dyn Observer>,
}

/// Creates the observation of one case from its `observe:` entries.
///
/// The arguments are resolved here, once, so every step observes the same
/// target; a value saved by a step is not available to an observation.
pub(crate) fn create_observations(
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

pub(crate) fn create_observations_with(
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
pub(crate) fn problem_kind_of(error: &ObserverError) -> ProblemKind {
    match error {
        ObserverError::InvalidArguments(_) => ProblemKind::InvalidInput,
        ObserverError::Environment(_) => ProblemKind::Environment,
    }
}
