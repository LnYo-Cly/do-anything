//! Integration tests for the embedded Rust fluent SDK (`do_anything::sdk`).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use do_anything::core::events::Event;
use do_anything::core::registry::{
    DynamicStepDefinition, StepDefinition, StepError, allow_retry, disallow_retry, no_lint_warnings,
};
use do_anything::core::report::{CaseStatus, RunOutcome};
use do_anything::exit::ExitCode;
use do_anything::sdk::{CaseBuilder, Da, RetryBuilder, SdkError, StepBuilder};
use do_anything::session::ReplayOnFailure;
use do_anything::session::export::ExportOptions;
use serde_json::json;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("da-sdk-test-{label}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test directory");
    dir
}

fn echo_step() -> StepDefinition {
    StepDefinition {
        name: "sample.echo",
        description: "Returns the provided arguments under `echo` alongside structured test fields.",
        args_schema: json!({"type": "object"}),
        validate: |_| Ok(()),
        check_retry: allow_retry,
        lint_warnings: no_lint_warnings,
        run: |args, _| {
            Ok(json!({
                "echo": args,
                "status": 200,
                "message": "order created successfully",
                "amount": 42,
                "items": [
                    { "sku": "book-1", "qty": 2, "paid": true },
                    { "sku": "pen-2", "qty": 5, "paid": true }
                ],
                "order": {
                    "id": "ord-100",
                    "status": "paid",
                    "meta": { "region": "ap-east" }
                }
            }))
        },
    }
}

#[test]
fn custom_step_case_exercises_all_matchers_save_finally_and_events() {
    let cleanup_called = Arc::new(AtomicUsize::new(0));
    let cleanup_counter = Arc::clone(&cleanup_called);
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded_events = Arc::clone(&events);

    let da = Da::empty()
        .register_step(echo_step())
        .expect("register echo step")
        .register_dynamic_step(DynamicStepDefinition {
            name: "sample.cleanup".to_string(),
            description: "Records that cleanup ran.".to_string(),
            args_schema: json!({"type": "object"}),
            validate: Arc::new(|_| Ok(())),
            validate_session: None,
            check_retry: Arc::new(disallow_retry),
            lint_warnings: Arc::new(no_lint_warnings),
            run: Arc::new(move |args, _| {
                cleanup_counter.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "cleaned_id": args["id"] }))
            }),
        })
        .expect("register dynamic cleanup step")
        .on_event(move |event| {
            let tag = match event {
                Event::RunStarted { .. } => "run_started",
                Event::CaseStarted { .. } => "case_started",
                Event::StepStarted { .. } => "step_started",
                Event::StepFinished { .. } => "step_finished",
                Event::CaseFinished { .. } => "case_finished",
                Event::RunFinished { .. } => "run_finished",
            };
            recorded_events.lock().expect("lock events").push(tag);
        });

    let result = da
        .run_case(
            CaseBuilder::new("full matcher and lifecycle showcase")
                .project("shop")
                .suite("checkout")
                .layer("service")
                .tags(["smoke", "sdk"])
                .var("tenant", "acme")
                .step(
                    StepBuilder::new("sample.echo", json!({ "tenant": "${tenant}" }))
                        .expect_eq("$.status", 200)
                        .expect_ne("$.status", 500)
                        .expect_contains("$.message", "created")
                        .expect_exists("$.order.id")
                        .expect_missing("$.order.cancelled_at")
                        .expect_gt("$.amount", 40)
                        .expect_gte("$.amount", 42)
                        .expect_lt("$.amount", 100)
                        .expect_lte("$.amount", 42)
                        .expect_len("$.items", 2)
                        .expect_matches(
                            "$.order",
                            json!({ "status": "paid", "meta": { "region": "ap-east" } }),
                        )
                        .expect_any_matches("$.items", json!({ "sku": "book-1", "qty": 2 }))
                        .expect_all_match("$.items", json!({ "paid": true }))
                        .save("order_id", "$.order.id"),
                )
                .step(
                    StepBuilder::action("sample.echo")
                        .arg("order_id", "${order_id}")
                        .expect_eq("$.echo.order_id", "ord-100"),
                )
                .finally(
                    StepBuilder::new("sample.cleanup", json!({ "id": "${order_id}" }))
                        .expect_eq("$.cleaned_id", "ord-100"),
                ),
        )
        .expect("run must complete");

    result.assert_passed();
    result.ensure_passed().expect("ensure_passed must succeed");
    assert_eq!(result.exit_code(), ExitCode::Success);
    assert_eq!(cleanup_called.load(Ordering::SeqCst), 1);

    let summary = result.summary().expect("completed summary");
    assert_eq!(summary.cases_passed, 1);
    assert_eq!(summary.steps_passed, 3);

    let case = result
        .case("full matcher and lifecycle showcase")
        .expect("case lookup by name");
    assert_eq!(case.status, CaseStatus::Passed);
    assert_eq!(
        case.steps[0].saved.get("order_id").map(String::as_str),
        Some("ord-100")
    );

    let json_report = result.to_json();
    assert_eq!(json_report["ok"], json!(true));
    assert!(result.to_text().contains("PASS"));

    let seen = events.lock().expect("lock events");
    assert_eq!(seen.first().copied(), Some("run_started"));
    assert_eq!(seen.last().copied(), Some("run_finished"));
    assert!(seen.contains(&"case_started"));
    assert!(seen.contains(&"case_finished"));
}

