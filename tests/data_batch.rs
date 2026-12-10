//! End-to-end tests for `--data` batch execution, PII redaction, and
//! `--checkpoint` / `--resume` durability.

#![allow(dead_code)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use support::TempDir;

#[cfg(feature = "http")]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(feature = "http")]
use std::net::TcpListener;
#[cfg(feature = "http")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "http")]
use std::sync::{Arc, Mutex};
#[cfg(feature = "http")]
use std::thread;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to execute da binary")
}

fn run_da_with_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(dir).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute da binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_str(&stdout(output)).unwrap_or_else(|error| {
        panic!(
            "stdout must be valid JSON: {error}\nstdout:\n{}\nstderr:\n{}",
            stdout(output),
            stderr(output)
        )
    })
}

fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let entries = fs::read_dir(dir).unwrap_or_else(|error| {
        panic!("failed to list {}: {error}", dir.display());
    });
    for entry in entries {
        let entry = entry.expect("read dir entry");
        let path = entry.path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            let bytes = fs::read(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
            files.push((path, bytes));
        }
    }
    files
}

#[test]
fn cli_flag_validation_rejects_invalid_data_and_checkpoint_combinations() {
    let dir = TempDir::new("data-cli-usage");
    let case_path = dir.write("empty.yaml", "name: Empty\nsteps: []\n");
    let data_path = dir.write("rows.csv", "id,email\n1,a@example.test\n");
    let case_str = case_path.to_str().expect("utf8");
    let data_str = data_path.to_str().expect("utf8");
    let ckpt_path = dir.path().join("ckpt.jsonl");
    let ckpt_str = ckpt_path.to_str().expect("utf8");

    let cases: &[(&[&str], &str)] = &[
        (&["run", case_str, "--secret-cols", "email"], "--data"),
        (&["run", case_str, "--no-auto-secret-cols"], "--data"),
        (&["run", case_str, "--row-key", "id"], "--data"),
        (&["run", case_str, "--checkpoint", ckpt_str], "--data"),
        (
            &["run", case_str, "--data", data_str, "--resume"],
            "--checkpoint",
        ),
        (
            &[
                "run",
                case_str,
                "--data",
                data_str,
                "--export-vars",
                "order_id",
            ],
            "--checkpoint",
        ),
        (
            &[
                "run",
                case_str,
                "--data",
                data_str,
                "--checkpoint",
                ckpt_str,
                "--repeat",
                "2",
            ],
            "--repeat",
        ),
        (
            &["run", case_str, "--data", data_str, "--secret-cols", ""],
            "--secret-cols",
        ),
        (
            &[
                "run",
                case_str,
                "--data",
                data_str,
                "--checkpoint",
                ckpt_str,
                "--export-vars",
                "a,,b",
            ],
            "--export-vars",
        ),
    ];

    for (args, expected_hint) in cases {
        let out = run_da(dir.path(), args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage exit 2 for {args:?}, got {:?}\nstderr: {}",
            out.status.code(),
            stderr(&out)
        );
        assert!(
            stderr(&out).contains(expected_hint),
            "expected `{expected_hint}` in stderr for {args:?}, got: {}",
            stderr(&out)
        );
    }

    // `da lint --output json` usage errors must stay machine-readable JSON.
    let lint_out = run_da(
        dir.path(),
        &["--output", "json", "lint", case_str, "--row-key", "id"],
    );
    assert_eq!(lint_out.status.code(), Some(2));
    let payload = json_stdout(&lint_out);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["kind"], "usage");
}

#[test]
fn lint_validates_dataset_errors_and_duplicate_secret_row_key_without_leaking() {
    let dir = TempDir::new("data-lint-errors");
    let case_path = dir.write("empty.yaml", "name: Empty\nsteps: []\n");
    let dup_csv = dir.write(
        "dup.csv",
        "email,plan\nsecret-dup-user@example.test,pro\nsecret-dup-user@example.test,starter\n",
    );
    let case_str = case_path.to_str().expect("utf8");

    let out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "lint",
            case_str,
            "--data",
            dup_csv.to_str().expect("utf8"),
            "--row-key",
            "email",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "duplicate --row-key must exit 3\nstdout: {}\nstderr: {}",
        stdout(&out),
        stderr(&out)
    );
    let payload = json_stdout(&out);
    assert_eq!(payload["ok"], false);
    let err_msg = payload["errors"][0]["message"]
        .as_str()
        .expect("error message string");
    assert!(
        err_msg.contains("duplicate `--row-key`"),
        "unexpected error: {err_msg}"
    );
    assert!(
        !stdout(&out).contains("secret-dup-user@example.test")
            && !stderr(&out).contains("secret-dup-user@example.test"),
        "secret duplicate row-key leaked into lint output!\nstdout: {}\nstderr: {}",
        stdout(&out),
        stderr(&out)
    );

    // Header-only CSV (0 data rows) must reject with exit 3.
    let empty_csv = dir.write("empty.csv", "email,plan\n");
    let empty_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "lint",
            case_str,
            "--data",
            empty_csv.to_str().expect("utf8"),
        ],
    );
    assert_eq!(empty_out.status.code(), Some(3));
    let empty_payload = json_stdout(&empty_out);
    assert_eq!(empty_payload["ok"], false);

    // Unsupported extension must reject with exit 3.
    let bad_ext = dir.write("rows.txt", "email\na@b.test\n");
    let ext_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "lint",
            case_str,
            "--data",
            bad_ext.to_str().expect("utf8"),
        ],
    );
    assert_eq!(ext_out.status.code(), Some(3));
}

