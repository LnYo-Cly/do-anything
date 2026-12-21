//! Loads cases from files and from a workspace.

use super::*;

/// The files a path list expands to and their scoped representation.
pub(crate) struct LoadedCases {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) scopes: Vec<runner::ProjectScope>,
    pub(crate) errors: Vec<CaseError>,
}

/// Returns the workspace config path a `--against` argument points to, when it
/// is a `da.yaml` file or a directory that contains one.
pub(crate) fn baseline_workspace_config_path(against: &Path) -> Option<PathBuf> {
    if against.is_dir() {
        let candidate = against.join(DEFAULT_CONFIG_FILE);
        return candidate.is_file().then_some(candidate);
    }
    against
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == DEFAULT_CONFIG_FILE)
        .then(|| against.to_path_buf())
}

/// Collects the project-level and file-level lifecycle hooks declared around
/// loaded scopes so `da lint --against` can compare them like case steps.
pub(crate) fn collect_hook_scopes(scopes: &[runner::ProjectScope]) -> Vec<strength::HookScope> {
    let mut collected = Vec::new();
    for project in scopes {
        let owner = (!project.name.is_empty()).then(|| project.name.clone());
        if let Some(name) = &owner {
            collected.push(strength::HookScope {
                project: Some(name.clone()),
                owner: None,
                file: project.source_file.clone(),
                vars: project.vars.clone(),
                hooks: project.hooks.clone(),
            });
        }
        for file in &project.files {
            collected.push(strength::HookScope {
                project: None,
                owner: owner.clone(),
                file: file.path.clone(),
                vars: file.vars.clone(),
                hooks: file.hooks.clone(),
            });
        }
    }
    collected
}

/// Discovers, loads and parses every case or multi-case suite file without
/// running anything.
///
/// A file that does not parse becomes an entry in `errors`; the remaining files
/// still load, so lint can report every problem at once.
pub(crate) fn load_cases(
    paths: &[PathBuf],
    sources: &VarSources,
    batch: Option<LoadedBatchData<'_>>,
    secrets: &mut Secrets,
) -> LoadedCases {
    let files = match case::discover(paths) {
        Ok(files) => files,
        Err(error) => {
            return LoadedCases {
                files: Vec::new(),
                scopes: Vec::new(),
                errors: vec![error],
            };
        }
    };
    if files.is_empty() {
        return LoadedCases {
            files,
            scopes: Vec::new(),
            errors: vec![CaseError::invalid(
                paths.first().cloned().unwrap_or_default(),
                "no `.yaml` or `.yml` case files found; pass a case file or a directory that contains one",
            )],
        };
    }

    let mut file_scopes = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    // The command line beats the case file, and a later source beats an earlier
    // one: `vars:` first, then each `--vars-file` in order, then `--var`.
    // A value in a vars file may itself reference the environment; the problem
    // then belongs to that file, not to the case the value ends up in.
    let mut overrides: Vec<(String, String)> = Vec::new();
    let mut overridden_names = BTreeSet::new();
    for (file, entries) in &sources.files {
        for (name, value) in entries {
            overridden_names.insert(name.clone());
            match case::expand_env(value, secrets) {
                Ok(value) => overrides.push((name.clone(), value)),
                Err(message) => errors.push(CaseError::invalid(
                    file.clone(),
                    format!("variable `{name}`: {message}"),
                )),
            }
        }
    }
    for (name, _) in &sources.inline {
        overridden_names.insert(name.clone());
    }
    overrides.extend(sources.inline.iter().cloned());
    let overridden_vars: Vec<String> = overridden_names.into_iter().collect();

    for file in &files {
        match case::load_file_suite(file) {
            Ok(mut loaded_file) => {
                if let Err(message) = case::expand_vars(&mut loaded_file.file_vars, secrets) {
                    errors.push(CaseError::invalid(loaded_file.path.clone(), message));
                    continue;
                }
                for (name, value) in &overrides {
                    loaded_file.file_vars.insert(name.clone(), value.clone());
                }

                let mut valid_cases = Vec::with_capacity(loaded_file.cases.len());
                let mut file_had_error = false;
                for mut loaded_case in loaded_file.cases {
                    if let Err(message) = case::expand_vars(&mut loaded_case.case.vars, secrets) {
                        errors.push(CaseError::invalid(loaded_case.path.clone(), message));
                        file_had_error = true;
                        continue;
                    }
                    if let Some(batch) = batch {
                        valid_cases.extend(data::expand_case_with_dataset(
                            &loaded_case,
                            batch.dataset,
                            batch.identities,
                            &overrides,
                            &overridden_vars,
                        ));
                    } else {
                        // A case that does not use the name ignores it.
                        for (name, value) in &overrides {
                            loaded_case.case.vars.insert(name.clone(), value.clone());
                        }
                        loaded_case.overridden_vars = overridden_vars.clone();
                        valid_cases.push(loaded_case);
                    }
                }
                if file_had_error && valid_cases.is_empty() {
                    continue;
                }
                file_scopes.push(runner::FileScope {
                    path: loaded_file.path,
                    source_yaml: None,
                    vars: loaded_file.file_vars,
                    hooks: loaded_file.hooks,
                    cases: valid_cases,
                });
            }
            Err(error) => errors.push(error),
        }
    }

    let scopes = if file_scopes.is_empty() {
        Vec::new()
    } else {
        vec![runner::ProjectScope {
            name: String::new(),
            source_file: PathBuf::new(),
            base_dir: None,
            vars: BTreeMap::new(),
            hooks: LifecycleHooks::default(),
            files: file_scopes,
        }]
    };

    LoadedCases {
        files,
        scopes,
        errors,
    }
}

