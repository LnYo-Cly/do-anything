//! Dispatches one selected case to a worker slot.

use super::*;

/// Runs one selected case (retrying after full teardown when `retries > 0`)
/// and stores its report at its own position.
#[allow(
    clippy::too_many_arguments,
    reason = "worker dispatch carries independent writers, shared collectors, cancellation, retry, and bail controls"
)]
pub(crate) fn run_one(
    index: usize,
    worker_id: usize,
    worker_total: usize,
    loaded: &LoadedCase,
    registry: &Registry,
    bus: &EventBus,
    writers: BundleWriters<'_>,
    collected: &Mutex<Collected>,
    secrets: &Mutex<&mut Secrets>,
    cancel: &CancelToken,
    retries: usize,
    bail_flag: Option<&AtomicBool>,
    failure_handler: Option<&dyn FailureHandler>,
    completion_sink: Option<&dyn CaseCompletionSink>,
) {
    let empty_saved = BTreeMap::new();
    run_one_with_hooks(
        index,
        index,
        worker_id,
        worker_total,
        loaded,
        CaseHooks::empty(&empty_saved),
        registry,
        bus,
        writers,
        collected,
        secrets,
        cancel,
        retries,
        bail_flag,
        failure_handler,
        completion_sink,
    );
}

#[allow(
    clippy::too_many_arguments,
    reason = "worker dispatch carries local/global positions, worker slot isolation, lifecycle hooks, writers, collectors, cancellation, retry, and bail controls"
)]
pub(crate) fn run_one_with_hooks(
    slot_index: usize,
    global_index: usize,
    worker_id: usize,
    worker_total: usize,
    loaded: &LoadedCase,
    hooks: CaseHooks<'_>,
    registry: &Registry,
    bus: &EventBus,
    writers: BundleWriters<'_>,
    collected: &Mutex<Collected>,
    secrets: &Mutex<&mut Secrets>,
    cancel: &CancelToken,
    retries: usize,
    bail_flag: Option<&AtomicBool>,
    failure_handler: Option<&dyn FailureHandler>,
    completion_sink: Option<&dyn CaseCompletionSink>,
) {
    bus.emit(Event::CaseStarted {
        case: global_index,
        name: loaded.case.name.clone(),
    });
    let case_started = Instant::now();
    let max_attempts = retries.saturating_add(1);
    let mut attempt = 0usize;
    let mut final_run: Option<CaseRun> = None;

    while attempt < max_attempts {
        attempt += 1;
        let run = run_case_with_hooks(
            global_index,
            worker_id,
            worker_total,
            loaded,
            hooks,
            registry,
            bus,
            secrets,
            writers.failures.is_some(),
            writers.record.is_some(),
            writers.trace_steps,
            cancel,
            failure_handler,
        );
        let should_retry = attempt < max_attempts
            && run.report.status != CaseStatus::Passed
            && !cancel.is_cancelled()
            && !is_non_retryable(&run.report);
        final_run = Some(run);
        if !should_retry {
            break;
        }
    }

    let Some(CaseRun {
        mut report,
        evidence,
        step_traces,
    }) = final_run
    else {
        return;
    };
    report.attempts = attempt;
    report.flaky = attempt > 1 && report.status == CaseStatus::Passed;
    if attempt > 1 {
        report.duration = case_started.elapsed();
    }

    if report.status != CaseStatus::Passed
        && let Some(writer) = writers.failures
    {
        // The bundle writer keeps one run directory and a staging counter, so
        // the workers take turns. The case directories themselves already
        // differ by position, so nothing else is shared.
        let mut writer = lock(writer);
        let secrets = lock(secrets);
        match writer.write_with_source(
            global_index,
            &report,
            loaded.source_yaml.as_deref(),
            &secrets,
            &evidence,
            &[],
        ) {
            Ok(directory) => report.bundle = Some(directory),
            Err(message) => lock(collected).bundle_errors.push((slot_index, message)),
        }
    }
    if let Some(writer) = writers.record {
        // A recording writer has one directory and a staging counter too, so
        // its workers take turns the same way.
        let mut writer = lock(writer);
        let secrets = lock(secrets);
        if let Err(message) = writer.write_with_source(
            global_index,
            &report,
            loaded.source_yaml.as_deref(),
            &secrets,
            &evidence,
            &step_traces,
        ) {
            lock(collected).bundle_errors.push((slot_index, message));
        }
    }
    if let Some(sink) = completion_sink {
        let secrets = lock(secrets);
        if let Err(message) =
            sink.on_case_completed(loaded, &report, &secrets, cancel.is_cancelled())
        {
            lock(collected).bundle_errors.push((slot_index, message));
        }
    }
    if report.status != CaseStatus::Passed
        && !cancel.is_cancelled()
        && let Some(flag) = bail_flag
    {
        flag.store(true, Ordering::Release);
    }
    bus.emit(Event::CaseFinished {
        case: global_index,
        name: report.name.clone(),
        status: report.status,
        duration: report.duration,
    });
    lock(collected).reports[slot_index] = Some(report);
}

/// Lightweight source location reference shared by case, file, and project
/// preflight checks.
#[derive(Clone, Copy)]
pub(crate) struct SourceRef<'a> {
    pub(crate) path: &'a Path,
    pub(crate) source_yaml: Option<&'a str>,
}

impl<'a> SourceRef<'a> {
    pub(crate) fn of_case(loaded: &'a LoadedCase) -> Self {
        Self {
            path: &loaded.path,
            source_yaml: loaded.source_yaml.as_deref(),
        }
    }
}

pub(crate) fn step_hint(registry: &Registry) -> String {
    let names = registry.names();
    if names.is_empty() {
        "no steps are registered; build with a driver feature enabled".to_string()
    } else {
        format!(
            "registered steps: {}",
            names
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}