#[cfg(feature = "http")]
struct MockBatchServer {
    base_url: String,
    received: Arc<Mutex<Vec<Value>>>,
    fail_row_tag: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(feature = "http")]
impl MockBatchServer {
    fn start(fail_row_tag: Option<&str>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock batch server");
        let port = listener.local_addr().expect("local addr").port();
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");

        let received = Arc::new(Mutex::new(Vec::new()));
        let fail_tag = Arc::new(Mutex::new(fail_row_tag.map(str::to_string)));
        let stop = Arc::new(AtomicBool::new(false));

        let received_bg = Arc::clone(&received);
        let fail_bg = Arc::clone(&fail_tag);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let received_conn = Arc::clone(&received_bg);
                        let fail_conn = Arc::clone(&fail_bg);
                        thread::spawn(move || handle_http_conn(stream, received_conn, fail_conn));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            received,
            fail_row_tag: fail_tag,
            stop,
            handle: Some(handle),
        }
    }

    fn set_fail_row_tag(&self, tag: Option<&str>) {
        *self.fail_row_tag.lock().expect("lock fail_row_tag") = tag.map(str::to_string);
    }

    fn received_requests(&self) -> Vec<Value> {
        self.received.lock().expect("lock received").clone()
    }

    fn clear_received(&self) {
        self.received.lock().expect("lock received").clear();
    }
}

