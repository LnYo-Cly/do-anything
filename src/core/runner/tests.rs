
use super::*;
use crate::core::case::Case;
use crate::core::observer::Observer;
use crate::core::registry::StepDefinition;
use crate::core::session::{Evidence, Session};
use serde_json::json;

/// An observer that reports the arguments it was created with.
struct Echo(Value);

impl Observer for Echo {
    fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
        Ok(())
    }

    fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
        Ok(self.0.clone())
    }
}

/// An observer that cannot collect, as a file that cannot be read would.
struct Broken;

impl Observer for Broken {
    fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
        Ok(())
    }

    fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
        Err(ObserverError::Environment(
            "could not read `app.log`".to_string(),
        ))
    }
}

fn test_case(name: &str, steps: Vec<Step>) -> Case {
    Case {
        name: name.to_string(),
        vars: BTreeMap::new(),
        project: None,
        suite: None,
        layer: None,
        tags: Vec::new(),
        covers: Vec::new(),
        always_run: false,
        observe: Vec::new(),
        on_overlay: Vec::new(),
        steps,
        finally: Vec::new(),
    }
}

fn registry() -> Registry {
    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "test.echo",
            description: "Returns the `value` argument.",
            args_schema: json!({"type": "object"}),
            validate: |args: &Value| {
                if args.get("value").is_some() {
                    Ok(())
                } else {
                    Err("invalid arguments: `value` is required".to_string())
                }
            },
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |args: &Value, _sessions| Ok(args.get("value").cloned().unwrap_or(Value::Null)),
        })
        .expect("the test step must register");
    registry
        .register(StepDefinition {
            name: "test.fail",
            description: "Fails the environment.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| {
                Err(StepError::Environment(
                    "the target refused the connection".to_string(),
                ))
            },
        })
        .expect("the failing test step must register");
    registry
        .register(StepDefinition {
            name: "test.wait",
            description: "Waits `ms` milliseconds, then returns `value`.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |args: &Value, _sessions| {
                let millis = args.get("ms").and_then(Value::as_u64).unwrap_or(0);
                std::thread::sleep(Duration::from_millis(millis));
                Ok(args.get("value").cloned().unwrap_or(Value::Null))
            },
        })
        .expect("the waiting test step must register");
    registry
        .register(StepDefinition {
            name: "test.scalar",
            description: "Returns a number.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| Ok(json!(5)),
        })
        .expect("the scalar test step must register");
    registry
        .register(StepDefinition {
            name: "test.execution",
            description: "Fails its own work.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| {
                Err(StepError::Execution(
                    "the step could not finish its work".to_string(),
                ))
            },
        })
        .expect("the failing test step must register");
    registry
        .register(StepDefinition {
            name: "test.timeout",
            description: "Exceeds its time budget.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| {
                Err(StepError::Timeout(
                    "the step did not finish within 10 ms".to_string(),
                ))
            },
        })
        .expect("the timing-out test step must register");
    registry
        .register(StepDefinition {
            name: "test.invalid",
            description: "Refuses its arguments at run time.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, _| {
                Err(StepError::InvalidArguments(
                    "invalid arguments: `value` is required".to_string(),
                ))
            },
        })
        .expect("the invalid test step must register");
    registry
        .register_observer(crate::core::observer::ObserverDefinition {
            name: "test.watch",
            description: "Reports its arguments.",
            args_schema: json!({"type": "object"}),
            validate: |args: &Value| {
                if args.get("note").is_some() {
                    Ok(())
                } else {
                    Err("invalid arguments: `note` is required".to_string())
                }
            },
            create: |args| Ok(Box::new(Echo(args.clone()))),
        })
        .expect("the echoing observer must register");
    registry
        .register_observer(crate::core::observer::ObserverDefinition {
            name: "test.broken",
            description: "Cannot collect.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            create: |_| Ok(Box::new(Broken)),
        })
        .expect("the broken observer must register");
    registry
}

fn observation(name: &str, kind: &str, args: Value) -> crate::core::case::Observation {
    crate::core::case::Observation {
        name: name.to_string(),
        kind: kind.to_string(),
        args,
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
    }
}

/// A step that takes time, so a case can be made to finish after a later one.
fn wait(millis: u64, value: Value) -> Step {
    Step {
        action: "test.wait".to_string(),
        args: json!({ "ms": millis, "value": value }),
        expect: Vec::new(),
        optional: false,
        retry: None,
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    }
}

fn echo(value: Value, expect: Vec<crate::core::case::Expectation>) -> Step {
    Step {
        action: "test.echo".to_string(),
        args: json!({ "value": value }),
        expect,
        optional: false,
        retry: None,
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    }
}

fn loaded(steps: Vec<Step>) -> Vec<LoadedCase> {
    vec![LoadedCase::new(
        "case.yaml".into(),
        test_case("case", steps),
    )]
}

/// A step that calls one of the test steps that fails without arguments.
fn failing(action: &str) -> Step {
    Step {
        action: action.to_string(),
        args: json!({}),
        optional: false,
        retry: None,
        expect: Vec::new(),
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    }
}

/// The same step, marked as optional.
fn optional(mut step: Step) -> Step {
    step.optional = true;
    step
}

/// The single case of a run that must have completed.
fn one_case(outcome: RunOutcome) -> CaseReport {
    let RunOutcome::Completed(mut report) = outcome else {
        panic!("the run must complete, got: {outcome:?}");
    };
    assert_eq!(report.cases.len(), 1, "{report:?}");
    report.cases.remove(0)
}

#[test]
fn a_passing_case_returns_success() {
    let bus = EventBus::new();
    let outcome = run(
        &loaded(vec![echo(json!(1), Vec::new())]),
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
    assert!(outcome.is_ok());
}

#[test]
fn a_failed_assertion_stops_the_case_and_skips_the_rest() {
    let bus = EventBus::new();
    let mut failing = echo(json!("wrong"), Vec::new());
    failing.expect = vec![crate::core::case::Expectation {
        path: "$".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!("right")),
    }];
    let outcome = run(
        &loaded(vec![failing, echo(json!(1), Vec::new())]),
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    assert_eq!(report.cases[0].status, CaseStatus::Failed);
    assert_eq!(report.cases[0].steps[0].status, StepStatus::Failed);
    assert_eq!(report.cases[0].steps[1].status, StepStatus::Skipped);
}

#[test]
fn an_optional_step_that_fails_an_assertion_is_skipped_and_the_case_continues() {
    let mut failing = echo(json!("wrong"), Vec::new());
    failing.optional = true;
    failing.expect = vec![crate::core::case::Expectation {
        path: "$".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!("right")),
    }];

    let outcome = run(
        &loaded(vec![failing, echo(json!("after"), Vec::new())]),
        &registry(),
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(
        outcome.exit_code(),
        crate::exit::ExitCode::Success,
        "a skipped optional step must not fail the run: {outcome:?}"
    );
    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    assert_eq!(report.summary().steps_skipped, 1);
    assert_eq!(report.summary().steps_passed, 1);
    let case = &report.cases[0];
    assert_eq!(case.status, CaseStatus::Passed);
    let skipped = &case.steps[0];
    assert_eq!(skipped.status, StepStatus::Skipped);
    assert_eq!(
        skipped.error.as_ref().map(|problem| problem.kind),
        Some(ProblemKind::Assertion),
        "the problem stays in the report for a reader"
    );
    assert_eq!(skipped.result, Some(json!("wrong")));
    assert_eq!(skipped.assertions.len(), 1);
    assert!(!skipped.assertions[0].passed);
    assert_eq!(
        case.steps[1].status,
        StepStatus::Passed,
        "the step after a skipped optional step must run"
    );
    assert_eq!(case.steps[1].result, Some(json!("after")));
}

#[test]
fn an_optional_step_that_cannot_finish_is_skipped() {
    for action in ["test.execution", "test.timeout"] {
        let outcome = run(
            &loaded(vec![
                optional(failing(action)),
                echo(json!("after"), Vec::new()),
            ]),
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(
            outcome.exit_code(),
            crate::exit::ExitCode::Success,
            "`{action}` on an optional step must be skipped: {outcome:?}"
        );
        let case = one_case(outcome);
        assert_eq!(case.status, CaseStatus::Passed, "{action}");
        assert_eq!(case.steps[0].status, StepStatus::Skipped, "{action}");
        assert!(
            case.steps[0].error.is_some(),
            "`{action}`: the cause must stay in the report"
        );
        assert_eq!(case.steps[1].status, StepStatus::Passed, "{action}");
        assert_eq!(case.steps[1].result, Some(json!("after")), "{action}");
    }
}

#[test]
fn an_optional_step_with_an_environment_error_stops_the_case() {
    let outcome = run(
        &loaded(vec![
            optional(failing("test.fail")),
            echo(json!("after"), Vec::new()),
        ]),
        &registry(),
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(
        outcome.exit_code(),
        crate::exit::ExitCode::Environment,
        "an environment error must not be skipped: {outcome:?}"
    );
    let case = one_case(outcome);
    assert_eq!(case.status, CaseStatus::Error);
    assert_eq!(case.steps[0].status, StepStatus::Error);
    assert_eq!(
        case.error.as_ref().map(|problem| problem.kind),
        Some(ProblemKind::Environment)
    );
    assert_eq!(
        case.steps[1].status,
        StepStatus::Skipped,
        "the case must stop after an environment error"
    );
    assert_eq!(case.steps[1].result, None);
}

#[test]
fn an_optional_step_with_invalid_input_stops_the_case() {
    let outcome = run(
        &loaded(vec![
            optional(failing("test.invalid")),
            echo(json!("after"), Vec::new()),
        ]),
        &registry(),
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(
        outcome.exit_code(),
        crate::exit::ExitCode::InvalidCase,
        "invalid input must not be skipped: {outcome:?}"
    );
    let case = one_case(outcome);
    assert_eq!(case.status, CaseStatus::Error);
    assert_eq!(case.steps[0].status, StepStatus::Error);
    assert_eq!(case.steps[1].status, StepStatus::Skipped);
}

#[test]
fn a_step_without_optional_keeps_its_old_outcome() {
    for (action, exit) in [
        ("test.execution", crate::exit::ExitCode::TestFailure),
        ("test.timeout", crate::exit::ExitCode::Timeout),
        ("test.fail", crate::exit::ExitCode::Environment),
        ("test.invalid", crate::exit::ExitCode::InvalidCase),
    ] {
        let outcome = run(
            &loaded(vec![failing(action), echo(json!("after"), Vec::new())]),
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), exit, "`{action}`: {outcome:?}");
        let case = one_case(outcome);
        assert_eq!(case.status, CaseStatus::Error, "`{action}`");
        assert_eq!(case.steps[0].status, StepStatus::Error, "`{action}`");
        assert_eq!(case.steps[1].status, StepStatus::Skipped, "`{action}`");
    }
}

#[test]
fn an_environment_error_wins_over_a_failed_assertion() {
    let bus = EventBus::new();
    let mut failing = echo(json!("wrong"), Vec::new());
    failing.expect = vec![crate::core::case::Expectation {
        path: "$".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!("right")),
    }];
    let broken = Step {
        action: "test.fail".to_string(),
        args: json!({}),
        expect: Vec::new(),
        optional: false,
        retry: None,
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    };
    let mut cases = loaded(vec![failing]);
    cases.push(LoadedCase::new(
        "other.yaml".into(),
        test_case("other", vec![broken]),
    ));

    let outcome = run(
        &cases,
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Environment);
}

#[test]
fn invalid_arguments_reject_the_run_before_any_step_runs() {
    let mut bad = echo(json!(1), Vec::new());
    bad.args = json!({});
    let mut cases = loaded(vec![bad]);
    cases.push(LoadedCase::new(
        "other.yaml".into(),
        test_case("other", vec![echo(json!(1), Vec::new())]),
    ));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&seen);
    let mut bus = EventBus::new();
    bus.subscribe(move |event| {
        recorder
            .lock()
            .expect("the recording mutex is poisoned")
            .push(format!("{event:?}"));
    });

    let outcome = run(
        &cases,
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::InvalidCase);
    let RunOutcome::Rejected { errors } = outcome else {
        panic!("the run must be rejected");
    };
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].message.contains("value"),
        "got: {}",
        errors[0].message
    );
    assert!(
        seen.lock()
            .expect("the recording mutex is poisoned")
            .is_empty(),
        "no event may be emitted when the run is rejected"
    );
}

