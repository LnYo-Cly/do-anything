//! End-to-end offline tests for hybrid multi-driver `da session act`,
//! long-horizon pinned constraints + sliding-window history compaction,
//! bounded `--verify-before-done` gate, bounded action chunking with early-stop,
//! `--allow-unmasked` sandbox policy, `--roi-zoom` two-stage crop refinement,
//! and CLI / MCP schema parity.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::support::TempDir;
use do_anything::core::registry::{
    Registry, SessionDefinition, StepDefinition, StepError, disallow_retry, no_lint_warnings,
};
use do_anything::core::session::{
    MaskedSomCapture, MaskedSomMark, MaskedViewportCapture, Session, Sessions,
};
use do_anything::exit::ExitCode;
use do_anything::session::model_hook::ModelHookSpec;
use do_anything::session::store;
use do_anything::session::{
    self, ACT_HISTORY_COMPACT_THRESHOLD, ACT_HISTORY_VERBATIM_WINDOW, ActOptions, ActRequest,
    MAX_ACT_MAX_STEPS, SessionRequest, StepInput,
};
use serde_json::{Value, json};

#[cfg(feature = "mcp")]
fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

/// Zero-dependency native Rust JSON-RPC 2.0 queue hook compiled once via `rustc`.
///
/// Reads one JSON-RPC request from stdin, appends it to `<log_path>`, pops the
/// first non-empty line from `<queue_path>` as the JSON `result` object, and
/// replies on stdout. Works identically across Windows, Linux, and macOS and
/// under `--no-default-features`.
const QUEUE_HOOK_RS: &str = r##"
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};

fn main() {
    let mut args = env::args().skip(1);
    let queue_path = args.next().expect("queue path arg");
    let log_path = args.next().expect("log path arg");

    let mut stdin_buf = String::new();
    io::stdin().read_to_string(&mut stdin_buf).expect("read stdin");
    let trimmed = stdin_buf.trim();

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(file, "{trimmed}");
    }

    let queue_text = fs::read_to_string(&queue_path).unwrap_or_default();
    let mut lines: Vec<&str> = queue_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let next_result = if lines.is_empty() {
        r#"{"status":"failed","summary":"mock queue empty","reason":"no queued reply","model":"mock-queue"}"#.to_string()
    } else {
        let first = lines.remove(0).to_string();
        let remaining = if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        };
        fs::write(&queue_path, remaining).expect("update queue file");
        first
    };

    let response = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{next_result}}}"#);
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{response}");
    let _ = out.flush();
}
"##;

fn compile_queue_hook_binary() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("da-hybrid-hook-{}", std::process::id()));
        fs::create_dir_all(&base).expect("create hook temp dir");
        let src = base.join("queue_hook.rs");
        let bin = if cfg!(windows) {
            base.join("queue_hook.exe")
        } else {
            base.join("queue_hook")
        };
        fs::write(&src, QUEUE_HOOK_RS).expect("write queue_hook.rs");
        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "-O",
                src.to_str().expect("utf-8 src"),
                "-o",
                bin.to_str().expect("utf-8 bin"),
            ])
            .status()
            .expect("invoke rustc for queue hook");
        assert!(status.success(), "rustc failed to build queue_hook");
        bin
    })
}

struct MockQueueHook {
    queue_path: PathBuf,
    log_path: PathBuf,
    spec: ModelHookSpec,
}

impl MockQueueHook {
    fn new(dir: &Path, label: &str, replies: &[Value]) -> Self {
        let queue_path = dir.join(format!("{label}.queue.jsonl"));
        let log_path = dir.join(format!("{label}.requests.jsonl"));
        let body: String = replies.iter().map(|v| format!("{v}\n")).collect();
        fs::write(&queue_path, body).expect("write queue replies");
        let _ = fs::remove_file(&log_path);
        let bin = compile_queue_hook_binary();
        Self {
            spec: ModelHookSpec {
                command: bin.to_string_lossy().into_owned(),
                args: vec![
                    queue_path.to_string_lossy().into_owned(),
                    log_path.to_string_lossy().into_owned(),
                ],
            },
            queue_path,
            log_path,
        }
    }

    fn reset_replies(&self, replies: &[Value]) {
        let body: String = replies.iter().map(|v| format!("{v}\n")).collect();
        fs::write(&self.queue_path, body).expect("rewrite queue replies");
        let _ = fs::remove_file(&self.log_path);
    }

    fn requests(&self) -> Vec<Value> {
        let Ok(text) = fs::read_to_string(&self.log_path) else {
            return Vec::new();
        };
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).expect("valid recorded JSON-RPC request"))
            .collect()
    }
}

struct FakeVisualSession {
    kind: &'static str,
    dir_key: String,
    png: Vec<u8>,
    width: u32,
    height: u32,
    modal_open: Arc<AtomicBool>,
    browser_url: Arc<Mutex<String>>,
}

impl Session for FakeVisualSession {
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn detach(&mut self) -> Result<Option<Value>, String> {
        Ok(Some(json!({
            "kind": self.kind,
            "dir_key": self.dir_key,
            "width": self.width,
            "height": self.height,
        })))
    }

    fn snapshot(
        &mut self,
        _scope_ref: Option<&str>,
        _max_depth: Option<usize>,
        _max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        if self.modal_open.load(Ordering::SeqCst) {
            Ok(Some(json!({
                "url": "http://127.0.0.1:8080/app",
                "hwnd": 1001,
                "elements": [
                    { "ref": "e1", "role": "alertdialog", "name": "Confirm Delete" }
                ]
            })))
        } else if self.kind == "browser" {
            let url = self.browser_url.lock().unwrap().clone();
            Ok(Some(json!({
                "url": url,
                "title": "Chrome Test Tab",
                "elements": [
                    { "ref": "e1", "role": "button", "name": "Browser Submit" }
                ]
            })))
        } else {
            Ok(Some(json!({
                "window_title": "Ubuntu Desktop App",
                "hwnd": 1001,
                "screen": true,
                "elements": [
                    { "ref": "e1", "role": "Window", "name": "LibreOffice Writer" },
                    { "ref": "e2", "role": "button", "name": "Save" }
                ]
            })))
        }
    }

    fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
        self.snapshot(None, None, None)
    }

    fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
        Ok(Some(MaskedViewportCapture {
            png: self.png.clone(),
            width: self.width,
            height: self.height,
        }))
    }

    fn masked_som_capture(&mut self) -> Result<Option<MaskedSomCapture>, String> {
        Ok(Some(MaskedSomCapture {
            capture: MaskedViewportCapture {
                png: self.png.clone(),
                width: self.width,
                height: self.height,
            },
            marks: vec![MaskedSomMark {
                id: 1,
                ref_id: Some("e2".to_string()),
                role: if self.kind == "desktop" {
                    "Button".to_string()
                } else {
                    "button".to_string()
                },
                label: if self.kind == "desktop" {
                    "Save".to_string()
                } else {
                    "Browser Submit".to_string()
                },
                x: 200.0,
                y: 100.0,
                width: 80.0,
                height: 40.0,
            }],
        }))
    }
}

struct FakeHarnessState {
    png: Vec<u8>,
    width: u32,
    height: u32,
    modal_open: Arc<AtomicBool>,
    browser_url: Arc<Mutex<String>>,
    click_points: Arc<Mutex<Vec<(f64, f64)>>>,
    executed_log: Arc<Mutex<Vec<String>>>,
    recorded_args: Arc<Mutex<Vec<(String, Value)>>>,
}

fn harness_store() -> &'static Mutex<HashMap<String, Arc<FakeHarnessState>>> {
    static STORE: OnceLock<Mutex<HashMap<String, Arc<FakeHarnessState>>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn state_for_sessions(sessions: &Sessions) -> Option<Arc<FakeHarnessState>> {
    let key = sessions.base_directory()?.to_string_lossy().into_owned();
    harness_store().lock().unwrap().get(&key).cloned()
}