#[cfg(feature = "http")]
impl Drop for MockBatchServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(feature = "http")]
fn handle_http_conn(
    mut stream: std::net::TcpStream,
    received: Arc<Mutex<Vec<Value>>>,
    fail_row_tag: Arc<Mutex<Option<String>>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone().expect("clone tcp stream"));
    let mut request_line = String::new();
    match reader.read_line(&mut request_line) {
        Ok(0) | Err(_) => return,
        Ok(_) => {}
    }

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = val.trim().parse::<usize>().unwrap_or(0);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }

    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    received.lock().expect("lock received").push(parsed.clone());

    let row_tag = parsed
        .get("row_tag")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let email = parsed.get("email").and_then(Value::as_str).unwrap_or("");
    let phone = parsed.get("phone").and_then(Value::as_str).unwrap_or("");
    let custom_id = parsed
        .get("custom_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let should_fail = fail_row_tag
        .lock()
        .expect("lock fail_row_tag")
        .as_deref()
        .is_some_and(|tag| tag == row_tag);

    let resp_json = serde_json::json!({
        "ok": !should_fail,
        "row_tag": row_tag,
        "order_id": format!("ORD-{row_tag}"),
        "auth_token": format!("tok-secret-{row_tag}"),
        "echo_email": email,
        "echo_phone": phone,
        "echo_custom_id": custom_id,
    })
    .to_string();

    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_json.len(),
        resp_json
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

#[cfg(feature = "http")]
#[test]
fn batch_run_supports_csv_jsonl_yaml_and_enforces_variable_precedence() {
    let server = MockBatchServer::start(None);
    let dir = TempDir::new("data-formats-precedence");

    let case_path = dir.write(
        "register.yaml",
        &format!(
            r#"name: Register
vars:
  plan: from-case
  env: from-case
  shared: from-case
  only_case: kept-case
steps:
  - http.request:
      method: POST
      url: "{}/register"
      json:
        row_tag: "${{row_tag}}"
        plan: "${{plan}}"
        env: "${{env}}"
        shared: "${{shared}}"
        only_case: "${{only_case}}"
        note: "${{note}}"
        raw_tpl: "${{raw_tpl}}"
    expect:
      - path: $.status
        equals: 200
      - path: $.body.ok
        equals: true
"#,
            server.base_url
        ),
    );
    let vars_file = dir.write(
        "overrides.yaml",
        "env: from-vars-file\nshared: from-vars-file\n",
    );

    // 1. RFC 4180 CSV with UTF-8 BOM, CRLF, quoted commas, escaped quotes, and literal `${env:...}`.
    let csv_bytes = "\u{FEFF}row_tag,plan,env,shared,note,raw_tpl\r\n\"r1\",\"from-csv\",\"from-csv\",\"from-csv\",\"hello, \"\"world\"\"\",\"${env:DA_DO_NOT_EXPAND}\"\r\n";
    let csv_path = dir.write("rows.csv", csv_bytes);

    // `da lint` fails without `--data` (missing `${row_tag}` etc.) and passes with `--data`.
    let lint_missing = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "lint",
            case_path.to_str().expect("utf8"),
        ],
    );
    assert_eq!(lint_missing.status.code(), Some(3));

    let lint_ok = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "lint",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
        ],
    );
    assert_eq!(
        lint_ok.status.code(),
        Some(0),
        "da lint --data should pass\nstdout: {}\nstderr: {}",
        stdout(&lint_ok),
        stderr(&lint_ok)
    );

    let csv_out = run_da_with_env(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--vars-file",
            vars_file.to_str().expect("utf8"),
            "--var",
            "env=from-cli",
            "--no-bundle",
        ],
        &[("DA_DO_NOT_EXPAND", "SHOULD_NEVER_APPEAR")],
    );
    assert_eq!(
        csv_out.status.code(),
        Some(0),
        "CSV batch run failed\nstdout: {}\nstderr: {}",
        stdout(&csv_out),
        stderr(&csv_out)
    );
    let csv_reqs = server.received_requests();
    assert_eq!(csv_reqs.len(), 1);
    assert_eq!(csv_reqs[0]["env"], "from-cli");
    assert_eq!(csv_reqs[0]["shared"], "from-vars-file");
    assert_eq!(csv_reqs[0]["plan"], "from-csv");
    assert_eq!(csv_reqs[0]["only_case"], "kept-case");
    assert_eq!(csv_reqs[0]["note"], "hello, \"world\"");
    assert_eq!(csv_reqs[0]["raw_tpl"], "${env:DA_DO_NOT_EXPAND}");

    // 2. JSONL dataset
    server.clear_received();
    let jsonl_path = dir.write(
        "rows.jsonl",
        "{\"row_tag\":\"j1\",\"plan\":\"jsonl-pro\",\"env\":\"from-jsonl\",\"shared\":\"from-jsonl\",\"note\":\"n1\",\"raw_tpl\":\"lit\"}\n{\"row_tag\":\"j2\",\"plan\":\"jsonl-team\",\"env\":\"from-jsonl\",\"shared\":\"from-jsonl\",\"note\":\"n2\",\"raw_tpl\":\"lit\"}\n",
    );
    let jsonl_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            jsonl_path.to_str().expect("utf8"),
            "--no-bundle",
        ],
    );
    assert_eq!(jsonl_out.status.code(), Some(0));
    let jsonl_payload = json_stdout(&jsonl_out);
    assert_eq!(jsonl_payload["summary"]["cases"], 2);
    assert_eq!(jsonl_payload["summary"]["cases_passed"], 2);
    assert_eq!(server.received_requests().len(), 2);

    // 3. YAML sequence dataset
    server.clear_received();
    let yaml_path = dir.write(
        "rows.yaml",
        "- row_tag: y1\n  plan: yaml-pro\n  env: from-yaml\n  shared: from-yaml\n  note: first\n  raw_tpl: lit\n- row_tag: y2\n  plan: yaml-team\n  env: from-yaml\n  shared: from-yaml\n  note: second\n  raw_tpl: lit\n",
    );
    let yaml_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            yaml_path.to_str().expect("utf8"),
            "--no-bundle",
        ],
    );
    assert_eq!(yaml_out.status.code(), Some(0));
    let yaml_payload = json_stdout(&yaml_out);
    assert_eq!(yaml_payload["summary"]["cases"], 2);
    assert_eq!(yaml_payload["summary"]["cases_passed"], 2);
}