#[test]
fn listeners_see_every_event_in_run_order() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&seen);
    let mut bus = EventBus::new();
    bus.subscribe(move |event| {
        let label = match event {
            Event::RunStarted { .. } => "run started".to_string(),
            Event::CaseStarted { .. } => "case started".to_string(),
            Event::StepStarted { name, .. } => format!("step started {name}"),
            Event::StepFinished { name, .. } => format!("step finished {name}"),
            Event::CaseFinished { .. } => "case finished".to_string(),
            Event::RunFinished { .. } => "run finished".to_string(),
        };
        recorder
            .lock()
            .expect("the recording mutex is poisoned")
            .push(label);
    });

    let outcome = run(
        &loaded(vec![echo(json!(1), Vec::new()), echo(json!(2), Vec::new())]),
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert!(outcome.is_ok());
    assert_eq!(
        *seen.lock().expect("the recording mutex is poisoned"),
        vec![
            "run started",
            "case started",
            "step started test.echo",
            "step finished test.echo",
            "step started test.echo",
            "step finished test.echo",
            "case finished",
            "run finished",
        ]
    );
}

#[test]
fn saved_values_feed_later_steps_and_failures_are_reported() {
    let bus = EventBus::new();
    let mut first = echo(json!({"token": "abc"}), Vec::new());
    first.save = vec![SavedValue {
        name: "token".to_string(),
        path: "$.token".to_string(),
    }];
    let second = Step {
        action: "test.echo".to_string(),
        args: json!({ "value": "${token}" }),
        expect: vec![crate::core::case::Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("abc")),
        }],
        optional: false,
        retry: None,
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    };

    let outcome = run(
        &loaded(vec![first, second]),
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert!(outcome.is_ok(), "{outcome:?}");
}

/// Counts how often the runner asks one kind of session for evidence.
static EVIDENCE_CALLS: AtomicUsize = AtomicUsize::new(0);

struct CountingSession;

impl Session for CountingSession {
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        EVIDENCE_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(vec![
            Evidence::text("notes.txt", "the session was asked").expect("the name is valid"),
        ])
    }
}

/// A second counter, because Rust runs tests in one module concurrently.
static RECORD_EVIDENCE_CALLS: AtomicUsize = AtomicUsize::new(0);

struct RecordCountingSession;

impl Session for RecordCountingSession {
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        RECORD_EVIDENCE_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(vec![
            Evidence::text("notes.txt", "the session was asked").expect("the name is valid"),
        ])
    }
}

