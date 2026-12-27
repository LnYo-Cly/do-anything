#![cfg(feature = "android")]

//! Tests for the `android.*` steps.
//!
//! The schema, lint, missing-adb and deadline tests need no device, so they run
//! on every machine: a missing adb binary must be an error rather than a skip,
//! the message must name the setting the user can change, and a step that
//! outlives its deadline must be killed and reported. The deadline tests point
//! `DA_ADB` at a script that waits instead of answering, because only a program
//! that never answers can prove a deadline. The tests that drive a device are
//! gated on `DA_TEST_ANDROID`: when the device cannot be reached they print why
//! and skip, and with `DA_TEST_ANDROID=1` they fail instead, which is what the
//! device job sets.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::support::TempDir;
use serde_json::{Value, json};

/// The binary under test, as an absolute path.
fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

/// Removes the device variables an operator may have exported.
///
/// A test that brings its own adb and its own device list must not inherit the
/// serial, the adb path or the device gate from the shell that runs the suite,
/// or the same test passes on CI and fails on a machine that drives a device.
fn without_device_env(command: &mut Command) -> &mut Command {
    command
        .env_remove("DA_ADB")
        .env_remove("DA_ANDROID_SERIAL")
        .env_remove("DA_TEST_ANDROID")
}

/// Runs the binary with `dir` as its working directory.
///
/// Device tests rely on the operator's `DA_ANDROID_SERIAL` and `DA_ADB`, so this
/// helper inherits the environment; a test that brings its own adb uses
/// [`run_da_with_env`], which clears those variables first.
fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run the da binary")
}

/// Runs the binary with extra environment variables.
fn run_da_with_env(dir: &Path, args: &[&str], envs: &[(&str, String)]) -> Output {
    let mut command = Command::new(da());
    command.current_dir(dir).args(args);
    without_device_env(&mut command);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().expect("failed to run the da binary")
}

fn exit_code(output: &Output) -> Option<i32> {
    output.status.code()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths must be valid UTF-8")
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout must contain exactly one JSON value")
}

/// Writes a diagnostic without a print macro.
///
/// The project denies `print_stderr` because a print macro panics when the
/// reader closed the pipe; the skip message must not replace the test result.
fn note(message: &str) {
    use std::io::Write;
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{message}");
}

/// Writes a fake adb that runs `unix` or `windows` instead of talking to a
/// device.
///
/// A script is the only way to hold an adb command open without a device: the
/// real binary either answers in milliseconds or fails at once, and both hide
/// the deadline. The platform decides how a text file becomes a program `da` can
/// start — a `#!/bin/sh` script on Unix, a `.cmd` on Windows — but never what the
/// test asserts, because both scripts do the same thing.
fn fake_adb(dir: &TempDir, name: &str, unix: &str, windows: &str) -> String {
    let (file, contents) = if cfg!(windows) {
        (format!("{name}.cmd"), windows.replace('\n', "\r\n"))
    } else {
        (name.to_string(), format!("#!/bin/sh\n{unix}"))
    };
    let path = dir.write(&file, &contents);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&path)
            .expect("the fake adb must be readable")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("the fake adb must be executable");
    }
    path_str(&path).to_string()
}

