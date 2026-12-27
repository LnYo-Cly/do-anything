#![cfg(feature = "browser")]

//! End-to-end browser tests for `da session`: cross-process CDP reattach,
//! AXTree snapshots, `ref` validation, 7-tier deterministic locator synthesis,
//! fragile export, stale refs, concurrent locking, secrets hygiene, and cleanup.

use crate::support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(feature = "ai")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::support::TempDir;
use serde_json::{Value, json};

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    support::da_pooled_command(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run da")
}

fn run_da_dedicated_in(dir: &Path, args: &[&str]) -> Output {
    support::da_dedicated_command(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run da")
}

fn run_da_stdin(dir: &Path, args: &[&str], stdin_text: &str) -> Output {
    let mut child = support::da_pooled_command(da())
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn da");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdin_text.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout must be JSON ({error})\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// Minimal local HTTP server serving custom HTML routes for synthesis & ref tests.
struct PageServer {
    port: u16,
    stop: Arc<AtomicBool>,
    slow_hits: Arc<AtomicUsize>,
    handle: Option<JoinHandle<()>>,
}

impl PageServer {
    fn start(routes: BTreeMap<String, String>) -> Self {
        let listener = support::bind_browser_safe_listener();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let slow_hits = Arc::new(AtomicUsize::new(0));
        let slow_counter = Arc::clone(&slow_hits);
        let routes = Arc::new(routes);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let routes = Arc::clone(&routes);
                        let slow_counter = Arc::clone(&slow_counter);
                        thread::spawn(move || serve_once(stream, &routes, &slow_counter));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            stop,
            slow_hits,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for PageServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_once(stream: TcpStream, routes: &BTreeMap<String, String>, slow_hits: &AtomicUsize) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let target = req_line.split_whitespace().nth(1).unwrap_or("/");
    let path = target.split('?').next().unwrap_or(target);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    if path == "/slow-page" {
        slow_hits.fetch_add(1, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(1200));
    }
    let (status, body) = match routes.get(path) {
        Some(html) => ("200 OK", html.as_str()),
        None => (
            "404 Not Found",
            "<!doctype html><html><body>not found</body></html>",
        ),
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = reader.into_inner();
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

static CHROME_LOCK: RwLock<()> = RwLock::new(());

fn chrome_ready() -> bool {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    let res = READY.get_or_init(|| support::ensure_browser_pool().map(|_| ()));
    match res {
        Ok(()) => true,
        Err(msg) => {
            if std::env::var("DA_TEST_BROWSER").as_deref() == Ok("1") {
                panic!("DA_TEST_BROWSER=1 requires working Chrome: {msg}");
            }
            false
        }
    }
}

fn chrome_guard() -> Option<RwLockReadGuard<'static, ()>> {
    if !chrome_ready() {
        return None;
    }
    Some(
        CHROME_LOCK
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

fn chrome_guard_exclusive() -> Option<RwLockWriteGuard<'static, ()>> {
    if !chrome_ready() {
        return None;
    }
    Some(
        CHROME_LOCK
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

fn find_ref_by_role_and_name(tree: &[Value], role: &str, name: &str) -> Option<String> {
    for node in tree {
        if node.get("role").and_then(Value::as_str) == Some(role)
            && node.get("name").and_then(Value::as_str) == Some(name)
            && let Some(r) = node.get("ref").and_then(Value::as_str)
        {
            return Some(r.to_string());
        }
        if let Some(children) = node.get("children").and_then(Value::as_array)
            && let Some(found) = find_ref_by_role_and_name(children, role, name)
        {
            return Some(found);
        }
    }
    None
}

fn find_ref_by_role(tree: &[Value], role: &str) -> Option<String> {
    for node in tree {
        if node.get("role").and_then(Value::as_str) == Some(role)
            && let Some(r) = node.get("ref").and_then(Value::as_str)
        {
            return Some(r.to_string());
        }
        if let Some(children) = node.get("children").and_then(Value::as_array)
            && let Some(found) = find_ref_by_role(children, role)
        {
            return Some(found);
        }
    }
    None
}

fn count_nodes(tree: &[Value]) -> usize {
    tree.iter()
        .map(|node| {
            1 + node
                .get("children")
                .and_then(Value::as_array)
                .map_or(0, |c| count_nodes(c))
        })
        .sum()
}

fn tree_contains_role(tree: &[Value], role: &str) -> bool {
    tree.iter().any(|node| {
        node.get("role").and_then(Value::as_str) == Some(role)
            || node
                .get("children")
                .and_then(Value::as_array)
                .is_some_and(|c| tree_contains_role(c, role))
    })
}

fn read_browser_handle(session_dir: &Path) -> (u16, PathBuf) {
    let state: Value =
        serde_json::from_str(&fs::read_to_string(session_dir.join("state.json")).unwrap()).unwrap();
    let handle = &state["handles"]["browser"];
    let port = handle["port"].as_u64().expect("browser handle port") as u16;
    let profile = PathBuf::from(handle["profile"].as_str().expect("browser handle profile"));
    (port, profile)
}

fn is_port_open(port: u16) -> bool {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

#[test]
fn da_lint_and_da_run_reject_ref_in_case_files() {
    let dir = TempDir::new("ref-rejected");
    let case = dir.write(
        "bad-ref.yaml",
        "name: bad ref\nsteps:\n  - browser.click:\n      ref: e1\n",
    );
    let lint = run_da_in(dir.path(), &["lint", case.to_str().unwrap()]);
    assert_eq!(lint.status.code(), Some(3), "{:?}", lint);

    let run = run_da_in(dir.path(), &["run", case.to_str().unwrap(), "--no-bundle"]);
    assert_eq!(run.status.code(), Some(3), "{:?}", run);
}

#[test]
fn browser_session_end_to_end_export_replay_secrets_and_stop_cleanup() {
    let Some(_guard) = chrome_guard_exclusive() else {
        return;
    };
    let mut routes = BTreeMap::new();
    routes.insert(
        "/login".to_string(),
        r##"<!doctype html>
<html>
<head><title>Login</title></head>
<body>
  <div style="display:none"><button>Hidden Ghost</button></div>
  <div aria-hidden="true"><button>Ignored Ghost</button></div>
  <h1>Sign in</h1>
  <label for="user-box">Username</label>
  <input id="user-box" type="text" />
  <label for="pass-box">Password</label>
  <input id="pass-box" type="password" />
  <button data-testid="submit-btn" onclick="
    var u = document.getElementById('user-box').value;
    var out = document.getElementById('greeting');
    out.textContent = 'Welcome, ' + u;
    out.style.display = 'block';
  "><span>Sign In</span></button>
  <p id="greeting" style="display:none"></p>
</body>
</html>"##
            .to_string(),
    );
    let server = PageServer::start(routes);
    let dir = TempDir::new("browser-e2e");
    let secret = "Sup3rS3cretP@ss!";

    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(started["dir"].as_str().unwrap());

    // 1. Open page -> browser launches & snapshot returned.
    let open = run_da_dedicated_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/login")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let open_json = json_stdout(&open);
    let tree = open_json["snapshot"]["tree"].as_array().unwrap();
    assert!(!tree_contains_role(tree, "InlineTextBox"));
    assert!(
        find_ref_by_role_and_name(tree, "button", "Ignored Ghost").is_none(),
        "aria-hidden ignored nodes must not appear in snapshot"
    );

    let (debug_port, profile_dir) = read_browser_handle(&session_dir);
    assert!(is_port_open(debug_port), "Chrome debug port must be open");
    assert!(profile_dir.exists(), "Chrome temp profile must exist");

    // 2. Type username using ref.
    let user_ref = find_ref_by_role_and_name(tree, "textbox", "Username")
        .expect("Username textbox ref must exist");
    let type_user = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.type",
            "--arg",
            &format!("ref={user_ref}"),
            "--arg",
            "text=alice",
        ],
    );
    assert_eq!(type_user.status.code(), Some(0), "{:?}", type_user);

    // 3. Type secret password using ${env:...} and ref.
    let tree2 = json_stdout(&type_user)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let pass_ref = find_ref_by_role_and_name(&tree2, "textbox", "Password")
        .expect("Password textbox ref must exist");
    let pass_step = serde_json::json!({
        "browser.type": {
            "ref": pass_ref,
            "text": "${env:DA_TEST_PASS}"
        }
    })
    .to_string();
    let mut cmd_pass = Command::new(da());
    cmd_pass
        .current_dir(dir.path())
        .args(["session", "step", &id, "--step", &pass_step])
        .env("DA_TEST_PASS", secret);
    let out_pass = cmd_pass.output().unwrap();
    assert_eq!(out_pass.status.code(), Some(0), "{:?}", out_pass);
    assert!(
        !String::from_utf8_lossy(&out_pass.stdout).contains(secret),
        "secret must be redacted from stdout"
    );

    // 3b. Capture a screenshot while sensitive input is populated, confirming valid PNG output and unharmed form state.
    let shot = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.screenshot",
            "--arg",
            "path=shots/login.png",
        ],
    );
    assert_eq!(shot.status.code(), Some(0), "{:?}", shot);
    let shot_bytes = fs::read(dir.path().join("shots/login.png")).expect("screenshot PNG file");
    assert!(
        shot_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "screenshot must be a valid PNG"
    );

    // 4. Click Submit button using ref.
    let tree3 = json_stdout(&shot)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let btn_ref = find_ref_by_role_and_name(&tree3, "button", "Sign In")
        .expect("Sign In button ref must exist");
    let click = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            &format!("ref={btn_ref}"),
        ],
    );
    assert_eq!(click.status.code(), Some(0), "{:?}", click);

    // 5. Read greeting with expect -> exported! Also run a pure read without expect/save -> skipped!
    let tree4 = json_stdout(&click)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        count_nodes(&tree4) > 0,
        "snapshot after click must contain visible greeting"
    );
    let pure_read = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            "css=#greeting",
        ],
    );
    assert_eq!(pure_read.status.code(), Some(0));

    let read_expect = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.read:\n  css: \"#greeting\"\nexpect:\n  - path: $.text\n    equals: \"Welcome, alice\"\n",
    );
    assert_eq!(read_expect.status.code(), Some(0), "{:?}", read_expect);

    // 6. Verify NO file in session_dir contains the secret value.
    let mut session_files = Vec::new();
    collect_files(&session_dir, &mut session_files);
    for file in &session_files {
        let content = fs::read_to_string(file).unwrap();
        assert!(
            !content.contains(secret),
            "session file {} leaked secret!",
            file.display()
        );
    }

    // 7. Export, lint, and replay with da run!
    let exported = dir.path().join("login-flow.yaml");
    let exp_out = run_da_in(
        dir.path(),
        &[
            "session",
            "export",
            &id,
            "-o",
            exported.to_str().unwrap(),
            "--name",
            "Login Flow",
        ],
    );
    assert_eq!(exp_out.status.code(), Some(0), "{:?}", exp_out);
    let exp_json = json_stdout(&exp_out);
    assert_eq!(exp_json["exported_steps"], 6);
    assert_eq!(exp_json["skipped_steps"].as_array().unwrap().len(), 1);

    let yaml = fs::read_to_string(&exported).unwrap();
    assert!(
        !yaml.contains("ref:"),
        "exported YAML must not contain ref: {yaml}"
    );
    assert!(
        yaml.contains("${env:DA_TEST_PASS}"),
        "exported YAML must keep ${{env:...}}: {yaml}"
    );
    assert!(!yaml.contains(secret));

    let lint = Command::new(da())
        .current_dir(dir.path())
        .args(["lint", exported.to_str().unwrap()])
        .env("DA_TEST_PASS", secret)
        .output()
        .unwrap();
    assert_eq!(
        lint.status.code(),
        Some(0),
        "exported YAML failed lint: {}",
        String::from_utf8_lossy(&lint.stdout)
    );

    let replay = Command::new(da())
        .current_dir(dir.path())
        .args(["run", exported.to_str().unwrap(), "--no-bundle"])
        .env("DA_TEST_PASS", secret)
        .output()
        .unwrap();
    assert_eq!(
        replay.status.code(),
        Some(0),
        "exported YAML failed da run replay: {}",
        String::from_utf8_lossy(&replay.stdout)
    );

    // 8. Stop -> debug port unreachable, temp profile deleted, session dir deleted!
    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{:?}", stop);
    assert!(
        !is_port_open(debug_port),
        "debug port must be closed after stop"
    );
    assert!(
        !profile_dir.exists(),
        "temp profile must be deleted after stop"
    );
    assert!(
        !session_dir.exists(),
        "session dir must be deleted after stop"
    );
}

#[test]
fn session_coordinate_click_exports_a_pinned_viewport_and_replays() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let page = r##"<!doctype html>
<html><head><title>Canvas</title>
<style>html, body { margin: 0; padding: 0; } #target { display: block; }</style>
</head>
<body>
<canvas id="target" width="200" height="100"></canvas>
<p id="status">idle</p>
<script>
document.getElementById('target').addEventListener('click', function (event) {
  document.getElementById('status').textContent = 'canvas ' + event.clientX + ',' + event.clientY;
});
</script>
</body></html>"##
        .to_string();
    let server = PageServer::start(BTreeMap::from([("/coords".to_string(), page)]));
    let dir = TempDir::new("browser-coords-session");
    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/coords")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{open:?}");

    // Click the canvas with bare coordinates; the step records the live viewport.
    let click = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--with",
            "at: {x: 100, y: 50}",
        ],
    );
    assert_eq!(click.status.code(), Some(0), "{click:?}");
    let click_json = json_stdout(&click);
    let viewport = &click_json["step"]["result"]["viewport"];
    let width = viewport["width"]
        .as_u64()
        .unwrap_or_else(|| panic!("the click must report a viewport: {click_json}"));
    let height = viewport["height"]
        .as_u64()
        .unwrap_or_else(|| panic!("the click must report a viewport: {click_json}"));

    // A read with an expectation proves the click hit the canvas, and exports
    // the assertion so the replay can prove it too.
    let read_expect = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.read:\n  css: \"#status\"\nexpect:\n  - path: $.text\n    equals: \"canvas 100,50\"\n",
    );
    assert_eq!(read_expect.status.code(), Some(0), "{read_expect:?}");

    // Export pins the recorded viewport and marks the step fragile.
    let exported = dir.path().join("coords-flow.yaml");
    let exp_out = run_da_in(
        dir.path(),
        &[
            "session",
            "export",
            &id,
            "-o",
            exported.to_str().unwrap(),
            "--name",
            "Coordinate flow",
        ],
    );
    assert_eq!(exp_out.status.code(), Some(0), "{exp_out:?}");
    let exp_json = json_stdout(&exp_out);
    assert_eq!(exp_json["exported_steps"], 3, "{exp_json}");
    let fragile = exp_json["fragile"]
        .as_array()
        .unwrap_or_else(|| panic!("the export must report fragile steps: {exp_json}"));
    assert_eq!(fragile.len(), 1, "{exp_json}");
    assert_eq!(fragile[0]["action"], "browser.click", "{exp_json}");
    assert_eq!(
        fragile[0]["reason"], "explicit_coordinates",
        "the export must say why the step is fragile: {exp_json}"
    );
    assert_eq!(fragile[0]["viewport"]["width"], json!(width), "{exp_json}");
    assert_eq!(
        fragile[0]["viewport"]["height"],
        json!(height),
        "{exp_json}"
    );

    let yaml = fs::read_to_string(&exported).unwrap();
    assert!(
        yaml.contains("at:"),
        "the coordinates must be exported: {yaml}"
    );
    assert!(
        yaml.contains(&format!("width: {width}")),
        "the recorded viewport width must be exported: {yaml}"
    );
    assert!(
        yaml.contains(&format!("height: {height}")),
        "the recorded viewport height must be exported: {yaml}"
    );
    assert!(
        yaml.contains("# fragile:"),
        "the exported case must say the step is fragile: {yaml}"
    );

    // The exported case is valid (lint warns, but exits 0) and replays at the
    // recorded size: the read expectation proves the click hit the canvas again.
    let lint = run_da_in(dir.path(), &["lint", exported.to_str().unwrap()]);
    assert_eq!(
        lint.status.code(),
        Some(0),
        "exported YAML failed lint: stdout={}\nstderr={}",
        String::from_utf8_lossy(&lint.stdout),
        String::from_utf8_lossy(&lint.stderr)
    );
    let replay = run_da_in(
        dir.path(),
        &["run", exported.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "exported YAML failed da run replay: stdout={}\nstderr={}",
        String::from_utf8_lossy(&replay.stdout),
        String::from_utf8_lossy(&replay.stderr)
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");
}

#[test]
fn idle_reap_on_list_closes_browser_and_removes_temp_profile() {
    let Some(_guard) = chrome_guard_exclusive() else {
        return;
    };
    let server = PageServer::start(BTreeMap::from([(
        "/p".to_string(),
        "<!doctype html><html><body><p>hi</p></body></html>".to_string(),
    )]));
    let dir = TempDir::new("browser-reap");

    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(started["dir"].as_str().unwrap());

    let open = run_da_dedicated_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/p")),
        ],
    );
    assert_eq!(open.status.code(), Some(0));
    let (debug_port, profile_dir) = read_browser_handle(&session_dir);
    assert!(is_port_open(debug_port));
    assert!(profile_dir.exists());

    // Without calling stop, idle-timeout-ms 0 on list must close Chrome and delete both dirs!
    let list = run_da_in(dir.path(), &["session", "list", "--idle-timeout-ms", "0"]);
    assert_eq!(list.status.code(), Some(0), "{:?}", list);
    let list_json = json_stdout(&list);
    assert!(
        list_json["reaped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == &id),
        "reaped must contain {id}: {list_json}"
    );
    assert!(
        !is_port_open(debug_port),
        "debug port must be closed after idle reap"
    );
    assert!(
        !profile_dir.exists(),
        "temp profile must be deleted after idle reap"
    );
    assert!(
        !session_dir.exists(),
        "session dir must be deleted after idle reap"
    );
}

#[test]
fn synthesis_covers_all_seven_tiers_digits_and_generated_token_filtering() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let mut routes = BTreeMap::new();
    // 1. testid (with inner span normalization!)
    routes.insert(
        "/tier1".to_string(),
        r##"<!doctype html><html><body>
          <button data-testid="buy-now" onclick="document.body.dataset.clicked='1'"><span>Buy</span></button>
        </body></html>"##.to_string(),
    );
    // 2. role + name
    routes.insert(
        "/tier2".to_string(),
        r##"<!doctype html><html><body>
          <button onclick="document.body.dataset.clicked='2'">Publish Post</button>
        </body></html>"##
            .to_string(),
    );
    // 3. form control placeholder / label (expressed as role + name)
    routes.insert(
        "/tier3".to_string(),
        r##"<!doctype html><html><body>
          <input type="text" placeholder="Search orders" />
        </body></html>"##
            .to_string(),
    );
    // 4. exact text (div with role/no interactive ancestor? Or p / span read!)
    routes.insert(
        "/tier4".to_string(),
        r##"<!doctype html><html><body>
          <p>Order confirmed</p>
        </body></html>"##
            .to_string(),
    );
    // 5. stable id (clickable div with tabindex, generated id on sibling ignored, button has stable id and non-unique text)
    routes.insert(
        "/tier5".to_string(),
        r##"<!doctype html><html><body>
          <button id="save-primary" onclick="document.body.dataset.clicked='5'">Go</button>
          <button id=":r1:" onclick="document.body.dataset.clicked='other'">Go</button>
        </body></html>"##
            .to_string(),
    );
    // 6. css scoped within stable ancestor (both buttons say "Edit" with no unique role+name or id, inside distinct testid cards; generated class excluded, digit class after non-digit class)
    routes.insert(
        "/tier6".to_string(),
        r##"<!doctype html><html><body>
          <section data-testid="card-alpha">
            <button class="css-9f8a7b col-2 action-btn" onclick="document.body.dataset.clicked='6a'">Edit</button>
          </section>
          <section data-testid="card-beta">
            <button class="css-1a2b3c action-btn" onclick="document.body.dataset.clicked='6b'">Edit</button>
          </section>
        </body></html>"##.to_string(),
    );
    // 7. structural path fallback (duplicate buttons with no testid, no unique name, no stable id, no stable ancestor -> falls back to structural CSS path -> fragile)
    routes.insert(
        "/tier7".to_string(),
        r##"<!doctype html><html><body>
          <main>
            <div class="css-abc123"><button id=":r9:" onclick="document.body.dataset.clicked='7'">Same</button></div>
            <div class="css-def456"><button id="a1b2c3d4" onclick="document.body.dataset.clicked='other'">Same</button></div>
          </main>
        </body></html>"##.to_string(),
    );

    let server = PageServer::start(routes);
    let dir = TempDir::new("synthesis-tiers");
    let id = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let session_dir = dir.path().join(".da/sessions").join(&id);

    // Tier 1: testid
    let r = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/tier1")),
        ],
    ));
    let btn = find_ref_by_role_and_name(r["snapshot"]["tree"].as_array().unwrap(), "button", "Buy")
        .unwrap();
    assert_eq!(
        run_da_in(
            dir.path(),
            &[
                "session",
                "step",
                &id,
                "browser.click",
                "--arg",
                &format!("ref={btn}")
            ]
        )
        .status
        .code(),
        Some(0)
    );

    // Tier 2: role + name
    let r = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/tier2")),
        ],
    ));
    let btn = find_ref_by_role_and_name(
        r["snapshot"]["tree"].as_array().unwrap(),
        "button",
        "Publish Post",
    )
    .unwrap();
    assert_eq!(
        run_da_in(
            dir.path(),
            &[
                "session",
                "step",
                &id,
                "browser.click",
                "--arg",
                &format!("ref={btn}")
            ]
        )
        .status
        .code(),
        Some(0)
    );

    // Tier 3: placeholder -> role + name
    let r = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/tier3")),
        ],
    ));
    let tb = find_ref_by_role(r["snapshot"]["tree"].as_array().unwrap(), "textbox").unwrap();
    assert_eq!(
        run_da_in(
            dir.path(),
            &[
                "session",
                "step",
                &id,
                "browser.type",
                "--arg",
                &format!("ref={tb}"),
                "--arg",
                "text=shoes"
            ]
        )
        .status
        .code(),
        Some(0)
    );

    // Tier 4: exact text (browser.read with expect so it exports)
    let r = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/tier4")),
        ],
    ));
    let p_ref = find_ref_by_role(r["snapshot"]["tree"].as_array().unwrap(), "paragraph")
        .or_else(|| find_ref_by_role(r["snapshot"]["tree"].as_array().unwrap(), "StaticText"))
        .expect("paragraph ref");
    let read_step = json!({
        "browser.read": { "ref": p_ref },
        "expect": [{ "path": "$.text", "equals": "Order confirmed" }]
    })
    .to_string();
    assert_eq!(
        run_da_in(dir.path(), &["session", "step", &id, "--step", &read_step])
            .status
            .code(),
        Some(0)
    );

    // Tier 5: stable id (skipping generated :r1: on sibling)
    let r = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/tier5")),
        ],
    ));
    let btn = find_ref_by_role_and_name(r["snapshot"]["tree"].as_array().unwrap(), "button", "Go")
        .unwrap();
    assert_eq!(
        run_da_in(
            dir.path(),
            &[
                "session",
                "step",
                &id,
                "browser.click",
                "--arg",
                &format!("ref={btn}")
            ]
        )
        .status
        .code(),
        Some(0)
    );

    // Tier 6: within + css (excluding css-9f8a7b, preferring non-digit action-btn over col-2)
    let r = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/tier6")),
        ],
    ));
    let btn =
        find_ref_by_role_and_name(r["snapshot"]["tree"].as_array().unwrap(), "button", "Edit")
            .unwrap();
    assert_eq!(
        run_da_in(
            dir.path(),
            &[
                "session",
                "step",
                &id,
                "browser.click",
                "--arg",
                &format!("ref={btn}")
            ]
        )
        .status
        .code(),
        Some(0)
    );

    // Tier 7: structural path -> fragile
    let r = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/tier7")),
        ],
    ));
    let btn =
        find_ref_by_role_and_name(r["snapshot"]["tree"].as_array().unwrap(), "button", "Same")
            .unwrap();
    assert_eq!(
        run_da_in(
            dir.path(),
            &[
                "session",
                "step",
                &id,
                "browser.click",
                "--arg",
                &format!("ref={btn}")
            ]
        )
        .status
        .code(),
        Some(0)
    );

    // Inspect steps.jsonl synthesized locators + export report!
    let log_text = fs::read_to_string(session_dir.join("steps.jsonl")).unwrap();
    let records: Vec<Value> = log_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let synth_locs: Vec<&Value> = records
        .iter()
        .filter_map(|rec| {
            let loc = &rec["synthesized_locator"];
            if loc.is_null() { None } else { Some(loc) }
        })
        .collect();
    assert_eq!(
        synth_locs.len(),
        7,
        "all 7 ref steps must have synthesized locators: {records:?}"
    );
    assert_eq!(synth_locs[0]["testid"], "buy-now");
    assert_eq!(synth_locs[1]["role"], "button");
    assert_eq!(synth_locs[1]["name"], "Publish Post");
    assert_eq!(synth_locs[2]["role"], "textbox");
    assert_eq!(synth_locs[2]["name"], "Search orders");
    assert_eq!(synth_locs[3]["text"], "Order confirmed");
    assert_eq!(synth_locs[4]["css"], "#save-primary");
    assert_eq!(synth_locs[5]["within"]["testid"], "card-alpha");
    assert!(
        synth_locs[5]["css"]
            .as_str()
            .unwrap()
            .contains("action-btn")
            && !synth_locs[5]["css"]
                .as_str()
                .unwrap()
                .contains("css-9f8a7b")
            && !synth_locs[5]["css"].as_str().unwrap().contains("col-2"),
        "tier 6 must exclude generated class and prefer non-digit class: {}",
        synth_locs[5]
    );
    assert!(
        synth_locs[6]["css"].as_str().is_some(),
        "tier 7 must synthesize structural css: {}",
        synth_locs[6]
    );

    let exp_path = dir.path().join("tiers.yaml");
    let exp = json_stdout(&run_da_in(
        dir.path(),
        &["session", "export", &id, "-o", exp_path.to_str().unwrap()],
    ));
    assert_eq!(
        exp["fragile"].as_array().unwrap().len(),
        1,
        "only tier 7 is fragile: {exp}"
    );
    let yaml = fs::read_to_string(&exp_path).unwrap();
    assert!(
        yaml.contains("# fragile:"),
        "YAML must contain fragile comment: {yaml}"
    );

    assert_eq!(
        run_da_in(dir.path(), &["lint", exp_path.to_str().unwrap()])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run_da_in(
            dir.path(),
            &["run", exp_path.to_str().unwrap(), "--no-bundle"]
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_da_in(dir.path(), &["session", "stop", &id])
            .status
            .code(),
        Some(0)
    );
}