fn reattach_fake_session(kind: &'static str, handle: &Value) -> Result<Box<dyn Session>, String> {
    let dir_key = handle
        .get("dir_key")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let state = harness_store()
        .lock()
        .unwrap()
        .get(&dir_key)
        .cloned()
        .ok_or_else(|| format!("missing fake harness state for `{dir_key}`"))?;
    Ok(Box::new(FakeVisualSession {
        kind,
        dir_key,
        png: state.png.clone(),
        width: state.width,
        height: state.height,
        modal_open: Arc::clone(&state.modal_open),
        browser_url: Arc::clone(&state.browser_url),
    }))
}

fn reattach_browser(handle: &Value) -> Result<Box<dyn Session>, String> {
    reattach_fake_session("browser", handle)
}

fn reattach_desktop(handle: &Value) -> Result<Box<dyn Session>, String> {
    reattach_fake_session("desktop", handle)
}

fn dispose_noop(_handle: &Value) -> Result<(), String> {
    Ok(())
}

fn run_browser_open(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let dir_key = sessions
        .base_directory()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(state) = state_for_sessions(sessions) {
        if let Some(url) = args.get("url").and_then(Value::as_str) {
            *state.browser_url.lock().unwrap() = url.to_string();
        }
        let p = state.png.clone();
        let w = state.width;
        let h = state.height;
        let m = Arc::clone(&state.modal_open);
        let u = Arc::clone(&state.browser_url);
        let k = dir_key.clone();
        let _ = sessions.get_or_create("browser", move || {
            Ok(FakeVisualSession {
                kind: "browser",
                dir_key: k,
                png: p,
                width: w,
                height: h,
                modal_open: m,
                browser_url: u,
            })
        });
        state
            .executed_log
            .lock()
            .unwrap()
            .push("browser.open".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("browser.open".to_string(), args.clone()));
    }
    Ok(json!({ "opened": true }))
}

fn run_desktop_attach(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let dir_key = sessions
        .base_directory()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(state) = state_for_sessions(sessions) {
        let p = state.png.clone();
        let w = state.width;
        let h = state.height;
        let m = Arc::clone(&state.modal_open);
        let u = Arc::clone(&state.browser_url);
        let k = dir_key.clone();
        let _ = sessions.get_or_create("desktop", move || {
            Ok(FakeVisualSession {
                kind: "desktop",
                dir_key: k,
                png: p,
                width: w,
                height: h,
                modal_open: m,
                browser_url: u,
            })
        });
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.attach".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("desktop.attach".to_string(), args.clone()));
    }
    Ok(json!({ "attached": true }))
}

fn run_browser_click(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("browser.click".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("browser.click".to_string(), args.clone()));
    }
    Ok(json!({ "clicked": true }))
}

fn run_browser_drag(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("browser.drag".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("browser.drag".to_string(), args.clone()));
    }
    Ok(json!({ "dragged": true }))
}

fn run_browser_hover(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("browser.hover".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("browser.hover".to_string(), args.clone()));
    }
    Ok(json!({ "hovered": true }))
}

fn run_browser_scroll(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("browser.scroll".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("browser.scroll".to_string(), args.clone()));
    }
    Ok(json!({ "scrolled": true }))
}

fn run_desktop_focus_window(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.focus_window".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("desktop.focus_window".to_string(), args.clone()));
    }
    Ok(json!({ "focused": true }))
}

fn run_desktop_drag(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.drag".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("desktop.drag".to_string(), args.clone()));
    }
    Ok(json!({ "dragged": true }))
}

fn run_desktop_hover(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.hover".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("desktop.hover".to_string(), args.clone()));
    }
    Ok(json!({ "hovered": true }))
}

fn run_desktop_scroll(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.scroll".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("desktop.scroll".to_string(), args.clone()));
    }
    Ok(json!({ "scrolled": true }))
}

fn run_browser_read(_args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("browser.read".to_string());
    }
    Ok(json!({ "text": "Saved cleanly" }))
}

fn run_desktop_click(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        if let Some(at) = args.get("at")
            && let (Some(x), Some(y)) = (
                at.get("x").and_then(Value::as_f64),
                at.get("y").and_then(Value::as_f64),
            )
        {
            state.click_points.lock().unwrap().push((x, y));
        }
        if args.get("trigger_modal").and_then(Value::as_bool) == Some(true) {
            state.modal_open.store(true, Ordering::SeqCst);
        }
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.click".to_string());
        state
            .recorded_args
            .lock()
            .unwrap()
            .push(("desktop.click".to_string(), args.clone()));
    }
    Ok(json!({ "clicked": true }))
}

fn run_desktop_type(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if args.get("fail").and_then(Value::as_bool) == Some(true) {
        return Err(StepError::Execution("target control disabled".to_string()));
    }
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.type".to_string());
    }
    Ok(json!({ "typed": true }))
}

fn run_desktop_read(_args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("desktop.read".to_string());
    }
    Ok(json!({ "value": "verified-desktop" }))
}

fn run_shell_exec(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let cmd = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("echo ok");
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push(format!("shell.exec:{cmd}"));
    }
    Ok(json!({ "exit_code": 0, "stdout": format!("ran:{cmd}") }))
}

fn run_cli_run(_args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if let Some(state) = state_for_sessions(sessions) {
        state
            .executed_log
            .lock()
            .unwrap()
            .push("cli.run".to_string());
    }
    Ok(json!({ "exit_code": 0, "stdout": "ok" }))
}

