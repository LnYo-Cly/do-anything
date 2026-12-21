//! `da repair` and `da optimize`.

use super::*;

pub(crate) fn dispatch_repair(
    default_output: OutputFormat,
    registry: &Registry,
    args: RepairArgs,
) -> ExitCode {
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
        Ok(sources) => sources,
        Err(message) => return usage_error(&message),
    };
    let mut secrets = Secrets::new();
    let mut var_overrides = Vec::new();
    let mut overridden_names = BTreeSet::new();
    for (file, entries) in &sources.files {
        for (name, value) in entries {
            overridden_names.insert(name.clone());
            match case::expand_env(value, &mut secrets) {
                Ok(expanded) => var_overrides.push((name.clone(), expanded)),
                Err(message) => {
                    let msg = format!("{}: variable `{name}`: {message}", file.display());
                    let _ = write_stderr(&format!("da repair: {}\n", secrets.redact(&msg)));
                    return DaExitCode::InvalidCase.into();
                }
            }
        }
    }
    for (name, _) in &sources.inline {
        overridden_names.insert(name.clone());
    }
    var_overrides.extend(sources.inline);
    let overridden_vars: Vec<String> = overridden_names.into_iter().collect();
    let coord_mode = resolved_models
        .model
        .as_ref()
        .and_then(|spec| spec.coord_mode);

    let outcome = repair::run_repair(
        RepairRequest {
            case_path: args.case,
            var_overrides,
            overridden_vars,
            out: args.out,
            in_place: args.in_place,
            dry_run: args.dry_run,
            max_repairs: args.max_repairs,
            timeout_ms: args.timeout_ms,
            verify: !args.no_verify,
            som: args.som,
            deep_think: args.deep_think,
            model_hook: resolved_models.hook,
            model: resolved_models.model,
            coord_mode,
        },
        registry,
        &mut secrets,
    );

    match default_output {
        OutputFormat::Json => {
            let line =
                serde_json::to_string_pretty(&outcome.payload).unwrap_or_else(|_| "{}".to_string());
            let _ = write_stdout(&format!("{line}\n"));
        }
        OutputFormat::Text => {
            if outcome.exit_code == DaExitCode::Success {
                let _ = write_stdout(&outcome.text);
            } else {
                let _ = write_stderr(&outcome.text);
            }
        }
    }
    outcome.exit_code.into()
}

pub(crate) fn dispatch_optimize(
    default_output: OutputFormat,
    registry: &Registry,
    args: OptimizeArgs,
) -> ExitCode {
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
        Ok(sources) => sources,
        Err(message) => return usage_error(&message),
    };
    let mut secrets = Secrets::new();
    let mut var_overrides = Vec::new();
    let mut overridden_names = BTreeSet::new();
    for (file, entries) in &sources.files {
        for (name, value) in entries {
            overridden_names.insert(name.clone());
            match case::expand_env(value, &mut secrets) {
                Ok(expanded) => var_overrides.push((name.clone(), expanded)),
                Err(message) => {
                    let msg = format!("{}: variable `{name}`: {message}", file.display());
                    let _ = write_stderr(&format!("da optimize: {}\n", secrets.redact(&msg)));
                    return DaExitCode::InvalidCase.into();
                }
            }
        }
    }
    for (name, _) in &sources.inline {
        overridden_names.insert(name.clone());
    }
    var_overrides.extend(sources.inline);
    let overridden_vars: Vec<String> = overridden_names.into_iter().collect();

    let outcome = optimize::run_optimize(
        OptimizeRequest {
            case_path: args.case,
            trace_dir: args.trace_dir,
            network_path: args.network_path,
            allow_api_shortcuts: args.allow_api_shortcuts,
            verify: args.verify,
            var_overrides,
            overridden_vars,
            out: args.out,
            in_place: args.in_place,
            dry_run: args.dry_run,
            timeout_ms: args.timeout_ms,
            model_hook: resolved_models.hook,
            model: resolved_models.model,
        },
        registry,
        &mut secrets,
    );

    match default_output {
        OutputFormat::Json => {
            let line =
                serde_json::to_string_pretty(&outcome.payload).unwrap_or_else(|_| "{}".to_string());
            let _ = write_stdout(&format!("{line}\n"));
        }
        OutputFormat::Text => {
            if outcome.exit_code == DaExitCode::Success {
                let _ = write_stdout(&outcome.text);
            } else {
                let _ = write_stderr(&outcome.text);
            }
        }
    }
    outcome.exit_code.into()
}