#[cfg(feature = "http")]
#[test]
fn batch_checkpoint_resume_and_pii_redaction_end_to_end() {
    let server = MockBatchServer::start(Some("row2"));
    let dir = TempDir::new("data-checkpoint-pii");

    let case_path = dir.write(
        "signup.yaml",
        &format!(
            r#"name: Signup
steps:
  - http.request:
      method: POST
      url: "{}/register"
      json:
        row_tag: "${{row_tag}}"
        email: "${{email}}"
        phone: "${{phone}}"
        password: "${{password}}"
        custom_id: "${{custom_id}}"
        pin: "${{pin}}"
    save:
      order_id: $.body.order_id
      auth_token: $.body.auth_token
      echo_email: $.body.echo_email
      echo_phone: $.body.echo_phone
    expect:
      - path: $.status
        equals: 200
      - path: $.body.ok
        equals: true
"#,
            server.base_url
        ),
    );

    let csv_path = dir.write(
        "accounts.csv",
        concat!(
            "row_tag,email,phone,password,custom_id,pin\n",
            "row1,alice-pii@example.test,13800138001,P@ssAlice99!,CUST-SECRET-01,4829\n",
            "row2,bob-pii@example.test,13800138002,P@ssBob88!,CUST-SECRET-02,7391\n",
            "row3,carol-pii@example.test,13800138003,P@ssCarol77!,CUST-SECRET-03,6154\n",
        ),
    );
    let ckpt_path = dir.path().join("state").join("batch.jsonl");
    let summary_path = dir.path().join("summary.md");
    let bundle_dir = dir.path().join("bundles");

    // Run 1: row2 intentionally fails assertion while row1 & row3 pass.
    let run1 = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--secret-cols",
            "custom_id",
            "--row-key",
            "email",
            "--checkpoint",
            ckpt_path.to_str().expect("utf8"),
            "--export-vars",
            "order_id,auth_token,echo_email,echo_phone",
            "--summary-md",
            summary_path.to_str().expect("utf8"),
            "--bundle-dir",
            bundle_dir.to_str().expect("utf8"),
        ],
    );
    assert_eq!(
        run1.status.code(),
        Some(1),
        "Run 1 should fail on row2\nstdout: {}\nstderr: {}",
        stdout(&run1),
        stderr(&run1)
    );
    let payload1 = json_stdout(&run1);
    assert_eq!(payload1["summary"]["cases"], 3);
    assert_eq!(payload1["summary"]["cases_passed"], 2);
    assert_eq!(payload1["summary"]["cases_failed"], 1);
    assert!(
        payload1["summary"].get("skipped_resumed").is_none(),
        "skipped_resumed must be omitted when 0"
    );
    assert_eq!(server.received_requests().len(), 3);

    // Inspect checkpoint JSONL written immediately after Run 1.
    let ckpt_text1 = fs::read_to_string(&ckpt_path).expect("read checkpoint after Run 1");
    let lines1: Vec<Value> = ckpt_text1
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid checkpoint JSONL line"))
        .collect();
    assert_eq!(
        lines1.len(),
        3,
        "every executed row must emit a checkpoint entry"
    );
    assert_eq!(lines1[0]["status"], "passed");
    assert_eq!(lines1[1]["status"], "failed");
    assert_eq!(lines1[2]["status"], "passed");
    for (idx, entry) in lines1.iter().enumerate() {
        assert_eq!(
            entry["row_index"].as_u64(),
            Some((idx + 1) as u64),
            "row_index must stay an integer even with short secret PIN"
        );
        assert_eq!(entry["attempts"].as_u64(), Some(1));
        assert!(entry["duration_ms"].is_u64());
        assert!(
            entry.get("row_key").is_none(),
            "secret --row-key must never write plaintext row_key: {entry}"
        );
        let hash = entry["row_key_sha256"]
            .as_str()
            .expect("secret --row-key must write row_key_sha256");
        assert_eq!(hash.len(), 64);
        if entry["status"] == "passed" {
            let exports = entry["exports"]
                .as_object()
                .expect("passing row must include non-secret exports");
            assert_eq!(
                exports.get("order_id").and_then(Value::as_str),
                Some(format!("ORD-row{}", idx + 1).as_str())
            );
            assert!(
                !exports.contains_key("auth_token"),
                "secret-named export var must be omitted"
            );
            assert!(
                !exports.contains_key("echo_email") && !exports.contains_key("echo_phone"),
                "redacted/PII export vars must be omitted: {exports:?}"
            );
        } else {
            assert!(
                entry.get("exports").is_none(),
                "failed step does not save variables: {entry}"
            );
            assert!(
                entry["error"].as_str().is_some(),
                "failed row must record a redacted error summary: {entry}"
            );
        }
    }

    // Verify ZERO plaintext PII across stdout, stderr, summary.md, checkpoint JSONL, and every bundle file!
    let summary_text1 = fs::read_to_string(&summary_path).expect("read summary.md");
    let mut all_artifacts = format!(
        "{}\n{}\n{}\n{}",
        stdout(&run1),
        stderr(&run1),
        summary_text1,
        ckpt_text1
    );
    let bundle_files = files_under(&bundle_dir);
    assert!(
        !bundle_files.is_empty(),
        "failure bundle must exist for row2"
    );
    for (path, bytes) in bundle_files {
        all_artifacts.push('\n');
        all_artifacts.push_str(&path.to_string_lossy());
        all_artifacts.push('\n');
        all_artifacts.push_str(&String::from_utf8_lossy(&bytes));
    }
    for secret in [
        "alice-pii@example.test",
        "bob-pii@example.test",
        "carol-pii@example.test",
        "13800138001",
        "13800138002",
        "13800138003",
        "P@ssAlice99!",
        "P@ssBob88!",
        "P@ssCarol77!",
        "CUST-SECRET-01",
        "CUST-SECRET-02",
        "CUST-SECRET-03",
        "4829",
        "7391",
        "6154",
    ] {
        assert!(
            !all_artifacts.contains(secret),
            "plaintext PII `{secret}` leaked into Run 1 outputs/artifacts!"
        );
    }

    // Run 2: fix row2 on server and re-run with `--resume`. Only row2 should execute!
    server.clear_received();
    server.set_fail_row_tag(None);
    let run2 = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--secret-cols",
            "custom_id",
            "--row-key",
            "email",
            "--checkpoint",
            ckpt_path.to_str().expect("utf8"),
            "--resume",
            "--export-vars",
            "order_id,auth_token,echo_email",
            "--summary-md",
            summary_path.to_str().expect("utf8"),
            "--no-bundle",
        ],
    );
    assert_eq!(
        run2.status.code(),
        Some(0),
        "Run 2 --resume should succeed\nstdout: {}\nstderr: {}",
        stdout(&run2),
        stderr(&run2)
    );
    let payload2 = json_stdout(&run2);
    assert_eq!(payload2["ok"], true);
    assert_eq!(payload2["summary"]["cases"], 1);
    assert_eq!(payload2["summary"]["cases_passed"], 1);
    assert_eq!(payload2["summary"]["skipped_resumed"], 2);
    let reqs2 = server.received_requests();
    assert_eq!(reqs2.len(), 1, "only the previously failed row2 should run");
    assert_eq!(reqs2[0]["row_tag"], "row2");

    let ckpt_text2 = fs::read_to_string(&ckpt_path).expect("read checkpoint after Run 2");
    let lines2: Vec<Value> = ckpt_text2
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid checkpoint JSONL line"))
        .collect();
    assert_eq!(lines2.len(), 4, "Run 2 must append a 4th line for row2");
    assert_eq!(lines2[3]["row_index"], 2);
    assert_eq!(lines2[3]["status"], "passed");
    assert_eq!(lines2[3]["exports"]["order_id"], "ORD-row2");
    assert!(lines2[3]["exports"].get("auth_token").is_none());
    assert!(lines2[3]["exports"].get("echo_email").is_none());

    let summary_text2 = fs::read_to_string(&summary_path).expect("read summary.md after Run 2");
    assert!(
        summary_text2.contains("Skipped (resumed)"),
        "summary.md should report Skipped (resumed): {summary_text2}"
    );
    assert!(
        !summary_text2.contains("bob-pii@example.test"),
        "summary.md must not leak PII"
    );

    // Run 3: all rows are now passed -> `--resume` skips all 3 rows and exits 0!
    server.clear_received();
    let run3_json = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--secret-cols",
            "custom_id",
            "--row-key",
            "email",
            "--checkpoint",
            ckpt_path.to_str().expect("utf8"),
            "--resume",
            "--no-bundle",
        ],
    );
    assert_eq!(run3_json.status.code(), Some(0));
    let payload3 = json_stdout(&run3_json);
    assert_eq!(payload3["ok"], true);
    assert_eq!(payload3["summary"]["cases"], 0);
    assert_eq!(payload3["summary"]["skipped_resumed"], 3);
    assert!(server.received_requests().is_empty());

    let run3_text = run_da(
        dir.path(),
        &[
            "--output",
            "text",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--secret-cols",
            "custom_id",
            "--row-key",
            "email",
            "--checkpoint",
            ckpt_path.to_str().expect("utf8"),
            "--resume",
            "--no-bundle",
        ],
    );
    assert_eq!(run3_text.status.code(), Some(0));
    assert!(
        stdout(&run3_text).contains("3 skipped (resumed)"),
        "text summary should show resumed skips: {}",
        stdout(&run3_text)
    );
}