fn build_hybrid_test_registry(
    base_dir: &Path,
    png_bytes: Vec<u8>,
    width: u32,
    height: u32,
) -> (Registry, Arc<FakeHarnessState>) {
    let state = Arc::new(FakeHarnessState {
        png: png_bytes,
        width,
        height,
        modal_open: Arc::new(AtomicBool::new(false)),
        browser_url: Arc::new(Mutex::new("about:blank".to_string())),
        click_points: Arc::new(Mutex::new(Vec::new())),
        executed_log: Arc::new(Mutex::new(Vec::new())),
        recorded_args: Arc::new(Mutex::new(Vec::new())),
    });
    harness_store()
        .lock()
        .unwrap()
        .insert(base_dir.to_string_lossy().into_owned(), Arc::clone(&state));

    let mut registry = Registry::new();
    registry
        .register_session(SessionDefinition {
            kind: "browser",
            reattach: reattach_browser,
            dispose_handle: dispose_noop,
        })
        .expect("register browser session");
    registry
        .register_session(SessionDefinition {
            kind: "desktop",
            reattach: reattach_desktop,
            dispose_handle: dispose_noop,
        })
        .expect("register desktop session");

    for (name, run_fn) in [
        (
            "browser.open",
            run_browser_open as fn(&Value, &mut Sessions) -> Result<Value, StepError>,
        ),
        ("desktop.attach", run_desktop_attach),
        ("browser.click", run_browser_click),
        ("browser.drag", run_browser_drag),
        ("browser.hover", run_browser_hover),
        ("browser.scroll", run_browser_scroll),
        ("browser.read", run_browser_read),
        ("desktop.click", run_desktop_click),
        ("desktop.drag", run_desktop_drag),
        ("desktop.hover", run_desktop_hover),
        ("desktop.scroll", run_desktop_scroll),
        ("desktop.focus_window", run_desktop_focus_window),
        ("desktop.type", run_desktop_type),
        ("desktop.read", run_desktop_read),
        ("shell.exec", run_shell_exec),
        ("cli.run", run_cli_run),
    ] {
        registry
            .register(StepDefinition {
                name,
                description: "Fake hybrid test step.",
                args_schema: json!({ "type": "object" }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: run_fn,
            })
            .expect("register fake step");
    }

    (registry, state)
}

fn start_session_with_hook(
    sessions_dir: &Path,
    registry: &Registry,
    hook: &ModelHookSpec,
) -> String {
    let started = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.to_path_buf(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: Some(hook.clone()),
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        registry,
    );
    assert_eq!(started.exit_code, ExitCode::Success, "{}", started.payload);
    started.payload["session_id"]
        .as_str()
        .expect("session_id")
        .to_string()
}

fn base_act_request(sessions_dir: &Path, id: &str, base_dir: &Path, goal: &str) -> ActRequest {
    ActRequest {
        sessions_dir: sessions_dir.to_path_buf(),
        id: id.to_string(),
        base_directory: base_dir.to_path_buf(),
        goal: goal.to_string(),
        max_steps: 10,
        evidence: None,
        screenshot: false,
        som: false,
        coord_mode: None,
        hook_override: None,
        model_override: None,
        reasoning_effort_override: None,
        timeout_ms: 10_000,
    }
}

#[test]
fn hybrid_mode_unlocks_multi_driver_actions_and_preserves_legacy_single_driver_isolation() {
    let dir = TempDir::new("hybrid-actions");
    let sessions_dir = dir.path().join("sessions");
    let (registry, state) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1280, 720);

    let hook = MockQueueHook::new(
        dir.path(),
        "hybrid-mode",
        &[json!({
            "status": "done",
            "summary": "Checked legacy actions",
            "reason": "ok",
            "model": "mock-hybrid"
        })],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);

    // Open single browser session.
    let open = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"browser.open","with":{}}"#.to_string()),
        },
        &registry,
    );
    assert_eq!(open.exit_code, ExitCode::Success, "{}", open.payload);

    // 1. Legacy single-driver act (`hybrid: false`) must exclude `desktop.*`.
    let legacy = session::handle(
        SessionRequest::Act(base_act_request(
            &sessions_dir,
            &id,
            dir.path(),
            "Inspect legacy browser-only actions",
        )),
        &registry,
    );
    assert_eq!(legacy.exit_code, ExitCode::Success, "{}", legacy.payload);
    assert_eq!(legacy.payload["session_kind"], "browser");
    assert!(legacy.payload.get("hybrid").is_none());
    let reqs = hook.requests();
    assert_eq!(reqs.len(), 1);
    let legacy_actions: Vec<&str> = reqs[0]["params"]["available_actions"]
        .as_array()
        .expect("available_actions")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(legacy_actions.contains(&"browser.click"));
    assert!(legacy_actions.contains(&"shell.exec"));
    assert!(!legacy_actions.contains(&"desktop.click"));

    // 2. Hybrid act (`hybrid: true`) unlocks `desktop.*`, `browser.*`, `shell.*`, and `cli.run` together!
    hook.reset_replies(&[
        json!({
            "status": "continue",
            "summary": "Run shell command",
            "action": { "kind": "step", "use": "shell.exec", "with": { "command": "ls" } },
            "model": "mock-hybrid"
        }),
        json!({
            "status": "continue",
            "summary": "Attach desktop app",
            "action": { "kind": "step", "use": "desktop.attach", "with": {} },
            "model": "mock-hybrid"
        }),
        json!({
            "status": "continue",
            "summary": "Click native button",
            "action": { "kind": "step", "use": "desktop.click", "with": {} },
            "model": "mock-hybrid"
        }),
        json!({
            "status": "done",
            "summary": "Completed hybrid flow",
            "reason": "Shell + desktop + browser all worked",
            "model": "mock-hybrid"
        }),
    ]);

    let hybrid = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Run hybrid workflow").with_options(
            ActOptions {
                hybrid: true,
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(hybrid.exit_code, ExitCode::Success, "{}", hybrid.payload);
    assert_eq!(hybrid.payload["hybrid"], true);
    assert_eq!(hybrid.payload["session_kind"], "hybrid");
    assert_eq!(hybrid.payload["steps_taken"], 3);

    let hybrid_reqs = hook.requests();
    assert_eq!(hybrid_reqs.len(), 4);
    assert_eq!(hybrid_reqs[0]["params"]["session_kind"], "hybrid");
    assert_eq!(hybrid_reqs[0]["params"]["hybrid"], true);
    let unlocked: Vec<&str> = hybrid_reqs[0]["params"]["available_actions"]
        .as_array()
        .expect("available_actions")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(unlocked.contains(&"browser.click"));
    assert!(unlocked.contains(&"desktop.click"));
    assert!(unlocked.contains(&"shell.exec"));
    assert!(unlocked.contains(&"cli.run"));

    // 3. Multi-handle session (both `browser` and `desktop` handles now persisted) auto-enables hybrid mode even when `hybrid: false`.
    hook.reset_replies(&[json!({
        "status": "done",
        "summary": "Auto-detected hybrid",
        "reason": "both handles open",
        "model": "mock-hybrid"
    })]);
    let auto_hybrid = session::handle(
        SessionRequest::Act(base_act_request(
            &sessions_dir,
            &id,
            dir.path(),
            "Verify multi-handle auto hybrid",
        )),
        &registry,
    );
    assert_eq!(
        auto_hybrid.exit_code,
        ExitCode::Success,
        "{}",
        auto_hybrid.payload
    );
    assert_eq!(auto_hybrid.payload["hybrid"], true);
    let auto_reqs = hook.requests();
    let auto_actions: Vec<&str> = auto_reqs[0]["params"]["available_actions"]
        .as_array()
        .expect("available_actions")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(auto_actions.contains(&"browser.click"));
    assert!(auto_actions.contains(&"desktop.click"));

    assert!(
        state
            .executed_log
            .lock()
            .unwrap()
            .iter()
            .any(|e| e == "shell.exec:ls")
    );
}