/// Waits for a fake adb's descendant marker, and says how long it took.
fn wait_for_marker(marker: &Path, started: Instant, limit: Duration) -> Duration {
    while !marker.is_file() {
        assert!(
            started.elapsed() < limit,
            "the unchallenged fake adb must write {} before the calibration times out",
            marker.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    started.elapsed()
}

/// Runs a program, waiting out a transient "text file busy".
///
/// Linux refuses to execute a file that any process still has open for writing,
/// and a test writes its fake adb moments before running it, so the first exec
/// can lose a race with the write it just finished. The condition clears within
/// milliseconds; anything else is a real failure.
fn run_settled(command: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    let mut delay = Duration::from_millis(10);
    for attempt in 0..40 {
        match command.status() {
            Ok(status) => return Ok(status),
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 39 =>
            {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the loop returns on the last attempt")
}

/// Removes a file, waiting out a transient sharing violation while the child
/// process that just created it closes its write handle on Windows.
fn remove_settled(path: &Path) -> std::io::Result<()> {
    let mut delay = Duration::from_millis(10);
    for attempt in 0..40 {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error)
                if cfg!(windows)
                    && attempt < 39
                    && matches!(error.raw_os_error(), Some(5 | 32)) =>
            {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the loop returns on the last attempt")
}

/// Times one positive-control run of a fake adb, including its descendant.
fn calibrate_fake_adb(adb: &str, marker: &Path) -> Duration {
    let started = Instant::now();
    let status = run_settled(
        Command::new(adb)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .expect("the fake adb must run outside da as well");
    assert!(
        status.success(),
        "the fake adb must finish when nothing kills it: {status}"
    );
    let natural = wait_for_marker(marker, started, Duration::from_secs(8));
    assert!(
        natural > Duration::from_millis(700),
        "the fake adb must outlive the 400 ms deadline: {natural:?}"
    );
    remove_settled(marker).expect("the calibration marker must be removable");
    // The child has written the marker; give it a moment to leave the pipes.
    std::thread::sleep(Duration::from_millis(100));
    natural
}

/// Counts the fake adb invocations the driver made.
fn adb_call_count(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_else(|error| panic!("the fake adb call log must be readable: {error}"))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// The path an error names after `kind` between backticks, for example
/// `screenshot \``.
fn named_path(message: &str, kind: &str) -> Option<PathBuf> {
    let start = message.find(kind)? + kind.len();
    let rest = &message[start..];
    let end = rest.find('`')?;
    Some(PathBuf::from(&rest[..end]))
}

/// Serializes the tests that drive the device: one case at a time keeps several
/// cases from interleaving taps and dumps on one screen.
static ANDROID_TESTS: Mutex<()> = Mutex::new(());

/// Whether a device answers, probed once per test process.
fn device_ready() -> bool {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    match READY.get_or_init(probe_device) {
        Ok(()) => true,
        Err(message) => {
            if std::env::var("DA_TEST_ANDROID").as_deref() == Ok("1") {
                panic!("DA_TEST_ANDROID=1 requires a reachable Android device: {message}");
            }
            note(&format!(
                "skipping android device test: {message}; set DA_TEST_ANDROID=1 to fail instead of skipping"
            ));
            false
        }
    }
}

/// Takes the device-test lock, or returns `None` when no device is reachable.
fn device_test() -> Option<MutexGuard<'static, ()>> {
    if !device_ready() {
        return None;
    }
    Some(
        ANDROID_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

/// Dumps the hierarchy once, so a missing adb or device is reported before any
/// test body runs.
fn probe_device() -> Result<(), String> {
    let dir = TempDir::new("android-probe");
    let case = dir.write(
        "probe.yaml",
        "name: android probe\nsteps:\n  - android.dump: {}\n",
    );
    let output = run_da_in(
        dir.path(),
        &["--output", "json", "run", path_str(&case), "--no-bundle"],
    );
    if exit_code(&output) == Some(0) {
        return Ok(());
    }
    let detail = serde_json::from_slice::<Value>(&output.stdout)
        .ok()
        .and_then(|value| {
            value["cases"][0]["error"]["message"]
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("{}{}", stdout(&output), stderr(&output)));
    Err(format!("exit {:?}: {detail}", exit_code(&output)))
}

/// Runs a case that must pass and returns the parsed report.
fn run_passing_case(dir: &TempDir, name: &str, case: &str) -> Value {
    let path = dir.write(name, case);
    let output = run_da_in(
        dir.path(),
        &["--output", "json", "run", path_str(&path), "--no-bundle"],
    );
    assert_eq!(
        exit_code(&output),
        Some(0),
        "the case `{name}` must pass\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    json_stdout(&output)
}

/// The steps of the only case a report carries.
fn steps(report: &Value) -> &Vec<Value> {
    report["cases"][0]["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("the report must carry the steps: {report}"))
}

/// The nodes a dump step returned.
fn nodes(step: &Value) -> &Vec<Value> {
    step["result"]["nodes"]
        .as_array()
        .unwrap_or_else(|| panic!("a dump must return nodes: {step}"))
}

/// How long a step took, in milliseconds, as the report records it.
fn duration_ms(step: &Value) -> u64 {
    step["duration_ms"]
        .as_u64()
        .unwrap_or_else(|| panic!("every step carries its duration: {step}"))
}

/// A text or resource id that names exactly one node of `nodes`, with its centre.
///
/// A dump is the only place a device tells a case which target it can resolve,
/// so the device tests ask the same question a case author would.
fn unique_target(nodes: &[Value]) -> Option<(String, String, i64, i64)> {
    for field in ["text", "resource_id"] {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for node in nodes {
            let Some(value) = node[field].as_str() else {
                continue;
            };
            if value.trim().is_empty() {
                continue;
            }
            match counts.iter_mut().find(|(seen, _)| seen == value) {
                Some((_, count)) => *count += 1,
                None => counts.push((value.to_string(), 1)),
            }
        }
        for (value, count) in counts {
            if count != 1 {
                continue;
            }
            let Some(node) = nodes
                .iter()
                .find(|node| node[field].as_str() == Some(value.as_str()))
            else {
                continue;
            };
            let (Some(x), Some(y)) = (node["center"]["x"].as_i64(), node["center"]["y"].as_i64())
            else {
                continue;
            };
            return Some((field.to_string(), value, x, y));
        }
    }
    None
}

#[test]
fn the_schema_describes_every_android_step() {
    let work = TempDir::new("android-schema");
    let output = run_da_in(work.path(), &["--output", "json", "schema"]);
    assert_eq!(
        exit_code(&output),
        Some(0),
        "`da schema` must exit 0, stderr: {:?}",
        stderr(&output)
    );
    let schema = json_stdout(&output);
    let branches = schema["properties"]["steps"]["items"]["oneOf"]
        .as_array()
        .unwrap_or_else(|| panic!("the step schema must be a oneOf: {schema}"));

    for name in [
        "android.launch",
        "android.tap",
        "android.input_text",
        "android.screenshot",
        "android.dump",
        "android.tap_on",
        "android.swipe",
        "android.press",
        "android.read",
        "android.wait",
        "android.devices",
        "android.stop",
        "android.clear",
        "android.forward",
        "android.long_press",
    ] {
        let definition = &schema["$defs"][name];
        assert_eq!(
            definition["type"], "object",
            "`{name}` must be a step definition: {definition}"
        );
        assert!(
            definition["description"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "`{name}` must keep its description: {definition}"
        );
        let reference = format!("#/$defs/{name}");
        assert!(
            branches.iter().any(|branch| {
                branch["properties"][name]["$ref"].as_str() == Some(reference.as_str())
            }),
            "the steps schema must reference `{name}`: {branches:?}"
        );
    }

    assert_eq!(
        schema["$defs"]["android.tap"]["properties"]["x"]["minimum"], 0,
        "a pixel is never negative: {}",
        schema["$defs"]["android.tap"]
    );
    let input_method_schema = &schema["$defs"]["android.input_text"]["properties"]["method"];
    let input_method_text = input_method_schema.to_string();
    for expected in ["\"auto\"", "\"input\"", "\"adb_keyboard\"", "\"clipboard\""] {
        assert!(
            input_method_text.contains(expected),
            "android.input_text method schema must declare {expected}: {input_method_schema}"
        );
    }
    for (step_name, expected_branches) in [
        ("android.tap_on", 7usize),
        ("android.read", 7usize),
        ("android.wait", 8usize),
    ] {
        let def = &schema["$defs"][step_name];
        let one_of = def["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("`{step_name}` must declare oneOf: {def}"));
        assert_eq!(
            one_of.len(),
            expected_branches,
            "`{step_name}` oneOf branches: {one_of:?}"
        );
        for key in [
            "text",
            "contains",
            "resource_id",
            "content_desc",
            "class",
            "image",
            "ocr",
        ] {
            assert!(
                one_of.iter().any(|b| b["required"] == json!([key])),
                "`{step_name}` oneOf must include `{key}` branch: {one_of:?}"
            );
        }
        assert!(def["properties"]["image"].is_object());
        assert!(def["properties"]["ocr"].is_object());
    }
    assert!(
        schema["$defs"]["android.wait"]["oneOf"]
            .as_array()
            .expect("android.wait oneOf")
            .iter()
            .any(|b| b["required"] == json!(["ms"])),
        "android.wait must include `ms` branch: {}",
        schema["$defs"]["android.wait"]
    );
}

#[test]
fn lint_accepts_a_case_that_uses_the_android_steps() {
    let work = TempDir::new("android-lint-ok");
    let case = work.write(
        "device.yaml",
        r#"name: Android surface
steps:
  - android.launch:
      package: com.android.settings
  - android.tap:
      x: 360
      "y": 640
  - android.swipe:
      from_x: 360
      from_y: 900
      to_x: 360
      to_y: 300
      duration_ms: 250
  - android.press:
      key: back
  - android.input_text:
      text: hello world
  - android.screenshot:
      path: screens/device.png
  - android.dump:
      content_desc: Search settings
  - android.tap_on:
      resource_id: com.android.settings:id/search_bar
  - android.tap_on:
      class: EditText
      nth: 0
  - android.tap_on:
      text: Add to Cart
      class: Button
      nth: 1
  - android.wait:
      contains: Result
      state: present
      poll_ms: 200
  - android.read:
      contains: Result
      nth: 0
"#,
    );
    let output = run_da_in(work.path(), &["lint", path_str(&case)]);
    assert_eq!(
        exit_code(&output),
        Some(0),
        "`da lint` must accept the case, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
}

#[test]
fn lint_refuses_an_argument_the_device_could_not_act_on() {
    let work = TempDir::new("android-lint-bad");
    let case = work.write(
        "bad.yaml",
        "name: Android bad tap\nsteps:\n  - android.tap:\n      x: -1\n      y: 640\n",
    );
    let output = run_da_in(work.path(), &["lint", path_str(&case)]);
    assert_eq!(
        exit_code(&output),
        Some(3),
        "an invalid step argument is an invalid case, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let text = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        text.contains("android.tap"),
        "the message must name the step: {text}"
    );
    assert!(
        text.contains("invalid arguments"),
        "the message must say what is wrong: {text}"
    );
}

#[test]
fn lint_refuses_a_deadline_that_cannot_work() {
    let work = TempDir::new("android-lint-deadline");
    for (timeout, expected) in [("0", "must be at least 1"), ("600001", "must be at most")] {
        let case = work.write(
            &format!("deadline-{timeout}.yaml"),
            &format!(
                "name: Android deadline out of range\nsteps:\n  - android.tap:\n      x: 1\n      \"y\": 2\n      timeout_ms: {timeout}\n"
            ),
        );
        let output = run_da_in(work.path(), &["lint", path_str(&case)]);
        assert_eq!(
            exit_code(&output),
            Some(3),
            "a deadline of {timeout} ms is an invalid case, stdout:\n{}\nstderr:\n{}",
            stdout(&output),
            stderr(&output)
        );
        let text = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            text.contains("timeout_ms"),
            "the message must name the argument: {text}"
        );
        assert!(
            text.contains(expected),
            "the message must give the bound: {text}"
        );
    }
}

#[test]
fn an_unquoted_y_key_stays_a_coordinate() {
    let work = TempDir::new("android-lint-y");
    // The case format keeps argument keys as text, so an unquoted `y` is the
    // coordinate rather than the YAML 1.1 boolean; this test pins that a case
    // written the natural way lints and validates.
    let case = work.write(
        "unquoted.yaml",
        "name: Android unquoted y
steps:
  - android.tap:
      x: 360
      y: 640
",
    );
    let output = run_da_in(work.path(), &["lint", path_str(&case)]);
    assert_eq!(
        exit_code(&output),
        Some(0),
        "an unquoted y must be a coordinate, stdout:
{}
stderr:
{}",
        stdout(&output),
        stderr(&output)
    );
    let text = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        !text.contains("boolean"),
        "nothing may read the coordinate key as a boolean: {text}"
    );
}

#[test]
fn a_case_without_adb_fails_instead_of_skipping() {
    let work = TempDir::new("android-no-adb");
    let case = work.write(
        "tap.yaml",
        "name: Android tap without adb\nsteps:\n  - android.tap:\n      x: 1\n      \"y\": 2\n",
    );
    let missing = work.path().join("no-such-adb");
    let output = run_da_with_env(
        work.path(),
        &["--output", "json", "run", path_str(&case), "--no-bundle"],
        &[("DA_ADB", path_str(&missing).to_string())],
    );

    assert_eq!(
        exit_code(&output),
        Some(4),
        "a missing adb binary is an environment failure, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    assert_eq!(
        report["cases"][0]["status"], "error",
        "the case must error rather than skip: {report}"
    );
    let message = report["cases"][0]["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("the case must carry an error: {report}"));
    assert!(message.contains("could not run adb"), "got: {message}");
    assert!(message.contains("DA_ADB"), "got: {message}");
    assert!(
        message.contains("adb executable"),
        "the message must say what to set: {message}"
    );
    assert!(
        !message.contains("no-such-adb"),
        "the configured path must not leak into the output: {message}"
    );
}

#[test]
fn a_step_that_outlives_its_deadline_is_killed_and_named() {
    let work = TempDir::new("android-deadline");
    // The fake adb logs every invocation, then starts a descendant that holds
    // the output pipes and writes the marker only after its own two-second wait.
    // A direct-child kill leaves that descendant alive; killing nothing at all
    // makes it write the marker. This is the positive control for both the
    // deadline and the process-tree kill.
    let marker = work.path().join("survived.txt");
    let marker_text = path_str(&marker).to_string();
    let call_log = work.path().join("adb-calls.log");
    let call_log_text = path_str(&call_log).to_string();
    let child = fake_adb(
        &work,
        "slow-child",
        &format!("sleep 2\necho survived > '{marker_text}'\n"),
        &format!(
            "@echo off\nsetlocal\nfor /l %%i in (1,1,2200000) do @rem\necho survived> \"{marker_text}\"\n"
        ),
    );
    let adb = fake_adb(
        &work,
        "slow-adb",
        &format!("printf 'call\\n' >> '{call_log_text}'\n'{child}' &\nwait\n"),
        &format!(
            "@echo off\nsetlocal\necho call>> \"{call_log_text}\"\nstart \"\" /b \"{child}\"\nfor /l %%i in (1,1,2200000) do @rem\n"
        ),
    );

    let natural = calibrate_fake_adb(&adb, &marker);
    std::fs::remove_file(&call_log).expect("the calibration call log must be removable");

    let case = work.write(
        "slow.yaml",
        "name: Android step against a device that never answers\nsteps:\n  - android.tap:\n      x: 1\n      \"y\": 2\n      timeout_ms: 400\n",
    );

    let started = Instant::now();
    let output = run_da_with_env(
        work.path(),
        &["--output", "json", "run", path_str(&case), "--no-bundle"],
        &[("DA_ADB", adb.clone())],
    );
    let elapsed = started.elapsed();
    assert_eq!(
        adb_call_count(&call_log),
        1,
        "a timed-out step must not ask adb a second time for evidence"
    );

    assert_eq!(
        exit_code(&output),
        Some(5),
        "a missed deadline is a timeout, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let message = report["cases"][0]["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("the case must carry the deadline: {report}"));
    assert!(
        message.contains("`android.tap`"),
        "the step must be named: {message}"
    );
    assert!(
        message.contains("400 ms"),
        "the deadline must be named: {message}"
    );
    assert!(
        message.contains("`adb shell input tap 1 2`"),
        "the command must be named: {message}"
    );
    assert!(
        message.contains("timeout_ms"),
        "the message must say what to raise: {message}"
    );
    assert!(
        !message.contains(&adb) && !message.contains("slow-adb"),
        "the adb path must not leak into the error: {message}"
    );

    let killed = message
        .split("was killed after ")
        .nth(1)
        .and_then(|rest| rest.split(" ms").next())
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("the error must say when the command was killed: {message}"));
    assert!(
        killed >= 400,
        "no command can be killed before its 400 ms deadline: {killed} ms"
    );
    assert!(
        killed < natural.as_millis() as u64,
        "the kill must come before the work would have finished: killed after {killed} ms, the work takes {natural:?}"
    );
    assert!(
        elapsed < Duration::from_millis(2_000),
        "one 400 ms deadline plus one bounded drain must finish well before the fake adb would have: {elapsed:?}"
    );
    assert!(
        elapsed < natural + Duration::from_secs(1),
        "the run must end before the fake adb would have: {elapsed:?} against {natural:?}"
    );

    // Wait past the time the work would have taken. A descendant that survived
    // the tree kill writes its marker in this window; nothing else can write it.
    if let Some(remaining) = (natural + Duration::from_secs(1)).checked_sub(started.elapsed()) {
        std::thread::sleep(remaining);
    }
    assert_eq!(
        adb_call_count(&call_log),
        1,
        "a timed-out step must not ask adb a second time for evidence"
    );
    assert!(
        !marker.exists(),
        "the killed adb tree must not outlive the step and write {}",
        marker.display()
    );
    let written: Vec<String> = std::fs::read_dir(work.path())
        .expect("the case directory must be readable")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("android-failure-"))
        .collect();
    assert!(
        written.is_empty(),
        "a timed-out command must not write failure evidence: {written:?}"
    );
    note(&format!(
        "android.tap was killed after {killed} ms of its 400 ms deadline; the fake adb takes {natural:?} when nothing kills it and the run took {elapsed:?}"
    ));
}

#[test]
fn a_timed_out_input_text_error_keeps_the_command_without_the_typed_value() {
    const TEXT_ENV: &str = "DA_ANDROID_TEST_TYPED_TEXT";
    // A synthetic test value: spaces and an apostrophe take the two escaping
    // paths that make an exact `Secrets::redact` match impossible.
    let text = "hunter two'o clock";
    let work = TempDir::new("android-input-timeout");
    let marker = work.path().join("survived.txt");
    let marker_text = path_str(&marker).to_string();
    let adb = fake_adb(
        &work,
        "slow-text-adb",
        &format!("sleep 2\necho survived > '{marker_text}'\n"),
        &format!(
            "setlocal\nfor /l %%i in (1,1,2200000) do @rem\necho survived> \"{marker_text}\"\n"
        ),
    );
    let natural = calibrate_fake_adb(&adb, &marker);
    let case = work.write(
        "slow-text.yaml",
        &format!(
            "name: Android typed text times out\nsteps:\n  - android.input_text:\n      text: \"${{env:{TEXT_ENV}}}\"\n      timeout_ms: 400\n"
        ),
    );

    let output = run_da_with_env(
        work.path(),
        &["--output", "json", "run", path_str(&case), "--no-bundle"],
        &[("DA_ADB", adb.clone()), (TEXT_ENV, text.to_string())],
    );

    assert_eq!(
        exit_code(&output),
        Some(5),
        "a missed deadline is a timeout, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let message = report["cases"][0]["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("the case must carry the deadline: {report}"));
    assert!(
        message.contains("`android.input_text`"),
        "the step must be named: {message}"
    );
    assert!(
        message.contains("`adb shell input text <redacted>`"),
        "the command identity must remain without echoing its argument: {message}"
    );
    assert!(
        !message.contains(text),
        "the typed text must not reach the timeout error: {message}"
    );
    assert!(
        !message.contains("hunter%stwo") && !message.contains("o%sclock"),
        "the space-escaped typed text must not reach the timeout error: {message}"
    );
    assert!(
        !message.contains("'\\''"),
        "the shell-escaped apostrophe must not reach the timeout error: {message}"
    );
    assert!(
        !message.contains(&adb),
        "the adb path must not leak into the error: {message}"
    );
    let written: Vec<String> = std::fs::read_dir(work.path())
        .expect("the case directory must be readable")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("android-failure-"))
        .collect();
    assert!(
        written.is_empty(),
        "a timed-out command must not write failure evidence: {written:?}"
    );
    note(&format!(
        "android.input_text timed out after 400 ms against a fake adb that takes {natural:?}; the error kept the command identity without the typed value"
    ));
}

#[test]
fn an_execution_failure_still_records_the_screen_and_the_tree_with_a_fake_adb() {
    let work = TempDir::new("android-evidence-fake");
    let png_source = work.path().join("screen.bin");
    let xml_source = work.write(
        "tree.xml",
        "<hierarchy><node text=\"Save\" resource-id=\"save\"/></hierarchy>",
    );
    std::fs::write(&png_source, b"\x89PNG\r\n\x1a\n").expect("the PNG fixture must be writable");
    let png_text = path_str(&png_source).to_string();
    let xml_text = path_str(&xml_source).to_string();
    let adb = fake_adb(
        &work,
        "evidence-adb",
        &format!(
            r#"case "$*" in
  *"shell input tap"*) echo "error: tap failed" >&2; exit 1 ;;
  *devices*) printf 'List of devices attached\nemulator-5554\tdevice\n'; exit 0 ;;
  *"exec-out screencap -p"*) cat '{png_text}'; exit 0 ;;
  *"shell uiautomator dump"*) printf 'UI hierarchy dumped to: /data/local/tmp/da.xml\n'; exit 0 ;;
  *"exec-out cat"*) cat '{xml_text}'; exit 0 ;;
  *"shell rm -f"*) exit 0 ;;
  *) echo "unexpected adb arguments: $*" >&2; exit 2 ;;
esac
"#
        ),
        &format!(
            r#"@echo off
setlocal
set "ALL=%*"
if not "%ALL%"=="%ALL:shell input tap=%" goto tap_fail
if not "%ALL%"=="%ALL:devices=%" goto devices
if not "%ALL%"=="%ALL:exec-out screencap -p=%" goto screenshot
if not "%ALL%"=="%ALL:shell uiautomator dump=%" goto dump
if not "%ALL%"=="%ALL:exec-out cat=%" goto tree
if not "%ALL%"=="%ALL:shell rm -f=%" goto cleanup
echo unexpected adb arguments: %ALL% 1>&2
exit /b 2

:tap_fail
echo error: tap failed 1>&2
exit /b 1

:devices
echo List of devices attached
echo emulator-5554 device
exit /b 0

:screenshot
type "{png_text}"
exit /b 0

:dump
echo UI hierarchy dumped to: /data/local/tmp/da.xml
exit /b 0

:tree
type "{xml_text}"
exit /b 0

:cleanup
exit /b 0
"#
        ),
    );
    let case = work.write(
        "fail.yaml",
        "name: Android execution failure evidence\nsteps:\n  - android.tap:\n      x: 1\n      \"y\": 2\n",
    );

    let output = run_da_with_env(
        work.path(),
        &["--output", "json", "run", path_str(&case), "--no-bundle"],
        &[("DA_ADB", adb)],
    );

    assert_eq!(
        exit_code(&output),
        Some(1),
        "an execution failure keeps exit code 1, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let message = report["cases"][0]["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("the case must carry the failure: {report}"));
    assert!(
        message.contains("could not tap"),
        "the failure must keep its own reason: {message}"
    );
    assert!(
        message.contains("the device still answered"),
        "the error must say the failure was recorded: {message}"
    );

    let screenshot = named_path(message, "screenshot `")
        .unwrap_or_else(|| panic!("the error must name the screenshot: {message}"));
    let tree = named_path(message, "UI tree `")
        .unwrap_or_else(|| panic!("the error must name the UI tree: {message}"));
    assert_eq!(
        screenshot.parent(),
        Some(work.path()),
        "the evidence screenshot belongs beside the case: {}",
        screenshot.display()
    );
    assert_eq!(
        tree.parent(),
        Some(work.path()),
        "the evidence tree belongs beside the case: {}",
        tree.display()
    );
    let png = std::fs::read(&screenshot).unwrap_or_else(|error| {
        panic!(
            "the evidence screenshot must be written to {}: {error}",
            screenshot.display()
        )
    });
    assert!(
        png.starts_with(b"\x89PNG\r\n\x1a\n"),
        "the screenshot is a PNG"
    );
    let xml = std::fs::read_to_string(&tree).unwrap_or_else(|error| {
        panic!(
            "the evidence tree must be written to {}: {error}",
            tree.display()
        )
    });
    assert!(
        xml.contains("<hierarchy") && xml.contains("<node"),
        "the evidence tree must be the dump document: {}",
        xml
    );
    note(&format!(
        "a fake execution failure wrote {} bytes of PNG and {} bytes of XML: {} and {}",
        png.len(),
        xml.len(),
        screenshot.display(),
        tree.display()
    ));
}

#[test]
fn a_device_that_never_answers_records_no_evidence() {
    let work = TempDir::new("android-unreachable");
    let adb = fake_adb(
        &work,
        "unreachable-adb",
        "echo 'error: no devices/emulators found' >&2\nexit 1\n",
        "echo error: no devices/emulators found 1>&2\nexit /b 1\n",
    );
    let case = work.write(
        "dump.yaml",
        "name: Android dump without a device\nsteps:\n  - android.dump: {}\n",
    );

    let output = run_da_with_env(
        work.path(),
        &["--output", "json", "run", path_str(&case), "--no-bundle"],
        &[("DA_ADB", adb)],
    );

    assert_eq!(
        exit_code(&output),
        Some(1),
        "a device that never answers fails the step, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let message = report["cases"][0]["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("the case must carry an error: {report}"));
    assert!(
        message.contains("could not dump the UI hierarchy"),
        "the step must say what it could not do: {message}"
    );
    assert!(
        message.contains("no devices/emulators found"),
        "a failure must keep the output adb printed: {message}"
    );
    assert!(
        !message.contains("recorded in the case directory"),
        "an unreachable device has nothing to record: {message}"
    );

    let written: Vec<String> = std::fs::read_dir(work.path())
        .expect("the case directory must be readable")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("android-failure-"))
        .collect();
    assert!(
        written.is_empty(),
        "a device that never answered must not make the step write evidence: {written:?}"
    );
}

#[test]
fn swipe_press_read_wait_and_stderr_idle_retry_work_end_to_end_with_trace_report() {
    // Valid 1x1 PNG so `da report` parses IHDR dimensions and embeds step frames.
    const PNG_1X1: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];
    let work = TempDir::new("android-tier1-e2e");
    let png_source = work.path().join("screen.png");
    std::fs::write(&png_source, PNG_1X1).expect("PNG fixture must be writable");
    let xml_source = work.write(
        "tree.xml",
        r#"<hierarchy rotation="0"><node text="" resource-id="" content-desc="" class="android.widget.FrameLayout" bounds="[0,0][720,1280]"><node text="42" resource-id="calc:id/result" content-desc="Result 42" class="android.widget.TextView" bounds="[40,120][680,220]" /></node></hierarchy>"#,
    );
    let dump_marker = work.path().join("dump-first-seen.txt");
    let cmd_log = work.path().join("adb-cmds.log");
    let png_text = path_str(&png_source).to_string();
    let xml_text = path_str(&xml_source).to_string();
    let marker_text = path_str(&dump_marker).to_string();
    let log_text = path_str(&cmd_log).to_string();

    // First `uiautomator dump` simulates Android 15 stderr idle error with exit code 0;
    // subsequent dumps succeed so `android.wait` proves retry-past-idle-error behavior.
    let adb = fake_adb(
        &work,
        "tier1-adb",
        &format!(
            r#"printf '%s\n' "$*" >> '{log_text}'
case "$*" in
  *"shell input swipe"*) exit 0 ;;
  *"shell input keyevent"*) exit 0 ;;
  *"shell input tap"*) exit 0 ;;
  *"exec-out screencap -p"*) cat '{png_text}'; exit 0 ;;
  *"shell uiautomator dump"*)
    if [ ! -f '{marker_text}' ]; then
      touch '{marker_text}'
      echo "ERROR: could not get idle state." >&2
      exit 0
    fi
    printf 'UI hierarchy dumped to: /data/local/tmp/da.xml\n'
    exit 0 ;;
  *"exec-out cat"*) cat '{xml_text}'; exit 0 ;;
  *"shell rm -f"*) exit 0 ;;
  *) echo "unexpected adb arguments: $*" >&2; exit 2 ;;