#[test]
fn retry_builder_polls_until_condition_succeeds() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);

    let da = Da::empty()
        .register_dynamic_step(DynamicStepDefinition {
            name: "sample.poll".to_string(),
            description: "Becomes ready on the third call.".to_string(),
            args_schema: json!({"type": "object"}),
            validate: Arc::new(|_| Ok(())),
            validate_session: None,
            check_retry: Arc::new(allow_retry),
            lint_warnings: Arc::new(no_lint_warnings),
            run: Arc::new(move |_, _| {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let state = if n >= 3 { "ready" } else { "pending" };
                Ok(json!({ "attempt": n, "state": state }))
            }),
        })
        .expect("register poll step");

    let result = da
        .run_case(
            CaseBuilder::new("polling case").step(
                StepBuilder::action("sample.poll")
                    .retry(
                        RetryBuilder::new(5_000)
                            .interval_ms(5)
                            .until_eq("$.state", "ready")
                            .until_gte("$.attempt", 3),
                    )
                    .expect_eq("$.state", "ready"),
            ),
        )
        .expect("run must complete");

    result.assert_passed();
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[test]
fn filters_parallel_jobs_and_no_match_work() {
    let da = Da::empty()
        .register_step(echo_step())
        .expect("register echo step")
        .jobs(2)
        .tag("smoke")
        .skip_tag("flaky");

    let cases = [
        CaseBuilder::new("fast smoke")
            .tag("smoke")
            .step(StepBuilder::action("sample.echo").expect_eq("$.status", 200)),
        CaseBuilder::new("flaky smoke")
            .tags(["smoke", "flaky"])
            .step(StepBuilder::action("sample.echo").expect_eq("$.status", 200)),
        CaseBuilder::new("other smoke")
            .tag("smoke")
            .step(StepBuilder::action("sample.echo").expect_eq("$.status", 200)),
    ];

    let result = da.run_cases(cases).expect("run cases");
    result.assert_passed();
    let summary = result.summary().expect("summary");
    assert_eq!(summary.cases, 2);
    assert_eq!(summary.filtered, 1);

    let no_match_da = Da::empty()
        .register_step(echo_step())
        .expect("register echo")
        .project("nonexistent");
    let no_match = no_match_da
        .run_case(
            CaseBuilder::new("unmatched")
                .project("shop")
                .step(StepBuilder::action("sample.echo")),
        )
        .expect("run returns NoMatch outcome");
    assert!(!no_match.is_ok());
    assert_eq!(no_match.exit_code(), ExitCode::Usage);
    assert!(matches!(no_match.outcome(), RunOutcome::NoMatch { .. }));
    let err = no_match.ensure_passed().expect_err("must fail");
    assert_eq!(err.exit_code(), ExitCode::Usage);
}

