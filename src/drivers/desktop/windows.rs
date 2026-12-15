//! Windows UI Automation backend (`#[cfg(windows)]`) for `desktop.*`.
//!
//! Runs all COM/UIA calls inside a dedicated `COINIT_MULTITHREADED` worker
//! thread (`std::thread::spawn` + `mpsc::sync_channel`) so [`DesktopBackend`]
//! stays safely `Send` with zero `unsafe` in this crate and no `UIElement`
//! crosses thread boundaries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::BufWriter;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use uiautomation::UIAutomation;
use uiautomation::core::{UICacheRequest, UIElement};
use uiautomation::inputs::Keyboard;
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UILegacyIAccessiblePattern, UIPatternType,
    UISelectionItemPattern, UITogglePattern, UIValuePattern, UIWindowPattern,
};
use uiautomation::types::{
    ControlType, ElementMode, Handle, Point, Rect, TreeScope, UIProperty, WindowVisualState,
};
use uiautomation::variants::Value as UiaValue;
use winsafe::prelude::Handle as _;
use winsafe::{
    FILETIME, HPROCESS, HWND, HwKbMouse, KEYBDINPUT, MOUSEINPUT, co, guard::CloseHandleGuard,
};

use crate::core::paths;
use crate::core::registry::StepError;
use crate::core::session::{Evidence, MaskedViewportCapture, SynthesizedTarget};

use super::{
    AttachArgs, ClickButton, DesktopLocator, DesktopModifier, DesktopPoint, DesktopRole,
    DragButton, FocusWindowArgs, LaunchArgs, ListWindowsArgs, LocatorFilter, ResolvedDragEndpoint,
    ResolvedDragPoint, WaitState,
};

const E_ACCESSDENIED_HRESULT: i32 = 0x8007_0005_u32 as i32;
const UIA_E_ELEMENTNOTAVAILABLE_HRESULT: i32 = 0x8004_0201_u32 as i32;
const ERROR_INVALID_WINDOW_HANDLE_HRESULT: i32 = 0x8007_0578_u32 as i32;
const E_INVALIDARG_HRESULT: i32 = 0x8007_0057_u32 as i32;

const MAX_COLLECTED_NODES: usize = 4_000;
const DEFAULT_SNAPSHOT_MAX_DEPTH: usize = 8;
const DEFAULT_SNAPSHOT_MAX_NODES: usize = 250;
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MODAL_POLL_INTERVAL: Duration = Duration::from_millis(150);
const DISCOVERY_SLICE_TIMEOUT: Duration = Duration::from_millis(1_200);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const INTERNAL_UIA_INVOKE_ENV: &str = "DA_INTERNAL_UIA_INVOKE";
const INTERNAL_UIA_INVOKE_ARG: &str = "__da-win-uia-invoke";

static DPI_INIT: Once = Once::new();
static DESKTOP_INPUT_LOCK: Mutex<()> = Mutex::new(());
static INTERNAL_UIA_INVOKE_ENABLED: AtomicBool = AtomicBool::new(false);

pub(super) fn enable_internal_uia_invoke_helper() {
    INTERNAL_UIA_INVOKE_ENABLED.store(true, Ordering::Relaxed);
}

fn is_internal_uia_invoke_helper_enabled() -> bool {
    INTERNAL_UIA_INVOKE_ENABLED.load(Ordering::Relaxed)
}

/// Fast-path internal helper executed only when `da` spawns itself to invoke a
/// Win32/WinForms button HWND in an isolated process. If the button opens a
/// modal dialog (`ShowDialog` / `MessageBox`), terminating this short-lived
/// helper process tears down the COM/ALPC call immediately instead of locking
/// the target app's UIA provider for 60 seconds.
pub(super) fn maybe_run_internal_uia_invoke() -> Option<u8> {
    if std::env::var_os(INTERNAL_UIA_INVOKE_ENV).as_deref() != Some(OsStr::new("1")) {
        return None;
    }
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 || args[1] != INTERNAL_UIA_INVOKE_ARG {
        return None;
    }
    let Ok(btn_hwnd) = args[2].parse::<isize>() else {
        return Some(3);
    };
    let Ok(expected_pid) = args[3].parse::<u32>() else {
        return Some(3);
    };
    if btn_hwnd == 0 || expected_pid == 0 {
        return Some(3);
    }

    let Ok(automation) = UIAutomation::new() else {
        return Some(3);
    };
    let Ok(el) = automation.element_from_handle(Handle::from(btn_hwnd)) else {
        return Some(3);
    };
    if let Ok(actual_pid) = el.get_process_id()
        && actual_pid != expected_pid
    {
        return Some(3);
    }
    if let Ok(invoke) = el.get_pattern::<UIInvokePattern>() {
        return match invoke.invoke() {
            Ok(()) => Some(0),
            Err(err)
                if matches!(
                    err.code(),
                    UIA_E_ELEMENTNOTAVAILABLE_HRESULT | ERROR_INVALID_WINDOW_HANDLE_HRESULT
                ) =>
            {
                Some(0)
            }
            Err(_) => Some(3),
        };
    }
    if let Ok(legacy) = el.get_pattern::<UILegacyIAccessiblePattern>() {
        return match legacy.do_default_action() {
            Ok(()) => Some(0),
            Err(err)
                if matches!(
                    err.code(),
                    UIA_E_ELEMENTNOTAVAILABLE_HRESULT | ERROR_INVALID_WINDOW_HANDLE_HRESULT
                ) =>
            {
                Some(0)
            }
            Err(_) => Some(3),
        };
    }
    Some(2)
}

type WorkerJob = Box<dyn FnOnce(&WorkerCtx) + Send>;

struct WorkerCtx {
    automation: UIAutomation,
}

struct MtaWorker {
    tx: Option<mpsc::SyncSender<WorkerJob>>,
    join: Option<JoinHandle<()>>,
    /// Set when a COM call exceeded its deadline or triggered a modal dialog
    /// whose nested Win32 loop keeps the old thread blocked until dismissed.
    /// Detached workers are not joined on `Drop` so callers never stall on exit.
    detached: bool,
}

impl MtaWorker {
    fn new() -> Result<Self, String> {
        // Align UIA, GDI capture, and SendInput coordinate spaces to physical
        // per-monitor pixels once before creating UIAutomation COM objects.
        DPI_INIT.call_once(|| {
            let _ = win_screenshot::capture::capture_window(0);
        });

        let (tx, rx) = mpsc::sync_channel::<WorkerJob>(16);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let join = thread::Builder::new()
            .name("da-desktop-uia-mta".to_string())
            .spawn(move || {
                let automation = match UIAutomation::new() {
                    Ok(auto) => {
                        let _ = init_tx.send(Ok(()));
                        auto
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(format!(
                            "failed to initialize Windows UI Automation MTA worker: {err}"
                        )));
                        return;
                    }
                };
                let ctx = WorkerCtx { automation };
                while let Ok(job) = rx.recv() {
                    job(&ctx);
                }
            })
            .map_err(|err| format!("failed to spawn desktop UIA worker thread: {err}"))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx: Some(tx),
                join: Some(join),
                detached: false,
            }),
            Ok(Err(msg)) => {
                let _ = join.join();
                Err(msg)
            }
            Err(err) => {
                let _ = join.join();
                Err(format!("desktop UIA worker exited before ready: {err}"))
            }
        }
    }

    fn dispatch<R, F>(&self, f: F) -> Result<mpsc::Receiver<R>, StepError>
    where
        R: Send + 'static,
        F: FnOnce(&WorkerCtx) -> R + Send + 'static,
    {
        let tx = self.tx.as_ref().ok_or_else(|| {
            StepError::Environment("desktop UIA worker is already closed".to_string())
        })?;
        let (res_tx, res_rx) = mpsc::sync_channel::<R>(1);
        tx.send(Box::new(move |ctx| {
            let out = f(ctx);
            let _ = res_tx.send(out);
        }))
        .map_err(|_| {
            StepError::Environment("desktop UIA worker channel closed unexpectedly".to_string())
        })?;
        Ok(res_rx)
    }

    fn exec<R, F>(&self, f: F) -> Result<R, StepError>
    where
        R: Send + 'static,
        F: FnOnce(&WorkerCtx) -> R + Send + 'static,
    {
        let res_rx = self.dispatch(f)?;
        res_rx.recv().map_err(|_| {
            StepError::Environment("desktop UIA worker dropped task without response".to_string())
        })
    }

    fn detach_and_install(&mut self, replacement: Self) {
        self.detached = true;
        *self = replacement;
    }

    fn detach_and_replace(&mut self) -> Result<(), StepError> {
        let replacement = Self::new().map_err(StepError::Environment)?;
        self.detach_and_install(replacement);
        Ok(())
    }
}

impl Drop for MtaWorker {
    fn drop(&mut self) {
        self.tx.take();
        if !self.detached
            && let Some(join) = self.join.take()
        {
            let _ = join.join();
        }
    }
}

struct DesktopInputGuard {
    _thread_guard: MutexGuard<'static, ()>,
    _file_guard: File,
}