esac
"#
        ),
        &format!(
            r#"@echo off
setlocal
set "ALL=%*"
echo %ALL%>> "{log_text}"
if not "%ALL%"=="%ALL:shell input swipe=%" exit /b 0
if not "%ALL%"=="%ALL:shell input keyevent=%" exit /b 0
if not "%ALL%"=="%ALL:shell input tap=%" exit /b 0
if not "%ALL%"=="%ALL:exec-out screencap -p=%" goto shot
if not "%ALL%"=="%ALL:shell uiautomator dump=%" goto dump
if not "%ALL%"=="%ALL:exec-out cat=%" goto tree
if not "%ALL%"=="%ALL:shell rm -f=%" exit /b 0
echo unexpected adb arguments: %ALL% 1>&2
exit /b 2

:shot
type "{png_text}"
exit /b 0

:dump
if not exist "{marker_text}" (
  echo seen> "{marker_text}"
  echo ERROR: could not get idle state. 1>&2
  exit /b 0
)
echo UI hierarchy dumped to: /data/local/tmp/da.xml
exit /b 0

:tree
type "{xml_text}"
exit /b 0
"#
        ),
    );

    let case = work.write(
        "tier1.yaml",
        r#"name: Android Tier 1 workflow
steps:
  - android.wait:
      content_desc: Result 42
      poll_ms: 50
      timeout_ms: 5000
    expect:
      - path: $.attempts
        equals: 2
      - path: $.target.text
        equals: "42"
  - android.read:
      content_desc: Result 42
    expect:
      - path: $.text
        equals: "42"
  - android.swipe:
      from_x: 100
      from_y: 800
      to_x: 100
      to_y: 200
      duration_ms: 250
  - android.press:
      key: back
  - android.wait:
      ms: 20
"#,
    );

    let record_dir = work.path().join("record");
    let output = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(&case),
            "--record",
            path_str(&record_dir),
            "--trace-steps",
        ],
        &[("DA_ADB", adb)],
    );
    assert_eq!(
        exit_code(&output),
        Some(0),
        "tier1 android case must pass\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let run_steps = steps(&report);
    assert_eq!(run_steps.len(), 5);
    assert_eq!(run_steps[0]["result"]["attempts"], json!(2));
    assert_eq!(run_steps[1]["result"]["text"], json!("42"));
    assert_eq!(run_steps[2]["result"]["duration_ms"], json!(250));
    assert_eq!(
        run_steps[2]["target_bounds"]["viewport"],
        json!({ "width": 720, "height": 1280 })
    );
    assert_eq!(run_steps[3]["result"]["keycode"], json!("KEYCODE_BACK"));

    let cmds = std::fs::read_to_string(&cmd_log).expect("cmd log must be readable");
    assert!(cmds.contains("input swipe 100 800 100 200 250"), "{cmds}");
    assert!(cmds.contains("input keyevent KEYCODE_BACK"), "{cmds}");

    // Render live replay HTML report from the recorded Android trace bundle.
    let report_html = work.path().join("android-report.html");
    let rep_out = run_da_in(
        work.path(),
        &[
            "report",
            path_str(&record_dir),
            "-o",
            path_str(&report_html),
        ],
    );
    assert_eq!(
        exit_code(&rep_out),
        Some(0),
        "da report must succeed: {}",
        stderr(&rep_out)
    );
    let html = std::fs::read_to_string(&report_html).expect("report.html must be readable");
    assert!(!html.contains("http://") && !html.contains("https://"));
    assert!(html.contains("class=\"replay-stage\""));
    assert!(html.contains("class=\"filmstrip\""));
    assert!(html.contains("class=\"tb-drag-line\""));
    assert!(html.contains("class=\"tb-drag-arrow\""));
    assert!(html.contains("Swipe (100, 800) -&gt; (100, 200)"));
    assert!(html.contains("Press back"));
    assert!(html.contains("data:image/png;base64,"));
}

