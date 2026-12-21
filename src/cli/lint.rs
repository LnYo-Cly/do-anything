//! `da lint` and `da schema`.

use super::*;

pub(crate) fn dispatch_lint(
    default_output: OutputFormat,
    registry: &mut Registry,
    cli_plugins: &[PathBuf],
    args: LintArgs,
) -> ExitCode {
    if let Some(reason) = &args.allow_weaken {
        if reason.trim().is_empty() {
            return lint_usage_error(
                default_output,
                "`--allow-weaken` requires a non-empty reason explaining the intentional contract change",
            );
        }
        if args.against.is_none() {
            return lint_usage_error(
                default_output,
                "`--allow-weaken` requires `--against <PATH>`",
            );
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config_path = match WorkspaceConfig::discover(
        args.config.as_deref(),
        !args.paths.is_empty(),
        !args.filters.projects.is_empty(),
        &cwd,
    ) {
        Ok(path) => path,
        Err(message) => return lint_usage_error(default_output, &message),
    };
    let data_input = match parse_data_input_args(&args.data_input) {
        Ok(input) => input,
        Err(message) => return lint_usage_error(default_output, &message),
    };
    let filters = match args.filters.into_filters() {
        Ok(filters) => filters,
        Err(message) => return lint_usage_error(default_output, &message),
    };
    let case_source = if let Some(cfg_path) = config_path {
        let ws = match WorkspaceConfig::load(&cfg_path) {
            Ok(ws) => ws,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        let selected_projects = match ws.select_projects(&filters.project) {
            Ok(projects) => projects,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        if let Err((code, message)) = register_workspace_plugins(
            registry,
            &ws,
            &selected_projects,
            cli_plugins,
            args.trust_config_plugins,
        ) {
            if default_output == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "usage", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            }
            let _ = write_stderr(&format!("error: {message}\n"));
            return code.into();
        }
        CaseSource::Workspace {
            config: Box::new(ws),
            selected_projects,
            cli_vars_files: args.vars.vars_files,
            cli_inline_vars: args.vars.vars,
        }
    } else {
        let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
            Ok(sources) => sources,
            Err(message) => return usage_error(&message),
        };
        CaseSource::Direct {
            paths: args.paths,
            sources,
        }
    };
    lint(
        registry,
        LintOptions {
            source: case_source,
            format: default_output,
            against: args.against,
            allow_weaken: args.allow_weaken,
            filters,
            data_input,
        },
    )
}

pub(crate) struct LintOptions {
    pub(crate) source: CaseSource,
    pub(crate) format: OutputFormat,
    pub(crate) against: Option<PathBuf>,
    pub(crate) allow_weaken: Option<String>,
    pub(crate) filters: Filters,
    pub(crate) data_input: Option<DataInputOptions>,
}

pub(crate) fn lint_usage_error(format: OutputFormat, message: &str) -> ExitCode {
    if format == OutputFormat::Json {
        let err = serde_json::json!({
            "ok": false,
            "error": { "kind": "usage", "message": message }
        });
        let _ = write_stdout(&format!("{err}\n"));
    }
    let _ = write_stderr(&format!("error: {message}\n"));
    DaExitCode::Usage.into()
}

/// Validates the cases without running them.
///
/// It shares discovery, loading and [`runner::preflight`] with `da run`, so the
/// two commands cannot disagree about which cases are valid. Unlike a run, it
/// keeps going after the first bad file and reports every problem at once.
pub(crate) fn lint(registry: &Registry, options: LintOptions) -> ExitCode {
    let mut secrets = Secrets::new();
    let loaded_batch = if let Some(input) = &options.data_input {
        match load_batch_data(input, &mut secrets) {
            Ok(pair) => Some(pair),
            Err(error) => {
                let report = output::LintReport {
                    files: 0,
                    errors: vec![error],
                    warnings: Vec::new(),
                    cases: Vec::new(),
                    against: options.against,
                    strength_findings: Vec::new(),
                    acknowledged_reason: options.allow_weaken,
                };
                let rendered = output::render_lint(&report, options.format.into(), &secrets);
                let _ = write_stdout(&rendered.stdout);
                let _ = write_stderr(&rendered.stderr);
                return rejected_exit_code(&report.errors).into();
            }
        }
    } else {
        None
    };
    let batch_ref = loaded_batch
        .as_ref()
        .map(|(dataset, identities)| LoadedBatchData {
            dataset,
            identities,
        });

    let (files, mut scopes, mut errors, candidate_inputs, baseline_sources, scope_filters) =
        match &options.source {
            CaseSource::Direct { paths, sources } => {
                let LoadedCases {
                    files,
                    scopes,
                    errors,
                    ..
                } = load_cases(paths, sources, batch_ref, &mut secrets);
                (
                    files,
                    scopes,
                    errors,
                    paths.clone(),
                    VarSources {
                        files: sources.files.clone(),
                        inline: sources.inline.clone(),
                    },
                    None,
                )
            }
            CaseSource::Workspace {
                config,
                selected_projects,
                cli_vars_files,
                cli_inline_vars,
            } => {
                let LoadedWorkspaceCases {
                    files,
                    projects,
                    errors,
                } = load_workspace_cases(
                    config,
                    selected_projects,
                    cli_vars_files,
                    cli_inline_vars,
                    &options.filters,
                    batch_ref,
                    &mut secrets,
                );
                let mut scopes = Vec::with_capacity(projects.len());
                let mut scope_filters = Vec::with_capacity(projects.len());
                for entry in projects {
                    scopes.push(entry.scope);
                    scope_filters.push(entry.filters);
                }
                let candidate_inputs: Vec<PathBuf> = selected_projects
                    .iter()
                    .filter_map(|name| config.projects.get(name))
                    .flat_map(|p| p.paths.iter().cloned())
                    .collect();
                let baseline_sources =
                    VarSources::load(cli_vars_files, cli_inline_vars).unwrap_or_default();
                (
                    files,
                    scopes,
                    errors,
                    candidate_inputs,
                    baseline_sources,
                    Some(scope_filters),
                )
            }
        };
    errors.extend(runner::preflight_scopes(&scopes, registry, &mut secrets));
    let warnings = runner::preflight_warnings_scopes(&scopes, registry, &mut secrets);
    data::sanitize_row_identities_for_secrets(&mut scopes, &secrets);
    let all_cases: Vec<LoadedCase> = scopes
        .iter()
        .flat_map(|project| project.files.iter())
        .flat_map(|file| file.cases.iter().cloned())
        .collect();
    let filters_per_scope: Vec<Filters> = match scope_filters {
        Some(filters) => filters,
        None => vec![options.filters.clone(); scopes.len()],
    };
    // Classification filters never remove cases from `da lint`: they are the
    // `--against` strength guard that reports `filter_excluded`. Only the
    // changed-file part of an explicit selection narrows which cases lint
    // reports, and an active selection that matches nothing fails closed like
    // `da run`.
    let cases: Vec<LoadedCase> = if options.filters.has_changed_file_filter() {
        let changed_filters: Vec<Filters> = filters_per_scope
            .iter()
            .map(Filters::changed_file_only)
            .collect();
        let mut selected = Vec::new();
        for (scope, changed) in scopes.iter().zip(&changed_filters) {
            for file in &scope.files {
                for loaded in &file.cases {
                    if changed.matches(&loaded.case) {
                        selected.push(loaded.clone());
                    }
                }
            }
        }
        if errors.is_empty() && selected.is_empty() {
            let changed = changed_filters
                .first()
                .cloned()
                .unwrap_or_else(|| options.filters.changed_file_only());
            let uncovered_count = all_cases
                .iter()
                .filter(|loaded| filter::is_uncovered(&loaded.case))
                .count();
            let message = filter::no_match_message_with_uncovered(
                &changed,
                &filter::Available::of(&all_cases),
                uncovered_count,
            );
            return lint_usage_error(options.format, &message);
        }
        selected
    } else {
        all_cases.clone()
    };

    let mut strength_findings = Vec::new();
    if let Some(against_path) = &options.against {
        // A workspace candidate may guard against a baseline workspace copy
        // whose `da.yaml` carries project-level lifecycle hooks. Any other
        // `--against` path stays a case file or a directory of case files.
        let baseline_workspace = match &options.source {
            CaseSource::Workspace {
                selected_projects,
                cli_vars_files,
                cli_inline_vars,
                ..
            } => baseline_workspace_config_path(against_path).and_then(|path| {
                WorkspaceConfig::load(&path).ok().map(|config| {
                    (
                        config,
                        selected_projects.clone(),
                        cli_vars_files.clone(),
                        cli_inline_vars.clone(),
                    )
                })
            }),
            CaseSource::Direct { .. } => None,
        };
        let baseline_inputs: Vec<PathBuf>;
        let mut baseline_scopes: Vec<runner::ProjectScope>;
        let baseline_errors: Vec<CaseError>;
        if let Some((config, selected, cli_files, cli_inline)) = baseline_workspace {
            baseline_inputs = selected
                .iter()
                .filter_map(|name| config.projects.get(name))
                .flat_map(|project| project.paths.iter().cloned())
                .collect();
            let LoadedWorkspaceCases {
                projects, errors, ..
            } = load_workspace_cases(
                &config,
                &selected,
                &cli_files,
                &cli_inline,
                &options.filters,
                batch_ref,
                &mut secrets,
            );
            baseline_errors = errors;
            baseline_scopes = projects.into_iter().map(|entry| entry.scope).collect();
        } else {
            baseline_inputs = vec![against_path.clone()];
            let LoadedCases { scopes, errors, .. } =
                load_cases(&baseline_inputs, &baseline_sources, batch_ref, &mut secrets);
            baseline_scopes = scopes;
            baseline_errors = errors;
        }
        errors.extend(baseline_errors);
        errors.extend(runner::preflight_scopes(
            &baseline_scopes,
            registry,
            &mut secrets,
        ));
        data::sanitize_row_identities_for_secrets(&mut baseline_scopes, &secrets);
        let baseline_cases: Vec<LoadedCase> = baseline_scopes
            .iter()
            .flat_map(|project| project.files.iter())
            .flat_map(|file| file.cases.iter().cloned())
            .collect();

        if errors.is_empty() {
            let candidate_hooks = collect_hook_scopes(&scopes);
            let baseline_hooks = collect_hook_scopes(&baseline_scopes);
            strength_findings = strength::compare_strength(
                &StrengthCheck {
                    baseline_inputs: &baseline_inputs,
                    baseline_cases: &baseline_cases,
                    candidate_inputs: &candidate_inputs,
                    candidate_cases: &all_cases,
                    baseline_hooks: &baseline_hooks,
                    candidate_hooks: &candidate_hooks,
                    registry,
                    filters: &options.filters,
                    acknowledged: options.allow_weaken.is_some(),
                },
                &mut secrets,
            );
        }
    }

    let report = output::LintReport {
        files: files.len(),
        errors,
        warnings,
        cases: cases.iter().map(output::LintCase::new).collect(),
        against: options.against,
        strength_findings,
        acknowledged_reason: options.allow_weaken,
    };
    let rendered = output::render_lint(&report, options.format.into(), &secrets);
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);

    if report.is_ok() {
        DaExitCode::Success.into()
    } else {
        rejected_exit_code(&report.errors).into()
    }
}

/// Writes the schema of the case file format to standard output.
pub(crate) fn print_schema(registry: &Registry, format: OutputFormat) -> ExitCode {
    let value = schema::case_schema(registry);
    let rendered = output::render_schema(&value, format.into());
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    DaExitCode::Success.into()
}