fn acquire_desktop_input_lock(timeout_ms: u64) -> Result<DesktopInputGuard, StepError> {
    let thread_guard = DESKTOP_INPUT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let lock_path = std::env::temp_dir().join("do-anything-desktop-input.lock");
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(&lock_path)
        {
            Ok(file_guard) => {
                return Ok(DesktopInputGuard {
                    _thread_guard: thread_guard,
                    _file_guard: file_guard,
                });
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(StepError::Timeout(format!(
                        "timed out after {timeout_ms}ms acquiring exclusive desktop input lock: {err}"
                    )));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRef {
    runtime_id: Vec<i32>,
    #[serde(default)]
    locator: Option<Value>,
    #[serde(default)]
    fragile: bool,
}

fn win_default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedHandle {
    pid: u32,
    hwnd: isize,
    owned_launch: bool,
    /// Originally launched PID when `owned_launch` is true so `desktop.focus_window`
    /// switching active windows never misattributes teardown ownership to another process.
    #[serde(default)]
    owned_pid: Option<u32>,
    /// Full-screen desktop mode enabled via `desktop.attach { screen: true }`.
    #[serde(default)]
    screen_mode: bool,
    /// Opt-in input masking setting; defaults to `true`.
    #[serde(default = "win_default_true")]
    mask_inputs: bool,
    /// Kernel creation timestamp in 100ns UTC `FILETIME` ticks (`StartTime.ToFileTimeUtc()`).
    /// Required (`Some(> 0)`) when `owned_launch` is `true` so `reattach`, `close`, and
    /// `dispose_handle` never interact with or terminate an unrelated process after PID reuse.
    #[serde(default)]
    process_start_filetime: Option<i64>,
    /// Set when `desktop.launch` attached to a window hosted by a shared Windows
    /// system broker (such as `ApplicationFrameHost.exe`) where teardown must close
    /// only this HWND via UIA rather than terminating the shared host PID.
    #[serde(default)]
    close_window_only: bool,
    #[serde(default)]
    local_only_reason: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    refs: BTreeMap<String, StoredRef>,
}

/// Pure `Send` metadata describing one cached node in a desktop window tree.
#[derive(Debug, Clone)]
struct NodeData {
    index: usize,
    parent: Option<usize>,
    depth: usize,
    subtree_end: usize,
    runtime_id: Vec<i32>,
    role: DesktopRole,
    name: String,
    automation_id: Option<String>,
    class_name: String,
    value: Option<String>,
    enabled: bool,
    offscreen: bool,
    is_password: bool,
    native_hwnd: isize,
    screen_rect: (i32, i32, i32, i32),
    bounds: BoundsRect,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct BoundsRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Debug, Clone)]
struct TreeData {
    win_left: i32,
    win_top: i32,
    win_width: u32,
    win_height: u32,
    title: String,
    nodes: Vec<NodeData>,
    truncated: bool,
}

struct LiveTree {
    data: TreeData,
    elements: Vec<UIElement>,
}

/// Native Windows UI Automation backend managing one target desktop window or full screen.
pub struct DesktopBackend {
    worker: MtaWorker,
    child: Option<Child>,
    pid: u32,
    hwnd: isize,
    owned_launch: bool,
    owned_pid: Option<u32>,
    screen_mode: bool,
    mask_inputs: bool,
    process_start_filetime: Option<i64>,
    close_window_only: bool,
    detached: bool,
    local_only_reason: Option<String>,
    title: String,
    refs: BTreeMap<String, StoredRef>,
    last_step_meta: Option<Value>,
    last_target_bounds: Option<Value>,
}

impl DesktopBackend {
    /// Launches an executable and waits for its main visible top-level window.
    pub fn launch(
        args: &LaunchArgs,
        base_dir: &Path,
        interactive: bool,
    ) -> Result<(Self, Value), StepError> {
        let worker = MtaWorker::new().map_err(StepError::Environment)?;

        let command_path = resolve_command(&args.command, base_dir);
        let resolved_cwd = args.cwd.as_deref().map(|cwd| {
            let cwd_path = Path::new(cwd);
            if cwd_path.is_absolute() {
                cwd_path.to_path_buf()
            } else {
                base_dir.join(cwd_path)
            }
        });

        let pre_launch_hwnds = enumerate_top_level_hwnds();
        let launch_epoch_secs = current_unix_secs();

        let (mut child, pid, process_start_filetime) = if interactive {
            let (pid, start_filetime) = spawn_detached_via_powershell(
                &command_path,
                &args.args,
                resolved_cwd.as_deref(),
                &args.env,
            )
            .map_err(|err| {
                StepError::Environment(format!(
                    "failed to launch detached desktop command `{}`: {err}",
                    args.command
                ))
            })?;
            (None, pid, Some(start_filetime))
        } else {
            let spawned = spawn_direct(
                &command_path,
                &args.args,
                resolved_cwd.as_deref(),
                &args.env,
                &args.command,
            )?;
            let pid = spawned.id();
            (Some(spawned), pid, None)
        };

        let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);
        let title_filter = args.window_title_contains.clone();
        let mut launcher_exited_cleanly = false;

        loop {
            if !launcher_exited_cleanly {
                if let Some(c) = &mut child {
                    if let Ok(Some(status)) = c.try_wait() {
                        let has_descendants = has_living_descendants(pid, launch_epoch_secs);
                        match decide_launcher_exit_policy(
                            status.success(),
                            title_filter.is_some(),
                            has_descendants,
                        ) {
                            LaunchExitPolicy::KeepWaiting => {
                                launcher_exited_cleanly = true;
                            }
                            LaunchExitPolicy::FailFast => {
                                return Err(StepError::Environment(format!(
                                    "desktop application `{}` (PID {pid}) exited with {status} before opening a window",
                                    args.command
                                )));
                            }
                        }
                    }
                } else if !is_pid_running(pid) {
                    let has_descendants = has_living_descendants(pid, launch_epoch_secs);
                    match decide_launcher_exit_policy(true, title_filter.is_some(), has_descendants)
                    {
                        LaunchExitPolicy::KeepWaiting => {
                            launcher_exited_cleanly = true;
                        }
                        LaunchExitPolicy::FailFast => {
                            return Err(StepError::Environment(format!(
                                "desktop application `{}` (PID {pid}) exited before opening a window",
                                args.command
                            )));
                        }
                    }
                }
            }

            let filter_clone = title_filter.clone();
            let pre_launch_clone = pre_launch_hwnds.clone();
            let found = worker.exec(move |ctx| {
                find_launch_window(
                    &ctx.automation,
                    pid,
                    filter_clone.as_deref(),
                    &pre_launch_clone,
                    launch_epoch_secs,
                )
            })?;

            match found {
                Ok(Some(win)) => {
                    let (final_child, final_owned, final_start_filetime, close_window_only) =
                        if win.pid == pid {
                            (child, true, process_start_filetime, false)
                        } else {
                            let exe_map = pid_executable_map_for_pids(&[win.pid]);
                            let shared_host = exe_map
                                .get(&win.pid)
                                .is_some_and(|exe| is_shared_windows_host_exe(exe));
                            if shared_host {
                                (None, false, None, true)
                            } else {
                                let actual_ft = query_exact_process_start_filetime(win.pid).ok();
                                (None, actual_ft.is_some(), actual_ft, false)
                            }
                        };

                    let result = json!({
                        "pid": win.pid,
                        "hwnd": win.hwnd,
                        "title": win.title,
                        "window": { "width": win.width, "height": win.height },
                        "viewport": { "width": win.width, "height": win.height },
                        "owned": final_owned || close_window_only,
                    });
                    let backend = Self {
                        worker,
                        child: final_child,
                        pid: win.pid,
                        hwnd: win.hwnd,
                        owned_launch: final_owned,
                        owned_pid: final_owned.then_some(win.pid),
                        screen_mode: false,
                        mask_inputs: true,
                        process_start_filetime: final_start_filetime,
                        close_window_only,
                        detached: false,
                        local_only_reason: None,
                        title: win.title,
                        refs: BTreeMap::new(),
                        last_step_meta: None,
                        last_target_bounds: None,
                    };
                    return Ok((backend, result));
                }
                Ok(None) => {}
                Err(err) => {
                    terminate_pid_or_child(child.as_mut(), pid, process_start_filetime);
                    return Err(err);
                }
            }

            if Instant::now() >= deadline {
                terminate_pid_or_child(child.as_mut(), pid, process_start_filetime);
                return Err(StepError::Timeout(format!(
                    "timed out after {}ms waiting for main window of `{}` (PID {pid})",
                    args.timeout_ms, args.command
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Attaches to an already-running top-level window or full desktop screen without owning its lifetime.
    pub fn attach(args: &AttachArgs) -> Result<(Self, Value), StepError> {
        let worker = MtaWorker::new().map_err(StepError::Environment)?;

        if args.screen {
            let (sx, sy, sw, sh) = virtual_screen_bounds();
            let title = "Desktop Screen".to_string();
            let reason = "desktop.attach connected to full local desktop screen; pre-existing local desktop state is not managed by `da`".to_string();
            let result = json!({
                "pid": 0,
                "hwnd": 0,
                "title": title,
                "bounds": { "x": sx, "y": sy, "width": sw, "height": sh },
                "window": { "width": sw, "height": sh },
                "viewport": { "width": sw, "height": sh },
                "screen": true,
                "mask_inputs": args.mask_inputs,
                "owned": false,
                "local_only": true,
            });
            let backend = Self {
                worker,
                child: None,
                pid: 0,
                hwnd: 0,
                owned_launch: false,
                owned_pid: None,
                screen_mode: true,
                mask_inputs: args.mask_inputs,
                process_start_filetime: None,
                close_window_only: false,
                detached: false,
                local_only_reason: Some(reason),
                title,
                refs: BTreeMap::new(),
                last_step_meta: None,
                last_target_bounds: None,
            };
            return Ok((backend, result));
        }

        let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);

        loop {
            let pid_filter = args.pid;
            let exe_filter = args.executable.clone();
            let title_filter = args.title_contains.clone();

            let found = worker.exec(move |ctx| {
                find_top_level_window(
                    &ctx.automation,
                    pid_filter,
                    None,
                    exe_filter.as_deref(),
                    title_filter.as_deref(),
                )
            })?;

            if let Some(win) = found? {
                let reason = format!(
                    "desktop.attach connected to existing window \"{}\" (PID {}); pre-existing local desktop state is not managed by `da`",
                    win.title, win.pid
                );
                let result = json!({
                    "pid": win.pid,
                    "hwnd": win.hwnd,
                    "title": win.title,
                    "window": { "width": win.width, "height": win.height },
                    "viewport": { "width": win.width, "height": win.height },
                    "screen": false,
                    "mask_inputs": args.mask_inputs,
                    "owned": false,
                    "local_only": true,
                });
                let backend = Self {
                    worker,
                    child: None,
                    pid: win.pid,
                    hwnd: win.hwnd,
                    owned_launch: false,
                    owned_pid: None,
                    screen_mode: false,
                    mask_inputs: args.mask_inputs,
                    process_start_filetime: None,
                    close_window_only: false,
                    detached: false,
                    local_only_reason: Some(reason),
                    title: win.title,
                    refs: BTreeMap::new(),
                    last_step_meta: None,
                    last_target_bounds: None,
                };
                return Ok((backend, result));
            }

            if Instant::now() >= deadline {
                return Err(StepError::Timeout(format!(
                    "timed out after {}ms waiting for desktop window matching attach criteria",
                    args.timeout_ms
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Reconstructs a `DesktopBackend` from persisted interactive session handle state.
    pub fn reattach(handle: &Value) -> Result<Self, String> {
        let parsed: PersistedHandle = serde_json::from_value(handle.clone())
            .map_err(|err| format!("invalid persisted desktop session handle: {err}"))?;

        if parsed.screen_mode {
            let worker = MtaWorker::new()?;
            let mut pid = parsed.pid;
            let mut hwnd = parsed.hwnd;
            if hwnd != 0 && pid != 0 {
                let alive = worker
                    .exec(move |ctx| ensure_window_alive(&ctx.automation, hwnd, pid, None).is_ok())
                    .unwrap_or(false);
                if !alive {
                    pid = 0;
                    hwnd = 0;
                }
            }
            return Ok(Self {
                worker,
                child: None,
                pid,
                hwnd,
                owned_launch: false,
                owned_pid: None,
                screen_mode: true,
                mask_inputs: parsed.mask_inputs,
                process_start_filetime: None,
                close_window_only: false,
                detached: false,
                local_only_reason: parsed.local_only_reason,
                title: if parsed.title.is_empty() {
                    "Desktop Screen".to_string()
                } else {
                    parsed.title
                },
                refs: parsed.refs,
                last_step_meta: None,
                last_target_bounds: None,
            });
        }

        if parsed.pid == 0 {
            return Err(
                "invalid persisted desktop session handle: `pid` must be non-zero".to_string(),
            );
        }
        let owned_pid = parsed.owned_pid.unwrap_or(parsed.pid);
        if parsed.owned_launch {
            let expected_ticks =
                validate_owned_start_filetime(owned_pid, parsed.process_start_filetime)?;
            let mut probe = probe_windows_process_identity;
            let mut sleep = thread::sleep;
            match settle_process_identity_with(owned_pid, expected_ticks, &mut probe, &mut sleep) {
                ProcessIdentityMatch::Matches => {}
                ProcessIdentityMatch::NotRunning | ProcessIdentityMatch::Reused => {
                    return Err(format!(
                        "desktop window closed: target process (PID {owned_pid}) is no longer active"
                    ));
                }
                ProcessIdentityMatch::Unknown => {
                    return Err(format!(
                        "could not verify process identity for owned desktop session PID {owned_pid}"
                    ));
                }
            }
        }

        let worker = MtaWorker::new()?;

        let pid = parsed.pid;
        let hwnd = parsed.hwnd;
        let alive = worker
            .exec(move |ctx| ensure_window_alive(&ctx.automation, hwnd, pid, None).map(|_| ()))
            .map_err(|err| step_error_message(&err).to_string())?;
        if let Err(err) = alive {
            return Err(step_error_message(&err).to_string());
        }

        Ok(Self {
            worker,
            child: None,
            pid,
            hwnd,
            owned_launch: parsed.owned_launch,
            owned_pid: parsed.owned_launch.then_some(owned_pid),
            screen_mode: false,
            mask_inputs: parsed.mask_inputs,
            process_start_filetime: parsed.process_start_filetime,
            close_window_only: parsed.close_window_only,
            detached: false,
            local_only_reason: parsed.local_only_reason,
            title: parsed.title,
            refs: parsed.refs,
            last_step_meta: None,
            last_target_bounds: None,
        })
    }

    /// Disposes a persisted desktop handle, terminating only verified owned launched processes.
    pub fn dispose_handle(handle: &Value) -> Result<(), String> {
        let parsed: PersistedHandle = serde_json::from_value(handle.clone())
            .map_err(|err| format!("invalid persisted desktop session handle: {err}"))?;
        if parsed.owned_launch {
            let owned_pid = parsed.owned_pid.unwrap_or(parsed.pid);
            terminate_owned_detached_pid(owned_pid, parsed.process_start_filetime)?;
        } else if parsed.close_window_only && parsed.hwnd != 0 && parsed.pid != 0 {
            let _ = close_window_via_uia_oneshot(parsed.hwnd, parsed.pid);
        }
        Ok(())
    }

    pub fn local_only_reason(&self) -> Option<String> {
        self.local_only_reason.clone()
    }

    pub fn mask_inputs(&self) -> bool {
        self.mask_inputs
    }

    pub fn set_mask_inputs(&mut self, mask_inputs: bool) {
        self.mask_inputs = mask_inputs;
    }

    pub fn detach(&mut self) -> Result<Option<Value>, String> {
        let mut owned_launch = self.owned_launch;
        let owned_pid = self.owned_pid.unwrap_or(self.pid);
        if owned_launch && self.process_start_filetime.is_none() {
            if let Some(child) = &mut self.child
                && child.try_wait().map_err(|e| e.to_string())?.is_some()
            {
                owned_launch = false;
                self.owned_launch = false;
            } else {
                // `self.child` (if present) still holds an open Win32 process HANDLE here,
                // so `owned_pid` cannot be recycled before its creation FILETIME is read.
                self.process_start_filetime = Some(query_exact_process_start_filetime(owned_pid)?);
            }
        }
        let handle = PersistedHandle {
            pid: self.pid,
            hwnd: self.hwnd,
            owned_launch,
            owned_pid: owned_launch.then_some(owned_pid),
            screen_mode: self.screen_mode,
            mask_inputs: self.mask_inputs,
            process_start_filetime: self.process_start_filetime,
            close_window_only: self.close_window_only,
            local_only_reason: self.local_only_reason.clone(),
            title: self.title.clone(),
            refs: self.refs.clone(),
        };
        // Detach relinquishes ownership of the process so `Drop` will not
        // kill a persisted `da session` process between CLI commands.
        self.detached = true;
        self.child.take();
        serde_json::to_value(handle)
            .map(Some)
            .map_err(|err| format!("failed to serialize desktop session handle: {err}"))
    }

    pub fn close(&mut self) -> Result<(), String> {
        self.detached = true;
        if self.owned_launch {
            let owned_pid = self.owned_pid.unwrap_or(self.pid);
            if let Some(mut child) = self.child.take() {
                terminate_owned_child(&mut child, owned_pid)?;
            } else {
                terminate_owned_detached_pid(owned_pid, self.process_start_filetime)?;
            }
        } else if self.close_window_only {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let _ = self
                .worker
                .exec(move |ctx| close_window_via_uia(&ctx.automation, hwnd, pid));
        }
        Ok(())
    }

    pub fn take_step_metadata(&mut self) -> Option<Value> {
        self.last_step_meta.take()
    }

    pub fn take_target_bounds(&mut self) -> Option<Value> {
        self.last_target_bounds.take()
    }

    // Matches the cross-platform DesktopBackend::click signature shared by all backends.
    #[allow(clippy::too_many_arguments)]
    pub fn click(
        &mut self,
        target: Option<&DesktopLocator>,
        at: Option<&DesktopPoint>,
        ref_id: Option<&str>,
        button: ClickButton,
        modifiers: &[DesktopModifier],
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        if let Some(point) = at {
            return self.click_at(point, button, modifiers, timeout_ms, interactive);
        }

        let target_clone = target.cloned();
        let ref_clone = ref_id.map(str::to_string);
        let refs_clone = self.refs.clone();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let semantic_allowed = button == ClickButton::Left && modifiers.is_empty();

        loop {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();
            let t = target_clone.clone();
            let r = ref_clone.clone();
            let refs = refs_clone.clone();
            let before_hwnds = enumerate_top_level_hwnds();
            let (found_tx, found_rx) = mpsc::sync_channel::<(TreeData, NodeData)>(1);

            let use_isolated_helper =
                semantic_allowed && !screen_mode && is_internal_uia_invoke_helper_enabled();
            let res_rx = self.worker.dispatch(move |ctx| {
                let live =
                    collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)?;
                let Some(idx) = resolve_node_in_tree(&live.data, t.as_ref(), r.as_deref(), &refs)?
                else {
                    return Ok(ClickJobOutcome::NotFound);
                };
                let node = live.data.nodes[idx].clone();
                if !node.enabled {
                    return Ok(ClickJobOutcome::Disabled(node));
                }
                if use_isolated_helper
                    && node.native_hwnd != 0
                    && matches!(node.role, DesktopRole::Button | DesktopRole::SplitButton)
                {
                    return Ok(ClickJobOutcome::NeedsIsolatedInvoke {
                        tree: live.data,
                        node,
                    });
                }
                if semantic_allowed && idx < live.elements.len() {
                    // Notify the caller right before `try_pattern_click` so it can
                    // detect modal dialogs (`ShowDialog` / `MessageBox`) whose nested
                    // Win32 message loop blocks synchronous `UIInvokePattern::invoke()`.
                    let _ = found_tx.send((live.data.clone(), node.clone()));
                    let clicked_via_pattern =
                        try_pattern_click(&live.elements[idx], node.role).unwrap_or(false);
                    Ok(ClickJobOutcome::Resolved {
                        tree: live.data,
                        node,
                        clicked_via_pattern,
                    })
                } else {
                    Ok(ClickJobOutcome::Resolved {
                        tree: live.data,
                        node,
                        clicked_via_pattern: false,
                    })
                }
            })?;

            let outcome = self.await_click_job(
                res_rx,
                found_rx,
                before_hwnds.clone(),
                pid,
                ref_id,
                timeout_ms,
                deadline,
            )?;

            match outcome {
                ClickJobOutcome::NeedsIsolatedInvoke {
                    tree: tree_data,
                    node,
                } => {
                    // For unobstructed on-screen native buttons on the primary
                    // monitor, prefer asynchronous mouse input first so buttons
                    // whose click handler opens `ShowDialog` / `MessageBox` never
                    // lock Windows's UIA server (which can block for minutes on
                    // Windows Server 2022/2025). On off-screen, occluded,
                    // multi-monitor, or non-input desktops, fall back cleanly to
                    // the isolated UIA invoke helper.
                    let mut clicked_via_pattern =
                        self.try_onscreen_button_mouse_click(hwnd, pid, &node, timeout_ms)?;
                    if !clicked_via_pattern {
                        clicked_via_pattern = invoke_button_via_isolated_helper(
                            node.native_hwnd,
                            pid,
                            &before_hwnds,
                            timeout_ms,
                            deadline,
                        )?;
                    }
                    return self.finish_click_resolved(
                        hwnd,
                        pid,
                        ref_id,
                        button,
                        modifiers,
                        timeout_ms,
                        interactive,
                        tree_data,
                        node,
                        clicked_via_pattern,
                    );
                }
                ClickJobOutcome::Resolved {
                    tree: tree_data,
                    node,
                    clicked_via_pattern,
                } => {
                    return self.finish_click_resolved(
                        hwnd,
                        pid,
                        ref_id,
                        button,
                        modifiers,
                        timeout_ms,
                        interactive,
                        tree_data,
                        node,
                        clicked_via_pattern,
                    );
                }
                ClickJobOutcome::Disabled(node) => {
                    if Instant::now() >= deadline {
                        return Err(StepError::Execution(format!(
                            "desktop element (`{}`) is disabled",
                            node.role.as_str()
                        )));
                    }
                }
                ClickJobOutcome::NotFound => {
                    if Instant::now() >= deadline {
                        return Err(missing_target_timeout(ref_id, timeout_ms));
                    }
                }
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn try_onscreen_button_mouse_click(
        &mut self,
        hwnd: isize,
        pid: u32,
        node: &NodeData,
        timeout_ms: u64,
    ) -> Result<bool, StepError> {
        if node.offscreen
            || node.screen_rect.2 <= node.screen_rect.0
            || node.screen_rect.3 <= node.screen_rect.1
        {
            return Ok(false);
        }
        let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
        let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
        if !is_point_within_primary_screen(cx, cy) {
            return Ok(false);
        }
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let expected_rid = node.runtime_id.clone();
        let expected_hwnd = node.native_hwnd;
        let exit_status = self.try_child_status();
        self.worker.exec(move |ctx| {
            let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
            let pt = Point::new(cx, cy);
            let hit_matches = |automation: &UIAutomation| -> bool {
                let Ok(hit) = automation.element_from_point(pt) else {
                    return false;
                };
                if hit.get_process_id().ok() != Some(pid) {
                    return false;
                }
                if !expected_rid.is_empty()
                    && hit.get_runtime_id().ok() == Some(expected_rid.clone())
                {
                    return true;
                }
                expected_hwnd != 0
                    && hit.get_native_window_handle().map(isize::from).ok() == Some(expected_hwnd)
            };
            if !hit_matches(&ctx.automation) {
                let _ = focus_window(&win_el);
                thread::sleep(Duration::from_millis(30));
                if !hit_matches(&ctx.automation) {
                    return Ok(false);
                }
            }
            Ok(send_mouse_click(pt, ClickButton::Left, &[]).is_ok())
        })?
    }

    // Finalizes a resolved desktop click, executing mouse fallback only when UIA patterns did not fire.
    #[allow(clippy::too_many_arguments)]
    fn finish_click_resolved(
        &mut self,
        hwnd: isize,
        pid: u32,
        ref_id: Option<&str>,
        button: ClickButton,
        modifiers: &[DesktopModifier],
        timeout_ms: u64,
        interactive: bool,
        tree_data: TreeData,
        node: NodeData,
        clicked_via_pattern: bool,
    ) -> Result<Value, StepError> {
        let (locator, fragile) = synthesize_locator(node.index, &tree_data.nodes);
        if interactive {
            self.last_step_meta = Some(json!({
                "ref": ref_id,
                "synthesized_locator": locator,
                "fragile": fragile,
            }));
        }

        if !clicked_via_pattern {
            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
            let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
            let exit_status2 = self.try_child_status();
            let screen_mode = self.screen_mode;
            let mods_vec = modifiers.to_vec();
            self.worker.exec(move |ctx| {
                if !screen_mode {
                    let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status2)?;
                    focus_window(&win_el)
                        .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
                } else if hwnd != 0
                    && pid != 0
                    && let Ok(win_el) = ensure_window_alive(&ctx.automation, hwnd, pid, None)
                {
                    let _ = focus_window(&win_el);
                }
                send_mouse_click(Point::new(cx, cy), button, &mods_vec).map_err(|msg| {
                    StepError::Execution(format_desktop_input_error("desktop mouse click", &msg))
                })
            })??;
        }

        self.last_target_bounds = Some(super::desktop_rect_target_bounds(
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height,
            tree_data.win_width,
            tree_data.win_height,
        ));

        let mut out = json!({
            "clicked": true,
            "button": click_button_name(button),
            "role": node.role.as_str(),
            "name": node.name,
            "automation_id": node.automation_id,
            "window": { "width": tree_data.win_width, "height": tree_data.win_height },
        });
        if !modifiers.is_empty()
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert(
                "modifiers".to_string(),
                json!(modifiers.iter().map(|m| m.as_str()).collect::<Vec<_>>()),
            );
        }
        Ok(out)
    }

    // Waits on an in-flight click job with bounded timeout enforcement and modal-dialog detection.
    #[allow(clippy::too_many_arguments)]
    fn await_click_job(
        &mut self,
        res_rx: mpsc::Receiver<Result<ClickJobOutcome, StepError>>,
        found_rx: mpsc::Receiver<(TreeData, NodeData)>,
        before_hwnds: HashSet<isize>,
        pid: u32,
        ref_id: Option<&str>,
        timeout_ms: u64,
        deadline: Instant,
    ) -> Result<ClickJobOutcome, StepError> {
        let mut in_flight_target: Option<(TreeData, NodeData)> = None;
        let attempt_start = Instant::now();

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let slice = remaining.min(MODAL_POLL_INTERVAL);

            match res_rx.recv_timeout(slice) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(StepError::Environment(
                        "desktop UIA worker dropped task without response".to_string(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if in_flight_target.is_none()
                        && let Ok(pair) = found_rx.try_recv()
                    {
                        in_flight_target = Some(pair);
                    }

                    if in_flight_target.is_some() {
                        let tree_pids = collect_process_tree_pids(pid, 0);
                        let opened_owned_window =
                            enumerate_top_level_windows().into_iter().any(|w| {
                                !before_hwnds.contains(&w.hwnd)
                                    && is_modal_or_popup_window(&w)
                                    && tree_pids.contains(&w.pid)
                            });
                        if opened_owned_window && let Some((tree, node)) = in_flight_target.take() {
                            // `UIInvokePattern::invoke()` opened a modal dialog or new
                            // owned window on the target process. Detach the worker
                            // blocked inside the dialog's message loop and continue on
                            // a fresh worker immediately.
                            self.worker.detach_and_replace()?;
                            return Ok(ClickJobOutcome::Resolved {
                                tree,
                                node,
                                clicked_via_pattern: true,
                            });
                        }
                    } else if attempt_start.elapsed() >= DISCOVERY_SLICE_TIMEOUT
                        && deadline.saturating_duration_since(Instant::now())
                            > Duration::from_millis(400)
                    {
                        // If a single UIA tree discovery call stalled (for example,
                        // right as Windows ALPC is tearing down a previous modal
                        // helper call), detach the worker and let the outer polling
                        // loop retry on a fresh worker before `deadline` expires.
                        self.worker.detach_and_replace()?;
                        return Ok(ClickJobOutcome::NotFound);
                    }

                    if Instant::now() >= deadline {
                        self.worker.detach_and_replace()?;
                        return if in_flight_target.is_some() {
                            Err(StepError::Timeout(format!(
                                "timed out after {timeout_ms}ms clicking desktop control"
                            )))
                        } else {
                            Err(missing_target_timeout(ref_id, timeout_ms))
                        };
                    }
                }
            }
        }
    }

    fn click_at(
        &mut self,
        point: &DesktopPoint,
        button: ClickButton,
        modifiers: &[DesktopModifier],
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let point_clone = point.clone();
        let mods_vec = modifiers.to_vec();

        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let (win_width, win_height, reverse_meta) = self.worker.exec(move |ctx| {
            let live = if screen_mode {
                collect_screen_tree(&ctx.automation, hwnd, pid)?
            } else {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
                collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?
            };
            check_window_point_bounds(&live.data, &point_clone)?;
            let sx = live.data.win_left + point_clone.x;
            let sy = live.data.win_top + point_clone.y;
            let meta = if interactive && !screen_mode {
                reverse_lookup_at(&ctx.automation, &live.data, pid, Point::new(sx, sy))
            } else {
                None
            };
            send_mouse_click(Point::new(sx, sy), button, &mods_vec).map_err(|msg| {
                StepError::Execution(format_desktop_input_error("desktop mouse click", &msg))
            })?;
            Ok::<(u32, u32, Option<(Value, bool)>), StepError>((
                live.data.win_width,
                live.data.win_height,
                meta,
            ))
        })??;

        if let Some((locator, fragile)) = reverse_meta {
            self.last_step_meta = Some(json!({
                "synthesized_locator": locator,
                "fragile": fragile,
            }));
        }

        self.last_target_bounds = Some(super::desktop_point_target_bounds(
            point.x, point.y, win_width, win_height,
        ));

        let mut out = json!({
            "clicked": true,
            "button": click_button_name(button),
            "at": { "x": point.x, "y": point.y },
            "window": { "width": win_width, "height": win_height },
            "viewport": { "width": win_width, "height": win_height },
        });
        if !modifiers.is_empty()
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert(
                "modifiers".to_string(),
                json!(modifiers.iter().map(|m| m.as_str()).collect::<Vec<_>>()),
            );
        }
        Ok(out)
    }

    pub fn hover(
        &mut self,
        target: Option<&DesktopLocator>,
        at: Option<&DesktopPoint>,
        ref_id: Option<&str>,
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        if let Some(point) = at {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();
            let point_clone = point.clone();
            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            let (win_width, win_height, reverse_meta) = self.worker.exec(move |ctx| {
                let live = if screen_mode {
                    collect_screen_tree(&ctx.automation, hwnd, pid)?
                } else {
                    let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                    focus_window(&win_el)
                        .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
                    collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?
                };
                check_window_point_bounds(&live.data, &point_clone)?;
                let sx = live.data.win_left + point_clone.x;
                let sy = live.data.win_top + point_clone.y;
                let meta = if interactive && !screen_mode {
                    reverse_lookup_at(&ctx.automation, &live.data, pid, Point::new(sx, sy))
                } else {
                    None
                };
                send_mouse_move(Point::new(sx, sy)).map_err(|msg| {
                    StepError::Execution(format_desktop_input_error("desktop mouse hover", &msg))
                })?;
                Ok::<(u32, u32, Option<(Value, bool)>), StepError>((
                    live.data.win_width,
                    live.data.win_height,
                    meta,
                ))
            })??;
            if let Some((locator, fragile)) = reverse_meta {
                self.last_step_meta = Some(json!({
                    "synthesized_locator": locator,
                    "fragile": fragile,
                }));
            }
            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                point.x, point.y, win_width, win_height,
            ));
            return Ok(json!({
                "hovered": true,
                "at": { "x": point.x, "y": point.y },
                "window": { "width": win_width, "height": win_height },
                "viewport": { "width": win_width, "height": win_height },
            }));
        }

        let (tree, node_idx) = self.poll_tree_node(target, ref_id, timeout_ms)?;
        let node = tree.nodes[node_idx].clone();
        if interactive {
            let (locator, fragile) = synthesize_locator(node_idx, &tree.nodes);
            self.last_step_meta = Some(json!({
                "ref": ref_id,
                "synthesized_locator": locator,
                "fragile": fragile,
            }));
        }
        let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
        let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
        let rel_x = cx - tree.win_left;
        let rel_y = cy - tree.win_top;
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        self.worker.exec(move |ctx| {
            if !screen_mode {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
            }
            send_mouse_move(Point::new(cx, cy)).map_err(|msg| {
                StepError::Execution(format_desktop_input_error("desktop mouse hover", &msg))
            })
        })??;

        self.last_target_bounds = Some(super::desktop_rect_target_bounds(
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height,
            tree.win_width,
            tree.win_height,
        ));
        Ok(json!({
            "hovered": true,
            "at": { "x": rel_x, "y": rel_y },
            "role": node.role.as_str(),
            "name": node.name,
            "automation_id": node.automation_id,
            "window": { "width": tree.win_width, "height": tree.win_height },
            "viewport": { "width": tree.win_width, "height": tree.win_height },
        }))
    }

    // Matches the cross-platform DesktopBackend::scroll signature shared by all backends.
    #[allow(clippy::too_many_arguments)]
    pub fn scroll(
        &mut self,
        target: Option<&DesktopLocator>,
        at: Option<&DesktopPoint>,
        ref_id: Option<&str>,
        delta_x: f64,
        delta_y: f64,
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        if let Some(point) = at {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();
            let point_clone = point.clone();
            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            let (win_width, win_height) = self.worker.exec(move |ctx| {
                let live = if screen_mode {
                    collect_screen_tree(&ctx.automation, hwnd, pid)?
                } else {
                    let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                    focus_window(&win_el)
                        .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
                    collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?
                };
                check_window_point_bounds(&live.data, &point_clone)?;
                let sx = live.data.win_left + point_clone.x;
                let sy = live.data.win_top + point_clone.y;
                send_mouse_scroll(Point::new(sx, sy), delta_x, delta_y).map_err(|msg| {
                    StepError::Execution(format_desktop_input_error("desktop scroll", &msg))
                })?;
                Ok::<(u32, u32), StepError>((live.data.win_width, live.data.win_height))
            })??;
            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                point.x, point.y, win_width, win_height,
            ));
            return Ok(json!({
                "scrolled": true,
                "delta_x": delta_x,
                "delta_y": delta_y,
                "at": { "x": point.x, "y": point.y },
                "window": { "width": win_width, "height": win_height },
                "viewport": { "width": win_width, "height": win_height },
            }));
        }

        if target.is_some() || ref_id.is_some() {
            let (tree, node_idx) = self.poll_tree_node(target, ref_id, timeout_ms)?;
            let node = tree.nodes[node_idx].clone();
            if interactive {
                let (locator, fragile) = synthesize_locator(node_idx, &tree.nodes);
                self.last_step_meta = Some(json!({
                    "ref": ref_id,
                    "synthesized_locator": locator,
                    "fragile": fragile,
                }));
            }
            let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
            let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
            let rel_x = cx - tree.win_left;
            let rel_y = cy - tree.win_top;
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();
            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            self.worker.exec(move |ctx| {
                if !screen_mode {
                    let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                    focus_window(&win_el)
                        .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
                }
                send_mouse_scroll(Point::new(cx, cy), delta_x, delta_y).map_err(|msg| {
                    StepError::Execution(format_desktop_input_error("desktop scroll", &msg))
                })
            })??;
            self.last_target_bounds = Some(super::desktop_rect_target_bounds(
                node.bounds.x,
                node.bounds.y,
                node.bounds.width,
                node.bounds.height,
                tree.win_width,
                tree.win_height,
            ));
            return Ok(json!({
                "scrolled": true,
                "delta_x": delta_x,
                "delta_y": delta_y,
                "at": { "x": rel_x, "y": rel_y },
                "role": node.role.as_str(),
                "name": node.name,
                "automation_id": node.automation_id,
                "window": { "width": tree.win_width, "height": tree.win_height },
                "viewport": { "width": tree.win_width, "height": tree.win_height },
            }));
        }

        // Scroll at center of active window or full screen.
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let (rel_x, rel_y, win_width, win_height) = self.worker.exec(move |ctx| {
            let live = if screen_mode {
                collect_screen_tree(&ctx.automation, hwnd, pid)?
            } else {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
                collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?
            };
            let rx = (live.data.win_width / 2) as i32;
            let ry = (live.data.win_height / 2) as i32;
            let sx = live.data.win_left + rx;
            let sy = live.data.win_top + ry;
            send_mouse_scroll(Point::new(sx, sy), delta_x, delta_y).map_err(|msg| {
                StepError::Execution(format_desktop_input_error("desktop scroll", &msg))
            })?;
            Ok::<(i32, i32, u32, u32), StepError>((
                rx,
                ry,
                live.data.win_width,
                live.data.win_height,
            ))
        })??;
        self.last_target_bounds = Some(super::desktop_point_target_bounds(
            rel_x, rel_y, win_width, win_height,
        ));
        Ok(json!({
            "scrolled": true,
            "delta_x": delta_x,
            "delta_y": delta_y,
            "at": { "x": rel_x, "y": rel_y },
            "window": { "width": win_width, "height": win_height },
            "viewport": { "width": win_width, "height": win_height },
        }))
    }

    // Matches the cross-platform DesktopBackend::drag signature shared by all backends.
    #[allow(clippy::too_many_arguments)]
    pub fn drag(
        &mut self,
        from: &ResolvedDragEndpoint,
        to: &ResolvedDragEndpoint,
        button: DragButton,
        steps: u32,
        duration_ms: u64,
        timeout_ms: u64,
        _interactive: bool,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let from_pt = self.resolve_drag_point(from, deadline)?;
        let to_pt = self.resolve_drag_point(to, deadline)?;

        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        self.worker.exec(move |ctx| {
            if !screen_mode {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
            }
            send_mouse_drag(
                Point::new(from_pt.screen.0, from_pt.screen.1),
                Point::new(to_pt.screen.0, to_pt.screen.1),
                button,
                steps,
                duration_ms,
            )
            .map_err(|msg| {
                StepError::Execution(format_desktop_input_error("desktop mouse drag", &msg))
            })
        })??;

        self.last_target_bounds = Some(super::desktop_point_target_bounds(
            to_pt.rel.0,
            to_pt.rel.1,
            from_pt.win_width,
            from_pt.win_height,
        ));
        Ok(json!({
            "dragged": true,
            "button": button.as_str(),
            "steps": steps,
            "duration_ms": duration_ms,
            "from": { "x": from_pt.rel.0, "y": from_pt.rel.1 },
            "to": { "x": to_pt.rel.0, "y": to_pt.rel.1 },
            "window": { "width": from_pt.win_width, "height": from_pt.win_height },
            "viewport": { "width": from_pt.win_width, "height": from_pt.win_height },
        }))
    }

    fn resolve_drag_point(
        &mut self,
        ep: &ResolvedDragEndpoint,
        deadline: Instant,
    ) -> Result<ResolvedDragPoint, StepError> {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(1) as u64;
        match ep {
            ResolvedDragEndpoint::Point(pt) => {
                let hwnd = self.hwnd;
                let pid = self.pid;
                let screen_mode = self.screen_mode;
                let exit_status = self.try_child_status();
                let pt_clone = pt.clone();
                self.worker.exec(move |ctx| {
                    let live =
                        collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)?;
                    check_window_point_bounds(&live.data, &pt_clone)?;
                    let sx = live.data.win_left + pt_clone.x;
                    let sy = live.data.win_top + pt_clone.y;
                    Ok::<_, StepError>(ResolvedDragPoint {
                        screen: (sx, sy),
                        rel: (pt_clone.x, pt_clone.y),
                        win_width: live.data.win_width,
                        win_height: live.data.win_height,
                    })
                })?
            }
            ResolvedDragEndpoint::Locator(locator) => {
                let (tree, idx) = self.poll_tree_node(Some(locator), None, rem)?;
                let node = &tree.nodes[idx];
                let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                Ok(ResolvedDragPoint {
                    screen: (cx, cy),
                    rel: (cx - tree.win_left, cy - tree.win_top),
                    win_width: tree.win_width,
                    win_height: tree.win_height,
                })
            }
            ResolvedDragEndpoint::Ref(ref_id) => {
                let (tree, idx) = self.poll_tree_node(None, Some(ref_id), rem)?;
                let node = &tree.nodes[idx];
                let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                Ok(ResolvedDragPoint {
                    screen: (cx, cy),
                    rel: (cx - tree.win_left, cy - tree.win_top),
                    win_width: tree.win_width,
                    win_height: tree.win_height,
                })
            }
        }
    }

    pub fn set_clipboard(text: &str, timeout_ms: u64) -> Result<Value, StepError> {
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut bytes = Vec::with_capacity((text.len() + 1) * 2);
        for unit in text.encode_utf16().chain(std::iter::once(0u16)) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let clip = open_windows_clipboard(deadline)?;
        clip.EmptyClipboard().map_err(|err| {
            StepError::Execution(format!("failed to clear Windows clipboard: {err}"))
        })?;
        clip.SetClipboardData(co::CF::UNICODETEXT, &bytes)
            .map_err(|err| {
                StepError::Execution(format!("failed to write text to Windows clipboard: {err}"))
            })?;
        Ok(json!({
            "set": true,
            "characters": text.chars().count(),
        }))
    }

    pub fn read_clipboard(timeout_ms: u64) -> Result<Value, StepError> {
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let clip = open_windows_clipboard(deadline)?;
        // Clear any stale thread-local Win32 error (e.g., ERROR_ALREADY_EXISTS from
        // opening the desktop input lock file) because GetClipboardData returns NULL
        // with ERROR_SUCCESS or ERROR_NOT_FOUND (1168 on fresh Windows runners) when
        // CF_UNICODETEXT is absent.
        winsafe::SetLastError(co::ERROR::SUCCESS);
        let text = match clip.GetClipboardData(co::CF::UNICODETEXT) {
            Ok(raw) => decode_utf16_le_nul_terminated(&raw),
            Err(co::ERROR::SUCCESS | co::ERROR::NOT_FOUND) => String::new(),
            Err(err) => {
                return Err(StepError::Execution(format!(
                    "failed to read text from Windows clipboard: {err}"
                )));
            }
        };
        Ok(json!({ "text": text }))
    }

    pub fn list_windows_standalone(args: &ListWindowsArgs) -> Result<Value, StepError> {
        let fg_hwnd = HWND::GetForegroundWindow()
            .map(|h| h.ptr() as isize)
            .unwrap_or(0);
        let all = enumerate_top_level_windows();
        let pids: Vec<u32> = all.iter().map(|w| w.pid).collect();
        let exe_map = pid_executable_map_for_pids(&pids);

        let title_lower = args.title_contains.as_deref().map(str::to_ascii_lowercase);
        let exe_lower = args.executable.as_deref().map(str::to_ascii_lowercase);

        let mut windows = Vec::new();
        for w in all {
            if w.title.is_empty() || w.width == 0 || w.height == 0 {
                continue;
            }
            if let Some(needle) = &title_lower
                && !w.title.to_ascii_lowercase().contains(needle)
            {
                continue;
            }
            let exe = exe_map.get(&w.pid).cloned();
            if let Some(needle) = &exe_lower {
                let matched = exe
                    .as_deref()
                    .is_some_and(|name| name.to_ascii_lowercase() == *needle);
                if !matched {
                    continue;
                }
            }
            let mut item = json!({
                "pid": w.pid,
                "hwnd": w.hwnd as i64,
                "title": w.title,
                "bounds": {
                    "x": w.left,
                    "y": w.top,
                    "width": w.width,
                    "height": w.height,
                },
                "active": fg_hwnd != 0 && w.hwnd == fg_hwnd,
            });
            if let Some(name) = exe
                && let Some(obj) = item.as_object_mut()
            {
                obj.insert("executable".to_string(), json!(name));
            }
            windows.push(item);
            if windows.len() >= args.limit {
                break;
            }
        }
        Ok(json!({
            "count": windows.len(),
            "windows": windows,
        }))
    }

    pub fn list_windows(&mut self, args: &ListWindowsArgs) -> Result<Value, StepError> {
        Self::list_windows_standalone(args)
    }

    pub fn focus_window(&mut self, args: &FocusWindowArgs) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let win = poll_focus_window(&self.worker, args)?;
        bring_windows_hwnd_to_front(&self.worker, win.hwnd, win.pid)?;
        self.pid = win.pid;
        self.hwnd = win.hwnd;
        self.title = win.title.clone();
        self.refs.clear();
        if self.owned_pid.is_none_or(|owned| owned != win.pid) && self.local_only_reason.is_none() {
            self.local_only_reason = Some(format!(
                "desktop.focus_window switched to window \"{}\" (PID {}); pre-existing local desktop state is not managed by `da`",
                win.title, win.pid
            ));
        }
        Ok(json!({
            "focused": true,
            "pid": win.pid,
            "hwnd": win.hwnd as i64,
            "title": win.title,
            "bounds": {
                "x": win.left,
                "y": win.top,
                "width": win.width,
                "height": win.height,
            },
            "window": { "width": win.width, "height": win.height },
            "viewport": { "width": win.width, "height": win.height },
            "screen": self.screen_mode,
        }))
    }

    pub fn attach_focused(args: &FocusWindowArgs) -> Result<(Self, Value), StepError> {
        let worker = MtaWorker::new().map_err(StepError::Environment)?;
        let win = poll_focus_window(&worker, args)?;
        bring_windows_hwnd_to_front(&worker, win.hwnd, win.pid)?;
        let reason = format!(
            "desktop.focus_window connected to existing window \"{}\" (PID {}); pre-existing local desktop state is not managed by `da`",
            win.title, win.pid
        );
        let result = json!({
            "focused": true,
            "pid": win.pid,
            "hwnd": win.hwnd as i64,
            "title": win.title,
            "bounds": {
                "x": win.left,
                "y": win.top,
                "width": win.width,
                "height": win.height,
            },
            "window": { "width": win.width, "height": win.height },
            "viewport": { "width": win.width, "height": win.height },
            "screen": false,
        });
        let backend = Self {
            worker,
            child: None,
            pid: win.pid,
            hwnd: win.hwnd,
            owned_launch: false,
            owned_pid: None,
            screen_mode: false,
            mask_inputs: true,
            process_start_filetime: None,
            close_window_only: false,
            detached: false,
            local_only_reason: Some(reason),
            title: win.title,
            refs: BTreeMap::new(),
            last_step_meta: None,
            last_target_bounds: None,
        };
        Ok((backend, result))
    }

    pub fn type_text(
        &mut self,
        target: Option<&DesktopLocator>,
        at: Option<&DesktopPoint>,
        ref_id: Option<&str>,
        text: &str,
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;

        if let Some(point) = at {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();
            let point_clone = point.clone();
            let owned_text = text.to_string();

            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            let (win_width, win_height, reverse_meta) = self.worker.exec(move |ctx| {
                let live = if screen_mode {
                    collect_screen_tree(&ctx.automation, hwnd, pid)?
                } else {
                    let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                    focus_window(&win_el)
                        .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
                    collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?
                };
                check_window_point_bounds(&live.data, &point_clone)?;
                let sx = live.data.win_left + point_clone.x;
                let sy = live.data.win_top + point_clone.y;
                let meta = if interactive && !screen_mode {
                    reverse_lookup_at(&ctx.automation, &live.data, pid, Point::new(sx, sy))
                } else {
                    None
                };
                send_mouse_click(Point::new(sx, sy), ClickButton::Left, &[]).map_err(|msg| {
                    StepError::Execution(format_desktop_input_error("desktop focus click", &msg))
                })?;
                Keyboard::new()
                    .interval(5)
                    .send_text(&owned_text)
                    .map_err(|err| {
                        StepError::Execution(format_desktop_input_error(
                            "desktop keyboard type",
                            &err.to_string(),
                        ))
                    })?;
                Ok::<(u32, u32, Option<(Value, bool)>), StepError>((
                    live.data.win_width,
                    live.data.win_height,
                    meta,
                ))
            })??;

            if let Some((locator, fragile)) = reverse_meta {
                self.last_step_meta = Some(json!({
                    "synthesized_locator": locator,
                    "fragile": fragile,
                }));
            }

            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                point.x, point.y, win_width, win_height,
            ));

            return Ok(json!({
                "typed_chars": text.chars().count(),
                "window": { "width": win_width, "height": win_height },
                "viewport": { "width": win_width, "height": win_height },
            }));
        }

        let target_clone = target.cloned();
        let ref_clone = ref_id.map(str::to_string);
        let refs_clone = self.refs.clone();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);

        loop {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();
            let t = target_clone.clone();
            let r = ref_clone.clone();
            let refs = refs_clone.clone();
            let owned_text = text.to_string();

            let outcome = self.worker.exec(move |ctx| {
                let live =
                    collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)?;
                let Some(idx) = resolve_node_in_tree(&live.data, t.as_ref(), r.as_deref(), &refs)?
                else {
                    return Ok(None);
                };
                let node = live.data.nodes[idx].clone();
                if !node.enabled {
                    return Ok(Some((false, live.data, node, false)));
                }
                let typed_via_pattern = if idx < live.elements.len() {
                    let el = &live.elements[idx];
                    // Prefer cached ValuePattern when non-readonly so typing avoids an
                    // extra cross-process pattern lookup and succeeds without moving
                    // the cursor or stealing foreground focus.
                    let cached_readonly = el
                        .get_cached_property_value(UIProperty::ValueIsReadOnly)
                        .ok()
                        .and_then(|v| match v.get_value().ok() {
                            Some(UiaValue::BOOL(b)) => Some(b),
                            _ => None,
                        });
                    if let Ok(vp) = el
                        .get_cached_pattern::<UIValuePattern>()
                        .or_else(|_| el.get_pattern::<UIValuePattern>())
                        && !cached_readonly.unwrap_or_else(|| vp.is_readonly().unwrap_or(false))
                    {
                        vp.set_value(&owned_text).is_ok()
                    } else {
                        false
                    }
                } else {
                    false
                };
                Ok(Some((true, live.data, node, typed_via_pattern)))
            })??;

            match outcome {
                Some((true, tree_data, node, typed_via_pattern)) => {
                    let (locator, fragile) = synthesize_locator(node.index, &tree_data.nodes);
                    if interactive {
                        self.last_step_meta = Some(json!({
                            "ref": ref_id,
                            "synthesized_locator": locator,
                            "fragile": fragile,
                        }));
                    }

                    if !typed_via_pattern {
                        let _lock = acquire_desktop_input_lock(timeout_ms)?;
                        let t2 = target_clone.clone();
                        let r2 = ref_clone.clone();
                        let refs2 = refs_clone.clone();
                        let owned_text2 = text.to_string();
                        let exit_status2 = self.try_child_status();
                        self.worker.exec(move |ctx| {
                            let live = if screen_mode {
                                collect_screen_tree(&ctx.automation, hwnd, pid)?
                            } else {
                                let win_el =
                                    ensure_window_alive(&ctx.automation, hwnd, pid, exit_status2)?;
                                focus_window(&win_el).map_err(|err| {
                                    classify_uia_error(&ctx.automation, hwnd, pid, err)
                                })?;
                                collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?
                            };
                            let idx = resolve_node_in_tree(
                                &live.data,
                                t2.as_ref(),
                                r2.as_deref(),
                                &refs2,
                            )?
                            .ok_or_else(|| {
                                StepError::Execution(
                                    "desktop target control disappeared before keyboard fallback"
                                        .to_string(),
                                )
                            })?;
                            if idx < live.elements.len() {
                                let _ = live.elements[idx].set_focus();
                            }
                            Keyboard::new()
                                .interval(5)
                                .send_keys("{ctrl}(a){BACKSPACE}")
                                .map_err(|err| {
                                    StepError::Execution(format_desktop_input_error(
                                        "desktop clear",
                                        &err.to_string(),
                                    ))
                                })?;
                            Keyboard::new()
                                .interval(5)
                                .send_text(&owned_text2)
                                .map_err(|err| {
                                    StepError::Execution(format_desktop_input_error(
                                        "desktop keyboard type",
                                        &err.to_string(),
                                    ))
                                })
                        })??;
                    }

                    self.last_target_bounds = Some(super::desktop_rect_target_bounds(
                        node.bounds.x,
                        node.bounds.y,
                        node.bounds.width,
                        node.bounds.height,
                        tree_data.win_width,
                        tree_data.win_height,
                    ));

                    return Ok(json!({
                        "typed_chars": text.chars().count(),
                        "role": node.role.as_str(),
                        "window": { "width": tree_data.win_width, "height": tree_data.win_height },
                    }));
                }
                Some((false, _, node, _)) => {
                    if Instant::now() >= deadline {
                        return Err(StepError::Execution(format!(
                            "desktop element (`{}`) is disabled",
                            node.role.as_str()
                        )));
                    }
                }
                None => {
                    if Instant::now() >= deadline {
                        return Err(missing_target_timeout(ref_id, timeout_ms));
                    }
                }
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn press(&mut self, uia_key_expr: &str, timeout_ms: u64) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let expr = uia_key_expr.to_string();

        self.worker.exec(move |ctx| {
            if !screen_mode {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
            } else if hwnd != 0
                && pid != 0
                && let Ok(win_el) = ensure_window_alive(&ctx.automation, hwnd, pid, None)
            {
                let _ = focus_window(&win_el);
            }
            Keyboard::new().interval(5).send_keys(&expr).map_err(|err| {
                StepError::Execution(format_desktop_input_error(
                    "desktop key press",
                    &err.to_string(),
                ))
            })
        })??;

        Ok(json!({ "pressed": true }))
    }

    pub fn wait(
        &mut self,
        target: Option<&DesktopLocator>,
        ref_id: Option<&str>,
        state: WaitState,
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let start = Instant::now();
        let deadline = start + Duration::from_millis(timeout_ms);

        loop {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();

            let check = self.worker.exec(move |ctx| {
                if screen_mode {
                    return collect_screen_tree(&ctx.automation, hwnd, pid)
                        .map(|live| (false, Some(live.data)));
                }
                match ensure_window_alive(&ctx.automation, hwnd, pid, exit_status) {
                    Ok(win_el) => collect_live_tree(&ctx.automation, &win_el, pid, hwnd)
                        .map(|live| (false, Some(live.data))),
                    Err(err) => {
                        if state == WaitState::Gone && step_error_message(&err).contains("closed") {
                            Ok((true, None))
                        } else {
                            Err(err)
                        }
                    }
                }
            })??;

            let (window_closed, maybe_tree) = check;
            if window_closed && state == WaitState::Gone {
                return Ok(json!({
                    "matched": true,
                    "state": "gone",
                    "window_closed": true,
                    "elapsed_ms": start.elapsed().as_millis() as u64,
                }));
            }

            if let Some(tree) = maybe_tree {
                let matched_idx = resolve_node_in_tree(&tree, target, ref_id, &self.refs)?;
                let satisfied = match (state, matched_idx) {
                    (WaitState::Gone, None) => true,
                    (WaitState::Gone, Some(_)) => false,
                    (WaitState::Present, Some(_)) => true,
                    (WaitState::Enabled, Some(idx)) => tree.nodes[idx].enabled,
                    (WaitState::Visible, Some(idx)) => !tree.nodes[idx].offscreen,
                    (_, None) => false,
                };

                if satisfied {
                    if let Some(idx) = matched_idx
                        && interactive
                    {
                        let (locator, fragile) = synthesize_locator(idx, &tree.nodes);
                        self.last_step_meta = Some(json!({
                            "ref": ref_id,
                            "synthesized_locator": locator,
                            "fragile": fragile,
                        }));
                    }
                    let element = matched_idx.map(|idx| node_summary(&tree.nodes[idx]));
                    return Ok(json!({
                        "matched": true,
                        "state": wait_state_name(state),
                        "elapsed_ms": start.elapsed().as_millis() as u64,
                        "element": element,
                    }));
                }
            }

            if Instant::now() >= deadline {
                return Err(StepError::Timeout(format!(
                    "timed out after {timeout_ms}ms waiting for desktop element to reach state `{}`",
                    wait_state_name(state)
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn read(
        &mut self,
        target: Option<&DesktopLocator>,
        ref_id: Option<&str>,
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let (tree, node_idx) = self.poll_tree_node(target, ref_id, timeout_ms)?;
        let node = &tree.nodes[node_idx];

        if interactive {
            let (locator, fragile) = synthesize_locator(node_idx, &tree.nodes);
            self.last_step_meta = Some(json!({
                "ref": ref_id,
                "synthesized_locator": locator,
                "fragile": fragile,
            }));
        }

        Ok(node_summary(node))
    }

    pub fn screenshot(
        &mut self,
        path: &Path,
        mask_inputs: bool,
        _timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();

        let (png_bytes, width, height, masked_count) = self.worker.exec(move |ctx| {
            if screen_mode {
                let tree = if mask_inputs {
                    collect_screen_tree(&ctx.automation, hwnd, pid)
                        .ok()
                        .map(|live| live.data)
                } else {
                    None
                };
                capture_display_png(tree.as_ref(), mask_inputs)
            } else {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                let live = collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?;
                capture_window_png(&live.data, hwnd, mask_inputs)
            }
        })??;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| {
                StepError::Execution(format!(
                    "failed to create screenshot directory `{}`: {err}",
                    paths::display(parent)
                ))
            })?;
        }
        std::fs::write(path, &png_bytes).map_err(|err| {
            StepError::Execution(format!(
                "failed to write desktop screenshot `{}`: {err}",
                paths::display(path)
            ))
        })?;

        Ok(json!({
            "path": paths::display(path),
            "width": width,
            "height": height,
            "masked_inputs": mask_inputs,
            "masked_count": masked_count,
        }))
    }

    pub fn snapshot(
        &mut self,
        scope_ref: Option<&str>,
        max_depth: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();

        let tree = self
            .worker
            .exec(move |ctx| {
                collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)
                    .map(|live| live.data)
            })
            .map_err(|e| step_error_message(&e).to_string())?
            .map_err(|e| step_error_message(&e).to_string())?;

        self.title = tree.title.clone();
        Ok(Some(self.build_snapshot_payload(
            &tree,
            scope_ref,
            max_depth.unwrap_or(DEFAULT_SNAPSHOT_MAX_DEPTH),
            max_nodes.unwrap_or(DEFAULT_SNAPSHOT_MAX_NODES),
            true,
        )?))
    }

    pub fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let Ok(Ok(tree)) = self.worker.exec(move |ctx| {
            collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)
                .map(|live| live.data)
        }) else {
            return Ok(None);
        };
        self.title = tree.title.clone();
        Ok(Some(self.build_snapshot_payload(
            &tree,
            None,
            DEFAULT_SNAPSHOT_MAX_DEPTH,
            DEFAULT_SNAPSHOT_MAX_NODES,
            true,
        )?))
    }

    pub fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();

        let captured = self
            .worker
            .exec(move |ctx| {
                if screen_mode {
                    let live = collect_screen_tree(&ctx.automation, hwnd, pid)?;
                    let (png_bytes, _, _, _) = capture_display_png(Some(&live.data), true)?;
                    Ok::<(TreeData, Vec<u8>), StepError>((live.data, png_bytes))
                } else {
                    let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                    let live = collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?;
                    let (png_bytes, _, _, _) = capture_window_png(&live.data, hwnd, true)?;
                    Ok::<(TreeData, Vec<u8>), StepError>((live.data, png_bytes))
                }
            })
            .map_err(|e| step_error_message(&e).to_string())?;

        let mut items = Vec::new();
        match captured {
            Ok((tree, png_bytes)) => {
                items.push(Evidence::bytes("screenshot.png", png_bytes)?);
                let payload = self.build_snapshot_payload(
                    &tree,
                    None,
                    DEFAULT_SNAPSHOT_MAX_DEPTH,
                    MAX_COLLECTED_NODES,
                    false,
                )?;
                let tree_json = serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("failed to serialize desktop UIA tree: {e}"))?;
                items.push(Evidence::text("uia-tree.json", tree_json)?);
            }
            Err(err) => {
                let msg = step_error_message(&err);
                let payload = json!({
                    "kind": "desktop",
                    "pid": self.pid,
                    "hwnd": self.hwnd,
                    "title": self.title,
                    "window_closed": msg.contains("closed"),
                    "capture_error": msg,
                });
                let tree_json = serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("failed to serialize fallback desktop UIA tree: {e}"))?;
                items.push(Evidence::text("uia-tree.json", tree_json)?);
            }
        }
        Ok(items)
    }

    pub fn viewport_capture(
        &mut self,
        mask_inputs: bool,
    ) -> Result<Option<MaskedViewportCapture>, String> {
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let (png, width, height) = self
            .worker
            .exec(move |ctx| {
                if screen_mode {
                    let tree = if mask_inputs {
                        collect_screen_tree(&ctx.automation, hwnd, pid)
                            .ok()
                            .map(|live| live.data)
                    } else {
                        None
                    };
                    let (png_bytes, w, h, _) = capture_display_png(tree.as_ref(), mask_inputs)?;
                    Ok::<(Vec<u8>, u32, u32), StepError>((png_bytes, w, h))
                } else {
                    let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                    let live = collect_live_tree(&ctx.automation, &win_el, pid, hwnd)?;
                    let (png_bytes, w, h, _) = capture_window_png(&live.data, hwnd, mask_inputs)?;
                    Ok::<(Vec<u8>, u32, u32), StepError>((png_bytes, w, h))
                }
            })
            .map_err(|e| step_error_message(&e).to_string())?
            .map_err(|e| step_error_message(&e).to_string())?;
        Ok(Some(MaskedViewportCapture { png, width, height }))
    }

    pub fn synthesize_ref(&mut self, ref_id: &str) -> Result<Option<SynthesizedTarget>, String> {
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let refs = self.refs.clone();
        let key = ref_id.to_string();
        let (locator, fragile) = self
            .worker
            .exec(move |ctx| {
                let live =
                    collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)?;
                let idx = resolve_node_in_tree(&live.data, None, Some(&key), &refs)?
                    .ok_or_else(|| {
                        StepError::Execution(format!(
                            "ref `{key}` is not in the latest snapshot; run `da session snapshot` first"
                        ))
                    })?;
                Ok::<(Value, bool), StepError>(synthesize_locator(idx, &live.data.nodes))
            })
            .map_err(|e| step_error_message(&e).to_string())?
            .map_err(|e| step_error_message(&e).to_string())?;
        Ok(Some(SynthesizedTarget { locator, fragile }))
    }

    pub fn synthesize_at_point(
        &mut self,
        x: f64,
        y: f64,
    ) -> Result<Option<SynthesizedTarget>, String> {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Ok(None);
        }
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let px = x.round() as i32;
        let py = y.round() as i32;
        let found = self
            .worker
            .exec(move |ctx| {
                let live =
                    collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)?;
                let sx = live.data.win_left + px;
                let sy = live.data.win_top + py;
                if screen_mode {
                    Ok::<Option<(Value, bool)>, StepError>(reverse_lookup_in_tree_rect(
                        &live.data, sx, sy,
                    ))
                } else {
                    Ok::<Option<(Value, bool)>, StepError>(reverse_lookup_at(
                        &ctx.automation,
                        &live.data,
                        pid,
                        Point::new(sx, sy),
                    ))
                }
            })
            .map_err(|e| step_error_message(&e).to_string())?
            .map_err(|e| step_error_message(&e).to_string())?;
        Ok(found.map(|(locator, fragile)| SynthesizedTarget { locator, fragile }))
    }

    fn build_snapshot_payload(
        &mut self,
        tree: &TreeData,
        scope_ref: Option<&str>,
        max_depth: usize,
        max_nodes: usize,
        update_refs: bool,
    ) -> Result<Value, String> {
        let (range_start, range_end, base_depth) = if let Some(ref_key) = scope_ref {
            let idx = resolve_node_in_tree(tree, None, Some(ref_key), &self.refs)
                .map_err(|e| step_error_message(&e).to_string())?
                .ok_or_else(|| format!("snapshot scope ref `{ref_key}` was not found"))?;
            let node = &tree.nodes[idx];
            (idx, node.subtree_end, node.depth)
        } else {
            (0, tree.nodes.len(), 0)
        };

        let mut new_refs: BTreeMap<String, StoredRef> = BTreeMap::new();
        let mut elements: Vec<Value> = Vec::new();
        let mut next_id = 1usize;
        let mut truncated = tree.truncated;
        let mut ref_by_node_idx: HashMap<usize, String> = HashMap::new();

        for idx in range_start..range_end {
            let node = &tree.nodes[idx];
            let rel_depth = node.depth.saturating_sub(base_depth);
            if rel_depth > max_depth {
                truncated = true;
                continue;
            }
            if elements.len() >= max_nodes {
                truncated = true;
                break;
            }

            let is_leaf = node.subtree_end == idx + 1;
            let include_as_ref = idx > 0
                && (node.role.is_interactive()
                    || (node.role.is_readable_leaf_role() && is_leaf)
                    || (node.role == DesktopRole::Text && !node.name.is_empty()));

            if !include_as_ref {
                continue;
            }

            let ref_name = format!("e{next_id}");
            next_id += 1;

            let (locator, fragile) = synthesize_locator(idx, &tree.nodes);
            if !node.runtime_id.is_empty() {
                new_refs.insert(
                    ref_name.clone(),
                    StoredRef {
                        runtime_id: node.runtime_id.clone(),
                        locator: Some(locator),
                        fragile,
                    },
                );
            }
            ref_by_node_idx.insert(idx, ref_name.clone());

            let mut item = node_summary(node);
            if let Some(obj) = item.as_object_mut() {
                obj.insert("ref".to_string(), json!(ref_name));
            }
            elements.push(item);
        }

        if update_refs {
            self.refs = new_refs;
        }

        let tree_json =
            build_nested_tree_json(tree, range_start, base_depth, max_depth, &ref_by_node_idx);

        Ok(json!({
            "kind": "desktop",
            "pid": self.pid,
            "hwnd": self.hwnd,
            "title": tree.title,
            "window": { "width": tree.win_width, "height": tree.win_height },
            "node_count": elements.len(),
            "truncated": truncated,
            "elements": elements,
            "tree": tree_json,
        }))
    }

    fn poll_tree_node(
        &mut self,
        target: Option<&DesktopLocator>,
        ref_id: Option<&str>,
        timeout_ms: u64,
    ) -> Result<(TreeData, usize), StepError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);

        loop {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let screen_mode = self.screen_mode;
            let exit_status = self.try_child_status();
            let tree = self.worker.exec(move |ctx| {
                collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status)
                    .map(|live| live.data)
            })??;

            if let Some(idx) = resolve_node_in_tree(&tree, target, ref_id, &self.refs)? {
                return Ok((tree, idx));
            }
            if Instant::now() >= deadline {
                return Err(missing_target_timeout(ref_id, timeout_ms));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn try_child_status(&mut self) -> Option<String> {
        self.child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
            .map(|status| status.to_string())
    }
}