#[test]
fn session_evidence_is_collected_only_for_a_failed_case_with_bundles() {
    let dir = std::env::temp_dir().join(format!("da-runner-evidence-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
    let source = dir.join("case.yaml");
    std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

    let mut registry = registry();
    registry
        .register(StepDefinition {
            name: "test.session",
            description: "Opens a session that counts its evidence requests.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, sessions| {
                sessions
                    .get_or_create("test.session", || Ok(CountingSession))
                    .map_err(StepError::Environment)?;
                Ok(json!({"opened": true}))
            },
        })
        .expect("the session step must register");

    let session_step = |expect| Step {
        action: "test.session".to_string(),
        args: json!({}),
        expect,
        optional: false,
        retry: None,
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    };
    let failing_expectation = || {
        vec![crate::core::case::Expectation {
            path: "$.opened".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(false)),
        }]
    };

    let mut cases = loaded(vec![session_step(Vec::new())]);
    cases[0].path = source.clone();
    EVIDENCE_CALLS.store(0, Ordering::SeqCst);
    let mut bundles = FailureBundles::new(dir.join("passing-failures"));
    let outcome = run(
        &cases,
        &registry,
        &EventBus::new(),
        Some(&mut bundles),
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        EVIDENCE_CALLS.load(Ordering::SeqCst),
        0,
        "a passing case must not ask for evidence, even when bundles are enabled"
    );

    let mut failing = loaded(vec![session_step(failing_expectation())]);
    failing[0].path = source.clone();
    EVIDENCE_CALLS.store(0, Ordering::SeqCst);
    let outcome = run(
        &failing,
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(
        outcome.exit_code(),
        crate::exit::ExitCode::TestFailure,
        "{outcome:?}"
    );
    assert_eq!(
        EVIDENCE_CALLS.load(Ordering::SeqCst),
        0,
        "`--no-bundle` must not ask for evidence"
    );

    EVIDENCE_CALLS.store(0, Ordering::SeqCst);
    let mut bundles = FailureBundles::new(dir.join("failures"));
    let outcome = run(
        &failing,
        &registry,
        &EventBus::new(),
        Some(&mut bundles),
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    assert_eq!(
        EVIDENCE_CALLS.load(Ordering::SeqCst),
        1,
        "a failing case with bundles must ask once"
    );
    let bundle = report.cases[0]
        .bundle
        .as_ref()
        .expect("the failed case must get a bundle");
    assert_eq!(
        std::fs::read_to_string(bundle.join("test.session/notes.txt"))
            .expect("the evidence must be written"),
        "the session was asked"
    );
    assert!(report.bundle_errors.is_empty(), "{report:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recording_collects_evidence_for_a_passing_case_and_an_ordinary_run_does_not() {
    let dir = std::env::temp_dir().join(format!("da-runner-record-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
    let source = dir.join("case.yaml");
    std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

    let mut registry = registry();
    registry
        .register(StepDefinition {
            name: "test.session",
            description: "Opens a session that counts its evidence requests.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_, sessions| {
                sessions
                    .get_or_create("test.session", || Ok(RecordCountingSession))
                    .map_err(StepError::Environment)?;
                Ok(json!({"opened": true}))
            },
        })
        .expect("the session step must register");

    let mut cases = loaded(vec![Step {
        action: "test.session".to_string(),
        args: json!({}),
        optional: false,
        retry: None,
        expect: Vec::new(),
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    }]);
    cases[0].path = source;

    RECORD_EVIDENCE_CALLS.store(0, Ordering::SeqCst);
    let mut record = FailureBundles::record(dir.join("record"));
    let outcome = run_with_record(
        &cases,
        &registry,
        &EventBus::new(),
        None,
        Some(&mut record),
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        RECORD_EVIDENCE_CALLS.load(Ordering::SeqCst),
        1,
        "a recorded passing case must ask for evidence once"
    );

    let recorded: Vec<_> = std::fs::read_dir(dir.join("record"))
        .expect("the record directory must exist")
        .map(|entry| entry.expect("the entry must be readable").path())
        .collect();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    let meta: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(recorded[0].join("meta.json"))
            .expect("the recorded meta must be readable"),
    )
    .expect("the recorded meta must be JSON");
    assert_eq!(meta["status"], json!("passed"));
    assert_eq!(
        std::fs::read_to_string(recorded[0].join("test.session/notes.txt"))
            .expect("the recorded evidence must be readable"),
        "the session was asked"
    );

    RECORD_EVIDENCE_CALLS.store(0, Ordering::SeqCst);
    let outcome = run(
        &cases,
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        RECORD_EVIDENCE_CALLS.load(Ordering::SeqCst),
        0,
        "an ordinary passing run must not collect evidence"
    );
    assert!(
        !dir.join("record/test.session").exists(),
        "the ordinary run must not write into the record"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_and_failure_bundle_are_written_independently() {
    let dir = std::env::temp_dir().join(format!("da-runner-record-both-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
    let source = dir.join("case.yaml");
    std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

    let mut failing = echo(json!("wrong"), Vec::new());
    failing.expect = vec![crate::core::case::Expectation {
        path: "$".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!("right")),
    }];
    let mut cases = loaded(vec![failing]);
    cases[0].path = source;

    let mut bundles = FailureBundles::new(dir.join("failures"));
    let mut record = FailureBundles::record(dir.join("record"));
    let outcome = run_with_record(
        &cases,
        &registry(),
        &EventBus::new(),
        Some(&mut bundles),
        Some(&mut record),
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    let bundle = report.cases[0]
        .bundle
        .as_ref()
        .expect("the failing case must keep its failure bundle");
    assert!(bundle.starts_with(dir.join("failures")), "{bundle:?}");
    assert!(bundle.join("meta.json").is_file());
    let recorded: Vec<_> = std::fs::read_dir(dir.join("record"))
        .expect("the record directory must exist")
        .map(|entry| entry.expect("the entry must be readable").path())
        .collect();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert!(recorded[0].join("meta.json").is_file());
    assert!(report.bundle_errors.is_empty(), "{report:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_the_failing_case_gets_a_bundle() {
    let dir = std::env::temp_dir().join(format!("da-runner-bundle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the fixture directory must be created");
    let source = dir.join("failing.yaml");
    std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");

    let mut failing = echo(json!("wrong"), Vec::new());
    failing.expect = vec![crate::core::case::Expectation {
        path: "$".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!("right")),
    }];
    let mut cases = loaded(vec![failing]);
    cases[0].path = source;
    cases.push(LoadedCase::new(
        "other.yaml".into(),
        test_case("other", vec![echo(json!(1), Vec::new())]),
    ));

    let mut bundles = FailureBundles::new(dir.join("failures"));
    let bus = EventBus::new();
    let outcome = run(
        &cases,
        &registry(),
        &bus,
        Some(&mut bundles),
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    let bundle = report.cases[0]
        .bundle
        .as_ref()
        .expect("the failed case must get a bundle");
    assert!(bundle.join("meta.json").is_file(), "{bundle:?}");
    assert!(report.cases[1].bundle.is_none());
    assert!(report.bundle_errors.is_empty(), "{report:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filters_select_which_cases_run_and_count_the_rest() {
    let mut cases = loaded(vec![echo(json!(1), Vec::new())]);
    cases[0].case.project = Some("shop".to_string());
    cases[0].case.layer = Some("api".to_string());
    cases[0].case.tags = vec!["smoke".to_string()];
    let mut excluded = LoadedCase::new(
        "other.yaml".into(),
        test_case("other", vec![echo(json!(2), Vec::new())]),
    );
    excluded.case.layer = Some("cli".to_string());
    cases.push(excluded);
    let filters = Filters {
        project: vec!["shop".to_string()],
        layer: vec!["api".to_string()],
        tag: vec!["smoke".to_string()],
        ..Filters::default()
    };

    let outcome = run(
        &cases,
        &registry(),
        &EventBus::new(),
        None,
        &filters,
        &mut Secrets::new(),
        1,
    );

    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    assert_eq!(report.cases.len(), 1);
    assert_eq!(report.cases[0].name, "case");
    assert_eq!(report.cases[0].layer.as_deref(), Some("api"));
    assert_eq!(report.cases[0].tags, vec!["smoke".to_string()]);
    assert_eq!(report.filtered, 1);
    assert_eq!(report.summary().filtered, 1);
}

#[test]
fn filters_that_select_nothing_are_reported_with_the_available_values() {
    let mut cases = loaded(vec![echo(json!(1), Vec::new())]);
    cases[0].case.layer = Some("api".to_string());
    cases[0].case.tags = vec!["smoke".to_string()];
    let filters = Filters {
        tag: vec!["missing".to_string()],
        ..Filters::default()
    };

    let outcome = run(
        &cases,
        &registry(),
        &EventBus::new(),
        None,
        &filters,
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Usage);
    let RunOutcome::NoMatch { message } = outcome else {
        panic!("the run must report that nothing matched");
    };
    assert!(message.contains("--tag \"missing\""), "got: {message}");
    assert!(message.contains("`smoke`"), "got: {message}");
}

#[test]
fn a_filter_does_not_hide_an_invalid_case() {
    let mut cases = loaded(vec![echo(json!(1), Vec::new())]);
    cases[0].case.layer = Some("api".to_string());
    let mut broken = LoadedCase::new(
        "broken.yaml".into(),
        test_case(
            "broken",
            vec![Step {
                action: "no.such.step".to_string(),
                args: json!({}),
                expect: Vec::new(),
                optional: false,
                retry: None,
                save: Vec::new(),
                location: Location::UNKNOWN,
                args_location: Location::UNKNOWN,
                retry_location: Location::UNKNOWN,
                arg_locations: Vec::new(),
            }],
        ),
    );
    broken.case.layer = Some("cli".to_string());
    cases.push(broken);
    let filters = Filters {
        layer: vec!["api".to_string()],
        ..Filters::default()
    };

    let outcome = run(
        &cases,
        &registry(),
        &EventBus::new(),
        None,
        &filters,
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::InvalidCase);
    let RunOutcome::Rejected { errors } = outcome else {
        panic!("the invalid case must reject the run");
    };
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].file.ends_with("broken.yaml"),
        "got: {:?}",
        errors[0].file
    );
}

#[test]
fn cases_that_finish_in_another_order_are_reported_in_discovery_order() {
    // The first case waits longest, so under four jobs the last one
    // finishes first: a report collected as the cases finish would come out
    // in the opposite order.
    let mut cases = Vec::new();
    for (name, millis) in [("a", 400_u64), ("b", 200), ("c", 100), ("d", 0)] {
        cases.push(LoadedCase::new(
            format!("{name}.yaml").into(),
            test_case(name, vec![wait(millis, json!(name))]),
        ));
    }

    let finished = std::sync::Arc::new(Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&finished);
    let mut bus = EventBus::new();
    bus.subscribe(move |event| {
        if let Event::CaseFinished { case, .. } = event {
            recorder
                .lock()
                .expect("the recording mutex is poisoned")
                .push(*case);
        }
    });

    let outcome = run(
        &cases,
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        4,
    );

    assert!(outcome.is_ok(), "{outcome:?}");
    assert_ne!(
        *finished.lock().expect("the recording mutex is poisoned"),
        vec![0, 1, 2, 3],
        "the cases must finish out of order, or this test proves nothing"
    );
    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    let names: Vec<&str> = report.cases.iter().map(|case| case.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["a", "b", "c", "d"],
        "the report must follow the discovery order, not the completion order"
    );
}

#[test]
fn a_job_count_outside_the_range_still_runs_every_case_once() {
    let cases: Vec<LoadedCase> = ["a", "b", "c"]
        .into_iter()
        .map(|name| {
            LoadedCase::new(
                format!("{name}.yaml").into(),
                test_case(name, vec![echo(json!(1), Vec::new())]),
            )
        })
        .collect();

    for jobs in [usize::MAX, 4, 1, 0] {
        let outcome = run(
            &cases,
            &registry(),
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            jobs,
        );
        let RunOutcome::Completed(report) = outcome else {
            panic!("the run must complete with {jobs} jobs");
        };
        assert_eq!(report.cases.len(), 3, "with {jobs} jobs");
        for case in &report.cases {
            assert_eq!(case.steps.len(), 1, "with {jobs} jobs: {case:?}");
        }
        for name in ["a", "b", "c"] {
            let count = report.cases.iter().filter(|case| case.name == name).count();
            assert_eq!(count, 1, "`{name}` must run exactly once with {jobs} jobs");
        }
    }
}

#[test]
fn one_case_keeps_its_events_in_order_when_cases_run_at_the_same_time() {
    let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&seen);
    let mut bus = EventBus::new();
    bus.subscribe(move |event| {
        if let Event::StepStarted { case, step, .. } | Event::StepFinished { case, step, .. } =
            event
        {
            recorder
                .lock()
                .expect("the recording mutex is poisoned")
                .push((*case, *step));
        }
    });
    let cases: Vec<LoadedCase> = (0..3)
        .map(|index| {
            LoadedCase::new(
                format!("case-{index}.yaml").into(),
                test_case(
                    &format!("case {index}"),
                    vec![wait(20, json!(1)), wait(10, json!(2))],
                ),
            )
        })
        .collect();

    let outcome = run(
        &cases,
        &registry(),
        &bus,
        None,
        &Filters::default(),
        &mut Secrets::new(),
        3,
    );

    assert!(outcome.is_ok(), "{outcome:?}");
    let seen = seen.lock().expect("the recording mutex is poisoned");
    for case in 0..3 {
        let steps: Vec<usize> = seen
            .iter()
            .filter(|(recorded, _)| *recorded == case)
            .map(|(_, step)| *step)
            .collect();
        assert_eq!(
            steps,
            vec![0, 0, 1, 1],
            "case {case} must see its own steps in order, whatever the other cases do"
        );
    }
}

#[test]
fn every_failing_case_of_a_parallel_run_gets_its_own_complete_bundle() {
    let dir =
        std::env::temp_dir().join(format!("da-runner-parallel-bundles-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the fixture directory must be created");

    let mut cases = Vec::new();
    for index in 0..3 {
        let source = dir.join(format!("case-{index}.yaml"));
        std::fs::write(&source, "name: case\nsteps: []\n").expect("the case file must be written");
        let mut failing = echo(json!("wrong"), Vec::new());
        failing.expect = vec![crate::core::case::Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("right")),
        }];
        cases.push(LoadedCase::new(
            source,
            test_case(&format!("case {index}"), vec![failing]),
        ));
    }

    let mut bundles = FailureBundles::new(dir.join("failures"));
    let outcome = run(
        &cases,
        &registry(),
        &EventBus::new(),
        Some(&mut bundles),
        &Filters::default(),
        &mut Secrets::new(),
        3,
    );

    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    assert!(report.bundle_errors.is_empty(), "{report:?}");
    let mut directories = std::collections::BTreeSet::new();
    for case in &report.cases {
        let bundle = case
            .bundle
            .as_ref()
            .expect("every failing case must get a bundle");
        assert!(bundle.join("meta.json").is_file(), "{bundle:?}");
        assert!(bundle.join("report.json").is_file(), "{bundle:?}");
        directories.insert(
            bundle
                .file_name()
                .expect("a bundle directory has a name")
                .to_string_lossy()
                .into_owned(),
        );
    }
    assert_eq!(
        directories,
        ["0-case-0", "1-case-1", "2-case-2"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn run_one_case(case: Case) -> RunOutcome {
    let registry = registry();
    run(
        &[LoadedCase::new("case.yaml".into(), case)],
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    )
}

#[test]
fn observations_are_merged_into_the_result_before_the_assertions() {
    let mut case = test_case(
        "observed",
        vec![echo(
            json!(1),
            vec![crate::core::case::Expectation {
                path: "$.observed.app_log.note".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!("hello")),
            }],
        )],
    );
    case.observe = vec![observation(
        "app_log",
        "test.watch",
        json!({"note": "hello"}),
    )];

    let outcome = run_one_case(case);

    assert!(outcome.is_ok(), "{outcome:?}");
    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    let result = report.cases[0].steps[0]
        .result
        .as_ref()
        .expect("a passed step keeps its result");
    assert_eq!(result["value"], json!(1), "the step result must be kept");
    assert_eq!(
        result["observed"]["app_log"]["note"],
        json!("hello"),
        "the observation must be merged under `observed`"
    );
}

#[test]
fn a_result_that_is_not_an_object_keeps_the_observation_under_value() {
    let mut case = test_case(
        "scalar",
        vec![Step {
            action: "test.scalar".to_string(),
            args: json!({}),
            expect: vec![
                crate::core::case::Expectation {
                    path: "$.value".to_string(),
                    matcher: crate::core::case::Matcher::Equals(json!(5)),
                },
                crate::core::case::Expectation {
                    path: "$.observed.app_log.note".to_string(),
                    matcher: crate::core::case::Matcher::Equals(json!("hello")),
                },
            ],
            optional: false,
            retry: None,
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        }],
    );
    case.observe = vec![observation(
        "app_log",
        "test.watch",
        json!({"note": "hello"}),
    )];

    let outcome = run_one_case(case);

    assert!(outcome.is_ok(), "{outcome:?}");
}

#[test]
fn an_observer_that_cannot_collect_makes_the_step_an_environment_error() {
    let mut case = test_case("broken", vec![echo(json!(1), Vec::new())]);
    case.observe = vec![observation("app_log", "test.broken", json!({}))];

    let outcome = run_one_case(case);

    assert_eq!(
        outcome.exit_code(),
        crate::exit::ExitCode::Environment,
        "{outcome:?}"
    );
    let RunOutcome::Completed(report) = outcome else {
        panic!("the run must complete");
    };
    let problem = report.cases[0].steps[0]
        .error
        .as_ref()
        .expect("the step must carry the observer's problem");
    assert_eq!(problem.kind, ProblemKind::Environment);
    assert!(problem.message.contains("app_log"), "{problem:?}");
    assert!(problem.message.contains("test.broken"), "{problem:?}");
    assert!(problem.message.contains("app.log"), "{problem:?}");
}

#[test]
fn an_unknown_observation_rejects_the_run_before_any_step_runs() {
    let mut case = test_case("unknown", vec![echo(json!(1), Vec::new())]);
    case.observe = vec![observation("app_log", "test.missing", json!({}))];

    let outcome = run_one_case(case);

    assert_eq!(
        outcome.exit_code(),
        crate::exit::ExitCode::InvalidCase,
        "{outcome:?}"
    );
    let RunOutcome::Rejected { errors } = outcome else {
        panic!("the run must be rejected");
    };
    assert!(
        errors[0].message.contains("test.missing"),
        "{:?}",
        errors[0]
    );
    assert!(
        errors[0]
            .message
            .contains("registered observers: `test.broken`, `test.watch`"),
        "the message must list the registered observers, got: {:?}",
        errors[0]
    );
}

#[test]
fn observation_arguments_that_do_not_validate_reject_the_run() {
    let mut case = test_case("arguments", vec![echo(json!(1), Vec::new())]);
    case.observe = vec![observation("app_log", "test.watch", json!({}))];

    let outcome = run_one_case(case);

    assert_eq!(
        outcome.exit_code(),
        crate::exit::ExitCode::InvalidCase,
        "{outcome:?}"
    );
    let RunOutcome::Rejected { errors } = outcome else {
        panic!("the run must be rejected");
    };
    assert!(errors[0].message.contains("app_log"), "{:?}", errors[0]);
    assert!(errors[0].message.contains("note"), "{:?}", errors[0]);
}

#[test]
fn retry_rejects_steps_whose_check_retry_refuses_in_preflight() {
    let mut step = echo(json!("hi"), Vec::new());
    step.retry = Some(crate::core::case::RetryPolicy {
        until: vec![Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!("hi")),
        }],
        timeout_ms: 500,
        interval_ms: 20,
    });
    let outcome = run(
        &loaded(vec![step]),
        &registry(),
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::InvalidCase);
    let RunOutcome::Rejected { errors } = outcome else {
        panic!("check_retry failure must reject before running");
    };
    assert!(errors[0].message.contains("test.echo"), "{:?}", errors[0]);
    assert!(
        errors[0].message.contains("cannot use `retry`"),
        "{:?}",
        errors[0]
    );
}

#[test]
fn retry_retries_execution_and_timeout_errors_then_passes_and_isolates_observations() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    static OBSERVER_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct AttemptObserver(usize);

    impl Observer for AttemptObserver {
        fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
            self.0 = OBSERVER_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(())
        }

        fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
            Ok(json!({ "attempt": self.0 }))
        }
    }

    let mut reg = registry();
    reg.register(StepDefinition {
        name: "test.flaky",
        description: "Fails execution, then timeout, then returns ready.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::allow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |_, _| {
            let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            match n {
                1 => Err(StepError::Execution("not ready yet".to_string())),
                2 => Err(StepError::Timeout("timed out once".to_string())),
                3 => Ok(json!({ "ready": false, "attempt": n })),
                _ => Ok(json!({ "ready": true, "attempt": n })),
            }
        },
    })
    .expect("flaky step must register");
    reg.register_observer(crate::core::observer::ObserverDefinition {
        name: "test.attempt",
        description: "Records attempt number.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        create: |_| Ok(Box::new(AttemptObserver(0))),
    })
    .expect("attempt observer must register");

    ATTEMPTS.store(0, Ordering::SeqCst);
    OBSERVER_CALLS.store(0, Ordering::SeqCst);

    let mut step = failing("test.flaky");
    step.retry = Some(crate::core::case::RetryPolicy {
        until: vec![
            Expectation {
                path: "$.ready".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(true)),
            },
            Expectation {
                path: "$.observed.snap.attempt".to_string(),
                matcher: crate::core::case::Matcher::Equals(json!(4)),
            },
        ],
        timeout_ms: 2000,
        interval_ms: 10,
    });
    step.expect = vec![Expectation {
        path: "$.attempt".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!(4)),
    }];
    step.save = vec![SavedValue {
        name: "attempts".to_string(),
        path: "$.attempt".to_string(),
    }];

    let mut case = test_case("retry", vec![step, echo(json!("${attempts}"), Vec::new())]);
    case.observe = vec![observation("snap", "test.attempt", json!({}))];

    let outcome = run(
        &[LoadedCase::new("retry.yaml".into(), case)],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert!(outcome.is_ok(), "{outcome:?}");
    let report = one_case(outcome);
    assert_eq!(report.steps[0].assertions.len(), 3);
    assert!(report.steps[0].assertions.iter().all(|a| a.passed));
    let result = report.steps[0]
        .result
        .as_ref()
        .expect("step result must be recorded");
    assert_eq!(result["observed"]["snap"]["attempt"], json!(4));
    assert_eq!(
        report.steps[1].result.as_ref().map(|v| &v["value"]),
        Some(&json!("4"))
    );
}

#[test]
fn retry_aborts_immediately_on_invalid_arguments_and_environment_errors() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);

    let mut reg = registry();
    for (name, fail_env) in [("test.retry_env", true), ("test.retry_invalid", false)] {
        let step_def = if fail_env {
            StepDefinition {
                name,
                description: "Fails environment.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::allow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| {
                    CALLS.fetch_add(1, Ordering::SeqCst);
                    Err(StepError::Environment("down".to_string()))
                },
            }
        } else {
            StepDefinition {
                name,
                description: "Fails invalid arguments.",
                args_schema: json!({"type": "object"}),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::allow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| {
                    CALLS.fetch_add(1, Ordering::SeqCst);
                    Err(StepError::InvalidArguments("bad arg".to_string()))
                },
            }
        };
        reg.register(step_def).expect("test step must register");
    }

    for (action, expected_exit) in [
        ("test.retry_env", crate::exit::ExitCode::Environment),
        ("test.retry_invalid", crate::exit::ExitCode::InvalidCase),
    ] {
        CALLS.store(0, Ordering::SeqCst);
        let mut step = failing(action);
        step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$".to_string(),
                matcher: crate::core::case::Matcher::Exists(true),
            }],
            timeout_ms: 2000,
            interval_ms: 10,
        });

        let outcome = run(
            &loaded(vec![step]),
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        assert_eq!(outcome.exit_code(), expected_exit, "{action}");
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            1,
            "{action} must stop after the first fatal error"
        );
    }
}