#[test]
fn secret_var_is_redacted_in_text_json_and_failure_diagnostics() {
    let secret = "sdk-top-secret-token-987654";
    let da = Da::empty()
        .register_step(echo_step())
        .expect("register echo")
        .secret_var("token", secret);

    let result = da
        .run_case(
            CaseBuilder::new("secret redaction check").step(
                StepBuilder::new("sample.echo", json!({ "header": "Bearer ${token}" }))
                    .expect_eq("$.echo.header", "Bearer wrong-value"),
            ),
        )
        .expect("run completes with assertion failure");

    assert!(!result.is_ok());
    assert_eq!(result.exit_code(), ExitCode::TestFailure);

    let text = result.to_text();
    let json_text = result.to_json().to_string();
    let err_text = result
        .ensure_passed()
        .expect_err("assertion failure must fail ensure_passed")
        .to_string();

    for rendered in [&text, &json_text, &err_text] {
        assert!(
            !rendered.contains(secret),
            "secret leaked in output: {rendered}"
        );
        assert!(
            rendered.contains("***"),
            "expected redaction marker in output: {rendered}"
        );
    }
}

#[test]
fn builder_validation_and_lint_refuse_invalid_cases() {
    let da = Da::empty()
        .register_step(echo_step())
        .expect("register echo");

    let empty_name = CaseBuilder::new("   ")
        .step(StepBuilder::action("sample.echo"))
        .build()
        .expect_err("empty name must fail");
    assert_eq!(empty_name.exit_code(), ExitCode::InvalidCase);

    let no_steps = CaseBuilder::new("no steps")
        .build()
        .expect_err("empty steps must fail");
    assert!(no_steps.to_string().contains("no steps"));

    let optional_with_save = CaseBuilder::new("bad optional")
        .step(
            StepBuilder::action("sample.echo")
                .optional(true)
                .save("x", "$.status"),
        )
        .build()
        .expect_err("optional + save must fail");
    assert!(optional_with_save.to_string().contains("optional"));

    let bad_path = CaseBuilder::new("bad path")
        .step(StepBuilder::action("sample.echo").expect_eq("$$$invalid", 1))
        .build()
        .expect_err("invalid JSONPath must fail");
    assert!(bad_path.to_string().contains("not a valid JSON path"));

    let empty_matches = CaseBuilder::new("empty matches")
        .step(StepBuilder::action("sample.echo").expect_matches("$", json!({})))
        .build()
        .expect_err("empty matches must fail");
    assert!(empty_matches.to_string().contains("at least one field"));

    let non_number_gt = CaseBuilder::new("bad gt")
        .step(StepBuilder::action("sample.echo").expect_gt("$.amount", "not-a-number"))
        .build()
        .expect_err("non-number gt must fail");
    assert!(non_number_gt.to_string().contains("takes a number"));

    let empty_retry = CaseBuilder::new("empty retry")
        .step(StepBuilder::action("sample.echo").retry(RetryBuilder::new(1000)))
        .build()
        .expect_err("empty retry.until must fail");
    assert!(empty_retry.to_string().contains("at least one expectation"));

    let lint = da
        .lint_case(CaseBuilder::new("unknown step").step(StepBuilder::action("unknown.step")))
        .expect("lint returns outcome");
    assert!(!lint.is_ok());
    assert_eq!(lint.errors().len(), 1);
    assert!(
        !lint.errors()[0].message.contains("line 0 column 0"),
        "programmatic error should not print bogus line 0 column 0: {}",
        lint.errors()[0].message
    );
}