#[test]
fn stale_ref_snapshot_scoping_truncation_and_concurrent_browser_step() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let mut routes = BTreeMap::new();
    routes.insert(
        "/page-a".to_string(),
        r##"<!doctype html><html><body>
          <section aria-label="Panel">
            <button onclick="document.getElementById('btn').remove()">Remove</button>
            <button id="btn">Target</button>
          </section>
          <ul><li>1</li><li>2</li><li>3</li><li>4</li><li>5</li><li>6</li><li>7</li><li>8</li></ul>
        </body></html>"##
            .to_string(),
    );
    routes.insert(
        "/page-b".to_string(),
        r##"<!doctype html><html><body><button>Other</button></body></html>"##.to_string(),
    );
    routes.insert(
        "/page-c".to_string(),
        r##"<!doctype html><html><body><label for="cbtn">LabelClick</label><button id="cbtn">Go</button></body></html>"##.to_string(),
    );
    let server = PageServer::start(routes);
    let dir = TempDir::new("browser-stale-scope");
    let id = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/page-a")),
        ],
    ));
    let tree = open["snapshot"]["tree"].as_array().unwrap();
    let target_ref = find_ref_by_role_and_name(tree, "button", "Target").unwrap();
    let panel_ref = find_ref_by_role_and_name(tree, "region", "Panel")
        .or_else(|| find_ref_by_role(tree, "list"))
        .unwrap();

    // Scoped snapshot + truncation test.
    let trunc = json_stdout(&run_da_in(
        dir.path(),
        &["session", "snapshot", &id, "--max-nodes", "3"],
    ));
    assert_eq!(trunc["snapshot"]["truncated"], true, "got: {trunc}");

    let scoped = json_stdout(&run_da_in(
        dir.path(),
        &["session", "snapshot", &id, "--ref", &panel_ref],
    ));
    assert_eq!(scoped["ok"], true, "scoped snapshot must succeed: {scoped}");

    // Navigate to /page-b -> old target_ref from /page-a must fail as stale!
    let _ = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/page-b")),
        ],
    );
    let stale = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            &format!("ref={target_ref}"),
        ],
    );
    assert_ne!(stale.status.code(), Some(0), "stale ref must fail");
    let stale_json = json_stdout(&stale);
    assert!(
        stale_json["step"]["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("snapshot")),
        "stale ref error must instruct to retake snapshot: {stale_json}"
    );

    // Clicking a DOM Text node (`StaticText`) must normalize up to an Element cleanly.
    let page_c = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/page-c")),
        ],
    ));
    let text_ref = find_ref_by_role_and_name(
        page_c["snapshot"]["tree"].as_array().unwrap(),
        "StaticText",
        "LabelClick",
    )
    .expect("StaticText ref inside label must exist");
    let click_text = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            &format!("ref={text_ref}"),
        ],
    );
    assert_eq!(
        click_text.status.code(),
        Some(0),
        "clicking StaticText ref must normalize without Text.getAttribute error: {:?}",
        click_text
    );

    // Concurrent browser step on same session must fail while /slow-page is loading.
    let slow = Command::new(da())
        .current_dir(dir.path())
        .args([
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/slow-page")),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_until = Instant::now() + Duration::from_secs(5);
    while server.slow_hits.load(Ordering::SeqCst) == 0 && Instant::now() < wait_until {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        server.slow_hits.load(Ordering::SeqCst) > 0,
        "slow request must reach server before concurrent lock probe"
    );
    let busy = run_da_in(dir.path(), &["session", "snapshot", &id]);
    assert_ne!(
        busy.status.code(),
        Some(0),
        "concurrent snapshot/step must be rejected"
    );
    let _ = slow.wait_with_output();

    assert_eq!(
        run_da_in(dir.path(), &["session", "stop", &id])
            .status
            .code(),
        Some(0)
    );
}

#[test]
fn session_step_dismisses_unhandled_dialog_and_stays_usable() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let server = PageServer::start(BTreeMap::from([(
        "/dialog".to_string(),
        r#"<!doctype html>
<html>
<head><title>Dialog page</title></head>
<body>
  <h1>Dialog page</h1>
  <button data-testid="alert-button" onclick="alert('session dialog')">Show alert</button>
  <p id="status">ready</p>
</body>
</html>"#
            .to_string(),
    )]));
    let dir = TempDir::new("browser-session-dialog");

    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/dialog")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let open_json = json_stdout(&open);
    let tree = open_json["snapshot"]["tree"].as_array().unwrap();
    let button_ref = find_ref_by_role_and_name(tree, "button", "Show alert")
        .expect("alert button ref must exist");
    let heading_ref =
        find_ref_by_role_and_name(tree, "heading", "Dialog page").expect("heading ref must exist");

    // An unhandled dialog fails the step fast instead of waiting for the timeout.
    let click = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            &format!("ref={button_ref}"),
        ],
    );
    assert_ne!(click.status.code(), Some(0), "dialog must fail the step");
    let click_json = json_stdout(&click);
    let message = click_json["step"]["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("alert") && message.contains("session dialog"),
        "step error must name the dialog type and message: {click_json}"
    );

    // The browser is still usable: a fresh snapshot and a ref read both work.
    let snapshot = run_da_in(dir.path(), &["session", "snapshot", &id]);
    assert_eq!(snapshot.status.code(), Some(0), "{:?}", snapshot);
    let snapshot_json = json_stdout(&snapshot);
    assert!(
        snapshot_json["snapshot"]["tree"]
            .as_array()
            .is_some_and(|tree| !tree.is_empty()),
        "snapshot after a dismissed dialog must still return elements: {snapshot_json}"
    );
    let read = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            &format!("ref={heading_ref}"),
        ],
    );
    assert_eq!(read.status.code(), Some(0), "{:?}", read);
    assert_eq!(json_stdout(&read)["step"]["result"]["text"], "Dialog page");

    // Export keeps the successful steps and reports the failed one.
    let exported = run_da_in(dir.path(), &["session", "export", &id]);
    assert_eq!(exported.status.code(), Some(0), "{:?}", exported);
    let export_json = json_stdout(&exported);
    let skipped = export_json["skipped_steps"].as_array().unwrap();
    assert!(
        skipped
            .iter()
            .any(|step| step["action"].as_str() == Some("browser.click")),
        "the failed click must be listed in skipped_steps: {export_json}"
    );
    let yaml = export_json["yaml"].as_str().unwrap_or_default();
    assert!(
        !yaml.contains("alert-button") && !yaml.contains("Show alert"),
        "the failed dialog step must not be exported: {yaml}"
    );

    assert_eq!(
        run_da_in(dir.path(), &["session", "stop", &id])
            .status
            .code(),
        Some(0)
    );
}

#[test]
fn stop_kills_live_chrome_even_when_debug_port_handle_is_closed() {
    let Some(_guard) = chrome_guard_exclusive() else {
        return;
    };
    let server = PageServer::start(BTreeMap::from([(
        "/p".to_string(),
        "<!doctype html><html><body><p>still alive</p></body></html>".to_string(),
    )]));
    let dir = TempDir::new("browser-closed-port");

    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(started["dir"].as_str().unwrap());

    let open = run_da_dedicated_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/p")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let (real_port, profile_dir) = read_browser_handle(&session_dir);
    assert!(is_port_open(real_port), "Chrome debug port must be open");
    assert!(profile_dir.exists(), "Chrome temp profile must exist");

    // Pick a closed port so CDP connect fails and `is_port_listening(port)` is false
    // while the real detached Chrome process (with `pid` + `profile`) is still alive.
    let closed_listener = support::bind_browser_safe_listener();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let state_path = session_dir.join("state.json");
    let mut state: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).expect("read state.json"))
            .expect("parse state.json");
    let browser_handle = state["handles"]["browser"]
        .as_object_mut()
        .expect("browser handle object");
    let captured_pid = browser_handle["pid"]
        .as_u64()
        .expect("captured browser pid must be present");
    assert!(captured_pid > 0, "captured browser pid must be nonzero");
    browser_handle.insert("port".to_string(), json!(closed_port));
    browser_handle.insert(
        "websocket_url".to_string(),
        json!(format!(
            "ws://127.0.0.1:{closed_port}/devtools/browser/closed"
        )),
    );
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&state).expect("serialize state"),
    )
    .expect("write state.json");

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(
        stop.status.code(),
        Some(0),
        "stop must kill live Chrome by pid {captured_pid} even if debug port is unreachable: stdout={} stderr={}",
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(
        !is_port_open(real_port),
        "real Chrome debug port {real_port} (captured pid {captured_pid}, profile {}) must be closed after stop even when handle port {closed_port} was closed",
        profile_dir.display()
    );
    assert!(
        !profile_dir.exists(),
        "temp profile must be deleted after stop"
    );
    assert!(
        !session_dir.exists(),
        "session dir must be deleted after stop"
    );
}

#[test]
fn stop_reports_error_when_browser_port_remains_listening_after_cleanup() {
    let Some(_guard) = chrome_guard_exclusive() else {
        return;
    };
    let server = PageServer::start(BTreeMap::from([(
        "/p".to_string(),
        "<!doctype html><html><body><p>surviving</p></body></html>".to_string(),
    )]));
    let dir = TempDir::new("browser-stop-failure");

    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(started["dir"].as_str().unwrap());

    let open = run_da_dedicated_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/p")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let (real_port, profile_dir) = read_browser_handle(&session_dir);
    assert!(is_port_open(real_port), "Chrome debug port must be open");

    let state_path = session_dir.join("state.json");
    let original_state = fs::read_to_string(&state_path).expect("read original state.json");
    struct RestoreStopGuard {
        work_dir: PathBuf,
        session_dir: PathBuf,
        session_id: String,
        original_state: String,
        active: bool,
    }
    impl Drop for RestoreStopGuard {
        fn drop(&mut self) {
            if self.active {
                let _ = fs::create_dir_all(&self.session_dir);
                let _ = fs::write(self.session_dir.join("state.json"), &self.original_state);
                let _ = run_da_in(&self.work_dir, &["session", "stop", &self.session_id]);
            }
        }
    }
    let mut guard = RestoreStopGuard {
        work_dir: dir.path().to_path_buf(),
        session_dir: session_dir.clone(),
        session_id: id.clone(),
        original_state: original_state.clone(),
        active: true,
    };

    // Keep a complete, consistent handle whose CDP endpoint cannot be reached
    // and whose pid belongs to an already-exited dummy process, so `stop` cannot
    // close or verify Chrome, must report the surviving listener, and must not
    // delete Chrome's temporary profile while Chrome is still alive.
    let mut dead_child = Command::new(da())
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived dummy process");
    let dead_pid = dead_child.id();
    let _ = dead_child.wait();

    let mut state: Value = serde_json::from_str(&original_state).expect("parse state.json");
    let browser_handle = state["handles"]["browser"]
        .as_object_mut()
        .expect("browser handle object");
    browser_handle.insert("pid".to_string(), json!(dead_pid));
    browser_handle.insert(
        "websocket_url".to_string(),
        json!(format!(
            "ws://127.0.0.1:{real_port}/devtools/browser/unreachable"
        )),
    );
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&state).expect("serialize state"),
    )
    .expect("write tampered state.json");

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(
        stop.status.code(),
        Some(4),
        "stop must exit with environment error when browser remains alive: stdout={} stderr={}",
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr)
    );
    let stop_json = json_stdout(&stop);
    assert_eq!(stop_json["ok"], false, "ok must be false: {stop_json}");
    let errors = stop_json["errors"].as_array().expect("errors array");
    assert!(
        errors.iter().any(|err| {
            err.as_str()
                .is_some_and(|msg| msg.contains(&real_port.to_string()))
        }),
        "errors must report surviving debug port {real_port}: {stop_json}"
    );
    assert!(
        is_port_open(real_port),
        "Chrome debug port {real_port} should still be open before cleanup"
    );
    assert!(
        profile_dir.exists(),
        "temp profile must not be deleted while Chrome is still alive"
    );

    // Restore original handle and confirm real cleanup succeeds cleanly.
    fs::create_dir_all(&session_dir).expect("recreate session dir for cleanup");
    fs::write(&state_path, &original_state).expect("restore state.json");
    let cleanup = run_da_in(dir.path(), &["session", "stop", &id]);
    guard.active = false;
    assert_eq!(cleanup.status.code(), Some(0), "{:?}", cleanup);
    assert!(!is_port_open(real_port));
    assert!(!profile_dir.exists());
    assert!(!session_dir.exists());
}

#[test]
fn stop_refuses_tampered_dead_pid_and_closed_port_when_profile_port_is_still_listening() {
    let Some(_guard) = chrome_guard_exclusive() else {
        return;
    };
    let server = PageServer::start(BTreeMap::from([(
        "/p".to_string(),
        "<!doctype html><html><body><p>surviving</p></body></html>".to_string(),
    )]));
    let dir = TempDir::new("browser-stale-port-unverified-pid");

    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(started["dir"].as_str().unwrap());

    let open = run_da_dedicated_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/p")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let (real_port, profile_dir) = read_browser_handle(&session_dir);
    assert!(is_port_open(real_port), "Chrome debug port must be open");

    let state_path = session_dir.join("state.json");
    let original_state = fs::read_to_string(&state_path).expect("read original state.json");
    struct RestoreStopGuard {
        work_dir: PathBuf,
        session_dir: PathBuf,
        session_id: String,
        original_state: String,
        active: bool,
    }
    impl Drop for RestoreStopGuard {
        fn drop(&mut self) {
            if self.active {
                let _ = fs::create_dir_all(&self.session_dir);
                let _ = fs::write(self.session_dir.join("state.json"), &self.original_state);
                let _ = run_da_in(&self.work_dir, &["session", "stop", &self.session_id]);
            }
        }
    }
    let mut guard = RestoreStopGuard {
        work_dir: dir.path().to_path_buf(),
        session_dir: session_dir.clone(),
        session_id: id.clone(),
        original_state: original_state.clone(),
        active: true,
    };

    let closed_listener = support::bind_browser_safe_listener();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let dead_pid = spawn_dead_pid();

    let mut state: Value = serde_json::from_str(&original_state).expect("parse state.json");
    let browser_handle = state["handles"]["browser"]
        .as_object_mut()
        .expect("browser handle object");
    browser_handle.insert("pid".to_string(), json!(dead_pid));
    browser_handle.insert("port".to_string(), json!(closed_port));
    browser_handle.insert(
        "websocket_url".to_string(),
        json!(format!(
            "ws://127.0.0.1:{closed_port}/devtools/browser/unreachable"
        )),
    );
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&state).expect("serialize state"),
    )
    .expect("write tampered state.json");

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(
        stop.status.code(),
        Some(4),
        "stop must refuse unverified pid while profile DevTools port {real_port} is open: stdout={} stderr={}",
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr)
    );
    let stop_json = json_stdout(&stop);
    assert_eq!(stop_json["ok"], false, "ok must be false: {stop_json}");
    let errors = stop_json["errors"].as_array().expect("errors array");
    assert!(
        errors.iter().any(|err| {
            err.as_str()
                .is_some_and(|msg| msg.contains(&real_port.to_string()))
        }),
        "errors must report surviving profile debug port {real_port}: {stop_json}"
    );
    assert!(
        is_port_open(real_port),
        "unrelated/unverified-pid stop must leave Chrome debug port {real_port} untouched"
    );
    assert!(
        profile_dir.exists(),
        "temp profile must not be deleted while its DevTools port {real_port} is still open"
    );

    fs::create_dir_all(&session_dir).expect("recreate session dir for cleanup");
    fs::write(&state_path, &original_state).expect("restore state.json");
    let cleanup = run_da_in(dir.path(), &["session", "stop", &id]);
    guard.active = false;
    assert_eq!(cleanup.status.code(), Some(0), "{:?}", cleanup);
    assert!(!is_port_open(real_port));
    assert!(!profile_dir.exists());
    assert!(!session_dir.exists());
}

fn spawn_dead_pid() -> u32 {
    let mut child = Command::new(da())
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived dummy process");
    let pid = child.id();
    let _ = child.wait();
    pid
}

fn write_persisted_browser_handle(dir: &Path, id: &str, handle: Value) {
    let state_path = dir.join(".da/sessions").join(id).join("state.json");
    let mut state: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).expect("read state.json"))
            .expect("parse state.json");
    state["handles"]["browser"] = handle;
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&state).expect("serialize state.json"),
    )
    .expect("write state.json");
}

#[test]
fn stop_reap_and_reattach_refuse_tampered_unowned_profile_without_deleting_it() {
    let dir = TempDir::new("browser-unowned-profile");
    let unrelated_dir = dir.path().join("unrelated-user-dir");
    fs::create_dir_all(&unrelated_dir).expect("create unrelated dir");
    let sentinel = unrelated_dir.join("keep.txt");
    fs::write(&sentinel, "do not delete").expect("write sentinel");

    let closed_listener = support::bind_browser_safe_listener();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let dead_pid = spawn_dead_pid();

    let tampered_handle = json!({
        "mode": "launched",
        "websocket_url": format!("ws://127.0.0.1:{closed_port}/devtools/browser/fake"),
        "target_id": "target-1",
        "port": closed_port,
        "pid": dead_pid,
        "profile": unrelated_dir.to_string_lossy(),
        "headless": true,
        "width": 1280,
        "height": 800,
        "connect": null,
        "testid_attribute": "data-testid",
        "refs": {}
    });

    // 1. Reattach via `session snapshot` must reject the unowned profile.
    let s1 = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    write_persisted_browser_handle(dir.path(), &s1, tampered_handle.clone());
    let snap = run_da_in(dir.path(), &["session", "snapshot", &s1]);
    assert_eq!(snap.status.code(), Some(4), "{:?}", snap);
    assert!(
        sentinel.exists(),
        "reattach path must leave unrelated directory intact"
    );

    // 2. `session stop` must reject the unowned profile and leave the directory intact.
    let stop = run_da_in(dir.path(), &["session", "stop", &s1]);
    assert_eq!(
        stop.status.code(),
        Some(4),
        "stop must reject unowned profile: {}",
        String::from_utf8_lossy(&stop.stdout)
    );
    let stop_json = json_stdout(&stop);
    assert_eq!(stop_json["ok"], false, "{stop_json}");
    assert!(
        sentinel.exists(),
        "stop must never recursively delete an unowned profile directory"
    );

    // 3. Idle reap via `session list --idle-timeout-ms 0` must also refuse and preserve it.
    let s2 = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    write_persisted_browser_handle(dir.path(), &s2, tampered_handle);
    let list = run_da_in(dir.path(), &["session", "list", "--idle-timeout-ms", "0"]);
    assert_eq!(
        list.status.code(),
        Some(4),
        "idle reap must report unowned profile refusal: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    let list_json = json_stdout(&list);
    assert_eq!(list_json["ok"], false, "{list_json}");
    assert!(
        sentinel.exists(),
        "idle reap must never recursively delete an unowned profile directory"
    );
}

#[test]
fn stop_refuses_incomplete_and_inconsistent_launched_handles_before_connecting() {
    use std::io::Read;
    use std::net::TcpListener;

    let dir = TempDir::new("browser-bad-handles");
    let incomplete_listener = TcpListener::bind("127.0.0.1:0").expect("bind incomplete listener");
    let incomplete_port = incomplete_listener.local_addr().unwrap().port();
    incomplete_listener
        .set_nonblocking(true)
        .expect("set nonblocking");

    let open_probe_listener = TcpListener::bind("127.0.0.1:0").expect("bind open probe listener");
    let open_probe_port = open_probe_listener.local_addr().unwrap().port();
    open_probe_listener
        .set_nonblocking(true)
        .expect("set nonblocking");

    let accepted_incomplete = Arc::new(AtomicBool::new(false));
    let accepted_incomplete_flag = Arc::clone(&accepted_incomplete);
    let received_cdp_bytes = Arc::new(AtomicBool::new(false));
    let received_cdp_flag = Arc::clone(&received_cdp_bytes);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_flag);
    let server = thread::spawn(move || {
        while !stop_clone.load(Ordering::Relaxed) {
            if let Ok((_stream, _)) = incomplete_listener.accept() {
                accepted_incomplete_flag.store(true, Ordering::SeqCst);
            }
            if let Ok((mut stream, _)) = open_probe_listener.accept() {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                let mut buf = [0u8; 64];
                if let Ok(n) = stream.read(&mut buf)
                    && n > 0
                {
                    received_cdp_flag.store(true, Ordering::SeqCst);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    });

    let dead_pid = spawn_dead_pid();
    let owned_profile = std::env::temp_dir().join(format!("da-chrome-profile-{dead_pid}-999"));
    let other_listener = support::bind_browser_safe_listener();
    let other_port = other_listener.local_addr().unwrap().port();
    drop(other_listener);

    let bad_handles = [
        // Missing pid and profile while pointing at a live listening port.
        json!({
            "mode": "launched",
            "websocket_url": format!("ws://127.0.0.1:{incomplete_port}/devtools/browser/fake"),
            "target_id": "target-1",
            "port": incomplete_port,
            "pid": null,
            "profile": null,
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": "data-testid",
            "refs": {}
        }),
        // Present profile, missing pid, listening port.
        json!({
            "mode": "launched",
            "websocket_url": format!("ws://127.0.0.1:{incomplete_port}/devtools/browser/fake"),
            "target_id": "target-1",
            "port": incomplete_port,
            "pid": null,
            "profile": owned_profile.to_string_lossy(),
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": "data-testid",
            "refs": {}
        }),
        // Inconsistent websocket_url port vs handle port.
        json!({
            "mode": "launched",
            "websocket_url": format!("ws://127.0.0.1:{incomplete_port}/devtools/browser/fake"),
            "target_id": "target-1",
            "port": other_port,
            "pid": dead_pid,
            "profile": owned_profile.to_string_lossy(),
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": "data-testid",
            "refs": {}
        }),
        // Valid-looking handle whose pid does NOT own the listening port (listening port alone is insufficient proof).
        json!({
            "mode": "launched",
            "websocket_url": format!("ws://127.0.0.1:{open_probe_port}/devtools/browser/fake"),
            "target_id": "target-1",
            "port": open_probe_port,
            "pid": dead_pid,
            "profile": owned_profile.to_string_lossy(),
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": "data-testid",
            "refs": {}
        }),
    ];

    for bad_handle in bad_handles {
        let id = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        write_persisted_browser_handle(dir.path(), &id, bad_handle);
        let stop = run_da_in(dir.path(), &["session", "stop", &id]);
        assert_eq!(stop.status.code(), Some(4), "{:?}", stop);
        assert_eq!(json_stdout(&stop)["ok"], false);
    }

    stop_flag.store(true, Ordering::Relaxed);
    let _ = server.join();
    assert!(
        !accepted_incomplete.load(Ordering::SeqCst),
        "dispose_handle must never even connect to incomplete or inconsistent launched handles"
    );
    assert!(
        !received_cdp_bytes.load(Ordering::SeqCst),
        "dispose_handle must never send WebSocket handshake or Browser.close without confirmed pid ownership"
    );
}

#[test]
fn session_steps_and_export_preserve_within_iframe_and_expand_same_origin_snapshot() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let mut routes = BTreeMap::new();
    routes.insert(
        "/host".to_string(),
        r##"<!doctype html>
<html>
<head><title>Frame Host</title></head>
<body>
  <h1>Host Header</h1>
  <iframe id="embed" title="Embedded Form" src="/inner"></iframe>
</body>
</html>"##
            .to_string(),
    );
    routes.insert(
        "/inner".to_string(),
        r##"<!doctype html>
<html>
<body>
  <button id="inner-btn" onclick="document.getElementById('inner-msg').textContent='clicked'">Inner Save</button>
  <p id="inner-msg">idle</p>
</body>
</html>"##
            .to_string(),
    );
    let server = PageServer::start(routes);
    let dir = TempDir::new("browser-session-iframe");

    let id = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/host")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let open_json = json_stdout(&open);
    let tree = open_json["snapshot"]["tree"].as_array().unwrap();
    assert!(
        find_ref_by_role_and_name(tree, "Iframe", "Embedded Form").is_some(),
        "snapshot should include the Iframe node: {tree:?}"
    );
    assert!(
        find_ref_by_role_and_name(tree, "button", "Inner Save").is_some(),
        "snapshot should expand accessible same-origin iframe child nodes: {tree:?}"
    );

    let click_step = json!({
        "browser.click": {
            "css": "#inner-btn",
            "within": { "css": "#embed" }
        }
    })
    .to_string();
    let click = run_da_in(dir.path(), &["session", "step", &id, "--step", &click_step]);
    assert_eq!(click.status.code(), Some(0), "{:?}", click);

    let read_step = json!({
        "browser.read": {
            "css": "#inner-msg",
            "within": { "css": "#embed" }
        },
        "expect": [{ "path": "$.text", "equals": "clicked" }]
    })
    .to_string();
    let read = run_da_in(dir.path(), &["session", "step", &id, "--step", &read_step]);
    assert_eq!(read.status.code(), Some(0), "{:?}", read);

    let exported_path = dir.path().join("iframe_replay.yaml");
    let export = run_da_in(
        dir.path(),
        &[
            "session",
            "export",
            &id,
            "-o",
            exported_path.to_str().unwrap(),
            "--name",
            "Session iframe replay",
        ],
    );
    assert_eq!(export.status.code(), Some(0), "{:?}", export);
    let yaml = fs::read_to_string(&exported_path).expect("read exported YAML");
    assert!(
        yaml.contains("within:") && yaml.contains("#embed"),
        "exported YAML must preserve explicit within iframe locator:\n{yaml}"
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{:?}", stop);

    let replay = run_da_in(
        dir.path(),
        &["run", exported_path.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(replay.status.code(), Some(0), "{:?}", replay);
}

#[test]
fn session_step_uploads_files_through_a_ref_and_exports_a_replayable_step() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let mut routes = BTreeMap::new();
    routes.insert(
        "/upload".to_string(),
        r##"<!doctype html>
<html>
<head><title>Session Upload</title></head>
<body>
  <label for="avatar-file">Avatar</label>
  <input id="avatar-file" name="avatar" type="file">
  <p id="file-events">idle</p>
  <script>
  var avatarNode = document.getElementById('avatar-file');
  var avatarEvents = document.getElementById('file-events');
  avatarNode.addEventListener('change', function () {
    var names = [];
    for (var i = 0; i < avatarNode.files.length; i++) names.push(avatarNode.files[i].name);
    avatarEvents.textContent = 'avatar-file:' + avatarNode.files.length + ':' + names.join(',');
  });
  </script>
</body>
</html>"##
            .to_string(),
    );
    let server = PageServer::start(routes);
    let dir = TempDir::new("browser-session-upload");
    // `da session` resolves a relative `files` path against the working
    // directory, and the exported case is replayed from the same directory.
    dir.write("avatar.txt", "session avatar bytes\n");

    let id = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/upload")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let tree = json_stdout(&open)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let avatar_ref = find_ref_by_role_and_name(&tree, "button", "Avatar")
        .unwrap_or_else(|| panic!("the file input must be in the snapshot: {tree:?}"));

    let upload = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.upload",
            "--arg",
            &format!("ref={avatar_ref}"),
            "--arg",
            "files=[\"avatar.txt\"]",
        ],
    );
    assert_eq!(
        upload.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&upload.stdout),
        String::from_utf8_lossy(&upload.stderr)
    );
    let upload_json = json_stdout(&upload);
    assert_eq!(
        upload_json["step"]["result"]["files"],
        json!(1),
        "{upload_json}"
    );
    assert_eq!(
        upload_json["step"]["result"]["names"],
        json!(["avatar.txt"]),
        "{upload_json}"
    );

    // The page's own change handler saw the file, which proves Chrome fired the
    // events for the CDP file assignment.
    let read = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.read:\n  css: \"#file-events\"\nexpect:\n  - path: $.text\n    equals: \"avatar-file:1:avatar.txt\"\n",
    );
    assert_eq!(read.status.code(), Some(0), "{:?}", read);

    // Export replaces the ref with the synthesized locator and keeps `files`.
    let exported_path = dir.path().join("avatar-flow.yaml");
    let export = run_da_in(
        dir.path(),
        &[
            "session",
            "export",
            &id,
            "-o",
            exported_path.to_str().unwrap(),
            "--name",
            "Session upload replay",
        ],
    );
    assert_eq!(export.status.code(), Some(0), "{:?}", export);
    let yaml = fs::read_to_string(&exported_path).expect("read exported YAML");
    assert!(
        !yaml.contains("ref:"),
        "exported YAML must not contain a ref:\n{yaml}"
    );
    assert!(
        yaml.contains("browser.upload") && yaml.contains("avatar.txt"),
        "exported YAML must keep the upload step and its files:\n{yaml}"
    );

    let lint = run_da_in(dir.path(), &["lint", exported_path.to_str().unwrap()]);
    assert_eq!(
        lint.status.code(),
        Some(0),
        "exported YAML failed lint: {}",
        String::from_utf8_lossy(&lint.stdout)
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{:?}", stop);

    let replay = run_da_in(
        dir.path(),
        &["run", exported_path.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "exported YAML failed da run replay: {}",
        String::from_utf8_lossy(&replay.stdout)
    );
}

#[test]
fn da_session_start_observe_browser_network_collects_requests_across_steps() {
    let Some(_guard) = chrome_guard() else {
        return;
    };

    let server = support::TestServer::start();
    let dir = TempDir::new("browser-session-network");
    let closed = support::closed_port();
    let url = server.url(&format!(
        "/browser/network?case=session&closed={closed}&delay=1500"
    ));

    let start = run_da_in(
        dir.path(),
        &["session", "start", "--observe", "net=browser.network"],
    );
    assert_eq!(
        start.status.code(),
        Some(0),
        "session start failed: {}",
        String::from_utf8_lossy(&start.stdout)
    );
    let id = json_stdout(&start)["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={url}"),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);

    let click = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            "css=#net-all",
        ],
    );
    assert_eq!(click.status.code(), Some(0), "{:?}", click);

    let wait_step = "browser.wait:\n  css: \"#network-done\"\nexpect:\n  - path: $.observed.net.requests[0].method\n    exists: true\nsave:\n  first_req_url: $.observed.net.requests[0].url\n";
    let wait = run_da_stdin(dir.path(), &["session", "step", &id], wait_step);
    assert_eq!(
        wait.status.code(),
        Some(0),
        "wait step failed: {}",
        String::from_utf8_lossy(&wait.stdout)
    );
    let wait_json = json_stdout(&wait);
    let reqs = wait_json["step"]["result"]["observed"]["net"]["requests"]
        .as_array()
        .expect("observed.net.requests array");
    assert!(
        reqs.iter().any(|r| {
            r["method"] == "POST"
                && r["url"]
                    .as_str()
                    .is_some_and(|u| u.contains("/health?kind=post"))
                && r["status"] == 200
        }),
        "expected /health POST request in observed.net.requests: {reqs:?}"
    );
    assert!(
        reqs.iter().any(|r| {
            r["url"]
                .as_str()
                .is_some_and(|u| u.contains("/nowhere?kind=missing"))
                && r["status"] == 404
        }),
        "expected /nowhere 404 request in observed.net.requests: {reqs:?}"
    );

    let steps_path = dir
        .path()
        .join(".da/sessions")
        .join(&id)
        .join("steps.jsonl");
    let jsonl = fs::read_to_string(&steps_path).expect("steps.jsonl");
    let last: Value =
        serde_json::from_str(jsonl.lines().last().expect("last line")).expect("last line json");
    assert!(last["started_at_ms"].as_u64().is_some_and(|t| t > 0));
    assert!(last["duration_ms"].as_u64().is_some());
    assert!(last["result"]["observed"]["net"]["requests"].is_array());

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{:?}", stop);
}