/// A session-backed event buffer modeling observers that only drain in `collect`.
struct BufferedEvents(Vec<String>);

impl Session for BufferedEvents {
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }
}

struct DrainingObserver;

impl Observer for DrainingObserver {
    fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
        // Deliberately leaves any uncollected entries untouched, matching
        // observers whose `collect` drains the step's completed events.
        Ok(())
    }

    fn collect(&mut self, sessions: &mut Sessions) -> Result<Value, ObserverError> {
        let events = match sessions
            .get::<BufferedEvents>("test.buffered")
            .map_err(ObserverError::Environment)?
        {
            Some(buffer) => std::mem::take(&mut buffer.0),
            None => Vec::new(),
        };
        Ok(json!({ "events": events }))
    }
}

#[test]
fn retry_discards_stateful_observer_state_from_failed_execution_and_timeout_attempts() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

    let mut reg = registry();
    reg.register(StepDefinition {
        name: "test.buffered_flaky",
        description: "Records buffered events across execution, timeout, and ready attempts.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::allow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |_, sessions| {
            let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            let buffer = sessions
                .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                .map_err(StepError::Environment)?;
            match n {
                1 => {
                    buffer.0.push("attempt-1-exec".to_string());
                    Err(StepError::Execution("not ready yet".to_string()))
                }
                2 => {
                    buffer.0.push("attempt-2-timeout".to_string());
                    Err(StepError::Timeout("timed out once".to_string()))
                }
                3 => {
                    buffer.0.push("attempt-3-ok".to_string());
                    Ok(json!({ "ready": true, "attempt": n }))
                }
                _ => panic!("unexpected extra attempt {n}"),
            }
        },
    })
    .expect("buffered flaky step must register");
    reg.register_observer(crate::core::observer::ObserverDefinition {
        name: "test.draining",
        description: "Drains buffered events on collect.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        create: |_| Ok(Box::new(DrainingObserver)),
    })
    .expect("draining observer must register");

    ATTEMPTS.store(0, Ordering::SeqCst);

    let mut step = failing("test.buffered_flaky");
    step.retry = Some(crate::core::case::RetryPolicy {
        until: vec![Expectation {
            path: "$.ready".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(true)),
        }],
        timeout_ms: 2000,
        interval_ms: 10,
    });
    step.expect = vec![Expectation {
        path: "$.observed.buf.events".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!(["attempt-3-ok"])),
    }];

    let mut case = test_case("retry-drains-observer", vec![step]);
    case.observe = vec![observation("buf", "test.draining", json!({}))];

    let outcome = run(
        &[LoadedCase::new("retry-drain.yaml".into(), case)],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 3);
    let report = one_case(outcome);
    let result = report.steps[0]
        .result
        .as_ref()
        .expect("step result must be recorded");
    assert_eq!(
        result["observed"]["buf"]["events"],
        json!(["attempt-3-ok"]),
        "failed attempt events must never leak into the final observation: {result}"
    );
}

#[test]
fn optional_skipped_step_discards_observer_state_before_next_step() {
    let mut reg = registry();
    reg.register(StepDefinition {
        name: "test.emit_and_fail",
        description: "Emits a buffered event then fails execution.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::disallow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |_, sessions| {
            let buffer = sessions
                .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                .map_err(StepError::Environment)?;
            buffer.0.push("stale-optional".to_string());
            Err(StepError::Execution("optional failure".to_string()))
        },
    })
    .expect("emit-and-fail step must register");
    reg.register(StepDefinition {
        name: "test.emit_and_ok",
        description: "Emits a buffered event then succeeds.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::disallow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |_, sessions| {
            let buffer = sessions
                .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                .map_err(StepError::Environment)?;
            buffer.0.push("second-step-ok".to_string());
            Ok(json!({ "ok": true }))
        },
    })
    .expect("emit-and-ok step must register");
    reg.register_observer(crate::core::observer::ObserverDefinition {
        name: "test.draining",
        description: "Drains buffered events on collect.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        create: |_| Ok(Box::new(DrainingObserver)),
    })
    .expect("draining observer must register");

    let mut first = failing("test.emit_and_fail");
    first.optional = true;
    let mut second = failing("test.emit_and_ok");
    second.expect = vec![Expectation {
        path: "$.observed.buf.events".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!(["second-step-ok"])),
    }];

    let mut case = test_case("optional-drains-observer", vec![first, second]);
    case.observe = vec![observation("buf", "test.draining", json!({}))];

    let outcome = run(
        &[LoadedCase::new("optional-drain.yaml".into(), case)],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert!(outcome.is_ok(), "{outcome:?}");
    let report = one_case(outcome);
    assert_eq!(report.steps[0].status, StepStatus::Skipped);
    let result = report.steps[1]
        .result
        .as_ref()
        .expect("second step result must be recorded");
    assert_eq!(
        result["observed"]["buf"]["events"],
        json!(["second-step-ok"])
    );
}

#[test]
fn retry_aborts_immediately_if_observer_collect_fails_after_retryable_step_error() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

    let mut reg = registry();
    reg.register(StepDefinition {
        name: "test.retry_exec",
        description: "Fails execution.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::allow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |_, _| {
            ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            Err(StepError::Execution("not ready".to_string()))
        },
    })
    .expect("test step must register");

    ATTEMPTS.store(0, Ordering::SeqCst);
    let mut step = failing("test.retry_exec");
    step.retry = Some(crate::core::case::RetryPolicy {
        until: vec![Expectation {
            path: "$".to_string(),
            matcher: crate::core::case::Matcher::Exists(true),
        }],
        timeout_ms: 2000,
        interval_ms: 10,
    });
    let mut case = test_case("broken-collect-aborts-retry", vec![step]);
    case.observe = vec![observation("app_log", "test.broken", json!({}))];

    let outcome = run(
        &[LoadedCase::new("broken-retry.yaml".into(), case)],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Environment);
    assert_eq!(
        ATTEMPTS.load(Ordering::SeqCst),
        1,
        "observer environment failure must stop retry after attempt 1"
    );
}

#[test]
fn retry_stops_without_starting_new_attempt_when_interval_exceeds_remaining_budget() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    static OBSERVER_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct AttemptObserver(usize);

    impl Observer for AttemptObserver {
        fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
            self.0 = OBSERVER_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(())
        }

        fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
            Ok(json!({ "attempt": self.0 }))
        }
    }

    let mut reg = registry();
    reg.register(StepDefinition {
        name: "test.count_until",
        description: "Fails until on attempt 1 and succeeds on attempt 2.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::allow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |_, _| {
            let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(json!({ "ready": n >= 2, "attempt": n }))
        },
    })
    .expect("count_until step must register");
    reg.register(StepDefinition {
        name: "test.count_error",
        description: "Emits buffered event and fails with Execution/Timeout.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::allow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |args, sessions| {
            let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            let buffer = sessions
                .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                .map_err(StepError::Environment)?;
            buffer.0.push(format!("failed-attempt-{n}"));
            if args.get("timeout").and_then(Value::as_bool) == Some(true) {
                Err(StepError::Timeout(format!("timed out on attempt {n}")))
            } else {
                Err(StepError::Execution(format!("exec error on attempt {n}")))
            }
        },
    })
    .expect("count_error step must register");
    reg.register(StepDefinition {
        name: "test.emit_and_ok",
        description: "Emits a buffered event then succeeds.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::disallow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |_, sessions| {
            let buffer = sessions
                .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                .map_err(StepError::Environment)?;
            buffer.0.push("second-step-ok".to_string());
            Ok(json!({ "ok": true }))
        },
    })
    .expect("emit_and_ok step must register");
    reg.register_observer(crate::core::observer::ObserverDefinition {
        name: "test.attempt",
        description: "Records attempt number.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        create: |_| Ok(Box::new(AttemptObserver(0))),
    })
    .expect("attempt observer must register");
    reg.register_observer(crate::core::observer::ObserverDefinition {
        name: "test.draining",
        description: "Drains buffered events on collect.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        create: |_| Ok(Box::new(DrainingObserver)),
    })
    .expect("draining observer must register");

    // 1. Failed `until`: keeps attempt 1's failed result and does not start attempt 2.
    ATTEMPTS.store(0, Ordering::SeqCst);
    OBSERVER_CALLS.store(0, Ordering::SeqCst);
    let mut step = failing("test.count_until");
    step.retry = Some(crate::core::case::RetryPolicy {
        until: vec![Expectation {
            path: "$.ready".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(true)),
        }],
        timeout_ms: 150,
        interval_ms: 1000,
    });
    let mut case = test_case("interval-exceeds-budget-until", vec![step]);
    case.observe = vec![observation("snap", "test.attempt", json!({}))];

    let outcome = run(
        &[LoadedCase::new("until-over.yaml".into(), case)],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
    assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
    let report = one_case(outcome);
    assert_eq!(report.steps[0].status, StepStatus::Failed);
    assert_eq!(
        report.steps[0].result.as_ref().map(|v| &v["attempt"]),
        Some(&json!(1))
    );
    assert_eq!(
        report.steps[0]
            .result
            .as_ref()
            .map(|v| &v["observed"]["snap"]["attempt"]),
        Some(&json!(1))
    );

    // 2. Non-optional Execution and Timeout errors: keeps the last error and stops at 1 attempt.
    for (is_timeout, expected_exit, expected_kind, expected_msg) in [
        (
            false,
            crate::exit::ExitCode::TestFailure,
            ProblemKind::Execution,
            "exec error on attempt 1",
        ),
        (
            true,
            crate::exit::ExitCode::Timeout,
            ProblemKind::Timeout,
            "timed out on attempt 1",
        ),
    ] {
        ATTEMPTS.store(0, Ordering::SeqCst);
        let mut err_step = failing("test.count_error");
        err_step.args = json!({ "timeout": is_timeout });
        err_step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$".to_string(),
                matcher: crate::core::case::Matcher::Exists(true),
            }],
            timeout_ms: 150,
            interval_ms: 1000,
        });
        let mut case = test_case("interval-exceeds-budget-non-optional-error", vec![err_step]);
        case.observe = vec![observation("buf", "test.draining", json!({}))];

        let outcome = run(
            &[LoadedCase::new("err-over-non-opt.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert_eq!(outcome.exit_code(), expected_exit);
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
        let report = one_case(outcome);
        assert_eq!(report.steps[0].status, StepStatus::Error);
        let error = report.steps[0].error.as_ref().expect("last error kept");
        assert_eq!(error.kind, expected_kind);
        assert_eq!(error.message, expected_msg);
    }

    // 3. Optional Execution and Timeout errors: keeps last error, skips step, drains observer.
    for is_timeout in [false, true] {
        ATTEMPTS.store(0, Ordering::SeqCst);
        let mut err_step = failing("test.count_error");
        err_step.args = json!({ "timeout": is_timeout });
        err_step.optional = true;
        err_step.retry = Some(crate::core::case::RetryPolicy {
            until: vec![Expectation {
                path: "$".to_string(),
                matcher: crate::core::case::Matcher::Exists(true),
            }],
            timeout_ms: 150,
            interval_ms: 1000,
        });
        let mut next = failing("test.emit_and_ok");
        next.expect = vec![Expectation {
            path: "$.observed.buf.events".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(["second-step-ok"])),
        }];
        let mut case = test_case("interval-exceeds-budget-error", vec![err_step, next]);
        case.observe = vec![observation("buf", "test.draining", json!({}))];

        let outcome = run(
            &[LoadedCase::new("err-over.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
        let report = one_case(outcome);
        assert_eq!(report.steps[0].status, StepStatus::Skipped);
        let expected_kind = if is_timeout {
            ProblemKind::Timeout
        } else {
            ProblemKind::Execution
        };
        assert_eq!(
            report.steps[0].error.as_ref().map(|e| e.kind),
            Some(expected_kind)
        );
        assert_eq!(
            report.steps[1]
                .result
                .as_ref()
                .map(|v| &v["observed"]["buf"]["events"]),
            Some(&json!(["second-step-ok"]))
        );
    }
}

#[test]
fn retry_allows_already_in_flight_attempt_to_finish_after_deadline() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

    let mut reg = registry();
    reg.register(StepDefinition {
        name: "test.slow_once",
        description: "Sleeps longer than retry.timeout_ms and returns `ready`.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: crate::core::registry::allow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: |args, sessions| {
            let n = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            std::thread::sleep(Duration::from_millis(60));
            let buffer = sessions
                .get_or_create("test.buffered", || Ok(BufferedEvents(Vec::new())))
                .map_err(StepError::Environment)?;
            buffer.0.push(format!("in-flight-{n}"));
            let ready = args.get("ready").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!({ "ready": ready || n >= 2, "attempt": n }))
        },
    })
    .expect("slow_once step must register");
    reg.register_observer(crate::core::observer::ObserverDefinition {
        name: "test.draining",
        description: "Drains buffered events on collect.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        create: |_| Ok(Box::new(DrainingObserver)),
    })
    .expect("draining observer must register");

    // In-flight attempt started within budget passes `until` after deadline -> passes.
    ATTEMPTS.store(0, Ordering::SeqCst);
    let mut passing = failing("test.slow_once");
    passing.args = json!({ "ready": true });
    passing.retry = Some(crate::core::case::RetryPolicy {
        until: vec![Expectation {
            path: "$.ready".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(true)),
        }],
        timeout_ms: 25,
        interval_ms: 10,
    });
    passing.expect = vec![Expectation {
        path: "$.observed.buf.events".to_string(),
        matcher: crate::core::case::Matcher::Equals(json!(["in-flight-1"])),
    }];
    passing.save = vec![SavedValue {
        name: "attempt".to_string(),
        path: "$.attempt".to_string(),
    }];
    let mut pass_case = test_case(
        "in-flight-pass",
        vec![passing, echo(json!("${attempt}"), Vec::new())],
    );
    pass_case.observe = vec![observation("buf", "test.draining", json!({}))];

    let pass_outcome = run(
        &[LoadedCase::new("in-flight-pass.yaml".into(), pass_case)],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert!(pass_outcome.is_ok(), "{pass_outcome:?}");
    assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
    let pass_report = one_case(pass_outcome);
    assert_eq!(
        pass_report.steps[1].result.as_ref().map(|v| &v["value"]),
        Some(&json!("1"))
    );

    // In-flight attempt started within budget fails `until` after deadline -> fails with attempt 1.
    ATTEMPTS.store(0, Ordering::SeqCst);
    let mut failing_step = failing("test.slow_once");
    failing_step.args = json!({ "ready": false });
    failing_step.retry = Some(crate::core::case::RetryPolicy {
        until: vec![Expectation {
            path: "$.ready".to_string(),
            matcher: crate::core::case::Matcher::Equals(json!(true)),
        }],
        timeout_ms: 25,
        interval_ms: 10,
    });
    let fail_outcome = run(
        &loaded(vec![failing_step]),
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(fail_outcome.exit_code(), crate::exit::ExitCode::TestFailure);
    assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);
    let fail_report = one_case(fail_outcome);
    assert_eq!(
        fail_report.steps[0].result.as_ref().map(|v| &v["attempt"]),
        Some(&json!(1))
    );
    assert_eq!(
        fail_report.steps[0].result.as_ref().map(|v| &v["ready"]),
        Some(&json!(false))
    );
}