#[test]
fn run_yaml_and_run_path_apply_vars_file_and_var_precedence() {
    let dir = temp_dir("yaml-and-vars");
    let case_path = dir.join("check.yaml");
    let vars_path = dir.join("vars.yaml");

    let yaml = r#"
name: YAML override precedence
vars:
  env_name: from-case
  only_case: kept
steps:
  - sample.echo:
      env: "${env_name}"
      only_case: "${only_case}"
      from_file: "${file_var}"
    expect:
      - path: $.echo.env
        equals: from-inline
      - path: $.echo.only_case
        equals: kept
      - path: $.echo.from_file
        equals: from-vars-file
"#;
    fs::write(&case_path, yaml).expect("write case yaml");
    fs::write(
        &vars_path,
        "env_name: from-vars-file\nfile_var: from-vars-file\n",
    )
    .expect("write vars yaml");

    let da = Da::empty()
        .register_step(echo_step())
        .expect("register echo")
        .vars_file(&vars_path)
        .var("env_name", "from-inline");

    let from_str = da.run_yaml(yaml).expect("run_yaml");
    from_str.assert_passed();

    let from_disk = da.run_path(&case_path).expect("run_path");
    from_disk.assert_passed();

    let lint = da
        .lint_paths(std::slice::from_ref(&case_path))
        .expect("lint_paths");
    assert!(lint.is_ok());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_session_supports_steps_replay_export_and_raii_drop() {
    let dir = temp_dir("live-session");
    let sessions_dir = dir.join("sessions");
    let skeleton_path = dir.join("skeleton.yaml");

    fs::write(
        &skeleton_path,
        r#"
name: Skeleton case
vars:
  item: default-item
steps:
  - sample.echo:
      item: "${item}"
    expect:
      - path: $.echo.item
        equals: widget-42
    save:
      replayed_order: $.order.id
  - sample.echo:
      second_step: "${replayed_order}"
"#,
    )
    .expect("write skeleton yaml");

    let da = Da::empty()
        .register_step(echo_step())
        .expect("register echo");

    let session = da
        .session(&sessions_dir)
        .base_dir(&dir)
        .start()
        .expect("start session");

    let step_out = session
        .step(
            StepBuilder::new("sample.echo", json!({ "source": "sdk-step" }))
                .expect_eq("$.status", 200)
                .save("first_order", "$.order.id"),
        )
        .expect("execute step in session");
    assert_eq!(step_out.saved("first_order"), Some("ord-100"));
    assert_eq!(
        step_out.result().and_then(|v| v.get("status")),
        Some(&json!(200))
    );

    let replay_resp = session
        .replay(&skeleton_path)
        .var("item", "widget-42")
        .until_step(1)
        .on_failure(ReplayOnFailure::Stop)
        .run()
        .expect("replay first step");
    assert_eq!(replay_resp.payload["ok"], json!(true));
    assert_eq!(replay_resp.payload["replayed_steps"], json!(1));

    let exported = session
        .export(ExportOptions {
            case_name: Some("Exported from Rust SDK".to_string()),
            include_reads: false,
        })
        .expect("export deterministic YAML");
    assert_eq!(exported.case_name, "Exported from Rust SDK");
    assert_eq!(exported.exported_steps, 2);

    // Re-run the exported YAML deterministically at 0 tokens.
    let replayed_run = da.run_yaml(&exported.yaml).expect("run exported YAML");
    replayed_run.assert_passed();

    let session_id = session.id().to_string();
    session.stop().expect("explicit stop");

    // Verify attaching to an already-stopped session surfaces a structured SdkError::Session.
    let missing = da.session(&sessions_dir).attach(&session_id);
    let err = missing
        .step(StepBuilder::action("sample.echo"))
        .expect_err("stopped session must fail");
    assert!(matches!(err, SdkError::Session { .. }));
    assert_eq!(err.exit_code(), ExitCode::Environment);

    // Verify RAII drop automatically stops a session when it goes out of scope.
    let dropped_dir = {
        let ephemeral = da
            .session(&sessions_dir)
            .start()
            .expect("start ephemeral session");
        let path = ephemeral.session_dir();
        assert!(path.is_dir());
        path
    };
    assert!(
        !dropped_dir.exists(),
        "dropping LiveSession with auto_stop=true must clean up {}",
        dropped_dir.display()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn case_builder_to_yaml_round_trips_and_writes_redacted_failure_bundles() {
    let dir = temp_dir("to-yaml-and-bundle");
    let fail_dir = dir.join("failures");
    let secret = "bundle-secret-value-54321";

    let case = CaseBuilder::new("yaml round-trip case")
        .project("shop")
        .suite("api")
        .layer("service")
        .tag("smoke")
        .var("tenant", "acme")
        .step(
            StepBuilder::new("sample.echo", json!({ "tenant": "${tenant}" }))
                .retry(
                    RetryBuilder::new(2_000)
                        .interval_ms(20)
                        .until_eq("$.status", 200),
                )
                .expect_eq("$.status", 200)
                .expect_matches("$.order", json!({ "status": "paid" }))
                .save("order_id", "$.order.id"),
        )
        .finally(StepBuilder::new(
            "sample.echo",
            json!({ "cleanup": "${order_id}" }),
        ));

    let yaml = case.to_yaml().expect("render CaseBuilder to YAML");
    let da = Da::empty()
        .register_step(echo_step())
        .expect("register echo");
    let round_tripped = da.run_yaml(&yaml).expect("run rendered YAML");
    round_tripped.assert_passed();

    // Failing programmatic case writes a complete redacted failure bundle (`case.yaml`, `report.json`, `meta.json`).
    let fail_da = Da::empty()
        .register_step(echo_step())
        .expect("register echo")
        .secret_var("api_key", secret)
        .failure_bundles(&fail_dir);

    let failed = fail_da
        .run_case(
            CaseBuilder::new("failing bundle case").step(
                StepBuilder::new("sample.echo", json!({ "auth": "Bearer ${api_key}" }))
                    .expect_eq("$.echo.auth", "Bearer wrong"),
            ),
        )
        .expect("failing run");
    assert_eq!(failed.exit_code(), ExitCode::TestFailure);
    assert!(
        failed.report().expect("report").bundle_errors.is_empty(),
        "unexpected bundle errors: {:?}",
        failed.report().expect("report").bundle_errors
    );
    let bundle_path = failed.cases()[0]
        .bundle
        .as_ref()
        .expect("failure bundle path must be populated");
    for file in ["case.yaml", "report.json", "meta.json"] {
        let content = fs::read_to_string(bundle_path.join(file)).expect("read bundle file");
        assert!(
            !content.contains(secret),
            "secret leaked into bundle file {file}: {content}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn step_error_from_custom_step_maps_exit_code_cleanly() {
    let da = Da::empty()
        .register_step(StepDefinition {
            name: "sample.timeout",
            description: "Always times out.",
            args_schema: json!({"type": "object"}),
            validate: |_| Ok(()),
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: |_, _| {
                Err(StepError::Timeout(
                    "simulated deadline exceeded".to_string(),
                ))
            },
        })
        .expect("register timeout step");

    let result = da
        .run_case(CaseBuilder::new("timeout case").step(StepBuilder::action("sample.timeout")))
        .expect("run completes with timeout");
    assert_eq!(result.exit_code(), ExitCode::Timeout);
    let err = result.ensure_passed().expect_err("timeout must fail");
    assert_eq!(err.exit_code(), ExitCode::Timeout);
}

#[cfg(all(feature = "http", feature = "db"))]
#[test]
fn cross_layer_http_and_sqlite_with_record_and_offline_html_report() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use do_anything::sdk::{DbQueryStep, HttpStep};

    let dir = temp_dir("http-sqlite-html");
    let db_path = dir.join("orders.sqlite");
    let record_dir = dir.join("record");
    let html_path = dir.join("report.html");

    // Seed SQLite schema up front.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open sqlite db");
        conn.execute(
            "CREATE TABLE orders (id TEXT PRIMARY KEY, sku TEXT NOT NULL, qty INTEGER NOT NULL, status TEXT NOT NULL)",
            [],
        )
        .expect("create orders table");
    }

    // Minimal loopback HTTP server that inserts into SQLite on POST /orders.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback http server");
    let addr = listener.local_addr().expect("local addr");
    let server_db = db_path.clone();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let conn = rusqlite::Connection::open(&server_db).expect("server open sqlite");
            conn.execute(
                "INSERT INTO orders (id, sku, qty, status) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params!["ord-77", "book-1", 3_i64, "paid"],
            )
            .expect("insert order row");
            let body = r#"{"id":"ord-77","status":"paid"}"#;
            let response = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    let da = Da::new().expect("default registry").record(&record_dir);

    let result = da
        .run_case(
            CaseBuilder::new("checkout API persists paid order in SQLite")
                .base_dir(&dir)
                .var("base_url", format!("http://{addr}"))
                .step(
                    HttpStep::post("${base_url}/orders")
                        .header("X-Client", "rust-sdk")
                        .query("source", "test")
                        .json(json!({ "sku": "book-1", "qty": 3 }))
                        .timeout_ms(5_000)
                        .into_step()
                        .expect_eq("$.status", 201)
                        .expect_matches("$.body", json!({ "status": "paid" }))
                        .save("order_id", "$.body.id"),
                )
                .step(
                    DbQueryStep::new(
                        format!("sqlite:{}", db_path.to_string_lossy().replace('\\', "/")),
                        "SELECT id, sku, qty, status FROM orders WHERE id = ?",
                    )
                    .param("${order_id}")
                    .max_rows(10)
                    .timeout_ms(5_000)
                    .into_step()
                    .expect_eq("$.row_count", 1)
                    .expect_matches("$.rows[0]", json!({ "sku": "book-1", "status": "paid" }))
                    .expect_gt("$.rows[0].qty", 2),
                ),
        )
        .expect("cross-layer run");

    handle.join().expect("server thread");
    result.assert_passed();

    let summary = result
        .write_html_report(&html_path, false)
        .expect("render offline HTML report");
    assert_eq!(summary.cases, 1);
    assert_eq!(summary.passed, 1);
    let html = fs::read_to_string(&html_path).expect("read generated html");
    assert!(html.contains("checkout API persists paid order in SQLite"));

    // Reusing a non-empty record directory must fail fast with InvalidCase.
    let reused = da
        .run_case(
            CaseBuilder::new("reuse check")
                .step(StepBuilder::http_get(format!("http://{addr}/unused"))),
        )
        .expect_err("non-empty record dir must be refused");
    assert_eq!(reused.exit_code(), ExitCode::InvalidCase);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "redis")]
#[test]
fn redis_step_verifies_hash_against_loopback_mock_server() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use do_anything::sdk::RedisStep;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock redis");
    let addr = listener.local_addr().expect("mock redis addr");
    let handle = thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let Ok(mut writer) = stream.try_clone() else {
                return;
            };
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let Some(count) = line
                    .trim_end_matches(['\r', '\n'])
                    .strip_prefix('*')
                    .and_then(|s| s.parse::<usize>().ok())
                else {
                    break;
                };
                let mut parts = Vec::with_capacity(count);
                for _ in 0..count {
                    let mut len_line = String::new();
                    if reader.read_line(&mut len_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Some(len) = len_line
                        .trim_end_matches(['\r', '\n'])
                        .strip_prefix('$')
                        .and_then(|s| s.parse::<usize>().ok())
                    else {
                        return;
                    };
                    let mut buf = vec![0u8; len + 2];
                    if reader.read_exact(&mut buf).is_err() {
                        return;
                    }
                    parts.push(String::from_utf8_lossy(&buf[..len]).into_owned());
                }
                let name = parts
                    .first()
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_default();
                let reply: &[u8] = match name.as_str() {
                    "CLIENT" | "SELECT" => b"+OK\r\n",
                    "HELLO" => b"-ERR unknown command\r\n",
                    "HGETALL" => {
                        b"*4\r\n$6\r\nstatus\r\n$4\r\npaid\r\n$3\r\nsku\r\n$6\r\nbook-1\r\n"
                    }
                    _ => b"-ERR unexpected command\r\n",
                };
                if writer.write_all(reply).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        }
    });

    let da = Da::new().expect("registry with redis");
    let result = da
        .run_case(
            CaseBuilder::new("redis cache check").step(
                RedisStep::new(format!("redis://{addr}/0"), "HGETALL")
                    .arg("order:77")
                    .timeout_ms(5_000)
                    .into_step()
                    .expect_eq("$.type", "map")
                    .expect_matches("$.value", json!({ "status": "paid", "sku": "book-1" })),
            ),
        )
        .expect("run redis case");

    handle.join().expect("mock redis thread");
    result.assert_passed();
}

