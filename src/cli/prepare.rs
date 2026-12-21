//! Loads and filters the cases a run executes.

use super::*;

pub(crate) fn write_repeat_summary(
    record_dir: &std::path::Path,
    value: &serde_json::Value,
) -> Result<(), String> {
    std::fs::create_dir_all(record_dir).map_err(|error| {
        format!(
            "could not create `{}`: {error}",
            do_anything::core::paths::display(record_dir)
        )
    })?;
    let summary_path = record_dir.join("repeat-summary.json");
    let text = serde_json::to_string_pretty(value).map_err(|error| {
        format!(
            "could not serialize `{}`: {error}",
            do_anything::core::paths::display(&summary_path)
        )
    })?;
    std::fs::write(&summary_path, format!("{text}\n")).map_err(|error| {
        format!(
            "could not write `{}`: {error}",
            do_anything::core::paths::display(&summary_path)
        )
    })
}

/// Prepared scopes ready for execution after loading, 0-token gating, active AI
/// registry wiring, whole-workspace static preflight, per-project filters, and
/// optional `--resume` checkpoint filtering.
pub(crate) struct PreparedRun {
    pub(crate) selected_scopes: Vec<runner::ProjectScope>,
    pub(crate) filtered: usize,
    pub(crate) skipped_resumed: usize,
    pub(crate) active_registry: Registry,
    pub(crate) ai_runtime: Option<Arc<RunAiRuntime>>,
}

pub(crate) enum PrepareOutcome {
    Ready(PreparedRun),
    DisallowedAi { file: PathBuf, action: String },
    Rejected(Vec<CaseError>),
    NoMatch(String),
}

pub(crate) fn prepare_run_registry(
    base: &Registry,
    scopes: &[runner::ProjectScope],
    options: &RunOptions,
    secrets: &mut Secrets,
) -> (Registry, Option<Arc<RunAiRuntime>>) {
    let Some(ai_config) = options.ai_config.clone() else {
        return (base.clone(), None);
    };
    let runtime = Arc::new(RunAiRuntime::new(ai_config, secrets.clone()));
    let mut active = base.clone();
    let _ = run_ai::register_active_steps(&mut active, Arc::clone(&runtime));
    // Run preflight early so any `${env:...}` references inside hook or step
    // arguments are recorded into `secrets` and mirrored into `runtime` before
    // the first model call executes.
    let _ = runner::preflight_scopes(scopes, &active, secrets);
    runtime.merge_secrets(secrets);
    (active, Some(runtime))
}