#[test]
fn retry_wait_stops_when_sleep_exhausts_remaining_budget() {
    let now = Instant::now();

    let mut slept = false;
    assert!(
        !wait_before_next_attempt_with(
            Some(now + Duration::from_millis(50)),
            Duration::from_millis(100),
            |_| slept = true,
        ),
        "interval >= remaining must stop without sleeping"
    );
    assert!(!slept);

    let mut slept = false;
    assert!(
        wait_before_next_attempt_with(
            Some(now + Duration::from_millis(500)),
            Duration::from_millis(20),
            |_| slept = true,
        ),
        "remaining > interval with time left after sleep must allow another attempt"
    );
    assert!(slept);

    let mut slept = false;
    let tight_deadline = Instant::now() + Duration::from_millis(40);
    assert!(
        !wait_before_next_attempt_with(Some(tight_deadline), Duration::from_millis(10), |_| {
            slept = true;
            std::thread::sleep(Duration::from_millis(60));
        },),
        "sleep exhausting the remaining budget must prevent starting a new attempt"
    );
    assert!(slept);
}

#[test]
fn run_single_step_persists_saved_vars_on_pass_only() {
    let reg = registry();
    let mut vars = BTreeMap::new();
    let mut secrets = Secrets::new();
    let mut sessions = Sessions::new();
    sessions.set_interactive(true);

    let pass_step = crate::core::case::parse_single_step(
            r#"{"use":"test.echo","with":{"value":"hello"},"expect":[{"path":"$","equals":"hello"}],"save":{"greeting":"$"}}"#,
        )
        .expect("step must parse");
    let report = run_single_step(&pass_step, &reg, &mut vars, &mut secrets, &mut sessions);
    assert_eq!(report.status, StepStatus::Passed);
    assert_eq!(vars.get("greeting").map(String::as_str), Some("hello"));

    let fail_step = crate::core::case::parse_single_step(
            r#"{"use":"test.echo","with":{"value":"bad"},"expect":[{"path":"$","equals":"good"}],"save":{"greeting":"$"}}"#,
        )
        .expect("step must parse");
    let report = run_single_step(&fail_step, &reg, &mut vars, &mut secrets, &mut sessions);
    assert_eq!(report.status, StepStatus::Failed);
    assert_eq!(
        vars.get("greeting").map(String::as_str),
        Some("hello"),
        "failed assertion must not overwrite saved variable"
    );
}

#[test]
fn run_single_step_rejects_a_retry_policy_instead_of_ignoring_it() {
    let reg = registry();
    let mut vars = BTreeMap::new();
    let mut secrets = Secrets::new();
    let mut sessions = Sessions::new();
    sessions.set_interactive(true);

    let step = crate::core::case::parse_single_step(
            r#"{"use":"test.echo","with":{"value":"hello"},"retry":{"until":[{"path":"$","equals":"hello"}],"timeout_ms":50}}"#,
        )
        .expect("step must parse");
    assert!(
        step.retry.is_some(),
        "the shared parser must keep the policy for case mode"
    );

    let report = run_single_step(&step, &reg, &mut vars, &mut secrets, &mut sessions);
    assert_eq!(report.status, StepStatus::Error);
    let error = report.error.expect("rejection must carry its message");
    assert_eq!(error.kind, ProblemKind::InvalidInput);
    assert!(
        error
            .message
            .contains("cannot use `retry` in `da session step`"),
        "the limitation must be named: {}",
        error.message
    );
    assert!(
        vars.is_empty(),
        "a rejected step must not save variables or run an attempt"
    );
}

#[test]
fn run_single_step_optional_skips_execution_and_keeps_invalid_input_error() {
    let reg = registry();
    let mut vars = BTreeMap::new();
    let mut secrets = Secrets::new();
    let mut sessions = Sessions::new();
    sessions.set_interactive(true);

    let optional_exec =
        crate::core::case::parse_single_step("test.execution: {}\noptional: true\n")
            .expect("optional execution step must parse");
    let exec_report = run_single_step(&optional_exec, &reg, &mut vars, &mut secrets, &mut sessions);
    assert_eq!(exec_report.status, StepStatus::Skipped);
    assert_eq!(
        exec_report.error.as_ref().map(|e| e.kind),
        Some(ProblemKind::Execution)
    );

    let optional_invalid =
        crate::core::case::parse_single_step("test.invalid: {}\noptional: true\n")
            .expect("optional invalid step must parse");
    let invalid_report = run_single_step(
        &optional_invalid,
        &reg,
        &mut vars,
        &mut secrets,
        &mut sessions,
    );
    assert_eq!(invalid_report.status, StepStatus::Error);
    assert_eq!(
        invalid_report.error.as_ref().map(|e| e.kind),
        Some(ProblemKind::InvalidInput)
    );
}