#[test]
fn contains_class_and_nth_locators_disambiguate_repeated_targets_end_to_end() {
    let work = TempDir::new("android-locators-e2e");
    let xml_source = work.write(
        "shop.xml",
        r#"<hierarchy rotation="0"><node text="" class="android.widget.FrameLayout" bounds="[0,0][1220,2712]"><node text="" class="android.widget.EditText" bounds="[48,469][885,619]" /><node text="Search" class="android.widget.TextView" bounds="[0,100][120,160]" /><node text="Search" class="android.widget.Button" bounds="[906,469][1173,619]" /><node text="Studio Pro ANC" class="android.widget.TextView" bounds="[93,712][498,784]" /><node text="Add to Cart" class="android.widget.Button" bounds="[93,889][1128,1015]" /><node text="Add to Cart" class="android.widget.Button" bounds="[93,1318][1128,1444]" /></node></hierarchy>"#,
    );
    let cmd_log = work.path().join("cmds.log");
    let xml_text = path_str(&xml_source).to_string();
    let log_text = path_str(&cmd_log).to_string();

    let adb = fake_adb(
        &work,
        "locators-adb",
        &format!(
            "echo \"$*\" >> '{log_text}'\nif [ \"$1\" = \"shell\" ] && [ \"$2\" = \"uiautomator\" ]; then\n  echo \"UI hierchary dumped to: $4\"\n  exit 0\nfi\nif [ \"$1\" = \"exec-out\" ] && [ \"$2\" = \"cat\" ]; then\n  cat '{xml_text}'\n  exit 0\nfi\nexit 0\n"
        ),
        &format!(
            "echo %*>>\"{log_text}\"\nif \"%~1\"==\"shell\" if \"%~2\"==\"uiautomator\" (\n  echo UI hierchary dumped to: %~4\n  exit /b 0\n)\nif \"%~1\"==\"exec-out\" if \"%~2\"==\"cat\" (\n  type \"{xml_text}\"\n  exit /b 0\n)\nexit /b 0\n"
        ),
    );

    let pass_case = work.write(
        "shop-pass.yaml",
        r#"name: Android locator disambiguation
steps:
  - android.tap_on:
      class: EditText
      nth: 0
  - android.tap_on:
      text: Search
      class: Button
  - android.read:
      contains: Studio Pro
    expect:
      - path: $.text
        equals: Studio Pro ANC
  - android.tap_on:
      text: Add to Cart
      nth: 1
"#,
    );
    let output = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(&pass_case),
            "--no-bundle",
        ],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(
        exit_code(&output),
        Some(0),
        "disambiguated locator case must pass\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let cmds = std::fs::read_to_string(&cmd_log).expect("cmd log must be readable");
    // EditText center: (48+885)/2=466, (469+619)/2=544
    assert!(cmds.contains("input tap 466 544"), "{cmds}");
    // Search Button center: (906+1173)/2=1039, (469+619)/2=544
    assert!(cmds.contains("input tap 1039 544"), "{cmds}");
    // Second Add to Cart center: (93+1128)/2=610, (1318+1444)/2=1381
    assert!(cmds.contains("input tap 610 1381"), "{cmds}");

    // Out-of-range nth fails with a clear diagnostic naming the valid range.
    let fail_case = work.write(
        "shop-oor.yaml",
        r#"name: Android nth out of range
steps:
  - android.tap_on:
      text: Add to Cart
      nth: 5
"#,
    );
    let oor = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(&fail_case),
            "--no-bundle",
        ],
        &[("DA_ADB", adb)],
    );
    assert_eq!(exit_code(&oor), Some(1), "out-of-range nth must fail");
    let oor_report = json_stdout(&oor);
    let err_msg = oor_report["cases"][0]["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        err_msg.contains("out of range") && err_msg.contains("0..2"),
        "unexpected error: {err_msg}"
    );
}

#[test]
fn android_session_snapshot_ref_locate_act_extract_and_deterministic_export() {
    let work = TempDir::new("android-session-e2e");
    let png_source = work.path().join("screen.png");
    std::fs::write(
        &png_source,
        encode_solid_rgba_png(1220, 2712, [240, 240, 240, 255]),
    )
    .expect("PNG fixture must be writable");
    let xml_source = work.write(
        "shop.xml",
        r#"<hierarchy rotation="0"><node text="" class="android.widget.FrameLayout" bounds="[0,0][1220,2712]"><node text="Mobile Shop" class="android.webkit.WebView" bounds="[0,280][1220,2520]"><node text="" class="android.widget.EditText" clickable="true" bounds="[48,469][885,619]" /><node text="Search" class="android.widget.Button" clickable="true" bounds="[906,469][1173,619]" /><node text="Studio Pro ANC" class="android.widget.TextView" bounds="[93,712][498,784]" /><node text="Add to Cart" class="android.widget.Button" clickable="true" bounds="[93,889][1128,1015]" /><node text="Add to Cart" class="android.widget.Button" clickable="true" bounds="[93,1318][1128,1444]" /><node text="top-secret-pw" class="android.widget.EditText" password="true" bounds="[48,2000][885,2100]" /></node></node></hierarchy>"#,
    );
    let cmd_log = work.path().join("adb-cmds.log");
    let png_text = path_str(&png_source).to_string();
    let xml_text = path_str(&xml_source).to_string();
    let log_text = path_str(&cmd_log).to_string();

    let adb = fake_adb(
        &work,
        "session-adb",
        &format!(
            "echo \"$*\" >> '{log_text}'\nif [ \"$1\" = \"shell\" ] && [ \"$2\" = \"cmd\" ]; then\n  echo \"com.example.shop/.MainActivity\"\n  exit 0\nfi\nif [ \"$1\" = \"shell\" ] && [ \"$2\" = \"am\" ]; then\n  echo \"Status: ok\"\n  exit 0\nfi\nif [ \"$1\" = \"shell\" ] && [ \"$2\" = \"uiautomator\" ]; then\n  echo \"UI hierchary dumped to: $4\"\n  exit 0\nfi\nif [ \"$1\" = \"exec-out\" ] && [ \"$2\" = \"cat\" ]; then\n  cat '{xml_text}'\n  exit 0\nfi\nif [ \"$1\" = \"exec-out\" ] && [ \"$2\" = \"screencap\" ]; then\n  cat '{png_text}'\n  exit 0\nfi\nexit 0\n"
        ),
        &format!(
            "@echo off\necho %*>>\"{log_text}\"\nif \"%~1\"==\"shell\" if \"%~2\"==\"cmd\" (\n  echo com.example.shop/.MainActivity\n  exit /b 0\n)\nif \"%~1\"==\"shell\" if \"%~2\"==\"am\" (\n  echo Status: ok\n  exit /b 0\n)\nif \"%~1\"==\"shell\" if \"%~2\"==\"uiautomator\" (\n  echo UI hierchary dumped to: %~4\n  exit /b 0\n)\nif \"%~1\"==\"exec-out\" if \"%~2\"==\"cat\" (\n  type \"{xml_text}\"\n  exit /b 0\n)\nif \"%~1\"==\"exec-out\" if \"%~2\"==\"screencap\" (\n  type \"{png_text}\"\n  exit /b 0\n)\nexit /b 0\n"
        ),
    );

    // Deterministic mock JSON-RPC 2.0 hook returning scripted responses by call sequence:
    // 1) locate --click (500, 1380) -> hits second "Add to Cart"
    // 2) act iter 1 -> locate_type (400, 540) "Headphones" -> hits EditText nth 0 + input_text
    // 3) act iter 2 -> locate_click (600, 1700) -> empty opaque WebView area -> android.tap
    // 4) act iter 3 -> done
    // 5) extract --screenshot -> {"name":"Studio Pro ANC","price":149.99}
    let resp_dir = work.path().join("hook-resps");
    std::fs::create_dir_all(&resp_dir).expect("create resp dir");
    let responses = [
        json!({"jsonrpc":"2.0","id":1,"result":{"x":500,"y":1380,"model":"mock-vlm"}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"status":"continue","summary":"type headphones","action":{"kind":"locate_type","x":400,"y":540,"text":"Headphones"},"model":"mock-vlm"}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"status":"continue","summary":"tap opaque area","action":{"kind":"locate_click","x":600,"y":1700},"model":"mock-vlm"}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"status":"done","summary":"completed","reason":"verified","action":null,"model":"mock-vlm"}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"data":{"name":"Studio Pro ANC","price":149.99},"model":"mock-vlm"}}),
    ];
    for (idx, body) in responses.iter().enumerate() {
        let p = resp_dir.join(format!("{}.json", idx + 1));
        std::fs::write(&p, body.to_string()).expect("write hook response");
    }
    let counter_file = work.path().join("hook-counter.txt");
    let resp_dir_str = path_str(&resp_dir).to_string();
    let counter_str = path_str(&counter_file).to_string();
    let hook = fake_adb(
        &work,
        "mock-hook",
        &format!(
            "cat >/dev/null\nn=0\nif [ -f '{counter_str}' ]; then n=$(cat '{counter_str}'); fi\nn=$((n + 1))\necho $n > '{counter_str}'\ncat '{resp_dir_str}/'\"$n\"'.json'\n"
        ),
        &format!(
            "setlocal\nset n=0\nif exist \"{counter_str}\" set /p n=<\"{counter_str}\"\nset /a n=n+1\necho !n!>\"{counter_str}\"\ntype \"{resp_dir_str}\\!n!.json\"\n"
        ),
    );
    // Note: on Windows batch, delayed expansion is needed for !n!. Rewrite cleanly via `setlocal enabledelayedexpansion`.
    #[cfg(windows)]
    {
        let win_script = format!(
            "@echo off\r\nsetlocal enabledelayedexpansion\r\nset n=0\r\nif exist \"{counter_str}\" set /p n=<\"{counter_str}\"\r\nset /a n=n+1\r\n>\"{counter_str}\" echo !n!\r\ntype \"{resp_dir_str}\\!n!.json\"\r\n"
        );
        std::fs::write(&hook, win_script).expect("rewrite windows mock hook");
    }

    let sessions_dir = work.path().join("sessions");
    let env = [("DA_ADB", adb.clone())];

    let started = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "start",
            "--model-hook",
            &hook,
        ],
        &env,
    );
    assert_eq!(exit_code(&started), Some(0), "start: {}", stdout(&started));
    let sid = json_stdout(&started)["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    // 1. Launch app inside Android session.
    let launched = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "step",
            &sid,
            "android.launch",
            "--with",
            r#"{"package":"com.example.shop"}"#,
        ],
        &env,
    );
    assert_eq!(
        exit_code(&launched),
        Some(0),
        "launch: {} {}",
        stdout(&launched),
        stderr(&launched)
    );

    // 2. Capture interactive snapshot and verify refs + password redaction.
    let snap_out = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "snapshot",
            &sid,
        ],
        &env,
    );
    assert_eq!(
        exit_code(&snap_out),
        Some(0),
        "snapshot: {} {}",
        stdout(&snap_out),
        stderr(&snap_out)
    );
    let snap_json = json_stdout(&snap_out);
    assert_eq!(snap_json["snapshot"]["kind"], json!("android"));
    assert!(
        !stdout(&snap_out).contains("top-secret-pw"),
        "password text must never leak into snapshot"
    );
    let elems = snap_json["snapshot"]["elements"]
        .as_array()
        .expect("elements array");
    let first_cart_ref = elems
        .iter()
        .find(|e| e["text"] == json!("Add to Cart"))
        .and_then(|e| e["ref"].as_str())
        .expect("Add to Cart ref")
        .to_string();

    // 3. Tap by session ref -> fast single adb tap + synthesized locator metadata.
    let tap_ref = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "step",
            &sid,
            "android.tap_on",
            "--with",
            &format!(r#"{{"ref":"{first_cart_ref}"}}"#),
        ],
        &env,
    );
    assert_eq!(
        exit_code(&tap_ref),
        Some(0),
        "tap_ref: {} {}",
        stdout(&tap_ref),
        stderr(&tap_ref)
    );

    // 4. Visual locate --click -> synthesizes semantic android.tap_on {text: Add to Cart, nth: 1}.
    let located = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "locate",
            &sid,
            "--query",
            "second Add to Cart",
            "--click",
        ],
        &env,
    );
    assert_eq!(
        exit_code(&located),
        Some(0),
        "locate: {} {}",
        stdout(&located),
        stderr(&located)
    );

    // 5. Autonomous act --screenshot -> exercises locate_type (EditText + input_text) & opaque locate_click (android.tap).
    let acted = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "act",
            &sid,
            "--screenshot",
            "--max-steps",
            "5",
            "--goal",
            "Search headphones and tap canvas",
        ],
        &env,
    );
    assert_eq!(
        exit_code(&acted),
        Some(0),
        "act: {} {}",
        stdout(&acted),
        stderr(&acted)
    );
    let act_json = json_stdout(&acted);
    assert_eq!(act_json["status"], json!("done"), "{act_json}");

    // 6. Visual extract --screenshot -> returns structured product data.
    let extracted = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "extract",
            &sid,
            "--screenshot",
            "--query",
            "Extract product name and price",
        ],
        &env,
    );
    assert_eq!(
        exit_code(&extracted),
        Some(0),
        "extract: {} {}",
        stdout(&extracted),
        stderr(&extracted)
    );
    assert_eq!(json_stdout(&extracted)["data"]["price"], json!(149.99));

    // 7. Export deterministic YAML -> lint -> zero-token offline replay with `da run`!
    let exported_yaml = work.path().join("exported-android.yaml");
    let exp = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "export",
            &sid,
            "--out",
            path_str(&exported_yaml),
            "--name",
            "Android Session Export Replay",
        ],
        &env,
    );
    assert_eq!(
        exit_code(&exp),
        Some(0),
        "export: {} {}",
        stdout(&exp),
        stderr(&exp)
    );
    let yaml_text = std::fs::read_to_string(&exported_yaml).expect("read exported yaml");
    assert!(
        !yaml_text.contains("ref:"),
        "exported YAML must not contain session refs:\n{yaml_text}"
    );
    assert!(yaml_text.contains("android.launch:"), "{yaml_text}");
    assert!(yaml_text.contains("Add to Cart"), "{yaml_text}");
    assert!(yaml_text.contains("class: EditText"), "{yaml_text}");
    assert!(yaml_text.contains("android.input_text:"), "{yaml_text}");
    assert!(yaml_text.contains("Headphones"), "{yaml_text}");
    assert!(yaml_text.contains("android.tap:"), "{yaml_text}");

    let lint = run_da_in(work.path(), &["lint", path_str(&exported_yaml)]);
    assert_eq!(
        exit_code(&lint),
        Some(0),
        "exported Android YAML must pass `da lint`:\n{}\n{}",
        stdout(&lint),
        stderr(&lint)
    );

    let replay = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            path_str(&exported_yaml),
        ],
        &env,
    );
    assert_eq!(
        exit_code(&replay),
        Some(0),
        "exported Android YAML must replay deterministically at zero tokens:\n{}\n{}",
        stdout(&replay),
        stderr(&replay)
    );

    let stopped = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "session",
            "--sessions-dir",
            path_str(&sessions_dir),
            "stop",
            &sid,
        ],
        &env,
    );
    assert_eq!(exit_code(&stopped), Some(0), "stop: {}", stdout(&stopped));
}