#[test]
fn session_export_preserves_saved_var_in_set_cookies_and_refuses_inline_secrets() {
    let Some(_guard) = chrome_guard() else {
        return;
    };

    let server = support::TestServer::start();
    let dir = TempDir::new("browser-session-cookie-export");
    let base = server.url("");

    let id = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let open_step = format!("browser.open:\n  url: \"{base}/health\"\n");
    let s0 = run_da_stdin(dir.path(), &["session", "step", &id], &open_step);
    assert_eq!(
        s0.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&s0.stdout)
    );

    let read_step = "browser.read:\n  css: \"body\"\nsave:\n  tok: $.text\n";
    let s1 = run_da_stdin(dir.path(), &["session", "step", &id], read_step);
    assert_eq!(
        s1.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&s1.stdout)
    );

    let cookie_step = format!(
        "browser.set_cookies:\n  cookies:\n    - name: sid\n      value: \"${{tok}}\"\n      url: \"{base}/\"\n"
    );
    let s2 = run_da_stdin(dir.path(), &["session", "step", &id], &cookie_step);
    assert_eq!(
        s2.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&s2.stdout)
    );
    let s2_json = json_stdout(&s2);
    assert_eq!(s2_json["step"]["args"]["cookies"][0]["value"], "***");

    let steps_path = dir
        .path()
        .join(".da/sessions")
        .join(&id)
        .join("steps.jsonl");
    let jsonl = fs::read_to_string(&steps_path).expect("steps.jsonl");
    let line3: Value =
        serde_json::from_str(jsonl.lines().nth(2).expect("third record")).expect("record json");
    assert_eq!(line3["raw_args"]["cookies"][0]["value"], "${tok}");

    let exported_path = dir.path().join("exported.yaml");
    let export = run_da_in(
        dir.path(),
        &[
            "session",
            "export",
            &id,
            "-o",
            exported_path.to_str().expect("utf8 path"),
        ],
    );
    assert_eq!(
        export.status.code(),
        Some(0),
        "export failed: stdout={} stderr={}",
        String::from_utf8_lossy(&export.stdout),
        String::from_utf8_lossy(&export.stderr)
    );
    let export_json = json_stdout(&export);
    assert_eq!(export_json["skipped_steps"], json!([]));
    let yaml = export_json["yaml"].as_str().expect("exported yaml");
    assert!(
        yaml.contains("${tok}"),
        "expected ${{tok}} in yaml:\n{yaml}"
    );
    assert!(!yaml.contains("***"), "unexpected *** in yaml:\n{yaml}");

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{:?}", stop);

    let replay = run_da_in(
        dir.path(),
        &[
            "run",
            exported_path.to_str().expect("utf8 path"),
            "--no-bundle",
        ],
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "replay failed: stdout={} stderr={}",
        String::from_utf8_lossy(&replay.stdout),
        String::from_utf8_lossy(&replay.stderr)
    );

    // Pre-open browser.set_cookies under --trace-steps must skip step_evidence cleanly without error files.
    let preopen_case = dir.write(
        "preopen.yaml",
        &format!(
            "name: Preopen cookie\nvars:\n  tok: \"preopen-val\"\nsteps:\n  - browser.set_cookies:\n      cookies:\n        - name: sid\n          value: \"${{tok}}\"\n          url: \"{base}/\"\n"
        ),
    );
    let trace_dir = dir.path().join("trace-bundle");
    let preopen_run = run_da_in(
        dir.path(),
        &[
            "run",
            preopen_case.to_str().expect("utf8 path"),
            "--record",
            trace_dir.to_str().expect("utf8 path"),
            "--trace-steps",
            "--no-bundle",
        ],
    );
    assert_eq!(preopen_run.status.code(), Some(0));
    assert!(
        !trace_dir.join("trace/steps/1").exists(),
        "pre-open browser.set_cookies must not write a noisy error trace group"
    );

    // Inline literal cookie value is redacted in steps.jsonl and refused on export.
    let id2 = json_stdout(&run_da_in(dir.path(), &["session", "start"]))["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();
    let inline_cookie = format!(
        "browser.set_cookies:\n  cookies:\n    - name: sid\n      value: \"inline-s3cr3t-cookie\"\n      url: \"{base}/\"\n"
    );
    let inline_step = run_da_stdin(dir.path(), &["session", "step", &id2], &inline_cookie);
    assert_eq!(inline_step.status.code(), Some(0));
    let jsonl2 = fs::read_to_string(
        dir.path()
            .join(".da/sessions")
            .join(&id2)
            .join("steps.jsonl"),
    )
    .expect("steps.jsonl");
    assert!(!jsonl2.contains("inline-s3cr3t-cookie"));
    let inline_export = run_da_in(dir.path(), &["session", "export", &id2]);
    assert_ne!(
        inline_export.status.code(),
        Some(0),
        "inline redacted secret must fail export"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&inline_export.stdout),
        String::from_utf8_lossy(&inline_export.stderr)
    );
    assert!(combined.contains("browser.set_cookies"), "{combined}");
    let _ = run_da_in(dir.path(), &["session", "stop", &id2]);
}

fn run_da_env(dir: &Path, args: &[&str], envs: &[(&str, String)]) -> Output {
    let mut cmd = support::da_pooled_command(da());
    cmd.current_dir(dir).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run da with env")
}

fn devtools_http_get_or_post(port: u16, method: &str, path: &str) -> String {
    use std::io::Read;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect devtools");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).expect("write request");
    let mut bytes = Vec::new();
    let _ = stream.read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    text.split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default()
}

#[test]
fn session_computer_use_scroll_hover_drag_export_replay_and_optional_skip() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let html = r##"<!doctype html>
<html>
<head><meta charset="utf-8"><style>
  body { margin: 0; font-family: sans-serif; height: 2000px; }
  #hover-btn { margin: 16px; padding: 8px 16px; }
  #hover-tip { display: none; }
  #hover-wrap:hover #hover-tip { display: inline; }
  .dnd { display: flex; gap: 32px; margin: 16px; }
  #card { width: 100px; height: 48px; border: 1px solid #333; }
  #bin { width: 120px; height: 48px; border: 1px dashed #333; }
  #box { margin: 16px; width: 200px; height: 80px; overflow: auto; border: 1px solid #666; }
  #box-in { height: 400px; }
  #far-cta { position: absolute; left: 40px; top: 1300px; }
</style></head>
<body>
  <div id="hover-wrap">
    <button id="hover-btn">Inspect Menu</button>
    <span id="hover-tip">Hover Revealed</span>
  </div>
  <div class="dnd">
    <button id="card" draggable="true">Drag Card</button>
    <div id="bin" role="region" aria-label="Drop Bin">Drop Here</div>
  </div>
  <div id="box" role="region" aria-label="Scroll Panel"><div id="box-in">Inside</div></div>
  <button id="far-cta" onclick="document.getElementById('status').textContent = 'cta-clicked'">Far Action</button>
  <div id="status">init</div>
  <script>
    const card = document.getElementById('card');
    const bin = document.getElementById('bin');
    card.addEventListener('dragstart', e => e.dataTransfer.setData('text/plain', 'session-card'));
    bin.addEventListener('dragover', e => e.preventDefault());
    bin.addEventListener('drop', e => {
      e.preventDefault();
      document.getElementById('status').textContent =
        e.dataTransfer.getData('text/plain') + ':scroll=' + Math.round(document.getElementById('box').scrollTop);
    });
  </script>
</body>
</html>"##;

    let server = PageServer::start(BTreeMap::from([("/cu".to_string(), html.to_string())]));
    let dir = TempDir::new("session-cu-export");
    let started = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(started.status.code(), Some(0), "{:?}", started);
    let id = json_stdout(&started)["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/cu")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{:?}", open);
    let tree = json_stdout(&open)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();

    let hover_ref = find_ref_by_role_and_name(&tree, "button", "Inspect Menu").expect("hover ref");
    let s_hover = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        &format!("browser.hover:\n  ref: {hover_ref}\n"),
    );
    assert_eq!(s_hover.status.code(), Some(0), "{:?}", s_hover);

    let after_hover_tree = json_stdout(&s_hover)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let panel_ref =
        find_ref_by_role_and_name(&after_hover_tree, "region", "Scroll Panel").expect("panel ref");
    let s_scroll_box = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        &format!("browser.scroll:\n  ref: {panel_ref}\n  delta_y: 120\n"),
    );
    assert_eq!(s_scroll_box.status.code(), Some(0), "{:?}", s_scroll_box);

    let after_scroll_tree = json_stdout(&s_scroll_box)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let card_ref =
        find_ref_by_role_and_name(&after_scroll_tree, "button", "Drag Card").expect("card ref");
    let bin_ref =
        find_ref_by_role_and_name(&after_scroll_tree, "region", "Drop Bin").expect("bin ref");
    let s_drag = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        &format!("browser.drag:\n  from:\n    ref: {card_ref}\n  to:\n    ref: {bin_ref}\n"),
    );
    assert_eq!(
        s_drag.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&s_drag.stdout),
        String::from_utf8_lossy(&s_drag.stderr)
    );

    // Optional failed drag referencing one live ref and one missing ref must NOT leak raw `ref:` into export.
    let after_drag_tree = json_stdout(&s_drag)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let card_ref2 =
        find_ref_by_role_and_name(&after_drag_tree, "button", "Drag Card").expect("card ref 2");
    let s_opt_drag = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        &format!(
            "browser.drag:\n  from:\n    ref: {card_ref2}\n  to:\n    ref: e99999\noptional: true\n"
        ),
    );
    assert_eq!(s_opt_drag.status.code(), Some(0), "{:?}", s_opt_drag);

    let after_opt_tree = json_stdout(&s_opt_drag)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let far_ref =
        find_ref_by_role_and_name(&after_opt_tree, "button", "Far Action").expect("far ref");
    let s_scroll_view = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        &format!("browser.scroll:\n  ref: {far_ref}\n  into_view: true\n"),
    );
    assert_eq!(s_scroll_view.status.code(), Some(0), "{:?}", s_scroll_view);

    let s_coord_hover = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.hover:\n  at:\n    x: 40\n    y: 40\n",
    );
    assert_eq!(s_coord_hover.status.code(), Some(0), "{:?}", s_coord_hover);

    let exported = dir.path().join("cu-replay.yaml");
    let exp = run_da_in(
        dir.path(),
        &[
            "session",
            "export",
            &id,
            "-o",
            exported.to_str().unwrap(),
            "--name",
            "CU Session Export",
        ],
    );
    assert_eq!(
        exp.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&exp.stdout),
        String::from_utf8_lossy(&exp.stderr)
    );

    let yaml = fs::read_to_string(&exported).expect("read exported yaml");
    assert!(
        !yaml.contains("ref:"),
        "exported YAML must not contain raw refs:\n{yaml}"
    );
    assert!(
        yaml.contains("browser.drag")
            && yaml.contains("browser.hover")
            && yaml.contains("browser.scroll")
            && yaml.contains("viewport:"),
        "exported YAML must include synthesized CU steps and pinned viewport:\n{yaml}"
    );

    let lint = run_da_in(dir.path(), &["lint", exported.to_str().unwrap()]);
    assert_eq!(
        lint.status.code(),
        Some(0),
        "lint failed:\n{}",
        String::from_utf8_lossy(&lint.stdout)
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{:?}", stop);

    let replay = run_da_in(
        dir.path(),
        &["run", exported.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "replay failed:\n{}",
        String::from_utf8_lossy(&replay.stdout)
    );
}

#[test]
fn session_clipboard_redacts_env_secret_in_logs_state_and_export() {
    let Some(_guard) = chrome_guard_exclusive() else {
        return;
    };
    let server = PageServer::start(BTreeMap::from([(
        "/clip-session".to_string(),
        r##"<!doctype html>
<html>
<body>
  <button id="check" onclick="navigator.clipboard.readText().then(t => document.getElementById('len').textContent = 'len:' + String(t.length))">Check</button>
  <div id="len">len:0</div>
</body>
</html>"##
            .to_string(),
    )]));
    let dir = TempDir::new("session-clip-secrets");
    let secret = "session-clip-secret-4242";
    let envs = [("DA_SESSION_CLIP_SECRET", secret.to_string())];

    let started = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(started.status.code(), Some(0));
    let id = json_stdout(&started)["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_dedicated_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/clip-session")),
        ],
    );
    assert_eq!(open.status.code(), Some(0));

    let set_step = run_da_env(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.set_clipboard",
            "--arg",
            "text=${env:DA_SESSION_CLIP_SECRET}",
        ],
        &envs,
    );
    assert_eq!(set_step.status.code(), Some(0), "{:?}", set_step);

    // Verify browser received real 24-character string, not `***`.
    let read_len = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.click:\n  css: \"#check\"\n",
    );
    assert_eq!(read_len.status.code(), Some(0), "{:?}", read_len);
    let wait_len = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.wait:\n  text: \"len:24\"\n",
    );
    assert_eq!(wait_len.status.code(), Some(0), "{:?}", wait_len);

    // Reading & saving clipboard must redact across stdout, steps.jsonl, and state.json.
    let mut read_cmd = Command::new(da());
    read_cmd
        .current_dir(dir.path())
        .args(["session", "step", &id])
        .env("DA_SESSION_CLIP_SECRET", secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = read_cmd.spawn().expect("spawn");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"browser.read_clipboard: {}\nsave:\n  saved_clip: $.text\n")
        .unwrap();
    let saved_out = child.wait_with_output().expect("wait");
    assert_eq!(saved_out.status.code(), Some(0), "{:?}", saved_out);
    let stdout_text = String::from_utf8_lossy(&saved_out.stdout);
    assert!(
        !stdout_text.contains(secret),
        "raw clipboard secret leaked to session stdout: {stdout_text}"
    );
    let saved_json = json_stdout(&saved_out);
    assert_eq!(saved_json["step"]["result"]["text"], json!("***"));

    let exported = dir.path().join("clip-export.yaml");
    let exp = run_da_in(
        dir.path(),
        &["session", "export", &id, "-o", exported.to_str().unwrap()],
    );
    assert_eq!(exp.status.code(), Some(0), "{:?}", exp);
    let exp_yaml = fs::read_to_string(&exported).expect("export yaml");
    assert!(
        exp_yaml.contains("${env:DA_SESSION_CLIP_SECRET}") && !exp_yaml.contains(secret),
        "exported YAML must keep env placeholder and redact secret:\n{exp_yaml}"
    );

    let session_dir = dir.path().join(".da/sessions").join(&id);
    for file_name in ["steps.jsonl", "state.json"] {
        let p = session_dir.join(file_name);
        let contents = fs::read_to_string(&p).expect("read session artifact");
        assert!(
            !contents.contains(secret),
            "raw clipboard secret leaked into {}:\n{}",
            p.display(),
            contents
        );
    }

    let _ = run_da_in(dir.path(), &["session", "stop", &id]);
}

#[test]
fn session_connect_closed_tab_fails_fast_as_environment_and_preserves_user_tab() {
    let Some(_guard) = chrome_guard_exclusive() else {
        return;
    };
    let server = PageServer::start(BTreeMap::from([
        (
            "/user".to_string(),
            "<!doctype html><html><title>User Tab</title><body><div id='user-ok'>alive</div></body></html>"
                .to_string(),
        ),
        (
            "/owned".to_string(),
            "<!doctype html><html><title>Owned Tab</title><body><button id='target'>Act</button></body></html>"
                .to_string(),
        ),
    ]));
    let dir = TempDir::new("session-connect-closed-tab");

    // Host browser session simulating the user's open Chrome with an existing `/user` tab.
    let s1 = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(s1.status.code(), Some(0));
    let id1 = json_stdout(&s1)["session_id"].as_str().unwrap().to_string();
    let open1 = run_da_dedicated_in(
        dir.path(),
        &[
            "session",
            "step",
            &id1,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/user")),
        ],
    );
    assert_eq!(open1.status.code(), Some(0), "{:?}", open1);
    let (port, _) = read_browser_handle(&dir.path().join(".da/sessions").join(&id1));

    // Second session connects to that Chrome and opens its own `/owned` tab.
    let s2 = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(s2.status.code(), Some(0));
    let id2 = json_stdout(&s2)["session_id"].as_str().unwrap().to_string();
    let open2 = run_da_stdin(
        dir.path(),
        &["session", "step", &id2],
        &format!(
            "browser.open:\n  connect: \"http://127.0.0.1:{port}\"\n  url: \"{}\"\n",
            server.url("/owned")
        ),
    );
    assert_eq!(open2.status.code(), Some(0), "{:?}", open2);
    let tree2 = json_stdout(&open2)["snapshot"]["tree"]
        .as_array()
        .unwrap()
        .clone();
    let target_ref = find_ref_by_role_and_name(&tree2, "button", "Act").expect("Act ref");

    // While `/owned` is still alive, connected sessions must reject clipboard steps
    // with exit code 4 (Environment) so external/host clipboard state is never touched.
    for (clip_label, clip_yaml) in [
        (
            "connect-set-clip",
            "browser.set_clipboard:\n  text: \"probe\"\n",
        ),
        ("connect-read-clip", "browser.read_clipboard: {}\n"),
    ] {
        let rejected = run_da_stdin(dir.path(), &["session", "step", &id2], clip_yaml);
        assert_eq!(
            rejected.status.code(),
            Some(4),
            "{clip_label} in connected session must return Environment exit 4, got stdout={}\nstderr={}",
            String::from_utf8_lossy(&rejected.stdout),
            String::from_utf8_lossy(&rejected.stderr)
        );
    }

    // Externally close ONLY the `/owned` tab via DevTools HTTP endpoint.
    let tabs: Value = serde_json::from_str(&devtools_http_get_or_post(port, "GET", "/json/list"))
        .expect("list tabs");
    let owned_tab_id = tabs
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["url"].as_str().is_some_and(|u| u.contains("/owned")))
        .and_then(|t| t["id"].as_str())
        .expect("find owned tab id");
    let _ = devtools_http_get_or_post(port, "GET", &format!("/json/close/{owned_tab_id}"));

    // Poll briefly until Chrome actually removes `/owned` from `/json/list`.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let cur: Value =
            serde_json::from_str(&devtools_http_get_or_post(port, "GET", "/json/list"))
                .unwrap_or_else(|_| json!([]));
        if !cur
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["id"].as_str() == Some(owned_tab_id))
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    // Running Computer Use steps against the externally closed tab must fail fast with exit code 4 (Environment).
    for (label, stdin_yaml) in [
        (
            "scroll-ref",
            format!("browser.scroll:\n  ref: {target_ref}\n"),
        ),
        (
            "hover-ref",
            format!("browser.hover:\n  ref: {target_ref}\n"),
        ),
        (
            "drag-ref",
            format!(
                "browser.drag:\n  from: {{ ref: {target_ref} }}\n  to: {{ ref: {target_ref} }}\n"
            ),
        ),
    ] {
        let failed = run_da_stdin(dir.path(), &["session", "step", &id2], &stdin_yaml);
        assert_eq!(
            failed.status.code(),
            Some(4),
            "{label} on externally closed owned tab must return Environment exit 4, got stdout={}\nstderr={}",
            String::from_utf8_lossy(&failed.stdout),
            String::from_utf8_lossy(&failed.stderr)
        );
    }

    // Cleanup s2; user's `/user` tab in s1 must still be alive and readable!
    let _ = run_da_in(dir.path(), &["session", "stop", &id2]);
    let check_user = run_da_stdin(
        dir.path(),
        &["session", "step", &id1],
        "browser.read:\n  css: \"#user-ok\"\nexpect:\n  - path: $.text\n    equals: \"alive\"\n",
    );
    assert_eq!(
        check_user.status.code(),
        Some(0),
        "user tab must remain untouched after owned tab death and stop: {:?}",
        check_user
    );
    let _ = run_da_in(dir.path(), &["session", "stop", &id1]);
}

const BROWSER_MOCK_HOOK_RS: &str = r#"
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Read, Write};

fn parse_kv(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() {
    let cfg_path = env::args().nth(1).expect("cfg path");
    let cfg = parse_kv(&fs::read_to_string(&cfg_path).expect("read cfg"));
    let mut stdin_bytes = Vec::new();
    let _ = io::stdin().read_to_end(&mut stdin_bytes);
    let stdin_text = String::from_utf8_lossy(&stdin_bytes).into_owned();
    if let Some(req_file) = cfg.get("request_file") {
        let _ = fs::write(req_file, &stdin_bytes);
    }
    let model = cfg.get("model").map(String::as_str).unwrap_or("mock-vlm-1");
    let latency = cfg.get("latency_ms").map(String::as_str).unwrap_or("42");
    let trace_id = cfg.get("trace_id").map(String::as_str).unwrap_or("tr-browser-1");

    let result = if stdin_text.contains("\"model/select_ref\"") {
        let r = cfg.get("select_ref").map(String::as_str).unwrap_or("e1");
        format!(
            "{{\"ref\":{},\"confidence\":0.95,\"model\":{},\"latency_ms\":{latency},\"usage\":{{\"prompt_tokens\":40,\"completion_tokens\":2}},\"trace_id\":{}}}",
            json_escape(r),
            json_escape(model),
            json_escape(trace_id),
        )
    } else if stdin_text.contains("\"model/locate\"") {
        let x = cfg.get("locate_x").map(String::as_str).unwrap_or("100");
        let y = cfg.get("locate_y").map(String::as_str).unwrap_or("112");
        format!(
            "{{\"x\":{x},\"y\":{y},\"confidence\":0.92,\"model\":{},\"latency_ms\":{latency},\"usage\":{{\"prompt_tokens\":320,\"completion_tokens\":6}},\"trace_id\":{}}}",
            json_escape(model),
            json_escape(trace_id),
        )
    } else {
        let passed = cfg.get("judge_passed").map(String::as_str).unwrap_or("true");
        let rationale = cfg.get("judge_rationale").map(String::as_str).unwrap_or("verified");
        format!(
            "{{\"passed\":{passed},\"rationale\":{},\"confidence\":0.97,\"model\":{},\"latency_ms\":{latency},\"usage\":{{\"prompt_tokens\":90,\"completion_tokens\":12}},\"trace_id\":{}}}",
            json_escape(rationale),
            json_escape(model),
            json_escape(trace_id),
        )
    };
    let _ = writeln!(io::stdout(), "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{result}}}");
    let _ = io::stdout().flush();
}
"#;

fn compile_browser_mock_hook(dir: &Path) -> PathBuf {
    let src = dir.join("browser_mock_hook.rs");
    fs::write(&src, BROWSER_MOCK_HOOK_RS).expect("write browser_mock_hook.rs");
    let out = dir.join(if cfg!(windows) {
        "browser_mock_hook.exe"
    } else {
        "browser_mock_hook"
    });
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let status = Command::new(rustc)
        .arg(&src)
        .arg("-O")
        .arg("-o")
        .arg(&out)
        .status()
        .expect("compile browser_mock_hook.rs");
    assert!(status.success(), "rustc failed for browser_mock_hook.rs");
    out
}

#[test]
fn browser_model_hooks_select_ref_locate_masked_pixels_canvas_fallback_and_replay() {
    let Some(_guard) = chrome_guard() else {
        return;
    };

    let xorigin_child_html = r##"<!doctype html><html><body style="margin:0;background:#ff00ff"><input id="xpw" type="password" value="Sup3rSecret!" style="position:fixed;left:10px;top:10px;width:180px;height:40px;background:#ff00ff;border:0"></body></html>"##.to_string();
    let xorigin_server =
        PageServer::start(BTreeMap::from([("/child".to_string(), xorigin_child_html)]));
    let xorigin_child_url = xorigin_server.url("/child");

    let same_wrapper_html = format!(
        r##"<!doctype html><html><body style="margin:0;background:#f4f4f4"><iframe id="inner-xframe" src="{xorigin_child_url}" onload="window.parent.document.getElementById('save-btn').setAttribute('data-nested-xframe-loaded', '1')" style="position:fixed;left:10px;top:10px;width:220px;height:80px;border:0"></iframe></body></html>"##
    );

    let page_html = format!(
        r##"<!doctype html>
<html>
<head>
  <title>Model Hook Lab</title>
  <style>
    html, body {{ margin: 0; padding: 0; background: #f4f4f4; }}
    #pw {{
      position: fixed;
      left: 20px;
      top: 20px;
      width: 180px;
      height: 40px;
      background: #ffffff;
      color: #ff0000;
      border: 0;
      padding: 0;
      margin: 0;
      font-size: 24px;
    }}
    #save-btn {{
      position: fixed;
      left: 20px;
      top: 90px;
      width: 160px;
      height: 44px;
      background: rgb(0, 200, 80);
      color: #ffffff;
      border: 0;
    }}
    #jev-btn {{
      position: fixed;
      left: 220px;
      top: 90px;
      width: 160px;
      height: 44px;
    }}
    #board {{
      position: fixed;
      left: 20px;
      top: 160px;
      background: #224488;
      display: block;
    }}
  </style>
</head>
<body>
  <label for="pw" style="position:fixed;left:420px;top:20px;">Password</label>
  <input id="pw" type="password" />
  <button id="save-btn" data-testid="save-btn" onclick="document.getElementById('log').textContent += '[btn]';">Save Action</button>
  <button id="jev-btn" onclick="document.getElementById('log').textContent += '[jev]';">Jev Target</button>
  <canvas id="board" width="200" height="100"></canvas>
  <iframe id="xorigin-frame" src="{xorigin_child_url}" onload="document.getElementById('save-btn').setAttribute('data-xframe-loaded', '1')" style="position:fixed;left:420px;top:160px;width:220px;height:80px;border:0"></iframe>
  <iframe id="nested-same-frame" src="/same-wrapper" style="position:fixed;left:420px;top:260px;width:240px;height:100px;border:0"></iframe>
  <p id="log" style="position:fixed;left:420px;top:90px;"></p>
  <script>
    document.getElementById('board').addEventListener('click', function (ev) {{
      var r = this.getBoundingClientRect();
      var ox = Math.round(ev.clientX - r.left);
      var oy = Math.round(ev.clientY - r.top);
      document.getElementById('log').textContent += '[canvas:' + ox + ',' + oy + ']';
    }});
  </script>
