//! Validation that runs before any step executes.

use super::*;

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

pub(crate) fn check_loaded_case(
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

pub(crate) fn check_loaded_case_warnings(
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
pub(crate) fn check_step_warnings(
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
pub(crate) fn check_step(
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
pub(crate) fn observer_hint(registry: &Registry) -> String {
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
pub(crate) fn check_observation(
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
pub(crate) fn render_at(src: SourceRef<'_>, location: Location, message: String) -> String {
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
pub(crate) fn positioned(src: SourceRef<'_>, location: Location, message: String) -> CaseError {
    positioned_with_kind(src, location, message, CaseErrorKind::InvalidInput)
}

pub(crate) fn positioned_with_kind(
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