#[test]
fn dynamic_step_validator_timeout_and_environment_preserve_problem_kind() {
    use crate::core::registry::{DynamicStepDefinition, disallow_retry, no_lint_warnings};

    let mut reg = Registry::new();
    reg.register_dynamic(DynamicStepDefinition {
        name: "dyn.timeout".to_string(),
        description: "Timeout during validation.".to_string(),
        args_schema: json!({"type": "object"}),
        validate: std::sync::Arc::new(|_| Err(StepError::Timeout("timed out".to_string()))),
        validate_session: None,
        check_retry: std::sync::Arc::new(disallow_retry),
        lint_warnings: std::sync::Arc::new(no_lint_warnings),
        run: std::sync::Arc::new(|_, _| Ok(json!({}))),
    })
    .expect("register dyn.timeout");
    reg.register_dynamic(DynamicStepDefinition {
        name: "dyn.env".to_string(),
        description: "Environment error during validation.".to_string(),
        args_schema: json!({"type": "object"}),
        validate: std::sync::Arc::new(|_| Err(StepError::Environment("broken pipe".to_string()))),
        validate_session: None,
        check_retry: std::sync::Arc::new(disallow_retry),
        lint_warnings: std::sync::Arc::new(no_lint_warnings),
        run: std::sync::Arc::new(|_, _| Ok(json!({}))),
    })
    .expect("register dyn.env");

    let timeout_step =
        crate::core::case::parse_single_step("dyn.timeout: {}\n").expect("parse dyn.timeout");
    let env_step = crate::core::case::parse_single_step("dyn.env: {}\n").expect("parse dyn.env");

    let timeout_outcome = run(
        &[LoadedCase::new(
            "timeout.yaml".into(),
            test_case("timeout", vec![timeout_step.clone()]),
        )],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(timeout_outcome.exit_code(), crate::exit::ExitCode::Timeout);

    let env_outcome = run(
        &[LoadedCase::new(
            "env.yaml".into(),
            test_case("env", vec![env_step.clone()]),
        )],
        &reg,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(env_outcome.exit_code(), crate::exit::ExitCode::Environment);

    let mut vars = BTreeMap::new();
    let mut secrets = Secrets::new();
    let mut sessions = Sessions::new();
    sessions.set_interactive(true);

    let single_timeout =
        run_single_step(&timeout_step, &reg, &mut vars, &mut secrets, &mut sessions);
    assert_eq!(
        single_timeout.error.as_ref().map(|e| e.kind),
        Some(ProblemKind::Timeout)
    );
    let single_env = run_single_step(&env_step, &reg, &mut vars, &mut secrets, &mut sessions);
    assert_eq!(
        single_env.error.as_ref().map(|e| e.kind),
        Some(ProblemKind::Environment)
    );
}

#[test]
fn finally_steps_run_in_order_and_can_chain_saved_variables() {
    let mut main_create = echo(json!("created-id"), Vec::new());
    main_create.save = vec![SavedValue {
        name: "created".to_string(),
        path: "$".to_string(),
    }];
    let mut fin_one = echo(json!("fin-${created}"), Vec::new());
    fin_one.save = vec![SavedValue {
        name: "fin_val".to_string(),
        path: "$".to_string(),
    }];
    let fin_two = echo(json!("after-${fin_val}"), Vec::new());

    let mut case = test_case("finally-vars", vec![main_create]);
    case.finally = vec![fin_one, fin_two];

    let outcome = run(
        &[LoadedCase::new("finally-vars.yaml".into(), case)],
        &registry(),
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    let report = one_case(outcome);
    assert_eq!(report.finally.len(), 2);
    assert_eq!(
        report.finally[1].result,
        Some(json!("after-fin-created-id"))
    );
}

#[test]
fn finally_unwritten_save_variable_errors_unless_optional_and_never_skips_later_finally() {
    let mut main_fail = failing("test.execution");
    main_fail.save = vec![SavedValue {
        name: "resource_id".to_string(),
        path: "$.id".to_string(),
    }];

    let non_optional_cleanup = echo(json!("${resource_id}"), Vec::new());
    let mut optional_cleanup = echo(json!("${resource_id}"), Vec::new());
    optional_cleanup.optional = true;
    let final_cleanup = echo(json!("always"), Vec::new());

    let mut case = test_case("finally-unwritten-save", vec![main_fail]);
    case.finally = vec![non_optional_cleanup, optional_cleanup, final_cleanup];

    let loaded_case = vec![LoadedCase::new("finally-unwritten.yaml".into(), case)];
    assert!(
        preflight(&loaded_case, &registry(), &mut Secrets::new()).is_empty(),
        "preflight must allow finally steps to reference main step save variables"
    );

    let outcome = run(
        &loaded_case,
        &registry(),
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
    let report = one_case(outcome);
    assert_eq!(report.status, CaseStatus::Error);
    assert_eq!(report.finally.len(), 3);
    assert_eq!(report.finally[0].status, StepStatus::Error);
    assert!(
        report.finally[0]
            .error
            .as_ref()
            .is_some_and(|e| e.kind == ProblemKind::Execution && e.message.contains("resource_id")),
        "got: {:?}",
        report.finally[0]
    );
    assert_eq!(report.finally[1].status, StepStatus::Skipped);
    assert_eq!(report.finally[2].status, StepStatus::Passed);
    assert_eq!(report.finally[2].result, Some(json!("always")));
}

#[test]
fn preflight_warnings_collect_step_warnings_without_rejecting_the_case() {
    let mut registry = registry();
    registry
        .register(StepDefinition {
            name: "test.fragile",
            description: "Valid but fragile.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: |args: &Value| {
                vec![format!(
                    "is fragile because `{}`",
                    args.get("why").and_then(Value::as_str).unwrap_or("unknown")
                )]
            },
            run: |_, _| Ok(Value::Null),
        })
        .expect("the fragile test step must register");
    let fragile = Step {
        action: "test.fragile".to_string(),
        args: json!({"why": "coordinates"}),
        expect: Vec::new(),
        optional: false,
        retry: None,
        save: Vec::new(),
        location: Location::UNKNOWN,
        args_location: Location::UNKNOWN,
        retry_location: Location::UNKNOWN,
        arg_locations: Vec::new(),
    };
    let loaded_case = loaded(vec![fragile, echo(json!("ok"), Vec::new())]);
    let mut secrets = Secrets::new();

    assert!(
        preflight(&loaded_case, &registry, &mut Secrets::new()).is_empty(),
        "a warning must never reject a case"
    );
    let warnings = preflight_warnings(&loaded_case, &registry, &mut secrets);

    assert_eq!(warnings.len(), 1, "got: {warnings:?}");
    assert_eq!(warnings[0].file, std::path::PathBuf::from("case.yaml"));
    assert!(
        warnings[0].message.contains("`test.fragile`"),
        "got: {}",
        warnings[0].message
    );
    assert!(
        warnings[0]
            .message
            .contains("is fragile because `coordinates`"),
        "got: {}",
        warnings[0].message
    );
    assert!(
        warnings[0].message.contains("line"),
        "a warning must name its location, got: {}",
        warnings[0].message
    );
    assert!(
        preflight_warnings(&loaded_case, &registry, &mut Secrets::new())
            .iter()
            .all(|warning| !warning.message.contains("test.echo")),
        "a step without a warning hook must not warn"
    );
}

#[test]
fn single_step_with_observations_collects_before_expect_and_save_and_redacts() {
    struct StubObserver(String);
    impl Observer for StubObserver {
        fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
            Ok(())
        }

        fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
            Ok(json!({ "line": self.0 }))
        }
    }

    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "test.echo",
            description: "echo input",
            args_schema: json!({"type": "object"}),
            validate: |_args| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |args, _sessions| Ok(json!({ "reply": args["msg"] })),
        })
        .expect("register test.echo");
    registry
        .register_observer(crate::core::observer::ObserverDefinition {
            name: "test.obs",
            description: "stub observer",
            args_schema: json!({"type": "object"}),
            validate: |_args| Ok(()),
            create: |args| {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ObserverError::InvalidArguments("needs text".to_string()))?;
                Ok(Box::new(StubObserver(text.to_string())))
            },
        })
        .expect("register test.obs");

    let mut vars = BTreeMap::new();
    vars.insert("saved_prior".to_string(), "should-not-leak".to_string());
    let mut secrets = Secrets::new();
    secrets.record("s3cr3t-obs");

    let step = Step {
        action: "test.echo".to_string(),
        args: json!({ "msg": "s3cr3t-obs" }),
        expect: vec![
            Expectation {
                path: "$.observed.probe.line".to_string(),
                matcher: crate::core::case::Matcher::Contains(json!("observed-ok")),
            },
            Expectation {
                path: "$.reply".to_string(),
                matcher: crate::core::case::Matcher::Contains(json!("s3cr3t-obs")),
            },
        ],
        save: vec![crate::core::case::SavedValue {
            name: "obs_line".to_string(),
            path: "$.observed.probe.line".to_string(),
        }],
        retry: None,
        optional: false,
        location: serde_saphyr::Location::UNKNOWN,
        args_location: serde_saphyr::Location::UNKNOWN,
        retry_location: serde_saphyr::Location::UNKNOWN,
        arg_locations: Vec::new(),
    };
    let observations = vec![Observation {
        name: "probe".to_string(),
        kind: "test.obs".to_string(),
        args: json!({ "text": "observed-ok s3cr3t-obs" }),
        location: serde_saphyr::Location::UNKNOWN,
        args_location: serde_saphyr::Location::UNKNOWN,
    }];

    let mut sessions = Sessions::new();
    let report = run_single_step_with_observations(
        &step,
        &observations,
        &registry,
        &mut vars,
        &mut secrets,
        &mut sessions,
    );

    assert_eq!(report.status, StepStatus::Passed);
    assert_eq!(report.args, Some(json!({ "msg": "***" })));
    assert_eq!(
        report.result,
        Some(json!({
            "reply": "***",
            "observed": {
                "probe": { "line": "observed-ok ***" }
            }
        }))
    );
    assert_eq!(
        report.saved.get("obs_line").map(String::as_str),
        Some("observed-ok ***")
    );
    assert_eq!(
        vars.get("obs_line").map(String::as_str),
        Some("observed-ok s3cr3t-obs")
    );
}

#[test]
fn cancel_token_skips_remaining_steps_runs_finally_and_closes_sessions_in_reverse() {
    use crate::core::session::Session;
    use std::sync::OnceLock;

    static EVENTS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static TOKEN: OnceLock<Mutex<Option<CancelToken>>> = OnceLock::new();
    let events = EVENTS.get_or_init(|| Mutex::new(Vec::new()));
    lock(events).clear();

    struct OrderedSession(&'static str);
    impl Session for OrderedSession {
        fn close(&mut self) -> Result<(), String> {
            lock(EVENTS.get().expect("events")).push(format!("close:{}", self.0));
            Ok(())
        }
    }

    let cancel = CancelToken::new();
    *lock(TOKEN.get_or_init(|| Mutex::new(None))) = Some(cancel.clone());

    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "test.open_and_cancel",
            description: "opens two sessions and cancels the token",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_args, sessions| {
                let _ = sessions
                    .get_or_create("first", || Ok(OrderedSession("first")))
                    .map_err(StepError::Environment)?;
                let _ = sessions
                    .get_or_create("second", || Ok(OrderedSession("second")))
                    .map_err(StepError::Environment)?;
                lock(EVENTS.get().expect("events")).push("step:first".to_string());
                if let Some(tok) = lock(TOKEN.get().expect("token")).as_ref() {
                    tok.cancel();
                }
                Ok(json!({ "ok": true }))
            },
        })
        .expect("register open_and_cancel");
    registry
        .register(StepDefinition {
            name: "test.never_runs",
            description: "must be skipped after cancellation",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_args, _sessions| {
                lock(EVENTS.get().expect("events")).push("step:never_runs".to_string());
                Ok(json!({ "ok": true }))
            },
        })
        .expect("register never_runs");
    registry
        .register(StepDefinition {
            name: "test.cleanup",
            description: "finally cleanup step",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_args, _sessions| {
                lock(EVENTS.get().expect("events")).push("finally:cleanup".to_string());
                Ok(json!({ "cleaned": true }))
            },
        })
        .expect("register cleanup");

    let case_a = load_case_text(
        "cases/a.yaml",
        "name: First\nsteps:\n  - test.open_and_cancel: {}\n  - test.never_runs: {}\nfinally:\n  - test.cleanup: {}\n",
    );
    let case_b = load_case_text(
        "cases/b.yaml",
        "name: Second\nsteps:\n  - test.never_runs: {}\n",
    );
    let outcome = run_configured(
        &[case_a, case_b],
        &registry,
        &EventBus::new(),
        RecordWriters::default(),
        &Filters::default(),
        &mut Secrets::new(),
        &RunConfig {
            jobs: 1,
            bail: false,
            retries: 2,
            cancel: Some(cancel),
            failure_handler: None,
            completion_sink: None,
        },
    );

    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Interrupted);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed interrupted report");
    };
    assert!(report.interrupted);
    assert_eq!(report.cases.len(), 1, "second queued case must not start");
    assert_eq!(report.not_run, 1);
    assert_eq!(
        report.cases[0].attempts, 1,
        "interruption must not trigger retries"
    );
    assert_eq!(report.cases[0].status, CaseStatus::Error);
    assert_eq!(report.cases[0].steps[0].status, StepStatus::Passed);
    assert_eq!(report.cases[0].steps[1].status, StepStatus::Skipped);
    assert_eq!(report.cases[0].finally[0].status, StepStatus::Passed);
    assert_eq!(
        *lock(events),
        vec![
            "step:first".to_string(),
            "finally:cleanup".to_string(),
            "close:second".to_string(),
            "close:first".to_string(),
        ]
    );
}

#[test]
fn cancel_token_interrupts_retry_polling_promptly() {
    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "test.poll",
            description: "always returns pending",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::allow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_args, _sessions| Ok(json!({ "ready": false })),
        })
        .expect("register poll");

    let case = load_case_text(
        "cases/poll.yaml",
        "name: Poll\nsteps:\n  - test.poll: {}\n    retry:\n      timeout_ms: 10000\n      interval_ms: 5000\n      until:\n        - path: $.ready\n          equals: true\n",
    );
    let cancel = CancelToken::new();
    let bg = cancel.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        bg.cancel();
    });

    let started = Instant::now();
    let outcome = run_configured(
        &[case],
        &registry,
        &EventBus::new(),
        RecordWriters::default(),
        &Filters::default(),
        &mut Secrets::new(),
        &RunConfig {
            jobs: 1,
            bail: false,
            retries: 0,
            cancel: Some(cancel),
            failure_handler: None,
            completion_sink: None,
        },
    );
    let elapsed = started.elapsed();
    handle.join().expect("join background cancel thread");

    assert!(
        elapsed < Duration::from_secs(2),
        "cancel should wake retry polling promptly, took {elapsed:?}"
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Interrupted);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed report");
    };
    assert!(report.interrupted);
    assert_eq!(report.cases[0].status, CaseStatus::Error);
}

#[test]
fn bail_stops_scheduling_queued_cases_and_tracks_not_run() {
    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "test.check",
            description: "returns pass argument",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |args, _sessions| Ok(json!({ "ok": args["ok"] })),
        })
        .expect("register check");

    let c1 = load_case_text(
        "cases/1.yaml",
        "name: FailFirst\nsteps:\n  - test.check: { ok: false }\n    expect:\n      - path: $.ok\n        equals: true\n",
    );
    let c2 = load_case_text(
        "cases/2.yaml",
        "name: SkippedSecond\nsteps:\n  - test.check: { ok: true }\n    expect:\n      - path: $.ok\n        equals: true\n",
    );
    let c3 = load_case_text(
        "cases/3.yaml",
        "name: SkippedThird\nsteps:\n  - test.check: { ok: true }\n    expect:\n      - path: $.ok\n        equals: true\n",
    );

    let outcome = run_configured(
        &[c1, c2, c3],
        &registry,
        &EventBus::new(),
        RecordWriters::default(),
        &Filters::default(),
        &mut Secrets::new(),
        &RunConfig {
            jobs: 1,
            bail: true,
            retries: 0,
            cancel: None,
            failure_handler: None,
            completion_sink: None,
        },
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed report");
    };
    assert!(report.bailed);
    assert!(!report.interrupted);
    assert_eq!(report.cases.len(), 1);
    assert_eq!(report.not_run, 2);
    assert_eq!(report.summary().not_run, 2);
}