impl Drop for DesktopBackend {
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        if self.owned_launch {
            let owned_pid = self.owned_pid.unwrap_or(self.pid);
            if let Some(child) = &mut self.child {
                let _ = terminate_owned_child(child, owned_pid);
            } else {
                let _ = terminate_owned_detached_pid(owned_pid, self.process_start_filetime);
            }
        } else if self.close_window_only {
            let hwnd = self.hwnd;
            let pid = self.pid;
            let _ = self
                .worker
                .exec(move |ctx| close_window_via_uia(&ctx.automation, hwnd, pid));
        }
    }
}

enum ClickJobOutcome {
    NotFound,
    Disabled(NodeData),
    NeedsIsolatedInvoke {
        tree: TreeData,
        node: NodeData,
    },
    Resolved {
        tree: TreeData,
        node: NodeData,
        clicked_via_pattern: bool,
    },
}

fn invoke_button_via_isolated_helper(
    btn_hwnd: isize,
    pid: u32,
    before_hwnds: &HashSet<isize>,
    timeout_ms: u64,
    deadline: Instant,
) -> Result<bool, StepError> {
    let Ok(exe) = std::env::current_exe() else {
        return Ok(false);
    };
    let mut child = Command::new(exe)
        .args([
            INTERNAL_UIA_INVOKE_ARG,
            &btn_hwnd.to_string(),
            &pid.to_string(),
        ])
        .env(INTERNAL_UIA_INVOKE_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| {
            StepError::Environment(format!(
                "failed to spawn isolated desktop UIA invoke helper: {err}"
            ))
        })?;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Ok(true),
                    Some(2) => Ok(false),
                    _ => Ok(!is_pid_running(pid)),
                };
            }
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(false);
            }
        }

        let new_windows: Vec<EnumeratedWindow> = enumerate_top_level_windows()
            .into_iter()
            .filter(|w| !before_hwnds.contains(&w.hwnd) && is_modal_or_popup_window(w))
            .collect();
        if !new_windows.is_empty() {
            let mut opened_owned = new_windows.iter().any(|w| w.pid == pid);
            if !opened_owned {
                let tree_pids = collect_process_tree_pids(pid, 0);
                opened_owned = new_windows.iter().any(|w| tree_pids.contains(&w.pid));
            }
            if opened_owned {
                // Allow the modal dialog to finish entering its nested message loop
                // (or let a fast non-blocking invoke exit cleanly), then terminate
                // the isolated invoke helper so Windows ALPC/RPC releases the target
                // process's UIA provider lock immediately while keeping the dialog open.
                thread::sleep(Duration::from_millis(120));
                if let Ok(Some(status)) = child.try_wait() {
                    return Ok(status.code() != Some(2));
                }
                let _ = child.kill();
                let _ = child.wait();
                thread::sleep(Duration::from_millis(150));
                return Ok(true);
            }
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(StepError::Timeout(format!(
                "timed out after {timeout_ms}ms clicking desktop control"
            )));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchExitPolicy {
    KeepWaiting,
    FailFast,
}

fn decide_launcher_exit_policy(
    exited_cleanly: bool,
    has_title_filter: bool,
    has_living_descendants: bool,
) -> LaunchExitPolicy {
    if has_living_descendants || (exited_cleanly && has_title_filter) {
        LaunchExitPolicy::KeepWaiting
    } else {
        LaunchExitPolicy::FailFast
    }
}

fn is_shared_windows_host_exe(exe_name: &str) -> bool {
    matches!(
        exe_name.trim().to_ascii_lowercase().as_str(),
        "applicationframehost.exe" | "explorer.exe"
    )
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn close_window_via_uia(automation: &UIAutomation, hwnd: isize, pid: u32) -> Result<(), String> {
    let win_el = ensure_window_alive(automation, hwnd, pid, None)
        .map_err(|err| step_error_message(&err).to_string())?;
    if let Ok(wp) = win_el.get_pattern::<UIWindowPattern>() {
        wp.close()
            .map_err(|err| format!("failed to close desktop window HWND {hwnd}: {err}"))?;
    }
    Ok(())
}

fn close_window_via_uia_oneshot(hwnd: isize, pid: u32) -> Result<(), String> {
    let worker = MtaWorker::new()?;
    worker
        .exec(move |ctx| close_window_via_uia(&ctx.automation, hwnd, pid))
        .map_err(|err| step_error_message(&err).to_string())?
}

fn step_error_message(err: &StepError) -> &str {
    match err {
        StepError::InvalidArguments(msg)
        | StepError::Environment(msg)
        | StepError::Timeout(msg)
        | StepError::Execution(msg) => msg,
    }
}

fn missing_target_timeout(ref_id: Option<&str>, timeout_ms: u64) -> StepError {
    if let Some(r) = ref_id {
        StepError::Timeout(format!(
            "timed out after {timeout_ms}ms resolving session ref `{r}`"
        ))
    } else {
        StepError::Timeout(format!(
            "timed out after {timeout_ms}ms finding desktop control"
        ))
    }
}

struct FoundWindow {
    pid: u32,
    hwnd: isize,
    title: String,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

fn build_window_summary_cache(automation: &UIAutomation) -> Result<UICacheRequest, StepError> {
    let cache = automation
        .create_cache_request()
        .map_err(|e| StepError::Environment(format!("UIA CreateCacheRequest failed: {e}")))?;
    for prop in [
        UIProperty::ProcessId,
        UIProperty::Name,
        UIProperty::NativeWindowHandle,
        UIProperty::BoundingRectangle,
        UIProperty::IsOffscreen,
    ] {
        cache
            .add_property(prop)
            .map_err(|e| StepError::Environment(format!("UIA AddProperty failed: {e}")))?;
    }
    Ok(cache)
}

struct EnumeratedWindow {
    hwnd: isize,
    pid: u32,
    title: String,
    class_name: String,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

fn is_modal_or_popup_window(w: &EnumeratedWindow) -> bool {
    if w.title.trim().is_empty() || w.width < 50 || w.height < 30 {
        return false;
    }
    let class_lower = w.class_name.to_ascii_lowercase();
    !matches!(
        class_lower.as_str(),
        "tooltips_class32" | "sysshadow" | "ime" | "msctfime ui" | "cicerouiwndframe"
    )
}

fn enumerate_top_level_windows() -> Vec<EnumeratedWindow> {
    // On an empty or isolated Windows desktop (0 top-level windows), Win32
    // `EnumWindows` returns `FALSE` with `ERROR_SUCCESS`. Ignore that error so
    // `desktop.launch` and `desktop.attach` keep polling until `timeout_ms`,
    // and read PIDs directly via non-blocking `GetWindowThreadProcessId` with
    // zero COM/UIA IPC so in-flight modal dialogs never stall enumeration.
    let mut out = Vec::new();
    let _ = winsafe::EnumWindows(|hwnd| {
        if !hwnd.IsWindowVisible() {
            return true;
        }
        let (_, pid) = hwnd.GetWindowThreadProcessId();
        if pid == 0 {
            return true;
        }
        let title = hwnd.GetWindowText().unwrap_or_default();
        let class_name = hwnd.GetClassName().unwrap_or_default();
        let (left, top, width, height) = hwnd
            .GetWindowRect()
            .map(|rc| {
                (
                    rc.left,
                    rc.top,
                    (rc.right - rc.left).max(0) as u32,
                    (rc.bottom - rc.top).max(0) as u32,
                )
            })
            .unwrap_or((0, 0, 0, 0));
        out.push(EnumeratedWindow {
            hwnd: hwnd.ptr() as isize,
            pid,
            title,
            class_name,
            left,
            top,
            width,
            height,
        });
        true
    });
    out
}

fn enumerate_top_level_hwnds() -> HashSet<isize> {
    enumerate_top_level_windows()
        .into_iter()
        .map(|w| w.hwnd)
        .collect()
}

fn collect_visible_window_candidates(
    automation: &UIAutomation,
    title_contains: Option<&str>,
) -> Result<Vec<FoundWindow>, StepError> {
    let cache = build_window_summary_cache(automation)?;
    let title_lower = title_contains.map(|s| s.to_ascii_lowercase());

    // Use lightweight non-blocking Win32 EnumWindows instead of querying
    // `Desktop` root children in UIA, which can stall indefinitely on
    // unresponsive third-party windows or invisible COM proxies.
    let windows = enumerate_top_level_windows();

    let mut out = Vec::new();
    for w in windows {
        if w.title.is_empty() {
            continue;
        }
        if let Some(needle) = &title_lower
            && !w.title.to_ascii_lowercase().contains(needle)
        {
            continue;
        }
        let Ok(win) = automation.element_from_handle_build_cache(Handle::from(w.hwnd), &cache)
        else {
            continue;
        };
        let pid = win.get_cached_process_id().unwrap_or(w.pid as i32) as u32;
        if pid == 0 {
            continue;
        }
        let hwnd: isize = win
            .get_cached_native_window_handle()
            .map(isize::from)
            .unwrap_or(w.hwnd);
        if hwnd == 0 {
            continue;
        }
        let rect = win.get_cached_bounding_rectangle().unwrap_or_default();
        let (width, height) = rect_dimensions(&rect);
        if width == 0 || height == 0 {
            continue;
        }
        let title = win.get_cached_name().unwrap_or(w.title);
        if let Some(needle) = &title_lower
            && !title.to_ascii_lowercase().contains(needle)
        {
            continue;
        }
        out.push(FoundWindow {
            pid,
            hwnd,
            title,
            left: rect.get_left(),
            top: rect.get_top(),
            width,
            height,
        });
    }
    Ok(out)
}

fn select_launch_window(
    candidates: &[FoundWindow],
    launched_pid: u32,
    tree_pids: &HashSet<u32>,
    has_title_filter: bool,
    pre_launch_hwnds: &HashSet<isize>,
) -> Option<usize> {
    if let Some(idx) = candidates.iter().position(|w| w.pid == launched_pid) {
        return Some(idx);
    }
    if let Some(idx) = candidates.iter().position(|w| tree_pids.contains(&w.pid)) {
        return Some(idx);
    }
    if has_title_filter {
        return candidates
            .iter()
            .position(|w| !pre_launch_hwnds.contains(&w.hwnd));
    }
    None
}

fn find_launch_window(
    automation: &UIAutomation,
    launched_pid: u32,
    title_contains: Option<&str>,
    pre_launch_hwnds: &HashSet<isize>,
    launch_epoch_secs: u64,
) -> Result<Option<FoundWindow>, StepError> {
    let mut candidates = collect_visible_window_candidates(automation, title_contains)?;
    if candidates.is_empty() {
        return Ok(None);
    }
    if let Some(idx) = candidates.iter().position(|w| w.pid == launched_pid) {
        return Ok(Some(candidates.swap_remove(idx)));
    }
    let tree_pids = collect_process_tree_pids(launched_pid, launch_epoch_secs);
    let Some(idx) = select_launch_window(
        &candidates,
        launched_pid,
        &tree_pids,
        title_contains.is_some(),
        pre_launch_hwnds,
    ) else {
        return Ok(None);
    };
    Ok(Some(candidates.swap_remove(idx)))
}

fn find_top_level_window(
    automation: &UIAutomation,
    pid_filter: Option<u32>,
    hwnd_filter: Option<isize>,
    exe_filter: Option<&str>,
    title_contains: Option<&str>,
) -> Result<Option<FoundWindow>, StepError> {
    let candidates = collect_visible_window_candidates(automation, title_contains)?;
    let exe_lower = exe_filter.map(|s| s.to_ascii_lowercase());
    let exe_map = exe_filter.map(|_| {
        let candidate_pids: Vec<u32> = candidates.iter().map(|win| win.pid).collect();
        pid_executable_map_for_pids(&candidate_pids)
    });

    for win in candidates {
        if let Some(expected_pid) = pid_filter
            && win.pid != expected_pid
        {
            continue;
        }
        if let Some(expected_hwnd) = hwnd_filter
            && win.hwnd != expected_hwnd
        {
            continue;
        }
        if let (Some(needle_exe), Some(map)) = (&exe_lower, &exe_map) {
            let matches_exe = map
                .get(&win.pid)
                .is_some_and(|img| img.to_ascii_lowercase() == *needle_exe);
            if !matches_exe {
                continue;
            }
        }
        return Ok(Some(win));
    }
    Ok(None)
}

fn poll_focus_window(worker: &MtaWorker, args: &FocusWindowArgs) -> Result<FoundWindow, StepError> {
    let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);
    let target_hwnd = args.hwnd.and_then(|h| isize::try_from(h).ok());
    loop {
        let pid_filter = args.pid;
        let exe_filter = args.executable.clone();
        let title_filter = args.title_contains.clone();
        let found = worker.exec(move |ctx| {
            find_top_level_window(
                &ctx.automation,
                pid_filter,
                target_hwnd,
                exe_filter.as_deref(),
                title_filter.as_deref(),
            )
        })??;
        if let Some(win) = found {
            return Ok(win);
        }
        if Instant::now() >= deadline {
            return Err(StepError::Timeout(format!(
                "timed out after {}ms waiting for desktop window matching focus criteria",
                args.timeout_ms
            )));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn bring_windows_hwnd_to_front(worker: &MtaWorker, hwnd: isize, pid: u32) -> Result<(), StepError> {
    let _ = winsafe::EnumWindows(|h| {
        if h.ptr() as isize == hwnd {
            let _ = h.BringWindowToTop();
            let _ = h.SetForegroundWindow();
            return false;
        }
        true
    });
    worker.exec(move |ctx| {
        let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, None)?;
        let _ = focus_window(&win_el);
        Ok::<(), StepError>(())
    })?
}

fn virtual_screen_bounds() -> (i32, i32, u32, u32) {
    let vx = winsafe::GetSystemMetrics(co::SM::XVIRTUALSCREEN);
    let vy = winsafe::GetSystemMetrics(co::SM::YVIRTUALSCREEN);
    let vw = winsafe::GetSystemMetrics(co::SM::CXVIRTUALSCREEN);
    let vh = winsafe::GetSystemMetrics(co::SM::CYVIRTUALSCREEN);
    if vw > 0 && vh > 0 {
        return (vx, vy, vw as u32, vh as u32);
    }
    let pw = winsafe::GetSystemMetrics(co::SM::CXSCREEN).max(1) as u32;
    let ph = winsafe::GetSystemMetrics(co::SM::CYSCREEN).max(1) as u32;
    (0, 0, pw, ph)
}

fn collect_active_tree(
    automation: &UIAutomation,
    screen_mode: bool,
    hwnd: isize,
    pid: u32,
    exit_status: Option<String>,
) -> Result<LiveTree, StepError> {
    if screen_mode {
        collect_screen_tree(automation, hwnd, pid)
    } else {
        let win_el = ensure_window_alive(automation, hwnd, pid, exit_status)?;
        collect_live_tree(automation, &win_el, pid, hwnd)
    }
}

fn collect_screen_tree(
    automation: &UIAutomation,
    preferred_hwnd: isize,
    preferred_pid: u32,
) -> Result<LiveTree, StepError> {
    let (sx, sy, sw, sh) = virtual_screen_bounds();
    let mut nodes = Vec::new();
    let mut elements = Vec::new();
    let mut seen_hwnds: HashSet<isize> = HashSet::new();
    let mut truncated = false;

    let root_el = automation
        .get_root_element()
        .map_err(|e| StepError::Environment(format!("UIA GetRootElement failed: {e}")))?;

    nodes.push(NodeData {
        index: 0,
        parent: None,
        depth: 0,
        subtree_end: 1,
        runtime_id: Vec::new(),
        role: DesktopRole::Window,
        name: "Desktop Screen".to_string(),
        automation_id: None,
        class_name: "DesktopScreen".to_string(),
        value: None,
        enabled: true,
        offscreen: false,
        is_password: false,
        native_hwnd: 0,
        screen_rect: (
            sx,
            sy,
            sx.saturating_add(sw as i32),
            sy.saturating_add(sh as i32),
        ),
        bounds: BoundsRect {
            x: 0,
            y: 0,
            width: sw as i32,
            height: sh as i32,
        },
    });
    elements.push(root_el);

    let active_target = if preferred_hwnd != 0 && preferred_pid != 0 {
        ensure_window_alive(automation, preferred_hwnd, preferred_pid, None)
            .ok()
            .map(|el| (el, preferred_hwnd))
    } else {
        None
    }
    .or_else(|| {
        let fg = HWND::GetForegroundWindow()?;
        let raw = fg.ptr() as isize;
        if raw == 0 {
            return None;
        }
        automation
            .element_from_handle(Handle::from(raw))
            .ok()
            .map(|el| (el, raw))
    });

    if let Some((win_el, target_hwnd)) = active_target
        && let Ok(cache) = build_tree_cache_request(automation)
        && let Ok(cached_win) = win_el.build_updated_cache(&cache)
    {
        seen_hwnds.insert(target_hwnd);
        flatten_cached_element(
            &cached_win,
            Some(0),
            1,
            sx,
            sy,
            &mut nodes,
            &mut elements,
            &mut seen_hwnds,
            &mut truncated,
        );
    }

    for w in enumerate_top_level_windows() {
        if seen_hwnds.contains(&w.hwnd)
            || w.title.is_empty()
            || w.width == 0
            || w.height == 0
            || nodes.len() >= MAX_COLLECTED_NODES
        {
            continue;
        }
        seen_hwnds.insert(w.hwnd);
        let idx = nodes.len();
        nodes.push(NodeData {
            index: idx,
            parent: Some(0),
            depth: 1,
            subtree_end: idx + 1,
            runtime_id: Vec::new(),
            role: DesktopRole::Window,
            name: w.title,
            automation_id: None,
            class_name: w.class_name,
            value: None,
            enabled: true,
            offscreen: false,
            is_password: false,
            native_hwnd: w.hwnd,
            screen_rect: (
                w.left,
                w.top,
                w.left.saturating_add(w.width as i32),
                w.top.saturating_add(w.height as i32),
            ),
            bounds: BoundsRect {
                x: w.left.saturating_sub(sx),
                y: w.top.saturating_sub(sy),
                width: w.width as i32,
                height: w.height as i32,
            },
        });
    }

    if !nodes.is_empty() {
        nodes[0].subtree_end = nodes.len();
    }

    Ok(LiveTree {
        data: TreeData {
            win_left: sx,
            win_top: sy,
            win_width: sw,
            win_height: sh,
            title: "Desktop Screen".to_string(),
            nodes,
            truncated,
        },
        elements,
    })
}

fn ensure_window_alive(
    automation: &UIAutomation,
    hwnd: isize,
    pid: u32,
    exit_status: Option<String>,
) -> Result<UIElement, StepError> {
    if let Some(status) = exit_status {
        return Err(StepError::Environment(format!(
            "desktop window closed: target process (PID {pid}) exited with {status}"
        )));
    }

    match automation.element_from_handle(Handle::from(hwnd)) {
        Ok(win_el) => {
            if let Ok(actual_pid) = win_el.get_process_id()
                && actual_pid != pid
            {
                return Err(StepError::Environment(format!(
                    "desktop window closed: HWND {hwnd} now belongs to PID {actual_pid} instead of {pid}"
                )));
            }
            Ok(win_el)
        }
        Err(err) => Err(classify_uia_error(automation, hwnd, pid, err)),
    }
}

fn classify_uia_error(
    automation: &UIAutomation,
    hwnd: isize,
    pid: u32,
    err: uiautomation::Error,
) -> StepError {
    let code = err.code();
    if matches!(
        code,
        UIA_E_ELEMENTNOTAVAILABLE_HRESULT
            | ERROR_INVALID_WINDOW_HANDLE_HRESULT
            | E_INVALIDARG_HRESULT
    ) {
        return StepError::Environment(format!(
            "desktop window closed: HWND {hwnd} (PID {pid}) is no longer active ({err})"
        ));
    }

    if code == E_ACCESSDENIED_HRESULT {
        // Distinguish stale HWND / exited process from real UIPI elevation mismatch
        // BEFORE reporting access denied (`dec_D4BF13B9660E0339DFA7300BCD`).
        let handle_valid = automation.element_from_handle(Handle::from(hwnd)).is_ok();
        let pid_alive = is_pid_running(pid);
        if !handle_valid || !pid_alive {
            return StepError::Environment(format!(
                "desktop window closed: target HWND {hwnd} (PID {pid}) is no longer active ({err})"
            ));
        }
        return StepError::Environment(format!(
            "access denied (UIPI / elevation mismatch) communicating with desktop window HWND {hwnd} (PID {pid}): {err}"
        ));
    }

    StepError::Environment(format!(
        "desktop UIA communication error with HWND {hwnd} (PID {pid}): {err}"
    ))
}

fn enumerate_owned_visible_hwnds(owner_hwnd: isize, pid: u32) -> Vec<isize> {
    if owner_hwnd == 0 || pid == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let _ = winsafe::EnumWindows(|hwnd| {
        if !hwnd.IsWindowVisible() {
            return true;
        }
        let raw = hwnd.ptr() as isize;
        if raw == 0 || raw == owner_hwnd {
            return true;
        }
        let (_, win_pid) = hwnd.GetWindowThreadProcessId();
        if win_pid != pid {
            return true;
        }
        // Walk up to 4 GW_OWNER hops to catch directly or transitively owned
        // modal dialogs, as well as dialogs owned by a hidden framework parking
        // window (or ownerless dialogs such as `MessageBox(NULL, ...)`) in the
        // same process.
        let mut next_owner = hwnd.GetWindow(co::GW::OWNER).ok();
        let mut matched_owner = false;
        let mut owned_by_other_visible_window = false;
        for _ in 0..4 {
            let Some(parent_owner) = next_owner else {
                break;
            };
            let parent_raw = parent_owner.ptr() as isize;
            if parent_raw == 0 {
                break;
            }
            if parent_raw == owner_hwnd {
                matched_owner = true;
                break;
            }
            if parent_owner.IsWindowVisible() {
                owned_by_other_visible_window = true;
            }
            next_owner = parent_owner.GetWindow(co::GW::OWNER).ok();
        }
        if matched_owner {
            out.push(raw);
            return true;
        }
        if !owned_by_other_visible_window {
            let title = hwnd.GetWindowText().unwrap_or_default();
            let class_name = hwnd.GetClassName().unwrap_or_default();
            let (left, top, width, height) = hwnd
                .GetWindowRect()
                .map(|rc| {
                    (
                        rc.left,
                        rc.top,
                        (rc.right - rc.left).max(0) as u32,
                        (rc.bottom - rc.top).max(0) as u32,
                    )
                })
                .unwrap_or((0, 0, 0, 0));
            let summary = EnumeratedWindow {
                hwnd: raw,
                pid: win_pid,
                title,
                class_name,
                left,
                top,
                width,
                height,
            };
            if is_modal_or_popup_window(&summary) {
                out.push(raw);
            }
        }
        true
    });
    out
}

fn collect_live_tree(
    automation: &UIAutomation,
    win_el: &UIElement,
    pid: u32,
    hwnd: isize,
) -> Result<LiveTree, StepError> {
    let cache = build_tree_cache_request(automation)
        .map_err(|e| StepError::Environment(format!("UIA cache setup failed: {e}")))?;
    let cached_root = win_el
        .build_updated_cache(&cache)
        .map_err(|err| classify_uia_error(automation, hwnd, pid, err))?;

    let win_rect = cached_root
        .get_cached_bounding_rectangle()
        .unwrap_or_default();
    let (win_width, win_height) = rect_dimensions(&win_rect);
    let win_left = win_rect.get_left();
    let win_top = win_rect.get_top();
    let title = cached_root.get_cached_name().unwrap_or_default();

    let mut nodes: Vec<NodeData> = Vec::new();
    let mut elements: Vec<UIElement> = Vec::new();
    let mut seen_hwnds: HashSet<isize> = HashSet::new();
    let mut truncated = false;
    flatten_cached_element(
        &cached_root,
        None,
        0,
        win_left,
        win_top,
        &mut nodes,
        &mut elements,
        &mut seen_hwnds,
        &mut truncated,
    );

    // Some owned modal dialogs (for example WinForms `ShowDialog(this)` without
    // `FixedDialog`, Win32 `MessageBox`, or WPF `Window.ShowDialog`) are exposed
    // by UIA as top-level siblings under the desktop root instead of children of
    // their owner window. Merge any visible owned HWNDs not already present in
    // `seen_hwnds` so snapshots, locators, and clicks reach them seamlessly.
    for owned_hwnd in enumerate_owned_visible_hwnds(hwnd, pid) {
        if seen_hwnds.contains(&owned_hwnd) || nodes.len() >= MAX_COLLECTED_NODES {
            continue;
        }
        if let Ok(owned_root) =
            automation.element_from_handle_build_cache(Handle::from(owned_hwnd), &cache)
        {
            flatten_cached_element(
                &owned_root,
                Some(0),
                1,
                win_left,
                win_top,
                &mut nodes,
                &mut elements,
                &mut seen_hwnds,
                &mut truncated,
            );
        }
    }
    if !nodes.is_empty() {
        nodes[0].subtree_end = nodes.len();
    }

    Ok(LiveTree {
        data: TreeData {
            win_left,
            win_top,
            win_width,
            win_height,
            title,
            nodes,
            truncated,
        },
        elements,
    })
}

fn build_tree_cache_request(automation: &UIAutomation) -> Result<UICacheRequest, String> {
    let cache = automation
        .create_cache_request()
        .map_err(|e| e.to_string())?;
    for prop in [
        UIProperty::RuntimeId,
        UIProperty::BoundingRectangle,
        UIProperty::ProcessId,
        UIProperty::ControlType,
        UIProperty::Name,
        UIProperty::IsEnabled,
        UIProperty::AutomationId,
        UIProperty::ClassName,
        UIProperty::IsPassword,
        UIProperty::NativeWindowHandle,
        UIProperty::IsOffscreen,
        UIProperty::ValueValue,
        UIProperty::ValueIsReadOnly,
    ] {
        cache.add_property(prop).map_err(|e| e.to_string())?;
    }
    cache
        .add_pattern(UIPatternType::Value)
        .map_err(|e| e.to_string())?;
    cache
        .set_element_mode(ElementMode::Full)
        .map_err(|e| e.to_string())?;
    cache
        .set_tree_scope(TreeScope::Subtree)
        .map_err(|e| e.to_string())?;
    Ok(cache)
}

// Recursive tree flattener passes window origin and output buffers explicitly to avoid per-node context cloning.
#[allow(clippy::too_many_arguments)]
fn flatten_cached_element(
    el: &UIElement,
    parent: Option<usize>,
    depth: usize,
    win_left: i32,
    win_top: i32,
    nodes: &mut Vec<NodeData>,
    elements: &mut Vec<UIElement>,
    seen_hwnds: &mut HashSet<isize>,
    truncated: &mut bool,
) {
    if nodes.len() >= MAX_COLLECTED_NODES {
        *truncated = true;
        return;
    }

    let role = el
        .get_cached_control_type()
        .ok()
        .and_then(control_type_to_role)
        .unwrap_or(DesktopRole::Custom);
    let native_hwnd = el
        .get_cached_native_window_handle()
        .map(isize::from)
        .unwrap_or(0);
    if native_hwnd != 0 {
        seen_hwnds.insert(native_hwnd);
    }
    let raw_aid = el.get_cached_automation_id().unwrap_or_default();
    let automation_id = normalize_automation_id(&raw_aid, native_hwnd);
    let name = el.get_cached_name().unwrap_or_default();
    let class_name = el.get_cached_classname().unwrap_or_default();
    let is_password = el.is_cached_password().unwrap_or(false);
    let enabled = el.is_cached_enabled().unwrap_or(true);
    let offscreen = el.is_cached_offscreen().unwrap_or(false);
    let rect = el.get_cached_bounding_rectangle().unwrap_or_default();
    let (w, h) = rect_dimensions(&rect);
    let bounds = BoundsRect {
        x: rect.get_left() - win_left,
        y: rect.get_top() - win_top,
        width: w as i32,
        height: h as i32,
    };

    let value = if !is_password
        && matches!(
            role,
            DesktopRole::Edit
                | DesktopRole::ComboBox
                | DesktopRole::Document
                | DesktopRole::Spinner
        ) {
        el.get_cached_pattern::<UIValuePattern>()
            .ok()
            .and_then(|vp| vp.get_cached_value().ok())
    } else {
        None
    };

    let runtime_id = cached_runtime_id(el);
    let idx = nodes.len();
    nodes.push(NodeData {
        index: idx,
        parent,
        depth,
        subtree_end: idx + 1,
        runtime_id,
        role,
        name,
        automation_id,
        class_name,
        value,
        enabled,
        offscreen,
        is_password,
        native_hwnd,
        screen_rect: (
            rect.get_left(),
            rect.get_top(),
            rect.get_right(),
            rect.get_bottom(),
        ),
        bounds,
    });
    elements.push(el.clone());

    if let Ok(children) = el.get_cached_children() {
        for child in children {
            if nodes.len() >= MAX_COLLECTED_NODES {
                *truncated = true;
                break;
            }
            flatten_cached_element(
                &child,
                Some(idx),
                depth + 1,
                win_left,
                win_top,
                nodes,
                elements,
                seen_hwnds,
                truncated,
            );
        }
    }
    nodes[idx].subtree_end = nodes.len();
}

fn cached_runtime_id(el: &UIElement) -> Vec<i32> {
    if let Ok(variant) = el.get_cached_property_value(UIProperty::RuntimeId)
        && let Ok(UiaValue::ArrayI4(ids)) = variant.get_value()
        && !ids.is_empty()
    {
        return ids;
    }
    el.get_runtime_id().unwrap_or_default()
}

fn normalize_automation_id(raw: &str, native_hwnd: isize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return None;
    }
    if native_hwnd != 0 {
        let hwnd_i32 = native_hwnd as i32;
        let hwnd_u32 = native_hwnd as u32;
        if trimmed == native_hwnd.to_string()
            || trimmed == hwnd_i32.to_string()
            || trimmed == hwnd_u32.to_string()
        {
            return None;
        }
    }
    Some(trimmed.to_string())
}

fn rect_dimensions(rect: &Rect) -> (u32, u32) {
    let w = (rect.get_right() - rect.get_left()).max(0) as u32;
    let h = (rect.get_bottom() - rect.get_top()).max(0) as u32;
    (w, h)
}

fn matches_filter(node: &NodeData, filter: &LocatorFilter) -> bool {
    if let Some(expected_aid) = &filter.automation_id
        && node.automation_id.as_deref() != Some(expected_aid.as_str())
    {
        return false;
    }
    if let Some(expected_role) = filter.role
        && node.role != expected_role
    {
        return false;
    }
    if let Some(expected_name) = &filter.name
        && node.name != *expected_name
    {
        return false;
    }
    if let Some(expected_class) = &filter.class_name
        && node.class_name != *expected_class
    {
        return false;
    }
    if let Some(needle) = &filter.text {
        let lower = needle.to_ascii_lowercase();
        let name_hit = node.name.to_ascii_lowercase().contains(&lower);
        let value_hit = node
            .value
            .as_deref()
            .is_some_and(|v| v.to_ascii_lowercase().contains(&lower));
        if !name_hit && !value_hit {
            return false;
        }
    }
    true
}

fn resolve_node_in_tree(
    tree: &TreeData,
    target: Option<&DesktopLocator>,
    ref_id: Option<&str>,
    refs: &BTreeMap<String, StoredRef>,
) -> Result<Option<usize>, StepError> {
    if let Some(key) = ref_id {
        let stored = refs.get(key).ok_or_else(|| {
            StepError::InvalidArguments(format!(
                "unknown desktop snapshot ref `{key}`; run `da session snapshot` to inspect available controls"
            ))
        })?;
        let found = tree
            .nodes
            .iter()
            .position(|n| !stored.runtime_id.is_empty() && n.runtime_id == stored.runtime_id);
        return Ok(found);
    }

    let locator = target
        .ok_or_else(|| StepError::InvalidArguments("missing desktop locator target".to_string()))?;

    let (start, end) = if let Some(scope) = &locator.within {
        let scope_node = tree
            .nodes
            .iter()
            .filter(|n| matches_filter(n, scope))
            .nth(scope.nth);
        let Some(scope_node) = scope_node else {
            return Ok(None);
        };
        (scope_node.index + 1, scope_node.subtree_end)
    } else {
        (0, tree.nodes.len())
    };

    let matched = tree.nodes[start..end]
        .iter()
        .filter(|n| matches_filter(n, &locator.filter))
        .nth(locator.filter.nth)
        .map(|n| n.index);

    Ok(matched)
}

fn synthesize_locator(idx: usize, nodes: &[NodeData]) -> (Value, bool) {
    let node = &nodes[idx];

    // Tier 1: non-volatile, unique AutomationId within the window.
    if let Some(aid) = &node.automation_id {
        let count = nodes
            .iter()
            .skip(1)
            .filter(|n| n.automation_id.as_deref() == Some(aid.as_str()))
            .count();
        if count == 1 {
            return (json!({ "automation_id": aid }), false);
        }
    }

    // Tier 2: unique (role + name) globally, or scoped within nearest identifiable container.
    if !node.name.is_empty() {
        let global_count = nodes
            .iter()
            .skip(1)
            .filter(|n| n.role == node.role && n.name == node.name)
            .count();
        if global_count == 1 {
            return (
                json!({
                    "role": node.role.as_str(),
                    "name": node.name,
                }),
                false,
            );
        }

        if let Some((within_json, scope_start, scope_end)) = nearest_within_scope(idx, nodes) {
            let scoped_count = nodes[scope_start..scope_end]
                .iter()
                .filter(|n| n.role == node.role && n.name == node.name)
                .count();
            if scoped_count == 1 {
                return (
                    json!({
                        "within": within_json,
                        "role": node.role.as_str(),
                        "name": node.name,
                    }),
                    false,
                );
            }
        }
    }

    // Tier 3: structural fallback using role + optional name/class_name/within + nth (fragile).
    let (within_json, scope_start, scope_end) = nearest_within_scope(idx, nodes)
        .map(|(w, s, e)| (Some(w), s, e))
        .unwrap_or((None, 1.min(nodes.len()), nodes.len()));

    let use_name = !node.name.is_empty();
    let use_class = !use_name && !node.class_name.is_empty();
    let matches_before = nodes[scope_start..idx]
        .iter()
        .filter(|n| {
            n.role == node.role
                && (!use_name || n.name == node.name)
                && (!use_class || n.class_name == node.class_name)
        })
        .count();
    let total_matches = nodes[scope_start..scope_end]
        .iter()
        .filter(|n| {
            n.role == node.role
                && (!use_name || n.name == node.name)
                && (!use_class || n.class_name == node.class_name)
        })
        .count();

    let mut obj = serde_json::Map::new();
    if let Some(w) = within_json {
        obj.insert("within".to_string(), w);
    }
    obj.insert("role".to_string(), json!(node.role.as_str()));
    if use_name {
        obj.insert("name".to_string(), json!(node.name));
    } else if use_class {
        obj.insert("class_name".to_string(), json!(node.class_name));
    }
    if total_matches > 1 || matches_before > 0 {
        obj.insert("nth".to_string(), json!(matches_before));
    }
    (Value::Object(obj), true)
}

fn nearest_within_scope(idx: usize, nodes: &[NodeData]) -> Option<(Value, usize, usize)> {
    let mut cur = nodes[idx].parent;
    while let Some(parent_idx) = cur {
        if parent_idx == 0 {
            break;
        }
        let parent = &nodes[parent_idx];
        if let Some(aid) = &parent.automation_id {
            let count = nodes
                .iter()
                .skip(1)
                .filter(|n| n.automation_id.as_deref() == Some(aid.as_str()))
                .count();
            if count == 1 {
                return Some((
                    json!({ "automation_id": aid }),
                    parent.index + 1,
                    parent.subtree_end,
                ));
            }
        }
        if !parent.name.is_empty() {
            let count = nodes
                .iter()
                .skip(1)
                .filter(|n| n.role == parent.role && n.name == parent.name)
                .count();
            if count == 1 {
                return Some((
                    json!({ "role": parent.role.as_str(), "name": parent.name }),
                    parent.index + 1,
                    parent.subtree_end,
                ));
            }
        }
        cur = parent.parent;
    }
    None
}

fn reverse_lookup_at(
    automation: &UIAutomation,
    tree: &TreeData,
    target_pid: u32,
    screen_pt: Point,
) -> Option<(Value, bool)> {
    let hit = automation.element_from_point(screen_pt).ok()?;
    let hit_pid = hit.get_process_id().ok()?;
    if hit_pid != target_pid {
        return None;
    }

    let walker = automation.get_control_view_walker().ok()?;
    let mut cur = hit;
    for _ in 0..=2 {
        let rid = cur.get_runtime_id().ok()?;
        if let Some(idx) = tree.nodes.iter().position(|n| n.runtime_id == rid) {
            let node = &tree.nodes[idx];
            if node.role.is_interactive() {
                let (loc, fragile) = synthesize_locator(idx, &tree.nodes);
                if !fragile {
                    return Some((loc, false));
                }
                return None;
            }
            if !matches!(node.role, DesktopRole::Text | DesktopRole::Image) {
                // Canvas / Pane / container click must remain coordinate-based (`at`).
                return None;
            }
        }
        cur = walker.get_parent(&cur).ok()?;
    }
    None
}

fn reverse_lookup_in_tree_rect(tree: &TreeData, sx: i32, sy: i32) -> Option<(Value, bool)> {
    let hit_idx = tree
        .nodes
        .iter()
        .skip(1)
        .filter(|n| {
            !n.offscreen
                && n.screen_rect.0 <= sx
                && sx < n.screen_rect.2
                && n.screen_rect.1 <= sy
                && sy < n.screen_rect.3
        })
        .max_by_key(|n| {
            (
                n.depth,
                std::cmp::Reverse(
                    (n.screen_rect.2 - n.screen_rect.0)
                        .saturating_mul(n.screen_rect.3 - n.screen_rect.1),
                ),
            )
        })?
        .index;

    let mut cur = Some(hit_idx);
    for _ in 0..=2 {
        let idx = cur?;
        if idx == 0 {
            break;
        }
        let node = &tree.nodes[idx];
        if node.role.is_interactive() {
            let (loc, fragile) = synthesize_locator(idx, &tree.nodes);
            if !fragile {
                return Some((loc, false));
            }
            return None;
        }
        if !matches!(node.role, DesktopRole::Text | DesktopRole::Image) {
            return None;
        }
        cur = node.parent;
    }
    None
}

fn check_window_point_bounds(tree: &TreeData, point: &DesktopPoint) -> Result<(), StepError> {
    if let Some(expected) = point.window
        && (expected.width != tree.win_width || expected.height != tree.win_height)
    {
        return Err(StepError::Execution(format!(
            "desktop window size {}x{} does not match expected {}x{} in `at.window`",
            tree.win_width, tree.win_height, expected.width, expected.height
        )));
    }
    if point.x < 0
        || point.y < 0
        || point.x >= tree.win_width as i32
        || point.y >= tree.win_height as i32
    {
        return Err(StepError::Execution(format!(
            "coordinates ({}, {}) fall outside target window bounds {}x{}",
            point.x, point.y, tree.win_width, tree.win_height
        )));
    }
    Ok(())
}

fn try_pattern_click(el: &UIElement, role: DesktopRole) -> Result<bool, uiautomation::Error> {
    match role {
        DesktopRole::CheckBox => {
            if let Ok(toggle) = el.get_pattern::<UITogglePattern>() {
                toggle.toggle()?;
                return Ok(true);
            }
        }
        DesktopRole::RadioButton | DesktopRole::TabItem | DesktopRole::ListItem => {
            if let Ok(select) = el.get_pattern::<UISelectionItemPattern>() {
                select.select()?;
                return Ok(true);
            }
        }
        _ => {}
    }

    if let Ok(invoke) = el.get_pattern::<UIInvokePattern>() {
        invoke.invoke()?;
        return Ok(true);
    }

    if matches!(
        role,
        DesktopRole::ComboBox | DesktopRole::MenuItem | DesktopRole::TreeItem
    ) && let Ok(ec) = el.get_pattern::<UIExpandCollapsePattern>()
    {
        ec.expand()?;
        return Ok(true);
    }

    if !matches!(
        role,
        DesktopRole::Edit | DesktopRole::Pane | DesktopRole::Window | DesktopRole::Document
    ) && let Ok(legacy) = el.get_pattern::<UILegacyIAccessiblePattern>()
        && legacy.do_default_action().is_ok()
    {
        return Ok(true);
    }

    Ok(false)
}

fn focus_window(win_el: &UIElement) -> Result<(), uiautomation::Error> {
    if let Ok(wp) = win_el.get_pattern::<UIWindowPattern>()
        && wp.get_window_visual_state().ok() == Some(WindowVisualState::Minimized)
    {
        let _ = wp.set_window_visual_state(WindowVisualState::Normal);
    }
    win_el.set_focus()
}

fn is_point_within_primary_screen(cx: i32, cy: i32) -> bool {
    let screen_w = winsafe::GetSystemMetrics(co::SM::CXSCREEN);
    let screen_h = winsafe::GetSystemMetrics(co::SM::CYSCREEN);
    cx >= 0 && cy >= 0 && cx < screen_w && cy < screen_h
}

fn map_windows_modifier_vk(modifier: DesktopModifier) -> co::VK {
    match modifier {
        DesktopModifier::Ctrl => co::VK::CONTROL,
        DesktopModifier::Shift => co::VK::SHIFT,
        DesktopModifier::Alt => co::VK::MENU,
        DesktopModifier::Meta => co::VK::LWIN,
    }
}

fn send_winsafe_inputs(inputs: &[HwKbMouse]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = winsafe::SendInput(inputs).map_err(|err| err.to_string())?;
    if sent as usize != inputs.len() {
        return Err(format!(
            "SendInput dispatched {sent}/{} input events",
            inputs.len()
        ));
    }
    Ok(())
}

struct ModifierHoldGuard {
    vks: Vec<co::VK>,
}

impl ModifierHoldGuard {
    fn acquire(modifiers: &[DesktopModifier]) -> Result<Self, String> {
        let mut guard = Self {
            vks: Vec::with_capacity(modifiers.len()),
        };
        for &m in modifiers {
            let vk = map_windows_modifier_vk(m);
            send_winsafe_inputs(&[HwKbMouse::Kb(KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: co::KEYEVENTF::NoValue,
                time: 0,
                dwExtraInfo: 0,
            })])?;
            guard.vks.push(vk);
        }
        Ok(guard)
    }

    fn release(mut self) -> Result<(), String> {
        let mut last_err = None;
        while let Some(vk) = self.vks.pop() {
            if let Err(err) = send_winsafe_inputs(&[HwKbMouse::Kb(KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: co::KEYEVENTF::KEYUP,
                time: 0,
                dwExtraInfo: 0,
            })]) {
                last_err = Some(err);
            }
        }
        match last_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for ModifierHoldGuard {
    fn drop(&mut self) {
        while let Some(vk) = self.vks.pop() {
            let _ = send_winsafe_inputs(&[HwKbMouse::Kb(KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: co::KEYEVENTF::KEYUP,
                time: 0,
                dwExtraInfo: 0,
            })]);
        }
    }
}

struct MouseButtonHoldGuard {
    up_flag: Option<co::MOUSEEVENTF>,
}

impl MouseButtonHoldGuard {
    fn press(down_flag: co::MOUSEEVENTF, up_flag: co::MOUSEEVENTF) -> Result<Self, String> {
        send_winsafe_inputs(&[HwKbMouse::Mouse(MOUSEINPUT {
            dx: 0,
            dy: 0,
            mouseData: 0,
            dwFlags: down_flag,
            time: 0,
            dwExtraInfo: 0,
        })])?;
        Ok(Self {
            up_flag: Some(up_flag),
        })
    }

    fn release(mut self) -> Result<(), String> {
        if let Some(flag) = self.up_flag.take() {
            send_winsafe_inputs(&[HwKbMouse::Mouse(MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            })])?;
        }
        Ok(())
    }
}

impl Drop for MouseButtonHoldGuard {
    fn drop(&mut self) {
        if let Some(flag) = self.up_flag.take() {
            let _ = send_winsafe_inputs(&[HwKbMouse::Mouse(MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            })]);
        }
    }
}

fn normalize_virtual_coord_in_bounds(
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
    vw: u32,
    vh: u32,
) -> (i32, i32) {
    let max_x = f64::from(vw.saturating_sub(1).max(1));
    let max_y = f64::from(vh.saturating_sub(1).max(1));
    let dx = ((f64::from(x - vx) * 65535.0) / max_x)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let dy = ((f64::from(y - vy) * 65535.0) / max_y)
        .round()
        .clamp(0.0, 65535.0) as i32;
    (dx, dy)
}

fn normalized_virtual_desktop_coords(pt: Point) -> (i32, i32) {
    let (vx, vy, vw, vh) = virtual_screen_bounds();
    normalize_virtual_coord_in_bounds(pt.get_x(), pt.get_y(), vx, vy, vw, vh)
}

fn send_mouse_move(pt: Point) -> Result<(), String> {
    let (dx, dy) = normalized_virtual_desktop_coords(pt);
    send_winsafe_inputs(&[HwKbMouse::Mouse(MOUSEINPUT {
        dx,
        dy,
        mouseData: 0,
        dwFlags: co::MOUSEEVENTF::MOVE | co::MOUSEEVENTF::ABSOLUTE | co::MOUSEEVENTF::VIRTUALDESK,
        time: 0,
        dwExtraInfo: 0,
    })])
}

fn send_mouse_click(
    pt: Point,
    button: ClickButton,
    modifiers: &[DesktopModifier],
) -> Result<(), String> {
    send_mouse_move(pt)?;
    let mod_guard = ModifierHoldGuard::acquire(modifiers)?;

    let (down, up, count) = match button {
        ClickButton::Left => (co::MOUSEEVENTF::LEFTDOWN, co::MOUSEEVENTF::LEFTUP, 1usize),
        ClickButton::Right => (co::MOUSEEVENTF::RIGHTDOWN, co::MOUSEEVENTF::RIGHTUP, 1usize),
        ClickButton::Double => (co::MOUSEEVENTF::LEFTDOWN, co::MOUSEEVENTF::LEFTUP, 2usize),
        ClickButton::Triple => (co::MOUSEEVENTF::LEFTDOWN, co::MOUSEEVENTF::LEFTUP, 3usize),
    };

    for idx in 0..count {
        if idx > 0 {
            thread::sleep(Duration::from_millis(30));
        }
        send_winsafe_inputs(&[
            HwKbMouse::Mouse(MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: down,
                time: 0,
                dwExtraInfo: 0,
            }),
            HwKbMouse::Mouse(MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: up,
                time: 0,
                dwExtraInfo: 0,
            }),
        ])?;
    }

    mod_guard.release()
}

