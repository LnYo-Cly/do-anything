//! Executes a prepared run and its repeats.

use super::*;

pub(crate) fn execute_repeat_prepared(
    prepared: &PreparedRun,
    options: &RunOptions,
    secrets: &mut Secrets,
    cancel: &runner::CancelToken,
) -> RepeatOutcome {
    let failure_handler: Option<Arc<dyn runner::FailureHandler>> =
        if options.on_failure == RunOnFailure::AiHeal {
            prepared
                .ai_runtime
                .as_ref()
                .map(|rt| Arc::clone(rt) as Arc<dyn runner::FailureHandler>)
        } else {
            None
        };

    warn_parallel_browser_profiles(&prepared.selected_scopes, options.jobs, secrets);

    let started = Instant::now();
    let mut attempt_reports = Vec::with_capacity(options.repeat);

    for attempt in 1..=options.repeat {
        if cancel.is_cancelled() {
            break;
        }
        let mut bundles = if options.no_bundle {
            None
        } else {
            Some(FailureBundles::new(
                options
                    .bundle_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(bundle::DEFAULT_DIRECTORY)),
            ))
        };
        let attempt_record_dir = options
            .record
            .as_ref()
            .map(|root| root.join(format!("attempt-{attempt}")));
        let mut record = attempt_record_dir.clone().map(FailureBundles::record);

        let bus = EventBus::new();
        let outcome = runner::run_scoped(
            &prepared.selected_scopes,
            &prepared.active_registry,
            &bus,
            runner::RecordWriters {
                failures: bundles.as_mut(),
                record: record.as_mut(),
                trace_steps: options.trace_steps,
            },
            secrets,
            &runner::RunConfig {
                jobs: options.jobs,
                bail: options.bail,
                retries: 0,
                cancel: Some(cancel.clone()),
                failure_handler: failure_handler.clone(),
                completion_sink: None,
            },
        );

        match outcome {
            RunOutcome::Rejected { errors } => {
                return RepeatOutcome::Rejected {
                    repeat_count: options.repeat,
                    errors,
                };
            }
            RunOutcome::NoMatch { message } => {
                return RepeatOutcome::NoMatch {
                    repeat_count: options.repeat,
                    message,
                };
            }
            RunOutcome::Completed(mut report) => {
                report.filtered += prepared.filtered;
                let was_interrupted = report.interrupted;
                if let Some(rt) = &prepared.ai_runtime {
                    let usage = rt.usage_totals();
                    if usage.calls > 0 {
                        report.usage = Some(usage);
                    }
                }
                if let Some(dir) = &attempt_record_dir {
                    let _ = std::fs::create_dir_all(dir);
                    let built = run_attestation(&report, options);
                    if let Err(message) = bundle::write_manifest(dir, &built.manifest, secrets) {
                        report.bundle_errors.push(message);
                    }
                }
                attempt_reports.push(report);
                if was_interrupted || cancel.is_cancelled() {
                    break;
                }
            }
        }
    }

    let mut report = RepeatReport::from_attempts(
        options.repeat,
        attempt_reports,
        started.elapsed(),
        Vec::new(),
    );
    if cancel.is_cancelled() {
        report.interrupted = true;
    }
    RepeatOutcome::Completed(report)
}

/// Whether a case that did not pass on the first pass may be re-run for
/// classification. Invalid input is a case defect, not a flake: re-running it
/// would only repeat the same rejection.
pub(crate) fn is_retry_eligible(case: &CaseReport) -> bool {
    use do_anything::core::report::{CaseStatus, ProblemKind};

    if case.status == CaseStatus::Passed {
        return false;
    }
    let invalid_input = case
        .error
        .as_ref()
        .is_some_and(|problem| problem.kind == ProblemKind::InvalidInput)
        || case.steps.iter().any(|step| {
            step.error
                .as_ref()
                .is_some_and(|problem| problem.kind == ProblemKind::InvalidInput)
        });
    !invalid_input
}