#[cfg(feature = "http")]
#[test]
fn no_auto_secret_cols_opts_out_while_keeping_explicit_secret_cols_redacted() {
    let server = MockBatchServer::start(None);
    let dir = TempDir::new("data-no-auto-secrets");

    let case_path = dir.write(
        "echo.yaml",
        &format!(
            r#"name: Echo
steps:
  - http.request:
      method: POST
      url: "{}/register"
      json:
        row_tag: "optout"
        email: "${{email}}"
        custom_id: "${{custom_id}}"
    expect:
      - path: $.body.ok
        equals: true
"#,
            server.base_url
        ),
    );
    let csv_path = dir.write(
        "rows.csv",
        "email,custom_id\nvisible-email@example.test,HIDDEN-CUSTOM-99\n",
    );

    let out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--no-auto-secret-cols",
            "--secret-cols",
            "custom_id",
            "--no-bundle",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let raw = stdout(&out);
    assert!(
        raw.contains("visible-email@example.test"),
        "expected email to remain visible with --no-auto-secret-cols, got: {raw}"
    );
    assert!(
        !raw.contains("HIDDEN-CUSTOM-99"),
        "explicit --secret-cols must still redact custom_id: {raw}"
    );
}

#[cfg(feature = "http")]
#[test]
fn workspace_mode_supports_data_batch_and_cli_over_data_over_workspace_precedence() {
    let server = MockBatchServer::start(None);
    let dir = TempDir::new("data-workspace-mode");

    let _case = dir.write(
        "cases/ws.yaml",
        &format!(
            r#"name: WsBatch
vars:
  env: from-case
  tier: from-case
steps:
  - http.request:
      method: POST
      url: "{}/register"
      json:
        row_tag: "${{row_tag}}"
        env: "${{env}}"
        tier: "${{tier}}"
    expect:
      - path: $.body.ok
        equals: true
"#,
            server.base_url
        ),
    );
    let cfg = dir.write(
        "da.yaml",
        r#"version: 1
defaults:
  vars:
    env: from-workspace
    tier: from-workspace
projects:
  batch:
    paths: ["cases"]
"#,
    );
    let data = dir.write(
        "rows.yaml",
        "- row_tag: w1\n  env: from-data\n  tier: from-data\n",
    );

    let out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--config",
            cfg.to_str().expect("utf8"),
            "--data",
            data.to_str().expect("utf8"),
            "--var",
            "env=from-cli",
            "--no-bundle",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "workspace batch run failed\nstdout: {}\nstderr: {}",
        stdout(&out),
        stderr(&out)
    );
    let reqs = server.received_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["env"], "from-cli");
    assert_eq!(reqs[0]["tier"], "from-data");
}