#[test]
fn long_horizon_pins_constraints_and_compacts_history_after_20_steps() {
    let dir = TempDir::new("long-horizon-compaction");
    let sessions_dir = dir.path().join("sessions");
    let (registry, _) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1280, 720);

    // 23 actions + 1 done = 24 model calls (exceeds old MAX_ACT_MAX_STEPS = 50 via max_steps = 120,
    // and exceeds ACT_HISTORY_COMPACT_THRESHOLD = 20 to verify compaction kicks in at turn 22).
    let mut replies: Vec<Value> = (1..=23)
        .map(|i| {
            json!({
                "status": "continue",
                "summary": format!("Execute milestone {i}"),
                "action": { "kind": "step", "use": "shell.exec", "with": { "command": format!("step-{i}") } },
                "model": "mock-long"
            })
        })
        .collect();
    replies.push(json!({
        "status": "done",
        "summary": "Finished 23 steps",
        "reason": "All milestones completed",
        "model": "mock-long"
    }));

    let hook = MockQueueHook::new(dir.path(), "compaction", &replies);
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);

    let mut req = base_act_request(
        &sessions_dir,
        &id,
        dir.path(),
        "Complete 23-step OSWorld task",
    );
    req.max_steps = 120; // Verified > legacy cap 50 and <= MAX_ACT_MAX_STEPS (500).
    assert!(req.max_steps <= MAX_ACT_MAX_STEPS);

    let resp = session::handle(
        req.with_options(ActOptions {
            hybrid: true,
            constraints: vec![
                "Write final CSV to /home/user/output.csv".to_string(),
                "Never delete /home/user/source.xlsx".to_string(),
            ],
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["status"], "done");
    assert_eq!(resp.payload["steps_taken"], 23);
    assert_eq!(resp.payload["model_calls"], 24);
    assert_eq!(
        resp.payload["compacted_steps_count"],
        23 - ACT_HISTORY_VERBATIM_WINDOW
    );

    let recorded = hook.requests();
    assert_eq!(recorded.len(), 24);

    // Pinned constraints appear verbatim on EVERY single turn (turn 1 through turn 24).
    for (idx, r) in recorded.iter().enumerate() {
        assert_eq!(
            r["params"]["constraints"],
            json!([
                "Write final CSV to /home/user/output.csv",
                "Never delete /home/user/source.xlsx"
            ]),
            "constraints dropped on turn {}",
            idx + 1
        );
    }

    // Turn 21 has history.len() == 20 (at threshold -> NO compaction yet).
    let turn21 = &recorded[ACT_HISTORY_COMPACT_THRESHOLD]["params"];
    assert_eq!(
        turn21["history"].as_array().expect("history").len(),
        ACT_HISTORY_COMPACT_THRESHOLD
    );
    assert!(turn21.get("compacted_summary").is_none());

    // Turn 22 has history.len() == 21 (> 20 -> compacted to 12 verbatim + 9 folded).
    let turn22 = &recorded[ACT_HISTORY_COMPACT_THRESHOLD + 1]["params"];
    assert_eq!(
        turn22["history"].as_array().expect("history").len(),
        ACT_HISTORY_VERBATIM_WINDOW
    );
    assert_eq!(turn22["compacted_steps_count"], 9);
    let summary22 = turn22["compacted_summary"]
        .as_str()
        .expect("compacted_summary on turn 22");
    assert!(
        summary22.contains("Compacted 9 earlier turn(s)"),
        "{summary22}"
    );

    // Turn 24 (final turn after 23 steps): 12 verbatim + 11 folded.
    let turn24 = &recorded[23]["params"];
    assert_eq!(
        turn24["history"].as_array().expect("history").len(),
        ACT_HISTORY_VERBATIM_WINDOW
    );
    assert_eq!(turn24["compacted_steps_count"], 11);
    assert_eq!(turn24["history"][0]["iteration"], 12);
    assert_eq!(turn24["history"][11]["iteration"], 23);

    // Reject empty constraint cleanly with ExitCode::Usage.
    let bad_constraint = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Reject empty constraint").with_options(
            ActOptions {
                constraints: vec!["   ".to_string()],
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(bad_constraint.exit_code, ExitCode::Usage);
}

#[test]
fn verify_before_done_gate_intercepts_passes_after_read_and_never_loops() {
    let dir = TempDir::new("verify-gate");
    let sessions_dir = dir.path().join("sessions");
    let (registry, _) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1280, 720);

    // Case 1: Mutating step -> premature done -> intercepted -> shell.exec verifies -> done accepted.
    let hook = MockQueueHook::new(
        dir.path(),
        "verify-gate",
        &[
            json!({
                "status": "continue",
                "summary": "Click Save button",
                "action": { "kind": "step", "use": "desktop.click", "with": {} },
                "model": "mock-verify"
            }),
            json!({
                "status": "done",
                "summary": "Claimed done too early",
                "reason": "Clicked save",
                "model": "mock-verify"
            }),
            json!({
                "status": "continue",
                "summary": "Verify persisted file on disk",
                "action": { "kind": "step", "use": "shell.exec", "with": { "command": "test -f out.txt" } },
                "model": "mock-verify"
            }),
            json!({
                "status": "done",
                "summary": "Verified file exists",
                "reason": "shell.exec confirmed exit_code 0",
                "model": "mock-verify"
            }),
        ],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);

    let resp = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Save and verify file").with_options(
            ActOptions {
                hybrid: true,
                verify_before_done: true,
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["status"], "done");
    assert_eq!(resp.payload["verification_gate_triggered"], true);
    assert_eq!(resp.payload["model_calls"], 4);
    assert_eq!(resp.payload["steps_taken"], 2);

    let reqs = hook.requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0]["params"]["verify_before_done"], true);
    let turn3_history = reqs[2]["params"]["history"].as_array().expect("history");
    assert_eq!(
        turn3_history.last().expect("gate entry")["action_kind"],
        "verify_before_done_gate"
    );

    // Case 2: Mutating step -> desktop.read verification -> done passes immediately (gate NOT triggered).
    hook.reset_replies(&[
        json!({
            "status": "continue",
            "summary": "Click Save",
            "action": { "kind": "step", "use": "desktop.click", "with": {} },
            "model": "mock-verify"
        }),
        json!({
            "status": "continue",
            "summary": "Read desktop status",
            "action": { "kind": "step", "use": "desktop.read", "with": {} },
            "model": "mock-verify"
        }),
        json!({
            "status": "done",
            "summary": "Verified via desktop.read",
            "reason": "value confirmed",
            "model": "mock-verify"
        }),
    ]);
    let pass_through = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Save and read").with_options(
            ActOptions {
                hybrid: true,
                verify_before_done: true,
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(
        pass_through.exit_code,
        ExitCode::Success,
        "{}",
        pass_through.payload
    );
    assert_eq!(pass_through.payload["verification_gate_triggered"], false);
    assert_eq!(pass_through.payload["model_calls"], 3);

    // Case 3: Bounded retry limit — model ignores gate and returns `done` twice -> accepted on 2nd attempt (no infinite loop).
    hook.reset_replies(&[
        json!({
            "status": "continue",
            "summary": "Click Save",
            "action": { "kind": "step", "use": "desktop.click", "with": {} },
            "model": "mock-verify"
        }),
        json!({
            "status": "done",
            "summary": "First unverified done",
            "reason": "first",
            "model": "mock-verify"
        }),
        json!({
            "status": "done",
            "summary": "Second done after gate",
            "reason": "second",
            "model": "mock-verify"
        }),
    ]);
    let bounded = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Bounded gate check").with_options(
            ActOptions {
                hybrid: true,
                verify_before_done: true,
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(bounded.exit_code, ExitCode::Success, "{}", bounded.payload);
    assert_eq!(bounded.payload["status"], "done");
    assert_eq!(bounded.payload["verification_gate_triggered"], true);
    assert_eq!(bounded.payload["model_calls"], 3);
}

#[test]
fn action_chunking_runs_happy_path_and_early_stops_on_failure_and_unexpected_modal() {
    let dir = TempDir::new("action-chunking");
    let sessions_dir = dir.path().join("sessions");
    let (registry, harness) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1280, 720);

    // 1. Happy path: 3 sequential actions in 1 model turn, all recorded cleanly in steps.jsonl & executed_steps.
    let hook = MockQueueHook::new(
        dir.path(),
        "chunking",
        &[
            json!({
                "status": "continue",
                "summary": "Click, type, and verify",
                "actions": [
                    { "kind": "step", "use": "desktop.click", "with": {} },
                    { "kind": "step", "use": "desktop.type", "with": { "text": "hello" } },
                    { "kind": "step", "use": "desktop.read", "with": {} }
                ],
                "model": "mock-chunk"
            }),
            json!({
                "status": "done",
                "summary": "Chunk succeeded",
                "reason": "3 steps verified",
                "model": "mock-chunk"
            }),
        ],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);

    let happy = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Run 3-step chunk").with_options(
            ActOptions {
                hybrid: true,
                verify_before_done: true,
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(happy.exit_code, ExitCode::Success, "{}", happy.payload);
    assert_eq!(happy.payload["steps_taken"], 3);
    assert_eq!(happy.payload["model_calls"], 2);
    assert_eq!(happy.payload["verification_gate_triggered"], false);
    assert_eq!(happy.payload["executed_steps"][0]["chunk_index"], 0);
    assert_eq!(happy.payload["executed_steps"][1]["chunk_index"], 1);
    assert_eq!(happy.payload["executed_steps"][2]["chunk_index"], 2);

    let persisted = store::load_steps(&sessions_dir.join(&id)).expect("load steps.jsonl");
    assert_eq!(persisted[0].action, "desktop.click");
    assert_eq!(persisted[1].action, "desktop.type");
    assert_eq!(persisted[2].action, "desktop.read");

    // 2. Early-stop on failure: action[1] fails -> action[2] and action[3] MUST NOT execute!
    harness.executed_log.lock().unwrap().clear();
    hook.reset_replies(&[
        json!({
            "status": "continue",
            "summary": "4-step chunk with failure at index 1",
            "actions": [
                { "kind": "step", "use": "desktop.click", "with": {} },
                { "kind": "step", "use": "desktop.type", "with": { "fail": true } },
                { "kind": "step", "use": "cli.run", "with": {} },
                { "kind": "step", "use": "desktop.read", "with": {} }
            ],
            "model": "mock-chunk"
        }),
        json!({
            "status": "done",
            "summary": "Re-planned after early-stop",
            "reason": "handled failure",
            "model": "mock-chunk"
        }),
    ]);
    let early_fail = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Recover from chunk failure")
            .with_options(ActOptions {
                hybrid: true,
                ..ActOptions::default()
            }),
        &registry,
    );
    assert_eq!(
        early_fail.exit_code,
        ExitCode::Success,
        "{}",
        early_fail.payload
    );
    assert_eq!(early_fail.payload["steps_taken"], 2);
    let exec_after_fail = harness.executed_log.lock().unwrap().clone();
    assert_eq!(exec_after_fail, vec!["desktop.click"]);

    let fail_reqs = hook.requests();
    assert_eq!(fail_reqs.len(), 2);
    let chunk_hist = &fail_reqs[1]["params"]["history"][0];
    assert_eq!(chunk_hist["action_kind"], "chunk");
    assert_eq!(chunk_hist["chunk_stopped_at"], 1);
    assert_eq!(chunk_hist["chunk_remaining_skipped"], 2);
    assert_eq!(chunk_hist["chunk_stop_reason"], "step_failed");

    // 3. Early-stop on unexpected modal: open desktop session first, action[0] triggers alertdialog -> action[1] skipped!
    let _ = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"desktop.attach","with":{}}"#.to_string()),
        },
        &registry,
    );
    harness.modal_open.store(false, Ordering::SeqCst);
    harness.executed_log.lock().unwrap().clear();
    hook.reset_replies(&[
        json!({
            "status": "continue",
            "summary": "Click then type",
            "actions": [
                { "kind": "step", "use": "desktop.click", "with": { "trigger_modal": true } },
                { "kind": "step", "use": "desktop.type", "with": { "text": "must-not-run" } },
                { "kind": "step", "use": "cli.run", "with": {} }
            ],
            "model": "mock-chunk"
        }),
        json!({
            "status": "done",
            "summary": "Handled modal early-stop",
            "reason": "stopped before typing into modal",
            "model": "mock-chunk"
        }),
    ]);
    let modal_stop = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Stop on unexpected modal").with_options(
            ActOptions {
                hybrid: true,
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(
        modal_stop.exit_code,
        ExitCode::Success,
        "{}",
        modal_stop.payload
    );
    assert_eq!(modal_stop.payload["steps_taken"], 1);
    assert_eq!(
        harness.executed_log.lock().unwrap().clone(),
        vec!["desktop.click"]
    );
    let modal_reqs = hook.requests();
    let modal_hist = &modal_reqs[1]["params"]["history"][0];
    assert_eq!(modal_hist["chunk_stopped_at"], 0);
    assert_eq!(modal_hist["chunk_remaining_skipped"], 2);
    assert_eq!(modal_hist["chunk_stop_reason"], "unexpected_modal");

    // 4. Schema guard: >5 actions and both `action`+`actions` are cleanly rejected as recoverable InvalidOutput turns.
    let six: Vec<Value> = (0..6)
        .map(|_| json!({ "kind": "step", "use": "cli.run", "with": {} }))
        .collect();
    hook.reset_replies(&[
        json!({
            "status": "continue",
            "summary": "Too large chunk",
            "actions": six,
            "model": "mock-chunk"
        }),
        json!({
            "status": "continue",
            "summary": "Both action and actions",
            "action": { "kind": "step", "use": "cli.run", "with": {} },
            "actions": [{ "kind": "step", "use": "cli.run", "with": {} }],
            "model": "mock-chunk"
        }),
        json!({
            "status": "done",
            "summary": "Recovered after validation feedback",
            "reason": "ok",
            "model": "mock-chunk"
        }),
    ]);
    let recovered = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Test chunk validation").with_options(
            ActOptions {
                hybrid: true,
                ..ActOptions::default()
            },
        ),
        &registry,
    );
    assert_eq!(
        recovered.exit_code,
        ExitCode::Success,
        "{}",
        recovered.payload
    );
    assert_eq!(recovered.payload["model_calls"], 3);
}