/// Narrows prepared scopes to the cases identified by `(file, name)`, keeping
/// discovery order and dropping files and projects that keep no case.
pub(crate) fn narrow_scopes_to_cases(
    scopes: &[runner::ProjectScope],
    targets: &[(PathBuf, String)],
) -> Vec<runner::ProjectScope> {
    let mut remaining = targets.to_vec();
    let mut narrowed = Vec::new();
    for scope in scopes {
        let mut files = Vec::new();
        for file in &scope.files {
            let cases: Vec<LoadedCase> = file
                .cases
                .iter()
                .filter(|loaded| {
                    let key = (loaded.path.clone(), loaded.case.name.clone());
                    match remaining.iter().position(|candidate| *candidate == key) {
                        Some(position) => {
                            remaining.remove(position);
                            true
                        }
                        None => false,
                    }
                })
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
        if !files.is_empty() {
            narrowed.push(runner::ProjectScope {
                name: scope.name.clone(),
                source_file: scope.source_file.clone(),
                base_dir: scope.base_dir.clone(),
                vars: scope.vars.clone(),
                hooks: scope.hooks.clone(),
                files,
            });
        }
    }
    narrowed
}

/// Runs every selected case once, then re-runs only the cases that failed or
/// errored on that first pass until each has `attempts` total attempts.
///
/// A green first pass costs exactly one execution per case; every extra
/// attempt runs a fresh, fully torn-down scope narrowed to the failing cases.
pub(crate) fn execute_repeat_failures_prepared(
    prepared: &PreparedRun,
    options: &RunOptions,
    attempts: usize,
    secrets: &mut Secrets,
    cancel: &runner::CancelToken,
) -> RepeatOutcome {
    let failure_handler: Option<Arc<dyn runner::FailureHandler>> =
        if options.on_failure == RunOnFailure::AiHeal {
            prepared
                .ai_runtime
                .as_ref()
                .map(|rt| Arc::clone(rt) as Arc<dyn runner::FailureHandler>)
        } else {
            None
        };

    warn_parallel_browser_profiles(&prepared.selected_scopes, options.jobs, secrets);

    let started = Instant::now();
    let run_attempt =
        |scopes: &[runner::ProjectScope], attempt: usize, secrets: &mut Secrets| -> RunOutcome {
            let mut bundles = if options.no_bundle {
                None
            } else {
                Some(FailureBundles::new(
                    options
                        .bundle_dir
                        .clone()
                        .unwrap_or_else(|| PathBuf::from(bundle::DEFAULT_DIRECTORY)),
                ))
            };
            let attempt_record_dir = options
                .record
                .as_ref()
                .map(|root| root.join(format!("attempt-{attempt}")));
            let mut record = attempt_record_dir.clone().map(FailureBundles::record);
            let bus = EventBus::new();
            let outcome = runner::run_scoped(
                scopes,
                &prepared.active_registry,
                &bus,
                runner::RecordWriters {
                    failures: bundles.as_mut(),
                    record: record.as_mut(),
                    trace_steps: options.trace_steps,
                },
                secrets,
                &runner::RunConfig {
                    jobs: options.jobs,
                    bail: options.bail,
                    retries: 0,
                    cancel: Some(cancel.clone()),
                    failure_handler: failure_handler.clone(),
                    completion_sink: None,
                },
            );
            if let (Some(dir), RunOutcome::Completed(report)) = (&attempt_record_dir, &outcome)
                && report.cases.is_empty()
            {
                let _ = std::fs::create_dir_all(dir);
            }
            outcome
        };

    let first = match run_attempt(&prepared.selected_scopes, 1, secrets) {
        RunOutcome::Rejected { errors } => {
            return RepeatOutcome::Rejected {
                repeat_count: attempts,
                errors,
            };
        }
        RunOutcome::NoMatch { message } => {
            return RepeatOutcome::NoMatch {
                repeat_count: attempts,
                message,
            };
        }
        RunOutcome::Completed(mut report) => {
            report.filtered += prepared.filtered;
            report
        }
    };

    let targets: Vec<(PathBuf, String)> = first
        .cases
        .iter()
        .filter(|case| is_retry_eligible(case))
        .map(|case| (case.file.clone(), case.name.clone()))
        .collect();

    let mut retry_reports = Vec::new();
    if !targets.is_empty() && !first.interrupted && !cancel.is_cancelled() {
        let narrowed = narrow_scopes_to_cases(&prepared.selected_scopes, &targets);
        for attempt in 2..=attempts {
            if cancel.is_cancelled() {
                break;
            }
            match run_attempt(&narrowed, attempt, secrets) {
                RunOutcome::Completed(report) => {
                    let was_interrupted = report.interrupted;
                    retry_reports.push(report);
                    if was_interrupted || cancel.is_cancelled() {
                        break;
                    }
                }
                RunOutcome::Rejected { errors } => {
                    return RepeatOutcome::Rejected {
                        repeat_count: attempts,
                        errors,
                    };
                }
                RunOutcome::NoMatch { message } => {
                    return RepeatOutcome::NoMatch {
                        repeat_count: attempts,
                        message,
                    };
                }
            }
        }
    }

    let mut report = RepeatReport::from_failure_only_attempts(
        attempts,
        first,
        retry_reports,
        started.elapsed(),
        Vec::new(),
    );
    if cancel.is_cancelled() {
        report.interrupted = true;
    }
    RepeatOutcome::Completed(report)
}

pub(crate) fn execute_prepared(
    prepared: &PreparedRun,
    options: &RunOptions,
    secrets: &mut Secrets,
    cancel: &runner::CancelToken,
) -> RunOutcome {
    warn_parallel_browser_profiles(&prepared.selected_scopes, options.jobs, secrets);

    if prepared.selected_scopes.is_empty() && prepared.skipped_resumed > 0 {
        return RunOutcome::Completed(RunReport {
            cases: Vec::new(),
            hooks: Vec::new(),
            filtered: prepared.filtered,
            duration: Duration::ZERO,
            bundle_errors: Vec::new(),
            interrupted: false,
            bailed: false,
            not_run: 0,
            skipped_resumed: prepared.skipped_resumed,
            usage: None,
        });
    }

    let completion_sink: Option<Arc<dyn runner::CaseCompletionSink>> = if let Some(batch) =
        &options.data_batch
        && let Some(ckpt_path) = &batch.checkpoint
    {
        match CheckpointSink::open(
            ckpt_path.clone(),
            batch.export_vars.clone(),
            batch.input.secret_policy.clone(),
        ) {
            Ok(sink) => Some(Arc::new(sink) as Arc<dyn runner::CaseCompletionSink>),
            Err(message) => {
                return RunOutcome::Rejected {
                    errors: vec![CaseError {
                        file: ckpt_path.clone(),
                        message,
                        kind: CaseErrorKind::Environment,
                    }],
                };
            }
        }
    } else {
        None
    };

    let failure_handler: Option<Arc<dyn runner::FailureHandler>> =
        if options.on_failure == RunOnFailure::AiHeal {
            prepared
                .ai_runtime
                .as_ref()
                .map(|rt| Arc::clone(rt) as Arc<dyn runner::FailureHandler>)
        } else {
            None
        };

    let mut bundles = if options.no_bundle {
        None
    } else {
        Some(FailureBundles::new(
            options
                .bundle_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(bundle::DEFAULT_DIRECTORY)),
        ))
    };
    let mut record = options.record.clone().map(FailureBundles::record);

    let bus = EventBus::new();
    let mut outcome = runner::run_scoped(
        &prepared.selected_scopes,
        &prepared.active_registry,
        &bus,
        runner::RecordWriters {
            failures: bundles.as_mut(),
            record: record.as_mut(),
            trace_steps: options.trace_steps,
        },
        secrets,
        &runner::RunConfig {
            jobs: options.jobs,
            bail: options.bail,
            retries: options.retries,
            cancel: Some(cancel.clone()),
            failure_handler,
            completion_sink,
        },
    );
    if let RunOutcome::Completed(ref mut report) = outcome {
        report.filtered += prepared.filtered;
        report.skipped_resumed += prepared.skipped_resumed;
        if let Some(rt) = &prepared.ai_runtime {
            let usage = rt.usage_totals();
            if usage.calls > 0 {
                report.usage = Some(usage);
            }
        }
    }
    outcome
}