pub(crate) fn filter_project_scope(
    scope: &runner::ProjectScope,
    filters: &Filters,
) -> Option<runner::ProjectScope> {
    let mut files = Vec::new();
    for file in &scope.files {
        let cases: Vec<LoadedCase> = file
            .cases
            .iter()
            .filter(|loaded| filters.matches(&loaded.case))
            .cloned()
            .collect();
        if !cases.is_empty() {
            files.push(runner::FileScope {
                path: file.path.clone(),
                source_yaml: file.source_yaml.clone(),
                vars: file.vars.clone(),
                hooks: file.hooks.clone(),
                cases,
            });
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(runner::ProjectScope {
        name: scope.name.clone(),
        source_file: scope.source_file.clone(),
        base_dir: scope.base_dir.clone(),
        vars: scope.vars.clone(),
        hooks: scope.hooks.clone(),
        files,
    })
}

pub(crate) fn count_scope_cases(scopes: &[runner::ProjectScope]) -> usize {
    scopes
        .iter()
        .flat_map(|project| project.files.iter())
        .map(|file| file.cases.len())
        .sum()
}

pub(crate) fn prepare_run_cases(
    registry: &Registry,
    options: &RunOptions,
    secrets: &mut Secrets,
) -> PrepareOutcome {
    let loaded_batch = if let Some(batch) = &options.data_batch {
        match load_batch_data(&batch.input, secrets) {
            Ok(pair) => Some(pair),
            Err(error) => return PrepareOutcome::Rejected(vec![error]),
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

    let (selected_scopes, filtered, active_registry, ai_runtime) = match &options.source {
        CaseSource::Direct { paths, sources } => {
            let LoadedCases {
                mut scopes, errors, ..
            } = load_cases(paths, sources, batch_ref, secrets);
            if !errors.is_empty() {
                return PrepareOutcome::Rejected(errors);
            }
            if options.ai_config.is_none()
                && let Some((file, action)) = run_ai::find_disallowed_ai_step_in_scopes(&scopes)
            {
                return PrepareOutcome::DisallowedAi { file, action };
            }
            let (active_registry, ai_runtime) =
                prepare_run_registry(registry, &scopes, options, secrets);
            let preflight_errors = runner::preflight_scopes(&scopes, &active_registry, secrets);
            if !preflight_errors.is_empty() {
                return PrepareOutcome::Rejected(preflight_errors);
            }
            data::sanitize_row_identities_for_secrets(&mut scopes, secrets);
            let total_cases = count_scope_cases(&scopes);
            let selected_scopes: Vec<runner::ProjectScope> = scopes
                .iter()
                .filter_map(|scope| filter_project_scope(scope, &options.filters))
                .collect();
            let selected_count = count_scope_cases(&selected_scopes);
            if selected_count == 0 {
                if options.filters.is_empty() {
                    // A run that selects nothing must never look like a pass:
                    // an empty selection is a configuration problem, not a
                    // green run.
                    return PrepareOutcome::NoMatch(
                        "no case was selected: the given paths declare no runnable case; pass a case file or a directory that contains one"
                            .to_string(),
                    );
                }
                let all_cases: Vec<LoadedCase> = scopes
                    .iter()
                    .flat_map(|project| project.files.iter())
                    .flat_map(|file| file.cases.iter().cloned())
                    .collect();
                let uncovered_count = all_cases
                    .iter()
                    .filter(|loaded| filter::is_uncovered(&loaded.case))
                    .count();
                return PrepareOutcome::NoMatch(filter::no_match_message_with_uncovered(
                    &options.filters,
                    &filter::Available::of(&all_cases),
                    uncovered_count,
                ));
            }
            let filtered = total_cases.saturating_sub(selected_count);
            (selected_scopes, filtered, active_registry, ai_runtime)
        }
        CaseSource::Workspace {
            config,
            selected_projects,
            cli_vars_files,
            cli_inline_vars,
        } => {
            let LoadedWorkspaceCases {
                mut projects,
                errors,
                ..
            } = load_workspace_cases(
                config,
                selected_projects,
                cli_vars_files,
                cli_inline_vars,
                &options.filters,
                batch_ref,
                secrets,
            );
            if !errors.is_empty() {
                return PrepareOutcome::Rejected(errors);
            }
            let all_scopes: Vec<runner::ProjectScope> =
                projects.iter().map(|entry| entry.scope.clone()).collect();
            if options.ai_config.is_none()
                && let Some((file, action)) = run_ai::find_disallowed_ai_step_in_scopes(&all_scopes)
            {
                return PrepareOutcome::DisallowedAi { file, action };
            }
            let (active_registry, ai_runtime) =
                prepare_run_registry(registry, &all_scopes, options, secrets);
            let preflight_errors = runner::preflight_scopes(&all_scopes, &active_registry, secrets);
            if !preflight_errors.is_empty() {
                return PrepareOutcome::Rejected(preflight_errors);
            }
            for entry in &mut projects {
                data::sanitize_row_identities_for_secrets(
                    std::slice::from_mut(&mut entry.scope),
                    secrets,
                );
            }
            let total_cases: usize = projects
                .iter()
                .map(|entry| count_scope_cases(std::slice::from_ref(&entry.scope)))
                .sum();
            let selected_scopes: Vec<runner::ProjectScope> = projects
                .iter()
                .filter_map(|entry| filter_project_scope(&entry.scope, &entry.filters))
                .collect();
            let selected_count = count_scope_cases(&selected_scopes);
            if selected_count == 0 {
                let all_cases: Vec<LoadedCase> = projects
                    .iter()
                    .flat_map(|entry| entry.scope.files.iter())
                    .flat_map(|file| file.cases.iter().cloned())
                    .collect();
                let effective = projects
                    .first()
                    .map(|e| &e.filters)
                    .unwrap_or(&options.filters);
                let uncovered_count = all_cases
                    .iter()
                    .filter(|loaded| filter::is_uncovered(&loaded.case))
                    .count();
                return PrepareOutcome::NoMatch(filter::no_match_message_with_uncovered(
                    effective,
                    &filter::Available::of(&all_cases),
                    uncovered_count,
                ));
            }
            let filtered = total_cases.saturating_sub(selected_count);
            (selected_scopes, filtered, active_registry, ai_runtime)
        }
    };

    let (selected_scopes, skipped_resumed) = if let Some(batch) = &options.data_batch
        && batch.resume
        && let Some(ckpt_path) = &batch.checkpoint
    {
        let ledger = match CheckpointLedger::load(ckpt_path) {
            Ok(ledger) => ledger,
            Err(message) => {
                return PrepareOutcome::Rejected(vec![CaseError::invalid(
                    ckpt_path.clone(),
                    message,
                )]);
            }
        };
        apply_checkpoint_resume(selected_scopes, &ledger)
    } else {
        (selected_scopes, 0)
    };

    PrepareOutcome::Ready(PreparedRun {
        selected_scopes,
        filtered,
        skipped_resumed,
        active_registry,
        ai_runtime,
    })
}
