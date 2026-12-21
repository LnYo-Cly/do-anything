//! The `da run` command body.

use super::*;

/// Everything one `da run` asked for, as the command line stated it.
pub(crate) struct RunOptions {
    pub(crate) source: CaseSource,
    pub(crate) filters: Filters,
    pub(crate) bundle_dir: Option<PathBuf>,
    pub(crate) no_bundle: bool,
    pub(crate) record: Option<PathBuf>,
    pub(crate) trace_steps: bool,
    pub(crate) jobs: usize,
    pub(crate) bail: bool,
    pub(crate) retries: usize,
    pub(crate) repeat: usize,
    pub(crate) repeat_failures: Option<usize>,
    pub(crate) summary_md: Option<PathBuf>,
    pub(crate) report_link: Option<String>,
    pub(crate) on_failure: RunOnFailure,
    pub(crate) ai_config: Option<RunAiConfig>,
    pub(crate) data_batch: Option<DataBatchOptions>,
}

/// Registers a cross-platform `Ctrl+C`/`SIGTERM` handler that triggers
/// cooperative cancellation on the first signal (letting `finally` blocks and
/// reverse session teardown run) and forces immediate exit `130` on the second.
pub(crate) fn install_interrupt_handler() -> runner::CancelToken {
    let cancel = runner::CancelToken::new();
    let signal_cancel = cancel.clone();
    let hits = Arc::new(AtomicUsize::new(0));
    let _ = ctrlc::set_handler(move || {
        let count = hits.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            signal_cancel.cancel();
            let _ = write_stderr(
                "da: interrupted, cleaning up open sessions (press Ctrl+C again to exit immediately)...\n",
            );
        } else {
            let _ = write_stderr("da: second interrupt received, exiting immediately.\n");
            std::process::exit(DaExitCode::Interrupted as i32);
        }
    });
    cancel
}

pub(crate) fn run(format: OutputFormat, registry: &Registry, options: RunOptions) -> ExitCode {
    let cancel = install_interrupt_handler();
    if options.repeat <= 1 && options.repeat_failures.is_none() {
        let mut secrets = Secrets::new();
        let mut outcome = match prepare_run_cases(registry, &options, &mut secrets) {
            PrepareOutcome::Ready(prepared) => {
                execute_prepared(&prepared, &options, &mut secrets, &cancel)
            }
            PrepareOutcome::DisallowedAi { file, action } => {
                return session_usage_error(
                    format,
                    &format!(
                        "`{}` uses `{action}`, which requires `--allow-ai` with `--model` or `--model-hook` (default `da run` is strictly 0-token)",
                        do_anything::core::paths::display(&file)
                    ),
                );
            }
            PrepareOutcome::Rejected(errors) => RunOutcome::Rejected { errors },
            PrepareOutcome::NoMatch(message) => RunOutcome::NoMatch { message },
        };
        // The run-level manifest is the last file of a recorded run: every case
        // bundle is already complete when it is written.
        let mut attestation = None;
        if let RunOutcome::Completed(report) = &mut outcome {
            let built = run_attestation(report, &options);
            if let Some(record_dir) = &options.record
                && let Err(message) = bundle::write_manifest(record_dir, &built.manifest, &secrets)
            {
                report.bundle_errors.push(message);
            }
            attestation = Some(built.cases_digest);
        }
        if let Some(summary_path) = &options.summary_md {
            let link = options
                .report_link
                .as_deref()
                .or_else(|| options.record.as_ref().map(|_| "report.html"));
            let md = output::render_run_summary_markdown(&outcome, &secrets, link);
            if let Err(message) = write_markdown_summary(summary_path, &md) {
                match &mut outcome {
                    RunOutcome::Completed(report) => report.bundle_errors.push(message),
                    _ => {
                        let _ = write_stderr(&format!("error: {message}\n"));
                    }
                }
            }
        }
        let mut rendered = output::render(&outcome, format.into(), &secrets);
        if let Some(digest) = &attestation
            && format == OutputFormat::Json
        {
            rendered.stdout = output::with_run_attestation(
                &rendered.stdout,
                options.ai_config.is_some(),
                digest,
                &secrets,
            );
        }
        // A write error must not replace the run's exit code. The common case is a
        // reader that exits early, such as `head` or `jq`; there is usually nowhere
        // left to report the failure either.
        let _ = write_stdout(&rendered.stdout);
        let _ = write_stderr(&rendered.stderr);
        return outcome.exit_code().into();
    }

    let mut secrets = Secrets::new();
    let requested_attempts = options.repeat_failures.unwrap_or(options.repeat);
    let mut outcome = match prepare_run_cases(registry, &options, &mut secrets) {
        PrepareOutcome::Ready(prepared) => match options.repeat_failures {
            Some(attempts) => execute_repeat_failures_prepared(
                &prepared,
                &options,
                attempts,
                &mut secrets,
                &cancel,
            ),
            None => execute_repeat_prepared(&prepared, &options, &mut secrets, &cancel),
        },
        PrepareOutcome::DisallowedAi { file, action } => {
            return session_usage_error(
                format,
                &format!(
                    "`{}` uses `{action}`, which requires `--allow-ai` with `--model` or `--model-hook` (default `da run` is strictly 0-token)",
                    do_anything::core::paths::display(&file)
                ),
            );
        }
        PrepareOutcome::Rejected(errors) => RepeatOutcome::Rejected {
            repeat_count: requested_attempts,
            errors,
        },
        PrepareOutcome::NoMatch(message) => RepeatOutcome::NoMatch {
            repeat_count: requested_attempts,
            message,
        },
    };
    if let Some(summary_path) = &options.summary_md {
        let md = output::render_repeat_summary_markdown(&outcome, &secrets);
        if let Err(message) = write_markdown_summary(summary_path, &md) {
            match &mut outcome {
                RepeatOutcome::Completed(report) => report.bundle_errors.push(message),
                _ => {
                    let _ = write_stderr(&format!("error: {message}\n"));
                }
            }
        }
    }
    if let (Some(record_dir), RepeatOutcome::Completed(_)) = (&options.record, &outcome) {
        let summary_value = output::repeat_json(&outcome, &secrets);
        if let Err(message) = write_repeat_summary(record_dir, &summary_value)
            && let RepeatOutcome::Completed(report) = &mut outcome
        {
            report.bundle_errors.push(message);
        }
    }
    let rendered = output::render_repeat(&outcome, format.into(), &secrets);
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    outcome.exit_code().into()
}