fn send_mouse_scroll(pt: Point, delta_x: f64, delta_y: f64) -> Result<(), String> {
    send_mouse_move(pt)?;
    let v_notches = super::scroll_delta_to_notches(delta_y);
    let h_notches = super::scroll_delta_to_notches(delta_x);

    // Win32 WM_MOUSEWHEEL: +120 scrolls UP, -120 scrolls DOWN (opposite of delta_y).
    if v_notches != 0 {
        let step_data = if v_notches > 0 { -120i32 } else { 120i32 } as u32;
        let events: Vec<HwKbMouse> = (0..v_notches.unsigned_abs())
            .map(|_| {
                HwKbMouse::Mouse(MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: step_data,
                    dwFlags: co::MOUSEEVENTF::WHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                })
            })
            .collect();
        send_winsafe_inputs(&events)?;
    }

    // Win32 WM_MOUSEHWHEEL: +120 scrolls RIGHT, -120 scrolls LEFT (same sign as delta_x).
    if h_notches != 0 {
        let step_data = if h_notches > 0 { 120i32 } else { -120i32 } as u32;
        let events: Vec<HwKbMouse> = (0..h_notches.unsigned_abs())
            .map(|_| {
                HwKbMouse::Mouse(MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: step_data,
                    dwFlags: co::MOUSEEVENTF::HWHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                })
            })
            .collect();
        send_winsafe_inputs(&events)?;
    }
    Ok(())
}