fn encode_solid_rgba_png(width: u32, height: u32, rgba_pixel: [u8; 4]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        raw.extend_from_slice(&rgba_pixel);
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(&mut out), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("PNG header must write");
        writer.write_image_data(&raw).expect("PNG data must write");
    }
    out
}

fn decode_rgba_pixel(png_bytes: &[u8], x: u32, y: u32) -> [u8; 4] {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    let mut reader = decoder.read_info().expect("PNG header must decode");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("PNG size")];
    let info = reader.next_frame(&mut buf).expect("PNG frame must decode");
    let offset = ((y * info.width + x) * 4) as usize;
    [
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ]
}

#[test]
fn devices_stop_clear_forward_cleanup_and_long_press_work_end_to_end() {
    let work = TempDir::new("android-lifecycle-e2e");
    let xml_source = work.write(
        "tree.xml",
        r#"<hierarchy rotation="0"><node text="" resource-id="" content-desc="" class="android.widget.FrameLayout" bounds="[0,0][720,1280]"><node text="Archive" resource-id="com.example.mail:id/archive" content-desc="" class="android.widget.Button" clickable="true" bounds="[100,400][300,500]" /></node></hierarchy>"#,
    );
    let cmd_log = work.path().join("adb-cmds.log");
    let xml_text = path_str(&xml_source).to_string();
    let log_text = path_str(&cmd_log).to_string();

    let adb = fake_adb(
        &work,
        "lifecycle-adb",
        &format!(
            r#"printf '%s\n' "$*" >> '{log_text}'
case "$*" in
  *"devices -l"*)
    printf 'List of devices attached\n'
    printf 'dev-alpha\tdevice product:p1 model:PhoneA device:a1 transport_id:1\n'
    printf 'dev-beta\toffline transport_id:2\n'
    exit 0 ;;
  *"shell pm clear"*)
    printf 'Success\n'
    exit 0 ;;
  *"shell am force-stop"*|*"forward "*|*"reverse "*|*"shell input swipe"*|*"shell rm -f"*)
    exit 0 ;;
  *"shell uiautomator dump"*)
    printf 'UI hierarchy dumped to: /data/local/tmp/da.xml\n'
    exit 0 ;;
  *"exec-out cat"*)
    cat '{xml_text}'
    exit 0 ;;
  *) echo "unexpected adb args: $*" >&2; exit 2 ;;
esac
"#
        ),
        &format!(
            r#"@echo off
setlocal
set "ALL=%*"
echo %ALL%>> "{log_text}"
if not "%ALL%"=="%ALL:devices -l=%" goto devs
if not "%ALL%"=="%ALL:shell pm clear=%" goto pmclear
if not "%ALL%"=="%ALL:shell am force-stop=%" exit /b 0
if not "%ALL%"=="%ALL:forward =%" exit /b 0
if not "%ALL%"=="%ALL:reverse =%" exit /b 0
if not "%ALL%"=="%ALL:shell input swipe=%" exit /b 0
if not "%ALL%"=="%ALL:shell rm -f=%" exit /b 0
if not "%ALL%"=="%ALL:shell uiautomator dump=%" goto dump
if not "%ALL%"=="%ALL:exec-out cat=%" goto tree
echo unexpected adb args: %ALL% 1>&2
exit /b 2

:devs
echo List of devices attached
echo dev-alpha	device product:p1 model:PhoneA device:a1 transport_id:1
echo dev-beta	offline transport_id:2
exit /b 0

:pmclear
echo Success
exit /b 0

:dump
echo UI hierarchy dumped to: /data/local/tmp/da.xml
exit /b 0

:tree
type "{xml_text}"
exit /b 0
"#
        ),
    );

    // 1. `android.clear` without `confirm: true` must fail lint before spawning adb.
    let bad_clear = work.write(
        "bad-clear.yaml",
        "name: Unconfirmed clear\nsteps:\n  - android.clear:\n      package: com.example.mail\n",
    );
    let bad_lint = run_da_in(work.path(), &["lint", path_str(&bad_clear)]);
    assert_ne!(
        exit_code(&bad_lint),
        Some(0),
        "`android.clear` without `confirm: true` must fail lint"
    );

    // 2. Full lifecycle case: devices -> forward -> reverse -> long_press -> stop -> clear.
    let case = work.write(
        "lifecycle.yaml",
        r#"name: Android lifecycle and forwarding
steps:
  - android.devices:
      state: device
    expect:
      - path: $.count
        equals: 1
      - path: $.devices[0].serial
        equals: dev-alpha
      - path: $.devices[0].model
        equals: PhoneA
  - android.forward:
      local: tcp:18080
      remote: tcp:8080
    expect:
      - path: $.direction
        equals: forward
      - path: $.active
        equals: true
  - android.forward:
      local: tcp:19090
      remote: tcp:9090
      reverse: true
    expect:
      - path: $.direction
        equals: reverse
      - path: $.active
        equals: true
  - android.long_press:
      text: Archive
      duration_ms: 900
    expect:
      - path: $.center.x
        equals: 200
      - path: $.center.y
        equals: 450
      - path: $.duration_ms
        equals: 900
  - android.long_press:
      x: 50
      "y": 60
      duration_ms: 600
    expect:
      - path: $.x
        equals: 50
      - path: $.y
        equals: 60
  - android.stop:
      package: com.example.mail
    expect:
      - path: $.stopped
        equals: true
  - android.clear:
      package: com.example.mail
      confirm: true
    expect:
      - path: $.cleared
        equals: true
"#,
    );
    let output = run_da_with_env(
        work.path(),
        &["--output", "json", "run", "--no-bundle", path_str(&case)],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(
        exit_code(&output),
        Some(0),
        "lifecycle case must pass:\nstdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );

    let log = std::fs::read_to_string(&cmd_log).expect("adb log must exist");
    assert!(
        log.contains("forward tcp:18080 tcp:8080"),
        "forward must run: {log}"
    );
    assert!(
        log.contains("reverse tcp:9090 tcp:19090"),
        "reverse must run: {log}"
    );
    assert!(
        log.contains("shell input swipe 200 450 200 450 900"),
        "long_press by locator must run swipe-in-place: {log}"
    );
    assert!(
        log.contains("shell input swipe 50 60 50 60 600"),
        "long_press by coords must run swipe-in-place: {log}"
    );
    assert!(
        log.contains("shell am force-stop com.example.mail"),
        "stop must run am force-stop: {log}"
    );
    assert!(
        log.contains("shell pm clear com.example.mail"),
        "clear must run pm clear: {log}"
    );
    assert!(
        log.contains("reverse --remove tcp:9090"),
        "closing the session must remove active reverse forwards: {log}"
    );
    assert!(
        log.contains("forward --remove tcp:18080"),
        "closing the session must remove active forwards: {log}"
    );
}

#[test]
fn screenshot_and_failure_evidence_mask_password_regions_and_xml() {
    let work = TempDir::new("android-password-mask");
    let png_source = work.path().join("white20.png");
    std::fs::write(
        &png_source,
        encode_solid_rgba_png(20, 20, [255, 255, 255, 255]),
    )
    .expect("test PNG must be writable");
    let xml_source = work.write(
        "tree.xml",
        r#"<hierarchy rotation="0"><node text="Sign in" resource-id="app:id/title" content-desc="" class="android.widget.TextView" password="false" bounds="[0,0][8,8]" /><node text="SuperSecretPass123" resource-id="app:id/password" content-desc="" class="android.widget.EditText" password="true" bounds="[10,10][16,16]" /></hierarchy>"#,
    );
    let png_text = path_str(&png_source).to_string();
    let xml_text = path_str(&xml_source).to_string();

    let adb = fake_adb(
        &work,
        "mask-adb",
        &format!(
            r#"case "$*" in
  "devices") printf 'List of devices attached\nemulator-5554\tdevice\n'; exit 0 ;;
  *"exec-out screencap -p"*) cat '{png_text}'; exit 0 ;;
  *"shell uiautomator dump"*) printf 'UI hierarchy dumped to: /data/local/tmp/da.xml\n'; exit 0 ;;
  *"exec-out cat"*) cat '{xml_text}'; exit 0 ;;
  *"shell rm -f"*) exit 0 ;;
  *"shell input tap"*) echo 'Error: simulated failure' >&2; exit 1 ;;
  *) exit 0 ;;
