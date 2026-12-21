//! Data inputs, batches and checkpoints of a run.

use super::*;

/// Where `da run` / `da lint` loads cases and variable overrides from.
pub(crate) enum CaseSource {
    /// Zero-config positional case files or directories.
    Direct {
        paths: Vec<PathBuf>,
        sources: VarSources,
    },
    /// Multi-project workspace loaded from `da.yaml`.
    Workspace {
        config: Box<WorkspaceConfig>,
        selected_projects: Vec<String>,
        cli_vars_files: Vec<PathBuf>,
        cli_inline_vars: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct DataInputOptions {
    pub(crate) path: PathBuf,
    pub(crate) secret_policy: SecretColumnPolicy,
    pub(crate) row_key: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct DataBatchOptions {
    pub(crate) input: DataInputOptions,
    pub(crate) checkpoint: Option<PathBuf>,
    pub(crate) resume: bool,
    pub(crate) export_vars: Vec<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct LoadedBatchData<'a> {
    pub(crate) dataset: &'a DataSet,
    pub(crate) identities: &'a [PreparedRowIdentity],
}

pub(crate) fn parse_data_input_args(
    args: &DataInputArgs,
) -> Result<Option<DataInputOptions>, String> {
    let Some(path) = &args.data else {
        if !args.secret_cols.is_empty() {
            return Err("`--secret-cols` requires `--data <FILE>`".to_string());
        }
        if args.no_auto_secret_cols {
            return Err("`--no-auto-secret-cols` requires `--data <FILE>`".to_string());
        }
        if args.row_key.is_some() {
            return Err("`--row-key` requires `--data <FILE>`".to_string());
        }
        return Ok(None);
    };
    let row_key = match &args.row_key {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("`--row-key` column name must not be empty".to_string());
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let secret_policy = SecretColumnPolicy::new(!args.no_auto_secret_cols, &args.secret_cols)?;
    Ok(Some(DataInputOptions {
        path: path.clone(),
        secret_policy,
        row_key,
    }))
}

pub(crate) fn normalize_export_vars(raw: &[String]) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err("`--export-vars` contains an empty variable name".to_string());
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

pub(crate) fn parse_run_data_options(
    data_input: &DataInputArgs,
    checkpoint: Option<PathBuf>,
    resume: bool,
    export_vars: &[String],
    repeat: usize,
) -> Result<Option<DataBatchOptions>, String> {
    if resume && checkpoint.is_none() {
        return Err("`--resume` requires `--checkpoint <FILE>`".to_string());
    }
    if !export_vars.is_empty() && checkpoint.is_none() {
        return Err("`--export-vars` requires `--checkpoint <FILE>`".to_string());
    }
    if checkpoint.is_some() && data_input.data.is_none() {
        return Err("`--checkpoint` requires `--data <FILE>`".to_string());
    }
    if checkpoint.is_some() && repeat > 1 {
        return Err("`--checkpoint` cannot be combined with `--repeat > 1`".to_string());
    }
    let export_vars = normalize_export_vars(export_vars)?;
    let Some(input) = parse_data_input_args(data_input)? else {
        return Ok(None);
    };
    Ok(Some(DataBatchOptions {
        input,
        checkpoint,
        resume,
        export_vars,
    }))
}

pub(crate) fn load_batch_data(
    input: &DataInputOptions,
    secrets: &mut Secrets,
) -> Result<(DataSet, Vec<PreparedRowIdentity>), CaseError> {
    let dataset = data::load_dataset(&input.path)
        .map_err(|message| CaseError::invalid(input.path.clone(), message))?;
    // Register secret columns before validating row keys or preflighting cases
    // so PII cannot leak into any error, report, bundle, or model prompt.
    input
        .secret_policy
        .register_dataset_secrets(&dataset, secrets);
    let identities = data::prepare_row_identities(
        &dataset,
        input.row_key.as_deref(),
        &input.secret_policy,
        secrets,
    )?;
    Ok((dataset, identities))
}

pub(crate) fn apply_checkpoint_resume(
    scopes: Vec<runner::ProjectScope>,
    ledger: &CheckpointLedger,
) -> (Vec<runner::ProjectScope>, usize) {
    let mut skipped_resumed = 0usize;
    let mut remaining_projects = Vec::with_capacity(scopes.len());
    for mut project in scopes {
        let mut remaining_files = Vec::with_capacity(project.files.len());
        for mut file in project.files {
            let mut remaining_cases = Vec::with_capacity(file.cases.len());
            for loaded in file.cases {
                if loaded
                    .data_row
                    .as_ref()
                    .is_some_and(|meta| ledger.is_passed(meta))
                {
                    skipped_resumed += 1;
                } else {
                    remaining_cases.push(loaded);
                }
            }
            if !remaining_cases.is_empty() {
                file.cases = remaining_cases;
                remaining_files.push(file);
            }
        }
        if !remaining_files.is_empty() {
            project.files = remaining_files;
            remaining_projects.push(project);
        }
    }
    (remaining_projects, skipped_resumed)
}

pub(crate) fn collect_profile_from_step(
    step: &case::Step,
    vars: &BTreeMap<String, String>,
    secrets: &Secrets,
    out: &mut BTreeSet<String>,
) {
    if step.action != "browser.open" {
        return;
    }
    let Some(raw) = step.args.get("profile").and_then(|value| value.as_str()) else {
        return;
    };
    let mut temp_secrets = secrets.clone();
    let resolved = case::interpolate(
        &serde_json::Value::String(raw.to_string()),
        vars,
        &mut temp_secrets,
    )
    .ok()
    .and_then(|value| value.as_str().map(str::to_string))
    .unwrap_or_else(|| raw.to_string());
    let trimmed = resolved.trim();
    if !trimmed.is_empty() {
        out.insert(trimmed.to_string());
    }
}

pub(crate) fn warn_parallel_browser_profiles(
    scopes: &[runner::ProjectScope],
    jobs: usize,
    secrets: &Secrets,
) {
    if jobs <= 1 {
        return;
    }
    let total_cases = count_scope_cases(scopes);
    if total_cases == 0 {
        return;
    }
    let mut profile_case_counts: BTreeMap<String, usize> = BTreeMap::new();
    for project in scopes {
        for file in &project.files {
            for loaded in &file.cases {
                let mut case_profiles = BTreeSet::new();
                for step in project
                    .hooks
                    .before_each
                    .iter()
                    .chain(&file.hooks.before_each)
                    .chain(&loaded.case.steps)
                    .chain(&loaded.case.finally)
                    .chain(&file.hooks.after_each)
                    .chain(&project.hooks.after_each)
                {
                    collect_profile_from_step(step, &loaded.case.vars, secrets, &mut case_profiles);
                }
                for profile in case_profiles {
                    *profile_case_counts.entry(profile).or_insert(0) += 1;
                }
            }
        }
    }
    for (profile, count) in profile_case_counts {
        let safe_profile = secrets.redact(&profile);
        if count >= 2 {
            let _ = write_stderr(&format!(
                "warning: `--jobs {jobs}` shares `browser.open` profile `{safe_profile}` across {count} cases; named browser profiles hold an exclusive lock and cannot run concurrently (use `--jobs 1` or distinct per-row profiles)\n"
            ));
        } else if total_cases == 1 {
            let _ = write_stderr(&format!(
                "warning: `--jobs {jobs}` combined with `browser.open` profile `{safe_profile}`; named browser profiles hold an exclusive lock and cannot run concurrently across parallel workers (use `--jobs 1`)\n"
            ));
        }
    }
}