#[cfg(all(feature = "browser", feature = "cli"))]
#[test]
fn jobs_gt_1_with_shared_browser_open_profile_emits_stderr_warning_without_corrupting_json() {
    let dir = TempDir::new("data-parallel-profile-warn");
    let case_path = dir.write(
        "profile_case.yaml",
        &format!(
            r#"name: ProfileCase
steps:
  - cli.run:
      command: '{}'
      args: ["--version"]
    expect:
      - path: $.exit_code
        equals: 99
  - browser.open:
      url: "https://example.test"
      profile: "${{prof}}"
"#,
            da()
        ),
    );
    let shared_csv = dir.write("shared.csv", "prof\nwork_shared\nwork_shared\n");

    let shared_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            shared_csv.to_str().expect("utf8"),
            "--jobs",
            "2",
            "--no-bundle",
        ],
    );
    assert_eq!(shared_out.status.code(), Some(1));
    let payload = json_stdout(&shared_out);
    assert_eq!(payload["summary"]["cases"], 2);
    let err_text = stderr(&shared_out);
    assert!(
        err_text.contains("warning:")
            && err_text.contains("work_shared")
            && err_text.contains("--jobs 2"),
        "expected shared browser.open profile warning on stderr, got: {err_text}"
    );

    // Distinct per-row profiles under `--jobs 2` should NOT trigger the shared-profile warning.
    let distinct_csv = dir.write("distinct.csv", "prof\nwork_row_1\nwork_row_2\n");
    let distinct_out = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            distinct_csv.to_str().expect("utf8"),
            "--jobs",
            "2",
            "--no-bundle",
        ],
    );
    assert_eq!(distinct_out.status.code(), Some(1));
    assert!(
        !stderr(&distinct_out).contains("browser.open` profile"),
        "distinct per-row profiles should not emit shared-profile warning: {}",
        stderr(&distinct_out)
    );
}