/// Authorizes and registers external plugins declared inside a workspace config
/// (`da.yaml`), enforcing `--trust-config-plugins` and emitting an audit line
/// on stderr for every workspace plugin executable that gets loaded.
pub(crate) fn register_workspace_plugins(
    registry: &mut Registry,
    workspace: &WorkspaceConfig,
    selected_projects: &[String],
    cli_plugins: &[PathBuf],
    trust_config_plugins: bool,
) -> Result<(), (DaExitCode, String)> {
    let requested = workspace.selected_plugins(selected_projects);
    if requested.is_empty() {
        return Ok(());
    }
    let already_loaded: BTreeSet<PathBuf> = cli_plugins
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let pending: Vec<PathBuf> = requested
        .into_iter()
        .filter(|path| {
            let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            !already_loaded.contains(&key)
        })
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    if !trust_config_plugins {
        let names: Vec<String> = pending.iter().map(|p| core_paths::display(p)).collect();
        return Err((
            DaExitCode::Usage,
            format!(
                "workspace config `{}` declares external plugin(s): {}; pass `--trust-config-plugins` to authorize executing them, or load them explicitly via `--plugin <EXECUTABLE>`",
                core_paths::display(&workspace.path),
                names.join(", ")
            ),
        ));
    }
    for plugin in &pending {
        let _ = write_stderr(&format!(
            "da: loading trusted workspace plugin from {}: {}\n",
            core_paths::display(&workspace.path),
            core_paths::display(plugin),
        ));
    }
    register_plugins(registry, &pending).map(|_| ())
}

pub(crate) struct WorkspaceProjectEntry {
    pub(crate) scope: runner::ProjectScope,
    pub(crate) filters: Filters,
}

pub(crate) struct LoadedWorkspaceCases {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) projects: Vec<WorkspaceProjectEntry>,
    pub(crate) errors: Vec<CaseError>,
}