#[cfg(all(feature = "cli", feature = "fs"))]
#[test]
fn cli_step_and_fs_observer_run_in_process() {
    use do_anything::sdk::CliStep;

    let dir = temp_dir("cli-and-fs");
    let exe = std::env::current_exe().expect("current test binary");

    let da = Da::new().expect("default registry");
    let result = da
        .run_case(
            CaseBuilder::new("cli and fs observer")
                .observe_fs("workspace", dir.to_string_lossy().replace('\\', "/"))
                .step(
                    CliStep::new(exe.to_string_lossy().into_owned())
                        .arg("--list")
                        .arg("--exact")
                        .arg("sdk::cli_step_and_fs_observer_run_in_process")
                        .cwd(&dir)
                        .timeout_ms(10_000)
                        .into_step()
                        .expect_eq("$.exit_code", 0)
                        .expect_contains("$.stdout", "sdk::cli_step_and_fs_observer_run_in_process")
                        .expect_len("$.observed.workspace.created", 0),
                ),
        )
        .expect("run cli case");

    result.assert_passed();
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(any(
    feature = "http",
    feature = "cli",
    feature = "db",
    feature = "redis",
    feature = "proc",
    feature = "browser",
    feature = "android",
    feature = "desktop"
))]
#[test]
fn typed_step_builders_pass_preflight_validation_for_enabled_features() {
    let da = Da::new().expect("default registry");
    let mut case = CaseBuilder::new("typed builder schema check");

    #[cfg(feature = "http")]
    {
        use do_anything::sdk::HttpStep;
        case = case
            .step(HttpStep::get("http://127.0.0.1:8080/health").query("v", "1"))
            .step(StepBuilder::http_post("http://127.0.0.1:8080/items"));
    }

    #[cfg(feature = "cli")]
    {
        use do_anything::sdk::CliStep;
        case = case.step(CliStep::new("echo").arg("hello").env("K", "V"));
    }

    #[cfg(feature = "db")]
    {
        use do_anything::sdk::DbQueryStep;
        case = case.step(
            DbQueryStep::new("sqlite:test.db", "SELECT 1 WHERE 1 = ?")
                .param(1)
                .max_rows(5),
        );
    }

    #[cfg(feature = "redis")]
    {
        use do_anything::sdk::RedisStep;
        case = case.step(RedisStep::new("redis://127.0.0.1:6379/0", "GET").arg("k"));
    }

    #[cfg(feature = "proc")]
    {
        use do_anything::sdk::ProcStartStep;
        case = case
            .step(
                ProcStartStep::new("app")
                    .name("srv")
                    .ready_pattern("listening"),
            )
            .step(StepBuilder::proc_send("srv", "ping\n"))
            .step(StepBuilder::proc_wait_output("srv", "pong"))
            .step(StepBuilder::proc_stop("srv"));
    }

    #[cfg(feature = "browser")]
    {
        use do_anything::sdk::BrowserOpenStep;
        case = case
            .step(
                BrowserOpenStep::new("http://127.0.0.1:3000")
                    .headless(true)
                    .size(1280, 720),
            )
            .step(StepBuilder::browser_click_css("#submit"))
            .step(StepBuilder::browser_click_text("Submit"))
            .step(StepBuilder::browser_click_testid("submit-btn"))
            .step(StepBuilder::browser_click_role("button", "Submit"))
            .step(StepBuilder::browser_type_css("#email", "a@b.com"))
            .step(StepBuilder::browser_type_testid("email", "a@b.com"))
            .step(StepBuilder::browser_press("Enter"))
            .step(StepBuilder::browser_wait_css("#done"))
            .step(StepBuilder::browser_wait_text("Done"))
            .step(StepBuilder::browser_wait_url("/done"))
            .step(StepBuilder::browser_read_css("#done"))
            .step(StepBuilder::browser_read_testid("done"))
            .step(StepBuilder::browser_screenshot("shot.png"));
    }

    #[cfg(feature = "android")]
    {
        case = case
            .step(StepBuilder::android_launch("com.example.app"))
            .step(StepBuilder::android_tap(100, 200))
            .step(StepBuilder::android_tap_text("Login"))
            .step(StepBuilder::android_input_text("hello"))
            .step(StepBuilder::android_press("ENTER"))
            .step(StepBuilder::android_screenshot("shot.png"))
            .step(StepBuilder::android_stop("com.example.app"));
    }

    #[cfg(feature = "desktop")]
    {
        case = case
            .step(StepBuilder::desktop_launch("notepad.exe"))
            .step(StepBuilder::desktop_attach_executable("notepad.exe"))
            .step(StepBuilder::desktop_attach_title("Notepad"))
            .step(StepBuilder::desktop_click_name("Save"))
            .step(StepBuilder::desktop_type_name("Editor", "hello"))
            .step(StepBuilder::desktop_press("Ctrl+S"))
            .step(StepBuilder::desktop_wait_name("Save"))
            .step(StepBuilder::desktop_read_name("Editor"))
            .step(StepBuilder::desktop_screenshot("shot.png"));
    }

    let outcome = da.lint_case(case).expect("lint typed builders");
    assert!(
        outcome.is_ok(),
        "every typed builder must pass driver preflight validation; errors: {:?}",
        outcome.errors()
    );
}

#[cfg(not(any(
    feature = "http",
    feature = "cli",
    feature = "db",
    feature = "redis",
    feature = "proc",
    feature = "browser",
    feature = "android",
    feature = "desktop"
)))]
#[test]
fn typed_step_builders_pass_preflight_validation_for_enabled_features() {
    let custom = Da::empty()
        .register_step(echo_step())
        .expect("register echo");
    let outcome = custom
        .lint_case(CaseBuilder::new("minimal").step(StepBuilder::action("sample.echo")))
        .expect("lint custom");
    assert!(outcome.is_ok());
}