/// Run-level attestation of a completed run.
pub(crate) struct RunAttestation {
    /// The `manifest.json` document written last into a `--record` directory.
    pub(crate) manifest: serde_json::Value,
    /// Canonical digest over the case identities of the run.
    pub(crate) cases_digest: String,
}

/// Builds the run-level attestation from a completed report and the options
/// that produced it.
///
/// The attestation describes the run itself rather than any single case: what
/// was authorized, what was selected, and what the run concluded.
pub(crate) fn run_attestation(report: &RunReport, options: &RunOptions) -> RunAttestation {
    let cases: Vec<bundle::ManifestCase> = report
        .cases
        .iter()
        .map(|case| bundle::ManifestCase {
            case_file: run_compare::normalize_case_file(&core_paths::display(&case.file)),
            case_name: case.name.clone(),
            case_sha256: case.case_sha256.clone(),
        })
        .collect();
    let cases_digest = bundle::cases_digest(&cases);
    let summary = report.summary();
    let filters = &options.filters;
    let ai_calls = report.usage.as_ref().map_or(0, |usage| usage.calls as u64);
    let config_sha256 = match &options.source {
        CaseSource::Workspace { config, .. } => std::fs::read(&config.path)
            .ok()
            .map(|bytes| do_anything::core::sha256::hex(&bytes)),
        CaseSource::Direct { .. } => None,
    };
    let mut manifest = serde_json::json!({
        "schema_version": bundle::MANIFEST_SCHEMA_VERSION,
        "da_version": env!("CARGO_PKG_VERSION"),
        "created_at": bundle::now_millis(),
        "allow_ai": options.ai_config.is_some(),
        "ai_calls": ai_calls,
        "filters": {
            "project": &filters.project,
            "suite": &filters.suite,
            "layer": &filters.layer,
            "tag": &filters.tag,
            "skip_tag": &filters.skip_tag,
        },
        "coverage_scope": if filters.is_empty() { "full" } else { "partial" },
        "cases_digest": cases_digest,
        "case_count": report.cases.len(),
        "summary": {
            "cases": summary.cases,
            "passed": summary.cases_passed,
            "failed": summary.cases_failed,
            "errored": summary.cases_errored,
            "flaky": summary.cases_flaky,
            "not_run": summary.not_run,
            "filtered": summary.filtered,
            "skipped_resumed": summary.skipped_resumed,
        },
        "exit_code": do_anything::core::report::report_exit_code(report) as u8,
        "bailed": report.bailed,
        "interrupted": report.interrupted,
    });
    if let Some(usage) = &report.usage {
        manifest["usage"] = serde_json::json!({
            "calls": usage.calls,
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "total_tokens": usage.total_tokens,
        });
    }
    if let Some(hash) = config_sha256 {
        manifest["config_sha256"] = serde_json::Value::String(hash);
    }
    RunAttestation {
        manifest,
        cases_digest,
    }
}