fn send_mouse_drag(
    from: Point,
    to: Point,
    button: DragButton,
    steps: u32,
    duration_ms: u64,
) -> Result<(), String> {
    let (down, up) = match button {
        DragButton::Left => (co::MOUSEEVENTF::LEFTDOWN, co::MOUSEEVENTF::LEFTUP),
        DragButton::Right => (co::MOUSEEVENTF::RIGHTDOWN, co::MOUSEEVENTF::RIGHTUP),
        DragButton::Middle => (co::MOUSEEVENTF::MIDDLEDOWN, co::MOUSEEVENTF::MIDDLEUP),
    };
    send_mouse_move(from)?;
    let btn_guard = MouseButtonHoldGuard::press(down, up)?;
    let delay = super::drag_step_delay(duration_ms, steps);
    for (x, y) in super::interpolate_drag_points(
        (from.get_x(), from.get_y()),
        (to.get_x(), to.get_y()),
        steps,
    ) {
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        send_mouse_move(Point::new(x, y))?;
    }
    btn_guard.release()
}

fn open_windows_clipboard(
    deadline: Instant,
) -> Result<winsafe::guard::CloseClipboardGuard, StepError> {
    loop {
        match HWND::NULL.OpenClipboard() {
            Ok(guard) => return Ok(guard),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(StepError::Timeout(format!(
                        "timed out opening Windows clipboard: {err}"
                    )));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn decode_utf16_le_nul_terminated(raw: &[u8]) -> String {
    let mut units = Vec::with_capacity(raw.len() / 2);
    for chunk in raw.as_chunks::<2>().0 {
        let unit = u16::from_le_bytes(*chunk);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

fn capture_display_png(
    tree: Option<&TreeData>,
    mask_inputs: bool,
) -> Result<(Vec<u8>, u32, u32, usize), StepError> {
    let mut rgb = win_screenshot::capture::capture_display().map_err(|err| {
        StepError::Environment(format!(
            "failed to capture full Windows desktop screen ({err:?}): ensure `da` runs on an unlocked active interactive desktop"
        ))
    })?;
    let width = rgb.width;
    let height = rgb.height;
    let expected_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if rgb.pixels.len() < expected_len {
        return Err(StepError::Environment(
            "desktop screen capture returned incomplete RGBA buffer".to_string(),
        ));
    }
    for px in rgb.pixels[..expected_len].as_chunks_mut::<4>().0 {
        px[3] = 255;
    }

    let mut masked_count = 0usize;
    if mask_inputs && let Some(tree) = tree {
        for node in &tree.nodes {
            if !should_mask_node(node) {
                continue;
            }
            if mask_rgba_rect(&mut rgb.pixels[..expected_len], width, height, node.bounds) {
                masked_count += 1;
            }
        }
    }

    let mut png_bytes = Vec::new();
    {
        let writer = BufWriter::new(&mut png_bytes);
        let mut encoder = png::Encoder::new(writer, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png_writer = encoder
            .write_header()
            .map_err(|err| StepError::Execution(format!("PNG header error: {err}")))?;
        png_writer
            .write_image_data(&rgb.pixels[..expected_len])
            .map_err(|err| StepError::Execution(format!("PNG encode error: {err}")))?;
    }
    Ok((png_bytes, width, height, masked_count))
}

fn format_desktop_input_error(action: &str, raw_err: &str) -> String {
    let lower = raw_err.to_ascii_lowercase();
    let is_access_denied = lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("e_accessdenied")
        || lower.contains("0x80070005")
        || raw_err.contains("拒绝访问");
    if is_access_denied {
        format!(
            "{action} failed: {raw_err} (Windows blocked SendInput: ensure the target window is not elevated above `da` (UIPI) and that `da` runs on an unlocked active interactive desktop; prefer semantic UIA locators or snapshot refs when possible)"
        )
    } else {
        format!("{action} failed: {raw_err}")
    }
}

fn capture_window_png(
    tree: &TreeData,
    hwnd: isize,
    mask_inputs: bool,
) -> Result<(Vec<u8>, u32, u32, usize), StepError> {
    let mut rgb = win_screenshot::capture::capture_window(hwnd).map_err(|err| {
        StepError::Environment(format!(
            "failed to capture desktop window screenshot (HWND {hwnd}): {err}"
        ))
    })?;
    let width = rgb.width;
    let height = rgb.height;
    let expected_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if rgb.pixels.len() < expected_len {
        return Err(StepError::Environment(
            "desktop window capture returned incomplete RGBA buffer".to_string(),
        ));
    }

    // Normalize DPI-virtualized windows before forcing alpha or applying UIA
    // masks: on high-DPI displays (e.g. 125%/150%), `PrintWindow` renders a
    // 96-DPI window into only the top-left logical sub-rectangle while leaving
    // an unpainted `[0,0,0,0]` L-border on the right and bottom.
    normalize_dpi_virtualized_capture(&mut rgb.pixels[..expected_len], width, height, hwnd);

    // GDI PrintWindow can leave byte 3 (alpha) as 0; force opaque pixels so
    // PNG viewers and decoders observe crisp RGB values plus solid black masks.
    for px in rgb.pixels[..expected_len].as_chunks_mut::<4>().0 {
        px[3] = 255;
    }

    let mut masked_count = 0usize;
    if mask_inputs {
        for node in &tree.nodes {
            if !should_mask_node(node) {
                continue;
            }
            if mask_rgba_rect(&mut rgb.pixels[..expected_len], width, height, node.bounds) {
                masked_count += 1;
            }
        }
    }

    let mut png_bytes = Vec::new();
    {
        let writer = BufWriter::new(&mut png_bytes);
        let mut encoder = png::Encoder::new(writer, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png_writer = encoder
            .write_header()
            .map_err(|err| StepError::Execution(format!("PNG header error: {err}")))?;
        png_writer
            .write_image_data(&rgb.pixels[..expected_len])
            .map_err(|err| StepError::Execution(format!("PNG encode error: {err}")))?;
    }

    Ok((png_bytes, width, height, masked_count))
}

fn query_window_dpi(target_hwnd: isize) -> Option<u32> {
    let mut found: Option<u32> = None;
    let _ = winsafe::EnumWindows(|hwnd| {
        if hwnd.ptr() as isize == target_hwnd {
            let dpi = hwnd.GetDpiForWindow();
            if dpi > 0 {
                found = Some(dpi);
            }
            return false;
        }
        true
    });
    found
}

fn detect_unpainted_l_border(
    pixels: &[u8],
    width: u32,
    height: u32,
    win_dpi: u32,
    desktop_dpi: u32,
) -> Option<(u32, u32)> {
    let w = width as usize;
    let h = height as usize;
    if w < 16 || h < 16 || pixels.len() < w * h * 4 {
        return None;
    }

    let mut max_x: Option<usize> = None;
    let mut max_y: Option<usize> = None;
    for y in 0..h {
        let row = &pixels[y * w * 4..(y + 1) * w * 4];
        for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
            if *px != [0, 0, 0, 0] {
                max_x = Some(max_x.map_or(x, |cur| cur.max(x)));
                max_y = Some(y);
            }
        }
    }

    let cw = (max_x? + 1) as u32;
    let ch = (max_y? + 1) as u32;
    if cw == 0 || ch == 0 || cw >= width || ch >= height {
        return None;
    }

    let sx = f64::from(width) / f64::from(cw);
    let sy = f64::from(height) / f64::from(ch);
    if !(1.10..=4.0).contains(&sx) || (sx - sy).abs() > 0.04 {
        return None;
    }

    if desktop_dpi > win_dpi && win_dpi > 0 {
        let expected = f64::from(desktop_dpi) / f64::from(win_dpi);
        if (sx - expected).abs() > 0.05 || (sy - expected).abs() > 0.05 {
            return None;
        }
    }

    Some((cw, ch))
}

fn upscale_top_left_rgba_in_place(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    src_w: u32,
    src_h: u32,
) {
    let w = width as usize;
    let h = height as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;
    if sw == 0 || sh == 0 || sw > w || sh > h || pixels.len() < w * h * 4 {
        return;
    }

    let mut src = Vec::with_capacity(sw * sh * 4);
    for y in 0..sh {
        let row_start = y * w * 4;
        src.extend_from_slice(&pixels[row_start..row_start + sw * 4]);
    }

    let scale_x = f64::from(src_w) / f64::from(width);
    let scale_y = f64::from(src_h) / f64::from(height);

    for dy in 0..h {
        let sy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - (y0 as f64);
        for dx in 0..w {
            let sx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - (x0 as f64);

            let i00 = (y0 * sw + x0) * 4;
            let i10 = (y0 * sw + x1) * 4;
            let i01 = (y1 * sw + x0) * 4;
            let i11 = (y1 * sw + x1) * 4;
            let dst = (dy * w + dx) * 4;
            for c in 0..4 {
                let top = f64::from(src[i00 + c])
                    + (f64::from(src[i10 + c]) - f64::from(src[i00 + c])) * fx;
                let bot = f64::from(src[i01 + c])
                    + (f64::from(src[i11 + c]) - f64::from(src[i01 + c])) * fx;
                pixels[dst + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn normalize_dpi_virtualized_capture(pixels: &mut [u8], width: u32, height: u32, hwnd: isize) {
    let Some(win_dpi) = query_window_dpi(hwnd) else {
        return;
    };
    let desktop_dpi = winsafe::HWND::GetDesktopWindow().GetDpiForWindow();
    if desktop_dpi > 0 && win_dpi >= desktop_dpi {
        return;
    }
    let Some((cw, ch)) = detect_unpainted_l_border(pixels, width, height, win_dpi, desktop_dpi)
    else {
        return;
    };
    upscale_top_left_rgba_in_place(pixels, width, height, cw, ch);
}

fn should_mask_node(node: &NodeData) -> bool {
    if node.is_password || node.role == DesktopRole::Edit {
        return true;
    }
    let class_lower = node.class_name.to_ascii_lowercase();
    class_lower == "edit" || class_lower.contains("richedit")
}

fn mask_rgba_rect(pixels: &mut [u8], width: u32, height: u32, bounds: BoundsRect) -> bool {
    let x0 = bounds.x.max(0).min(width as i32) as u32;
    let y0 = bounds.y.max(0).min(height as i32) as u32;
    let x1 = (bounds.x + bounds.width).max(0).min(width as i32) as u32;
    let y1 = (bounds.y + bounds.height).max(0).min(height as i32) as u32;
    if x1 <= x0 || y1 <= y0 {
        return false;
    }
    for y in y0..y1 {
        let row_start = ((y * width + x0) * 4) as usize;
        let row_end = ((y * width + x1) * 4) as usize;
        for px in pixels[row_start..row_end].as_chunks_mut::<4>().0 {
            *px = [0, 0, 0, 255];
        }
    }
    true
}

fn node_summary(node: &NodeData) -> Value {
    json!({
        "role": node.role.as_str(),
        "name": node.name,
        "value": if node.is_password { Value::Null } else { node.value.clone().map(Value::String).unwrap_or(Value::Null) },
        "automation_id": node.automation_id,
        "class_name": if node.class_name.is_empty() { Value::Null } else { Value::String(node.class_name.clone()) },
        "bounds": node.bounds,
        "enabled": node.enabled,
        "is_password": node.is_password,
    })
}

fn build_nested_tree_json(
    tree: &TreeData,
    idx: usize,
    base_depth: usize,
    max_depth: usize,
    ref_by_idx: &HashMap<usize, String>,
) -> Value {
    let node = &tree.nodes[idx];
    let rel_depth = node.depth.saturating_sub(base_depth);
    let mut children = Vec::new();
    if rel_depth < max_depth {
        let mut child_idx = idx + 1;
        while child_idx < node.subtree_end {
            children.push(build_nested_tree_json(
                tree, child_idx, base_depth, max_depth, ref_by_idx,
            ));
            child_idx = tree.nodes[child_idx].subtree_end;
        }
    }
    let mut obj = serde_json::Map::new();
    if let Some(r) = ref_by_idx.get(&idx) {
        obj.insert("ref".to_string(), json!(r));
    }
    obj.insert("role".to_string(), json!(node.role.as_str()));
    if !node.name.is_empty() {
        obj.insert("name".to_string(), json!(node.name));
    }
    if let Some(aid) = &node.automation_id {
        obj.insert("automation_id".to_string(), json!(aid));
    }
    if node.is_password {
        obj.insert("is_password".to_string(), json!(true));
    } else if let Some(val) = &node.value {
        obj.insert("value".to_string(), json!(val));
    }
    if !children.is_empty() {
        obj.insert("children".to_string(), Value::Array(children));
    }
    Value::Object(obj)
}

fn spawn_direct(
    command_path: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: &BTreeMap<String, String>,
    raw_command: &str,
) -> Result<Child, StepError> {
    let mut cmd = Command::new(command_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if !env.is_empty() {
        cmd.envs(env);
    }
    cmd.spawn().map_err(|err| {
        StepError::Environment(format!(
            "failed to launch desktop command `{raw_command}`: {err}"
        ))
    })
}

fn windows_system_tool(parts: &[&str], fallback: &str) -> std::path::PathBuf {
    let Some(root) = std::env::var_os("SystemRoot") else {
        return std::path::PathBuf::from(fallback);
    };
    let mut path = std::path::PathBuf::from(root).join("System32");
    for part in parts {
        path = path.join(part);
    }
    if path.is_file() {
        path
    } else {
        std::path::PathBuf::from(fallback)
    }
}

fn spawn_detached_via_powershell(
    command_path: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<(u32, i64), String> {
    let arg_line = args
        .iter()
        .map(|arg| quote_windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");

    let script = concat!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); ",
        "$exe = $env:DA_DESKTOP_LAUNCH_EXE; ",
        "$argStr = $env:DA_DESKTOP_LAUNCH_ARGS; ",
        "$cwd = $env:DA_DESKTOP_LAUNCH_CWD; ",
        "Remove-Item Env:DA_DESKTOP_LAUNCH_EXE,Env:DA_DESKTOP_LAUNCH_ARGS,Env:DA_DESKTOP_LAUNCH_CWD -ErrorAction SilentlyContinue; ",
        "$sp = @{ FilePath = $exe; PassThru = $true }; ",
        "if ($argStr) { $sp.ArgumentList = $argStr }; ",
        "if ($cwd) { $sp.WorkingDirectory = $cwd }; ",
        "$p = Start-Process @sp; ",
        "[Console]::Out.Write(([string]$p.Id) + ':' + [string]$p.StartTime.ToFileTimeUtc())"
    );

    let ps = windows_system_tool(
        &["WindowsPowerShell", "v1.0", "powershell.exe"],
        "powershell.exe",
    );
    let mut cmd = Command::new(&ps);
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !env.is_empty() {
        cmd.envs(env);
    }
    cmd.env("DA_DESKTOP_LAUNCH_EXE", command_path);
    if !arg_line.is_empty() {
        cmd.env("DA_DESKTOP_LAUNCH_ARGS", &arg_line);
    } else {
        cmd.env_remove("DA_DESKTOP_LAUNCH_ARGS");
    }
    if let Some(dir) = cwd {
        cmd.env("DA_DESKTOP_LAUNCH_CWD", dir);
    } else {
        cmd.env_remove("DA_DESKTOP_LAUNCH_CWD");
    }

    let output = cmd
        .output()
        .map_err(|e| format!("failed to spawn `{}`: {e}", ps.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("powershell Start-Process exited with {}", output.status)
        } else {
            stderr
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_detached_launch_output(&stdout)
}

fn parse_detached_launch_output(raw: &str) -> Result<(u32, i64), String> {
    let trimmed = raw.trim();
    let Some((pid_part, ticks_part)) = trimmed.split_once(':') else {
        return Err(format!(
            "invalid PID/StartTime payload from Start-Process `{trimmed}`"
        ));
    };
    let pid = pid_part
        .trim()
        .parse::<u32>()
        .map_err(|e| format!("invalid PID from Start-Process `{trimmed}`: {e}"))?;
    if pid == 0 {
        return Err("Start-Process returned invalid PID 0".to_string());
    }
    let start_filetime = ticks_part
        .trim()
        .parse::<i64>()
        .map_err(|e| format!("invalid StartTime FILETIME from Start-Process `{trimmed}`: {e}"))?;
    if start_filetime <= 0 {
        return Err(format!(
            "Start-Process returned non-positive StartTime FILETIME `{start_filetime}`"
        ));
    }
    Ok((pid, start_filetime))
}

fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            out.push_str(&"\\".repeat(backslashes));
            backslashes = 0;
            out.push(ch);
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn terminate_pid_or_child(
    child: Option<&mut Child>,
    pid: u32,
    expected_start_filetime: Option<i64>,
) {
    if let Some(c) = child {
        let _ = terminate_owned_child(c, pid);
    } else {
        let _ = terminate_owned_detached_pid(pid, expected_start_filetime);
    }
}

fn resolve_command(raw: &str, base_dir: &Path) -> String {
    let p = Path::new(raw);
    if p.is_absolute() {
        return raw.to_string();
    }
    if raw.contains('\\') || raw.contains('/') {
        let joined = base_dir.join(p);
        return joined.to_string_lossy().into_owned();
    }
    let candidate = base_dir.join(p);
    if candidate.is_file() {
        candidate.to_string_lossy().into_owned()
    } else {
        raw.to_string()
    }
}

fn pid_executable_map_for_pids(pids: &[u32]) -> HashMap<u32, String> {
    let mut query: Vec<Pid> = pids
        .iter()
        .copied()
        .filter(|&pid| pid != 0)
        .map(Pid::from_u32)
        .collect();
    query.sort_unstable();
    query.dedup();
    if query.is_empty() {
        return HashMap::new();
    }
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&query),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.processes()
        .iter()
        .map(|(pid, proc_info)| {
            (
                pid.as_u32(),
                proc_info.name().to_string_lossy().into_owned(),
            )
        })
        .collect()
}

fn collect_process_tree_pids(root_pid: u32, min_start_epoch_secs: u64) -> HashSet<u32> {
    let mut tree = HashSet::new();
    if root_pid == 0 {
        return tree;
    }
    tree.insert(root_pid);

    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let root_running = sys.process(Pid::from_u32(root_pid)).is_some();
    let min_start = min_start_epoch_secs.saturating_sub(2);

    loop {
        let mut added = false;
        for (pid, proc_info) in sys.processes() {
            let child_pid = pid.as_u32();
            if child_pid == 0 || tree.contains(&child_pid) {
                continue;
            }
            let Some(parent) = proc_info.parent().map(|p| p.as_u32()) else {
                continue;
            };
            if !tree.contains(&parent) {
                continue;
            }
            // If the launcher PID has already exited, require the child to have started
            // around or after launch time so a pre-existing process with an ancient dead
            // parent PID cannot match on PID reuse.
            let started = proc_info.start_time();
            if !root_running && min_start_epoch_secs > 0 && started > 0 && started < min_start {
                continue;
            }
            if is_pid_handle_signaled_exited(child_pid) {
                continue;
            }
            tree.insert(child_pid);
            added = true;
        }
        if !added {
            break;
        }
    }
    tree
}

fn has_living_descendants(root_pid: u32, launch_epoch_secs: u64) -> bool {
    collect_process_tree_pids(root_pid, launch_epoch_secs)
        .into_iter()
        .any(|pid| pid != root_pid)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessIdentityMatch {
    /// Live process has the exact recorded creation FILETIME (`100ns` UTC ticks).
    Matches,
    /// No process with `pid` is currently running.
    NotRunning,
    /// A live process holds `pid`, but its creation FILETIME differs (PID reused).
    Reused,
    /// Probe could not determine whether `pid` matches (fail-closed).
    Unknown,
}

const IDENTITY_PROBE_ATTEMPTS: usize = 3;
const IDENTITY_PROBE_INTERVAL: Duration = Duration::from_millis(100);
const TASKKILL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STILL_ACTIVE_EXIT_CODE: u32 = 259;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeIdentityOutcome {
    Resolved(ProcessIdentityMatch),
    FallbackCim,
}

fn filetime_to_positive_i64(ft: FILETIME) -> Option<i64> {
    let ticks = i64::try_from(u64::from(ft)).ok()?;
    (ticks > 0).then_some(ticks)
}

fn evaluate_windows_pid_exists(
    self_present: bool,
    target_present: bool,
    target_exited: bool,
) -> Option<bool> {
    if !self_present {
        return None;
    }
    Some(target_present && !target_exited)
}

fn is_pid_handle_signaled_exited(pid: u32) -> bool {
    let Ok(handle) = HPROCESS::OpenProcess(co::PROCESS::SYNCHRONIZE, false, pid) else {
        return false;
    };
    matches!(handle.WaitForSingleObject(Some(0)), Ok(co::WAIT::OBJECT_0))
}

fn windows_pid_exists(pid: u32) -> Option<bool> {
    if pid == 0 {
        return Some(false);
    }
    let self_pid = Pid::from_u32(std::process::id());
    let target_pid = Pid::from_u32(pid);
    let mut sys = System::new();
    let query = if target_pid == self_pid {
        vec![self_pid]
    } else {
        vec![target_pid, self_pid]
    };
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&query),
        true,
        ProcessRefreshKind::nothing(),
    );
    let self_present = sys.process(self_pid).is_some();
    let target_present = sys.process(target_pid).is_some();
    let target_exited =
        target_present && target_pid != self_pid && is_pid_handle_signaled_exited(pid);
    evaluate_windows_pid_exists(self_present, target_present, target_exited)
}

fn is_pid_running(pid: u32) -> bool {
    windows_pid_exists(pid).unwrap_or(false)
}

enum OpenedProcessHandle {
    WithSynchronize(CloseHandleGuard<HPROCESS>),
    QueryOnly(CloseHandleGuard<HPROCESS>),
}

fn open_process_for_identity(pid: u32) -> Result<OpenedProcessHandle, co::ERROR> {
    match HPROCESS::OpenProcess(
        co::PROCESS::QUERY_LIMITED_INFORMATION | co::PROCESS::SYNCHRONIZE,
        false,
        pid,
    ) {
        Ok(handle) => Ok(OpenedProcessHandle::WithSynchronize(handle)),
        Err(co::ERROR::ACCESS_DENIED) => {
            HPROCESS::OpenProcess(co::PROCESS::QUERY_LIMITED_INFORMATION, false, pid)
                .map(OpenedProcessHandle::QueryOnly)
        }
        Err(err) => Err(err),
    }
}

fn check_opened_handle_still_running(handle: &OpenedProcessHandle) -> Result<bool, co::ERROR> {
    match handle {
        OpenedProcessHandle::WithSynchronize(h) => match h.WaitForSingleObject(Some(0))? {
            co::WAIT::OBJECT_0 => Ok(false),
            co::WAIT::TIMEOUT => Ok(true),
            _ => Err(co::ERROR::INVALID_HANDLE),
        },
        OpenedProcessHandle::QueryOnly(h) => Ok(h.GetExitCodeProcess()? == STILL_ACTIVE_EXIT_CODE),
    }
}

fn opened_handle_creation_filetime(handle: &OpenedProcessHandle) -> Result<FILETIME, co::ERROR> {
    let h = match handle {
        OpenedProcessHandle::WithSynchronize(h) | OpenedProcessHandle::QueryOnly(h) => h,
    };
    let (creation, _, _, _) = h.GetProcessTimes()?;
    Ok(creation)
}

fn classify_native_process_times(
    still_running: bool,
    creation_ticks: Option<i64>,
    expected_start_filetime: i64,
) -> ProcessIdentityMatch {
    if expected_start_filetime <= 0 {
        return ProcessIdentityMatch::Unknown;
    }
    if !still_running {
        return ProcessIdentityMatch::NotRunning;
    }
    match creation_ticks {
        Some(ticks) if ticks > 0 && ticks == expected_start_filetime => {
            ProcessIdentityMatch::Matches
        }
        Some(ticks) if ticks > 0 => ProcessIdentityMatch::Reused,
        _ => ProcessIdentityMatch::Unknown,
    }
}

fn classify_open_process_error(
    err: co::ERROR,
    pid_exists_fallback: Option<bool>,
) -> NativeIdentityOutcome {
    if err == co::ERROR::ACCESS_DENIED {
        return NativeIdentityOutcome::FallbackCim;
    }
    if err == co::ERROR::INVALID_PARAMETER {
        return match pid_exists_fallback {
            Some(false) => NativeIdentityOutcome::Resolved(ProcessIdentityMatch::NotRunning),
            Some(true) => NativeIdentityOutcome::FallbackCim,
            None => NativeIdentityOutcome::Resolved(ProcessIdentityMatch::Unknown),
        };
    }
    NativeIdentityOutcome::Resolved(ProcessIdentityMatch::Unknown)
}

fn parse_process_identity_probe(
    stdout: &str,
    expected_start_filetime: i64,
) -> ProcessIdentityMatch {
    let trimmed = stdout.trim();
    if expected_start_filetime <= 0 {
        return ProcessIdentityMatch::Unknown;
    }
    if trimmed == "ABSENT" {
        return ProcessIdentityMatch::NotRunning;
    }
    if let Some(rest) = trimmed.strip_prefix("EXACT:") {
        let Ok(ticks) = rest.trim().parse::<i64>() else {
            return ProcessIdentityMatch::Unknown;
        };
        if ticks <= 0 {
            return ProcessIdentityMatch::Unknown;
        }
        return if ticks == expected_start_filetime {
            ProcessIdentityMatch::Matches
        } else {
            ProcessIdentityMatch::Reused
        };
    }
    if let Some(rest) = trimmed.strip_prefix("CIM:") {
        let Ok(ticks) = rest.trim().parse::<i64>() else {
            return ProcessIdentityMatch::Unknown;
        };
        if ticks <= 0 {
            return ProcessIdentityMatch::Unknown;
        }
        // WMI CreationDate has 1-microsecond (10 FILETIME-tick) precision. When
        // OpenProcess cannot read the process times (for example, PID recycled by
        // an elevated or system process), a >= 10-tick difference proves PID reuse;
        // otherwise stay fail-closed (`Unknown`) and never issue taskkill.
        return if expected_start_filetime.abs_diff(ticks) >= 10 {
            ProcessIdentityMatch::Reused
        } else {
            ProcessIdentityMatch::Unknown
        };
    }
    ProcessIdentityMatch::Unknown
}

fn probe_windows_process_identity_cim_fallback(
    pid: u32,
    expected_start_filetime: i64,
) -> ProcessIdentityMatch {
    let ps = windows_system_tool(
        &["WindowsPowerShell", "v1.0", "powershell.exe"],
        "powershell.exe",
    );
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $cim = Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}' -ErrorAction SilentlyContinue; \
         if ($null -eq $cim) {{ \
             if ($null -eq (Get-Process -Id {pid} -ErrorAction SilentlyContinue)) {{ [Console]::Out.Write('ABSENT') }} \
             else {{ [Console]::Out.Write('UNKNOWN') }} \
         }} elseif ($null -ne $cim.CreationDate) {{ \
             [Console]::Out.Write('CIM:' + [string]$cim.CreationDate.ToFileTimeUtc()) \
         }} else {{ \
             [Console]::Out.Write('UNKNOWN') \
         }}"
    );
    let Ok(output) = Command::new(ps)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return ProcessIdentityMatch::Unknown;
    };
    if !output.status.success() {
        return ProcessIdentityMatch::Unknown;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_process_identity_probe(&stdout, expected_start_filetime)
}

fn probe_windows_process_identity(pid: u32, expected_start_filetime: i64) -> ProcessIdentityMatch {
    if pid == 0 || expected_start_filetime <= 0 {
        return ProcessIdentityMatch::Unknown;
    }
    match open_process_for_identity(pid) {
        Ok(handle) => {
            let Ok(still_running) = check_opened_handle_still_running(&handle) else {
                return ProcessIdentityMatch::Unknown;
            };
            if !still_running {
                return ProcessIdentityMatch::NotRunning;
            }
            let creation_ticks = opened_handle_creation_filetime(&handle)
                .ok()
                .and_then(filetime_to_positive_i64);
            classify_native_process_times(still_running, creation_ticks, expected_start_filetime)
        }
        Err(err) => {
            let exists_fallback = if err == co::ERROR::INVALID_PARAMETER {
                windows_pid_exists(pid)
            } else {
                None
            };
            match classify_open_process_error(err, exists_fallback) {
                NativeIdentityOutcome::Resolved(result) => result,
                NativeIdentityOutcome::FallbackCim => {
                    probe_windows_process_identity_cim_fallback(pid, expected_start_filetime)
                }
            }
        }
    }
}

fn query_exact_process_start_filetime(pid: u32) -> Result<i64, String> {
    if pid == 0 {
        return Err("cannot query StartTime for PID 0".to_string());
    }
    let handle = open_process_for_identity(pid)
        .map_err(|err| format!("failed to open PID {pid} to query StartTime: {err}"))?;
    let still_running = check_opened_handle_still_running(&handle)
        .map_err(|err| format!("failed to verify liveness of PID {pid}: {err}"))?;
    if !still_running {
        return Err(format!(
            "could not query StartTime for PID {pid}: process has already exited"
        ));
    }
    let creation = opened_handle_creation_filetime(&handle)
        .map_err(|err| format!("failed to query StartTime for PID {pid}: {err}"))?;
    filetime_to_positive_i64(creation)
        .ok_or_else(|| format!("non-positive StartTime FILETIME for PID {pid}"))
}

fn validate_owned_start_filetime(
    pid: u32,
    process_start_filetime: Option<i64>,
) -> Result<i64, String> {
    if pid == 0 {
        return Err("cannot verify or terminate owned desktop PID 0: invalid PID".to_string());
    }
    process_start_filetime.filter(|&ticks| ticks > 0).ok_or_else(|| {
        format!(
            "cannot verify or terminate owned desktop PID {pid}: session handle is missing valid `process_start_filetime`"
        )
    })
}

fn settle_process_identity_with<P, S>(
    pid: u32,
    expected_start_filetime: i64,
    probe: &mut P,
    sleep: &mut S,
) -> ProcessIdentityMatch
where
    P: FnMut(u32, i64) -> ProcessIdentityMatch,
    S: FnMut(Duration),
{
    let mut last = ProcessIdentityMatch::Unknown;
    for attempt in 0..IDENTITY_PROBE_ATTEMPTS {
        last = probe(pid, expected_start_filetime);
        if last != ProcessIdentityMatch::Unknown {
            return last;
        }
        if attempt + 1 < IDENTITY_PROBE_ATTEMPTS {
            sleep(IDENTITY_PROBE_INTERVAL);
        }
    }
    last
}

fn run_windows_taskkill(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    let taskkill = windows_system_tool(&["taskkill.exe"], "taskkill");
    Command::new(taskkill)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

fn terminate_owned_child(child: &mut Child, pid: u32) -> Result<(), String> {
    if child.try_wait().map_err(|e| e.to_string())?.is_some() {
        return Ok(());
    }
    // `child` holds an open Win32 process HANDLE until dropped, preventing the
    // kernel from recycling `pid` while `taskkill` terminates its process tree.
    let _ = run_windows_taskkill(&["/PID", &pid.to_string(), "/T", "/F"]);
    let _ = child.kill();
    child
        .wait()
        .map(|_| ())
        .map_err(|err| format!("failed waiting for owned desktop child PID {pid}: {err}"))
}

fn terminate_owned_detached_pid(
    pid: u32,
    expected_start_filetime: Option<i64>,
) -> Result<(), String> {
    terminate_owned_detached_pid_with_ops(
        pid,
        expected_start_filetime,
        TASKKILL_WAIT_TIMEOUT,
        windows_pid_exists,
        probe_windows_process_identity,
        run_windows_taskkill,
        thread::sleep,
    )
}

// Injects OS process probes and `taskkill` so unit tests can exercise PID-reuse and fail-closed paths deterministically.
#[allow(clippy::too_many_arguments)]
fn terminate_owned_detached_pid_with_ops<E, P, K, S>(
    pid: u32,
    expected_start_filetime: Option<i64>,
    wait_timeout: Duration,
    mut pid_exists: E,
    mut probe_identity: P,
    mut run_taskkill: K,
    mut sleep: S,
) -> Result<(), String>
where
    E: FnMut(u32) -> Option<bool>,
    P: FnMut(u32, i64) -> ProcessIdentityMatch,
    K: FnMut(&[&str]) -> std::io::Result<std::process::ExitStatus>,
    S: FnMut(Duration),
{
    let expected_ticks = validate_owned_start_filetime(pid, expected_start_filetime)?;

    if pid_exists(pid) == Some(false) {
        return Ok(());
    }

    match settle_process_identity_with(pid, expected_ticks, &mut probe_identity, &mut sleep) {
        ProcessIdentityMatch::NotRunning | ProcessIdentityMatch::Reused => return Ok(()),
        ProcessIdentityMatch::Unknown => {
            if pid_exists(pid) == Some(false) {
                return Ok(());
            }
            return Err(format!(
                "could not verify process identity for owned desktop PID {pid} before termination"
            ));
        }
        ProcessIdentityMatch::Matches => {}
    }

    let pid_str = pid.to_string();
    let status = run_taskkill(&["/PID", &pid_str, "/T", "/F"])
        .map_err(|err| format!("failed to run taskkill for owned desktop PID {pid}: {err}"))?;

    let deadline = Instant::now() + wait_timeout;
    loop {
        match pid_exists(pid) {
            Some(false) => return Ok(()),
            Some(true) | None if Instant::now() < deadline => {
                sleep(POLL_INTERVAL);
            }
            Some(true) => {
                return match settle_process_identity_with(
                    pid,
                    expected_ticks,
                    &mut probe_identity,
                    &mut sleep,
                ) {
                    ProcessIdentityMatch::NotRunning | ProcessIdentityMatch::Reused => Ok(()),
                    ProcessIdentityMatch::Unknown => Err(format!(
                        "could not verify whether owned desktop PID {pid} exited after taskkill ({status})"
                    )),
                    ProcessIdentityMatch::Matches => Err(format!(
                        "taskkill failed to terminate owned desktop PID {pid} ({status})"
                    )),
                };
            }
            None => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "taskkill failed for owned desktop PID {pid} ({status})"
                    ))
                };
            }
        }
    }
}

fn click_button_name(button: ClickButton) -> &'static str {
    match button {
        ClickButton::Left => "left",
        ClickButton::Right => "right",
        ClickButton::Double => "double",
        ClickButton::Triple => "triple",
    }
}

fn wait_state_name(state: WaitState) -> &'static str {
    match state {
        WaitState::Present => "present",
        WaitState::Gone => "gone",
        WaitState::Enabled => "enabled",
        WaitState::Visible => "visible",
    }
}

fn control_type_to_role(ct: ControlType) -> Option<DesktopRole> {
    match ct {
        ControlType::Button => Some(DesktopRole::Button),
        ControlType::Calendar => Some(DesktopRole::Calendar),
        ControlType::CheckBox => Some(DesktopRole::CheckBox),
        ControlType::ComboBox => Some(DesktopRole::ComboBox),
        ControlType::Edit => Some(DesktopRole::Edit),
        ControlType::Hyperlink => Some(DesktopRole::Hyperlink),
        ControlType::Image => Some(DesktopRole::Image),
        ControlType::ListItem => Some(DesktopRole::ListItem),
        ControlType::List => Some(DesktopRole::List),
        ControlType::Menu => Some(DesktopRole::Menu),
        ControlType::MenuBar => Some(DesktopRole::MenuBar),
        ControlType::MenuItem => Some(DesktopRole::MenuItem),
        ControlType::ProgressBar => Some(DesktopRole::ProgressBar),
        ControlType::RadioButton => Some(DesktopRole::RadioButton),
        ControlType::ScrollBar => Some(DesktopRole::ScrollBar),
        ControlType::Slider => Some(DesktopRole::Slider),
        ControlType::Spinner => Some(DesktopRole::Spinner),
        ControlType::StatusBar => Some(DesktopRole::StatusBar),
        ControlType::Tab => Some(DesktopRole::Tab),
        ControlType::TabItem => Some(DesktopRole::TabItem),
        ControlType::Text => Some(DesktopRole::Text),
        ControlType::ToolBar => Some(DesktopRole::ToolBar),
        ControlType::ToolTip => Some(DesktopRole::ToolTip),
        ControlType::Tree => Some(DesktopRole::Tree),
        ControlType::TreeItem => Some(DesktopRole::TreeItem),
        ControlType::Custom => Some(DesktopRole::Custom),
        ControlType::Group => Some(DesktopRole::Group),
        ControlType::Thumb => Some(DesktopRole::Thumb),
        ControlType::DataGrid => Some(DesktopRole::DataGrid),
        ControlType::DataItem => Some(DesktopRole::DataItem),
        ControlType::Document => Some(DesktopRole::Document),
        ControlType::SplitButton => Some(DesktopRole::SplitButton),
        ControlType::Window => Some(DesktopRole::Window),
        ControlType::Pane => Some(DesktopRole::Pane),
        ControlType::Header => Some(DesktopRole::Header),
        ControlType::HeaderItem => Some(DesktopRole::HeaderItem),
        ControlType::Table => Some(DesktopRole::Table),
        ControlType::TitleBar => Some(DesktopRole::TitleBar),
        ControlType::Separator => Some(DesktopRole::Separator),
        ControlType::SemanticZoom => Some(DesktopRole::SemanticZoom),
        ControlType::AppBar => Some(DesktopRole::AppBar),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn exit_status(code: u32) -> std::process::ExitStatus {
        let cmd = windows_system_tool(&["cmd.exe"], "cmd.exe");
        Command::new(cmd)
            .args(["/C", &format!("exit {code}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("cmd exit status")
    }

    #[test]
    fn parse_detached_launch_output_validates_pid_and_filetime() {
        assert_eq!(
            parse_detached_launch_output("  14280:134083940123456789 \r\n").unwrap(),
            (14280, 134_083_940_123_456_789)
        );
        for invalid in [
            "",
            "14280",
            "0:134083940123456789",
            "14280:0",
            "14280:-9",
            "abc:134083940123456789",
            "14280:notanumber",
        ] {
            assert!(
                parse_detached_launch_output(invalid).is_err(),
                "expected `{invalid}` to fail validation"
            );
        }
    }

    #[test]
    fn evaluate_windows_pid_exists_enforces_self_sentinel_and_zombie_exit() {
        assert_eq!(evaluate_windows_pid_exists(false, true, false), None);
        assert_eq!(evaluate_windows_pid_exists(false, false, false), None);
        assert_eq!(evaluate_windows_pid_exists(true, true, false), Some(true));
        assert_eq!(evaluate_windows_pid_exists(true, true, true), Some(false));
        assert_eq!(evaluate_windows_pid_exists(true, false, false), Some(false));
    }

    #[test]
    fn filetime_and_native_identity_classification_enforce_exact_ticks_and_fail_closed() {
        assert_eq!(
            filetime_to_positive_i64(FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            }),
            None
        );
        let expected = 134_083_940_123_456_789_i64;
        let ft = FILETIME::from(expected as u64);
        assert_eq!(filetime_to_positive_i64(ft), Some(expected));
        assert_eq!(
            filetime_to_positive_i64(FILETIME::from(u64::MAX)),
            None,
            "values above i64::MAX must fail closed"
        );

        assert_eq!(
            classify_native_process_times(true, Some(expected), expected),
            ProcessIdentityMatch::Matches
        );
        assert_eq!(
            classify_native_process_times(true, Some(expected + 1), expected),
            ProcessIdentityMatch::Reused
        );
        assert_eq!(
            classify_native_process_times(false, Some(expected), expected),
            ProcessIdentityMatch::NotRunning
        );
        assert_eq!(
            classify_native_process_times(true, None, expected),
            ProcessIdentityMatch::Unknown
        );
        assert_eq!(
            classify_native_process_times(true, Some(0), expected),
            ProcessIdentityMatch::Unknown
        );
        assert_eq!(
            classify_native_process_times(true, Some(expected), 0),
            ProcessIdentityMatch::Unknown
        );

        assert_eq!(
            classify_open_process_error(co::ERROR::ACCESS_DENIED, None),
            NativeIdentityOutcome::FallbackCim
        );
        assert_eq!(
            classify_open_process_error(co::ERROR::INVALID_PARAMETER, Some(false)),
            NativeIdentityOutcome::Resolved(ProcessIdentityMatch::NotRunning)
        );
        assert_eq!(
            classify_open_process_error(co::ERROR::INVALID_PARAMETER, Some(true)),
            NativeIdentityOutcome::FallbackCim
        );
        assert_eq!(
            classify_open_process_error(co::ERROR::INVALID_PARAMETER, None),
            NativeIdentityOutcome::Resolved(ProcessIdentityMatch::Unknown)
        );
        assert_eq!(
            classify_open_process_error(co::ERROR::NOT_ENOUGH_MEMORY, None),
            NativeIdentityOutcome::Resolved(ProcessIdentityMatch::Unknown)
        );
    }

    #[test]
    fn parse_process_identity_probe_handles_exact_cim_absent_and_unknown() {
        let expected = 134_000_000_000_000_005_i64;
        assert_eq!(
            parse_process_identity_probe("ABSENT\r\n", expected),
            ProcessIdentityMatch::NotRunning
        );
        assert_eq!(
            parse_process_identity_probe("EXACT:134000000000000005", expected),
            ProcessIdentityMatch::Matches
        );
        assert_eq!(
            parse_process_identity_probe("EXACT:134000000000000006", expected),
            ProcessIdentityMatch::Reused
        );
        // >= 10 ticks difference on CIM fallback proves a different process holds the PID.
        assert_eq!(
            parse_process_identity_probe("CIM:134000000000000100", expected),
            ProcessIdentityMatch::Reused
        );
        // < 10 ticks difference on CIM fallback cannot prove identity; stay fail-closed.
        assert_eq!(
            parse_process_identity_probe("CIM:134000000000000000", expected),
            ProcessIdentityMatch::Unknown
        );
        assert_eq!(
            parse_process_identity_probe("UNKNOWN", expected),
            ProcessIdentityMatch::Unknown
        );
        assert_eq!(
            parse_process_identity_probe("", expected),
            ProcessIdentityMatch::Unknown
        );
    }

    #[test]
    fn dispose_handle_and_validator_fail_closed_when_owned_identity_missing() {
        let kill_calls = Cell::new(0usize);
        for (pid, ticks) in [
            (0, Some(100)),
            (4242, None),
            (4242, Some(0)),
            (4242, Some(-1)),
        ] {
            let res = terminate_owned_detached_pid_with_ops(
                pid,
                ticks,
                Duration::from_millis(50),
                |_| Some(true),
                |_, _| ProcessIdentityMatch::Matches,
                |_| {
                    kill_calls.set(kill_calls.get() + 1);
                    unreachable!("taskkill must never run when identity metadata is invalid");
                },
                |_| {},
            );
            assert!(
                res.is_err(),
                "expected fail-closed error for ({pid}, {ticks:?})"
            );
        }
        assert_eq!(kill_calls.get(), 0);

        let missing_ticks = json!({
            "pid": 4242,
            "hwnd": 1001,
            "owned_launch": true
        });
        assert!(DesktopBackend::dispose_handle(&missing_ticks).is_err());

        let attached_unowned = json!({
            "pid": 4242,
            "hwnd": 1001,
            "owned_launch": false
        });
        assert!(DesktopBackend::dispose_handle(&attached_unowned).is_ok());
    }

    #[test]
    fn terminate_owned_detached_pid_never_kills_reused_or_unverified_process() {
        // 1. Recycled PID (`Reused`) is treated as already exited without calling taskkill.
        let reused_res = terminate_owned_detached_pid_with_ops(
            5150,
            Some(999_000),
            Duration::from_millis(50),
            |_| Some(true),
            |_, _| ProcessIdentityMatch::Reused,
            |_| panic!("taskkill must never be called on a recycled PID"),
            |_| {},
        );
        assert!(reused_res.is_ok());

        // 2. Transient `Unknown` followed by `Reused` settles without calling taskkill.
        let attempts = Cell::new(0usize);
        let settled_res = terminate_owned_detached_pid_with_ops(
            5150,
            Some(999_000),
            Duration::from_millis(50),
            |_| Some(true),
            |_, _| {
                let n = attempts.get();
                attempts.set(n + 1);
                if n == 0 {
                    ProcessIdentityMatch::Unknown
                } else {
                    ProcessIdentityMatch::Reused
                }
            },
            |_| panic!("taskkill must never be called after settling to Reused"),
            |_| {},
        );
        assert!(settled_res.is_ok());
        assert_eq!(attempts.get(), 2);

        // 3. Persistent `Unknown` while PID exists fails closed without calling taskkill.
        let probe_count = Cell::new(0usize);
        let unknown_res = terminate_owned_detached_pid_with_ops(
            5150,
            Some(999_000),
            Duration::from_millis(50),
            |_| Some(true),
            |_, _| {
                probe_count.set(probe_count.get() + 1);
                ProcessIdentityMatch::Unknown
            },
            |_| panic!("taskkill must never be called when identity is Unknown"),
            |_| {},
        );
        assert!(unknown_res.is_err());
        assert_eq!(probe_count.get(), IDENTITY_PROBE_ATTEMPTS);

        // 4. Fast `pid_exists == Some(false)` exits immediately without probing or killing.
        let exited_res = terminate_owned_detached_pid_with_ops(
            5150,
            Some(999_000),
            Duration::from_millis(50),
            |_| Some(false),
            |_, _| panic!("probe should not run when tasklist already reports PID absent"),
            |_| panic!("taskkill should not run when PID is absent"),
            |_| {},
        );
        assert!(exited_res.is_ok());
    }

    #[test]
    fn terminate_owned_detached_pid_kills_verified_match_and_handles_post_kill_reuse() {
        let ok_status = exit_status(0);
        let killed = Cell::new(false);
        let res = terminate_owned_detached_pid_with_ops(
            7777,
            Some(123_456_789),
            Duration::from_millis(50),
            |_| Some(!killed.get()),
            |_, _| ProcessIdentityMatch::Matches,
            |args| {
                assert_eq!(args, ["/PID", "7777", "/T", "/F"]);
                killed.set(true);
                Ok(ok_status)
            },
            |_| {},
        );
        assert!(res.is_ok());
        assert!(killed.get());

        // Non-zero taskkill exit where Windows recycled the PID before post-kill poll finishes.
        let err_status = exit_status(128);
        let call_idx = Cell::new(0usize);
        let recycled_after_kill = terminate_owned_detached_pid_with_ops(
            8888,
            Some(123_456_789),
            Duration::ZERO,
            |_| Some(true),
            |_, _| {
                let c = call_idx.get();
                call_idx.set(c + 1);
                if c == 0 {
                    ProcessIdentityMatch::Matches
                } else {
                    ProcessIdentityMatch::Reused
                }
            },
            |_| Ok(err_status),
            |_| {},
        );
        assert!(recycled_after_kill.is_ok());
    }

    #[test]
    fn live_process_start_filetime_matches_self_and_detects_mismatch() {
        let self_pid = std::process::id();
        let ticks = query_exact_process_start_filetime(self_pid)
            .expect("current test process StartTime must be readable");
        assert!(ticks > 0);
        assert_eq!(
            probe_windows_process_identity(self_pid, ticks),
            ProcessIdentityMatch::Matches
        );
        assert_eq!(
            probe_windows_process_identity(self_pid, ticks + 1),
            ProcessIdentityMatch::Reused
        );
        assert_eq!(
            probe_windows_process_identity(0, ticks),
            ProcessIdentityMatch::Unknown
        );
        assert_eq!(
            probe_windows_process_identity(u32::MAX, ticks),
            ProcessIdentityMatch::NotRunning
        );
    }

    #[test]
    fn live_native_probes_handle_executable_map_zombie_child_and_zero_handle_leak() {
        let self_pid = std::process::id();
        assert_eq!(windows_pid_exists(self_pid), Some(true));
        assert_eq!(windows_pid_exists(0), Some(false));
        assert_eq!(windows_pid_exists(u32::MAX), Some(false));

        let exe_map = pid_executable_map_for_pids(&[self_pid, 0, self_pid]);
        let self_exe = exe_map
            .get(&self_pid)
            .expect("self PID must appear in pid_executable_map_for_pids");
        assert!(
            self_exe.to_ascii_lowercase().ends_with(".exe"),
            "expected .exe image name for test binary, got `{self_exe}`"
        );
        assert!(pid_executable_map_for_pids(&[]).is_empty());

        // Spawn a short-lived child and keep its `Child` handle open after exit so
        // the kernel retains a zombie process object until dropped.
        let cmd = windows_system_tool(&["cmd.exe"], "cmd.exe");
        let mut child = Command::new(cmd)
            .args(["/C", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn short-lived child");
        let child_pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().expect("try_wait").is_none() {
            assert!(
                Instant::now() < deadline,
                "short-lived child PID {child_pid} did not exit in time"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // While `child` is still alive in scope (open Win32 HANDLE), probes must
        // classify the exited zombie as absent / NotRunning rather than Matches.
        assert_eq!(windows_pid_exists(child_pid), Some(false));
        assert_eq!(
            probe_windows_process_identity(child_pid, 134_000_000_000_000_000),
            ProcessIdentityMatch::NotRunning
        );
        assert!(query_exact_process_start_filetime(child_pid).is_err());
        drop(child);

        // Verify repeated native probes do not leak Win32 handles.
        let self_ticks = query_exact_process_start_filetime(self_pid).expect("self ticks");
        let before = HPROCESS::GetCurrentProcess()
            .GetProcessHandleCount()
            .expect("handle count before");
        for _ in 0..50 {
            assert_eq!(windows_pid_exists(self_pid), Some(true));
            assert_eq!(
                probe_windows_process_identity(self_pid, self_ticks),
                ProcessIdentityMatch::Matches
            );
            assert_eq!(
                query_exact_process_start_filetime(self_pid).expect("query ticks"),
                self_ticks
            );
        }
        let after = HPROCESS::GetCurrentProcess()
            .GetProcessHandleCount()
            .expect("handle count after");
        assert!(
            after <= before.saturating_add(4),
            "native process probes leaked Win32 handles: before={before}, after={after}"
        );
    }

    #[test]
    fn live_terminate_owned_detached_pid_skips_mismatch_and_kills_exact_match() {
        struct KillOnDrop(u32);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if self.0 != 0 {
                    let _ = run_windows_taskkill(&["/PID", &self.0.to_string(), "/T", "/F"]);
                }
            }
        }

        let ping = windows_system_tool(&["PING.EXE"], "ping");
        let child = Command::new(ping)
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dummy process");
        let pid = child.id();
        let mut guard = KillOnDrop(pid);

        let ticks = query_exact_process_start_filetime(pid)
            .expect("live dummy process StartTime must be readable");
        // Drop the Child handle so only the live detached process remains.
        drop(child);

        assert_eq!(windows_pid_exists(pid), Some(true));
        assert_eq!(
            probe_windows_process_identity(pid, ticks),
            ProcessIdentityMatch::Matches
        );

        // Off-by-one tick simulates PID reuse: teardown must succeed without killing.
        assert!(terminate_owned_detached_pid(pid, Some(ticks + 1)).is_ok());
        assert_eq!(
            windows_pid_exists(pid),
            Some(true),
            "recycled-PID mismatch must never terminate live process"
        );

        // Exact tick match terminates the detached process and observes exit cleanly.
        assert!(terminate_owned_detached_pid(pid, Some(ticks)).is_ok());
        guard.0 = 0;
        assert_eq!(windows_pid_exists(pid), Some(false));
        assert_eq!(
            probe_windows_process_identity(pid, ticks),
            ProcessIdentityMatch::NotRunning
        );
    }

    #[test]
    fn decide_launcher_exit_policy_handles_wrappers_brokers_and_failures() {
        assert_eq!(
            decide_launcher_exit_policy(false, false, false),
            LaunchExitPolicy::FailFast
        );
        assert_eq!(
            decide_launcher_exit_policy(false, true, false),
            LaunchExitPolicy::FailFast
        );
        assert_eq!(
            decide_launcher_exit_policy(true, false, false),
            LaunchExitPolicy::FailFast
        );
        assert_eq!(
            decide_launcher_exit_policy(true, true, false),
            LaunchExitPolicy::KeepWaiting
        );
        assert_eq!(
            decide_launcher_exit_policy(true, false, true),
            LaunchExitPolicy::KeepWaiting
        );
        assert_eq!(
            decide_launcher_exit_policy(false, false, true),
            LaunchExitPolicy::KeepWaiting
        );
    }

    #[test]
    fn select_launch_window_prefers_direct_then_descendant_then_new_titled_window() {
        let mk = |pid: u32, hwnd: isize, title: &str| FoundWindow {
            pid,
            hwnd,
            title: title.to_string(),
            left: 0,
            top: 0,
            width: 640,
            height: 480,
        };
        let pre: HashSet<isize> = [10, 20].into_iter().collect();
        let tree: HashSet<u32> = [100, 200].into_iter().collect();

        // Direct PID beats descendant and unrelated new windows.
        let candidates = vec![mk(999, 30, "App"), mk(200, 31, "App"), mk(100, 32, "App")];
        assert_eq!(
            select_launch_window(&candidates, 100, &tree, true, &pre),
            Some(2)
        );

        // Descendant PID beats unrelated new window when direct PID has no window.
        let candidates = vec![mk(999, 30, "App"), mk(200, 31, "App")];
        assert_eq!(
            select_launch_window(&candidates, 100, &tree, true, &pre),
            Some(1)
        );

        // Broker fallback matches only a newly appeared HWND (never a pre-existing HWND)
        // and only when `window_title_contains` was explicitly supplied.
        let candidates = vec![mk(999, 10, "App"), mk(888, 40, "App")];
        assert_eq!(
            select_launch_window(&candidates, 100, &tree, true, &pre),
            Some(1)
        );
        assert_eq!(
            select_launch_window(&candidates, 100, &tree, false, &pre),
            None
        );
        let pre_only = vec![mk(999, 10, "App"), mk(888, 20, "App")];
        assert_eq!(
            select_launch_window(&pre_only, 100, &tree, true, &pre),
            None
        );
    }

    #[test]
    fn is_shared_windows_host_exe_and_input_error_formatting() {
        assert!(is_shared_windows_host_exe("ApplicationFrameHost.exe"));
        assert!(is_shared_windows_host_exe("  applicationframehost.exe "));
        assert!(is_shared_windows_host_exe("EXPLORER.EXE"));
        assert!(!is_shared_windows_host_exe("OrderDesktopApp.exe"));
        assert!(!is_shared_windows_host_exe("notepad.exe"));

        for raw in [
            "Access is denied. (0x80070005)",
            "E_ACCESSDENIED",
            "拒绝访问。",
        ] {
            let msg = format_desktop_input_error("desktop mouse click", raw);
            assert!(
                msg.contains("SendInput") && msg.contains("UIPI"),
                "expected actionable SendInput/UIPI guidance for `{raw}`, got: {msg}"
            );
        }

        let plain = format_desktop_input_error("desktop mouse click", "invalid coordinate");
        assert_eq!(plain, "desktop mouse click failed: invalid coordinate");

        let mk_win = |title: &str, class_name: &str, width: u32, height: u32| EnumeratedWindow {
            hwnd: 1,
            pid: 100,
            title: title.to_string(),
            class_name: class_name.to_string(),
            left: 0,
            top: 0,
            width,
            height,
        };
        assert!(is_modal_or_popup_window(&mk_win(
            "DA Modal Dialog",
            "WindowsForms10.Window.8.app.0.1",
            260,
            140
        )));
        assert!(!is_modal_or_popup_window(&mk_win(
            "",
            "WindowsForms10",
            260,
            140
        )));
        assert!(!is_modal_or_popup_window(&mk_win(
            "Tip",
            "tooltips_class32",
            120,
            40
        )));
        assert!(!is_modal_or_popup_window(&mk_win(
            "IME",
            "MSCTFIME UI",
            120,
            40
        )));
        assert!(!is_modal_or_popup_window(&mk_win(
            "Shadow",
            "SysShadow",
            260,
            140
        )));
        assert!(!is_modal_or_popup_window(&mk_win("Tiny", "#32770", 20, 20)));
    }

    #[test]
    fn mta_worker_detach_and_replace_recovers_without_blocking_drop() {
        let mut worker = MtaWorker::new().expect("worker init");
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);

        let _blocked_rx = worker
            .dispatch(move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            })
            .expect("dispatch blocking job");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocking job started");

        let start = Instant::now();
        worker
            .detach_and_replace()
            .expect("replace wedged worker without blocking");
        let val = worker.exec(|_| 42usize).expect("fresh worker executes");
        assert_eq!(val, 42);
        drop(worker);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "detach_and_replace + drop must not block on wedged COM thread"
        );

        // Release the detached thread so it exits cleanly before process shutdown.
        let _ = release_tx.send(());
    }

    #[test]
    fn dpi_virtualized_l_border_detection_and_upscale_aligns_pixels() {
        // Simulate a 125%-DPI window (125x100) whose 96-DPI PrintWindow painted only 100x80.
        let w = 125u32;
        let h = 100u32;
        let cw = 100u32;
        let ch = 80u32;
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        for y in 0..ch {
            for x in 0..cw {
                let off = ((y * w + x) * 4) as usize;
                let color = if (40..60).contains(&x) && (32..48).contains(&y) {
                    [200, 50, 20, 255]
                } else {
                    [240, 240, 240, 255]
                };
                pixels[off..off + 4].copy_from_slice(&color);
            }
        }

        // DPI-aware window (120 == 120) or mismatched ratio must not trigger falsely.
        assert_eq!(
            detect_unpainted_l_border(&pixels, w, h, 96, 120),
            Some((cw, ch))
        );
        assert_eq!(detect_unpainted_l_border(&pixels, w, h, 96, 144), None);

        upscale_top_left_rgba_in_place(&mut pixels, w, h, cw, ch);
        // The painted orange block [40..60, 32..48] scales 1.25x to [50..75, 40..60].
        let center_off = ((50 * w + 62) * 4) as usize;
        assert_eq!(pixels[center_off], 200);
        assert_eq!(pixels[center_off + 1], 50);
        // Bottom-right corner is now painted background rather than black [0,0,0,0].
        let corner_off = (((h - 1) * w + (w - 1)) * 4) as usize;
        assert_eq!(pixels[corner_off], 240);

        // Full-painted buffer returns None.
        assert_eq!(detect_unpainted_l_border(&pixels, w, h, 96, 120), None);
    }

    #[test]
    fn windows_virtual_coord_utf16_clipboard_and_input_helpers_are_exact() {
        // Primary monitor (0, 0) 1920x1080 corners & midpoint.
        assert_eq!(
            normalize_virtual_coord_in_bounds(0, 0, 0, 0, 1920, 1080),
            (0, 0)
        );
        assert_eq!(
            normalize_virtual_coord_in_bounds(1919, 1079, 0, 0, 1920, 1080),
            (65535, 65535)
        );
        // Multi-monitor negative origin (-1920, 0) spanning 3840x1080.
        assert_eq!(
            normalize_virtual_coord_in_bounds(-1920, 0, -1920, 0, 3840, 1080),
            (0, 0)
        );
        assert_eq!(
            normalize_virtual_coord_in_bounds(1919, 1079, -1920, 0, 3840, 1080),
            (65535, 65535)
        );
        // Out-of-bounds values clamp safely within 0..=65535.
        assert_eq!(
            normalize_virtual_coord_in_bounds(-5000, 99999, 0, 0, 1920, 1080),
            (0, 65535)
        );

        // UTF-16LE clipboard decoding handles ASCII, CJK, NUL termination, and odd trailing bytes.
        let mut raw = Vec::new();
        for u in "Hello 世界!".encode_utf16() {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        raw.extend_from_slice(&0u16.to_le_bytes());
        raw.extend_from_slice(&u16::from(b'X').to_le_bytes());
        raw.push(0xAA); // odd trailing byte ignored cleanly
        assert_eq!(decode_utf16_le_nul_terminated(&raw), "Hello 世界!");
        assert_eq!(decode_utf16_le_nul_terminated(&[]), "");

        // Modifier VK mapping covers every DesktopModifier variant.
        assert_eq!(
            map_windows_modifier_vk(DesktopModifier::Ctrl),
            co::VK::CONTROL
        );
        assert_eq!(
            map_windows_modifier_vk(DesktopModifier::Shift),
            co::VK::SHIFT
        );
        assert_eq!(map_windows_modifier_vk(DesktopModifier::Alt), co::VK::MENU);
        assert_eq!(map_windows_modifier_vk(DesktopModifier::Meta), co::VK::LWIN);
    }
}