/// Loads every selected workspace project's cases and 3-tier lifecycle scopes
/// with strict `CLI > project > defaults > case vars` precedence and
/// per-project filters.
pub(crate) fn load_workspace_cases(
    config: &WorkspaceConfig,
    selected_projects: &[String],
    cli_vars_files: &[PathBuf],
    cli_inline_vars: &[(String, String)],
    cli_filters: &Filters,
    batch: Option<LoadedBatchData<'_>>,
    secrets: &mut Secrets,
) -> LoadedWorkspaceCases {
    let mut all_files = Vec::new();
    let mut projects = Vec::new();
    let mut errors = Vec::new();

    for project_name in selected_projects {
        let Some(project) = config.projects.get(project_name) else {
            continue;
        };
        let files = match case::discover(&project.paths) {
            Ok(files) => files,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        if files.is_empty() {
            errors.push(CaseError::invalid(
                project.paths.first().cloned().unwrap_or_default(),
                format!(
                    "project `{project_name}`: no `.yaml` or `.yml` case files found; check `projects.{project_name}.paths` in `{}`",
                    core_paths::display(&config.path)
                ),
            ));
            continue;
        }

        let workspace_layers = config.var_layers_for(project_name, &[], &[]);
        let mut workspace_overrides: Vec<(String, String)> = Vec::new();
        let mut cli_overrides: Vec<(String, String)> = Vec::new();
        let mut overridden_names = BTreeSet::new();
        let mut load_layer = |layer: VarLayer, target: &mut Vec<(String, String)>| match layer {
            VarLayer::File(path) => match case::load_vars_file(&path) {
                Ok(pairs) => {
                    for (name, value) in pairs {
                        overridden_names.insert(name.clone());
                        match case::expand_env(&value, secrets) {
                            Ok(expanded) => target.push((name, expanded)),
                            Err(message) => errors.push(CaseError::invalid(
                                path.clone(),
                                format!("variable `{name}`: {message}"),
                            )),
                        }
                    }
                }
                Err(message) => errors.push(CaseError::invalid(path, message)),
            },
            VarLayer::Inline {
                source,
                entries: inline_entries,
            } => {
                for (name, value) in inline_entries {
                    overridden_names.insert(name.clone());
                    match case::expand_env(&value, secrets) {
                        Ok(expanded) => target.push((name, expanded)),
                        Err(message) => errors.push(CaseError::invalid(
                            source.clone(),
                            format!("variable `{name}`: {message}"),
                        )),
                    }
                }
            }
            VarLayer::CliLiteral(inline_entries) => {
                for (name, value) in inline_entries {
                    overridden_names.insert(name.clone());
                    target.push((name, value));
                }
            }
        };
        for layer in workspace_layers {
            load_layer(layer, &mut workspace_overrides);
        }
        for file in cli_vars_files {
            load_layer(VarLayer::File(file.clone()), &mut cli_overrides);
        }
        if !cli_inline_vars.is_empty() {
            load_layer(
                VarLayer::CliLiteral(cli_inline_vars.to_vec()),
                &mut cli_overrides,
            );
        }
        let overridden_vars: Vec<String> = overridden_names.into_iter().collect();
        let mut project_vars = BTreeMap::new();
        for (name, value) in workspace_overrides.iter().chain(&cli_overrides) {
            project_vars.insert(name.clone(), value.clone());
        }
        let project_filters = config.filters_for(project_name, cli_filters);
        let project_hooks = config.hooks_for(project_name);
        let project_covers = project.covers.clone();
        let project_always_run = project.always_run;
        let mut project_file_scopes = Vec::with_capacity(files.len());

        for file in files {
            all_files.push(file.clone());
            match case::load_file_suite(&file) {
                Ok(mut loaded_file) => {
                    if let Err(message) = case::expand_vars(&mut loaded_file.file_vars, secrets) {
                        errors.push(CaseError::invalid(loaded_file.path.clone(), message));
                        continue;
                    }
                    for (name, value) in workspace_overrides.iter().chain(&cli_overrides) {
                        loaded_file.file_vars.insert(name.clone(), value.clone());
                    }

                    let mut valid_cases = Vec::with_capacity(loaded_file.cases.len());
                    let mut file_had_error = false;
                    for mut loaded_case in loaded_file.cases {
                        if let Err(message) = case::expand_vars(&mut loaded_case.case.vars, secrets)
                        {
                            errors.push(CaseError::invalid(loaded_case.path.clone(), message));
                            file_had_error = true;
                            continue;
                        }
                        for (name, value) in &workspace_overrides {
                            loaded_case.case.vars.insert(name.clone(), value.clone());
                        }
                        if loaded_case.case.project.is_none() {
                            loaded_case.case.project = Some(project_name.clone());
                        }
                        if !project_covers.is_empty() {
                            let mut merged = project_covers.clone();
                            for cover in &loaded_case.case.covers {
                                if !merged.contains(cover) {
                                    merged.push(cover.clone());
                                }
                            }
                            loaded_case.case.covers = merged;
                        }
                        if project_always_run {
                            loaded_case.case.always_run = true;
                        }
                        if let Some(batch) = batch {
                            valid_cases.extend(data::expand_case_with_dataset(
                                &loaded_case,
                                batch.dataset,
                                batch.identities,
                                &cli_overrides,
                                &overridden_vars,
                            ));
                        } else {
                            for (name, value) in &cli_overrides {
                                loaded_case.case.vars.insert(name.clone(), value.clone());
                            }
                            loaded_case.overridden_vars = overridden_vars.clone();
                            valid_cases.push(loaded_case);
                        }
                    }
                    if file_had_error && valid_cases.is_empty() {
                        continue;
                    }
                    project_file_scopes.push(runner::FileScope {
                        path: loaded_file.path,
                        source_yaml: None,
                        vars: loaded_file.file_vars,
                        hooks: loaded_file.hooks,
                        cases: valid_cases,
                    });
                }
                Err(error) => errors.push(error),
            }
        }

        projects.push(WorkspaceProjectEntry {
            scope: runner::ProjectScope {
                name: project_name.clone(),
                source_file: config.path.clone(),
                base_dir: config.path.parent().map(Path::to_path_buf),
                vars: project_vars,
                hooks: project_hooks,
                files: project_file_scopes,
            },
            filters: project_filters,
        });
    }

    LoadedWorkspaceCases {
        files: all_files,
        projects,
        errors,
    }
}