#[cfg(feature = "http")]
#[test]
fn resume_skips_passed_rows_when_secret_matches_case_path_and_name_substring() {
    let server = MockBatchServer::start(None);
    let dir = TempDir::new("data-resume-redacted-case-id");

    // Both file path (`case1.yaml`) and case name (`Signup Step 1`) contain `"1"`,
    // which collides with row 1's auto-secret `pin = 1`.
    let case_path = dir.write(
        "case1.yaml",
        &format!(
            r#"name: Signup Step 1
steps:
  - http.request:
      method: POST
      url: "{}/register"
      json:
        row_tag: "${{id}}"
        pin: "${{pin}}"
    expect:
      - path: $.status
        equals: 200
      - path: $.body.ok
        equals: true
"#,
            server.base_url
        ),
    );
    let csv_path = dir.write("rows.csv", "id,pin\n100,1\n200,2\n\n");
    let ckpt_path = dir.path().join("ckpt.jsonl");

    let run1 = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--checkpoint",
            ckpt_path.to_str().expect("utf8"),
            "--no-bundle",
        ],
    );
    assert_eq!(run1.status.code(), Some(0));
    assert_eq!(server.received_requests().len(), 2);

    // Run 2 with `--resume` must skip BOTH already-passed rows (0 HTTP requests)!
    server.clear_received();
    let run2 = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            case_path.to_str().expect("utf8"),
            "--data",
            csv_path.to_str().expect("utf8"),
            "--checkpoint",
            ckpt_path.to_str().expect("utf8"),
            "--resume",
            "--no-bundle",
        ],
    );
    assert_eq!(
        run2.status.code(),
        Some(0),
        "Run 2 --resume failed\nstdout: {}\nstderr: {}",
        stdout(&run2),
        stderr(&run2)
    );
    assert!(
        server.received_requests().is_empty(),
        "already-passed rows must NOT be re-executed when secret matches case path/name"
    );
    let payload2 = json_stdout(&run2);
    assert_eq!(payload2["ok"], true);
    assert_eq!(payload2["summary"]["cases"], 0);
    // Note: `"2"` is registered as a secret PIN in this test, so JSON summary redacts `"2"` -> `"***"`,
    // while `--output text` / HTTP server call count / checkpoint file independently confirm 2 skipped.
    assert!(
        payload2["summary"].get("skipped_resumed").is_some(),
        "skipped_resumed must be present: {payload2}"
    );
}

