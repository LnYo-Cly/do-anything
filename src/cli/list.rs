//! `da list`.

use super::*;

pub(crate) fn dispatch_list(default_output: OutputFormat, args: ListArgs) -> ExitCode {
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
    let filters = match args.filters.into_filters() {
        Ok(filters) => filters,
        Err(message) => return lint_usage_error(default_output, &message),
    };

    let mut errors = Vec::new();
    let mut files = Vec::new();
    let mut discovered: Vec<(LoadedCase, Filters)> = Vec::new();
    if let Some(cfg_path) = config_path {
        let ws = match WorkspaceConfig::load(&cfg_path) {
            Ok(ws) => ws,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        let selected_projects = match ws.select_projects(&filters.project) {
            Ok(projects) => projects,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        for project_name in &selected_projects {
            let Some(project) = ws.projects.get(project_name) else {
                continue;
            };
            let effective = ws.filters_for(project_name, &filters);
            let cases = list_load_cases(
                &project.paths,
                Some((project_name, &project.covers, project.always_run)),
                Some(&ws.path),
                &mut files,
                &mut errors,
            );
            for case in cases {
                discovered.push((case, effective.clone()));
            }
        }
    } else {
        let cases = list_load_cases(&args.paths, None, None, &mut files, &mut errors);
        for case in cases {
            discovered.push((case, filters.clone()));
        }
    }

    let all_cases: Vec<LoadedCase> = discovered.iter().map(|(case, _)| case.clone()).collect();
    let available = filter::Available::of(&all_cases);
    let total_discovered = all_cases.len();
    let uncovered_count = all_cases
        .iter()
        .filter(|loaded| filter::is_uncovered(&loaded.case))
        .count();
    let mut cases = Vec::new();
    for (loaded, effective) in &discovered {
        if let Some(matched_by) = effective.selection_reasons(&loaded.case) {
            cases.push(output::ListCase {
                file: loaded.path.clone(),
                name: loaded.case.name.clone(),
                project: loaded.case.project.clone(),
                suite: loaded.case.suite.clone(),
                layer: loaded.case.layer.clone(),
                tags: loaded.case.tags.clone(),
                covers: loaded.case.covers.clone(),
                matched_by,
            });
        }
    }
    let selected_count = cases.len();
    let filtered_count = total_discovered.saturating_sub(selected_count);
    let no_match = if errors.is_empty() && selected_count == 0 && !args.allow_empty {
        Some(filter::no_match_message_with_uncovered(
            &filters,
            &available,
            uncovered_count,
        ))
    } else {
        None
    };
    let secrets = Secrets::new();
    let report = output::ListReport {
        files: files.len(),
        total_discovered,
        selected_count,
        filtered_count,
        uncovered_count,
        cases,
        available,
        errors,
        no_match,
    };
    let rendered = output::render_list(&report, default_output.into(), &secrets);
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    if !report.errors.is_empty() {
        rejected_exit_code(&report.errors).into()
    } else if report.no_match.is_some() {
        DaExitCode::Usage.into()
    } else {
        DaExitCode::Success.into()
    }
}

/// Loads cases for `da list` without expanding variables, preflighting or
/// executing anything; only file discovery, parsing and workspace metadata
/// inheritance matter for selection.
pub(crate) fn list_load_cases(
    paths: &[PathBuf],
    project: Option<(&str, &[String], bool)>,
    config_path: Option<&Path>,
    files: &mut Vec<PathBuf>,
    errors: &mut Vec<CaseError>,
) -> Vec<LoadedCase> {
    let discovered = match case::discover(paths) {
        Ok(discovered) => discovered,
        Err(error) => {
            errors.push(error);
            return Vec::new();
        }
    };
    if discovered.is_empty() {
        let message = match project {
            Some((name, _, _)) => format!(
                "project `{name}`: no `.yaml` or `.yml` case files found; check `projects.{name}.paths` in `{}`",
                core_paths::display(config_path.unwrap_or_else(|| Path::new("da.yaml")))
            ),
            None => "no `.yaml` or `.yml` case files found; pass a case file or a directory that contains one".to_string(),
        };
        errors.push(CaseError::invalid(
            paths.first().cloned().unwrap_or_default(),
            message,
        ));
        return Vec::new();
    }
    let mut cases = Vec::new();
    for file in discovered {
        files.push(file.clone());
        match case::load_file_suite(&file) {
            Ok(loaded) => {
                for mut loaded_case in loaded.cases {
                    if let Some((name, covers, always_run)) = project {
                        if loaded_case.case.project.is_none() {
                            loaded_case.case.project = Some(name.to_string());
                        }
                        if !covers.is_empty() {
                            let mut merged = covers.to_vec();
                            for cover in &loaded_case.case.covers {
                                if !merged.contains(cover) {
                                    merged.push(cover.clone());
                                }
                            }
                            loaded_case.case.covers = merged;
                        }
                        if always_run {
                            loaded_case.case.always_run = true;
                        }
                    }
                    cases.push(loaded_case);
                }
            }
            Err(error) => errors.push(error),
        }
    }
    cases
}
