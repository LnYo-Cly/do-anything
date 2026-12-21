//! One step attempt, its observations and its retry wait.

use super::*;

/// A step's arguments and the observations collected around it.
#[allow(
    clippy::too_many_arguments,
    reason = "records resolved args and saved variables alongside step outcome without losing them on error"
)]
pub(crate) fn execute_step(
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
pub(crate) enum RetryWait {
    Continue,
    Expired,
    Cancelled,
}

pub(crate) fn wait_before_next_attempt_cancelable(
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
pub(crate) fn wait_before_next_attempt(deadline: Option<Instant>, interval: Duration) -> bool {
    wait_before_next_attempt_with(deadline, interval, std::thread::sleep)
}

pub(crate) fn wait_before_next_attempt_with(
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

pub(crate) fn run_attempt(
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

pub(crate) struct EvaluatedStep {
    pub(crate) result: Value,
    pub(crate) assertions: Vec<AssertionReport>,
    pub(crate) saved: BTreeMap<String, String>,
}

/// Evaluates `step.expect` against `result` and applies `step.save` to `vars`
/// when every assertion passes.
pub(crate) fn evaluate_and_save(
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

pub(crate) fn collect_observations(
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

pub(crate) fn evaluate_all(expectations: &[Expectation], result: &Value) -> Vec<AssertionReport> {
    expectations
        .iter()
        .map(|expectation| assert::evaluate(expectation, result))
        .collect()
}