</body>
</html>"##
    );

    let server = PageServer::start(BTreeMap::from([
        ("/model-lab".to_string(), page_html),
        ("/same-wrapper".to_string(), same_wrapper_html),
    ]));
    let dir = TempDir::new("browser-model-hooks");
    let hook_bin = compile_browser_mock_hook(dir.path());
    let hook_str = hook_bin.to_str().unwrap();
    let req_file = dir.path().join("hook_req.json");
    let cfg_path = dir.path().join("hook.cfg");
    fs::write(&cfg_path, format!("request_file={}\n", req_file.display())).unwrap();
    let cfg_str = cfg_path.to_str().unwrap();
    let secret = "Sup3rS3cr3tPw999!";

    let run_env = |args: &[&str]| -> Output {
        Command::new(da())
            .current_dir(dir.path())
            .args(args)
            .env("DA_BROWSER_HOOK_SECRET", secret)
            .output()
            .expect("run da")
    };

    // 1. Start session with `--model-hook`.
    let started = json_stdout(&run_env(&[
        "session",
        "start",
        "--model-hook",
        hook_str,
        "--model-hook-arg",
        cfg_str,
    ]));
    let id = started["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(started["dir"].as_str().unwrap());

    // 2. Open page at explicit 1280x720, wait for cross-origin iframes, and type secret password into `#pw`.
    let open = json_stdout(&run_env(&[
        "session",
        "step",
        &id,
        "browser.open",
        "--arg",
        &format!("url={}", server.url("/model-lab")),
        "--arg",
        "width=1280",
        "--arg",
        "height=720",
        "--arg",
        "mask_inputs=true",
    ]));
    assert_eq!(open["ok"], true, "{open}");
    let wait_frames = json_stdout(&run_env(&[
        "session",
        "step",
        &id,
        "browser.wait",
        "--arg",
        "css=#save-btn[data-xframe-loaded='1'][data-nested-xframe-loaded='1']",
    ]));
    assert_eq!(wait_frames["ok"], true, "{wait_frames}");
    let tree = wait_frames["snapshot"]["tree"].as_array().unwrap();
    let pw_ref = find_ref_by_role_and_name(tree, "textbox", "Password").expect("pw ref");

    let mut type_cmd = Command::new(da());
    type_cmd
        .current_dir(dir.path())
        .args(["session", "step", &id, "-f", "-"])
        .env("DA_BROWSER_HOOK_SECRET", secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = type_cmd.spawn().unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(
            format!(
                "browser.type:\n  ref: {pw_ref}\n  text: \"${{env:DA_BROWSER_HOOK_SECRET}}\"\n"
            )
            .as_bytes(),
        )
        .unwrap();
    let typed_out = child.wait_with_output().unwrap();
    assert_eq!(typed_out.status.code(), Some(0), "{typed_out:?}");
    let typed_json = json_stdout(&typed_out);
    let tree2 = typed_json["snapshot"]["tree"].as_array().unwrap();
    let jev_ref = find_ref_by_role_and_name(tree2, "button", "Jev Target").expect("jev ref");

    // 3. `select-ref` picks `jev_ref`, scrubs secret from query, and subsequent `browser.click` acts on it.
    fs::write(
        &cfg_path,
        format!(
            "request_file={}\nselect_ref={jev_ref}\nmodel=jev-0.2b\nlatency_ms=12\ntrace_id=tr-jev-1\n",
            req_file.display()
        ),
    )
    .unwrap();
    let sel_out = run_env(&[
        "session",
        "select-ref",
        &id,
        "--query",
        "Select Jev Target for ${env:DA_BROWSER_HOOK_SECRET}",
    ]);
    assert_eq!(sel_out.status.code(), Some(0), "{sel_out:?}");
    let sel_json = json_stdout(&sel_out);
    assert_eq!(sel_json["ref"], jev_ref);
    assert_eq!(
        sel_json["synthesized_locator"],
        json!({ "role": "button", "name": "Jev Target" })
    );
    let sel_stdin = fs::read_to_string(&req_file).unwrap();
    assert!(
        !sel_stdin.contains(secret),
        "select_ref stdin leaked secret!"
    );

    let click_jev = run_env(&[
        "session",
        "step",
        &id,
        "browser.click",
        "--arg",
        &format!("ref={jev_ref}"),
    ]);
    assert_eq!(click_jev.status.code(), Some(0), "{click_jev:?}");

    // 4. `locate` on HTML button `#save-btn` at `(100, 112)` with `--click`:
    //    - captures input-masked PNG (password field blacked out, button visible!),
    //    - reverse-synthesizes `{ "testid": "save-btn" }` (`0` lint warnings!).
    fs::write(
        &cfg_path,
        format!(
            "request_file={}\nlocate_x=100\nlocate_y=112\nmodel=ui-tars-1.5-7b\nlatency_ms=1821\ntrace_id=tr-vlm-btn\n",
            req_file.display()
        ),
    )
    .unwrap();
    let loc_btn_out = run_env(&[
        "session",
        "locate",
        &id,
        "--query",
        "Click Save Action with ${env:DA_BROWSER_HOOK_SECRET}",
        "--click",
    ]);
    assert_eq!(loc_btn_out.status.code(), Some(0), "{loc_btn_out:?}");
    let loc_btn_json = json_stdout(&loc_btn_out);
    assert_eq!(
        loc_btn_json["synthesized_locator"],
        json!({ "testid": "save-btn" }),
        "{loc_btn_json}"
    );
    assert_eq!(loc_btn_json["fragile"], false, "{loc_btn_json}");

    let loc_stdin_raw = fs::read_to_string(&req_file).unwrap();
    assert!(
        !loc_stdin_raw.contains(secret),
        "locate stdin leaked secret!"
    );
    let loc_req_val: Value = serde_json::from_str(loc_stdin_raw.trim()).unwrap();
    let vw = loc_req_val["params"]["viewport"]["width"]
        .as_u64()
        .expect("viewport.width");
    let vh = loc_req_val["params"]["viewport"]["height"]
        .as_u64()
        .expect("viewport.height");
    let img_b64 = loc_req_val["params"]["image_base64"]
        .as_str()
        .expect("image_base64 string")
        .to_string();

    // Verify actual rendered pixels of `image_base64` via headless Chrome `<canvas>`:
    // - PNG matches `viewport` 1-to-1 (`img.width === vw && img.height === vh`)
    // - `#pw` `(30..190, 25..55)` MUST be solid `#000000`
    // - direct cross-origin `<iframe>` `(440..620, 175..225)` MUST be solid `#000000`
    // - nested same-origin -> cross-origin `<iframe>` `(450..630, 285..335)` MUST be solid `#000000`
    // - `#save-btn` `(20..180, 90..134)` stays green without font-glyph false negatives!
    let pixel_check_html = format!(
        r##"<!doctype html><html><body>
<p id="px">pending</p>
<script>
var img = new Image();
img.onload = function () {{
  var c = document.createElement('canvas');
  c.width = img.width;
  c.height = img.height;
  var ctx = c.getContext('2d');
  ctx.drawImage(img, 0, 0);
  var scaleX = img.width / {vw};
  var scaleY = img.height / {vh};
  var countNonBlack = function (x0, x1, dx, y0, y1, dy) {{
    var bad = 0;
    for (var x = x0; x <= x1; x += dx) {{
      for (var y = y0; y <= y1; y += dy) {{
        var d = ctx.getImageData(Math.round(x * scaleX), Math.round(y * scaleY), 1, 1).data;
        if (d[0] !== 0 || d[1] !== 0 || d[2] !== 0 || d[3] !== 255) bad++;
      }}
    }}
    return bad;
  }};
  var nonBlackInPw = countNonBlack(30, 190, 10, 25, 55, 6);
  var nonBlackInXOrigin = countNonBlack(440, 620, 15, 175, 225, 10);
  var nonBlackInNestedXOrigin = countNonBlack(450, 630, 15, 285, 335, 10);
  var corner = ctx.getImageData(Math.round(26 * scaleX), Math.round(96 * scaleY), 1, 1).data;
  var greenCount = 0;
  for (var bx = 25; bx <= 175; bx += 10) {{
    for (var by = 95; by <= 128; by += 6) {{
      var bd = ctx.getImageData(Math.round(bx * scaleX), Math.round(by * scaleY), 1, 1).data;
      if (bd[1] > 150 && bd[0] < 40) greenCount++;
    }}
  }}
  var btnGreen = (corner[1] > 150 && corner[0] < 40) && greenCount > 20;
  var oneToOne = (img.width === {vw} && img.height === {vh});
  var el = document.getElementById('px');
  el.textContent =
    '1x=' + oneToOne +
    ';pw_non_black=' + nonBlackInPw +
    ';xorigin_non_black=' + nonBlackInXOrigin +
    ';nested_xorigin_non_black=' + nonBlackInNestedXOrigin +
    ';btn_green=' + btnGreen;
  el.setAttribute('data-ready', '1');
}};
img.src = 'data:image/png;base64,{img_b64}';
</script></body></html>"##
    );
    let px_server = PageServer::start(BTreeMap::from([(
        "/px".to_string(),
        pixel_check_html.clone(),
    )]));
    let px_case = dir.write(
        "verify-mask.yaml",
        &format!(
            "name: Verify locate screenshot mask\nsteps:\n  - browser.open:\n      url: \"{}\"\n  - browser.wait:\n      css: \"#px[data-ready='1']\"\n  - browser.read:\n      css: \"#px\"\n    expect:\n      - path: $.text\n        equals: \"1x=true;pw_non_black=0;xorigin_non_black=0;nested_xorigin_non_black=0;btn_green=true\"\n",
            px_server.url("/px")
        ),
    );
    let px_run = run_da_in(
        dir.path(),
        &["run", px_case.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(
        px_run.status.code(),
        Some(0),
        "password pixels were not masked in model/locate screenshot: stdout={}\nstderr={}",
        String::from_utf8_lossy(&px_run.stdout),
        String::from_utf8_lossy(&px_run.stderr)
    );

    // 5. `judge` records redacted rationale & audit fields in `steps.jsonl`:
    // first without `--screenshot` (omits image), then with `--screenshot` (attaches masked viewport PNG).
    fs::write(
        &cfg_path,
        format!(
            "request_file={}\njudge_passed=true\njudge_rationale=Buttons clicked cleanly without leaking {secret}\nmodel=vllm-judge\nlatency_ms=310\ntrace_id=tr-{secret}\n",
            req_file.display()
        ),
    )
    .unwrap();
    let judge_out = run_env(&[
        "session",
        "judge",
        &id,
        "--rubric",
        "Confirm both buttons appended markers",
    ]);
    assert_eq!(judge_out.status.code(), Some(0), "{judge_out:?}");
    let judge_no_shot_req: Value =
        serde_json::from_str(fs::read_to_string(&req_file).unwrap().trim()).unwrap();
    assert_eq!(judge_no_shot_req["method"], "model/judge");
    assert!(
        judge_no_shot_req["params"].get("image_base64").is_none(),
        "default judge without --screenshot must not attach image_base64"
    );

    let judge_shot_out = run_env(&[
        "session",
        "judge",
        &id,
        "--rubric",
        "Confirm rendered button visual state",
        "--screenshot",
    ]);
    assert_eq!(judge_shot_out.status.code(), Some(0), "{judge_shot_out:?}");
    let judge_shot_req: Value =
        serde_json::from_str(fs::read_to_string(&req_file).unwrap().trim()).unwrap();
    assert_eq!(judge_shot_req["method"], "model/judge");
    assert_eq!(judge_shot_req["params"]["mime_type"], "image/png");
    assert_eq!(
        judge_shot_req["params"]["viewport"],
        loc_req_val["params"]["viewport"]
    );
    let judge_img_b64 = judge_shot_req["params"]["image_base64"]
        .as_str()
        .expect("judge --screenshot image_base64");
    assert!(!judge_img_b64.is_empty());
    let judge_px_html = pixel_check_html.replace(&img_b64, judge_img_b64);
    let judge_px_server =
        PageServer::start(BTreeMap::from([("/px-judge".to_string(), judge_px_html)]));
    let judge_px_case = dir.write(
        "verify-judge-mask.yaml",
        &format!(
            "name: Verify judge screenshot mask\nsteps:\n  - browser.open:\n      url: \"{}\"\n  - browser.wait:\n      css: \"#px[data-ready='1']\"\n  - browser.read:\n      css: \"#px\"\n    expect:\n      - path: $.text\n        equals: \"1x=true;pw_non_black=0;xorigin_non_black=0;nested_xorigin_non_black=0;btn_green=true\"\n",
            judge_px_server.url("/px-judge")
        ),
    );
    let judge_px_run = run_da_in(
        dir.path(),
        &["run", judge_px_case.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(
        judge_px_run.status.code(),
        Some(0),
        "password/iframe pixels were not masked in judge --screenshot PNG: stdout={}\nstderr={}",
        String::from_utf8_lossy(&judge_px_run.stdout),
        String::from_utf8_lossy(&judge_px_run.stderr)
    );

    // Assert log state `[jev][btn]` and export deterministic button-only case -> 0 lint warnings!
    let read1 = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.read:\n  css: \"#log\"\nexpect:\n  - path: $.text\n    equals: \"[jev][btn]\"\n",
    );
    assert_eq!(read1.status.code(), Some(0), "{read1:?}");

    let btn_case = dir.path().join("btn-deterministic.yaml");
    let exp_btn = json_stdout(&run_env(&[
        "session",
        "export",
        &id,
        "-o",
        btn_case.to_str().unwrap(),
        "--name",
        "Deterministic button flow",
    ]));
    assert_eq!(
        exp_btn["fragile"].as_array().unwrap().len(),
        0,
        "HTML button locate must produce 0 fragile steps: {exp_btn}"
    );
    let lint_btn = run_env(&["--output", "json", "lint", btn_case.to_str().unwrap()]);
    assert_eq!(lint_btn.status.code(), Some(0), "{lint_btn:?}");
    let lint_btn_json = json_stdout(&lint_btn);
    assert_eq!(
        lint_btn_json["warnings"].as_array().map_or(0, |w| w.len()),
        0,
        "expected 0 da lint warnings for reverse-synthesized HTML button: {lint_btn_json}"
    );

    // 6. `locate` on opaque `<canvas>` (`#board` at `(120, 210)`, offset `(100, 50)`) -> falls back to `at:` + coordinate lint warning!
    fs::write(
        &cfg_path,
        format!(
            "request_file={}\nlocate_x=120\nlocate_y=210\nmodel=ui-tars-1.5-7b\nlatency_ms=1900\ntrace_id=tr-vlm-canvas\n",
            req_file.display()
        ),
    )
    .unwrap();
    let loc_canvas_out = run_env(&[
        "session",
        "locate",
        &id,
        "--query",
        "Click canvas board at offset 100,50",
        "--click",
    ]);
    assert_eq!(loc_canvas_out.status.code(), Some(0), "{loc_canvas_out:?}");
    let loc_canvas_json = json_stdout(&loc_canvas_out);
    assert_eq!(loc_canvas_json["synthesized_locator"], Value::Null);
    assert_eq!(loc_canvas_json["fragile"], true);

    let read2 = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.read:\n  css: \"#log\"\nexpect:\n  - path: $.text\n    equals: \"[jev][btn][canvas:100,50]\"\n",
    );
    assert_eq!(read2.status.code(), Some(0), "{read2:?}");

    let canvas_case = dir.path().join("canvas-fallback.yaml");
    let exp_canvas = json_stdout(&run_env(&[
        "session",
        "export",
        &id,
        "-o",
        canvas_case.to_str().unwrap(),
        "--name",
        "Canvas fallback flow",
    ]));
    assert_eq!(
        exp_canvas["fragile"].as_array().unwrap().len(),
        1,
        "{exp_canvas}"
    );
    assert_eq!(
        exp_canvas["fragile"][0]["reason"], "explicit_coordinates",
        "{exp_canvas}"
    );

    let lint_canvas = run_env(&["--output", "json", "lint", canvas_case.to_str().unwrap()]);
    assert_eq!(lint_canvas.status.code(), Some(0), "{lint_canvas:?}");
    let lint_canvas_json = json_stdout(&lint_canvas);
    assert_eq!(
        lint_canvas_json["warnings"]
            .as_array()
            .map_or(0, |w| w.len()),
        1,
        "expected 1 coordinate lint warning on canvas fallback: {lint_canvas_json}"
    );

    // Check `steps.jsonl`: zero secret leakage anywhere and audit metadata present!
    let mut sess_files = Vec::new();
    collect_files(&session_dir, &mut sess_files);
    for f in &sess_files {
        let txt = fs::read_to_string(f).unwrap();
        assert!(
            !txt.contains(secret),
            "session file {} leaked secret!",
            f.display()
        );
    }
    let steps_txt = fs::read_to_string(session_dir.join("steps.jsonl")).unwrap();
    assert!(steps_txt.contains("\"jev-0.2b\""));
    assert!(steps_txt.contains("\"ui-tars-1.5-7b\""));
    assert!(steps_txt.contains("\"vllm-judge\""));

    // 7. Stop session, delete mock hook binary so NO model process exists, and replay BOTH cases deterministically!
    let stop = run_env(&["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");
    fs::remove_file(&hook_bin).expect("delete mock hook executable before replay");

    let replay_btn = run_env(&["run", btn_case.to_str().unwrap(), "--no-bundle"]);
    assert_eq!(
        replay_btn.status.code(),
        Some(0),
        "btn replay failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&replay_btn.stdout),
        String::from_utf8_lossy(&replay_btn.stderr)
    );

    let replay_canvas = run_env(&["run", canvas_case.to_str().unwrap(), "--no-bundle"]);
    assert_eq!(
        replay_canvas.status.code(),
        Some(0),
        "canvas replay failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&replay_canvas.stdout),
        String::from_utf8_lossy(&replay_canvas.stderr)
    );
}

#[test]
fn browser_locate_masks_top_layer_modals_popovers_and_frames() {
    let Some(_guard) = chrome_guard() else {
        return;
    };

    let xorigin_child_html = r##"<!doctype html><html><body style="margin:0;background:#ff00ff"><input id="xpw" type="password" value="Sup3rSecret!" style="position:fixed;left:10px;top:10px;width:180px;height:40px;background:#ff00ff;border:0"></body></html>"##.to_string();
    let xorigin_server = PageServer::start(BTreeMap::from([(
        "/xorigin".to_string(),
        xorigin_child_html,
    )]));
    let xorigin_url = xorigin_server.url("/xorigin");

    let same_in_dlg_html = r##"<!doctype html><html><body style="margin:0;background:#eeeeee"><input id="same-pw" type="password" value="SameInDlg!" style="position:fixed;left:10px;top:10px;width:180px;height:40px;background:#ff00ff;color:#ff00ff;border:0;padding:0;margin:0"></body></html>"##.to_string();

    let page_html = format!(
        r##"<!doctype html>
<html>
<head>
  <title>Top Layer Mask Lab</title>
  <style>
    html, body {{ margin: 0; padding: 0; background: #f4f4f4; }}
    ::backdrop {{ background: rgba(0, 160, 0, 0.2); }}
    #bg-pw {{
      position: fixed;
      left: 40px;
      top: 40px;
      width: 260px;
      height: 60px;
      background: #ff00ff;
      color: #ff00ff;
      border: 0;
      padding: 0;
      margin: 0;
    }}
    #d {{
      position: fixed;
      left: 40px;
      top: 40px;
      width: 540px;
      height: 340px;
      margin: 0;
      padding: 0;
      border: 0;
      background: #ffffff;
    }}
    #dlg-btn {{
      position: fixed;
      left: 80px;
      top: 50px;
      width: 160px;
      height: 40px;
      background: rgb(0, 200, 80);
      color: #ffffff;
      border: 0;
      padding: 0;
      margin: 0;
    }}
    #pw {{
      position: fixed;
      left: 60px;
      top: 110px;
      width: 180px;
      height: 40px;
      background: #ff00ff;
      color: #ff00ff;
      border: 0;
      padding: 0;
      margin: 0;
      font-size: 20px;
    }}
    #dlg-shadow-host {{
      position: fixed;
      left: 60px;
      top: 170px;
      width: 180px;
      height: 40px;
    }}
    #dlg-same {{
      position: fixed;
      left: 60px;
      top: 230px;
      width: 220px;
      height: 60px;
      border: 0;
    }}
    #dlg-xorigin {{
      position: fixed;
      left: 310px;
      top: 110px;
      width: 220px;
      height: 80px;
      border: 0;
    }}
    #pop {{
      position: fixed;
      left: 640px;
      top: 40px;
      width: 300px;
      height: 180px;
      margin: 0;
      padding: 0;
      border: 0;
      background: #ffffff;
    }}
    #pop-pw {{
      position: fixed;
      left: 660px;
      top: 60px;
      width: 200px;
      height: 44px;
      background: #ff00ff;
      color: #ff00ff;
      border: 0;
      padding: 0;
      margin: 0;
    }}
  </style>
</head>
<body>
  <input id="bg-pw" type="password" value="BgSecret!" />
  <dialog id="d">
    <button id="dlg-btn" type="button" onclick="document.getElementById('dlg-status').textContent = 'clicked';">Confirm Modal</button>
    <input id="pw" type="password" value="Sup3rSecret!" />
    <div id="dlg-shadow-host"></div>
    <iframe id="dlg-same" src="/dlg-same" onload="document.getElementById('dlg-btn').setAttribute('data-same-loaded', '1')"></iframe>
    <iframe id="dlg-xorigin" src="{xorigin_url}" onload="document.getElementById('dlg-btn').setAttribute('data-xorigin-loaded', '1')"></iframe>
    <p id="dlg-status" style="position:fixed;left:310px;top:50px;margin:0;">idle</p>
  </dialog>
  <div id="pop" popover="auto">
    <input id="pop-pw" type="password" value="PopSecret!" />
  </div>
  <p id="top-layer-state" style="position:fixed;left:40px;top:420px;">pending</p>
  <script>
    var shadow = document.getElementById('dlg-shadow-host').attachShadow({{ mode: 'open' }});
    var shadowPw = document.createElement('input');
    shadowPw.id = 'dlg-shadow-pw';
    shadowPw.type = 'password';
    shadowPw.value = 'ShadowInDlg!';
    shadowPw.style.cssText = 'display:block;width:180px;height:40px;background:#ff00ff;color:#ff00ff;border:0;padding:0;margin:0;';
    shadow.appendChild(shadowPw);

    var d = document.getElementById('d');
    var p = document.getElementById('pop');
    d.showModal();
    p.showPopover();
    window.recordTopLayerState = function () {{
      return 'dialog_open=' + d.open +
        ';dialog_modal=' + d.matches(':modal') +
        ';popover_open=' + p.matches(':popover-open') +
        ';status=' + document.getElementById('dlg-status').textContent;
    }};
  </script>
</body>
</html>"##
    );

    let server = PageServer::start(BTreeMap::from([
        ("/top-layer".to_string(), page_html),
        ("/dlg-same".to_string(), same_in_dlg_html),
    ]));
    let dir = TempDir::new("browser-top-layer-locate");
    let hook_bin = compile_browser_mock_hook(dir.path());
    let hook_str = hook_bin.to_str().unwrap();
    let req_file = dir.path().join("hook_req.json");
    let cfg_path = dir.path().join("hook.cfg");
    fs::write(
        &cfg_path,
        format!(
            "request_file={}\nlocate_x=150\nlocate_y=130\nmodel=ui-tars-1.5-7b\nlatency_ms=42\ntrace_id=tr-top-layer\n",
            req_file.display()
        ),
    )
    .unwrap();
    let cfg_str = cfg_path.to_str().unwrap();

    let started = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "start",
            "--model-hook",
            hook_str,
            "--model-hook-arg",
            cfg_str,
        ],
    ));
    let id = started["session_id"].as_str().unwrap().to_string();

    let open = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/top-layer")),
            "--arg",
            "width=1280",
            "--arg",
            "height=720",
            "--arg",
            "mask_inputs=true",
        ],
    ));
    assert_eq!(open["ok"], true, "{open}");

    let wait_ready = json_stdout(&run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.wait",
            "--arg",
            "css=#dlg-btn[data-same-loaded='1'][data-xorigin-loaded='1']",
        ],
    ));
    assert_eq!(wait_ready["ok"], true, "{wait_ready}");

    // Locate the password input inside `<dialog>.showModal()` -> hit-testing must
    // still resolve `{"css":"#pw"}` after mask cleanup while masking every top-layer pixel!
    let loc_pw = run_da_in(
        dir.path(),
        &[
            "session",
            "locate",
            &id,
            "--query",
            "Locate password field inside modal dialog",
        ],
    );
    assert_eq!(loc_pw.status.code(), Some(0), "{loc_pw:?}");
    let loc_pw_json = json_stdout(&loc_pw);
    assert_eq!(
        loc_pw_json["synthesized_locator"],
        json!({ "css": "#pw" }),
        "expected hit-testing to synthesize #pw inside modal dialog: {loc_pw_json}"
    );
    assert_eq!(loc_pw_json["fragile"], false, "{loc_pw_json}");

    let loc_req_raw = fs::read_to_string(&req_file).unwrap();
    let loc_req_val: Value = serde_json::from_str(loc_req_raw.trim()).unwrap();
    let vw = loc_req_val["params"]["viewport"]["width"].as_u64().unwrap();
    let vh = loc_req_val["params"]["viewport"]["height"]
        .as_u64()
        .unwrap();
    let img_b64 = loc_req_val["params"]["image_base64"].as_str().unwrap();

    // Immediately after `locate` mask cleanup, BOTH `<dialog>:modal` and `[popover="auto"]:popover-open`
    // must still be open (and `#dlg-btn` remains clickable afterward; note clicking outside a
    // `popover="auto"` light-dismisses the popover per HTML spec).
    let verify_modal_pop = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.wait:\n  css: \"#d:modal\"\n",
    );
    assert_eq!(
        verify_modal_pop.status.code(),
        Some(0),
        "dialog must still be :modal after locate: {verify_modal_pop:?}"
    );
    let verify_pop_open = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.wait:\n  css: \"#pop:popover-open\"\n",
    );
    assert_eq!(
        verify_pop_open.status.code(),
        Some(0),
        "popover must still be :popover-open after locate: {verify_pop_open:?}"
    );

    let click_btn = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.click:\n  css: \"#dlg-btn\"\n",
    );
    assert_eq!(click_btn.status.code(), Some(0), "{click_btn:?}");

    let verify_state = run_da_stdin(
        dir.path(),
        &["session", "step", &id],
        "browser.read:\n  css: \"#d[open]:modal #dlg-status\"\nexpect:\n  - path: $.text\n    equals: \"clicked\"\n",
    );
    assert_eq!(verify_state.status.code(), Some(0), "{verify_state:?}");

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");

    // Verify rendered PNG pixels via real Chrome `<canvas>`:
    // - `#pw` in modal `<dialog>`: `(70..230, 118..142)` -> solid `#000000`
    // - `#dlg-shadow-pw` in shadow root inside `<dialog>`: `(70..230, 178..202)` -> solid `#000000`
    // - `#same-pw` in same-origin iframe inside `<dialog>`: `(78..242, 248..272)` -> solid `#000000`
    // - `#dlg-xorigin` cross-origin iframe inside `<dialog>`: `(320..520, 120..180)` -> solid `#000000`
    // - `#pop-pw` in `<div popover="auto">`: `(670..850, 68..96)` -> solid `#000000`
    // - `#dlg-btn` `(90..230, 58..82)` stays green even though `#bg-pw` sits behind it!
    let pixel_check_html = format!(
        r##"<!doctype html><html><body>
<p id="px">pending</p>
<script>
var img = new Image();
img.onload = function () {{
  var c = document.createElement('canvas');
  c.width = img.width;
  c.height = img.height;
  var ctx = c.getContext('2d');
  ctx.drawImage(img, 0, 0);
  var scaleX = img.width / {vw};
  var scaleY = img.height / {vh};
  var countNonBlack = function (x0, x1, dx, y0, y1, dy) {{
    var bad = 0;
    for (var x = x0; x <= x1; x += dx) {{
      for (var y = y0; y <= y1; y += dy) {{
        var d = ctx.getImageData(Math.round(x * scaleX), Math.round(y * scaleY), 1, 1).data;
        if (d[0] !== 0 || d[1] !== 0 || d[2] !== 0 || d[3] !== 255) bad++;
      }}
    }}
    return bad;
  }};
  var pwBad = countNonBlack(70, 230, 10, 118, 142, 6);
  var shadowBad = countNonBlack(70, 230, 10, 178, 202, 6);
  var sameBad = countNonBlack(78, 242, 12, 248, 272, 6);
  var xoriginBad = countNonBlack(320, 520, 15, 120, 180, 10);
  var popBad = countNonBlack(670, 850, 12, 68, 96, 6);
  var greenCount = 0;
  for (var bx = 90; bx <= 230; bx += 10) {{
    for (var by = 58; by <= 82; by += 6) {{
      var bd = ctx.getImageData(Math.round(bx * scaleX), Math.round(by * scaleY), 1, 1).data;
      if (bd[1] > 150 && bd[0] < 40) greenCount++;
    }}
  }}
  var el = document.getElementById('px');
  el.textContent =
    '1x=' + (img.width === {vw} && img.height === {vh}) +
    ';pw=' + pwBad +
    ';shadow=' + shadowBad +
    ';same=' + sameBad +
    ';xorigin=' + xoriginBad +
    ';pop=' + popBad +
    ';btn_green=' + (greenCount > 20);
  el.setAttribute('data-ready', '1');
}};
img.src = 'data:image/png;base64,{img_b64}';
</script></body></html>"##
    );
    let px_server = PageServer::start(BTreeMap::from([("/px".to_string(), pixel_check_html)]));
    let px_case = dir.write(
        "verify-top-layer-mask.yaml",
        &format!(
            "name: Verify top-layer locate mask\nsteps:\n  - browser.open:\n      url: \"{}\"\n  - browser.wait:\n      css: \"#px[data-ready='1']\"\n  - browser.read:\n      css: \"#px\"\n    expect:\n      - path: $.text\n        equals: \"1x=true;pw=0;shadow=0;same=0;xorigin=0;pop=0;btn_green=true\"\n",
            px_server.url("/px")
        ),
    );
    let px_run = run_da_in(
        dir.path(),
        &["run", px_case.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(
        px_run.status.code(),
        Some(0),
        "top-layer pixels were not masked properly: stdout={}\nstderr={}",
        String::from_utf8_lossy(&px_run.stdout),
        String::from_utf8_lossy(&px_run.stderr)
    );
}

#[cfg(feature = "ai")]
mod ai_browser_tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    struct BrowserModelMock {
        port: u16,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl BrowserModelMock {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(usize, &Value) -> Value + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind browser model mock");
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();

            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let handler = Arc::new(handler);

            let reqs_c = Arc::clone(&requests);
            let stop_c = Arc::clone(&stop);
            let call_count = Arc::new(AtomicUsize::new(0));
            let handle = thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let reqs = Arc::clone(&reqs_c);
                            let h = Arc::clone(&handler);
                            let cnt = Arc::clone(&call_count);
                            thread::spawn(move || {
                                serve_mock(stream, &reqs, &cnt, &*h);
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn endpoint(&self) -> String {
            format!("http://127.0.0.1:{}/v1", self.port)
        }
    }

    impl Drop for BrowserModelMock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn serve_mock(
        stream: TcpStream,
        requests: &Mutex<Vec<String>>,
        counter: &AtomicUsize,
        handler: &(dyn Fn(usize, &Value) -> Value + Send + Sync),
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut writer = stream;

        let mut req_line = String::new();
        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
            return;
        }
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                len = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body_buf = vec![0u8; len];
        if len > 0 {
            let _ = reader.read_exact(&mut body_buf);
        }
        let raw_body = String::from_utf8_lossy(&body_buf).into_owned();
        requests.lock().unwrap().push(raw_body.clone());

        let parsed_req: Value = serde_json::from_str(&raw_body).unwrap_or(Value::Null);
        let idx = counter.fetch_add(1, Ordering::SeqCst);
        let content = handler(idx, &parsed_req);

        let reply_body = json!({
            "id": format!("chatcmpl-chrome-{idx}"),
            "object": "chat.completion",
            "created": 1700000000,
            "model": "chrome-mock-v1",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content.to_string() },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 6, "total_tokens": 18 }
        })
        .to_string();

        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply_body.len(),
            reply_body
        );
        let _ = writer.write_all(resp.as_bytes());
        let _ = writer.flush();
    }

    fn extract_payload_from_chat_req(req: &Value) -> Value {
        let content = &req["messages"][1]["content"];
        let text = if let Some(s) = content.as_str() {
            s
        } else if let Some(arr) = content.as_array() {
            arr.iter()
                .find_map(|part| {
                    if part.get("type").and_then(Value::as_str) == Some("text") {
                        part.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .unwrap_or("{}")
        } else {
            "{}"
        };
        serde_json::from_str(text).unwrap_or(Value::Null)
    }

    #[test]
    fn browser_session_builtin_model_extract_act_and_offline_replay() {
        let Some(_guard) = chrome_guard() else {
            return;
        };
        let routes = BTreeMap::from([(
            "/checkout".to_string(),
            r##"<!doctype html>
<html>
<head><title>Checkout</title></head>
<body style="margin:0;padding:0;font-family:sans-serif">
  <input id="pw" type="password" value="top-secret" style="position:fixed;left:24px;top:24px;width:200px;height:30px" />
  <p id="order" style="position:fixed;left:24px;top:72px">Order #777: $42.50</p>
  <label for="note-box" style="position:fixed;left:24px;top:116px">Order Note</label>
  <input id="note-box" type="text" style="position:fixed;left:24px;top:140px;width:200px;height:30px" />
  <button data-testid="confirm-btn" style="position:fixed;left:24px;top:190px;width:140px;height:36px" onclick="
    document.getElementById('status').textContent = 'Confirmed: ' + document.getElementById('note-box').value;
  ">Confirm</button>
  <p id="status" style="position:fixed;left:24px;top:240px">Pending</p>
</body>
</html>"##
                .to_string(),
        )]);
        let page = PageServer::start(routes);

        let model_mock = BrowserModelMock::start(|idx, req| match idx {
            0 => json!({
                "data": { "order_id": "ORD-777", "total": "$42.50" },
                "confidence": 0.96
            }),
            1 => json!({
                "status": "continue",
                "summary": "Type note via visual locate_type",
                "action": { "kind": "locate_type", "x": 124, "y": 155, "text": "deliver fast" },
                "confidence": 0.92
            }),
            2 => {
                let payload = extract_payload_from_chat_req(req);
                let tree = payload["snapshot"]["tree"]
                    .as_array()
                    .expect("live Chrome snapshot tree in act request");
                let confirm_ref = find_ref_by_role_and_name(tree, "button", "Confirm")
                    .expect("Confirm button ref in live snapshot");
                json!({
                    "status": "continue",
                    "summary": "Click Confirm button by ref",
                    "action": { "kind": "step", "use": "browser.click", "with": { "ref": confirm_ref } },
                    "confidence": 0.95
                })
            }
            _ => json!({
                "status": "done",
                "summary": "Checkout note submitted and confirmed",
                "reason": "Status updated to Confirmed",
                "action": null,
                "confidence": 0.99
            }),
        });

        let dir = TempDir::new("chrome-extract-act");
        let started = json_stdout(&run_da_in(
            dir.path(),
            &[
                "session",
                "start",
                "--model",
                "openai::hy4",
                "--model-adapter",
                "omlx",
                "--model-endpoint",
                &model_mock.endpoint(),
                "--model-reasoning-effort",
                "low",
            ],
        ));
        assert_eq!(started["ok"], true, "{started}");
        let id = started["session_id"].as_str().unwrap().to_string();

        let opened = run_da_in(
            dir.path(),
            &[
                "session",
                "step",
                &id,
                "browser.open",
                "--arg",
                &format!("url={}", page.url("/checkout")),
                "--arg",
                "width=1280",
                "--arg",
                "height=720",
            ],
        );
        assert_eq!(opened.status.code(), Some(0), "{opened:?}");

        let extracted = run_da_in(
            dir.path(),
            &[
                "session",
                "extract",
                &id,
                "--query",
                "Extract order_id and total",
                "--schema",
                r#"{"type":"object","properties":{"order_id":{"type":"string"},"total":{"type":"string"}}}"#,
                "--screenshot",
                "--save",
                "ORDER_INFO",
            ],
        );
        assert_eq!(extracted.status.code(), Some(0), "{extracted:?}");
        let ext_json = json_stdout(&extracted);
        assert_eq!(
            ext_json["data"],
            json!({"order_id": "ORD-777", "total": "$42.50"})
        );
        assert_eq!(ext_json["screenshot"], true);
        assert!(ext_json["saved"]["ORDER_INFO"].is_string());

        let acted = run_da_in(
            dir.path(),
            &[
                "session",
                "act",
                &id,
                "--goal",
                "Type deliver fast into Order Note and click Confirm",
                "--screenshot",
                "--max-steps",
                "4",
            ],
        );
        assert_eq!(acted.status.code(), Some(0), "{acted:?}");
        let act_json = json_stdout(&acted);
        assert_eq!(act_json["status"], "done");
        assert_eq!(act_json["steps_taken"], 2);
        assert_eq!(act_json["screenshot"], true);

        let verify_read = run_da_stdin(
            dir.path(),
            &["session", "step", &id],
            "browser.read:\n  css: \"#status\"\nexpect:\n  - path: $.text\n    equals: \"Confirmed: deliver fast\"\n",
        );
        assert_eq!(verify_read.status.code(), Some(0), "{verify_read:?}");

        let out_yaml = dir.path().join("checkout-replay.yaml");
        let exported = run_da_in(
            dir.path(),
            &[
                "session",
                "export",
                &id,
                "--name",
                "Chrome extract act replay",
                "-o",
                out_yaml.to_str().unwrap(),
            ],
        );
        assert_eq!(exported.status.code(), Some(0), "{exported:?}");

        let stop = run_da_in(dir.path(), &["session", "stop", &id]);
        assert_eq!(stop.status.code(), Some(0), "{stop:?}");

        {
            let reqs = model_mock.requests.lock().unwrap();
            assert_eq!(reqs.len(), 4, "expected 1 extract + 3 act_step calls");
            for r in reqs.iter() {
                assert!(r.contains("data:image/png;base64,"), "{r}");
                assert!(r.contains("\"reasoning_effort\":\"low\""), "{r}");
            }
        }
        drop(model_mock);

        let yaml_text = fs::read_to_string(&out_yaml).unwrap();
        assert!(!yaml_text.contains("model.extract"), "{yaml_text}");
        assert!(!yaml_text.contains("model.act"), "{yaml_text}");
        assert!(yaml_text.contains("browser.type:"), "{yaml_text}");
        assert!(yaml_text.contains("testid: confirm-btn"), "{yaml_text}");
        assert!(yaml_text.contains("browser.read:"), "{yaml_text}");

        let lint = run_da_in(dir.path(), &["lint", out_yaml.to_str().unwrap()]);
        assert_eq!(lint.status.code(), Some(0), "{lint:?}");

        let replay = run_da_in(
            dir.path(),
            &["run", out_yaml.to_str().unwrap(), "--no-bundle"],
        );
        assert_eq!(replay.status.code(), Some(0), "{replay:?}");
    }
}

fn spawn_session_mini_http(
    routes: Vec<(String, String)>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind session mini http");
    let addr = listener.local_addr().expect("mini http local_addr");
    listener
        .set_nonblocking(true)
        .expect("set nonblocking on session mini http");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let response = routes
                        .iter()
                        .find(|(p, _)| p == path)
                        .map(|(_, r)| r.as_str())
                        .unwrap_or("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop)
}

#[test]
fn session_allowed_origins_blocks_switch_tab_and_redirect_across_detached_reattach() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let dir = TempDir::new("browser-session-allowed-origins");

    let secret_html = "<!doctype html><html><head><title>Secret</title></head><body><p id=\"secret\">DISALLOWED_ORIGIN_SECRET_DATA</p></body></html>";
    let secret_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        secret_html.len(),
        secret_html
    );
    let (disallowed_origin, stop_disallowed) =
        spawn_session_mini_http(vec![("/secret".to_string(), secret_resp)]);

    let home_html = format!(
        "<!doctype html><html><head><title>Home</title></head><body><p id=\"home-marker\">ALLOWED_HOME</p><a id=\"new-tab\" target=\"_blank\" href=\"{disallowed_origin}/secret\">Go Popup</a></body></html>"
    );
    let home_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        home_html.len(),
        home_html
    );
    let redirect_resp = format!(
        "HTTP/1.1 302 Found\r\nLocation: {disallowed_origin}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let (allowed_origin, stop_allowed) = spawn_session_mini_http(vec![
        ("/home".to_string(), home_resp),
        ("/redirect".to_string(), redirect_resp),
    ]);

    let started = json_stdout(&run_da_in(dir.path(), &["session", "start"]));
    let id = started["session_id"].as_str().unwrap().to_string();

    // 1. Open allowed origin with `allowed_origins` guardrail.
    let open_step = json!({
        "browser.open": {
            "url": format!("{allowed_origin}/home"),
            "allowed_origins": [allowed_origin]
        }
    })
    .to_string();
    let open_out = run_da_in(dir.path(), &["session", "step", &id, "--step", &open_step]);
    assert_eq!(open_out.status.code(), Some(0), "{open_out:?}");

    // 2. Open `_blank` tab to disallowed origin, then attempt `browser.switch_tab`:
    //    must fail with `allowed_origins`, leak NO snapshot of the disallowed tab,
    //    and keep persisted handle pointed at the original allowed tab.
    let click_popup = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            "css=#new-tab",
        ],
    );
    assert_eq!(click_popup.status.code(), Some(0), "{click_popup:?}");

    let switch_out = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.switch_tab",
            "--arg",
            "index=1",
        ],
    );
    assert_eq!(switch_out.status.code(), Some(1), "{switch_out:?}");
    let switch_stdout = String::from_utf8_lossy(&switch_out.stdout);
    assert!(
        switch_stdout.contains("allowed_origins"),
        "expected allowed_origins error: {switch_stdout}"
    );
    assert!(
        !switch_stdout.contains("DISALLOWED_ORIGIN_SECRET_DATA"),
        "rejected switch_tab leaked disallowed snapshot: {switch_stdout}"
    );

    // Follow-up detached `browser.read` must still target the original allowed tab.
    let read_home = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            "css=#home-marker",
        ],
    );
    assert_eq!(read_home.status.code(), Some(0), "{read_home:?}");
    let read_home_json = json_stdout(&read_home);
    assert_eq!(
        read_home_json["step"]["result"]["text"],
        json!("ALLOWED_HOME")
    );

    // 3. Cross-origin 302 redirect on `browser.open` must fail closed, neutralize the tab,
    //    leak NO snapshot of the disallowed destination, and block follow-up `read` / `snapshot`.
    let redirect_step = json!({
        "browser.open": {
            "url": format!("{allowed_origin}/redirect")
        }
    })
    .to_string();
    let redir_out = run_da_in(
        dir.path(),
        &["session", "step", &id, "--step", &redirect_step],
    );
    assert_eq!(redir_out.status.code(), Some(1), "{redir_out:?}");
    let redir_stdout = String::from_utf8_lossy(&redir_out.stdout);
    assert!(
        redir_stdout.contains("allowed_origins"),
        "expected allowed_origins error on redirect: {redir_stdout}"
    );
    assert!(
        !redir_stdout.contains("DISALLOWED_ORIGIN_SECRET_DATA"),
        "redirect failure leaked disallowed snapshot: {redir_stdout}"
    );

    let read_after_redir = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            "css=#secret",
        ],
    );
    assert_ne!(
        read_after_redir.status.code(),
        Some(0),
        "follow-up read after rejected redirect must fail closed: {read_after_redir:?}"
    );
    assert!(
        !String::from_utf8_lossy(&read_after_redir.stdout)
            .contains("DISALLOWED_ORIGIN_SECRET_DATA")
    );

    let snap_after_redir = run_da_in(dir.path(), &["session", "snapshot", &id]);
    assert_ne!(
        snap_after_redir.status.code(),
        Some(0),
        "snapshot after rejected redirect must fail closed: {snap_after_redir:?}"
    );
    assert!(
        !String::from_utf8_lossy(&snap_after_redir.stdout)
            .contains("DISALLOWED_ORIGIN_SECRET_DATA")
    );

    // 4. Caller can still recover by navigating back to an allowed origin, then stop cleanly.
    let recover_step = json!({
        "browser.open": {
            "url": format!("{allowed_origin}/home")
        }
    })
    .to_string();
    let recover_out = run_da_in(
        dir.path(),
        &["session", "step", &id, "--step", &recover_step],
    );
    assert_eq!(recover_out.status.code(), Some(0), "{recover_out:?}");

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");

    stop_allowed.store(true, std::sync::atomic::Ordering::Relaxed);
    stop_disallowed.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[test]