#[cfg(feature = "http")]
#[test]
fn resume_stays_stable_across_cross_row_secret_edits_and_env_secret_row_key_collisions() {
    let server = MockBatchServer::start(None);
    let dir = TempDir::new("data-rowkey-secret-collisions");

    // --- Part 1: Cross-row secret collision edit across `--resume` ---
    let flow_path = dir.write(
        "flow.yaml",
        &format!(
            r#"name: Flow
steps:
  - http.request:
      method: POST
      url: "{}/register"
      json:
        row_tag: "${{id}}"
        password: "${{password}}"
    expect:
      - path: $.body.ok
        equals: true
"#,
            server.base_url
        ),
    );
    // Row 2's password equals Row 1's non-secret `--row-key id` ("u1").
    let csv_b = dir.write("rowsB.csv", "id,password\nu1,goodpass1\nu2,u1\n");
    let ckpt_b = dir.path().join("ckptB.jsonl");

    let run_b1 = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            flow_path.to_str().expect("utf8"),
            "--data",
            csv_b.to_str().expect("utf8"),
            "--row-key",
            "id",
            "--checkpoint",
            ckpt_b.to_str().expect("utf8"),
            "--no-bundle",
        ],
    );
    assert_eq!(run_b1.status.code(), Some(0));
    assert_eq!(server.received_requests().len(), 2);

    // Fix row 2's password so "u1" is no longer a secret in any row; `--resume` must STILL skip BOTH rows!
    fs::write(&csv_b, "id,password\nu1,goodpass1\nu2,goodpass2\n").expect("update rowsB.csv");
    server.clear_received();
    let run_b2 = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            flow_path.to_str().expect("utf8"),
            "--data",
            csv_b.to_str().expect("utf8"),
            "--row-key",
            "id",
            "--checkpoint",
            ckpt_b.to_str().expect("utf8"),
            "--resume",
            "--no-bundle",
        ],
    );
    assert_eq!(run_b2.status.code(), Some(0));
    let payload_b2 = json_stdout(&run_b2);
    assert_eq!(payload_b2["summary"]["cases"], 0);
    assert_eq!(payload_b2["summary"]["skipped_resumed"], 2);
    assert!(
        server.received_requests().is_empty(),
        "changing another row's secret must never cause already-passed rows to re-run"
    );

    // --- Part 2: `${env:...}` secret colliding with non-secret `--row-key` ---
    server.clear_received();
    server.set_fail_row_tag(Some("alpha_secret_key"));
    let env_case = dir.write(
        "envflow.yaml",
        &format!(
            r#"name: EnvFlow
steps:
  - http.request:
      method: POST
      url: "{}/register"
      json:
        row_tag: "${{id}}"
        env_tok: "${{env:DA_TEST_ENV_SECRET}}"
    expect:
      - path: $.body.ok
        equals: true
"#,
            server.base_url
        ),
    );
    let csv_c = dir.write("rowsC.csv", "id\nalpha_secret_key\nbeta_row\n");
    let ckpt_c = dir.path().join("ckptC.jsonl");
    let bundle_c = dir.path().join("bundlesC");

    // Run 1: row 1 ("alpha_secret_key") fails while colliding with `DA_TEST_ENV_SECRET`; row 2 passes.
    let run_c1 = run_da_with_env(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            env_case.to_str().expect("utf8"),
            "--data",
            csv_c.to_str().expect("utf8"),
            "--row-key",
            "id",
            "--checkpoint",
            ckpt_c.to_str().expect("utf8"),
            "--bundle-dir",
            bundle_c.to_str().expect("utf8"),
        ],
        &[("DA_TEST_ENV_SECRET", "alpha_secret_key")],
    );
    assert_eq!(run_c1.status.code(), Some(1));

    // Verify failure bundle paths and contents NEVER contain plaintext `alpha_secret_key`.
    let bundle_files = files_under(&bundle_c);
    assert!(
        !bundle_files.is_empty(),
        "failure bundle must be written for row 1"
    );
    for (path, bytes) in bundle_files {
        assert!(
            !path.to_string_lossy().contains("alpha_secret_key"),
            "env secret leaked into failure bundle directory/file name: {}",
            path.display()
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("alpha_secret_key"),
            "env secret leaked into failure bundle content: {}",
            path.display()
        );
    }

    // Verify checkpoint JSONL never writes `"row_key":"***"` and hashes row 1 via `row_key_sha256`.
    let ckpt_c_text = fs::read_to_string(&ckpt_c).expect("read ckptC");
    assert!(
        !ckpt_c_text.contains("alpha_secret_key") && !ckpt_c_text.contains("\"row_key\":\"***\""),
        "checkpoint leaked secret or wrote marker key: {ckpt_c_text}"
    );
    let c_lines: Vec<Value> = ckpt_c_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid ckptC jsonl"))
        .collect();
    assert_eq!(c_lines.len(), 2);
    assert!(c_lines[0].get("row_key").is_none());
    assert_eq!(
        c_lines[0]["row_key_sha256"].as_str().map(str::len),
        Some(64)
    );
    assert_eq!(c_lines[1]["row_key"], "beta_row");

    // Run 2: fix row 1 on server -> `--resume` executes ONLY row 1 and records passed `row_key_sha256`.
    server.clear_received();
    server.set_fail_row_tag(None);
    let run_c2 = run_da_with_env(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            env_case.to_str().expect("utf8"),
            "--data",
            csv_c.to_str().expect("utf8"),
            "--row-key",
            "id",
            "--checkpoint",
            ckpt_c.to_str().expect("utf8"),
            "--resume",
            "--no-bundle",
        ],
        &[("DA_TEST_ENV_SECRET", "alpha_secret_key")],
    );
    assert_eq!(run_c2.status.code(), Some(0));
    let payload_c2 = json_stdout(&run_c2);
    assert_eq!(payload_c2["summary"]["cases"], 1);
    assert_eq!(payload_c2["summary"]["skipped_resumed"], 1);
    assert_eq!(server.received_requests().len(), 1);
    assert_eq!(server.received_requests()[0]["row_tag"], "alpha_secret_key");

    // Run 3: rotate `DA_TEST_ENV_SECRET` so row 1 is no longer colliding -> `--resume` must STILL skip BOTH rows!
    server.clear_received();
    let run_c3 = run_da_with_env(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            env_case.to_str().expect("utf8"),
            "--data",
            csv_c.to_str().expect("utf8"),
            "--row-key",
            "id",
            "--checkpoint",
            ckpt_c.to_str().expect("utf8"),
            "--resume",
            "--no-bundle",
        ],
        &[("DA_TEST_ENV_SECRET", "rotated_other_secret")],
    );
    assert_eq!(run_c3.status.code(), Some(0));
    let payload_c3 = json_stdout(&run_c3);
    assert_eq!(payload_c3["summary"]["cases"], 0);
    assert_eq!(payload_c3["summary"]["skipped_resumed"], 2);
    assert!(server.received_requests().is_empty());
}
