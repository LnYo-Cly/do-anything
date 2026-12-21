//! Entry points that run a set of loaded cases.

use super::*;

/// Validates every case, then runs the ones the filters select.
///
/// Validation covers step registration, argument schemas and variable
/// references, and it always covers every discovered case: a filter must not
/// let an invalid file escape the check. If anything is invalid no case runs at
/// all, because a partially executed run would make the result depend on case
/// order.
///
/// `secrets` collects every value that a `${env:NAME}` reference resolved.
/// Validation resolves the references of every case before the first case runs,
/// so the set is complete before the first failure bundle is written.
///
/// When `bundles` is given, every selected case that did not pass gets a
/// failure bundle before the run ends.
///
/// `jobs` is how many cases may run at the same time. One runs them one after
/// another; a value above the number of selected cases is the same as that
/// number, and a value below one is treated as one. Whatever the job count, a
/// case keeps its position in [`RunReport::cases`], so the output does not
/// depend on it. The events of one case stay in order, while events of
/// different cases may interleave.
pub fn run(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    bundles: Option<&mut FailureBundles>,
    filters: &Filters,
    secrets: &mut Secrets,
    jobs: usize,
) -> RunOutcome {
    run_with_record(cases, registry, bus, bundles, None, filters, secrets, jobs)
}

/// Bundle writers and step-trace options for one run.
#[derive(Default)]
pub struct RecordWriters<'a> {
    /// Failure-only bundle writer (`--bundle-dir` / default `.da/failures`).
    pub failures: Option<&'a mut FailureBundles>,
    /// Complete run record writer (`--record <DIRECTORY>`).
    pub record: Option<&'a mut FailureBundles>,
    /// Capture per-step session evidence after each executed step (`--trace-steps`).
    pub trace_steps: bool,
}

/// Runs the selected cases and writes every one of them to `record`.
///
/// `record` is the `--record` writer. Its presence makes the runner collect a
/// passing case's session evidence before the sessions close; `bundles` keeps
/// its own failure-only behavior. A case that fails may therefore be written
/// twice, once to each writer, from the same evidence. A writer error is
/// reported in [`RunReport::bundle_errors`] and never changes the verdict.
#[allow(clippy::too_many_arguments)] // The two writers are independent and must stay explicit.
pub fn run_with_record(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    bundles: Option<&mut FailureBundles>,
    record: Option<&mut FailureBundles>,
    filters: &Filters,
    secrets: &mut Secrets,
    jobs: usize,
) -> RunOutcome {
    run_with(
        cases,
        registry,
        bus,
        RecordWriters {
            failures: bundles,
            record,
            trace_steps: false,
        },
        filters,
        secrets,
        jobs,
    )
}

/// Runs the selected cases with explicit bundle writers and step-trace options.
pub fn run_with(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    writers: RecordWriters<'_>,
    filters: &Filters,
    secrets: &mut Secrets,
    jobs: usize,
) -> RunOutcome {
    run_configured(
        cases,
        registry,
        bus,
        writers,
        filters,
        secrets,
        &RunConfig {
            jobs,
            ..RunConfig::default()
        },
    )
}

/// Runs the selected cases with full execution controls (`jobs`, `bail`,
/// `retries`, and cooperative `cancel`).
pub fn run_configured(
    cases: &[LoadedCase],
    registry: &Registry,
    bus: &EventBus,
    writers: RecordWriters<'_>,
    filters: &Filters,
    secrets: &mut Secrets,
    config: &RunConfig,
) -> RunOutcome {
    let errors = preflight(cases, registry, secrets);
    if !errors.is_empty() {
        return RunOutcome::Rejected { errors };
    }

    let selected: Vec<&LoadedCase> = cases
        .iter()
        .filter(|loaded| filters.matches(&loaded.case))
        .collect();
    if selected.is_empty() && !filters.is_empty() {
        return RunOutcome::NoMatch {
            message: filter::no_match_message(filters, &filter::Available::of(cases)),
        };
    }
    let filtered = cases.len() - selected.len();

    let started = Instant::now();
    bus.emit(Event::RunStarted {
        cases: selected.len(),
    });

    // One worker per job, but never more workers than cases: a worker takes the
    // next case with a single atomic increment, so no case runs twice and none
    // is skipped unless `--bail` or cooperative cancellation stopped dispatch.
    // The report of each executed case is stored at its own position, keeping
    // output independent of which worker finished first.
    let next = AtomicUsize::new(0);
    let collected = Mutex::new(Collected::new(selected.len()));
    let secrets = Mutex::new(secrets);
    let cancel = config.cancel.clone().unwrap_or_default();
    let bailed = AtomicBool::new(false);
    let trace_steps = writers.trace_steps && writers.record.is_some();
    let bundles = writers.failures.map(Mutex::new);
    let record = writers.record.map(Mutex::new);
    let workers = config.jobs.max(1).min(selected.len());
    // Each spawned worker claims one distinct slot id, so a case can read its
    // own `${worker_id}` without any two concurrent slots sharing a value.
    let next_worker = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let worker_id = next_worker.fetch_add(1, Ordering::AcqRel);
                loop {
                    if cancel.is_cancelled() || (config.bail && bailed.load(Ordering::Acquire)) {
                        break;
                    }
                    let Some(index) = take_next(&next, selected.len()) else {
                        break;
                    };
                    if cancel.is_cancelled() || (config.bail && bailed.load(Ordering::Acquire)) {
                        break;
                    }
                    run_one(
                        index,
                        worker_id,
                        workers,
                        selected[index],
                        registry,
                        bus,
                        BundleWriters {
                            failures: bundles.as_ref(),
                            record: record.as_ref(),
                            trace_steps,
                        },
                        &collected,
                        &secrets,
                        &cancel,
                        config.retries,
                        config.bail.then_some(&bailed),
                        config.failure_handler.as_deref(),
                        config.completion_sink.as_deref(),
                    );
                }
            });
        }
    });

    // A worker that panicked would have resumed its panic when the scope
    // ended, so every started slot is filled here.
    let Collected {
        reports,
        mut bundle_errors,
    } = collected
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Bundle errors keep the order of the cases they belong to, not the order
    // in which the workers happened to fail writing them.
    bundle_errors.sort_by_key(|(index, _)| *index);

    let finished_cases: Vec<CaseReport> = reports.into_iter().flatten().collect();
    let not_run = selected.len().saturating_sub(finished_cases.len());
    let interrupted = cancel.is_cancelled();
    let did_bail = config.bail && bailed.load(Ordering::Acquire) && not_run > 0;

    let report = RunReport {
        cases: finished_cases,
        hooks: Vec::new(),
        filtered,
        duration: started.elapsed(),
        bundle_errors: bundle_errors
            .into_iter()
            .map(|(_, message)| message)
            .collect(),
        interrupted,
        bailed: did_bail,
        not_run,
        skipped_resumed: 0,
        usage: None,
    };
    bus.emit(Event::RunFinished {
        summary: report.summary(),
        duration: report.duration,
    });
    RunOutcome::Completed(report)
}