fn session_allowed_origins_blocks_delayed_async_navigation_during_step_poll() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let dir = TempDir::new("session-allowed-origins-delayed-nav");

    let secret_html = "<!doctype html><html><head><title>Secret</title></head><body><p id=\"secret\">DISALLOWED_ORIGIN_SECRET_DATA</p></body></html>";
    let secret_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{secret_html}",
        secret_html.len()
    );
    let (disallowed_origin, stop_disallowed) =
        spawn_session_mini_http(vec![("/secret".to_string(), secret_resp)]);

    let home_html = format!(
        r#"<!doctype html><html><head><title>Home</title></head><body><p id="home-marker">ALLOWED_HOME</p><button id="js-delayed" onclick="setTimeout(() => {{ location.href = '{disallowed_origin}/secret'; }}, 250);">Delayed Escape</button></body></html>"#
    );
    let home_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{home_html}",
        home_html.len()
    );
    let (allowed_origin, stop_allowed) =
        spawn_session_mini_http(vec![("/home".to_string(), home_resp)]);

    let start = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(start.status.code(), Some(0), "{start:?}");
    let id = json_stdout(&start)["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let open_step = json!({
        "browser.open": {
            "url": format!("{allowed_origin}/home"),
            "allowed_origins": [allowed_origin]
        }
    })
    .to_string();
    let open_out = run_da_in(dir.path(), &["session", "step", &id, "--step", &open_step]);
    assert_eq!(open_out.status.code(), Some(0), "{open_out:?}");

    let click_out = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            "css=#js-delayed",
        ],
    );
    assert_eq!(click_out.status.code(), Some(0), "{click_out:?}");

    let read_out = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            "css=#secret",
        ],
    );
    assert_ne!(
        read_out.status.code(),
        Some(0),
        "delayed async nav during session step poll must fail closed: {read_out:?}"
    );
    let read_stdout = String::from_utf8_lossy(&read_out.stdout);
    let read_json = json_stdout(&read_out);
    assert_eq!(read_json["ok"], json!(false), "{read_stdout}");
    assert!(
        read_stdout.contains("allowed_origins"),
        "expected allowed_origins error: {read_stdout}"
    );
    assert!(
        !read_stdout.contains("DISALLOWED_ORIGIN_SECRET_DATA"),
        "disallowed secret must never leak: {read_stdout}"
    );

    let snap_out = run_da_in(dir.path(), &["session", "snapshot", &id]);
    assert_ne!(
        snap_out.status.code(),
        Some(0),
        "snapshot after neutralized delayed nav must fail closed: {snap_out:?}"
    );
    assert!(
        !String::from_utf8_lossy(&snap_out.stdout).contains("DISALLOWED_ORIGIN_SECRET_DATA"),
        "disallowed secret leaked in snapshot"
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");

    stop_allowed.store(true, std::sync::atomic::Ordering::Relaxed);
    stop_disallowed.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[test]
fn session_preview_frames_and_pause_resume_lifecycle() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let dir = TempDir::new("browser-session-preview-frames");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind http");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().unwrap().port();
    let stop_http = Arc::new(AtomicBool::new(false));
    let stop_http_srv = Arc::clone(&stop_http);
    let page_html = r#"<!doctype html><html><head><title>Preview Page</title><style>body{margin:0;background:#ffffff;}#pw{position:fixed;left:10px;top:10px;width:240px;height:60px;background:#ffffff;color:#000000;border:2px solid #00ff00;}#go{position:fixed;left:10px;top:120px;width:160px;height:48px;}</style></head><body><input id="pw" type="password" value="TOP_SECRET_PW"/><button id="go" onclick="this.textContent='CLICKED'">Click Me</button></body></html>"#;
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page_html}",
        page_html.len()
    );
    let http_thread = thread::spawn(move || {
        use std::io::Read;
        while !stop_http_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(http_resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    let url = format!("http://127.0.0.1:{port}/preview");

    // 1. Default session (without --preview-frames) writes no preview files.
    let plain_start = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(plain_start.status.code(), Some(0), "{plain_start:?}");
    let plain_id = json_stdout(&plain_start)["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let plain_open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &plain_id,
            "browser.open",
            "--arg",
            &format!("url={url}"),
        ],
    );
    assert_eq!(plain_open.status.code(), Some(0), "{plain_open:?}");
    let plain_dir = dir.path().join(".da").join("sessions").join(&plain_id);
    assert!(!plain_dir.join("preview.png").exists());
    assert!(!plain_dir.join("preview.json").exists());
    let _ = run_da_in(dir.path(), &["session", "stop", &plain_id]);

    // 2. Opt-in session (--preview-frames) atomically writes masked preview.png + preview.json.
    let start = run_da_in(dir.path(), &["session", "start", "--preview-frames"]);
    assert_eq!(start.status.code(), Some(0), "{start:?}");
    let start_json = json_stdout(&start);
    assert_eq!(start_json["preview_frames"], json!(true));
    assert_eq!(start_json["paused_for_human"], json!(false));
    let id = start_json["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(".da").join("sessions").join(&id);
    let preview_png = session_dir.join("preview.png");
    let preview_json_path = session_dir.join("preview.json");

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={url}"),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{open:?}");
    let open_stdout = String::from_utf8_lossy(&open.stdout);
    assert!(
        !open_stdout.contains("data:image/png"),
        "preview_frames must stay side-channel, not base64 in stdout"
    );
    let open_json = json_stdout(&open);
    assert!(open_json["preview_path"].as_str().is_some(), "{open_json}");
    assert!(
        open_json["preview_meta_path"].as_str().is_some(),
        "{open_json}"
    );

    let png_bytes = fs::read(&preview_png).expect("preview.png must exist");
    assert!(
        png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "valid PNG magic"
    );
    let meta1: Value = serde_json::from_str(
        &fs::read_to_string(&preview_json_path).expect("preview.json must exist"),
    )
    .expect("valid preview.json");
    assert_eq!(meta1["schema_version"], json!(1));
    assert_eq!(meta1["session_id"], json!(id));
    assert_eq!(meta1["url"], json!(url));
    assert_eq!(meta1["title"], json!("Preview Page"));
    assert_eq!(meta1["step_seq"], json!(1));
    assert_eq!(meta1["action"], json!("browser.open"));
    assert_eq!(meta1["status"], json!("passed"));
    assert_eq!(meta1["paused_for_human"], json!(false));
    assert!(meta1["viewport"]["width"].as_u64().unwrap_or(0) > 0);
    assert!(meta1["viewport"]["height"].as_u64().unwrap_or(0) > 0);

    // 3. Click updates preview.png + preview.json with target_bounds and incremented step_seq.
    let click = run_da_in(
        dir.path(),
        &["session", "step", &id, "browser.click", "--arg", "css=#go"],
    );
    assert_eq!(click.status.code(), Some(0), "{click:?}");
    let meta2: Value =
        serde_json::from_str(&fs::read_to_string(&preview_json_path).unwrap()).unwrap();
    assert_eq!(meta2["step_seq"], json!(2));
    assert_eq!(meta2["action"], json!("browser.click"));
    assert!(
        meta2["target_bounds"].is_object(),
        "click preview.json should record target_bounds: {meta2}"
    );

    // 4. Pause gates queued agent steps and updates preview.json immediately.
    let paused = run_da_in(
        dir.path(),
        &["session", "pause", &id, "--reason", "2FA verification"],
    );
    assert_eq!(paused.status.code(), Some(0), "{paused:?}");
    assert_eq!(json_stdout(&paused)["paused_for_human"], json!(true));
    let meta_paused: Value =
        serde_json::from_str(&fs::read_to_string(&preview_json_path).unwrap()).unwrap();
    assert_eq!(meta_paused["paused_for_human"], json!(true));
    assert_eq!(meta_paused["paused_reason"], json!("2FA verification"));

    let blocked = run_da_in(
        dir.path(),
        &["session", "step", &id, "browser.read", "--arg", "css=#go"],
    );
    assert_ne!(blocked.status.code(), Some(0), "paused step must fail");
    let blocked_json = json_stdout(&blocked);
    assert_eq!(blocked_json["paused_for_human"], json!(true));
    assert_eq!(blocked_json["error"]["kind"], json!("paused_for_human"));

    // 5. Resume re-enables agent steps and clears paused_for_human in preview.json.
    let resumed = run_da_in(dir.path(), &["session", "resume", &id]);
    assert_eq!(resumed.status.code(), Some(0), "{resumed:?}");
    assert_eq!(json_stdout(&resumed)["paused_for_human"], json!(false));
    let meta_resumed: Value =
        serde_json::from_str(&fs::read_to_string(&preview_json_path).unwrap()).unwrap();
    assert_eq!(meta_resumed["paused_for_human"], json!(false));
    assert!(meta_resumed.get("paused_reason").is_none());

    let read_ok = run_da_in(
        dir.path(),
        &["session", "step", &id, "browser.read", "--arg", "css=#go"],
    );
    assert_eq!(read_ok.status.code(), Some(0), "{read_ok:?}");
    assert_eq!(
        json_stdout(&read_ok)["step"]["result"]["text"],
        json!("CLICKED")
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");

    stop_http.store(true, Ordering::Relaxed);
    let _ = http_thread.join();
}

#[test]
fn session_snapshot_expands_same_origin_iframes_and_exports_nested_within_replay() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let dir = TempDir::new("browser-session-iframe-snapshot");

    let inner_html = r#"<!doctype html><html><body>
      <button id="inner-ok" onclick="document.getElementById('inner-msg').textContent = 'INNER_DONE'">Inner OK</button>
      <p id="inner-msg">wait</p>
    </body></html>"#;

    let pay_html = r#"<!doctype html><html><body>
      <label for="tier">Tier</label>
      <select id="tier">
        <option value="free">Free</option>
        <option value="pro">Pro</option>
      </select>
      <button id="confirm-btn" onclick="document.getElementById('pay-msg').textContent = 'PAID:' + document.getElementById('tier').value">Confirm Payment</button>
      <p id="pay-msg">ready</p>
      <iframe id="inner-frame" title="Inner Frame" src="/inner-frame" style="width:240px;height:100px;border:1px solid #999;"></iframe>
    </body></html>"#;

    let alt_html = r#"<!doctype html><html><body><p>Replaced Frame</p></body></html>"#;

    let main_html = r#"<!doctype html><html><head><title>Iframe Host</title></head><body>
      <h1>Checkout</h1>
      <button id="swap-frame" onclick="document.getElementById('pay-frame').src = '/alt-frame'">Swap Frame</button>
      <iframe id="pay-frame" title="Payment Frame" src="/pay-frame" style="width:360px;height:260px;border:1px solid #333;"></iframe>
      <iframe id="opaque-frame" sandbox="" srcdoc="<button>Opaque Secret</button>" style="width:180px;height:60px;"></iframe>
    </body></html>"#;

    let server = PageServer::start(BTreeMap::from([
        ("/".to_string(), main_html.to_string()),
        ("/pay-frame".to_string(), pay_html.to_string()),
        ("/inner-frame".to_string(), inner_html.to_string()),
        ("/alt-frame".to_string(), alt_html.to_string()),
    ]));

    let start = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(start.status.code(), Some(0), "{start:?}");
    let id = json_stdout(&start)["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{open:?}");
    let open_json = json_stdout(&open);
    let tree = open_json["snapshot"]["tree"]
        .as_array()
        .expect("snapshot tree array");

    // Sandboxed opaque iframe must NOT be expanded into snapshot.
    assert!(
        find_ref_by_role_and_name(tree, "button", "Opaque Secret").is_none(),
        "opaque sandboxed iframe must not be expanded: {open_json}"
    );

    let tier_ref = find_ref_by_role_and_name(tree, "combobox", "Tier")
        .unwrap_or_else(|| panic!("expected iframe <select> ref in snapshot: {open_json}"));
    let confirm_ref = find_ref_by_role_and_name(tree, "button", "Confirm Payment")
        .unwrap_or_else(|| panic!("expected iframe button ref in snapshot: {open_json}"));
    let inner_ref = find_ref_by_role_and_name(tree, "button", "Inner OK")
        .unwrap_or_else(|| panic!("expected nested iframe button ref in snapshot: {open_json}"));

    // 1. Select option inside same-origin iframe using snapshot ref.
    let sel = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.select",
            "--arg",
            &format!("ref={tier_ref}"),
            "--arg",
            "value=pro",
        ],
    );
    assert_eq!(sel.status.code(), Some(0), "{sel:?}");
    let sel_json = json_stdout(&sel);
    assert_eq!(sel_json["step"]["result"]["value"], json!("pro"));

    // 2. Click button inside same-origin iframe using fresh snapshot ref.
    let tree2 = sel_json["snapshot"]["tree"].as_array().unwrap();
    let confirm_ref2 = find_ref_by_role_and_name(tree2, "button", "Confirm Payment").unwrap();
    let click1 = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            &format!("ref={confirm_ref2}"),
        ],
    );
    assert_eq!(click1.status.code(), Some(0), "{click1:?}");
    let click1_json = json_stdout(&click1);

    // 3. Click button inside nested same-origin iframe (2 levels deep) using fresh snapshot ref.
    let tree3 = click1_json["snapshot"]["tree"].as_array().unwrap();
    let inner_ref3 = find_ref_by_role_and_name(tree3, "button", "Inner OK").unwrap();
    let click2 = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            &format!("ref={inner_ref3}"),
        ],
    );
    assert_eq!(click2.status.code(), Some(0), "{click2:?}");

    // Verify exported YAML compiles iframe refs to nested `within:` locators with 0 refs/at.
    let exported_path = dir.path().join("iframe-replay.yaml");
    let exp = run_da_in(
        dir.path(),
        &[
            "session",
            "export",
            &id,
            "-o",
            exported_path.to_str().unwrap(),
            "--name",
            "Iframe replay",
        ],
    );
    assert_eq!(exp.status.code(), Some(0), "{exp:?}");
    let yaml = fs::read_to_string(&exported_path).expect("exported YAML");
    assert!(
        !yaml.contains("ref:"),
        "exported YAML must contain no refs:\n{yaml}"
    );
    assert!(
        !yaml.contains("\nat:"),
        "exported YAML must contain no coordinate fallbacks:\n{yaml}"
    );
    assert!(
        yaml.contains("within:") && yaml.contains("#pay-frame") && yaml.contains("#inner-frame"),
        "exported YAML must compile iframe refs to nested within locators:\n{yaml}"
    );
    assert!(
        yaml.contains("browser.select:"),
        "exported YAML must contain browser.select:\n{yaml}"
    );

    // Verify stale iframe ref fails immediately after iframe navigates to another document.
    let swap = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            "css=#swap-frame",
        ],
    );
    assert_eq!(swap.status.code(), Some(0), "{swap:?}");
    let wait_swapped = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "--step",
            r##"{"browser.wait":{"text":"Replaced Frame","within":{"css":"#pay-frame"}}}"##,
        ],
    );
    assert_eq!(wait_swapped.status.code(), Some(0), "{wait_swapped:?}");
    // Old `inner_ref` from earlier snapshot is no longer valid (stale or replaced).
    let stale_click = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            &format!("ref={inner_ref}"),
        ],
    );
    assert_ne!(
        stale_click.status.code(),
        Some(0),
        "stale iframe ref must fail after iframe navigation"
    );
    let _ = confirm_ref;

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");

    // Lint and replay exported YAML deterministically (0 tokens, no session).
    let lint = run_da_in(dir.path(), &["lint", exported_path.to_str().unwrap()]);
    assert_eq!(
        lint.status.code(),
        Some(0),
        "exported iframe YAML must pass lint: stdout={}\nstderr={}",
        String::from_utf8_lossy(&lint.stdout),
        String::from_utf8_lossy(&lint.stderr)
    );
    let replay = run_da_in(
        dir.path(),
        &["run", exported_path.to_str().unwrap(), "--no-bundle"],
    );
    assert_eq!(
        replay.status.code(),
        Some(0),
        "exported iframe YAML must replay cleanly: stdout={}\nstderr={}",
        String::from_utf8_lossy(&replay.stdout),
        String::from_utf8_lossy(&replay.stderr)
    );
}

#[test]
fn session_persists_browser_mock_and_emulation_across_detached_steps() {
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let dir = TempDir::new("browser-session-mock-emulation");

    let page_html = r#"<!doctype html><html><head><title>Session Mock</title></head><body>
      <p id="env"></p>
      <button id="go" onclick="fetch('/api/ping').then(r => r.text()).then(t => { document.getElementById('res').textContent = t; })">Go</button>
      <p id="res">idle</p>
      <script>
        document.getElementById('env').textContent = navigator.userAgent + '|' + Intl.DateTimeFormat().resolvedOptions().timeZone;
      </script>
    </body></html>"#;

    let server = PageServer::start(BTreeMap::from([
        ("/".to_string(), page_html.to_string()),
        ("/api/ping".to_string(), "real-ping".to_string()),
    ]));

    let start = run_da_in(dir.path(), &["session", "start"]);
    assert_eq!(start.status.code(), Some(0), "{start:?}");
    let id = json_stdout(&start)["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_stdin(
        dir.path(),
        &["session", "step", &id, "-f", "-"],
        &format!(
            "browser.open:\n  url: \"{}\"\n  user_agent: \"SessionBot/1\"\n  timezone: \"UTC\"\n",
            server.url("/")
        ),
    );
    assert_eq!(open.status.code(), Some(0), "{open:?}");

    let mock_add = run_da_stdin(
        dir.path(),
        &["session", "step", &id, "-f", "-"],
        "browser.mock:\n  url_pattern: \"*/api/ping\"\n  body: \"mocked-across-detach\"\n",
    );
    assert_eq!(mock_add.status.code(), Some(0), "{mock_add:?}");

    // Separate CLI process reattaches, clicks button, and receives mocked body!
    let click = run_da_in(
        dir.path(),
        &["session", "step", &id, "browser.click", "--arg", "css=#go"],
    );
    assert_eq!(click.status.code(), Some(0), "{click:?}");

    let wait_mock = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.wait",
            "--arg",
            "text=mocked-across-detach",
        ],
    );
    assert_eq!(wait_mock.status.code(), Some(0), "{wait_mock:?}");

    // Confirm emulation persisted on initial page.
    let read_env = run_da_in(
        dir.path(),
        &["session", "step", &id, "browser.read", "--arg", "css=#env"],
    );
    assert_eq!(read_env.status.code(), Some(0), "{read_env:?}");
    assert_eq!(
        json_stdout(&read_env)["step"]["result"]["text"],
        json!("SessionBot/1|UTC")
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");
}