#[test]
fn retries_recover_flaky_case_after_clean_teardown_and_skip_invalid_input() {
    use crate::core::session::Session;
    use std::sync::OnceLock;

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static CLOSES: AtomicUsize = AtomicUsize::new(0);
    static INVALID_CALLS: AtomicUsize = AtomicUsize::new(0);
    static LOCK_GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = lock(LOCK_GUARD.get_or_init(|| Mutex::new(())));
    CALLS.store(0, Ordering::SeqCst);
    CLOSES.store(0, Ordering::SeqCst);
    INVALID_CALLS.store(0, Ordering::SeqCst);

    struct CountingSession;
    impl Session for CountingSession {
        fn close(&mut self) -> Result<(), String> {
            CLOSES.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "test.flaky",
            description: "fails first attempt and passes second",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_args, sessions| {
                let _ = sessions
                    .get_or_create("counting", || Ok(CountingSession))
                    .map_err(StepError::Environment)?;
                let attempt = CALLS.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({ "ok": attempt >= 2 }))
            },
        })
        .expect("register flaky");
    registry
        .register(StepDefinition {
            name: "test.invalid_runtime",
            description: "returns InvalidArguments at runtime",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: crate::core::registry::disallow_retry,
            lint_warnings: crate::core::registry::no_lint_warnings,
            run: |_args, _sessions| {
                INVALID_CALLS.fetch_add(1, Ordering::SeqCst);
                Err(StepError::InvalidArguments("bad runtime arg".to_string()))
            },
        })
        .expect("register invalid_runtime");

    let flaky_case = load_case_text(
        "cases/flaky.yaml",
        "name: Flaky\nsteps:\n  - test.flaky: {}\n    expect:\n      - path: $.ok\n        equals: true\n",
    );
    let follow_up = load_case_text(
        "cases/follow.yaml",
        "name: FollowUp\nsteps:\n  - test.flaky: {}\n    expect:\n      - path: $.ok\n        equals: true\n",
    );

    let outcome = run_configured(
        &[flaky_case, follow_up],
        &registry,
        &EventBus::new(),
        RecordWriters::default(),
        &Filters::default(),
        &mut Secrets::new(),
        &RunConfig {
            jobs: 1,
            bail: true,
            retries: 2,
            cancel: None,
            failure_handler: None,
            completion_sink: None,
        },
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed report");
    };
    assert!(!report.bailed, "recovered flaky case must not trigger bail");
    assert_eq!(report.not_run, 0);
    assert_eq!(report.cases[0].status, CaseStatus::Passed);
    assert_eq!(report.cases[0].attempts, 2);
    assert!(report.cases[0].flaky);
    assert_eq!(report.cases[1].status, CaseStatus::Passed);
    assert_eq!(report.cases[1].attempts, 1);
    assert!(!report.cases[1].flaky);
    assert_eq!(report.summary().cases_passed, 2);
    assert_eq!(report.summary().cases_flaky, 1);
    assert_eq!(
        CLOSES.load(Ordering::SeqCst),
        3,
        "every attempt must close its own session cleanly"
    );

    let invalid_case = load_case_text(
        "cases/invalid.yaml",
        "name: Invalid\nsteps:\n  - test.invalid_runtime: {}\n",
    );
    let invalid_outcome = run_configured(
        &[invalid_case],
        &registry,
        &EventBus::new(),
        RecordWriters::default(),
        &Filters::default(),
        &mut Secrets::new(),
        &RunConfig {
            jobs: 1,
            bail: false,
            retries: 3,
            cancel: None,
            failure_handler: None,
            completion_sink: None,
        },
    );
    assert_eq!(
        invalid_outcome.exit_code(),
        crate::exit::ExitCode::InvalidCase
    );
    let RunOutcome::Completed(invalid_report) = invalid_outcome else {
        panic!("expected completed report");
    };
    assert_eq!(invalid_report.cases[0].attempts, 1);
    assert_eq!(INVALID_CALLS.load(Ordering::SeqCst), 1);
}

fn load_case_text(path: &str, yaml: &str) -> LoadedCase {
    let parsed = case::parse(yaml).expect("test case YAML must parse");
    LoadedCase {
        path: std::path::PathBuf::from(path),
        case_sha256: None,
        source_yaml: Some(yaml.to_string()),
        overridden_vars: Vec::new(),
        case: parsed,
        data_row: None,
    }
}

#[test]
fn on_overlay_recovers_reactively_with_zero_happy_path_cost_and_strict_bounds() {
    use crate::core::registry::{StepDefinition, disallow_retry};
    use std::sync::atomic::AtomicUsize;

    static PROBE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static DISMISS_CALLS: AtomicUsize = AtomicUsize::new(0);
    static OVERLAY_ACTIVE: AtomicUsize = AtomicUsize::new(0);
    static UNDECLARED_BLOCKER: AtomicUsize = AtomicUsize::new(0);
    static FAIL_DO: AtomicUsize = AtomicUsize::new(0);

    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "ui.click",
            description: "Clicks a target unless blocked by an overlay.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: disallow_retry,
            lint_warnings: |_| Vec::new(),
            run: |args: &Value, _sessions: &mut Sessions| {
                if let Some(kind) = args.get("force_error").and_then(Value::as_str) {
                    return match kind {
                        "env" => Err(StepError::Environment("target lost".to_string())),
                        "assertion_payload" => Ok(json!({"ok": false})),
                        _ => Err(StepError::Execution("blocked".to_string())),
                    };
                }
                if UNDECLARED_BLOCKER.load(Ordering::SeqCst) > 0 {
                    return Err(StepError::Execution(
                        "click intercepted by undeclared modal".to_string(),
                    ));
                }
                if OVERLAY_ACTIVE.load(Ordering::SeqCst) > 0 {
                    return Err(StepError::Timeout(
                        "timed out: click intercepted by overlay".to_string(),
                    ));
                }
                Ok(json!({"clicked": true}))
            },
        })
        .expect("register ui.click");
    registry
        .register(StepDefinition {
            name: "ui.probe",
            description: "Checks if a declared overlay is visible.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: disallow_retry,
            lint_warnings: |_| Vec::new(),
            run: |_args: &Value, _sessions: &mut Sessions| {
                PROBE_CALLS.fetch_add(1, Ordering::SeqCst);
                if OVERLAY_ACTIVE.load(Ordering::SeqCst) > 0 {
                    Ok(json!({"visible": true}))
                } else {
                    Err(StepError::Execution("overlay absent".to_string()))
                }
            },
        })
        .expect("register ui.probe");
    registry
        .register(StepDefinition {
            name: "ui.dismiss",
            description: "Dismisses one layer of overlay.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: disallow_retry,
            lint_warnings: |_| Vec::new(),
            run: |_args: &Value, _sessions: &mut Sessions| {
                DISMISS_CALLS.fetch_add(1, Ordering::SeqCst);
                if FAIL_DO.load(Ordering::SeqCst) > 0 {
                    return Err(StepError::Execution("close button detached".to_string()));
                }
                OVERLAY_ACTIVE.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({"closed": true}))
            },
        })
        .expect("register ui.dismiss");

    let yaml = r#"
name: Reactive overlay test
on_overlay:
  - name: promo
    max_triggers: 2
    when:
      ui.probe: {}
      expect:
        - path: $.visible
          equals: true
    do:
      - ui.dismiss: {}
steps:
  - ui.click: {}
    expect:
      - path: $.clicked
        equals: true
"#;
    let case = load_case_text("cases/overlay.yaml", yaml);

    // 1. Happy path: zero overhead (probe never called).
    PROBE_CALLS.store(0, Ordering::SeqCst);
    DISMISS_CALLS.store(0, Ordering::SeqCst);
    OVERLAY_ACTIVE.store(0, Ordering::SeqCst);
    UNDECLARED_BLOCKER.store(0, Ordering::SeqCst);
    FAIL_DO.store(0, Ordering::SeqCst);
    let outcome = run(
        std::slice::from_ref(&case),
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
    assert_eq!(
        PROBE_CALLS.load(Ordering::SeqCst),
        0,
        "happy path must never evaluate on_overlay probes"
    );

    // 2. Stacked 2 overlays dismissed reactively on one step (within max_triggers=2 and per-step cap=2).
    OVERLAY_ACTIVE.store(2, Ordering::SeqCst);
    let outcome = run(
        std::slice::from_ref(&case),
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
    assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 2);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed report");
    };
    assert_eq!(report.cases[0].steps[0].overlays_dismissed.len(), 2);
    assert!(
        report.cases[0].steps[0]
            .overlays_dismissed
            .iter()
            .all(|d| d.rule == "promo" && d.dismissed)
    );

    // 3. 3rd stacked overlay hits bound (max_triggers=2 / per-step cap=2) and fails cleanly.
    DISMISS_CALLS.store(0, Ordering::SeqCst);
    OVERLAY_ACTIVE.store(3, Ordering::SeqCst);
    let outcome = run(
        std::slice::from_ref(&case),
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Timeout);
    assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 2);

    // 4. Undeclared error dialog is NEVER suppressed.
    OVERLAY_ACTIVE.store(0, Ordering::SeqCst);
    UNDECLARED_BLOCKER.store(1, Ordering::SeqCst);
    DISMISS_CALLS.store(0, Ordering::SeqCst);
    let outcome = run(
        std::slice::from_ref(&case),
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::TestFailure);
    assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 0);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed report");
    };
    assert!(report.cases[0].steps[0].overlays_dismissed.is_empty());
    assert!(
        report.cases[0].steps[0]
            .error
            .as_ref()
            .is_some_and(|e| e.message.contains("undeclared modal"))
    );

    // 5. Environment error, assertion failure, and `finally` never run probes.
    UNDECLARED_BLOCKER.store(0, Ordering::SeqCst);
    OVERLAY_ACTIVE.store(1, Ordering::SeqCst);
    PROBE_CALLS.store(0, Ordering::SeqCst);
    let non_overlay_case = load_case_text(
        "cases/no-probe.yaml",
        r#"
name: Non-recoverable and finally
on_overlay:
  - name: promo
    when:
      ui.probe: {}
    do:
      - ui.dismiss: {}
steps:
  - ui.click:
      force_error: env
finally:
  - ui.click: {}
"#,
    );
    let outcome = run(
        &[non_overlay_case],
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Environment);
    assert_eq!(
        PROBE_CALLS.load(Ordering::SeqCst),
        0,
        "environment errors and finally steps must never trigger on_overlay"
    );

    // 6. Failed `do` step records `dismissed: false` and preserves failure without looping.
    OVERLAY_ACTIVE.store(1, Ordering::SeqCst);
    FAIL_DO.store(1, Ordering::SeqCst);
    DISMISS_CALLS.store(0, Ordering::SeqCst);
    let outcome = run(
        std::slice::from_ref(&case),
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Timeout);
    assert_eq!(DISMISS_CALLS.load(Ordering::SeqCst), 1);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed report");
    };
    assert_eq!(report.cases[0].steps[0].overlays_dismissed.len(), 1);
    assert!(!report.cases[0].steps[0].overlays_dismissed[0].dismissed);
    assert!(
        report.cases[0].steps[0].overlays_dismissed[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("close button detached"))
    );

    // 7. Preflight rejects unknown steps and unknown variables inside `on_overlay`.
    let bad_case = load_case_text(
        "cases/bad-overlay.yaml",
        r#"
name: Bad overlay
on_overlay:
  - name: bad-rule
    when:
      unknown.probe: {}
    do:
      - ui.dismiss:
          label: "${missing_var}"
steps:
  - ui.click: {}
"#,
    );
    let errors = preflight(&[bad_case], &registry, &mut Secrets::new());
    assert_eq!(errors.len(), 2, "got: {errors:?}");
    assert!(errors[0].message.contains("on_overlay `bad-rule` when"));
    assert!(
        errors[1]
            .message
            .contains("on_overlay `bad-rule` do step 1")
    );
}

