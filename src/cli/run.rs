//! `da run` and `da doctor` dispatch.

use super::*;

pub(crate) fn dispatch_run(
    default_output: OutputFormat,
    registry: &mut Registry,
    cli_plugins: &[PathBuf],
    args: RunArgs,
) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config_path = match WorkspaceConfig::discover(
        args.config.as_deref(),
        !args.paths.is_empty(),
        !args.filters.projects.is_empty(),
        &cwd,
    ) {
        Ok(path) => path,
        Err(message) => return usage_error(&message),
    };

    if args.retries.is_some_and(|n| n > 0) && args.repeat > 1 {
        return usage_error(
            "`--retries` and `--repeat > 1` cannot be combined; use `--retries` for CI recovery or `--repeat` to measure flakiness",
        );
    }
    if args.repeat_failures.is_some() && (args.repeat > 1 || args.retries.is_some_and(|n| n > 0)) {
        return usage_error(
            "`--repeat-failures` cannot be combined with `--repeat > 1` or `--retries > 0`; run `--repeat-failures N` alone to classify only the cases that fail",
        );
    }
    if args.repeat_failures.is_some() && (args.checkpoint.is_some() || args.resume) {
        return usage_error(
            "`--repeat-failures` cannot be combined with `--checkpoint` or `--resume`; every attempt must start from a fresh run",
        );
    }
    let data_batch = match parse_run_data_options(
        &args.data_input,
        args.checkpoint,
        args.resume,
        &args.export_vars,
        args.repeat,
    ) {
        Ok(batch) => batch,
        Err(message) => return usage_error(&message),
    };
    let filters = match args.filters.into_filters() {
        Ok(filters) => filters,
        Err(message) => return usage_error(&message),
    };
    let on_failure = match RunOnFailure::parse(&args.on_failure) {
        Ok(mode) => mode,
        Err(message) => return usage_error(&message),
    };
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let ai_config = if args.allow_ai {
        if args.ai_max_calls == 0 {
            return usage_error("`--ai-max-calls` must be at least 1");
        }
        if args.heal_max_steps == 0 {
            return usage_error("`--heal-max-steps` must be at least 1");
        }
        if args.ai_timeout_ms == 0 {
            return usage_error("`--ai-timeout-ms` must be greater than 0");
        }
        let mut hook = resolved_models.hook;
        let mut model = resolved_models.model;
        if hook.is_none() && model.is_none() {
            if let Ok(env_hook) = std::env::var("DA_MODEL_HOOK")
                && !env_hook.trim().is_empty()
            {
                hook = Some(ModelHookSpec {
                    command: env_hook,
                    args: Vec::new(),
                });
            } else if let Ok(env_model) = std::env::var("DA_MODEL")
                && !env_model.trim().is_empty()
            {
                model = Some(BuiltinModelSpec {
                    model: env_model,
                    adapter: None,
                    endpoint: None,
                    api_key_env: None,
                    reasoning_effort: None,
                    coord_mode: None,
                });
            }
        }
        if hook.is_none() && model.is_none() {
            return usage_error(
                "`--allow-ai` requires `--model <MODEL>` (or `DA_MODEL`) or `--model-hook <EXECUTABLE>` (or `DA_MODEL_HOOK`)",
            );
        }
        if let Some(spec) = &model
            && let Err(message) = session::validate_builtin_model(spec)
        {
            return usage_error(&message);
        }
        let coord_mode = model
            .as_ref()
            .and_then(|spec| spec.coord_mode)
            .unwrap_or_default();
        Some(RunAiConfig {
            model_hook: hook,
            model,
            timeout_ms: args.ai_timeout_ms,
            max_calls: args.ai_max_calls,
            heal_max_steps: args.heal_max_steps,
            coord_mode,
        })
    } else {
        if on_failure == RunOnFailure::AiHeal {
            return usage_error(
                "`--on-failure ai-heal` requires `--allow-ai` with `--model` or `--model-hook` (default `da run` is 0-token)",
            );
        }
        if resolved_models.model.is_some() || resolved_models.hook.is_some() {
            return usage_error(
                "`--model` and `--model-hook` on `da run` require `--allow-ai` (default `da run` is strictly 0-token)",
            );
        }
        None
    };

    let (case_source, jobs, retries, bail, bundle_dir, no_bundle, record, trace_steps) =
        if let Some(cfg_path) = config_path {
            let ws = match WorkspaceConfig::load(&cfg_path) {
                Ok(ws) => ws,
                Err(message) => return usage_error(&message),
            };
            let selected_projects = match ws.select_projects(&filters.project) {
                Ok(projects) => projects,
                Err(message) => return usage_error(&message),
            };
            if let Err((code, message)) = register_workspace_plugins(
                registry,
                &ws,
                &selected_projects,
                cli_plugins,
                args.trust_config_plugins,
            ) {
                let _ = write_stderr(&format!("error: {message}\n"));
                return code.into();
            }
            let resolved = ws.resolve_run_settings(
                &selected_projects,
                &CliRunOverrides {
                    jobs: args.jobs,
                    retries: args.retries,
                    bail: args.bail,
                    bundle_dir: args.bundle_dir,
                    no_bundle: args.no_bundle,
                    record: args.record,
                    trace_steps: args.trace_steps,
                    repeat: args.repeat,
                },
            );
            (
                CaseSource::Workspace {
                    config: Box::new(ws),
                    selected_projects,
                    cli_vars_files: args.vars.vars_files,
                    cli_inline_vars: args.vars.vars,
                },
                resolved.jobs,
                resolved.retries,
                resolved.bail,
                resolved.bundle_dir,
                resolved.no_bundle,
                resolved.record,
                resolved.trace_steps,
            )
        } else {
            let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
                Ok(sources) => sources,
                Err(message) => return usage_error(&message),
            };
            (
                CaseSource::Direct {
                    paths: args.paths,
                    sources,
                },
                args.jobs.unwrap_or(1),
                args.retries.unwrap_or(0),
                args.bail,
                args.bundle_dir,
                args.no_bundle,
                args.record,
                args.trace_steps,
            )
        };

    if trace_steps && record.is_none() {
        return usage_error("`--trace-steps` requires `--record <DIRECTORY>`");
    }
    if let Some(directory) = &record
        && let Err(message) = check_record_directory(directory)
    {
        return usage_error(&message);
    }
    run(
        default_output,
        registry,
        RunOptions {
            source: case_source,
            filters,
            bundle_dir,
            no_bundle,
            record,
            trace_steps,
            jobs,
            bail,
            retries,
            repeat: args.repeat,
            repeat_failures: args.repeat_failures,
            summary_md: args.summary_md,
            report_link: args.report_link,
            on_failure,
            ai_config,
            data_batch,
        },
    )
}

pub(crate) fn dispatch_doctor(default_output: OutputFormat, args: DoctorArgs) -> ExitCode {
    if args.timeout_ms == 0 {
        return usage_error("`--timeout-ms` must be greater than 0");
    }
    let mut checks = Vec::with_capacity(args.checks.len());
    for raw in &args.checks {
        match DoctorCheckName::parse(raw) {
            Ok(check) => checks.push(check),
            Err(message) => return usage_error(&message),
        }
    }
    let resolved = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let report = doctor::run_doctor(&DoctorOptions {
        checks,
        verify_model: args.verify_model,
        timeout_ms: args.timeout_ms,
        model: resolved.model,
        model_hook: resolved.hook,
    });
    let rendered = doctor::render_doctor(&report, default_output.into());
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    report.exit_code.into()
}