#[cfg(feature = "ai")]
#[test]
fn session_wave2_som_masks_secrets_deep_think_crops_wait_for_and_freeze_context() {
    use std::io::Read;
    use std::net::TcpListener;
    let Some(_guard) = chrome_guard() else {
        return;
    };
    let dir = TempDir::new("browser-session-wave2");

    let page_html = r#"<!doctype html><html><head><title>Wave 2 Fixture</title><style>
      body { margin: 0; padding: 16px; font-family: sans-serif; }
      .icon-btn { width: 12px; height: 12px; padding: 0; border: 1px solid #333; background: #eee; cursor: pointer; display: inline-block; }
    </style></head><body>
      <input id="secret-token" type="password" placeholder="API Token" />
      <label style="display:block;margin-top:8px;">Notes <textarea id="notes-ta">UNREG_SECRET_TA</textarea></label>
      <label style="display:block;margin-top:8px;">Card <select id="card-sel"><option selected>UNREG_SECRET_OPT1</option><option>UNREG_SECRET_OPT2</option></select></label>
      <label style="display:block;margin-top:8px;">Bio <span contenteditable="true">UNREG_SECRET_LABEL_CE</span><input id="bio-in" type="text" value="UNREG_SECRET_INPUT" /></label>
      <div id="hdr-ce" style="margin-top:8px;">Edit <span contenteditable="true">UNREG_SECRET_LBLBY_CE</span></div>
      <input id="lblby-in" aria-labelledby="hdr-ce" />
      <button id="wrap-btn" type="button" style="display:block;margin-top:8px;">Wrap <span contenteditable="true">UNREG_SECRET_BTN_CE</span></button>
      <div style="margin-top: 24px;">
        <button id="retry-icon" class="icon-btn" aria-label="Retry" onclick="document.getElementById('out').textContent = 'RETRY_CLICKED'"></button>
        <button id="upvote-icon" class="icon-btn" aria-label="Upvote" style="margin-left: 48px;" onclick="document.getElementById('out').textContent = 'UPVOTE_CLICKED'"></button>
      </div>
      <button id="start-async" style="margin-top: 24px;" onclick="setTimeout(function(){ document.getElementById('async-banner').textContent = 'REPORT READY'; }, 650)">Start Async</button>
      <p id="out">idle</p>
      <p id="async-banner">loading</p>
      <p id="leftover-count">unknown</p>
      <button id="check-leftovers" onclick="document.getElementById('leftover-count').textContent = String(document.querySelectorAll('[data-da-som-badge],[data-da-screenshot-mask]').length)">Check Leftovers</button>
    </body></html>"#;

    let server = PageServer::start(BTreeMap::from([("/".to_string(), page_html.to_string())]));

    // Minimal OpenAI-compatible mock VLM server for testing real Chrome SoM, deep-think, and wait-for.
    let vlm_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock vlm");
    let vlm_port = vlm_listener.local_addr().unwrap().port();
    vlm_listener.set_nonblocking(true).unwrap();
    let vlm_stop = Arc::new(AtomicBool::new(false));
    let vlm_stop_thread = Arc::clone(&vlm_stop);
    let vlm_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let vlm_requests_thread = Arc::clone(&vlm_requests);

    let vlm_thread = thread::spawn(move || {
        while !vlm_stop_thread.load(Ordering::Relaxed) {
            match vlm_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut raw = Vec::new();
                    let mut buf = [0_u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                raw.extend_from_slice(&buf[..n]);
                                if header_end.is_none()
                                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    header_end = Some(pos + 4);
                                    let headers = String::from_utf8_lossy(&raw[..pos]);
                                    for line in headers.lines() {
                                        if let Some((k, v)) = line.split_once(':')
                                            && k.trim().eq_ignore_ascii_case("content-length")
                                        {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                                if let Some(end) = header_end
                                    && raw.len() >= end + content_len
                                {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let body = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).to_string())
                        .unwrap_or_default();
                    if let Ok(mut guard) = vlm_requests_thread.lock() {
                        guard.push(body.clone());
                    }

                    let reply_content = if body.contains("\\\"rubric\\\"")
                        || body.contains("\"rubric\"")
                    {
                        let mut banner_ready = false;
                        if let Ok(parsed) = serde_json::from_str::<Value>(&body)
                            && let Some(msgs) = parsed["messages"].as_array()
                        {
                            for msg in msgs {
                                if let Some(txt) = msg["content"].as_str()
                                    && let Ok(inner) = serde_json::from_str::<Value>(txt)
                                    && inner["snapshot"].to_string().contains("REPORT READY")
                                {
                                    banner_ready = true;
                                }
                            }
                        }
                        if banner_ready {
                            json!({
                                "passed": true,
                                "rationale": "Banner now displays REPORT READY",
                                "confidence": 0.99
                            })
                            .to_string()
                        } else {
                            json!({
                                "passed": false,
                                "rationale": "Still loading",
                                "confidence": 0.90
                            })
                            .to_string()
                        }
                    } else if body.contains("som_marks") {
                        // Extract som_marks from the user text JSON and pick the "Retry" mark id.
                        let mut retry_id = 2_u64;
                        if let Ok(parsed) = serde_json::from_str::<Value>(&body)
                            && let Some(msgs) = parsed["messages"].as_array()
                        {
                            for msg in msgs {
                                if let Some(parts) = msg["content"].as_array() {
                                    for part in parts {
                                        if let Some(txt) = part["text"].as_str()
                                            && let Ok(inner) = serde_json::from_str::<Value>(txt)
                                            && let Some(marks) = inner["som_marks"].as_array()
                                        {
                                            for m in marks {
                                                if m["label"].as_str() == Some("Retry")
                                                    && let Some(mid) = m["id"].as_u64()
                                                {
                                                    retry_id = mid;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        json!({ "som_id": retry_id, "confidence": 0.98 }).to_string()
                    } else if body.contains("zoomed_region") {
                        json!({ "bbox": [480, 480, 520, 520], "confidence": 0.99 }).to_string()
                    } else {
                        // Stage 1 coarse bbox in 0..1000 normalized grid.
                        json!({ "bbox": [40, 60, 120, 120], "confidence": 0.91 }).to_string()
                    };

                    let resp_body = json!({
                        "id": "cmpl-wave2",
                        "object": "chat.completion",
                        "created": 1700000000,
                        "model": "deepseek-wave2-mock",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": reply_content },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 120,
                            "completion_tokens": 20,
                            "total_tokens": 140
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let vlm_endpoint = format!("http://127.0.0.1:{vlm_port}/v1");
    let start = run_da_in(
        dir.path(),
        &[
            "session",
            "start",
            "--model",
            "deepseek-wave2-mock",
            "--model-adapter",
            "omlx",
            "--model-endpoint",
            &vlm_endpoint,
        ],
    );
    assert_eq!(start.status.code(), Some(0), "{start:?}");
    let id = json_stdout(&start)["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let open = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.open",
            "--arg",
            &format!("url={}", server.url("/")),
        ],
    );
    assert_eq!(open.status.code(), Some(0), "{open:?}");

    // Type a real secret into the password field before running SoM!
    let secret = "wave2-super-secret-xyz";
    let mut type_cmd = Command::new(da());
    type_cmd
        .current_dir(dir.path())
        .args([
            "session",
            "step",
            &id,
            "--step",
            r##"{"browser.type":{"css":"#secret-token","text":"${env:DA_TEST_SOM_SECRET}"}}"##,
        ])
        .env("DA_TEST_SOM_SECRET", secret);
    let typed = type_cmd.output().unwrap();
    assert_eq!(typed.status.code(), Some(0), "{typed:?}");

    // 1. Locate tiny 12x12 Retry icon with --som --click: must click Retry and never leak secret!
    let som_loc = run_da_in(
        dir.path(),
        &[
            "session",
            "locate",
            &id,
            "--query",
            "Retry icon",
            "--som",
            "--click",
        ],
    );
    assert_eq!(som_loc.status.code(), Some(0), "{som_loc:?}");
    let som_json = json_stdout(&som_loc);
    assert!(som_json["som_id"].as_u64().is_some(), "{som_json}");
    assert_eq!(som_json["coord_mode"], json!("bbox-1000"));
    assert_eq!(
        som_json["synthesized_locator"],
        json!({ "role": "button", "name": "Retry" })
    );
    let read_out = run_da_in(
        dir.path(),
        &["session", "step", &id, "browser.read", "--arg", "css=#out"],
    );
    assert_eq!(read_out.status.code(), Some(0), "{read_out:?}");
    assert_eq!(
        json_stdout(&read_out)["step"]["result"]["text"],
        json!("RETRY_CLICKED")
    );

    // 2. Locate with --deep-think (two-stage CDP clip+scale crop): must run 2 stages and sum usage!
    let dt_loc = run_da_in(
        dir.path(),
        &[
            "session",
            "locate",
            &id,
            "--query",
            "Upvote icon",
            "--deep-think",
        ],
    );
    assert_eq!(dt_loc.status.code(), Some(0), "{dt_loc:?}");
    let dt_json = json_stdout(&dt_loc);
    assert_eq!(dt_json["deep_think"]["stages"], json!(2), "{dt_json}");
    assert_eq!(dt_json["deep_think"]["scale"], json!(2.0), "{dt_json}");
    let dt_crop_w = dt_json["deep_think"]["crop"]["width"].as_u64().unwrap();
    let dt_crop_h = dt_json["deep_think"]["crop"]["height"].as_u64().unwrap();
    assert_eq!(
        dt_json["deep_think"]["crop"]["image_width"].as_u64(),
        Some(dt_crop_w * 2),
        "Stage-2 raster width must match 2x CDP capture: {dt_json}"
    );
    assert_eq!(
        dt_json["deep_think"]["crop"]["image_height"].as_u64(),
        Some(dt_crop_h * 2),
        "Stage-2 raster height must match 2x CDP capture: {dt_json}"
    );
    assert_eq!(dt_json["usage"]["total_tokens"], json!(280), "{dt_json}");

    // Verify 0 leftover SoM badges or input masks remain in the live DOM.
    let chk = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            "css=#check-leftovers",
        ],
    );
    assert_eq!(chk.status.code(), Some(0), "{chk:?}");
    let leftovers = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.read",
            "--arg",
            "css=#leftover-count",
        ],
    );
    assert_eq!(
        json_stdout(&leftovers)["step"]["result"]["text"],
        json!("0")
    );

    // 3. freeze-context -> snapshot reuses frozen state -> mutating step invalidates -> unfreeze-context!
    let frozen = run_da_in(dir.path(), &["session", "freeze-context", &id]);
    assert_eq!(frozen.status.code(), Some(0), "{frozen:?}");
    let frozen_json = json_stdout(&frozen);
    assert_eq!(frozen_json["frozen"], json!(true));
    assert_eq!(frozen_json["has_snapshot"], json!(true));
    assert_eq!(frozen_json["has_screenshot"], json!(true));

    let cached_snap = run_da_in(dir.path(), &["session", "snapshot", &id]);
    assert_eq!(cached_snap.status.code(), Some(0), "{cached_snap:?}");
    assert_eq!(
        json_stdout(&cached_snap)["from_frozen_context"],
        json!(true)
    );

    // Mutating step triggers async banner update AND invalidates frozen context!
    let start_async = run_da_in(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "browser.click",
            "--arg",
            "css=#start-async",
        ],
    );
    assert_eq!(start_async.status.code(), Some(0), "{start_async:?}");

    let live_snap = run_da_in(dir.path(), &["session", "snapshot", &id]);
    assert_eq!(live_snap.status.code(), Some(0), "{live_snap:?}");
    assert!(
        json_stdout(&live_snap).get("from_frozen_context").is_none(),
        "mutating step must invalidate frozen context"
    );

    // 4. wait-for polls until REPORT READY appears, skipping unchanged polls!
    let waited = run_da_in(
        dir.path(),
        &[
            "session",
            "wait-for",
            &id,
            "--assertion",
            "Banner displays REPORT READY",
            "--timeout-ms",
            "5000",
            "--interval-ms",
            "120",
        ],
    );
    assert_eq!(waited.status.code(), Some(0), "{waited:?}");
    let waited_json = json_stdout(&waited);
    assert_eq!(waited_json["passed"], json!(true), "{waited_json}");
    assert!(
        waited_json["checks"].as_u64().unwrap_or(0) >= 1,
        "{waited_json}"
    );

    let unfreeze = run_da_in(dir.path(), &["session", "unfreeze-context", &id]);
    assert_eq!(unfreeze.status.code(), Some(0), "{unfreeze:?}");
    assert_eq!(json_stdout(&unfreeze)["frozen"], json!(false));

    // Export YAML must omit exploration-only model.wait_for / model.locate diagnostics.
    let exp = run_da_in(dir.path(), &["session", "export", &id, "--yaml"]);
    assert_eq!(exp.status.code(), Some(0), "{exp:?}");
    let yaml = String::from_utf8_lossy(&exp.stdout);
    assert!(!yaml.contains("model.wait_for"), "{yaml}");
    assert!(!yaml.contains("model.locate"), "{yaml}");
    assert!(!yaml.contains(secret), "secret must never appear in export");

    // Inspect recorded VLM requests: registered and unregistered editable secrets must never leak
    // into `som_marks`, safe static labels must be preserved, and deep-think stage 2 must crop!
    let reqs = vlm_requests.lock().unwrap().clone();
    for (idx, body) in reqs.iter().enumerate() {
        assert!(
            !body.contains(secret),
            "VLM request #{idx} must NEVER leak registered editable input secret"
        );
    }
    let som_reqs: Vec<&String> = reqs
        .iter()
        .filter(|b| b.contains("\\\"som_marks\\\":"))
        .collect();
    assert_eq!(som_reqs.len(), 1, "expected exactly one SoM locate request");
    for (idx, body) in som_reqs.iter().enumerate() {
        for forbidden in [
            "UNREG_SECRET_TA",
            "UNREG_SECRET_OPT1",
            "UNREG_SECRET_OPT2",
            "UNREG_SECRET_LABEL_CE",
            "UNREG_SECRET_INPUT",
            "UNREG_SECRET_LBLBY_CE",
            "UNREG_SECRET_BTN_CE",
        ] {
            assert!(
                !body.contains(forbidden),
                "SoM request #{idx} must NEVER leak unregistered editable content `{forbidden}`: {body}"
            );
        }
        for safe in ["API Token", "Notes", "Card", "Bio", "Edit", "Wrap"] {
            assert!(
                body.contains(safe),
                "SoM legend #{idx} must preserve safe static label `{safe}`"
            );
        }
    }
    assert!(
        reqs.iter().any(|b| b.contains("zoomed_region")),
        "deep-think must invoke stage 2 with zoomed_region crop_hint"
    );

    let stop = run_da_in(dir.path(), &["session", "stop", &id]);
    assert_eq!(stop.status.code(), Some(0), "{stop:?}");

    vlm_stop.store(true, Ordering::Relaxed);
    let _ = vlm_thread.join();
}

#[cfg(feature = "ai")]
#[test]
fn repair_repairs_drifted_browser_locators_preserves_env_secret_and_passes_lint_and_zero_token_run()
{
    use std::io::Read;
    use std::net::TcpListener;

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let v2_html = r#"<!doctype html><html><head><meta charset="utf-8"><title>Checkout v2</title></head><body>
      <h1>Redesigned Checkout (v2)</h1>
      <div style="margin-top:40px">
        <label for="voucher-field">Voucher</label>
        <input id="voucher-field" placeholder="Enter voucher" />
        <button class="cta-v2-primary" type="button">Complete Purchase</button>
        <div id="s7-msg"></div>
      </div>
      <script>
        document.querySelector('.cta-v2-primary').addEventListener('click', () => {
          const val = document.getElementById('voucher-field').value;
          document.getElementById('s7-msg').textContent = 'Purchased (v2) with ' + val;
        });
      </script>
    </body></html>"#;

    let page_server = PageServer::start(BTreeMap::from([("/v2".to_string(), v2_html.to_string())]));
    let dir = TempDir::new("browser-repair-e2e");

    // Local OpenAI-compatible mock VLM server for `select_ref` calls.
    let vlm_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock VLM");
    let vlm_port = vlm_listener.local_addr().unwrap().port();
    vlm_listener
        .set_nonblocking(true)
        .expect("set nonblocking VLM listener");
    let vlm_stop = Arc::new(AtomicBool::new(false));
    let vlm_stop_bg = Arc::clone(&vlm_stop);
    let vlm_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let vlm_requests_bg = Arc::clone(&vlm_requests);

    let vlm_thread = thread::spawn(move || {
        while !vlm_stop_bg.load(Ordering::Relaxed) {
            match vlm_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let mut expected_len: Option<usize> = None;
                    let mut header_end: Option<usize> = None;
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if header_end.is_none()
                                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    header_end = Some(pos + 4);
                                    let hdrs = String::from_utf8_lossy(&buf[..pos]);
                                    for line in hdrs.lines() {
                                        if let Some((k, v)) = line.split_once(':')
                                            && k.trim().eq_ignore_ascii_case("content-length")
                                        {
                                            expected_len = v.trim().parse::<usize>().ok();
                                        }
                                    }
                                }
                                if let (Some(h), Some(cl)) = (header_end, expected_len)
                                    && buf.len() >= h + cl
                                {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let body_str = header_end
                        .map(|h| String::from_utf8_lossy(&buf[h..]).to_string())
                        .unwrap_or_default();
                    vlm_requests_bg.lock().unwrap().push(body_str.clone());

                    // Parse candidate refs from the prompt payload JSON embedded in messages.
                    let chosen_ref = extract_candidate_ref_for_repair(&body_str);
                    let content = json!({
                        "ref": chosen_ref,
                        "confidence": 0.98
                    })
                    .to_string();
                    let resp_body = json!({
                        "id": "chatcmpl-repair-e2e",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "mock-repair-vlm",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": content },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 110,
                            "completion_tokens": 14,
                            "total_tokens": 124
                        }
                    })
                    .to_string();
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(http.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let case_v1 = dir.path().join("s7-v1.yaml");
    let case_v2 = dir.path().join("s7-v2.yaml");
    fs::write(
        &case_v1,
        r##"name: Browser Repair Drift E2E
tags:
  - web
vars:
  url: http://127.0.0.1:1/placeholder
steps:
  - browser.open:
      url: "${url}"
  - browser.type:
      role: textbox
      name: Promo code
      text: "${env:DA_E2E_REPAIR_SECRET}"
      timeout_ms: 800
  - browser.click:
      role: button
      name: Place Order
      timeout_ms: 800
  - browser.read:
      css: "#s7-msg"
    expect:
      - path: $.text
        contains: "Purchased (v2) with"
    save:
      status_msg: $.text
"##,
    )
    .expect("write v1 case");

    let secret_val = "MY_REAL_E2E_SECRET_77";
    let v2_url = page_server.url("/v2");
    let vlm_endpoint = format!("http://127.0.0.1:{vlm_port}/v1/");

    let repair_out = Command::new(da())
        .current_dir(dir.path())
        .env("DA_E2E_REPAIR_SECRET", secret_val)
        .env("DA_MOCK_API_KEY", "dummy-key")
        .args([
            "--output",
            "json",
            "repair",
            case_v1.to_str().unwrap(),
            "--var",
            &format!("url={v2_url}"),
            "--out",
            case_v2.to_str().unwrap(),
            "--model",
            "openai::mock-repair-vlm",
            "--model-endpoint",
            &vlm_endpoint,
            "--model-api-key-env",
            "DA_MOCK_API_KEY",
        ])
        .output()
        .expect("run da repair");

    // Stop the mock VLM server BEFORE running zero-token replay to prove zero network/model use.
    vlm_stop.store(true, Ordering::Relaxed);
    let _ = vlm_thread.join();

    assert_eq!(
        repair_out.status.code(),
        Some(0),
        "da repair failed: stdout={} stderr={}",
        String::from_utf8_lossy(&repair_out.stdout),
        String::from_utf8_lossy(&repair_out.stderr)
    );
    let repair_json: Value = serde_json::from_slice(&repair_out.stdout).expect("parse repair json");
    assert_eq!(repair_json["ok"], json!(true), "{repair_json}");
    assert_eq!(repair_json["status"], json!("repaired"), "{repair_json}");
    assert_eq!(repair_json["total_repairs"], json!(2), "{repair_json}");
    assert_eq!(repair_json["lint_against_passed"], json!(true));
    assert_eq!(repair_json["verified_zero_token"], json!(true));
    assert_eq!(repair_json["wrote"], json!(true));
    assert!(
        !repair_json.to_string().contains(secret_val),
        "repair JSON output must redact secret"
    );

    // Repaired YAML preserves secret placeholder and un-baked vars, and updates only locators.
    let repaired_yaml = fs::read_to_string(&case_v2).expect("read repaired YAML");
    assert!(repaired_yaml.contains("Voucher"), "{repaired_yaml}");
    assert!(
        repaired_yaml.contains("Complete Purchase"),
        "{repaired_yaml}"
    );
    assert!(
        repaired_yaml.contains("\"${env:DA_E2E_REPAIR_SECRET}\""),
        "secret env placeholder must stay unexpanded: {repaired_yaml}"
    );
    assert!(
        !repaired_yaml.contains(secret_val),
        "raw secret must never be written into repaired YAML: {repaired_yaml}"
    );
    assert!(
        repaired_yaml.contains("http://127.0.0.1:1/placeholder"),
        "CLI `--var url=...` must not overwrite `vars:` in repaired YAML: {repaired_yaml}"
    );

    // Confirm VLM never saw the secret value.
    let recorded_reqs = vlm_requests.lock().unwrap().clone();
    assert_eq!(
        recorded_reqs.len(),
        2,
        "expected exactly 2 select_ref calls"
    );
    for (idx, body) in recorded_reqs.iter().enumerate() {
        assert!(
            !body.contains(secret_val),
            "VLM request #{idx} must NEVER leak secret payload"
        );
    }

    // Independent `da lint --against` passes with exit 0.
    let lint_out = Command::new(da())
        .current_dir(dir.path())
        .env("DA_E2E_REPAIR_SECRET", secret_val)
        .args([
            "lint",
            case_v2.to_str().unwrap(),
            "--against",
            case_v1.to_str().unwrap(),
            "--var",
            &format!("url={v2_url}"),
        ])
        .output()
        .expect("run da lint --against");
    assert_eq!(
        lint_out.status.code(),
        Some(0),
        "da lint --against failed: stdout={} stderr={}",
        String::from_utf8_lossy(&lint_out.stdout),
        String::from_utf8_lossy(&lint_out.stderr)
    );

    // Independent zero-token `da run` replay passes with VLM server completely stopped.
    let run_out = Command::new(da())
        .current_dir(dir.path())
        .env("DA_E2E_REPAIR_SECRET", secret_val)
        .env_remove("DA_MODEL")
        .args([
            "run",
            case_v2.to_str().unwrap(),
            "--var",
            &format!("url={v2_url}"),
            "--no-bundle",
        ])
        .output()
        .expect("run da run zero-token replay");
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "zero-token da run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
}

#[cfg(feature = "ai")]
fn extract_candidate_ref_for_repair(request_body: &str) -> String {
    let (want_role, want_name) =
        if request_body.contains("browser.type") || request_body.contains("Promo code") {
            ("textbox", "Voucher")
        } else {
            ("button", "Complete Purchase")
        };
    let find_in_json = |text: &str| -> Option<String> {
        let inner = serde_json::from_str::<Value>(text).ok()?;
        let candidates = inner.get("candidates")?.as_array()?;
        for cand in candidates {
            let role_ok = cand.get("role").and_then(Value::as_str) == Some(want_role);
            let matches_name = cand.get("name").and_then(Value::as_str) == Some(want_name)
                || cand.get("text").and_then(Value::as_str) == Some(want_name)
                || cand.get("label").and_then(Value::as_str) == Some(want_name);
            if role_ok
                && matches_name
                && let Some(ref_id) = cand.get("ref").and_then(Value::as_str)
            {
                return Some(ref_id.to_string());
            }
        }
        None
    };
    if let Ok(outer) = serde_json::from_str::<Value>(request_body)
        && let Some(messages) = outer.get("messages").and_then(Value::as_array)
    {
        for msg in messages {
            if let Some(text) = msg.get("content").and_then(Value::as_str)
                && let Some(found) = find_in_json(text)
            {
                return found;
            }
            if let Some(parts) = msg.get("content").and_then(Value::as_array) {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && let Some(found) = find_in_json(text)
                    {
                        return found;
                    }
                }
            }
        }
    }
    "e1".to_string()
}

#[cfg(feature = "live-preview")]
#[test]
fn playground_live_screencast_step_snapshot_takeover_and_export_e2e() {
    use std::io::Read;
    use std::net::TcpStream;

    use do_anything::core::case;
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::playground::{PlaygroundConfig, PlaygroundServer};
    use tungstenite::Message;

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let html = r#"<!doctype html><html><head><meta charset="utf-8"><title>Playground E2E</title></head>
      <body style="font-family:sans-serif;padding:24px">
        <h1>Playground Target</h1>
        <button id="go" type="button" style="padding:12px 20px;font-size:16px">Launch Rocket</button>
        <div id="out" style="margin-top:16px">Idle</div>
        <script>
          document.getElementById('go').addEventListener('click', () => {
            document.getElementById('out').textContent = 'Launched!';
          });
        </script>
      </body></html>"#;
    let page_server = PageServer::start(BTreeMap::from([("/pg".to_string(), html.to_string())]));
    let dir = TempDir::new("browser-playground-e2e");

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    let mut pg = PlaygroundServer::start(
        PlaygroundConfig {
            sessions_dir: dir.path().join("sessions"),
            session_id: None,
            initial_url: Some(page_server.url("/pg")),
            connect: None,
            headless: true,
            port: 0,
            format: "jpeg".to_string(),
            quality: 75,
            max_width: Some(640),
            max_height: Some(400),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            base_directory: dir.path().to_path_buf(),
        },
        registry,
    )
    .expect("start playground with headless Chrome");

    let addr = pg.addr();
    let auth_hdr = format!("Bearer {}", pg.token());

    let api_call = |method: &str, path: &str, body: Option<&str>| -> (u16, Value) {
        let mut stream = TcpStream::connect(addr).expect("connect playground");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: {auth_hdr}\r\nConnection: close\r\n"
        );
        if let Some(payload) = body {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ));
        } else {
            req.push_str("\r\n");
        }
        stream.write_all(req.as_bytes()).expect("write req");
        stream.flush().expect("flush");
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw);
        let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, "{}"));
        let code = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        (
            code,
            serde_json::from_str(resp_body).unwrap_or_else(|_| json!({ "raw": resp_body })),
        )
    };

    // 1. Connect WebSocket `/ws`, authenticate via first-frame auth, and receive a real JPEG frame!
    let (mut ws, _) = tungstenite::connect(pg.ws_url()).expect("connect playground ws");
    ws.send(Message::Text(
        json!({ "type": "auth", "token": pg.token() })
            .to_string()
            .into(),
    ))
    .expect("send ws auth");
    let mut got_ready = false;
    let mut got_frame = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline && (!got_ready || !got_frame) {
        if let Ok(Message::Text(txt)) = ws.read()
            && let Ok(val) = serde_json::from_str::<Value>(&txt)
        {
            match val.get("type").and_then(Value::as_str) {
                Some("ready") => got_ready = true,
                Some("frame") => {
                    assert_eq!(val["format"], "jpeg");
                    assert!(
                        val["data"].as_str().is_some_and(|s| s.len() > 100),
                        "expected non-empty base64 screencast frame"
                    );
                    got_frame = true;
                }
                _ => {}
            }
        }
    }
    assert!(got_ready, "expected ready message on playground WS");
    assert!(got_frame, "expected real CDP screencast frame from Chrome");

    // 2. Take snapshot and find the "Launch Rocket" button ref in the returned AX tree.
    let (st, snap) = api_call("POST", "/api/snapshot", Some("{}"));
    assert_eq!(st, 200, "{snap}");
    fn find_ref_by_role_and_name(node: &Value, role: &str, name: &str) -> Option<String> {
        if let Some(items) = node.as_array() {
            for item in items {
                if let Some(found) = find_ref_by_role_and_name(item, role, name) {
                    return Some(found);
                }
            }
            return None;
        }
        if node.get("role").and_then(Value::as_str) == Some(role)
            && node.get("name").and_then(Value::as_str) == Some(name)
            && let Some(r) = node.get("ref").and_then(Value::as_str)
        {
            return Some(r.to_string());
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                if let Some(found) = find_ref_by_role_and_name(child, role, name) {
                    return Some(found);
                }
            }
        }
        None
    }
    let btn_ref = find_ref_by_role_and_name(&snap["snapshot"]["tree"], "button", "Launch Rocket")
        .unwrap_or_else(|| panic!("find Launch Rocket button ref in snapshot: {snap}"));

    // 3. Pause for human takeover -> agent step is immediately rejected; then resume -> step succeeds!
    let (st, paused) = api_call("POST", "/api/pause", Some(r#"{"reason":"manual check"}"#));
    assert_eq!(st, 200, "{paused}");
    assert_eq!(paused["paused_for_human"], true);

    let (st, blocked) = api_call(
        "POST",
        "/api/step",
        Some(&json!({ "action": "browser.click", "args": { "ref": btn_ref } }).to_string()),
    );
    assert_ne!(st, 200, "step must be blocked while paused: {blocked}");

    let (st, resumed) = api_call("POST", "/api/resume", Some("{}"));
    assert_eq!(st, 200, "{resumed}");
    assert_eq!(resumed["paused_for_human"], false);

    let (st, clicked) = api_call(
        "POST",
        "/api/step",
        Some(&json!({ "action": "browser.click", "args": { "ref": btn_ref } }).to_string()),
    );
    assert_eq!(st, 200, "click after resume failed: {clicked}");

    // 4. Export deterministic YAML and verify it parses cleanly with `case::parse`.
    let (st, exported) = api_call(
        "POST",
        "/api/export",
        Some(r#"{"case_name":"Playground Exported Flow"}"#),
    );
    assert_eq!(st, 200, "export failed: {exported}");
    let yaml = exported["yaml"].as_str().expect("exported yaml");
    assert!(yaml.contains("Launch Rocket"), "{yaml}");
    let parsed = case::parse(yaml).expect("exported YAML must parse cleanly");
    assert_eq!(parsed.name, "Playground Exported Flow");
    assert_eq!(parsed.steps.len(), 2);

    let _ = ws.close(None);
    pg.shutdown();
}

#[cfg(feature = "live-preview")]
#[test]
fn playground_attached_to_existing_session_inherits_browser_options_on_api_open() {
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::playground::{PlaygroundConfig, PlaygroundServer};
    use do_anything::session::{self, SessionRequest, StepInput};
    use std::io::Read;
    use std::net::TcpStream;

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let page_server = PageServer::start(BTreeMap::from([
        (
            "/one".to_string(),
            "<!doctype html><html><head><title>Page One</title></head><body><h1>One</h1></body></html>"
                .to_string(),
        ),
        (
            "/two".to_string(),
            "<!doctype html><html><head><title>Page Two</title></head><body><h1>Two</h1></body></html>"
                .to_string(),
        ),
    ]));
    let dir = TempDir::new("browser-playground-attach-opts");
    let sessions_dir = dir.path().join("sessions");

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    // 1. Start an existing session and open `/one` with custom viewport dimensions (960x640).
    let start_resp = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    let session_id = start_resp.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();
    let open1 = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Flags {
                action: "browser.open".to_string(),
                with_raw: Some(
                    json!({
                        "url": page_server.url("/one"),
                        "headless": true,
                        "width": 960,
                        "height": 640
                    })
                    .to_string(),
                ),
                args: Vec::new(),
                save: Vec::new(),
            },
        },
        &registry,
    );
    assert_eq!(open1.payload["ok"], true, "{}", open1.payload);

    // 2. Attach Playground to the existing session without repeating width/height.
    let mut pg_registry = Registry::new();
    drivers::register(&mut pg_registry).expect("register drivers");
    drivers::register_observers(&mut pg_registry).expect("register observers");
    let mut pg = PlaygroundServer::start(
        PlaygroundConfig {
            sessions_dir: sessions_dir.clone(),
            session_id: Some(session_id.clone()),
            initial_url: None,
            connect: None,
            headless: true,
            port: 0,
            format: "jpeg".to_string(),
            quality: 75,
            max_width: None,
            max_height: None,
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            base_directory: dir.path().to_path_buf(),
        },
        pg_registry,
    )
    .expect("attach playground to existing session");

    // 3. Call `POST /api/open` with only `{"url": ...}`: must inherit 960x640 and succeed!
    let addr = pg.addr();
    let payload = json!({ "url": page_server.url("/two") }).to_string();
    let mut stream = TcpStream::connect(addr).expect("connect playground");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("timeout");
    let req = format!(
        "POST /api/open HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        pg.token(),
        payload.len()
    );
    stream.write_all(req.as_bytes()).expect("write req");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, "{}"));
    assert!(
        head.starts_with("HTTP/1.1 200 OK"),
        "POST /api/open on attached custom-viewport session must succeed: {head}\n{resp_body}"
    );
    let resp_json: Value = serde_json::from_str(resp_body).expect("parse open response");
    assert_eq!(resp_json["ok"], true, "{resp_json}");

    pg.shutdown();
    // Clean up externally owned session.
    let _ = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: session_id,
        },
        &registry,
    );
}

#[test]
fn session_snapshot_lazy_dfs_handles_large_deep_dom_and_scoped_ref() {
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };

    // Build a large local DOM (>5,000 elements) where the primary interactive controls
    // sit 12 wrapper <div> levels deep (past `AX_SEED_DEPTH = 7`), followed by a huge
    // 5,000-row tail that lazy DFS must stop before traversing.
    let mut html = String::from(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>Large Deep DOM</title></head><body>"#,
    );
    for _ in 0..12 {
        html.push_str("<div>");
    }
    html.push_str(
        r#"<button id="before-btn" type="button">Before Section</button>
           <section aria-label="Deep Controls">
             <h2>Deep Heading</h2>
             <p>Deep Note</p>
             <button id="deep-btn" type="button">Deep Action</button>
             <div id="deep-out">idle</div>
           </section>
           <button id="outside-btn" type="button">Outside Sibling</button>"#,
    );
    for _ in 0..12 {
        html.push_str("</div>");
    }
    html.push_str(r#"<div id="huge-tail"><table><tbody>"#);
    for i in 0..2500 {
        html.push_str(&format!(
            "<tr><td>Row {i}</td><td><a href=\"#r{i}\">Link {i}</a></td></tr>"
        ));
    }
    html.push_str(
        r#"</tbody></table></div>
           <script>
             document.getElementById('deep-btn').addEventListener('click', () => {
               document.getElementById('deep-out').textContent = 'clicked-deep';
             });
           </script></body></html>"#,
    );

    let page_server = PageServer::start(BTreeMap::from([("/large".to_string(), html)]));
    let dir = TempDir::new("browser-large-deep-dom");
    let sessions_dir = dir.path().join("sessions");

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    let start = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    let session_id = start.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let open = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Flags {
                action: "browser.open".to_string(),
                with_raw: Some(
                    json!({
                        "url": page_server.url("/large"),
                        "headless": true,
                        "width": 1280,
                        "height": 800
                    })
                    .to_string(),
                ),
                args: Vec::new(),
                save: Vec::new(),
            },
        },
        &registry,
    );
    assert_eq!(open.payload["ok"], true, "{}", open.payload);

    fn find_ref(node: &Value, role: &str, name: &str) -> Option<String> {
        if let Some(items) = node.as_array() {
            for item in items {
                if let Some(found) = find_ref(item, role, name) {
                    return Some(found);
                }
            }
            return None;
        }
        if node.get("role").and_then(Value::as_str) == Some(role)
            && node.get("name").and_then(Value::as_str) == Some(name)
            && let Some(r) = node.get("ref").and_then(Value::as_str)
        {
            return Some(r.to_string());
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                if let Some(found) = find_ref(child, role, name) {
                    return Some(found);
                }
            }
        }
        None
    }

    // 1. Unscoped snapshot expands past 12 nested <div>s, finds Deep Controls + Deep Action,
    //    and truncates cleanly at max_nodes=150 instead of walking all 5,000+ tail nodes.
    let snap = session::handle(
        SessionRequest::Snapshot {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            scope_ref: None,
            max_depth: None,
            max_nodes: None,
        },
        &registry,
    );
    assert_eq!(snap.payload["ok"], true, "{}", snap.payload);
    assert_eq!(snap.payload["snapshot"]["truncated"], true);
    assert_eq!(snap.payload["snapshot"]["node_count"], 150);
    let tree = &snap.payload["snapshot"]["tree"];
    let section_ref = find_ref(tree, "region", "Deep Controls")
        .unwrap_or_else(|| panic!("expected Deep Controls region past depth 7: {tree}"));
    let deep_btn_ref = find_ref(tree, "button", "Deep Action")
        .unwrap_or_else(|| panic!("expected Deep Action button past depth 7: {tree}"));
    assert!(find_ref(tree, "button", "Outside Sibling").is_some());

    // 2. Scoped `--ref` snapshot uses `getPartialAXTree` + lazy DFS: includes Deep Action
    //    and Deep Note while excluding Outside Sibling.
    let scoped = session::handle(
        SessionRequest::Snapshot {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            scope_ref: Some(section_ref),
            max_depth: None,
            max_nodes: Some(40),
        },
        &registry,
    );
    assert_eq!(scoped.payload["ok"], true, "{}", scoped.payload);
    let scoped_tree = &scoped.payload["snapshot"]["tree"];
    let scoped_btn_ref = find_ref(scoped_tree, "button", "Deep Action")
        .unwrap_or_else(|| panic!("expected Deep Action in scoped snapshot: {scoped_tree}"));
    assert!(
        find_ref(scoped_tree, "button", "Before Section").is_none(),
        "scoped snapshot must exclude preceding siblings: {scoped_tree}"
    );
    assert!(
        find_ref(scoped_tree, "button", "Outside Sibling").is_none(),
        "scoped snapshot must exclude following siblings: {scoped_tree}"
    );
    assert_ne!(deep_btn_ref, scoped_btn_ref);

    // 3. Clicking the button via the scoped ref succeeds on the live DOM.
    let click = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Flags {
                action: "browser.click".to_string(),
                with_raw: Some(json!({ "ref": scoped_btn_ref }).to_string()),
                args: Vec::new(),
                save: Vec::new(),
            },
        },
        &registry,
    );
    assert_eq!(click.payload["ok"], true, "{}", click.payload);

    let read = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Flags {
                action: "browser.read".to_string(),
                with_raw: Some(json!({ "css": "#deep-out" }).to_string()),
                args: Vec::new(),
                save: Vec::new(),
            },
        },
        &registry,
    );
    assert_eq!(read.payload["step"]["result"]["text"], "clicked-deep");

    let _ = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: session_id,
        },
        &registry,
    );
}