#[test]
fn scoped_three_tier_hooks_order_var_flow_and_cancel_reverse_teardown() {
    use crate::core::session::Session;

    struct TraceSession {
        label: String,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Session for TraceSession {
        fn close(&mut self) -> Result<(), String> {
            self.log
                .lock()
                .expect("log lock")
                .push(format!("close:{}", self.label));
            Ok(())
        }
    }

    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let cancel = CancelToken::new();

    let mut registry = Registry::new();
    {
        let log = Arc::clone(&log);
        let cancel_trigger = cancel.clone();
        let _ = registry.register_dynamic(crate::core::registry::DynamicStepDefinition {
            name: "hook.mark".to_string(),
            description: "Record an execution marker, optional session, optional cancel/error"
                .to_string(),
            args_schema: serde_json::json!({
                "type": "object",
                "required": ["label"],
                "properties": {
                    "label": { "type": "string" },
                    "open_session": { "type": "string" },
                    "emit": { "type": "string" },
                    "trigger_cancel": { "type": "boolean" },
                    "fail": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
            validate: Arc::new(|_| Ok(())),
            validate_session: None,
            check_retry: Arc::new(|_| Ok(())),
            lint_warnings: Arc::new(|_| Vec::new()),
            run: Arc::new(move |args, sessions| {
                let label = args["label"].as_str().unwrap_or("").to_string();
                log.lock().expect("log lock").push(label);
                if let Some(sess_name) = args.get("open_session").and_then(Value::as_str) {
                    let s_log = Arc::clone(&log);
                    let s_label = sess_name.to_string();
                    let _ =
                        sessions.get_or_create(sess_name, || -> Result<TraceSession, String> {
                            Ok(TraceSession {
                                label: s_label,
                                log: s_log,
                            })
                        });
                }
                if args
                    .get("trigger_cancel")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    cancel_trigger.cancel();
                }
                if args.get("fail").and_then(Value::as_bool).unwrap_or(false) {
                    return Err(StepError::Execution("forced failure".to_string()));
                }
                let emitted = args
                    .get("emit")
                    .and_then(Value::as_str)
                    .unwrap_or("ok")
                    .to_string();
                Ok(serde_json::json!({ "value": emitted }))
            }),
        });
    }

    let parse_steps = |yaml: &str| -> Vec<Step> {
        let suite_yaml = format!("name: helper\nsteps:\n{yaml}");
        case::parse(&suite_yaml).expect("valid steps").steps
    };

    // 1. Happy path: verify exact 3-tier order, variable propagation, and session teardown.
    let suite_text = r#"
before_all:
  - hook.mark:
      label: "file.before_all:${proj_tok}"
      open_session: "file_sess"
      emit: "ftok"
    save:
      file_tok: $.value
before_each:
  - hook.mark:
      label: "file.before_each:${pe_tok}"
after_each:
  - hook.mark:
      label: "file.after_each:${case_tok}"
after_all:
  - hook.mark:
      label: "file.after_all:${proj_tok}:${file_tok}"
cases:
  - name: First
    steps:
      - hook.mark:
          label: "case1.step:${proj_tok}:${file_tok}:${pe_tok}"
          open_session: "case1_sess"
          emit: "c1"
        save:
          case_tok: $.value
    finally:
      - hook.mark:
          label: "case1.finally:${case_tok}"
  - name: Second
    steps:
      - hook.mark:
          label: "case2.step:${file_tok}"
          emit: "c2"
        save:
          case_tok: $.value
"#;
    let parsed = case::parse_file(suite_text).expect("valid suite");
    let loaded_cases: Vec<LoadedCase> = parsed
        .cases
        .into_iter()
        .map(|c| {
            let mut lc = LoadedCase::new(PathBuf::from("suites/demo.yaml"), c);
            lc.source_yaml = Some(suite_text.to_string());
            lc
        })
        .collect();

    let project_hooks = LifecycleHooks {
        before_all: parse_steps(
            "  - hook.mark:\n      label: \"proj.before_all\"\n      open_session: \"proj_sess\"\n      emit: \"ptok\"\n    save:\n      proj_tok: $.value\n",
        ),
        after_all: parse_steps("  - hook.mark:\n      label: \"proj.after_all:${proj_tok}\"\n"),
        before_each: parse_steps(
            "  - hook.mark:\n      label: \"proj.before_each:${file_tok}\"\n      emit: \"petok\"\n    save:\n      pe_tok: $.value\n",
        ),
        after_each: parse_steps("  - hook.mark:\n      label: \"proj.after_each:${case_tok}\"\n"),
    };
    let scope = ProjectScope {
        name: "web".to_string(),
        source_file: PathBuf::from("da.yaml"),
        base_dir: None,
        vars: BTreeMap::new(),
        hooks: project_hooks.clone(),
        files: vec![FileScope {
            path: PathBuf::from("suites/demo.yaml"),
            source_yaml: Some(suite_text.to_string()),
            vars: BTreeMap::new(),
            hooks: parsed.hooks,
            cases: loaded_cases,
        }],
    };

    let outcome = run_scoped(
        std::slice::from_ref(&scope),
        &registry,
        &EventBus::new(),
        RecordWriters::default(),
        &mut Secrets::new(),
        &RunConfig {
            jobs: 1,
            ..RunConfig::default()
        },
    );
    assert!(outcome.is_ok(), "unexpected outcome: {outcome:?}");
    let events = log.lock().expect("log lock").clone();
    assert_eq!(
        events,
        vec![
            "proj.before_all",
            "file.before_all:ptok",
            "proj.before_each:ftok",
            "file.before_each:petok",
            "case1.step:ptok:ftok:petok",
            "case1.finally:c1",
            "file.after_each:c1",
            "proj.after_each:c1",
            "close:case1_sess",
            "proj.before_each:ftok",
            "file.before_each:petok",
            "case2.step:ftok",
            "file.after_each:c2",
            "proj.after_each:c2",
            "file.after_all:ptok:ftok",
            "close:file_sess",
            "proj.after_all:ptok",
            "close:proj_sess",
        ]
    );

    // 2. Cooperative cancellation mid-case unwinds all entered scopes in reverse order
    //    and skips remaining cases without entering them.
    log.lock().expect("log lock").clear();
    let cancel_suite_text = r#"
before_all:
  - hook.mark:
      label: "file.before_all"
      open_session: "file_sess"
before_each:
  - hook.mark:
      label: "file.before_each"
after_each:
  - hook.mark:
      label: "file.after_each"
after_all:
  - hook.mark:
      label: "file.after_all"
cases:
  - name: Trigger cancel
    steps:
      - hook.mark:
          label: "case1.step1"
          open_session: "case1_sess"
          trigger_cancel: true
      - hook.mark:
          label: "case1.step2.never"
    finally:
      - hook.mark:
          label: "case1.finally"
  - name: Never started
    steps:
      - hook.mark:
          label: "case2.never"
"#;
    let parsed_cancel = case::parse_file(cancel_suite_text).expect("valid cancel suite");
    let cancel_cases: Vec<LoadedCase> = parsed_cancel
        .cases
        .into_iter()
        .map(|c| {
            let mut lc = LoadedCase::new(PathBuf::from("suites/cancel.yaml"), c);
            lc.source_yaml = Some(cancel_suite_text.to_string());
            lc
        })
        .collect();
    let cancel_scope = ProjectScope {
        name: "web".to_string(),
        source_file: PathBuf::from("da.yaml"),
        base_dir: None,
        vars: BTreeMap::new(),
        hooks: LifecycleHooks {
            before_all: parse_steps(
                "  - hook.mark:\n      label: \"proj.before_all\"\n      open_session: \"proj_sess\"\n",
            ),
            after_all: parse_steps("  - hook.mark:\n      label: \"proj.after_all\"\n"),
            before_each: parse_steps("  - hook.mark:\n      label: \"proj.before_each\"\n"),
            after_each: parse_steps("  - hook.mark:\n      label: \"proj.after_each\"\n"),
        },
        files: vec![FileScope {
            path: PathBuf::from("suites/cancel.yaml"),
            source_yaml: Some(cancel_suite_text.to_string()),
            vars: BTreeMap::new(),
            hooks: parsed_cancel.hooks,
            cases: cancel_cases,
        }],
    };

    let outcome = run_scoped(
        &[cancel_scope],
        &registry,
        &EventBus::new(),
        RecordWriters::default(),
        &mut Secrets::new(),
        &RunConfig {
            jobs: 1,
            cancel: Some(cancel),
            ..RunConfig::default()
        },
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Interrupted);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected completed report");
    };
    assert!(report.interrupted);
    assert_eq!(report.cases.len(), 1);
    assert_eq!(report.not_run, 1);
    assert_eq!(
        *log.lock().expect("log lock"),
        vec![
            "proj.before_all",
            "file.before_all",
            "proj.before_each",
            "file.before_each",
            "case1.step1",
            "case1.finally",
            "file.after_each",
            "proj.after_each",
            "close:case1_sess",
            "file.after_all",
            "close:file_sess",
            "proj.after_all",
            "close:proj_sess",
        ]
    );
}

/// Records which worker slots were busy while a step ran, so a slot that
/// ran two cases at once is detected as a collision.
static SLOT_ACTIVE: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SLOT_COLLISIONS: AtomicUsize = AtomicUsize::new(0);
static SLOT_SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The two slot tests share the statics above, so they must not overlap.
static SLOT_TEST_LOCK: Mutex<()> = Mutex::new(());

fn slot_registry() -> Registry {
    use crate::core::registry::{StepDefinition, disallow_retry};
    let mut registry = Registry::new();
    registry
        .register(StepDefinition {
            name: "test.slot",
            description: "Occupies its worker slot for a moment.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: disallow_retry,
            lint_warnings: |_| Vec::new(),
            run: |args: &Value, _sessions: &mut Sessions| {
                let worker = args
                    .get("worker")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                {
                    let mut active = SLOT_ACTIVE
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if active.contains(&worker) {
                        SLOT_COLLISIONS.fetch_add(1, Ordering::SeqCst);
                    }
                    active.push(worker.clone());
                }
                std::thread::sleep(Duration::from_millis(80));
                SLOT_ACTIVE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .retain(|slot| *slot != worker);
                SLOT_SEEN
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(worker.clone());
                Ok(json!({
                    "worker": worker,
                    "total": args.get("total").cloned().unwrap_or(Value::Null),
                    "da": args.get("da").cloned().unwrap_or(Value::Null),
                    "index": args.get("index").cloned().unwrap_or(Value::Null),
                }))
            },
        })
        .expect("the slot test step must register");
    registry
}

fn slot_case(name: &str) -> LoadedCase {
    let yaml = format!(
        "name: {name}\nsteps:\n  - test.slot:\n      worker: \"${{worker_id}}\"\n      total: \"${{worker_total}}\"\n      da: \"${{DA_WORKER_ID}}\"\n      index: \"${{case_index}}\"\n"
    );
    load_case_text(&format!("cases/{name}.yaml"), &yaml)
}

#[test]
fn parallel_workers_get_distinct_worker_ids_and_never_share_a_slot() {
    let _guard = SLOT_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let registry = slot_registry();
    SLOT_COLLISIONS.store(0, Ordering::SeqCst);
    SLOT_ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    SLOT_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();

    let cases: Vec<LoadedCase> = (0..12)
        .map(|index| slot_case(&format!("slot-{index}")))
        .collect();
    let outcome = run(
        &cases,
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        4,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected a completed report");
    };
    assert_eq!(report.cases.len(), 12);

    let mut observed: Vec<String> = Vec::new();
    let mut indices: Vec<usize> = Vec::new();
    for case in &report.cases {
        let result = case.steps[0]
            .result
            .clone()
            .expect("the slot step must report a result");
        let worker = result["worker"].as_str().expect("worker").to_string();
        assert_eq!(result["total"].as_str(), Some("4"));
        assert_eq!(result["da"].as_str(), Some(worker.as_str()));
        indices.push(
            result["index"]
                .as_str()
                .expect("index")
                .parse::<usize>()
                .expect("case_index must be a number"),
        );
        observed.push(worker);
    }

    let mut sorted = observed.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(
        sorted,
        vec![
            "0".to_string(),
            "1".to_string(),
            "2".to_string(),
            "3".to_string()
        ],
        "every worker slot in 0..workers must be used exactly as a distinct id"
    );
    indices.sort_unstable();
    assert_eq!(
        indices,
        (0..12).collect::<Vec<usize>>(),
        "case_index must be the global 0-based position"
    );
    assert_eq!(
        SLOT_COLLISIONS.load(Ordering::SeqCst),
        0,
        "no two concurrently running cases may share a worker slot"
    );
    let seen = SLOT_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(seen.len(), 12);
}

#[test]
fn explicit_case_var_wins_over_the_builtin_worker_id() {
    let _guard = SLOT_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let registry = slot_registry();
    SLOT_COLLISIONS.store(0, Ordering::SeqCst);
    SLOT_ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    SLOT_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();

    let yaml = "name: overridden\nvars:\n  worker_id: \"custom\"\nsteps:\n  - test.slot:\n      worker: \"${worker_id}\"\n      total: \"${worker_total}\"\n      da: \"${DA_WORKER_ID}\"\n      index: \"${case_index}\"\n";
    let case = load_case_text("cases/overridden.yaml", yaml);
    let outcome = run(
        std::slice::from_ref(&case),
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut Secrets::new(),
        1,
    );
    assert_eq!(outcome.exit_code(), crate::exit::ExitCode::Success);
    let RunOutcome::Completed(report) = outcome else {
        panic!("expected a completed report");
    };
    let result = report.cases[0].steps[0]
        .result
        .clone()
        .expect("the slot step must report a result");
    assert_eq!(result["worker"].as_str(), Some("custom"));
    assert_eq!(result["da"].as_str(), Some("0"));
}