#[cfg(any(feature = "browser", feature = "android", feature = "desktop"))]
#[test]
fn roi_zoom_and_allow_unmasked_refine_small_target_and_propagate_policy() {
    use do_anything::drivers::vision::{RgbaImage, encode_png};

    let dir = TempDir::new("roi-zoom-unmasked");
    let sessions_dir = dir.path().join("sessions");

    let vp_w = 240u32;
    let vp_h = 160u32;
    let rgba = vec![42u8; (vp_w * vp_h * 4) as usize];
    let png = encode_png(&RgbaImage {
        width: vp_w,
        height: vp_h,
        rgba,
    })
    .expect("encode synthetic png");
    let (registry, harness) = build_hybrid_test_registry(dir.path(), png, vp_w, vp_h);

    // Turn 1 (`model/act_step`): returns coarse small bbox [140, 80, 160, 100] (center 150, 90).
    // Stage 2 (`model/locate` on cropped ROI): refines to local (x=50, y=40) inside the ROI crop.
    // Turn 2 (`model/act_step`): finishes.
    let expected_crop =
        session::compute_roi_zoom_crop(vp_w, vp_h, 150.0, 90.0, Some([140.0, 80.0, 160.0, 100.0]));
    let (expected_x, expected_y, _) = session::map_roi_zoom_point(
        (vp_w, vp_h),
        expected_crop,
        (expected_crop.width, expected_crop.height),
        (50.0, 40.0),
        None,
    );

    let hook = MockQueueHook::new(
        dir.path(),
        "roi-zoom",
        &[
            json!({
                "status": "continue",
                "summary": "Click tiny toolbar icon",
                "action": {
                    "kind": "locate_click",
                    "bbox": [140, 80, 160, 100],
                    "target": "Export PDF icon"
                },
                "model": "mock-roi"
            }),
            json!({
                "found": true,
                "x": 50.0,
                "y": 40.0,
                "confidence": 0.96,
                "model": "mock-roi"
            }),
            json!({
                "status": "done",
                "summary": "Clicked refined icon",
                "reason": "ROI refinement hit target",
                "model": "mock-roi"
            }),
        ],
    );

    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);
    let attach = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"desktop.attach","with":{}}"#.to_string()),
        },
        &registry,
    );
    assert_eq!(attach.exit_code, ExitCode::Success, "{}", attach.payload);

    let mut req = base_act_request(&sessions_dir, &id, dir.path(), "Click tiny Export icon");
    req.screenshot = true;
    req.coord_mode = Some(do_anything::session::model_hook::CoordMode::BboxPixels);
    let resp = session::handle(
        req.with_options(ActOptions {
            hybrid: true,
            allow_unmasked: true,
            roi_zoom: true,
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["allow_unmasked"], true);
    assert_eq!(resp.payload["capture_policy"]["mask_inputs"], false);
    assert_eq!(resp.payload["local_only"], true);
    assert_eq!(resp.payload["roi_zoom"], true);
    assert_eq!(resp.payload["roi_zoom_refinements"], 1);
    assert_eq!(resp.payload["model_calls"], 3);
    assert_eq!(
        resp.payload["executed_steps"][0]["roi_zoom"]["refined"],
        true
    );

    let clicks = harness.click_points.lock().unwrap().clone();
    assert_eq!(clicks.len(), 1);
    assert!(
        (clicks[0].0 - expected_x.round()).abs() < 1e-6
            && (clicks[0].1 - expected_y.round()).abs() < 1e-6,
        "expected refined click ({}, {}), got {:?}",
        expected_x.round(),
        expected_y.round(),
        clicks[0]
    );

    let reqs = hook.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0]["method"], "model/act_step");
    assert_eq!(reqs[0]["params"]["capture_policy"]["mask_inputs"], false);
    assert_eq!(reqs[0]["params"]["roi_zoom"], true);
    assert_eq!(reqs[1]["method"], "model/locate");
    assert_eq!(reqs[1]["params"]["crop_hint"], "roi_zoom");
    assert_eq!(reqs[1]["params"]["query"], "Export PDF icon");
    assert!(reqs[1]["params"]["crop_anchor"].is_object());
    assert_eq!(reqs[1]["params"]["viewport"]["width"], expected_crop.width);
    assert_eq!(
        reqs[1]["params"]["viewport"]["height"],
        expected_crop.height
    );
}