#[test]
fn ua_shadow_spinbuttons_inner_scroll_clipping_and_native_select_option_refs() {
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let html = r#"<!doctype html><html><head><meta charset="utf-8"><title>Actionability Fixes</title>
<style>
  body { margin: 16px; font-family: sans-serif; }
  .date-wrap { position: relative; display: inline-block; margin-left: 24px; }
  #dt-cover { position: absolute; inset: 0; background: rgba(0,0,0,0.4); z-index: 10; }
  #scroll-pane { width: 240px; height: 120px; overflow-y: scroll; border: 1px solid #333; margin-top: 12px; }
  #hard-clip { width: 240px; height: 40px; overflow: hidden; border: 1px solid #900; margin-top: 12px; }
</style></head><body>
  <div>
    <label>Open Date <input id="dt" type="date" value="2025-01-15" /></label>
    <div class="date-wrap">
      <label>Blocked Date <input id="dt-covered" type="date" value="2025-02-20" /></label>
      <div id="dt-cover"></div>
    </div>
  </div>

  <div id="scroll-pane">
    <div style="height: 260px;">Top filler</div>
    <button id="below-fold" type="button" onclick="document.getElementById('scroll-out').textContent='below-clicked'">Below Fold</button>
  </div>
  <div id="scroll-out">idle</div>

  <div id="hard-clip">
    <div style="height: 120px;">Clipped filler</div>
    <button id="hard-clipped" type="button">Hard Clipped</button>
  </div>

  <div style="margin-top: 12px;">
    <select id="single-sel" aria-label="Single Choice">
      <option value="a">Alpha</option>
      <option value="b">Beta</option>
    </select>
    <select id="multi-sel" aria-label="Multi Choice" multiple size="3">
      <option value="x">Xray</option>
      <option value="y">Yankee</option>
    </select>
    <div role="listbox" aria-label="Aria List">
      <div role="option" id="aria-opt">Custom Item</div>
    </div>
  </div>
</body></html>"#
        .to_string();

    let page_server = PageServer::start(BTreeMap::from([("/fixes".to_string(), html)]));
    let dir = TempDir::new("browser-actionability-fixes");
    let sessions_dir = dir.path().join("sessions");

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    let start = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    let session_id = start.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let step = |action: &str, with_val: Value| {
        session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: session_id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: action.to_string(),
                    with_raw: Some(with_val.to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        )
    };

    let open = step(
        "browser.open",
        json!({
            "url": page_server.url("/fixes"),
            "headless": true,
            "width": 800,
            "height": 600
        }),
    );
    assert_eq!(open.payload["ok"], true, "{}", open.payload);

    let snap = session::handle(
        SessionRequest::Snapshot {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            scope_ref: None,
            max_depth: None,
            max_nodes: Some(200),
        },
        &registry,
    );
    assert_eq!(snap.payload["ok"], true, "{}", snap.payload);
    let tree = &snap.payload["snapshot"]["tree"];

    fn find_nodes<'a>(node: &'a Value, role: &str, name: Option<&str>, out: &mut Vec<&'a Value>) {
        if let Some(items) = node.as_array() {
            for item in items {
                find_nodes(item, role, name, out);
            }
            return;
        }
        let role_ok = node.get("role").and_then(Value::as_str) == Some(role);
        let name_ok = name.is_none_or(|n| node.get("name").and_then(Value::as_str) == Some(n));
        if role_ok && name_ok {
            out.push(node);
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                find_nodes(child, role, name, out);
            }
        }
    }

    // --- Bug 1: UA Shadow DOM spinbuttons inside <input type="date"> ---
    let mut date_nodes = Vec::new();
    find_nodes(tree, "Date", None, &mut date_nodes);
    assert!(
        date_nodes.len() >= 2,
        "expected both date inputs in snapshot: {tree}"
    );
    let mut open_months = Vec::new();
    find_nodes(date_nodes[0], "spinbutton", None, &mut open_months);
    // Pick the 2nd spinbutton (month in YYYY/MM/DD or day in MM/DD/YYYY — any 2-digit field accepts "06").
    let open_spin_ref = open_months[1]
        .get("ref")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("expected spinbutton ref in first date input: {date_nodes:?}"))
        .to_string();

    let mut covered_months = Vec::new();
    find_nodes(date_nodes[1], "spinbutton", None, &mut covered_months);
    let covered_spin_ref = covered_months[1]
        .get("ref")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("expected spinbutton ref in second date input: {date_nodes:?}"))
        .to_string();

    let click_spin = step(
        "browser.click",
        json!({ "ref": open_spin_ref, "timeout_ms": 1500 }),
    );
    assert_eq!(
        click_spin.payload["ok"], true,
        "clicking UA shadow spinbutton must succeed without false occlusion by host <input>: {}",
        click_spin.payload
    );

    let type_spin = step(
        "browser.type",
        json!({ "ref": open_spin_ref, "text": "06", "timeout_ms": 1500 }),
    );
    assert_eq!(
        type_spin.payload["ok"], true,
        "typing into UA shadow spinbutton must accept closed-host focus: {}",
        type_spin.payload
    );

    // Negative control: genuinely occluded <input type="date"> must still fail occlusion.
    let click_covered = step(
        "browser.click",
        json!({ "ref": covered_spin_ref, "timeout_ms": 400 }),
    );
    assert_eq!(click_covered.payload["ok"], false);
    let covered_err = click_covered.payload["step"]["error"]["message"]
        .as_str()
        .unwrap_or("");
    assert!(
        covered_err.contains("was occluded by") && covered_err.contains("dt-cover"),
        "occluded date input must report blocker #dt-cover: {covered_err} (full: {})",
        click_covered.payload
    );

    // --- Bug 2: Element clipped inside inner scrollable container within viewport ---
    let mut below_btns = Vec::new();
    find_nodes(tree, "button", Some("Below Fold"), &mut below_btns);
    let below_ref = below_btns[0]
        .get("ref")
        .and_then(Value::as_str)
        .expect("Below Fold button ref")
        .to_string();

    let click_below = step(
        "browser.click",
        json!({ "ref": below_ref, "timeout_ms": 2000 }),
    );
    assert_eq!(
        click_below.payload["ok"], true,
        "button below inner scroll container fold must scroll into view and click cleanly: {}",
        click_below.payload
    );
    let scroll_out = step("browser.read", json!({ "css": "#scroll-out" }));
    assert_eq!(
        scroll_out.payload["step"]["result"]["text"],
        "below-clicked"
    );

    // Negative control: non-scrollable overflow:hidden clipped button must still fail occlusion.
    let click_hard_clip = step(
        "browser.click",
        json!({ "css": "#hard-clipped", "timeout_ms": 400 }),
    );
    assert_eq!(click_hard_clip.payload["ok"], false);
    let hard_clip_err = click_hard_clip.payload["step"]["error"]["message"]
        .as_str()
        .unwrap_or("");
    assert!(
        hard_clip_err.contains("was occluded by"),
        "hard-clipped non-scrollable button must still fail occlusion: {hard_clip_err} (full: {})",
        click_hard_clip.payload
    );

    // --- Bug 3: Native <select> dropdown <option> refs + fail-fast guidance ---
    let mut single_sels = Vec::new();
    find_nodes(tree, "combobox", Some("Single Choice"), &mut single_sels);
    assert_eq!(
        single_sels.len(),
        1,
        "expected Single Choice combobox in snapshot: {tree}"
    );
    let single_sel_ref = single_sels[0]
        .get("ref")
        .and_then(Value::as_str)
        .expect("Single Choice combobox must have a ref")
        .to_string();

    let mut native_opts = Vec::new();
    find_nodes(single_sels[0], "option", None, &mut native_opts);
    assert!(
        native_opts.len() >= 2,
        "native <select> option labels must remain visible in snapshot tree: {:?}",
        single_sels[0]
    );
    for opt in &native_opts {
        assert!(
            opt.get("ref").is_none(),
            "native single-select <option> must not expose a clickable ref: {opt}"
        );
    }

    // Negative controls: <select multiple size=3> and ARIA listbox <option> keep clickable refs.
    let mut multi_opts = Vec::new();
    find_nodes(tree, "option", Some("Yankee"), &mut multi_opts);
    assert!(
        multi_opts
            .first()
            .and_then(|n| n.get("ref"))
            .and_then(Value::as_str)
            .is_some(),
        "multi-select listbox <option> must retain clickable ref: {tree}"
    );
    let mut aria_opts = Vec::new();
    find_nodes(tree, "option", Some("Custom Item"), &mut aria_opts);
    assert!(
        aria_opts
            .first()
            .and_then(|n| n.get("ref"))
            .and_then(Value::as_str)
            .is_some(),
        "ARIA listbox option must retain clickable ref: {tree}"
    );

    // Clicking a hidden single-select <option> via CSS must fail fast and guide to browser.select.
    let t0 = std::time::Instant::now();
    let click_opt = step(
        "browser.click",
        json!({ "css": "#single-sel option[value='b']", "timeout_ms": 2000 }),
    );
    let elapsed_ms = t0.elapsed().as_millis();
    assert_eq!(click_opt.payload["ok"], false);
    let opt_err = click_opt.payload["step"]["error"]["message"]
        .as_str()
        .unwrap_or("");
    assert!(
        opt_err.contains("browser.select"),
        "clicking native <select> <option> must guide caller to browser.select: {opt_err} (full: {})",
        click_opt.payload
    );
    assert!(
        elapsed_ms < 1500,
        "clicking native <select> <option> should fail fast rather than polling until timeout ({elapsed_ms}ms)"
    );

    // Selecting via browser.select on the combobox ref succeeds cleanly.
    let sel_beta = step(
        "browser.select",
        json!({ "ref": single_sel_ref, "label": "Beta" }),
    );
    assert_eq!(sel_beta.payload["ok"], true, "{}", sel_beta.payload);
    assert_eq!(sel_beta.payload["step"]["result"]["value"], "b");

    let _ = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: session_id,
        },
        &registry,
    );
}

#[test]
fn unnamed_icon_hints_temporal_input_typing_and_select_click_guidance() {
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let svg_icon = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='16' height='16'%3E%3Crect width='16' height='16' fill='%23333'/%3E%3C/svg%3E";
    let html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>Second Layer Fixes</title>
<style>
  body {{ margin: 16px; font-family: sans-serif; }}
  .reply, .like, #send-reply {{ display: inline-block; width: 16px; height: 16px; margin-right: 8px; cursor: pointer; content: url("{svg_icon}"); }}
</style></head><body>
  <div id="icons">
    <span class="reply" onclick="document.getElementById('icon-out').textContent='reply'"></span>
    <span class="like" onclick="this.classList.toggle('active'); document.getElementById('icon-out').textContent='like:' + this.classList.contains('active')"></span>
    <span id="send-reply" onclick="document.getElementById('icon-out').textContent='sent'"></span>
    <button class="close-modal" type="button" onclick="document.getElementById('icon-out').textContent='closed'"><svg width="12" height="12"><rect width="12" height="12"/></svg></button>
    <button id="save-btn" type="button">Save</button>
    <canvas id="click-canvas" width="20" height="20"></canvas>
  </div>
  <div id="icon-out">idle</div>

  <div id="forms" style="margin-top: 12px;">
    <input id="dt" type="date" oninput="window.__dtEvents=(window.__dtEvents||0)+1" onchange="window.__dtEvents=(window.__dtEvents||0)+10" />
    <input id="tm" type="time" oninput="window.__tmEvents=(window.__tmEvents||0)+1" onchange="window.__tmEvents=(window.__tmEvents||0)+10" />
    <input id="dtl" type="datetime-local" aria-label="Event Start" oninput="window.__dtlEvents=(window.__dtlEvents||0)+1" onchange="window.__dtlEvents=(window.__dtlEvents||0)+10" />
    <input id="wk" type="week" aria-label="Billing Week" value="2025-W10" />
    <input id="dt-ro" type="date" aria-label="Readonly Date" readonly value="2000-01-01" oninput="window.__dtRoEvents=(window.__dtRoEvents||0)+1" onchange="window.__dtRoEvents=(window.__dtRoEvents||0)+10" />
    <input id="plain" type="text" value="hello" />
    <input id="pw" type="password" value="s3cr3t" />
    <select id="sel" aria-label="Choice">
      <option value="a">Alpha</option>
      <option value="b">Beta</option>
    </select>
  </div>
  <div id="probe-out"></div>
  <button id="probe-btn" type="button" onclick="document.getElementById('probe-out').textContent=JSON.stringify({{dt:document.getElementById('dt').value, dtEv:window.__dtEvents||0, tm:document.getElementById('tm').value, tmEv:window.__tmEvents||0, dtl:document.getElementById('dtl').value, dtlEv:window.__dtlEvents||0, wk:document.getElementById('wk').value, dtRo:document.getElementById('dt-ro').value, dtRoEv:window.__dtRoEvents||0, plain:document.getElementById('plain').value}})">Probe</button>
</body></html>"#
    );

    let page_server = PageServer::start(BTreeMap::from([("/second-layer".to_string(), html)]));
    let dir = TempDir::new("browser-second-layer-fixes");
    let sessions_dir = dir.path().join("sessions");

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    let start = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    let session_id = start.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let step = |action: &str, with_val: Value| {
        session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: session_id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: action.to_string(),
                    with_raw: Some(with_val.to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        )
    };

    let snapshot = || {
        session::handle(
            SessionRequest::Snapshot {
                sessions_dir: sessions_dir.clone(),
                id: session_id.clone(),
                scope_ref: None,
                max_depth: None,
                max_nodes: Some(200),
            },
            &registry,
        )
    };

    let open = step(
        "browser.open",
        json!({
            "url": page_server.url("/second-layer"),
            "headless": true,
            "width": 800,
            "height": 600
        }),
    );
    assert_eq!(open.payload["ok"], true, "{}", open.payload);

    let snap = snapshot();
    assert_eq!(snap.payload["ok"], true, "{}", snap.payload);
    let tree = &snap.payload["snapshot"]["tree"];

    fn find_by_hint<'a>(node: &'a Value, hint: &str, out: &mut Vec<&'a Value>) {
        if let Some(items) = node.as_array() {
            for item in items {
                find_by_hint(item, hint, out);
            }
            return;
        }
        if node.get("hint").and_then(Value::as_str) == Some(hint) {
            out.push(node);
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                find_by_hint(child, hint, out);
            }
        }
    }

    fn find_by_role<'a>(node: &'a Value, role: &str, name: Option<&str>, out: &mut Vec<&'a Value>) {
        if let Some(items) = node.as_array() {
            for item in items {
                find_by_role(item, role, name, out);
            }
            return;
        }
        let role_ok = node.get("role").and_then(Value::as_str) == Some(role);
        let name_ok = name.is_none_or(|n| node.get("name").and_then(Value::as_str) == Some(n));
        if role_ok && name_ok {
            out.push(node);
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                find_by_role(child, role, name, out);
            }
        }
    }

    // --- Fix 1: Unnamed icon controls expose static DOM `hint` without touching `name` or editable inputs ---
    let mut like_nodes = Vec::new();
    find_by_hint(tree, "like", &mut like_nodes);
    assert_eq!(
        like_nodes.len(),
        1,
        "expected unnamed `.like` icon span to expose hint='like': {tree}"
    );
    assert!(
        like_nodes[0].get("name").is_none(),
        "hint must not overwrite AX name: {}",
        like_nodes[0]
    );
    let like_ref = like_nodes[0]["ref"].as_str().expect("like ref").to_string();

    let mut send_nodes = Vec::new();
    find_by_hint(tree, "send-reply", &mut send_nodes);
    assert_eq!(
        send_nodes.len(),
        1,
        "expected `#send-reply` icon span to expose hint='send-reply': {tree}"
    );

    let mut close_nodes = Vec::new();
    find_by_hint(tree, "close-modal", &mut close_nodes);
    assert_eq!(
        close_nodes.len(),
        1,
        "expected unnamed `.close-modal` icon button to expose hint='close-modal': {tree}"
    );

    // Negative controls: named button and editable text/password inputs must not get `hint`.
    let mut save_btns = Vec::new();
    find_by_role(tree, "button", Some("Save"), &mut save_btns);
    assert_eq!(save_btns.len(), 1);
    assert!(
        save_btns[0].get("hint").is_none(),
        "already-named button must not get redundant hint: {}",
        save_btns[0]
    );
    let mut textboxes = Vec::new();
    find_by_role(tree, "textbox", None, &mut textboxes);
    for tb in &textboxes {
        assert!(
            tb.get("hint").is_none(),
            "editable textbox/password must never emit DOM hint: {tb}"
        );
    }
    assert!(
        !tree.to_string().contains("s3cr3t"),
        "password value must never leak into snapshot"
    );

    // Clicking `.like` toggles `.active` and updates the hint on the next snapshot.
    let click_like = step("browser.click", json!({ "ref": like_ref }));
    assert_eq!(click_like.payload["ok"], true, "{}", click_like.payload);
    let snap2 = snapshot();
    let tree2 = &snap2.payload["snapshot"]["tree"];
    let mut like_active = Vec::new();
    find_by_hint(tree2, "like active", &mut like_active);
    assert_eq!(
        like_active.len(),
        1,
        "toggled `.like.active` icon should reflect active state in hint: {tree2}"
    );

    // --- Fix 2: `browser.type` populates `<input type="date">` / `<input type="time">` & spinbuttons ---
    let mut date_nodes = Vec::new();
    find_by_role(tree2, "Date", None, &mut date_nodes);
    let date_ref = date_nodes
        .first()
        .and_then(|n| n.get("ref"))
        .and_then(Value::as_str)
        .expect("Date ref")
        .to_string();
    let mut date_spins = Vec::new();
    find_by_role(date_nodes[0], "spinbutton", None, &mut date_spins);
    let date_spin_ref = date_spins[1]["ref"]
        .as_str()
        .expect("date spinbutton ref")
        .to_string();

    let mut time_nodes = Vec::new();
    find_by_role(tree2, "InputTime", None, &mut time_nodes);
    let time_ref = time_nodes
        .first()
        .and_then(|n| n.get("ref"))
        .and_then(Value::as_str)
        .expect("InputTime ref")
        .to_string();

    let read_probe = || -> Value {
        let click_p = step("browser.click", json!({ "css": "#probe-btn" }));
        assert_eq!(click_p.payload["ok"], true, "{}", click_p.payload);
        let read_p = step("browser.read", json!({ "css": "#probe-out" }));
        assert_eq!(read_p.payload["ok"], true, "{}", read_p.payload);
        serde_json::from_str(
            read_p.payload["step"]["result"]["text"]
                .as_str()
                .expect("probe text"),
        )
        .expect("probe json")
    };

    // Type MM/DD/YYYY directly onto <input type="date"> ref.
    let type_date = step(
        "browser.type",
        json!({ "ref": date_ref, "text": "01/26/2010" }),
    );
    assert_eq!(type_date.payload["ok"], true, "{}", type_date.payload);
    let p1 = read_probe();
    assert_eq!(
        p1["dt"], "2010-01-26",
        "date value must be set in DOM: {p1}"
    );
    assert_eq!(
        p1["dtEv"], 11,
        "date typing must fire both input (1) and change (10): {p1}"
    );

    // Type 12-hour time directly onto <input type="time"> ref.
    let type_time = step(
        "browser.type",
        json!({ "ref": time_ref, "text": "1:28 PM" }),
    );
    assert_eq!(type_time.payload["ok"], true, "{}", type_time.payload);
    let p2 = read_probe();
    assert_eq!(
        p2["tm"], "13:28",
        "12-hour PM time must normalize to 24h HH:MM: {p2}"
    );
    assert_eq!(
        p2["tmEv"], 11,
        "time typing must fire both input (1) and change (10): {p2}"
    );

    // Type 12:05 AM edge case.
    let type_midnight = step(
        "browser.type",
        json!({ "ref": time_ref, "text": "12:05 AM" }),
    );
    assert_eq!(
        type_midnight.payload["ok"], true,
        "{}",
        type_midnight.payload
    );
    assert_eq!(read_probe()["tm"], "00:05");

    // Type full date string onto a UA shadow spinbutton inside <input type="date"> -> updates host date.
    let type_spin_full = step(
        "browser.type",
        json!({ "ref": date_spin_ref, "text": "03/14/2018" }),
    );
    assert_eq!(
        type_spin_full.payload["ok"], true,
        "{}",
        type_spin_full.payload
    );
    assert_eq!(read_probe()["dt"], "2018-03-14");

    // Type single 2-digit segment onto the 2nd spinbutton -> updates that segment via key events.
    let type_spin_seg = step(
        "browser.type",
        json!({ "ref": date_spin_ref, "text": "06" }),
    );
    assert_eq!(
        type_spin_seg.payload["ok"], true,
        "{}",
        type_spin_seg.payload
    );
    let after_seg = read_probe()["dt"].as_str().unwrap_or("").to_string();
    assert!(
        after_seg == "2018-06-14" || after_seg == "2018-03-06",
        "single-segment spinbutton typing must update the focused date field (got `{after_seg}`)"
    );

    // Negative control: invalid date string must fail cleanly instead of silently succeeding.
    let bad_date = step(
        "browser.type",
        json!({ "ref": date_ref, "text": "not-a-date" }),
    );
    assert_eq!(
        bad_date.payload["ok"], false,
        "invalid date string must fail: {}",
        bad_date.payload
    );

    // Rework regression (F1): `datetime-local` with `:00` seconds normalizes to Chromium's
    // canonical `YYYY-MM-DDTHH:MM` and fires both input and change events.
    let type_dtl_zero_sec = step(
        "browser.type",
        json!({ "css": "#dtl", "text": "2025-07-04T09:05:00" }),
    );
    assert_eq!(
        type_dtl_zero_sec.payload["ok"], true,
        "{}",
        type_dtl_zero_sec.payload
    );
    let p_dtl = read_probe();
    assert_eq!(
        p_dtl["dtl"], "2025-07-04T09:05",
        "datetime-local :00 must match Chromium canonical value: {p_dtl}"
    );
    assert_eq!(
        p_dtl["dtlEv"], 11,
        "datetime-local typing must fire both input (1) and change (10): {p_dtl}"
    );

    // Non-zero seconds on `datetime-local` are preserved.
    let type_dtl_sec = step(
        "browser.type",
        json!({ "css": "#dtl", "text": "2025-07-04T09:05:30" }),
    );
    assert_eq!(type_dtl_sec.payload["ok"], true, "{}", type_dtl_sec.payload);
    assert_eq!(read_probe()["dtl"], "2025-07-04T09:05:30");

    // Rework regression (F1): browser-rejected temporal write (e.g. nonexistent 2025-W53)
    // must fail AND restore the prior DOM value instead of clobbering it to "".
    let bad_week = step("browser.type", json!({ "css": "#wk", "text": "2025-W53" }));
    assert_eq!(
        bad_week.payload["ok"], false,
        "browser-rejected ISO week must fail: {}",
        bad_week.payload
    );
    assert_eq!(
        read_probe()["wk"],
        "2025-W10",
        "rejected temporal write must restore prior value"
    );

    // Rework regression (F2): `readonly` temporal input must reject writes without
    // mutating the value or dispatching synthetic input/change events.
    let type_ro = step(
        "browser.type",
        json!({ "css": "#dt-ro", "text": "2020-05-05" }),
    );
    assert_eq!(
        type_ro.payload["ok"], false,
        "readonly date input must reject browser.type: {}",
        type_ro.payload
    );
    let ro_msg = type_ro.payload["step"]["error"]["message"]
        .as_str()
        .unwrap_or("");
    assert!(
        ro_msg.contains("read-only"),
        "readonly temporal error should explain read-only state: {ro_msg}"
    );
    let p_ro = read_probe();
    assert_eq!(
        p_ro["dtRo"], "2000-01-01",
        "readonly value must not mutate: {p_ro}"
    );
    assert_eq!(
        p_ro["dtRoEv"], 0,
        "readonly rejection must not fire events: {p_ro}"
    );

    // Negative control: normal text input keeps existing Input.insertText behavior.
    let type_plain = step("browser.type", json!({ "css": "#plain", "text": " world" }));
    assert_eq!(type_plain.payload["ok"], true, "{}", type_plain.payload);
    let plain_val = read_probe()["plain"].as_str().unwrap_or("").to_string();
    assert!(
        plain_val.contains("hello") && plain_val.contains("world"),
        "normal text input must keep Input.insertText insertion without replacing existing text: {plain_val}"
    );

    // --- Fix 3: `browser.click` with select-only fields guides caller to `browser.select` ---
    let mut sel_nodes = Vec::new();
    find_by_role(tree2, "combobox", Some("Choice"), &mut sel_nodes);
    let sel_ref = sel_nodes[0]["ref"]
        .as_str()
        .expect("select ref")
        .to_string();

    let bad_click_ref = step("browser.click", json!({ "ref": sel_ref, "value": "Beta" }));
    assert_eq!(bad_click_ref.payload["ok"], false);
    let bad_ref_msg = bad_click_ref.payload["step"]["error"]["message"]
        .as_str()
        .unwrap_or("");
    assert!(
        bad_ref_msg.contains("browser.select"),
        "browser.click with `value` must recommend browser.select: {bad_ref_msg}"
    );

    let bad_click_css = step("browser.click", json!({ "css": "#sel", "label": "Beta" }));
    assert_eq!(bad_click_css.payload["ok"], false);
    let bad_css_msg = bad_click_css.payload["step"]["error"]["message"]
        .as_str()
        .unwrap_or("");
    assert!(
        bad_css_msg.contains("browser.select"),
        "browser.click with `label` must recommend browser.select: {bad_css_msg}"
    );

    // Negative control: plain browser.click on <select> without select-only fields still succeeds.
    let plain_click_sel = step("browser.click", json!({ "ref": sel_ref }));
    assert_eq!(
        plain_click_sel.payload["ok"], true,
        "{}",
        plain_click_sel.payload
    );

    let _ = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: session_id,
        },
        &registry,
    );
}