esac
"#
        ),
        &format!(
            r#"@echo off
setlocal
set "ALL=%*"
if "%ALL%"=="devices" goto devs
if not "%ALL%"=="%ALL:exec-out screencap -p=%" goto shot
if not "%ALL%"=="%ALL:shell uiautomator dump=%" goto dump
if not "%ALL%"=="%ALL:exec-out cat=%" goto tree
if not "%ALL%"=="%ALL:shell rm -f=%" exit /b 0
if not "%ALL%"=="%ALL:shell input tap=%" (
  echo Error: simulated failure 1>&2
  exit /b 1
)
exit /b 0

:devs
echo List of devices attached
echo emulator-5554	device
exit /b 0

:shot
type "{png_text}"
exit /b 0

:dump
echo UI hierarchy dumped to: /data/local/tmp/da.xml
exit /b 0

:tree
type "{xml_text}"
exit /b 0
"#
        ),
    );

    // 1. `android.screenshot` defaults to `mask_passwords: false` (unmasked), while
    //    opt-in `mask_passwords: true` paints [10,10][16,16] solid black.
    let shot_case = work.write(
        "shot.yaml",
        "name: Unmasked default and opt-in masked screenshot\nsteps:\n  - android.screenshot:\n      path: unmasked.png\n    expect:\n      - path: $.masked_regions\n        equals: 0\n      - path: $.masked_from_tree\n        equals: false\n  - android.screenshot:\n      path: masked.png\n      mask_passwords: true\n    expect:\n      - path: $.masked_regions\n        equals: 1\n      - path: $.masked_from_tree\n        equals: true\n",
    );
    let shot_out = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            path_str(&shot_case),
        ],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(
        exit_code(&shot_out),
        Some(0),
        "screenshot case must pass:\n{}\n{}",
        stdout(&shot_out),
        stderr(&shot_out)
    );
    let unmasked_bytes =
        std::fs::read(work.path().join("unmasked.png")).expect("unmasked.png must exist");
    assert_eq!(
        decode_rgba_pixel(&unmasked_bytes, 12, 12),
        [255, 255, 255, 255],
        "default screenshot must leave password pixels unmasked"
    );
    let shot_bytes = std::fs::read(work.path().join("masked.png")).expect("masked.png must exist");
    assert_eq!(
        decode_rgba_pixel(&shot_bytes, 12, 12),
        [0, 0, 0, 255],
        "opt-in mask_passwords: true must paint password node pixels solid #000000"
    );
    assert_eq!(
        decode_rgba_pixel(&shot_bytes, 2, 2),
        [255, 255, 255, 255],
        "non-password pixels must stay untouched"
    );

    // 2. Failing step evidence must ALSO mask the PNG and redact password text in the XML dump.
    let fail_case = work.write(
        "fail.yaml",
        "name: Failing tap masks password evidence\nsteps:\n  - android.tap:\n      x: 5\n      \"y\": 5\n",
    );
    let fail_out = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            path_str(&fail_case),
        ],
        &[("DA_ADB", adb)],
    );
    assert_eq!(exit_code(&fail_out), Some(1));
    let report = json_stdout(&fail_out);
    let msg = report["cases"][0]["error"]["message"]
        .as_str()
        .expect("failure message");
    let ev_png = named_path(msg, "screenshot `").expect("failure screenshot path");
    let ev_xml = named_path(msg, "UI tree `").expect("failure xml path");
    let ev_png_bytes = std::fs::read(&ev_png).expect("read failure png");
    assert_eq!(
        decode_rgba_pixel(&ev_png_bytes, 12, 12),
        [0, 0, 0, 255],
        "failure screenshot must mask password region"
    );
    let ev_xml_text = std::fs::read_to_string(&ev_xml).expect("read failure xml");
    assert!(
        !ev_xml_text.contains("SuperSecretPass123"),
        "failure UI XML must strip password text: {ev_xml_text}"
    );
    assert!(
        ev_xml_text.contains("Sign in"),
        "failure UI XML must preserve non-password text: {ev_xml_text}"
    );
}

#[test]
fn parallel_jobs_serialize_same_serial_and_overlap_distinct_serials() {
    let work = TempDir::new("android-device-lease");
    let log_file = work.path().join("events.log");
    let log_text = path_str(&log_file).to_string();

    // Fake adb records START and END around a short sleep for `input tap`, so
    // two overlapping cases on the same serial would interleave START/START.
    let adb = fake_adb(
        &work,
        "lease-adb",
        &format!(
            r#"serial="default"
if [ "$1" = "-s" ]; then
  serial="$2"
fi
printf 'START %s\n' "$serial" >> '{log_text}'
sleep 0.25
printf 'END %s\n' "$serial" >> '{log_text}'
exit 0
"#
        ),
        &format!(
            r#"@echo off
setlocal
set "SER=default"
if "%~1"=="-s" set "SER=%~2"
echo START %SER%>> "{log_text}"
ping -n 2 127.0.0.1 >nul
echo END %SER%>> "{log_text}"
exit /b 0
"#
        ),
    );

    let same_dir = work.path().join("same");
    std::fs::create_dir_all(&same_dir).expect("create same dir");
    std::fs::write(
        same_dir.join("a.yaml"),
        "name: Case A same serial\nsteps:\n  - android.tap:\n      serial: dev-shared\n      x: 10\n      \"y\": 10\n  - android.tap:\n      serial: dev-shared\n      x: 11\n      \"y\": 11\n",
    )
    .expect("write a.yaml");
    std::fs::write(
        same_dir.join("b.yaml"),
        "name: Case B same serial\nsteps:\n  - android.tap:\n      serial: dev-shared\n      x: 20\n      \"y\": 20\n  - android.tap:\n      serial: dev-shared\n      x: 21\n      \"y\": 21\n",
    )
    .expect("write b.yaml");

    let out = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--jobs",
            "2",
            "--no-bundle",
            path_str(&same_dir),
        ],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(
        exit_code(&out),
        Some(0),
        "same-serial --jobs 2 must serialize cleanly:\n{}\n{}",
        stdout(&out),
        stderr(&out)
    );
    let lines: Vec<String> = std::fs::read_to_string(&log_file)
        .expect("events log")
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(lines.len(), 8, "4 taps x (START+END) = 8 lines: {lines:?}");
    let mut active = 0i32;
    for line in &lines {
        if line.starts_with("START ") {
            active += 1;
            assert_eq!(
                active, 1,
                "same-serial cases must never overlap under --jobs 2: {lines:?}"
            );
        } else if line.starts_with("END ") {
            active -= 1;
        }
    }

    // Distinct serials must NOT serialize against each other.
    let diff_dir = work.path().join("diff");
    std::fs::create_dir_all(&diff_dir).expect("create diff dir");
    std::fs::write(
        diff_dir.join("c.yaml"),
        "name: Case C dev1\nsteps:\n  - android.tap:\n      serial: dev-one\n      x: 10\n      \"y\": 10\n",
    )
    .expect("write c.yaml");
    std::fs::write(
        diff_dir.join("d.yaml"),
        "name: Case D dev2\nsteps:\n  - android.tap:\n      serial: dev-two\n      x: 20\n      \"y\": 20\n",
    )
    .expect("write d.yaml");
    let diff_out = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--jobs",
            "2",
            "--no-bundle",
            path_str(&diff_dir),
        ],
        &[("DA_ADB", adb)],
    );
    assert_eq!(
        exit_code(&diff_out),
        Some(0),
        "distinct-serial --jobs 2 must pass:\n{}\n{}",
        stdout(&diff_out),
        stderr(&diff_out)
    );
}

#[test]
fn unicode_input_auto_switches_to_adb_keyboard_and_restores_previous_ime() {
    let work = TempDir::new("android-unicode-adbkeyboard");
    let log_file = work.path().join("adb.log");
    let log_text = path_str(&log_file).to_string();
    let ime_state = work.path().join("current_ime.txt");
    std::fs::write(&ime_state, "com.google.android.inputmethod.latin/.LatinIME")
        .expect("seed initial IME");
    let ime_path = path_str(&ime_state).to_string();

    let adb = fake_adb(
        &work,
        "adb-keyboard-fake",
        &format!(
            r#"printf '%s\n' "$*" >> '{log_text}'
if [ "$1" = "devices" ]; then
  echo "List of devices attached"
  echo "emu-1	device"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "settings" ] && [ "$3" = "get" ]; then
  cat '{ime_path}'
  echo ""
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "ime" ] && [ "$3" = "list" ]; then
  echo "com.google.android.inputmethod.latin/.LatinIME"
  echo "com.android.adbkeyboard/.AdbIME"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "ime" ] && [ "$3" = "enable" ]; then
  echo "Input method $4: now enabled"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "ime" ] && [ "$3" = "set" ]; then
  cleaned=$(printf '%s' "$4" | tr -d "'")
  printf '%s' "$cleaned" > '{ime_path}'
  echo "Input method $cleaned selected"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "am" ] && [ "$3" = "broadcast" ]; then
  echo "Broadcasting: Intent {{ act=ADB_INPUT_B64 }}"
  echo "Broadcast completed: result=0"
  exit 0