#[cfg(feature = "mcp")]
#[test]
fn cli_and_mcp_wire_hybrid_constraints_verify_unmasked_and_roi_zoom() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let dir = TempDir::new("cli-mcp-hybrid");
    let sessions_dir = dir.path().join("sessions");

    let hook = MockQueueHook::new(
        dir.path(),
        "cli-mcp",
        &[json!({
            "status": "done",
            "summary": "CLI act done",
            "reason": "verified",
            "model": "mock-cli"
        })],
    );

    // 1. CLI `da session start` + `da session act` with all new flags!
    let start_out = Command::new(da())
        .current_dir(dir.path())
        .args([
            "session",
            "start",
            "--sessions-dir",
            sessions_dir.to_str().expect("sessions_dir"),
        ])
        .output()
        .expect("run da session start");
    assert_eq!(start_out.status.code(), Some(0), "{start_out:?}");
    let started: Value =
        serde_json::from_slice(&start_out.stdout).expect("parse session start json");
    let session_id = started["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let mut act_cmd = Command::new(da());
    act_cmd.current_dir(dir.path()).args([
        "session",
        "act",
        "--sessions-dir",
        sessions_dir.to_str().expect("sessions_dir"),
        &session_id,
        "--goal",
        "Verify CLI hybrid flags",
        "--max-steps",
        "120",
        "--hybrid",
        "--constraint",
        "Output file must be UTF-8",
        "--constraint",
        "Do not modify original backup",
        "--allow-unmasked",
        "--roi-zoom",
        "--hook",
        &hook.spec.command,
    ]);
    for arg in &hook.spec.args {
        act_cmd.args(["--hook-arg", arg]);
    }
    let act_out = act_cmd.output().expect("run da session act");
    assert_eq!(
        act_out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&act_out.stdout),
        String::from_utf8_lossy(&act_out.stderr)
    );
    let act_json: Value = serde_json::from_slice(&act_out.stdout).expect("parse act json");
    assert_eq!(act_json["ok"], true);
    assert_eq!(act_json["hybrid"], true);
    assert_eq!(act_json["max_steps"], 120);
    assert_eq!(act_json["allow_unmasked"], true);
    assert_eq!(act_json["roi_zoom"], true);
    assert_eq!(act_json["verification_gate_triggered"], false);
    assert_eq!(
        act_json["constraints"],
        json!(["Output file must be UTF-8", "Do not modify original backup"])
    );

    // 2. MCP `da mcp` schema parity + live `act` tool call with `--verify-before-done` interception!
    hook.reset_replies(&[
        json!({
            "status": "done",
            "summary": "Premature done from MCP",
            "reason": "no check yet",
            "model": "mock-mcp"
        }),
        json!({
            "status": "done",
            "summary": "Confirmed done on retry",
            "reason": "bounded",
            "model": "mock-mcp"
        }),
    ]);

    let mut mcp_cmd = Command::new(da());
    mcp_cmd.current_dir(dir.path()).args([
        "mcp",
        "--sessions-dir",
        sessions_dir.to_str().expect("sessions_dir"),
        "--model-hook",
        &hook.spec.command,
    ]);
    for arg in &hook.spec.args {
        mcp_cmd.args(["--model-hook-arg", arg]);
    }
    let mut child = mcp_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn da mcp");
    let mut stdin = child.stdin.take().expect("mcp stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));

    let mut rpc = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").expect("write mcp msg");
        stdin.flush().expect("flush mcp stdin");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read mcp reply");
        serde_json::from_str(line.trim()).expect("parse mcp json")
    };

    let init = rpc(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "hybrid-test", "version": "0" }
        }
    }));
    assert_eq!(init["result"]["serverInfo"]["name"], "da");

    let list = rpc(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }));
    let tools = list["result"]["tools"].as_array().expect("tools list");
    let act_tool = tools
        .iter()
        .find(|t| t["name"] == "act")
        .expect("act tool present");
    let props = act_tool["inputSchema"]["properties"]
        .as_object()
        .expect("act properties");
    assert_eq!(props["max_steps"]["maximum"], json!(500));
    assert_eq!(props["hybrid"]["type"], json!("boolean"));
    assert_eq!(props["constraints"]["type"], json!("array"));
    assert_eq!(props["verify_before_done"]["type"], json!("boolean"));
    assert_eq!(props["mask_inputs"]["type"], json!("boolean"));
    assert_eq!(props["allow_unmasked"]["type"], json!("boolean"));
    assert_eq!(props["roi_zoom"]["type"], json!("boolean"));

    let call = rpc(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "act",
            "arguments": {
                "session_id": session_id,
                "goal": "Verify MCP hybrid options",
                "max_steps": 250,
                "hybrid": true,
                "constraints": ["Keep exact formatting"],
                "verify_before_done": true,
                "allow_unmasked": true,
                "roi_zoom": true,
                "hook": hook.spec.command,
                "hook_args": hook.spec.args
            }
        }
    }));
    let text = call["result"]["content"][0]["text"]
        .as_str()
        .expect("mcp content text");
    let call_payload: Value = serde_json::from_str(text).expect("parse mcp act payload");
    assert_eq!(call_payload["ok"], true, "{call_payload}");
    assert_eq!(call_payload["hybrid"], true);
    assert_eq!(call_payload["max_steps"], 250);
    assert_eq!(call_payload["verification_gate_triggered"], true);
    assert_eq!(call_payload["allow_unmasked"], true);
    assert_eq!(call_payload["roi_zoom"], true);
    assert_eq!(
        call_payload["constraints"],
        json!(["Keep exact formatting"])
    );

    drop(stdin);
    let status = child.wait().expect("wait da mcp");
    assert!(status.success());
}