#[test]
fn browser_read_reads_dynamic_textarea_and_text_input_values_without_exposing_passwords() {
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let html = r#"<!doctype html><html><head><title>Read Dynamic Inputs</title></head><body>
  <textarea id="ta-dyn" aria-label="Copy Source"></textarea>
  <input id="in-dyn" type="text" aria-label="Text Field" />
  <input id="dt-dyn" type="date" aria-label="Event Date" value="2025-07-04" />
  <input id="pw-dyn" type="password" aria-label="Secret Password" value="s3cr3t-pw" />
  <input id="sub-dyn" type="submit" value="Go" />
  <div id="plain-div">  static body text  </div>
  <script>
    document.getElementById('ta-dyn').value = '  dynamic textarea copy  ';
    document.getElementById('in-dyn').value = '  dynamic text value  ';
    document.getElementById('pw-dyn').value = 's3cr3t-pw-live';
  </script>
</body></html>"#;

    let page_server = PageServer::start(BTreeMap::from([(
        "/read-inputs".to_string(),
        html.to_string(),
    )]));
    let dir = TempDir::new("browser-read-dynamic-inputs");
    let sessions_dir = dir.path().join("sessions");

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    let start = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    let session_id = start.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let step = |action: &str, with_val: Value| {
        session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: session_id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: action.to_string(),
                    with_raw: Some(with_val.to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        )
    };

    let open = step(
        "browser.open",
        json!({
            "url": page_server.url("/read-inputs"),
            "headless": true,
            "width": 800,
            "height": 600
        }),
    );
    assert_eq!(open.payload["ok"], true, "{}", open.payload);

    let snap = session::handle(
        SessionRequest::Snapshot {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            scope_ref: None,
            max_depth: None,
            max_nodes: Some(100),
        },
        &registry,
    );
    assert_eq!(snap.payload["ok"], true, "{}", snap.payload);
    let tree = snap.payload["snapshot"]["tree"]
        .as_array()
        .expect("tree array");
    let ta_ref = find_ref_by_role_and_name(tree, "textbox", "Copy Source")
        .expect("textarea ref in snapshot");

    let read_ta_ref = step("browser.read", json!({ "ref": ta_ref }));
    assert_eq!(read_ta_ref.payload["ok"], true, "{}", read_ta_ref.payload);
    assert_eq!(
        read_ta_ref.payload["step"]["result"]["text"], "dynamic textarea copy",
        "browser.read by ref must return JS-populated textarea.value: {}",
        read_ta_ref.payload
    );

    let read_ta_css = step("browser.read", json!({ "css": "#ta-dyn" }));
    assert_eq!(read_ta_css.payload["ok"], true, "{}", read_ta_css.payload);
    assert_eq!(
        read_ta_css.payload["step"]["result"]["text"],
        "dynamic textarea copy"
    );

    let read_in = step("browser.read", json!({ "css": "#in-dyn" }));
    assert_eq!(read_in.payload["ok"], true, "{}", read_in.payload);
    assert_eq!(
        read_in.payload["step"]["result"]["text"],
        "dynamic text value"
    );

    let read_dt = step("browser.read", json!({ "css": "#dt-dyn" }));
    assert_eq!(read_dt.payload["ok"], true, "{}", read_dt.payload);
    assert_eq!(read_dt.payload["step"]["result"]["text"], "2025-07-04");

    // Negative controls: password input must fail closed to "", submit button stays "",
    // and non-input elements keep trimmed textContent.
    let read_pw = step("browser.read", json!({ "css": "#pw-dyn" }));
    assert_eq!(read_pw.payload["ok"], true, "{}", read_pw.payload);
    assert_eq!(
        read_pw.payload["step"]["result"]["text"], "",
        "password input must never expose .value via browser.read: {}",
        read_pw.payload
    );
    assert!(!read_pw.payload.to_string().contains("s3cr3t"));

    let read_sub = step("browser.read", json!({ "css": "#sub-dyn" }));
    assert_eq!(read_sub.payload["ok"], true, "{}", read_sub.payload);
    assert_eq!(read_sub.payload["step"]["result"]["text"], "");

    let read_div = step("browser.read", json!({ "css": "#plain-div" }));
    assert_eq!(read_div.payload["ok"], true, "{}", read_div.payload);
    assert_eq!(
        read_div.payload["step"]["result"]["text"],
        "static body text"
    );

    let _ = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: session_id,
        },
        &registry,
    );
}

#[test]
fn browser_type_dispatches_key_events_on_non_editable_terminal_and_skips_generic_wrapper_hints() {
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let svg_icon = "data:image/svg+xml;utf8,<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'><rect width='16' height='16' fill='black'/></svg>";
    let html = format!(
        r#"<!doctype html><html><head><title>Terminal & Wrapper Fixture</title><style>
  .like {{ display: inline-block; width: 16px; height: 16px; cursor: pointer; content: url("{svg_icon}"); }}
  #term {{ width: 320px; height: 60px; border: 1px solid #333; padding: 6px; }}
</style></head><body>
  <div id="term" tabindex="0" aria-label="Mock Terminal">prompt$ </div>
  <div id="term-buf"></div>
  <div id="term-entered"></div>
  <input id="norm" type="text" value="hi" />
  <div id="ce" contenteditable="true">hi</div>
  <span class="like"></span>
  <div id="submitRow"><button id="real-submit" type="button">Submit</button></div>
  <script>
    var buf = '';
    var term = document.getElementById('term');
    term.addEventListener('keydown', function (e) {{
      if (e.key === 'Enter') {{
        document.getElementById('term-entered').textContent = buf;
      }} else if (e.key && e.key.length === 1) {{
        buf += e.key;
        document.getElementById('term-buf').textContent = buf;
      }}
    }});
  </script>
</body></html>"#
    );

    let page_server = PageServer::start(BTreeMap::from([("/term-fixture".to_string(), html)]));
    let dir = TempDir::new("browser-terminal-and-generic-hints");
    let sessions_dir = dir.path().join("sessions");

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    let start = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    let session_id = start.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let step = |action: &str, with_val: Value| {
        session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: session_id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: action.to_string(),
                    with_raw: Some(with_val.to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        )
    };

    let open = step(
        "browser.open",
        json!({
            "url": page_server.url("/term-fixture"),
            "headless": true,
            "width": 800,
            "height": 600
        }),
    );
    assert_eq!(open.payload["ok"], true, "{}", open.payload);

    // 1. Typing onto a non-editable key-driven terminal <div> dispatches key events (incl. space, punctuation, Enter).
    let type_term = step(
        "browser.type",
        json!({ "css": "#term", "text": "rm foo-bar_1\n" }),
    );
    assert_eq!(type_term.payload["ok"], true, "{}", type_term.payload);
    let entered = step("browser.read", json!({ "css": "#term-entered" }));
    assert_eq!(entered.payload["ok"], true, "{}", entered.payload);
    assert_eq!(
        entered.payload["step"]["result"]["text"], "rm foo-bar_1",
        "non-editable terminal div must receive full key events via browser.type: {}",
        entered.payload
    );

    // 2. Negative controls: native <input> and contenteditable keep Input.insertText cleanly.
    let type_norm = step("browser.type", json!({ "css": "#norm", "text": " there" }));
    assert_eq!(type_norm.payload["ok"], true, "{}", type_norm.payload);
    let read_norm = step("browser.read", json!({ "css": "#norm" }));
    let norm_val = read_norm.payload["step"]["result"]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        norm_val.contains("hi") && norm_val.contains("there"),
        "native input must preserve Input.insertText: {norm_val}"
    );

    let type_ce = step("browser.type", json!({ "css": "#ce", "text": " ok" }));
    assert_eq!(type_ce.payload["ok"], true, "{}", type_ce.payload);
    let read_ce = step("browser.read", json!({ "css": "#ce" }));
    let ce_val = read_ce.payload["step"]["result"]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        ce_val.contains("hi") && ce_val.contains("ok"),
        "contenteditable div must preserve Input.insertText: {ce_val}"
    );

    // 3. Snapshot must NOT attach `hint: "submitRow"` to non-leaf generic wrapper <div id="submitRow">,
    //    while leaf `.like` icon still receives `hint: "like"`.
    let snap = session::handle(
        SessionRequest::Snapshot {
            sessions_dir: sessions_dir.clone(),
            id: session_id.clone(),
            scope_ref: None,
            max_depth: None,
            max_nodes: Some(150),
        },
        &registry,
    );
    assert_eq!(snap.payload["ok"], true, "{}", snap.payload);
    let tree_str = snap.payload["snapshot"]["tree"].to_string();
    assert!(
        !tree_str.contains("\"submitRow\""),
        "non-leaf generic wrapper #submitRow must not receive competing DOM hint: {tree_str}"
    );
    assert!(
        tree_str.contains("\"hint\":\"like\""),
        "leaf unnamed icon `.like` must keep static DOM hint: {tree_str}"
    );

    let _ = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: session_id,
        },
        &registry,
    );
}

#[test]
fn multi_context_incognito_isolation_switching_close_context_and_session_reattach() {
    use do_anything::core::case;
    use do_anything::core::events::EventBus;
    use do_anything::core::filter::Filters;
    use do_anything::core::registry::Registry;
    use do_anything::core::runner;
    use do_anything::core::secrets::Secrets;
    use do_anything::drivers;
    use do_anything::session::export::ExportOptions;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let reg_html = r#"<!doctype html><html><head><title>Reg Window</title></head><body>
  <h1 id="heading">Register</h1>
  <button id="set-reg" type="button">Set Reg State</button>
  <div id="state">empty</div>
  <script>
    function refresh() {
      document.getElementById('state').textContent =
        'ls=' + (localStorage.getItem('who') || 'none') + '|ck=' + (document.cookie || 'none');
    }
    document.getElementById('set-reg').addEventListener('click', function () {
      localStorage.setItem('who', 'reg-secret');
      document.cookie = 'role=reg_user; path=/';
      refresh();
    });
    refresh();
  </script>
</body></html>"#
        .to_string();

    let plat_html = r#"<!doctype html><html><head><title>Platform A</title></head><body>
  <button id="set-plat" type="button">Generate Auth</button>
  <div id="plat-state">empty</div>
  <div id="auth-code">pending</div>
  <script>
    function refresh() {
      document.getElementById('plat-state').textContent =
        'ls=' + (localStorage.getItem('who') || 'none') + '|ck=' + (document.cookie || 'none');
    }
    document.getElementById('set-plat').addEventListener('click', function () {
      localStorage.setItem('who', 'platform-a');
      document.cookie = 'role=admin_a; path=/';
      document.getElementById('auth-code').textContent = 'AUTH-XYZ-99';
      refresh();
    });
    refresh();
  </script>
</body></html>"#
        .to_string();

    let verify_html = r#"<!doctype html><html><head><title>Verify Reg</title></head><body>
  <div id="verify-out">loading</div>
  <script>
    var q = new URLSearchParams(location.search).get('code') || 'none';
    document.getElementById('verify-out').textContent =
      'code=' + q + '|ls=' + (localStorage.getItem('who') || 'none') + '|ck=' + (document.cookie || 'none');
  </script>
</body></html>"#
        .to_string();

    let page_server = PageServer::start(BTreeMap::from([
        ("/reg".to_string(), reg_html),
        ("/platform".to_string(), plat_html),
        ("/verify".to_string(), verify_html),
    ]));

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register drivers");
    drivers::register_observers(&mut registry).expect("register observers");

    // Part A: Full deterministic YAML case exercising `incognito: true` context isolation,
    // `browser.switch_context`, `save:` handoff across contexts, `browser.network` context filter,
    // and early `browser.close_context` fallback.
    let yaml_case = format!(
        r##"name: Multi-context incognito and switch
observe:
  plat_net:
    browser.network:
      context: platform_a
steps:
  - browser.open:
      context: reg
      incognito: true
      url: "{reg_url}"
      headless: true
  - browser.click:
      css: "#set-reg"
  - browser.read:
      css: "#state"
    expect:
      - path: $.text
        contains: "ls=reg-secret"
      - path: $.text
        contains: "role=reg_user"
  - browser.open:
      context: platform_a
      url: "{plat_url}"
      headless: true
  - browser.read:
      css: "#plat-state"
    expect:
      - path: $.text
        equals: "ls=none|ck=none"
  - browser.click:
      css: "#set-plat"
  - browser.read:
      css: "#auth-code"
    save:
      auth_code: $.text
    expect:
      - path: $.text
        equals: "AUTH-XYZ-99"
  - browser.switch_context:
      context: reg
    expect:
      - path: $.context
        equals: "reg"
      - path: $.title
        equals: "Reg Window"
  - browser.open:
      context: reg
      url: "{verify_url}?code=${{auth_code}}"
      headless: true
  - browser.read:
      css: "#verify-out"
    expect:
      - path: $.text
        contains: "code=AUTH-XYZ-99"
      - path: $.text
        contains: "ls=reg-secret"
      - path: $.text
        contains: "role=reg_user"
  - browser.close_context:
      context: reg
    expect:
      - path: $.closed
        equals: "reg"
      - path: $.active_context
        equals: "platform_a"
  - browser.read:
      css: "#plat-state"
    expect:
      - path: $.text
        contains: "ls=platform-a"
      - path: $.text
        contains: "role=admin_a"
"##,
        reg_url = page_server.url("/reg"),
        plat_url = page_server.url("/platform"),
        verify_url = page_server.url("/verify"),
    );

    let dir = TempDir::new("browser-multi-context-e2e");
    let case_path = dir.write("multi_context.yaml", &yaml_case);
    let parsed_case = case::load_file(&case_path).expect("load multi-context case");
    let mut secrets = Secrets::new();
    let preflight_errors =
        runner::preflight(std::slice::from_ref(&parsed_case), &registry, &mut secrets);
    assert!(
        preflight_errors.is_empty(),
        "preflight errors: {preflight_errors:?}"
    );
    let run_outcome = runner::run(
        &[parsed_case],
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut secrets,
        1,
    );
    assert!(
        run_outcome.is_ok(),
        "multi-context case must pass: {run_outcome:?}"
    );

    // Part B: `da session` multi-context detach/reattach across independent calls + `export` + `stop`.
    let sessions_dir = dir.path().join("sessions");
    let started = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    assert_eq!(started.payload["ok"], true, "{}", started.payload);
    let sid = started.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let step = |action: &str, with_val: Value| {
        session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: sid.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: action.to_string(),
                    with_raw: Some(with_val.to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        )
    };

    let open_reg = step(
        "browser.open",
        json!({ "context": "reg", "incognito": true, "url": page_server.url("/reg"), "headless": true }),
    );
    assert_eq!(open_reg.payload["ok"], true, "{}", open_reg.payload);
    let click_reg = step("browser.click", json!({ "css": "#set-reg" }));
    assert_eq!(click_reg.payload["ok"], true, "{}", click_reg.payload);

    let open_plat = step(
        "browser.open",
        json!({ "context": "platform_a", "url": page_server.url("/platform"), "headless": true }),
    );
    assert_eq!(open_plat.payload["ok"], true, "{}", open_plat.payload);

    // Persisted handle in state.json must use `browser-pool/v1` with both contexts.
    let state_text =
        fs::read_to_string(sessions_dir.join(&sid).join("state.json")).expect("read state.json");
    assert!(
        state_text.contains("browser-pool/v1")
            && state_text.contains("\"reg\"")
            && state_text.contains("\"platform_a\""),
        "state.json must persist multi-context pool handle: {state_text}"
    );

    // Reattach in a fresh session::handle call, switch back to `reg`, and read isolated state.
    let sw = step("browser.switch_context", json!({ "context": "reg" }));
    assert_eq!(sw.payload["ok"], true, "{}", sw.payload);
    assert_eq!(sw.payload["step"]["result"]["context"], "reg");

    let read_reg = step("browser.read", json!({ "css": "#state" }));
    assert_eq!(read_reg.payload["ok"], true, "{}", read_reg.payload);
    assert!(
        read_reg.payload["step"]["result"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("ls=reg-secret"),
        "reattached reg context must keep isolated localStorage: {}",
        read_reg.payload
    );

    let exported = session::handle(
        SessionRequest::Export {
            sessions_dir: sessions_dir.clone(),
            id: sid.clone(),
            options: ExportOptions {
                case_name: Some("Exported multi-context".to_string()),
                include_reads: true,
            },
            out_path: None,
        },
        &registry,
    );
    assert_eq!(exported.payload["ok"], true, "{}", exported.payload);
    let yaml = exported.raw_yaml.expect("exported yaml");
    assert!(yaml.contains("context: reg"), "{yaml}");
    assert!(yaml.contains("incognito: true"), "{yaml}");
    assert!(yaml.contains("context: platform_a"), "{yaml}");
    assert!(yaml.contains("browser.switch_context"), "{yaml}");

    let stopped = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: sid,
        },
        &registry,
    );
    assert_eq!(stopped.payload["ok"], true, "{}", stopped.payload);
}

#[test]
fn incognito_context_grants_permissions_and_clipboard_across_reattach() {
    use do_anything::core::case;
    use do_anything::core::events::EventBus;
    use do_anything::core::filter::Filters;
    use do_anything::core::registry::Registry;
    use do_anything::core::runner;
    use do_anything::core::secrets::Secrets;
    use do_anything::drivers;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register all drivers");

    let perm_html = r##"<!doctype html>
<html>
<head><title>Incognito Permissions</title></head>
<body>
  <div id="geo-state">pending</div>
  <button id="check-geo" onclick="navigator.permissions.query({name:'geolocation'}).then(p => { const el = document.getElementById('geo-state'); el.textContent = 'geo=' + p.state; el.setAttribute('data-rechecked', '1'); });">Check</button>
  <script>
    navigator.permissions.query({name:'geolocation'}).then(p => {
      const el = document.getElementById('geo-state');
      el.textContent = 'geo=' + p.state;
      el.setAttribute('data-ready', '1');
    });
  </script>
</body>
</html>"##;
    let other_html = r##"<!doctype html>
<html>
<head><title>Other Context</title></head>
<body><div id="other">ready</div></body>
</html>"##;

    let page_server = PageServer::start(BTreeMap::from([
        ("/perm".to_string(), perm_html.to_string()),
        ("/other".to_string(), other_html.to_string()),
    ]));

    // Part A: `da run` with `incognito: true`, `permissions: ["geolocation"]`, and clipboard round-trip.
    let yaml_case = format!(
        r##"name: Incognito permissions and clipboard
steps:
  - browser.open:
      context: reg
      incognito: true
      url: "{perm_url}"
      headless: true
      permissions:
        - geolocation
  - browser.wait:
      css: "#geo-state[data-ready='1']"
  - browser.read:
      css: "#geo-state"
    expect:
      - path: $.text
        equals: "geo=granted"
  - browser.set_clipboard:
      text: "INCOG-CLIP-42"
  - browser.read_clipboard: {{}}
    expect:
      - path: $.text
        equals: "INCOG-CLIP-42"
"##,
        perm_url = page_server.url("/perm"),
    );

    let dir = TempDir::new("browser-incognito-perms-clipboard");
    let case_path = dir.write("incog_perms.yaml", &yaml_case);
    let parsed_case = case::load_file(&case_path).expect("load incognito perms case");
    let mut secrets = Secrets::new();
    let preflight_errors =
        runner::preflight(std::slice::from_ref(&parsed_case), &registry, &mut secrets);
    assert!(
        preflight_errors.is_empty(),
        "preflight errors: {preflight_errors:?}"
    );
    let run_outcome = runner::run(
        &[parsed_case],
        &registry,
        &EventBus::new(),
        None,
        &Filters::default(),
        &mut secrets,
        1,
    );
    assert!(
        run_outcome.is_ok(),
        "incognito permissions + clipboard case must pass: {run_outcome:?}"
    );

    // Part B: `da session` multi-context detach/reattach preserves incognito clipboard & geolocation
    // permissions AND refreshes live preview on `browser.close_context`.
    let sessions_dir = dir.path().join("sessions");
    let started = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: true,
        },
        &registry,
    );
    assert_eq!(started.payload["ok"], true, "{}", started.payload);
    let sid = started.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let step = |action: &str, with_val: Value| {
        session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: sid.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: action.to_string(),
                    with_raw: Some(with_val.to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        )
    };

    let open_reg = step(
        "browser.open",
        json!({
            "context": "reg",
            "incognito": true,
            "url": page_server.url("/perm"),
            "headless": true,
            "permissions": ["geolocation"]
        }),
    );
    assert_eq!(open_reg.payload["ok"], true, "{}", open_reg.payload);

    let set_clip = step(
        "browser.set_clipboard",
        json!({ "text": "REATTACH-CLIP-99" }),
    );
    assert_eq!(set_clip.payload["ok"], true, "{}", set_clip.payload);

    let open_other = step(
        "browser.open",
        json!({
            "context": "platform_a",
            "url": page_server.url("/other"),
            "headless": true
        }),
    );
    assert_eq!(open_other.payload["ok"], true, "{}", open_other.payload);

    // Reattach in a fresh `session::handle` call and switch back to incognito `reg`.
    let sw = step("browser.switch_context", json!({ "context": "reg" }));
    assert_eq!(sw.payload["ok"], true, "{}", sw.payload);

    let read_clip = step("browser.read_clipboard", json!({}));
    assert_eq!(read_clip.payload["ok"], true, "{}", read_clip.payload);
    assert_eq!(
        read_clip.payload["step"]["result"]["text"],
        json!("REATTACH-CLIP-99")
    );

    let recheck = step("browser.click", json!({ "css": "#check-geo" }));
    assert_eq!(recheck.payload["ok"], true, "{}", recheck.payload);
    let wait_recheck = step(
        "browser.wait",
        json!({ "css": "#geo-state[data-rechecked='1']" }),
    );
    assert_eq!(wait_recheck.payload["ok"], true, "{}", wait_recheck.payload);
    let read_geo = step("browser.read", json!({ "css": "#geo-state" }));
    assert_eq!(read_geo.payload["ok"], true, "{}", read_geo.payload);
    assert_eq!(
        read_geo.payload["step"]["result"]["text"],
        json!("geo=granted")
    );

    // Closing active `reg` falls back to `platform_a` and updates preview cleanly.
    let close_reg = step("browser.close_context", json!({ "context": "reg" }));
    assert_eq!(close_reg.payload["ok"], true, "{}", close_reg.payload);
    assert_eq!(
        close_reg.payload["step"]["result"]["active_context"],
        json!("platform_a")
    );
    assert!(
        close_reg.payload.get("preview_error").is_none(),
        "preview update on close_context must not error: {}",
        close_reg.payload
    );
    assert!(
        close_reg.payload.get("preview_path").is_some(),
        "preview must refresh to fallback context on close_context: {}",
        close_reg.payload
    );
    let preview_meta: Value = serde_json::from_str(
        &fs::read_to_string(sessions_dir.join(&sid).join("preview.json"))
            .expect("read preview.json"),
    )
    .expect("parse preview.json");
    assert_eq!(preview_meta["action"], json!("browser.close_context"));
    assert_eq!(preview_meta["title"], json!("Other Context"));

    // Closing the final remaining context must also succeed cleanly with no preview error.
    let close_last = step("browser.close_context", json!({ "context": "platform_a" }));
    assert_eq!(close_last.payload["ok"], true, "{}", close_last.payload);
    assert!(
        close_last.payload.get("preview_error").is_none(),
        "closing final context must not error preview: {}",
        close_last.payload
    );

    let stopped = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: sid,
        },
        &registry,
    );
    assert_eq!(stopped.payload["ok"], true, "{}", stopped.payload);
}

#[test]
fn snapshot_exposes_multi_tab_summary_after_target_blank_click_and_switch_tab() {
    use do_anything::core::registry::Registry;
    use do_anything::drivers;
    use do_anything::session::{self, SessionRequest, StepInput};

    let Some(_guard) = chrome_guard() else {
        return;
    };
    let dir = TempDir::new("browser-session-multi-tab-snapshot");
    let queue_html = "<!doctype html><html><head><title>Approval Queue</title></head><body>\
        <a id=\"open-ticket\" href=\"/ticket/409\" target=\"_blank\">Open Ticket</a>\
        </body></html>";
    let ticket_html = "<!doctype html><html><head><title>Ticket 409</title></head><body>\
        <p id=\"code\">APR-7319-OK</p></body></html>";
    let page_server = PageServer::start(BTreeMap::from([
        ("/queue".to_string(), queue_html.to_string()),
        ("/ticket/409".to_string(), ticket_html.to_string()),
    ]));

    let mut registry = Registry::new();
    drivers::register(&mut registry).expect("register all drivers");
    let sessions_dir = dir.path().join("sessions");
    let started = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    assert_eq!(started.payload["ok"], true, "{}", started.payload);
    let sid = started.payload["session_id"].as_str().unwrap().to_string();

    let step = |action: &str, args: Value| {
        session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: sid.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Text(json!({ "use": action, "with": args }).to_string()),
            },
            &registry,
        )
    };

    // 1. Single-tab snapshot reports `tab_count: 1` and keeps `tabs` omitted.
    let open = step("browser.open", json!({ "url": page_server.url("/queue") }));
    assert_eq!(open.payload["ok"], true, "{}", open.payload);
    assert_eq!(open.payload["snapshot"]["tab_count"], json!(1));
    assert!(
        open.payload["snapshot"].get("tabs").is_none(),
        "single-tab snapshot must omit `tabs`: {}",
        open.payload["snapshot"]
    );

    // 2. Clicking `<a target="_blank">` opens tab 1; switching to it and back
    //    must expose both tabs with exact creation-order indices and active flags.
    let click = step("browser.click", json!({ "css": "#open-ticket" }));
    assert_eq!(click.payload["ok"], true, "{}", click.payload);

    let to_ticket = step("browser.switch_tab", json!({ "index": 1 }));
    assert_eq!(to_ticket.payload["ok"], true, "{}", to_ticket.payload);
    let ticket_snap = &to_ticket.payload["snapshot"];
    assert_eq!(ticket_snap["tab_count"], json!(2), "{ticket_snap}");
    let ticket_tabs = ticket_snap["tabs"].as_array().expect("tabs array on tab 1");
    assert_eq!(ticket_tabs.len(), 2, "{ticket_snap}");
    assert_eq!(ticket_tabs[0]["index"], json!(0));
    assert_eq!(ticket_tabs[0]["active"], json!(false));
    assert_eq!(ticket_tabs[0]["title"], json!("Approval Queue"));
    assert_eq!(ticket_tabs[1]["index"], json!(1));
    assert_eq!(ticket_tabs[1]["active"], json!(true));
    assert_eq!(ticket_tabs[1]["title"], json!("Ticket 409"));
    assert!(
        ticket_tabs[1]["url"]
            .as_str()
            .unwrap_or("")
            .contains("/ticket/409")
    );

    let back_to_queue = step("browser.switch_tab", json!({ "index": 0 }));
    assert_eq!(
        back_to_queue.payload["ok"], true,
        "{}",
        back_to_queue.payload
    );
    let queue_snap = &back_to_queue.payload["snapshot"];
    assert_eq!(queue_snap["tab_count"], json!(2), "{queue_snap}");
    let queue_tabs = queue_snap["tabs"].as_array().expect("tabs array on tab 0");
    assert_eq!(queue_tabs[0]["active"], json!(true));
    assert_eq!(queue_tabs[1]["active"], json!(false));
    assert_eq!(queue_tabs[1]["title"], json!("Ticket 409"));

    let stopped = session::handle(
        SessionRequest::Stop {
            sessions_dir,
            id: sid,
        },
        &registry,
    );
    assert_eq!(stopped.payload["ok"], true, "{}", stopped.payload);
}