fi
exit 0
"#
        ),
        &format!(
            r#"@echo off
setlocal enabledelayedexpansion
echo %*>> "{log_text}"
if "%~1"=="devices" (
  echo List of devices attached
  echo emu-1	device
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="settings" if "%~3"=="get" (
  type "{ime_path}"
  echo.
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="ime" if "%~3"=="list" (
  echo com.google.android.inputmethod.latin/.LatinIME
  echo com.android.adbkeyboard/.AdbIME
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="ime" if "%~3"=="enable" (
  echo Input method enabled
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="ime" if "%~3"=="set" (
  set "IME=%~4"
  set "IME=!IME:'=!"
  <nul set /p="!IME!"> "{ime_path}"
  echo Input method selected
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="am" if "%~3"=="broadcast" (
  echo Broadcasting: Intent {{ act=ADB_INPUT_B64 }}
  echo Broadcast completed: result=0
  exit /b 0
)
exit /b 0
"#
        ),
    );

    let text = "生椰拿铁 50%糖";
    let expected_b64 = do_anything::report::base64_encode(text.as_bytes());
    let case = work.write(
        "unicode-input.yaml",
        &format!(
            "name: Android Unicode input via ADBKeyboard\nsteps:\n  - android.input_text:\n      text: \"{text}\"\n  - android.input_text:\n      text: \"少冰\"\n"
        ),
    );

    let out = run_da_with_env(
        work.path(),
        &["--output", "json", "run", "--no-bundle", path_str(&case)],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(
        exit_code(&out),
        Some(0),
        "Unicode auto input must pass:\n{}\n{}",
        stdout(&out),
        stderr(&out)
    );
    let report = json_stdout(&out);
    let step0 = &report["cases"][0]["steps"][0]["result"];
    assert_eq!(step0["characters"], json!(text.chars().count()));
    assert_eq!(step0["method"], json!("adb_keyboard"));
    let step1 = &report["cases"][0]["steps"][1]["result"];
    assert_eq!(step1["characters"], json!(2));
    assert_eq!(step1["method"], json!("adb_keyboard"));

    let log = std::fs::read_to_string(&log_file).expect("read adb log");
    assert!(
        log.lines()
            .any(|line| line.contains("ADB_INPUT_B64 --es msg") && line.contains(&expected_b64)),
        "must broadcast exact UTF-8 base64 payload:\n{log}"
    );
    let enable_count = log.lines().filter(|l| l.contains("ime enable")).count();
    assert_eq!(
        enable_count, 1,
        "second Unicode step in the same case should skip redundant IME switching:\n{log}"
    );
    let restored = std::fs::read_to_string(&ime_state).expect("read final IME state");
    assert_eq!(
        restored.trim(),
        "com.google.android.inputmethod.latin/.LatinIME",
        "original IME must be restored when the case closes:\n{log}"
    );

    // Also verify `da session` persists `previous_ime`, exports clean UTF-8 YAML,
    // and restores the original IME on `da session stop`.
    let sessions_dir = work.path().join("sessions");
    let start_out = run_da_with_env(
        work.path(),
        &[
            "session",
            "start",
            "--sessions-dir",
            path_str(&sessions_dir),
        ],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(exit_code(&start_out), Some(0));
    let session_id = json_stdout(&start_out)["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let step_out = run_da_with_env(
        work.path(),
        &[
            "session",
            "step",
            "--sessions-dir",
            path_str(&sessions_dir),
            &session_id,
            "android.input_text",
            "--with",
            &format!(r#"{{"text":"{text}"}}"#),
        ],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(
        exit_code(&step_out),
        Some(0),
        "session Unicode step must pass:\n{}\n{}",
        stdout(&step_out),
        stderr(&step_out)
    );
    assert_eq!(
        std::fs::read_to_string(&ime_state)
            .expect("mid-session IME")
            .trim(),
        "com.android.adbkeyboard/.AdbIME",
        "ADBKeyboard remains active while session is open"
    );

    let exported = work.path().join("exported.yaml");
    let export_out = run_da_with_env(
        work.path(),
        &[
            "session",
            "export",
            "--sessions-dir",
            path_str(&sessions_dir),
            &session_id,
            "--out",
            path_str(&exported),
        ],
        &[("DA_ADB", adb.clone())],
    );
    assert_eq!(exit_code(&export_out), Some(0));
    let exported_yaml = std::fs::read_to_string(&exported).expect("read exported yaml");
    assert!(
        exported_yaml.contains(text),
        "exported YAML must keep readable Unicode text:\n{exported_yaml}"
    );

    let stop_out = run_da_with_env(
        work.path(),
        &[
            "session",
            "stop",
            "--sessions-dir",
            path_str(&sessions_dir),
            &session_id,
        ],
        &[("DA_ADB", adb)],
    );
    assert_eq!(exit_code(&stop_out), Some(0));
    assert_eq!(
        std::fs::read_to_string(&ime_state)
            .expect("restored IME after stop")
            .trim(),
        "com.google.android.inputmethod.latin/.LatinIME",
        "original IME must be restored on `da session stop`"
    );
}

#[test]
fn unicode_input_auto_falls_back_to_clipper_and_fails_cleanly_when_neither_is_installed() {
    let work = TempDir::new("android-unicode-clipper");
    let log_file = work.path().join("clipper.log");
    let log_text = path_str(&log_file).to_string();

    // Fake adb with NO ADBKeyboard installed, but Clipper responds `result=-1`.
    let clipper_adb = fake_adb(
        &work,
        "clipper-adb",
        &format!(
            r#"printf '%s\n' "$1 $2 $3 $4 $5" >> '{log_text}'
if [ "$1" = "devices" ]; then
  echo "List of devices attached"
  echo "emu-1	device"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "settings" ]; then
  echo "com.google.android.inputmethod.latin/.LatinIME"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "ime" ] && [ "$3" = "list" ]; then
  echo "com.google.android.inputmethod.latin/.LatinIME"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "am" ] && [ "$5" = "clipper.set" ]; then
  echo 'Broadcasting: Intent {{ act=clipper.set }}'
  echo 'Broadcast completed: result=-1, data="Text is copied into clipboard."'
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "input" ] && [ "$3" = "keyevent" ]; then
  exit 0
fi
exit 0
"#
        ),
        &format!(
            r#"@echo off
echo %~1 %~2 %~3 %~4 %~5>> "{log_text}"
if "%~1"=="devices" (
  echo List of devices attached
  echo emu-1	device
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="settings" (
  echo com.google.android.inputmethod.latin/.LatinIME
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="ime" if "%~3"=="list" (
  echo com.google.android.inputmethod.latin/.LatinIME
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="am" if "%~5"=="clipper.set" (
  echo Broadcasting: Intent {{ act=clipper.set }}
  echo Broadcast completed: result=-1, data="Text is copied into clipboard."
  exit /b 0
)
exit /b 0
"#
        ),
    );

    let case = work.write(
        "clipper.yaml",
        "name: Clipper fallback\nsteps:\n  - android.input_text:\n      text: \"瑞幸 50%糖\"\n",
    );
    let out = run_da_with_env(
        work.path(),
        &["--output", "json", "run", "--no-bundle", path_str(&case)],
        &[("DA_ADB", clipper_adb)],
    );
    assert_eq!(
        exit_code(&out),
        Some(0),
        "Clipper fallback must pass:\n{}\n{}",
        stdout(&out),
        stderr(&out)
    );
    let report = json_stdout(&out);
    assert_eq!(
        report["cases"][0]["steps"][0]["result"]["method"],
        json!("clipboard")
    );
    assert_eq!(
        report["cases"][0]["steps"][0]["result"]["characters"],
        json!(7)
    );
    let log = std::fs::read_to_string(&log_file).expect("read clipper log");
    assert!(log.contains("clipper.set"), "expected clipper.set:\n{log}");
    assert!(
        log.contains("input keyevent 279"),
        "expected KEYCODE_PASTE 279 after clipper.set:\n{log}"
    );

    // Now test when NEITHER ADBKeyboard NOR Clipper is installed (`result=0` bare).
    let none_log = work.path().join("none.log");
    let none_log_text = path_str(&none_log).to_string();
    let none_adb = fake_adb(
        &work,
        "none-adb",
        &format!(
            r#"printf '%s\n' "$1 $2 $3 $4 $5" >> '{none_log_text}'
if [ "$1" = "devices" ]; then
  echo "List of devices attached"
  echo "emu-1	device"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "settings" ]; then
  echo "com.google.android.inputmethod.latin/.LatinIME"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "ime" ] && [ "$3" = "list" ]; then
  echo "com.google.android.inputmethod.latin/.LatinIME"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "am" ] && [ "$5" = "clipper.set" ]; then
  echo 'Broadcasting: Intent {{ act=clipper.set }}'
  echo 'Broadcast completed: result=0'
  exit 0
fi
exit 0
"#
        ),
        &format!(
            r#"@echo off
echo %~1 %~2 %~3 %~4 %~5>> "{none_log_text}"
if "%~1"=="devices" (
  echo List of devices attached
  echo emu-1	device
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="settings" (
  echo com.google.android.inputmethod.latin/.LatinIME
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="ime" if "%~3"=="list" (
  echo com.google.android.inputmethod.latin/.LatinIME
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="am" if "%~5"=="clipper.set" (
  echo Broadcasting: Intent {{ act=clipper.set }}
  echo Broadcast completed: result=0
  exit /b 0
)
exit /b 0
"#
        ),
    );
    let fail_out = run_da_with_env(
        work.path(),
        &["--output", "json", "run", "--no-bundle", path_str(&case)],
        &[("DA_ADB", none_adb)],
    );
    assert_eq!(exit_code(&fail_out), Some(1));
    let fail_report = json_stdout(&fail_out);
    let msg = fail_report["cases"][0]["error"]["message"]
        .as_str()
        .expect("error message");
    assert!(
        msg.contains("ADBKeyboard") && msg.contains("never silently installs APKs"),
        "error must explain zero-silent-install setup:\n{msg}"
    );
    let nlog = std::fs::read_to_string(&none_log).expect("read none log");
    assert!(
        !nlog.contains("keyevent 279"),
        "must NEVER send KEYCODE_PASTE when Clipper had no receiver:\n{nlog}"
    );

    // Explicit `method: input` rejects Unicode at validation time (exit code 3).
    let strict_case = work.write(
        "strict-input.yaml",
        "name: Strict input rejects Unicode\nsteps:\n  - android.input_text:\n      text: \"拿铁\"\n      method: input\n",
    );
    let strict_out = run_da_with_env(
        work.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            path_str(&strict_case),
        ],
        &[],
    );
    assert_eq!(exit_code(&strict_out), Some(3));
}

#[test]
fn adb_keyboard_timeout_redacts_secret_and_base64_payload() {
    const SECRET_ENV: &str = "DA_TEST_ANDROID_UNICODE_SECRET";
    let secret = "秘密密码 50%!";
    let secret_b64 = do_anything::report::base64_encode(secret.as_bytes());
    let work = TempDir::new("android-unicode-timeout");

    // Fake adb reports ADBKeyboard already active, then hangs on `am broadcast`.
    let adb = fake_adb(
        &work,
        "slow-b64-adb",
        r#"if [ "$1" = "shell" ] && [ "$2" = "settings" ]; then
  echo "com.android.adbkeyboard/.AdbIME"
  exit 0
fi
if [ "$1" = "shell" ] && [ "$2" = "am" ] && [ "$3" = "broadcast" ]; then
  sleep 2
  exit 0
fi
exit 0
"#,
        r#"@echo off
if "%~1"=="shell" if "%~2"=="settings" (
  echo com.android.adbkeyboard/.AdbIME
  exit /b 0
)
if "%~1"=="shell" if "%~2"=="am" if "%~3"=="broadcast" (
  ping -n 4 127.0.0.1 >nul
  exit /b 0
)
exit /b 0
"#,
    );

    let case = work.write(
        "slow-unicode.yaml",
        &format!(
            "name: Unicode ADBKeyboard timeout redacts payload\nsteps:\n  - android.input_text:\n      text: \"${{env:{SECRET_ENV}}}\"\n      method: adb_keyboard\n      timeout_ms: 400\n"
        ),
    );
    let out = run_da_with_env(
        work.path(),
        &["--output", "json", "run", "--no-bundle", path_str(&case)],
        &[("DA_ADB", adb), (SECRET_ENV, secret.to_string())],
    );
    assert_eq!(
        exit_code(&out),
        Some(5),
        "ADBKeyboard broadcast timeout must exit 5:\n{}\n{}",
        stdout(&out),
        stderr(&out)
    );
    let report = json_stdout(&out);
    let msg = report["cases"][0]["error"]["message"]
        .as_str()
        .expect("timeout message");
    assert!(
        msg.contains("`adb shell am broadcast -a ADB_INPUT_B64 --es msg <redacted>`"),
        "timeout must keep redacted command identity:\n{msg}"
    );
    assert!(
        !msg.contains(secret) && !msg.contains(&secret_b64),
        "neither plaintext nor base64 payload may leak:\n{msg}"
    );
}

#[test]
fn a_device_launches_a_package_and_dumps_its_tree() {
    let Some(_guard) = device_test() else {
        return;
    };
    let dir = TempDir::new("android-device-dump");
    let report = run_passing_case(
        &dir,
        "dump.yaml",
        r#"name: Android launch and dump
steps:
  - android.launch:
      package: com.android.settings
  - android.dump: {}
"#,
    );
    let run_steps = steps(&report);

    assert_eq!(
        run_steps[0]["result"]["package"], "com.android.settings",
        "the launch must report the package it started: {}",
        run_steps[0]
    );
    let dump = &run_steps[1]["result"];
    let count = dump["count"]
        .as_u64()
        .unwrap_or_else(|| panic!("a dump must count its nodes: {dump}"));
    assert!(count > 0, "a dump must return nodes: {dump}");
    assert_eq!(
        nodes(&run_steps[1]).len() as u64,
        count,
        "the node list must match the count: {dump}"
    );
    assert!(
        nodes(&run_steps[1])
            .iter()
            .any(|node| node["bounds"].is_object() && node["center"].is_object()),
        "a node must carry its rectangle and centre: {dump}"
    );
    note(&format!(
        "android.dump took {} ms for {count} nodes",
        duration_ms(&run_steps[1])
    ));
}

#[test]
fn tap_on_resolves_a_node_and_costs_a_dump_while_tap_costs_one_call() {
    let Some(_guard) = device_test() else {
        return;
    };
    let dir = TempDir::new("android-device-tap");

    // The target comes from the device's own dump, so the test asks the same
    // question a case author asks.
    let first = run_passing_case(
        &dir,
        "dump.yaml",
        "name: Android dump for a target\nsteps:\n  - android.launch:\n      package: com.android.settings\n  - android.dump: {}\n",
    );
    let run_steps = steps(&first);
    let Some((field, value, x, y)) = unique_target(nodes(&run_steps[1])) else {
        note(
            "skipping the tap test: the device screen has no text or resource id that names exactly one node",
        );
        return;
    };

    let case = format!(
        r#"name: Android tap on a node
steps:
  - android.launch:
      package: com.android.settings
  - android.tap_on:
      {field}: {value}
  - android.tap:
      x: {x}
      "y": {y}
"#,
        value = json!(value)
    );
    let report = run_passing_case(&dir, "tap.yaml", &case);
    let run_steps = steps(&report);

    assert_eq!(
        run_steps[1]["result"]["center"],
        json!({ "x": x, "y": y }),
        "`android.tap_on` must tap the centre the dump reported for `{field}` `{value}`: {}",
        run_steps[1]
    );
    assert_eq!(
        run_steps[2]["result"],
        json!({ "x": x, "y": y }),
        "`android.tap` must tap the pixels it was given: {}",
        run_steps[2]
    );

    let tap_on = duration_ms(&run_steps[1]);
    let tap = duration_ms(&run_steps[2]);
    note(&format!(
        "android.tap_on took {tap_on} ms, android.tap took {tap} ms"
    ));
    assert!(
        tap < tap_on,
        "a tap must not pay the dump: tap {tap} ms against tap_on {tap_on} ms"
    );
}

#[test]
fn a_screenshot_lands_in_the_case_directory() {
    let Some(_guard) = device_test() else {
        return;
    };
    let dir = TempDir::new("android-device-screenshot");
    let started = Instant::now();
    let report = run_passing_case(
        &dir,
        "shot.yaml",
        "name: Android screenshot\nsteps:\n  - android.screenshot:\n      path: screens/device.png\n",
    );
    let elapsed = started.elapsed().as_millis();
    let step = &steps(&report)[0];

    let path = step["result"]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("the screenshot must report its path: {step}"));
    assert!(
        path.ends_with("screens/device.png"),
        "the reported path must be the file it wrote: {path}"
    );
    let bytes = step["result"]["bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("the screenshot must report its size: {step}"));
    let written = dir.path().join("screens").join("device.png");
    let content = std::fs::read(&written).unwrap_or_else(|error| {
        panic!(
            "the screenshot must be written to {}: {error}",
            written.display()
        )
    });
    assert_eq!(
        content.len() as u64,
        bytes,
        "the reported size must be the bytes on disk"
    );
    assert!(
        content.starts_with(b"\x89PNG\r\n\x1a\n"),
        "a screenshot is a PNG"
    );
    note(&format!(
        "android.screenshot took {} ms for {bytes} bytes ({elapsed} ms including the run)",
        duration_ms(step)
    ));
}

#[test]
fn a_failing_step_records_the_screen_and_the_tree() {
    let Some(_guard) = device_test() else {
        return;
    };
    let dir = TempDir::new("android-device-evidence");
    // A filter no screen can resolve: the dump itself succeeds, so the device
    // still answers, which is exactly the failure that must leave evidence.
    let missing = format!("da-no-such-node-{}", std::process::id());
    let case = dir.write(
        "fail.yaml",
        &format!(
            "name: Android failure evidence\nsteps:\n  - android.dump:\n      text: \"{missing}\"\n"
        ),
    );

    let started = Instant::now();
    let output = run_da_in(
        dir.path(),
        &["--output", "json", "run", path_str(&case), "--no-bundle"],
    );
    let elapsed = started.elapsed();

    assert_eq!(
        exit_code(&output),
        Some(1),
        "a filter that names no node fails the case, stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let report = json_stdout(&output);
    let message = report["cases"][0]["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("the case must carry an error: {report}"));
    assert!(
        message.contains(&missing),
        "the failure must keep its own reason: {message}"
    );
    assert!(
        message.contains("the device still answered"),
        "the error must say the failure was recorded: {message}"
    );

    let screenshot = named_path(message, "screenshot `")
        .unwrap_or_else(|| panic!("the error must name the screenshot: {message}"));
    let tree = named_path(message, "UI tree `")
        .unwrap_or_else(|| panic!("the error must name the UI tree: {message}"));

    assert_eq!(
        screenshot.parent(),
        Some(dir.path()),
        "the evidence screenshot belongs beside the case: {}",
        screenshot.display()
    );
    assert_eq!(
        tree.parent(),
        Some(dir.path()),
        "the evidence tree belongs beside the case: {}",
        tree.display()
    );

    let png = std::fs::read(&screenshot).unwrap_or_else(|error| {
        panic!(
            "the evidence screenshot must be written to {}: {error}",
            screenshot.display()
        )
    });
    assert!(!png.is_empty(), "the evidence screenshot must not be empty");
    assert!(
        png.starts_with(b"\x89PNG\r\n\x1a\n"),
        "the evidence screenshot is a PNG"
    );
    let xml = std::fs::read_to_string(&tree).unwrap_or_else(|error| {
        panic!(
            "the evidence tree must be written to {}: {error}",
            tree.display()
        )
    });
    assert!(!xml.is_empty(), "the evidence tree must not be empty");
    assert!(
        xml.contains("<hierarchy") && xml.contains("<node"),
        "the evidence tree must be the dump document: {:.200}",
        xml
    );
    note(&format!(
        "a failing android.dump wrote {} bytes of PNG and {} bytes of XML in {elapsed:?}: {} and {}",
        png.len(),
        xml.len(),
        screenshot.display(),
        tree.display()
    ));
}

#[test]
fn typed_text_reaches_the_field_that_has_focus() {
    let Some(_guard) = device_test() else {
        return;
    };
    let dir = TempDir::new("android-device-type");
    let token = format!("da-{}", std::process::id());

    // Find a field to type into: the settings search field is behind the search
    // bar on most builds, so the test opens it when the first screen has none.
    let first = run_passing_case(
        &dir,
        "dump.yaml",
        "name: Android dump for a field\nsteps:\n  - android.launch:\n      package: com.android.settings\n  - android.dump: {}\n",
    );
    let mut field = editable_node(nodes(&steps(&first)[1])).cloned();
    if field.is_none()
        && let Some((x, y)) = search_target(nodes(&steps(&first)[1]))
    {
        let case = format!(
            "name: Android open the search field\nsteps:\n  - android.launch:\n      package: com.android.settings\n  - android.tap:\n      x: {x}\n      \"y\": {y}\n  - android.dump: {{}}\n"
        );
        let second = run_passing_case(&dir, "search.yaml", &case);
        field = editable_node(nodes(&steps(&second)[2])).cloned();
    }
    let Some(field) = field else {
        note("skipping the typing test: the device screen has no editable field to type into");
        return;
    };
    let (Some(x), Some(y)) = (field["center"]["x"].as_i64(), field["center"]["y"].as_i64()) else {
        note("skipping the typing test: the editable field has no centre");
        return;
    };

    let case = format!(
        r#"name: Android type
steps:
  - android.launch:
      package: com.android.settings
  - android.tap:
      x: {x}
      "y": {y}
  - android.input_text:
      text: {token}
  - android.dump: {{}}
"#
    );
    let report = run_passing_case(&dir, "type.yaml", &case);
    let run_steps = steps(&report);

    if !nodes(&run_steps[3]).iter().any(|node| {
        node["class"].as_str().is_some_and(|class| {
            class.contains("EditText") || class.contains("AutoCompleteTextView")
        })
    }) {
        note("skipping the typing assertion: this device exposes no editable field after the tap");
        return;
    }
    assert_eq!(
        run_steps[2]["result"]["characters"],
        json!(token.chars().count()),
        "the step must report what it sent: {}",
        run_steps[2]
    );
    let typed = nodes(&run_steps[3]).iter().any(|node| {
        node["text"]
            .as_str()
            .is_some_and(|text| text.contains(&token))
    });
    assert!(
        typed,
        "the typed text must appear in the field's dump: {}",
        run_steps[3]["result"]
    );
}

/// The first node that accepts typing, as a dump describes it.
fn editable_node(nodes: &[Value]) -> Option<&Value> {
    nodes.iter().find(|node| {
        node["class"].as_str().is_some_and(|class| {
            class.contains("EditText") || class.contains("AutoCompleteTextView")
        }) && node["center"].is_object()
    })
}

/// The point that opens a search field, from the node that names the search.
fn search_target(nodes: &[Value]) -> Option<(i64, i64)> {
    let node = nodes.iter().find(|node| {
        ["resource_id", "content_desc", "text"].iter().any(|field| {
            node[*field]
                .as_str()
                .is_some_and(|value| value.to_lowercase().contains("search"))
        })
    })?;
    Some((node["center"]["x"].as_i64()?, node["center"]["y"].as_i64()?))
}