#[cfg(all(feature = "desktop", feature = "shell"))]
#[test]
fn built_in_desktop_and_shell_drivers_interoperate_in_hybrid_act() {
    let dir = TempDir::new("builtin-desktop-shell-hybrid");
    let sessions_dir = dir.path().join("sessions");

    let mut registry = Registry::new();
    do_anything::drivers::register(&mut registry).expect("register built-in drivers");

    let hook = MockQueueHook::new(
        dir.path(),
        "builtin-hybrid",
        &[
            json!({
                "status": "continue",
                "summary": "Verify environment via real shell.exec",
                "action": {
                    "kind": "step",
                    "use": "shell.exec",
                    "with": { "command": "echo hybrid-osworld-ok" }
                },
                "model": "mock-builtin"
            }),
            json!({
                "status": "done",
                "summary": "Shell check succeeded",
                "reason": "verified via real shell.exec",
                "model": "mock-builtin"
            }),
        ],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);

    let resp = session::handle(
        base_act_request(
            &sessions_dir,
            &id,
            dir.path(),
            "Run real shell.exec with full desktop+shell hybrid action catalog",
        )
        .with_options(ActOptions {
            hybrid: true,
            verify_before_done: true,
            allow_unmasked: true,
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["status"], "done");
    assert_eq!(resp.payload["hybrid"], true);
    assert_eq!(resp.payload["allow_unmasked"], true);
    assert_eq!(resp.payload["verification_gate_triggered"], false);
    assert_eq!(resp.payload["steps_taken"], 1);
    assert_eq!(resp.payload["executed_steps"][0]["use"], "shell.exec");

    let reqs = hook.requests();
    assert_eq!(reqs.len(), 2);
    let actions: Vec<&str> = reqs[0]["params"]["available_actions"]
        .as_array()
        .expect("available_actions")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "shell.exec",
        "shell.reset",
        "desktop.attach",
        "desktop.click",
        "desktop.scroll",
        "desktop.drag",
        "desktop.hover",
        "desktop.set_clipboard",
        "desktop.read_clipboard",
        "desktop.list_windows",
        "desktop.focus_window",
    ] {
        assert!(
            actions.contains(&expected),
            "hybrid available_actions missing `{expected}`: {actions:?}"
        );
    }
    #[cfg(feature = "browser")]
    assert!(
        actions.contains(&"browser.click"),
        "hybrid available_actions missing `browser.click`: {actions:?}"
    );

    let persisted = store::load_steps(&sessions_dir.join(&id)).expect("load steps.jsonl");
    assert!(!persisted.is_empty());
    assert_eq!(persisted[0].action, "shell.exec");
    assert_eq!(persisted[0].status, "passed");
    let stdout = persisted[0]
        .result
        .as_ref()
        .and_then(|o| o.get("stdout"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        stdout.contains("hybrid-osworld-ok"),
        "expected shell.exec stdout to contain marker, got: {stdout:?}"
    );
}

#[test]
fn hybrid_multi_surface_switches_active_surface_snapshots_and_visual_targets() {
    let dir = TempDir::new("hybrid-multi-surface");
    let sessions_dir = dir.path().join("sessions");
    let (registry, harness) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1000, 800);

    let hook = MockQueueHook::new(
        dir.path(),
        "multi-surface",
        &[
            // Turn 1: desktop active (browser is parked at about:blank) -> navigate browser.
            json!({
                "status": "continue",
                "summary": "Open dashboard in Chrome",
                "action": { "kind": "step", "use": "browser.open", "with": { "url": "http://127.0.0.1:9000/dashboard" } },
                "model": "mock-multi"
            }),
            // Turn 2: active_surface switched to browser -> locate_click must route to browser.click!
            json!({
                "status": "continue",
                "summary": "Double click item in browser",
                "action": { "kind": "locate_click", "x": 500, "y": 400, "button": "double" },
                "model": "mock-multi"
            }),
            // Turn 3: switch back to desktop via desktop.focus_window.
            json!({
                "status": "continue",
                "summary": "Focus LibreOffice window",
                "action": { "kind": "step", "use": "desktop.focus_window", "with": { "title_contains": "LibreOffice" } },
                "model": "mock-multi"
            }),
            // Turn 4: active_surface switched back to desktop -> locate_drag must route to desktop.drag!
            json!({
                "status": "continue",
                "summary": "Drag region on desktop canvas",
                "action": {
                    "kind": "locate_drag",
                    "from": [100, 100],
                    "to": [300, 200],
                    "button": "left",
                    "steps": 12
                },
                "model": "mock-multi"
            }),
            json!({
                "status": "done",
                "summary": "Completed cross-surface workflow",
                "reason": "Both browser and desktop actions succeeded",
                "model": "mock-multi"
            }),
        ],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);

    // Bootstrap BOTH desktop and browser (matching DoAnythingHybridAgent).
    let d_attach = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"desktop.attach","with":{"screen":true}}"#.to_string()),
        },
        &registry,
    );
    assert_eq!(d_attach.exit_code, ExitCode::Success);
    let b_open = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(
                r#"{"use":"browser.open","with":{"url":"about:blank"}}"#.to_string(),
            ),
        },
        &registry,
    );
    assert_eq!(b_open.exit_code, ExitCode::Success);

    let mut req = base_act_request(
        &sessions_dir,
        &id,
        dir.path(),
        "Cross-surface browser + desktop",
    );
    req.screenshot = true;
    req.max_steps = 10;
    let resp = session::handle(
        req.with_options(ActOptions {
            hybrid: true,
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["status"], "done");

    let reqs = hook.requests();
    assert_eq!(reqs.len(), 5);
    // Turn 1: Chrome is on about:blank -> active_surface starts on desktop with other_surfaces.browser visible.
    assert_eq!(reqs[0]["params"]["snapshot"]["active_surface"], "desktop");
    assert_eq!(
        reqs[0]["params"]["snapshot"]["other_surfaces"]["browser"]["url"],
        "about:blank"
    );
    // Turn 2: After browser.open -> active_surface switches to browser with other_surfaces.desktop visible!
    assert_eq!(reqs[1]["params"]["snapshot"]["active_surface"], "browser");
    assert_eq!(
        reqs[1]["params"]["snapshot"]["url"],
        "http://127.0.0.1:9000/dashboard"
    );
    assert_eq!(
        reqs[1]["params"]["snapshot"]["other_surfaces"]["desktop"]["window_title"],
        "Ubuntu Desktop App"
    );
    assert_eq!(
        reqs[1]["params"]["snapshot"]["other_surfaces"]["desktop"]["windows"],
        json!(["LibreOffice Writer"])
    );
    // Turn 4: After desktop.focus_window -> active_surface switches back to desktop!
    assert_eq!(reqs[3]["params"]["snapshot"]["active_surface"], "desktop");
    assert_eq!(
        reqs[3]["params"]["snapshot"]["other_surfaces"]["browser"]["url"],
        "http://127.0.0.1:9000/dashboard"
    );

    let recorded = harness.recorded_args.lock().unwrap().clone();
    let b_click = recorded
        .iter()
        .find(|(name, _)| name == "browser.click")
        .expect("locate_click on browser surface must dispatch browser.click");
    assert_eq!(b_click.1["count"], 2);
    let d_drag = recorded
        .iter()
        .find(|(name, _)| name == "desktop.drag")
        .expect("locate_drag on desktop surface must dispatch desktop.drag");
    assert_eq!(d_drag.1["from"]["at"]["x"], 100);
    assert_eq!(d_drag.1["to"]["at"]["x"], 300);
    assert_eq!(d_drag.1["steps"], 12);
}

#[test]
fn verify_before_done_gate_rejects_mutating_shell_and_accepts_readonly_shell() {
    let dir = TempDir::new("verify-mutating-shell");
    let sessions_dir = dir.path().join("sessions");
    let (registry, _) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1280, 720);

    let hook = MockQueueHook::new(
        dir.path(),
        "mutating-shell-gate",
        &[
            json!({
                "status": "continue",
                "summary": "Write file via shell redirection",
                "action": { "kind": "step", "use": "shell.exec", "with": { "command": "echo data > /tmp/out.txt" } },
                "model": "mock-shell-gate"
            }),
            json!({
                "status": "done",
                "summary": "Premature done after mutating shell",
                "reason": "Wrote out.txt",
                "model": "mock-shell-gate"
            }),
            json!({
                "status": "continue",
                "summary": "Verify persisted content via read-only shell",
                "action": { "kind": "step", "use": "shell.exec", "with": { "command": "cat /tmp/out.txt 2>/dev/null" } },
                "model": "mock-shell-gate"
            }),
            json!({
                "status": "done",
                "summary": "Verified persisted output",
                "reason": "cat confirmed content",
                "model": "mock-shell-gate"
            }),
        ],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);

    let resp = session::handle(
        base_act_request(&sessions_dir, &id, dir.path(), "Write and verify via shell")
            .with_options(ActOptions {
                hybrid: true,
                verify_before_done: true,
                ..ActOptions::default()
            }),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["status"], "done");
    assert_eq!(resp.payload["verification_gate_triggered"], true);
    assert_eq!(resp.payload["model_calls"], 4);
    assert_eq!(resp.payload["steps_taken"], 2);
}

