//! Single interactive steps for `da session`.

use super::*;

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

pub(crate) fn run_interactive_step_inner(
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

pub(crate) fn apply_optional_skip(report: &mut StepReport, optional: bool) -> bool {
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
pub(crate) fn merge_observations(result: Value, observed: Map<String, Value>) -> Value {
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
pub(crate) fn observer_problem(slot: &ObservationSlot, error: &ObserverError) -> Problem {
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

pub(crate) fn save_values(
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

pub(crate) fn redact_saved_map(
    saved: &BTreeMap<String, String>,
    secrets: &Secrets,
) -> BTreeMap<String, String> {
    saved
        .iter()
        .map(|(k, v)| (secrets.redact(k), secrets.redact(v)))
        .collect()
}

pub(crate) fn variable_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn problem_from_step_error(error: StepError) -> Problem {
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