#[test]
fn rich_visual_actions_and_loop_watchdog_work_end_to_end() {
    let dir = TempDir::new("rich-visual-loop");
    let sessions_dir = dir.path().join("sessions");
    let (registry, harness) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1000, 500);

    let hook = MockQueueHook::new(
        dir.path(),
        "rich-visual",
        &[
            json!({
                "status": "continue",
                "summary": "Ctrl+Right click icon",
                "action": { "kind": "locate_click", "x": 500, "y": 500, "button": "right", "modifiers": ["ctrl"] },
                "model": "mock-rich"
            }),
            json!({
                "status": "continue",
                "summary": "Hover submenu",
                "action": { "kind": "locate_hover", "x": 200, "y": 400 },
                "model": "mock-rich"
            }),
            json!({
                "status": "continue",
                "summary": "Scroll panel",
                "action": { "kind": "locate_scroll", "x": 800, "y": 600, "delta_y": 240 },
                "model": "mock-rich"
            }),
            // Repeat identical action 3 times to trigger cursor-immune loop watchdog.
            json!({
                "status": "continue",
                "summary": "Click same button 1",
                "action": { "kind": "step", "use": "desktop.click", "with": { "name": "Stuck" } },
                "model": "mock-rich"
            }),
            json!({
                "status": "continue",
                "summary": "Click same button 2",
                "action": { "kind": "step", "use": "desktop.click", "with": { "name": "Stuck" } },
                "model": "mock-rich"
            }),
            json!({
                "status": "continue",
                "summary": "Click same button 3",
                "action": { "kind": "step", "use": "desktop.click", "with": { "name": "Stuck" } },
                "model": "mock-rich"
            }),
            json!({
                "status": "done",
                "summary": "Recovered after loop warning",
                "reason": "All visual steps executed",
                "model": "mock-rich"
            }),
        ],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);
    let attach = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"desktop.attach","with":{"screen":true}}"#.to_string()),
        },
        &registry,
    );
    assert_eq!(attach.exit_code, ExitCode::Success);

    let mut req = base_act_request(
        &sessions_dir,
        &id,
        dir.path(),
        "Exercise rich visual actions",
    );
    req.screenshot = true;
    req.coord_mode = Some(do_anything::session::model_hook::CoordMode::Norm1000);
    req.max_steps = 12;
    let resp = session::handle(
        req.with_options(ActOptions {
            hybrid: true,
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["loop_warnings"], 1);

    let recorded = harness.recorded_args.lock().unwrap().clone();
    let click = recorded
        .iter()
        .find(|(n, a)| n == "desktop.click" && a.get("button") == Some(&json!("right")))
        .expect("right click dispatched");
    assert_eq!(click.1["at"]["x"], 500);
    assert_eq!(click.1["at"]["y"], 250);
    assert_eq!(click.1["modifiers"], json!(["ctrl"]));

    let hover = recorded
        .iter()
        .find(|(n, _)| n == "desktop.hover")
        .expect("hover dispatched");
    assert_eq!(hover.1["at"]["x"], 200);
    assert_eq!(hover.1["at"]["y"], 200);

    let scroll = recorded
        .iter()
        .find(|(n, _)| n == "desktop.scroll")
        .expect("scroll dispatched");
    assert_eq!(scroll.1["at"]["x"], 800);
    assert_eq!(scroll.1["at"]["y"], 300);
    assert_eq!(scroll.1["delta_y"], 240.0);

    let reqs = hook.requests();
    let last_hist = reqs[6]["params"]["history"].as_array().expect("history");
    assert_eq!(last_hist.last().expect("entry")["loop_detected"], true);
}

#[test]
fn desktop_som_and_skydive_shell_streak_fast_path_work_end_to_end() {
    let dir = TempDir::new("som-and-fastpath");
    let sessions_dir = dir.path().join("sessions");
    let (registry, harness) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1000, 600);

    // 1. Desktop `--som` captures marks on the active desktop surface and decodes `som_id: 1`
    //    to the exact center `(240, 120)` of badge 1.
    let som_hook = MockQueueHook::new(
        dir.path(),
        "desktop-som",
        &[
            json!({
                "status": "continue",
                "summary": "Click SoM badge 1 on desktop",
                "action": { "kind": "locate_click", "som_id": 1 },
                "model": "mock-som"
            }),
            json!({
                "status": "done",
                "summary": "Clicked SoM badge",
                "reason": "badge 1 clicked",
                "model": "mock-som"
            }),
        ],
    );
    let som_id = start_session_with_hook(&sessions_dir, &registry, &som_hook.spec);
    let attach = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: som_id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"desktop.attach","with":{"screen":true}}"#.to_string()),
        },
        &registry,
    );
    assert_eq!(attach.exit_code, ExitCode::Success);

    let mut som_req = base_act_request(&sessions_dir, &som_id, dir.path(), "Click badge 1");
    som_req.som = true;
    let som_resp = session::handle(
        som_req.with_options(ActOptions {
            hybrid: true,
            allow_unmasked: true,
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(
        som_resp.exit_code,
        ExitCode::Success,
        "{}",
        som_resp.payload
    );
    let som_reqs = som_hook.requests();
    assert_eq!(som_reqs[0]["params"]["som_marks"][0]["id"], 1);
    assert_eq!(som_reqs[0]["params"]["som_marks"][0]["label"], "Save");
    assert_eq!(
        harness.click_points.lock().unwrap().as_slice(),
        &[(240.0, 120.0)]
    );

    // 2. Skydive adaptive visual fast-path:
    //    Turn 1 (has screenshot) -> shell.exec #1
    //    Turn 2 (still has screenshot after 1-step shell lookup) -> shell.exec #2
    //    Turn 3 (2+ consecutive non-GUI shell turns -> screenshot deferred!) -> shell.exec #3 launching GUI `gimp`
    //    Turn 4 (GUI launcher resets fast-path -> screenshot immediately re-attached!) -> done
    let fp_hook = MockQueueHook::new(
        dir.path(),
        "skydive-fastpath",
        &[
            json!({
                "status": "continue",
                "summary": "Inspect files",
                "action": { "kind": "step", "use": "shell.exec", "with": { "command": "ls /tmp" } },
                "model": "mock-fp"
            }),
            json!({
                "status": "continue",
                "summary": "Transform CSV",
                "action": { "kind": "step", "use": "shell.exec", "with": { "command": "python3 -c 'print(1)'" } },
                "model": "mock-fp"
            }),
            json!({
                "status": "continue",
                "summary": "Open image in GIMP GUI",
                "action": { "kind": "step", "use": "shell.exec", "with": { "command": "gimp /tmp/logo.png &" } },
                "model": "mock-fp"
            }),
            json!({
                "status": "done",
                "summary": "Verified GUI screenshot refreshed",
                "reason": "fast-path deferred turn 3 and refreshed turn 4",
                "model": "mock-fp"
            }),
        ],
    );
    let fp_id = start_session_with_hook(&sessions_dir, &registry, &fp_hook.spec);
    let attach2 = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: fp_id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"desktop.attach","with":{"screen":true}}"#.to_string()),
        },
        &registry,
    );
    assert_eq!(attach2.exit_code, ExitCode::Success);

    let mut fp_req = base_act_request(
        &sessions_dir,
        &fp_id,
        dir.path(),
        "Run shell streak then open GIMP",
    );
    fp_req.screenshot = true;
    let fp_resp = session::handle(
        fp_req.with_options(ActOptions {
            hybrid: true,
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(fp_resp.exit_code, ExitCode::Success, "{}", fp_resp.payload);
    assert_eq!(fp_resp.payload["visual_fast_path_skips"], 1);
    let fp_reqs = fp_hook.requests();
    assert_eq!(fp_reqs.len(), 4);
    assert!(
        fp_reqs[0]["params"].get("image_base64").is_some(),
        "turn 1 must include screenshot"
    );
    assert!(
        fp_reqs[1]["params"].get("image_base64").is_some(),
        "turn 2 must preserve screenshot after 1-step shell"
    );
    assert!(
        fp_reqs[2]["params"].get("image_base64").is_none(),
        "turn 3 must defer screenshot on shell streak"
    );
    assert!(
        fp_reqs[3]["params"].get("image_base64").is_some(),
        "turn 4 must refresh screenshot after GUI launcher"
    );
}

#[test]
fn cyclic_chunk_loop_watchdog_warns_after_three_repetitions() {
    let dir = TempDir::new("cyclic-chunk-loop");
    let sessions_dir = dir.path().join("sessions");
    let (registry, _harness) = build_hybrid_test_registry(dir.path(), vec![1, 2, 3], 1000, 500);
    let repeated_chunk = json!({
        "status": "continue",
        "summary": "Fill form and submit",
        "actions": [
            { "kind": "step", "use": "desktop.type", "with": { "name": "Username", "text": "analyst" } },
            { "kind": "step", "use": "desktop.type", "with": { "name": "Password", "text": "demo" } },
            { "kind": "step", "use": "desktop.click", "with": { "name": "Sign In" } }
        ],
        "model": "mock-cycle"
    });
    let hook = MockQueueHook::new(
        dir.path(),
        "cyclic-chunk",
        &[
            repeated_chunk.clone(),
            repeated_chunk.clone(),
            repeated_chunk,
            json!({
                "status": "done",
                "summary": "Broke out of 3-step cycle after warning",
                "reason": "Loop watchdog surfaced cyclic warning",
                "model": "mock-cycle"
            }),
        ],
    );
    let id = start_session_with_hook(&sessions_dir, &registry, &hook.spec);
    let attach = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(r#"{"use":"desktop.attach","with":{"screen":true}}"#.to_string()),
        },
        &registry,
    );
    assert_eq!(attach.exit_code, ExitCode::Success);

    let mut req = base_act_request(&sessions_dir, &id, dir.path(), "Sign in to portal");
    req.max_steps = 8;
    let resp = session::handle(
        req.with_options(ActOptions {
            hybrid: true,
            ..ActOptions::default()
        }),
        &registry,
    );
    assert_eq!(resp.exit_code, ExitCode::Success, "{}", resp.payload);
    assert_eq!(resp.payload["loop_warnings"], 1);

    let reqs = hook.requests();
    assert_eq!(reqs.len(), 4);
    let hist = reqs[3]["params"]["history"].as_array().expect("history");
    let last_entry = hist.last().expect("third chunk entry");
    assert_eq!(last_entry["loop_detected"], true);
    let note = last_entry["note"].as_str().unwrap_or("");
    assert!(
        note.contains("Cyclic loop detected")
            && note.contains("3-step")
            && note.contains("desktop.type -> desktop.type -> desktop.click"),
        "expected 3-step cycle note, got: {note}"
    );
}
