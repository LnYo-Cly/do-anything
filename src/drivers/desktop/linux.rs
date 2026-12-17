//! Linux AT-SPI2 + pure-Rust X11/XTEST backend (`#[cfg(target_os = "linux")]`) for `desktop.*`.
//!
//! Drives semantic accessibility tree queries and actions over D-Bus (`zbus`
//! blocking client with `async-io`, zero `tokio`) so `launch`, `attach`,
//! `snapshot`, `click`, `type`, `wait`, and `read` work on both X11/Xvfb and
//! pure Wayland. Reuses a persistent pure-Rust `x11rb` connection with cached
//! EWMH atoms and keyboard mapping for low-latency root-screen/window capture,
//! batched `XTEST` typing/input, and EWMH window enumeration and focus,
//! reconnecting cleanly if the X11 socket drops.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use x11rb::connection::Connection as X11Connection;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::image::{Image as X11Image, PixelLayout};
use x11rb::protocol::xproto::{
    self, AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt as XProtoExt, EventMask, InputFocus, MapState, StackMode, Window as X11Window,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as XWrapperExt;
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

use crate::core::paths;
use crate::core::registry::StepError;
use crate::core::session::{Evidence, MaskedViewportCapture, SynthesizedTarget};

use super::shared::{
    BoundsRect, DEFAULT_SNAPSHOT_MAX_DEPTH, DEFAULT_SNAPSHOT_MAX_NODES, KeyModifier,
    MAX_COLLECTED_NODES, MainKey, POLL_INTERVAL, PersistedHandle, SharedNodeData, SharedTreeData,
    StoredRef, acquire_desktop_input_lock, build_evidence_items, build_snapshot_payload,
    check_window_point_bounds, click_button_name, encode_rgba_png, is_unix_pid_alive,
    mask_tree_inputs, missing_target_timeout, node_summary, parse_uia_key_expr,
    resolve_command_and_cwd, resolve_node_in_tree, reverse_lookup_in_tree,
    spawn_unix_desktop_child, step_error_message, synthesize_at_point_in_tree, synthesize_locator,
    synthesize_ref_in_tree, terminate_unix_child, terminate_unix_detached_pid,
    verify_unix_reattach_identity, wait_state_name, write_png_private,
};
use super::{
    AttachArgs, ClickButton, DesktopLocator, DesktopModifier, DesktopPoint, DesktopRole,
    DragButton, FocusWindowArgs, LaunchArgs, ListWindowsArgs, ResolvedDragEndpoint,
    ResolvedDragPoint, WaitState, X11KeymapTable, drag_step_delay, interpolate_drag_points,
    scroll_delta_to_notches,
};

const ATSPI_REGISTRY_DEST: &str = "org.a11y.atspi.Registry";
const ATSPI_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const ATSPI_ACCESSIBLE_IFACE: &str = "org.a11y.atspi.Accessible";
const ATSPI_COMPONENT_IFACE: &str = "org.a11y.atspi.Component";
const ATSPI_ACTION_IFACE: &str = "org.a11y.atspi.Action";
const ATSPI_TEXT_IFACE: &str = "org.a11y.atspi.Text";
const ATSPI_EDITABLE_TEXT_IFACE: &str = "org.a11y.atspi.EditableText";
const ATSPI_VALUE_IFACE: &str = "org.a11y.atspi.Value";
const ATSPI_SELECTION_IFACE: &str = "org.a11y.atspi.Selection";

const ATSPI_COORD_SCREEN: u32 = 0;

const STATE_DEFUNCT: u32 = 6;
const STATE_EDITABLE: u32 = 7;
const STATE_ENABLED: u32 = 8;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;
const STATE_VISIBLE: u32 = 30;

const X11_TYPE_BATCH_CHARS: usize = 32;

const LINUX_DEFAULT_A11Y_ENV: [(&str, &str); 4] = [
    ("GTK_MODULES", "gail:atk-bridge"),
    ("QT_ACCESSIBILITY", "1"),
    ("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1"),
    ("GNOME_ACCESSIBILITY", "1"),
];

type AtspiRef = (String, OwnedObjectPath);

#[derive(Debug, Clone)]
struct LiveNodeRef {
    bus: String,
    path: String,
    interfaces: Vec<String>,
    child_index_in_parent: Option<i32>,
}

struct LiveLinuxTree {
    data: SharedTreeData,
    refs: Vec<LiveNodeRef>,
}

struct FoundLinuxWindow {
    pid: u32,
    hwnd: i64,
    win_bus: String,
    win_path: String,
    title: String,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone)]
struct LinuxWindowInfo {
    pid: u32,
    hwnd: i64,
    title: String,
    executable: Option<String>,
    bounds: BoundsRect,
    active: bool,
}

#[derive(Debug, Clone, Copy)]
struct X11Atoms {
    net_wm_pid: u32,
    net_wm_name: u32,
    utf8_string: u32,
    net_client_list: u32,
    net_active_window: u32,
}

enum X11OpError {
    Disconnected(String),
    Other(StepError),
}

struct X11State {
    conn: RustConnection,
    screen_num: usize,
    root: X11Window,
    root_width: u16,
    root_height: u16,
    atoms: X11Atoms,
    keymap: Option<X11KeymapTable>,
    cached_visual: Option<(u32, PixelLayout)>,
}

impl X11State {
    fn connect() -> Result<Self, StepError> {
        let (conn, screen_num) = connect_x11()?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| StepError::Environment("X11 connection has no root screen".to_string()))?
            .clone();
        let atoms = intern_x11_atoms(&conn)?;
        Ok(Self {
            conn,
            screen_num,
            root: screen.root,
            root_width: screen.width_in_pixels,
            root_height: screen.height_in_pixels,
            atoms,
            keymap: None,
            cached_visual: None,
        })
    }

    fn ensure_keymap(&mut self) -> Result<&mut X11KeymapTable, X11OpError> {
        if self.keymap.is_none() {
            let setup = self.conn.setup();
            let min_kc = setup.min_keycode;
            let max_kc = setup.max_keycode;
            let count = max_kc.saturating_sub(min_kc).saturating_add(1);
            let reply = self
                .conn
                .get_keyboard_mapping(min_kc, count)
                .map_err(|e| map_conn_err("X11 GetKeyboardMapping failed", e))?
                .reply()
                .map_err(|e| map_reply_err("X11 GetKeyboardMapping reply failed", e))?;
            let table =
                X11KeymapTable::from_reply(min_kc, reply.keysyms_per_keycode, &reply.keysyms)
                    .map_err(X11OpError::Other)?;
            self.keymap = Some(table);
        }
        self.keymap.as_mut().ok_or_else(|| {
            X11OpError::Other(StepError::Execution(
                "X11 keyboard mapping cache unavailable".to_string(),
            ))
        })
    }

    /// Resolves `keysym` via the cached keymap table, binding the scratch keycode
    /// only when the keysym is absent from the server's static mapping.
    /// Returns `(keycode, needs_shift, rebound_scratch)`.
    fn resolve_keycode(&mut self, keysym: u32) -> Result<(u8, bool, bool), X11OpError> {
        if let Some((kc, shift)) = self.ensure_keymap()?.resolve(keysym) {
            return Ok((kc, shift, false));
        }
        // Flush pending input before modifying the server's scratch keycode so
        // earlier keystrokes using the previous binding complete first.
        self.conn
            .sync()
            .map_err(|e| map_reply_err("X11 sync before keymap bind failed", e))?;
        let target_kc = self
            .ensure_keymap()?
            .claim_scratch_keycode(keysym)
            .map_err(X11OpError::Other)?;
        let _ = self
            .conn
            .change_keyboard_mapping(1, target_kc, 2, &[keysym, keysym])
            .map_err(|e| map_conn_err("X11 ChangeKeyboardMapping failed", e))?;
        self.conn
            .sync()
            .map_err(|e| map_reply_err("X11 sync after keymap bind failed", e))?;
        Ok((target_kc, false, true))
    }

    fn pixel_layout_for_visual(&mut self, visual_id: u32) -> Result<PixelLayout, StepError> {
        if let Some((cached_id, layout)) = self.cached_visual
            && cached_id == visual_id
        {
            return Ok(layout);
        }
        let screen = self
            .conn
            .setup()
            .roots
            .get(self.screen_num)
            .ok_or_else(|| {
                StepError::Environment("X11 connection has no root screen".to_string())
            })?;
        let visual_type = screen
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == visual_id)
            .copied()
            .ok_or_else(|| {
                StepError::Environment(format!(
                    "X11 screen visual `{visual_id}` not found in allowed_depths"
                ))
            })?;
        let layout = PixelLayout::from_visual_type(visual_type).map_err(|err| {
            StepError::Environment(format!("unsupported X11 TrueColor visual layout: {err}"))
        })?;
        self.cached_visual = Some((visual_id, layout));
        Ok(layout)
    }
}

/// Native Linux AT-SPI2 + X11/XTEST backend managing one target window or full desktop screen.
pub struct DesktopBackend {
    conn: Option<Connection>,
    x11: Option<X11State>,
    child: Option<Child>,
    pid: u32,
    hwnd: i64,
    win_bus: String,
    win_path: String,
    owned_launch: bool,
    owned_pid: Option<u32>,
    screen_mode: bool,
    mask_inputs: bool,
    process_start_token: Option<String>,
    local_only_reason: Option<String>,
    title: String,
    refs: BTreeMap<String, StoredRef>,
    last_step_meta: Option<Value>,
    last_target_bounds: Option<Value>,
}

impl DesktopBackend {
    /// Launches an executable with AT-SPI2 bridge variables enabled and waits for its window.
    pub fn launch(
        args: &LaunchArgs,
        base_dir: &Path,
        interactive: bool,
    ) -> Result<(Self, Value), StepError> {
        // Connect and activate the AT-SPI2 bus before spawning the child so
        // GTK/Qt `atk-bridge` sees a ready registry on cold `dbus-run-session`.
        let conn = connect_atspi_bus()?;
        let mut x11 = X11State::connect().ok();
        let (command_path, resolved_cwd) = resolve_command_and_cwd(args, base_dir);
        let mut child = spawn_unix_desktop_child(
            &command_path,
            &args.args,
            resolved_cwd.as_deref(),
            &args.env,
            &LINUX_DEFAULT_A11Y_ENV,
            interactive,
            &args.command,
        )?;
        let spawned_pid = child.id();
        let start_token = linux_proc_start_token(spawned_pid);
        let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);

        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(StepError::Environment(format!(
                    "desktop application `{}` (PID {spawned_pid}) exited with {status} before opening an AT-SPI2 window",
                    args.command
                )));
            }

            match find_atspi_window(
                &conn,
                x11.as_ref(),
                Some(spawned_pid),
                None,
                args.window_title_contains.as_deref(),
            ) {
                Ok(Some(win)) => {
                    let actual_token = if win.pid == spawned_pid {
                        start_token
                    } else {
                        linux_proc_start_token(win.pid)
                    };
                    let result = json!({
                        "pid": win.pid,
                        "hwnd": win.hwnd,
                        "title": win.title,
                        "window": { "width": win.width, "height": win.height },
                        "viewport": { "width": win.width, "height": win.height },
                        "owned": true,
                    });
                    let backend = Self {
                        conn: Some(conn),
                        x11: x11.take(),
                        child: Some(child),
                        pid: win.pid,
                        hwnd: win.hwnd,
                        win_bus: win.win_bus,
                        win_path: win.win_path,
                        owned_launch: true,
                        owned_pid: Some(win.pid),
                        screen_mode: false,
                        mask_inputs: true,
                        process_start_token: actual_token,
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
                    let _ = terminate_unix_child(&mut child, spawned_pid);
                    return Err(err);
                }
            }

            if Instant::now() >= deadline {
                let _ = terminate_unix_child(&mut child, spawned_pid);
                return Err(StepError::Timeout(format!(
                    "timed out after {}ms waiting for AT-SPI2 window of `{}` (PID {spawned_pid})",
                    args.timeout_ms, args.command
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Attaches to an already-running desktop window or full root screen without owning its lifetime.
    pub fn attach(args: &AttachArgs) -> Result<(Self, Value), StepError> {
        if args.screen {
            let x11 = X11State::connect()?;
            let width = u32::from(x11.root_width).max(1);
            let height = u32::from(x11.root_height).max(1);
            let conn = connect_atspi_bus().ok();
            let title = "Desktop Screen".to_string();
            let reason = "desktop.attach connected to full local X11 desktop screen; pre-existing local desktop state is not managed by `da`".to_string();
            let result = json!({
                "pid": 0,
                "hwnd": i64::from(x11.root),
                "title": title,
                "bounds": { "x": 0, "y": 0, "width": width, "height": height },
                "window": { "width": width, "height": height },
                "viewport": { "width": width, "height": height },
                "screen": true,
                "mask_inputs": args.mask_inputs,
                "owned": false,
                "local_only": true,
            });
            let backend = Self {
                conn,
                x11: Some(x11),
                child: None,
                pid: 0,
                hwnd: 0,
                win_bus: String::new(),
                win_path: String::new(),
                owned_launch: false,
                owned_pid: None,
                screen_mode: true,
                mask_inputs: args.mask_inputs,
                process_start_token: None,
                local_only_reason: Some(reason),
                title,
                refs: BTreeMap::new(),
                last_step_meta: None,
                last_target_bounds: None,
            };
            return Ok((backend, result));
        }

        let conn = connect_atspi_bus()?;
        let mut x11 = X11State::connect().ok();
        let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);

        loop {
            if let Some(win) = find_atspi_window(
                &conn,
                x11.as_ref(),
                args.pid,
                args.executable.as_deref(),
                args.title_contains.as_deref(),
            )? {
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
                    conn: Some(conn),
                    x11: x11.take(),
                    child: None,
                    pid: win.pid,
                    hwnd: win.hwnd,
                    win_bus: win.win_bus,
                    win_path: win.win_path,
                    owned_launch: false,
                    owned_pid: None,
                    screen_mode: false,
                    mask_inputs: args.mask_inputs,
                    process_start_token: None,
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
                    "timed out after {}ms waiting for AT-SPI2 window matching attach criteria",
                    args.timeout_ms
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Reconstructs a `DesktopBackend` from persisted session state.
    pub fn reattach(handle: &Value) -> Result<Self, String> {
        let parsed: PersistedHandle = serde_json::from_value(handle.clone())
            .map_err(|err| format!("invalid persisted desktop session handle: {err}"))?;

        if parsed.screen_mode {
            let x11 = X11State::connect().map_err(|e| step_error_message(&e).to_string())?;
            let conn = connect_atspi_bus().ok();
            let mut win_bus = String::new();
            let mut win_path = String::new();
            let mut pid = parsed.pid;
            let mut hwnd = parsed.hwnd;
            if pid > 0
                && let Some(c) = conn.as_ref()
                && let Ok(Some(win)) = find_atspi_window(c, Some(&x11), Some(pid), None, None)
            {
                win_bus = win.win_bus;
                win_path = win.win_path;
                if win.hwnd != 0 {
                    hwnd = win.hwnd;
                }
            } else if pid > 0 && !is_unix_pid_alive(pid) {
                pid = 0;
                hwnd = 0;
            }
            return Ok(Self {
                conn,
                x11: Some(x11),
                child: None,
                pid,
                hwnd,
                win_bus,
                win_path,
                owned_launch: false,
                owned_pid: None,
                screen_mode: true,
                mask_inputs: parsed.mask_inputs,
                process_start_token: None,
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

        let owned_pid = parsed.owned_pid.unwrap_or(parsed.pid);
        verify_unix_reattach_identity(
            owned_pid,
            parsed.owned_launch,
            parsed.process_start_token.as_deref(),
            linux_proc_start_token,
        )?;

        let conn = connect_atspi_bus().map_err(|e| step_error_message(&e).to_string())?;
        let x11 = X11State::connect().ok();
        let win = find_atspi_window(&conn, x11.as_ref(), Some(parsed.pid), None, None)
            .map_err(|e| step_error_message(&e).to_string())?
            .ok_or_else(|| {
                format!(
                    "desktop window closed: no active AT-SPI2 window for PID {}",
                    parsed.pid
                )
            })?;

        Ok(Self {
            conn: Some(conn),
            x11,
            child: None,
            pid: parsed.pid,
            hwnd: if win.hwnd != 0 { win.hwnd } else { parsed.hwnd },
            win_bus: win.win_bus,
            win_path: win.win_path,
            owned_launch: parsed.owned_launch,
            owned_pid: parsed.owned_launch.then_some(owned_pid),
            screen_mode: false,
            mask_inputs: parsed.mask_inputs,
            process_start_token: parsed.process_start_token,
            local_only_reason: parsed.local_only_reason,
            title: win.title,
            refs: parsed.refs,
            last_step_meta: None,
            last_target_bounds: None,
        })
    }

    /// Disposes a persisted desktop handle, terminating only verified owned processes.
    pub fn dispose_handle(handle: &Value) -> Result<(), String> {
        let parsed: PersistedHandle = serde_json::from_value(handle.clone())
            .map_err(|err| format!("invalid persisted desktop session handle: {err}"))?;
        if parsed.owned_launch {
            let owned_pid = parsed.owned_pid.unwrap_or(parsed.pid);
            terminate_unix_detached_pid(
                owned_pid,
                parsed.process_start_token.as_deref(),
                linux_proc_start_token,
            )?;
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
        if owned_launch && self.process_start_token.is_none() {
            if let Some(child) = &mut self.child
                && child.try_wait().map_err(|e| e.to_string())?.is_some()
            {
                owned_launch = false;
                self.owned_launch = false;
            } else {
                self.process_start_token =
                    Some(linux_proc_start_token(owned_pid).ok_or_else(|| {
                        format!("failed to read /proc/{owned_pid}/stat start token")
                    })?);
            }
        }
        let handle = PersistedHandle {
            pid: self.pid,
            hwnd: self.hwnd,
            owned_launch,
            owned_pid: owned_launch.then_some(owned_pid),
            screen_mode: self.screen_mode,
            mask_inputs: self.mask_inputs,
            process_start_token: self.process_start_token.clone(),
            local_only_reason: self.local_only_reason.clone(),
            title: self.title.clone(),
            refs: self.refs.clone(),
        };
        self.child.take();
        serde_json::to_value(handle)
            .map(Some)
            .map_err(|err| format!("failed to serialize desktop session handle: {err}"))
    }

    pub fn close(&mut self) -> Result<(), String> {
        if self.owned_launch {
            let owned_pid = self.owned_pid.unwrap_or(self.pid);
            if let Some(mut child) = self.child.take() {
                terminate_unix_child(&mut child, owned_pid)?;
            } else {
                terminate_unix_detached_pid(
                    owned_pid,
                    self.process_start_token.as_deref(),
                    linux_proc_start_token,
                )?;
            }
        }
        Ok(())
    }

    pub fn take_step_metadata(&mut self) -> Option<Value> {
        self.last_step_meta.take()
    }

    pub fn take_target_bounds(&mut self) -> Option<Value> {
        self.last_target_bounds.take()
    }

    /// Executes an X11 operation using the cached persistent `RustConnection`,
    /// reconnecting transparently once if the X11 socket dropped.
    fn with_x11<T, F>(&mut self, mut op: F) -> Result<T, StepError>
    where
        F: FnMut(&mut X11State) -> Result<T, X11OpError>,
    {
        for attempt in 0..2 {
            if self.x11.is_none() {
                self.x11 = Some(X11State::connect()?);
            }
            let state = self.x11.as_mut().ok_or_else(|| {
                StepError::Environment("X11 connection state missing".to_string())
            })?;
            match op(state) {
                Ok(val) => return Ok(val),
                Err(X11OpError::Disconnected(msg)) => {
                    self.x11 = None;
                    if attempt == 1 {
                        return Err(StepError::Environment(format!(
                            "X11 connection dropped and reconnect failed: {msg}"
                        )));
                    }
                }
                Err(X11OpError::Other(err)) => return Err(err),
            }
        }
        Err(StepError::Environment(
            "X11 operation exhausted reconnect attempts".to_string(),
        ))
    }

    fn root_screen_dimensions(&mut self) -> Result<(u32, u32), StepError> {
        self.with_x11(|x11| {
            Ok((
                u32::from(x11.root_width).max(1),
                u32::from(x11.root_height).max(1),
            ))
        })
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

        let semantic_allowed = button == ClickButton::Left && modifiers.is_empty();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let live = self.ensure_and_collect_tree()?;
            match resolve_node_in_tree(&live.data, target, ref_id, &self.refs)? {
                Some(idx) => {
                    let node = &live.data.nodes[idx];
                    if !node.enabled {
                        if Instant::now() >= deadline {
                            return Err(StepError::Execution(format!(
                                "desktop element (`{}`) is disabled",
                                node.role.as_str()
                            )));
                        }
                    } else {
                        let (locator, fragile) = synthesize_locator(idx, &live.data.nodes);
                        if interactive {
                            self.last_step_meta = Some(json!({
                                "ref": ref_id,
                                "synthesized_locator": locator,
                                "fragile": fragile,
                            }));
                        }

                        let clicked_semantically = semantic_allowed
                            && idx < live.refs.len()
                            && self
                                .conn
                                .as_ref()
                                .is_some_and(|c| try_atspi_semantic_click(c, &live, idx));

                        if !clicked_semantically {
                            let _lock = acquire_desktop_input_lock(timeout_ms)?;
                            let cx =
                                node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                            let cy =
                                node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                            let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
                            self.with_x11(|x11| {
                                x11_click_on_state(x11, focus_target, cx, cy, button, modifiers)
                            })?;
                        }

                        self.last_target_bounds = Some(super::desktop_rect_target_bounds(
                            node.bounds.x,
                            node.bounds.y,
                            node.bounds.width,
                            node.bounds.height,
                            live.data.win_width,
                            live.data.win_height,
                        ));

                        let mut out = json!({
                            "clicked": true,
                            "button": click_button_name(button),
                            "role": node.role.as_str(),
                            "name": node.name,
                            "automation_id": node.automation_id,
                            "window": {
                                "width": live.data.win_width,
                                "height": live.data.win_height,
                            },
                        });
                        if !modifiers.is_empty()
                            && let Some(obj) = out.as_object_mut()
                        {
                            obj.insert(
                                "modifiers".to_string(),
                                json!(modifiers.iter().map(|m| m.as_str()).collect::<Vec<_>>()),
                            );
                        }
                        return Ok(out);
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

    fn click_at(
        &mut self,
        point: &DesktopPoint,
        button: ClickButton,
        modifiers: &[DesktopModifier],
        timeout_ms: u64,
        interactive: bool,
    ) -> Result<Value, StepError> {
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let live = self.ensure_and_collect_tree()?;
        check_window_point_bounds(&live.data, point)?;

        let sx = live.data.win_left + point.x;
        let sy = live.data.win_top + point.y;
        let reverse_meta = if interactive {
            reverse_lookup_in_tree(&live.data, sx, sy)
        } else {
            None
        };

        let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
        self.with_x11(|x11| x11_click_on_state(x11, focus_target, sx, sy, button, modifiers))?;

        if let Some((locator, fragile)) = reverse_meta {
            self.last_step_meta = Some(json!({
                "synthesized_locator": locator,
                "fragile": fragile,
            }));
        }

        self.last_target_bounds = Some(super::desktop_point_target_bounds(
            point.x,
            point.y,
            live.data.win_width,
            live.data.win_height,
        ));

        let mut out = json!({
            "clicked": true,
            "button": click_button_name(button),
            "at": { "x": point.x, "y": point.y },
            "window": { "width": live.data.win_width, "height": live.data.win_height },
            "viewport": { "width": live.data.win_width, "height": live.data.win_height },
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
            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            let live = self.ensure_and_collect_tree()?;
            check_window_point_bounds(&live.data, point)?;
            let sx = live.data.win_left + point.x;
            let sy = live.data.win_top + point.y;
            let reverse_meta = if interactive {
                reverse_lookup_in_tree(&live.data, sx, sy)
            } else {
                None
            };
            let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
            self.with_x11(|x11| x11_move_on_state(x11, focus_target, sx, sy))?;
            if let Some((locator, fragile)) = reverse_meta {
                self.last_step_meta = Some(json!({
                    "synthesized_locator": locator,
                    "fragile": fragile,
                }));
            }
            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                point.x,
                point.y,
                live.data.win_width,
                live.data.win_height,
            ));
            return Ok(json!({
                "hovered": true,
                "at": { "x": point.x, "y": point.y },
                "window": { "width": live.data.win_width, "height": live.data.win_height },
                "viewport": { "width": live.data.win_width, "height": live.data.win_height },
            }));
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let live = self.ensure_and_collect_tree()?;
            if let Some(idx) = resolve_node_in_tree(&live.data, target, ref_id, &self.refs)? {
                let node = live.data.nodes[idx].clone();
                if interactive {
                    let (locator, fragile) = synthesize_locator(idx, &live.data.nodes);
                    self.last_step_meta = Some(json!({
                        "ref": ref_id,
                        "synthesized_locator": locator,
                        "fragile": fragile,
                    }));
                }
                let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                let rel_x = cx - live.data.win_left;
                let rel_y = cy - live.data.win_top;
                let _lock = acquire_desktop_input_lock(timeout_ms)?;
                let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
                self.with_x11(|x11| x11_move_on_state(x11, focus_target, cx, cy))?;
                self.last_target_bounds = Some(super::desktop_rect_target_bounds(
                    node.bounds.x,
                    node.bounds.y,
                    node.bounds.width,
                    node.bounds.height,
                    live.data.win_width,
                    live.data.win_height,
                ));
                return Ok(json!({
                    "hovered": true,
                    "at": { "x": rel_x, "y": rel_y },
                    "role": node.role.as_str(),
                    "name": node.name,
                    "automation_id": node.automation_id,
                    "window": { "width": live.data.win_width, "height": live.data.win_height },
                    "viewport": { "width": live.data.win_width, "height": live.data.win_height },
                }));
            }
            if Instant::now() >= deadline {
                return Err(missing_target_timeout(ref_id, timeout_ms));
            }
            thread::sleep(POLL_INTERVAL);
        }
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
            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            let live = self.ensure_and_collect_tree()?;
            check_window_point_bounds(&live.data, point)?;
            let sx = live.data.win_left + point.x;
            let sy = live.data.win_top + point.y;
            let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
            self.with_x11(|x11| x11_scroll_on_state(x11, focus_target, sx, sy, delta_x, delta_y))?;
            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                point.x,
                point.y,
                live.data.win_width,
                live.data.win_height,
            ));
            return Ok(json!({
                "scrolled": true,
                "delta_x": delta_x,
                "delta_y": delta_y,
                "at": { "x": point.x, "y": point.y },
                "window": { "width": live.data.win_width, "height": live.data.win_height },
                "viewport": { "width": live.data.win_width, "height": live.data.win_height },
            }));
        }

        if target.is_some() || ref_id.is_some() {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                let live = self.ensure_and_collect_tree()?;
                if let Some(idx) = resolve_node_in_tree(&live.data, target, ref_id, &self.refs)? {
                    let node = live.data.nodes[idx].clone();
                    if interactive {
                        let (locator, fragile) = synthesize_locator(idx, &live.data.nodes);
                        self.last_step_meta = Some(json!({
                            "ref": ref_id,
                            "synthesized_locator": locator,
                            "fragile": fragile,
                        }));
                    }
                    let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                    let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                    let rel_x = cx - live.data.win_left;
                    let rel_y = cy - live.data.win_top;
                    let _lock = acquire_desktop_input_lock(timeout_ms)?;
                    let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
                    self.with_x11(|x11| {
                        x11_scroll_on_state(x11, focus_target, cx, cy, delta_x, delta_y)
                    })?;
                    self.last_target_bounds = Some(super::desktop_rect_target_bounds(
                        node.bounds.x,
                        node.bounds.y,
                        node.bounds.width,
                        node.bounds.height,
                        live.data.win_width,
                        live.data.win_height,
                    ));
                    return Ok(json!({
                        "scrolled": true,
                        "delta_x": delta_x,
                        "delta_y": delta_y,
                        "at": { "x": rel_x, "y": rel_y },
                        "role": node.role.as_str(),
                        "name": node.name,
                        "automation_id": node.automation_id,
                        "window": { "width": live.data.win_width, "height": live.data.win_height },
                        "viewport": { "width": live.data.win_width, "height": live.data.win_height },
                    }));
                }
                if Instant::now() >= deadline {
                    return Err(missing_target_timeout(ref_id, timeout_ms));
                }
                thread::sleep(POLL_INTERVAL);
            }
        }

        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let live = self.ensure_and_collect_tree()?;
        let rx = (live.data.win_width / 2) as i32;
        let ry = (live.data.win_height / 2) as i32;
        let sx = live.data.win_left + rx;
        let sy = live.data.win_top + ry;
        let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
        self.with_x11(|x11| x11_scroll_on_state(x11, focus_target, sx, sy, delta_x, delta_y))?;
        self.last_target_bounds = Some(super::desktop_point_target_bounds(
            rx,
            ry,
            live.data.win_width,
            live.data.win_height,
        ));
        Ok(json!({
            "scrolled": true,
            "delta_x": delta_x,
            "delta_y": delta_y,
            "at": { "x": rx, "y": ry },
            "window": { "width": live.data.win_width, "height": live.data.win_height },
            "viewport": { "width": live.data.win_width, "height": live.data.win_height },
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
        let from_pt = self.resolve_drag_point(from, deadline, timeout_ms)?;
        let to_pt = self.resolve_drag_point(to, deadline, timeout_ms)?;

        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
        self.with_x11(|x11| {
            x11_drag_on_state(
                x11,
                focus_target,
                from_pt.screen,
                to_pt.screen,
                button,
                steps,
                duration_ms,
            )
        })?;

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
        timeout_ms: u64,
    ) -> Result<ResolvedDragPoint, StepError> {
        match ep {
            ResolvedDragEndpoint::Point(pt) => {
                let live = self.ensure_and_collect_tree()?;
                check_window_point_bounds(&live.data, pt)?;
                let sx = live.data.win_left + pt.x;
                let sy = live.data.win_top + pt.y;
                Ok(ResolvedDragPoint {
                    screen: (sx, sy),
                    rel: (pt.x, pt.y),
                    win_width: live.data.win_width,
                    win_height: live.data.win_height,
                })
            }
            ResolvedDragEndpoint::Locator(locator) => loop {
                let live = self.ensure_and_collect_tree()?;
                if let Some(idx) =
                    resolve_node_in_tree(&live.data, Some(locator), None, &self.refs)?
                {
                    let node = &live.data.nodes[idx];
                    let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                    let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                    return Ok(ResolvedDragPoint {
                        screen: (cx, cy),
                        rel: (cx - live.data.win_left, cy - live.data.win_top),
                        win_width: live.data.win_width,
                        win_height: live.data.win_height,
                    });
                }
                if Instant::now() >= deadline {
                    return Err(missing_target_timeout(None, timeout_ms));
                }
                thread::sleep(POLL_INTERVAL);
            },
            ResolvedDragEndpoint::Ref(ref_id) => loop {
                let live = self.ensure_and_collect_tree()?;
                if let Some(idx) = resolve_node_in_tree(&live.data, None, Some(ref_id), &self.refs)?
                {
                    let node = &live.data.nodes[idx];
                    let cx = node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                    let cy = node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                    return Ok(ResolvedDragPoint {
                        screen: (cx, cy),
                        rel: (cx - live.data.win_left, cy - live.data.win_top),
                        win_width: live.data.win_width,
                        win_height: live.data.win_height,
                    });
                }
                if Instant::now() >= deadline {
                    return Err(missing_target_timeout(Some(ref_id), timeout_ms));
                }
                thread::sleep(POLL_INTERVAL);
            },
        }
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
            let _lock = acquire_desktop_input_lock(timeout_ms)?;
            let live = self.ensure_and_collect_tree()?;
            check_window_point_bounds(&live.data, point)?;
            let sx = live.data.win_left + point.x;
            let sy = live.data.win_top + point.y;
            let reverse_meta = if interactive {
                reverse_lookup_in_tree(&live.data, sx, sy)
            } else {
                None
            };

            let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
            self.with_x11(|x11| {
                x11_click_on_state(x11, focus_target, sx, sy, ClickButton::Left, &[])?;
                x11_type_string_on_state(x11, None, text, false)
            })?;

            if let Some((locator, fragile)) = reverse_meta {
                self.last_step_meta = Some(json!({
                    "synthesized_locator": locator,
                    "fragile": fragile,
                }));
            }

            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                point.x,
                point.y,
                live.data.win_width,
                live.data.win_height,
            ));

            return Ok(json!({
                "typed_chars": text.chars().count(),
                "window": { "width": live.data.win_width, "height": live.data.win_height },
                "viewport": { "width": live.data.win_width, "height": live.data.win_height },
            }));
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let live = self.ensure_and_collect_tree()?;
            match resolve_node_in_tree(&live.data, target, ref_id, &self.refs)? {
                Some(idx) => {
                    let node = &live.data.nodes[idx];
                    if !node.enabled {
                        if Instant::now() >= deadline {
                            return Err(StepError::Execution(format!(
                                "desktop element (`{}`) is disabled",
                                node.role.as_str()
                            )));
                        }
                    } else {
                        let (locator, fragile) = synthesize_locator(idx, &live.data.nodes);
                        if interactive {
                            self.last_step_meta = Some(json!({
                                "ref": ref_id,
                                "synthesized_locator": locator,
                                "fragile": fragile,
                            }));
                        }

                        let typed_semantically = idx < live.refs.len()
                            && self
                                .conn
                                .as_ref()
                                .is_some_and(|c| try_atspi_set_text(c, &live.refs[idx], text));

                        if !typed_semantically {
                            let _lock = acquire_desktop_input_lock(timeout_ms)?;
                            if idx < live.refs.len()
                                && let Some(c) = self.conn.as_ref()
                            {
                                let live_ref = &live.refs[idx];
                                let _ = dbus_call::<_, bool>(
                                    c,
                                    &live_ref.bus,
                                    &live_ref.path,
                                    ATSPI_COMPONENT_IFACE,
                                    "GrabFocus",
                                    &(),
                                );
                            }
                            let cx =
                                node.screen_rect.0 + (node.screen_rect.2 - node.screen_rect.0) / 2;
                            let cy =
                                node.screen_rect.1 + (node.screen_rect.3 - node.screen_rect.1) / 2;
                            let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
                            self.with_x11(|x11| {
                                x11_click_on_state(
                                    x11,
                                    focus_target,
                                    cx,
                                    cy,
                                    ClickButton::Left,
                                    &[],
                                )?;
                                x11_type_string_on_state(x11, None, text, true)
                            })?;
                        }

                        self.last_target_bounds = Some(super::desktop_rect_target_bounds(
                            node.bounds.x,
                            node.bounds.y,
                            node.bounds.width,
                            node.bounds.height,
                            live.data.win_width,
                            live.data.win_height,
                        ));

                        return Ok(json!({
                            "typed_chars": text.chars().count(),
                            "role": node.role.as_str(),
                            "window": {
                                "width": live.data.win_width,
                                "height": live.data.win_height,
                            },
                        }));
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
        let (mods, main_key) = parse_uia_key_expr(uia_key_expr)?;
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        if !self.screen_mode {
            let _ = self.ensure_window_alive()?;
        }
        let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
        self.with_x11(|x11| x11_send_key_chord_on_state(x11, focus_target, &mods, &main_key))?;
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
            match self.ensure_and_collect_tree() {
                Ok(live) => {
                    let matched_idx = resolve_node_in_tree(&live.data, target, ref_id, &self.refs)?;
                    let satisfied = match (state, matched_idx) {
                        (WaitState::Gone, None) => true,
                        (WaitState::Gone, Some(_)) => false,
                        (WaitState::Present, Some(_)) => true,
                        (WaitState::Enabled, Some(idx)) => live.data.nodes[idx].enabled,
                        (WaitState::Visible, Some(idx)) => !live.data.nodes[idx].offscreen,
                        (_, None) => false,
                    };

                    if satisfied {
                        if let Some(idx) = matched_idx
                            && interactive
                        {
                            let (locator, fragile) = synthesize_locator(idx, &live.data.nodes);
                            self.last_step_meta = Some(json!({
                                "ref": ref_id,
                                "synthesized_locator": locator,
                                "fragile": fragile,
                            }));
                        }
                        let element = matched_idx.map(|idx| node_summary(&live.data.nodes[idx]));
                        return Ok(json!({
                            "matched": true,
                            "state": wait_state_name(state),
                            "elapsed_ms": start.elapsed().as_millis() as u64,
                            "element": element,
                        }));
                    }
                }
                Err(err) => {
                    let msg = step_error_message(&err);
                    if state == WaitState::Gone
                        && (msg.contains("closed") || msg.contains("exited"))
                    {
                        return Ok(json!({
                            "matched": true,
                            "state": "gone",
                            "window_closed": true,
                            "elapsed_ms": start.elapsed().as_millis() as u64,
                        }));
                    }
                    return Err(err);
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
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);

        loop {
            let live = self.ensure_and_collect_tree()?;
            if let Some(idx) = resolve_node_in_tree(&live.data, target, ref_id, &self.refs)? {
                if interactive {
                    let (locator, fragile) = synthesize_locator(idx, &live.data.nodes);
                    self.last_step_meta = Some(json!({
                        "ref": ref_id,
                        "synthesized_locator": locator,
                        "fragile": fragile,
                    }));
                }
                return Ok(node_summary(&live.data.nodes[idx]));
            }
            if Instant::now() >= deadline {
                return Err(missing_target_timeout(ref_id, timeout_ms));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn screenshot(
        &mut self,
        path: &Path,
        mask_inputs: bool,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let (png_bytes, width, height, masked_count) = self.capture_png(mask_inputs)?;
        write_png_private(path, &png_bytes)?;

        Ok(json!({
            "path": paths::display(path),
            "width": width,
            "height": height,
            "masked_inputs": mask_inputs,
            "masked_count": masked_count,
        }))
    }

    fn capture_png(&mut self, mask_inputs: bool) -> Result<(Vec<u8>, u32, u32, usize), StepError> {
        if self.screen_mode {
            let tree = if mask_inputs {
                self.ensure_and_collect_tree().ok().map(|l| l.data)
            } else {
                None
            };
            self.with_x11(|x11| capture_x11_root_png(x11, tree.as_ref(), mask_inputs))
        } else {
            let live = self.ensure_and_collect_tree()?;
            let pid = self.pid;
            let hwnd = self.hwnd;
            self.with_x11(|x11| capture_x11_window_png(x11, pid, hwnd, &live.data, mask_inputs))
        }
    }

    pub fn snapshot(
        &mut self,
        scope_ref: Option<&str>,
        max_depth: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        let live = self
            .ensure_and_collect_tree()
            .map_err(|e| step_error_message(&e).to_string())?;
        self.title.clone_from(&live.data.title);
        build_snapshot_payload(
            &live.data,
            self.pid,
            self.hwnd,
            &mut self.refs,
            scope_ref,
            max_depth.unwrap_or(DEFAULT_SNAPSHOT_MAX_DEPTH),
            max_nodes.unwrap_or(DEFAULT_SNAPSHOT_MAX_NODES),
            true,
        )
        .map(Some)
    }

    pub fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
        let Ok(live) = self.ensure_and_collect_tree() else {
            return Ok(None);
        };
        self.title.clone_from(&live.data.title);
        build_snapshot_payload(
            &live.data,
            self.pid,
            self.hwnd,
            &mut self.refs,
            None,
            DEFAULT_SNAPSHOT_MAX_DEPTH,
            DEFAULT_SNAPSHOT_MAX_NODES,
            true,
        )
        .map(Some)
    }

    pub fn viewport_capture(
        &mut self,
        mask_inputs: bool,
    ) -> Result<Option<MaskedViewportCapture>, String> {
        let _lock =
            acquire_desktop_input_lock(5_000).map_err(|e| step_error_message(&e).to_string())?;
        let (png, width, height, _) = self
            .capture_png(mask_inputs)
            .map_err(|e| step_error_message(&e).to_string())?;
        Ok(Some(MaskedViewportCapture { png, width, height }))
    }

    pub fn synthesize_ref(&mut self, ref_id: &str) -> Result<Option<SynthesizedTarget>, String> {
        let live = self
            .ensure_and_collect_tree()
            .map_err(|e| step_error_message(&e).to_string())?;
        synthesize_ref_in_tree(&live.data, ref_id, &self.refs)
    }

    pub fn synthesize_at_point(
        &mut self,
        x: f64,
        y: f64,
    ) -> Result<Option<SynthesizedTarget>, String> {
        let live = self
            .ensure_and_collect_tree()
            .map_err(|e| step_error_message(&e).to_string())?;
        Ok(synthesize_at_point_in_tree(&live.data, x, y))
    }

    pub fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        let tree_res = self.ensure_and_collect_tree().map(|live| live.data);
        let png_res = match &tree_res {
            Ok(tree) => {
                let screen_mode = self.screen_mode;
                let pid = self.pid;
                let hwnd = self.hwnd;
                Some(
                    self.with_x11(|x11| {
                        if screen_mode {
                            capture_x11_root_png(x11, Some(tree), true)
                        } else {
                            capture_x11_window_png(x11, pid, hwnd, tree, true)
                        }
                    })
                    .map(|(bytes, _, _, _)| bytes),
                )
            }
            Err(_) => None,
        };
        build_evidence_items(
            self.pid,
            self.hwnd,
            &self.title,
            tree_res,
            png_res,
            &mut self.refs,
        )
    }

    pub fn set_clipboard(text: &str, timeout_ms: u64) -> Result<Value, StepError> {
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let wayland_only = has_non_empty_env("WAYLAND_DISPLAY") && !has_non_empty_env("DISPLAY");
        let candidates: &[(&str, &[&str])] = if wayland_only {
            &[
                ("wl-copy", &[]),
                ("xclip", &["-selection", "clipboard", "-in"]),
                ("xsel", &["--clipboard", "--input"]),
            ]
        } else {
            &[
                ("xclip", &["-selection", "clipboard", "-in"]),
                ("xsel", &["--clipboard", "--input"]),
                ("wl-copy", &[]),
            ]
        };

        for &(program, args) in candidates {
            if program == "wl-copy" && !has_non_empty_env("WAYLAND_DISPLAY") {
                continue;
            }
            if let Some(res) = run_clipboard_write_cmd(program, args, text, timeout_ms) {
                res?;
                return Ok(json!({
                    "set": true,
                    "characters": text.chars().count(),
                }));
            }
        }
        Err(StepError::Environment(
            "no Linux clipboard utility available; install `xclip` or `xsel` (or `wl-clipboard` on Wayland)"
                .to_string(),
        ))
    }

    pub fn read_clipboard(timeout_ms: u64) -> Result<Value, StepError> {
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let wayland_only = has_non_empty_env("WAYLAND_DISPLAY") && !has_non_empty_env("DISPLAY");
        let candidates: &[(&str, &[&str])] = if wayland_only {
            &[
                ("wl-paste", &["--no-newline"]),
                ("xclip", &["-selection", "clipboard", "-out"]),
                ("xsel", &["--clipboard", "--output"]),
            ]
        } else {
            &[
                ("xclip", &["-selection", "clipboard", "-out"]),
                ("xsel", &["--clipboard", "--output"]),
                ("wl-paste", &["--no-newline"]),
            ]
        };

        for &(program, args) in candidates {
            if program == "wl-paste" && !has_non_empty_env("WAYLAND_DISPLAY") {
                continue;
            }
            if let Some(res) = run_clipboard_read_cmd(program, args, timeout_ms) {
                let text = res?;
                return Ok(json!({ "text": text }));
            }
        }
        Err(StepError::Environment(
            "no Linux clipboard utility available; install `xclip` or `xsel` (or `wl-clipboard` on Wayland)"
                .to_string(),
        ))
    }

    pub fn list_windows_standalone(args: &ListWindowsArgs) -> Result<Value, StepError> {
        let x11 = X11State::connect().ok();
        let atspi = connect_atspi_bus().ok();
        let windows = collect_linux_windows(x11.as_ref(), atspi.as_ref(), args)?;
        Ok(format_linux_windows_json(&windows))
    }

    pub fn list_windows(&mut self, args: &ListWindowsArgs) -> Result<Value, StepError> {
        if self.x11.is_none() {
            self.x11 = X11State::connect().ok();
        }
        if self.conn.is_none() {
            self.conn = connect_atspi_bus().ok();
        }
        let windows = collect_linux_windows(self.x11.as_ref(), self.conn.as_ref(), args)?;
        Ok(format_linux_windows_json(&windows))
    }

    pub fn focus_window(&mut self, args: &FocusWindowArgs) -> Result<Value, StepError> {
        self.last_step_meta = None;
        if self.x11.is_none() {
            self.x11 = X11State::connect().ok();
        }
        if self.conn.is_none() {
            self.conn = connect_atspi_bus().ok();
        }

        let matched = poll_linux_focus_window(self.x11.as_ref(), self.conn.as_ref(), args)?;
        if matched.hwnd > 0
            && let Ok(win_id) = u32::try_from(matched.hwnd)
            && self.x11.is_some()
        {
            let _ = self.with_x11(|x11| x11_activate_window(x11, win_id));
        }

        if let Some(c) = self.conn.as_ref()
            && matched.pid > 0
            && let Ok(Some(atspi_win)) =
                find_atspi_window(c, self.x11.as_ref(), Some(matched.pid), None, None)
        {
            let _ = dbus_call::<_, bool>(
                c,
                &atspi_win.win_bus,
                &atspi_win.win_path,
                ATSPI_COMPONENT_IFACE,
                "GrabFocus",
                &(),
            );
            self.win_bus = atspi_win.win_bus;
            self.win_path = atspi_win.win_path;
        } else {
            self.win_bus.clear();
            self.win_path.clear();
        }

        self.pid = matched.pid;
        self.hwnd = matched.hwnd;
        self.title = matched.title.clone();
        self.refs.clear();
        if self.owned_pid.is_none_or(|owned| owned != matched.pid)
            && self.local_only_reason.is_none()
        {
            self.local_only_reason = Some(format!(
                "desktop.focus_window switched to window \"{}\" (PID {}); pre-existing local desktop state is not managed by `da`",
                matched.title, matched.pid
            ));
        }

        Ok(json!({
            "focused": true,
            "pid": matched.pid,
            "hwnd": matched.hwnd,
            "title": matched.title,
            "bounds": matched.bounds,
            "window": {
                "width": matched.bounds.width.max(0) as u32,
                "height": matched.bounds.height.max(0) as u32,
            },
            "viewport": {
                "width": matched.bounds.width.max(0) as u32,
                "height": matched.bounds.height.max(0) as u32,
            },
            "screen": self.screen_mode,
        }))
    }

    pub fn attach_focused(args: &FocusWindowArgs) -> Result<(Self, Value), StepError> {
        let x11 = X11State::connect().ok();
        let conn = connect_atspi_bus().ok();
        let matched = poll_linux_focus_window(x11.as_ref(), conn.as_ref(), args)?;
        let mut backend = Self {
            conn,
            x11,
            child: None,
            pid: matched.pid,
            hwnd: matched.hwnd,
            win_bus: String::new(),
            win_path: String::new(),
            owned_launch: false,
            owned_pid: None,
            screen_mode: false,
            mask_inputs: true,
            process_start_token: None,
            local_only_reason: Some(format!(
                "desktop.focus_window connected to existing window \"{}\" (PID {}); pre-existing local desktop state is not managed by `da`",
                matched.title, matched.pid
            )),
            title: matched.title.clone(),
            refs: BTreeMap::new(),
            last_step_meta: None,
            last_target_bounds: None,
        };
        let result = backend.focus_window(args)?;
        Ok((backend, result))
    }

    fn ensure_window_alive(&mut self) -> Result<(String, String), StepError> {
        if let Some(child) = &mut self.child
            && let Ok(Some(status)) = child.try_wait()
        {
            return Err(StepError::Environment(format!(
                "desktop window closed: target process (PID {}) exited with {status}",
                self.pid
            )));
        }
        if !is_unix_pid_alive(self.pid) {
            return Err(StepError::Environment(format!(
                "desktop window closed: target process (PID {}) exited",
                self.pid
            )));
        }

        let conn = match self.conn.as_ref() {
            Some(c) => c,
            None => {
                self.conn = Some(connect_atspi_bus()?);
                self.conn.as_ref().ok_or_else(|| {
                    StepError::Environment("AT-SPI2 connection unavailable".to_string())
                })?
            }
        };

        if !self.win_bus.is_empty()
            && !self.win_path.is_empty()
            && is_atspi_window_alive(conn, &self.win_bus, &self.win_path)
        {
            return Ok((self.win_bus.clone(), self.win_path.clone()));
        }

        if let Some(win) = find_atspi_window(conn, self.x11.as_ref(), Some(self.pid), None, None)? {
            self.win_bus = win.win_bus.clone();
            self.win_path = win.win_path.clone();
            self.title = win.title;
            if win.hwnd != 0 {
                self.hwnd = win.hwnd;
            }
            return Ok((win.win_bus, win.win_path));
        }

        Err(StepError::Environment(format!(
            "desktop window closed: no active AT-SPI2 window for PID {}",
            self.pid
        )))
    }

    fn ensure_and_collect_tree(&mut self) -> Result<LiveLinuxTree, StepError> {
        if self.screen_mode {
            return self.collect_screen_tree();
        }
        let (win_bus, win_path) = self.ensure_window_alive()?;
        let conn = self
            .conn
            .as_ref()
            .ok_or_else(|| StepError::Environment("AT-SPI2 connection unavailable".to_string()))?;
        let live = collect_atspi_tree(conn, &win_bus, &win_path)?;
        self.title.clone_from(&live.data.title);
        Ok(live)
    }

    fn collect_screen_tree(&mut self) -> Result<LiveLinuxTree, StepError> {
        let (root_w, root_h) = self.root_screen_dimensions()?;
        let mut nodes = vec![SharedNodeData {
            index: 0,
            parent: None,
            depth: 0,
            subtree_end: 1,
            runtime_key: "desktop-root".to_string(),
            role: DesktopRole::Window,
            name: "Desktop Screen".to_string(),
            automation_id: None,
            class_name: "DesktopScreen".to_string(),
            value: None,
            enabled: true,
            offscreen: false,
            is_password: false,
            screen_rect: (0, 0, root_w as i32, root_h as i32),
            bounds: BoundsRect {
                x: 0,
                y: 0,
                width: root_w as i32,
                height: root_h as i32,
            },
        }];
        let mut live_refs = vec![LiveNodeRef {
            bus: String::new(),
            path: String::new(),
            interfaces: Vec::new(),
            child_index_in_parent: None,
        }];
        let mut truncated = false;
        let mut visited = HashSet::new();

        // Prefer live EWMH active window PID in full-screen mode so newly opened
        // applications or dialogs automatically become the primary AT-SPI2 tree;
        // fall back to the previously focused window when no EWMH WM is active.
        let x11_active_pid = self
            .x11
            .as_ref()
            .and_then(x11_active_window_pid)
            .filter(|pid| *pid > 0 && is_unix_pid_alive(*pid));

        if self.conn.is_none() {
            self.conn = connect_atspi_bus().ok();
        }

        if let Some(conn) = self.conn.as_ref() {
            let mut primary_target: Option<(String, String)> = None;
            if let Some(pid) = x11_active_pid {
                if pid == self.pid
                    && !self.win_bus.is_empty()
                    && !self.win_path.is_empty()
                    && is_atspi_window_alive(conn, &self.win_bus, &self.win_path)
                {
                    primary_target = Some((self.win_bus.clone(), self.win_path.clone()));
                } else if let Ok(Some(win)) =
                    find_atspi_window(conn, self.x11.as_ref(), Some(pid), None, None)
                {
                    self.pid = pid;
                    self.win_bus.clone_from(&win.win_bus);
                    self.win_path.clone_from(&win.win_path);
                    if win.hwnd != 0 {
                        self.hwnd = win.hwnd;
                    }
                    self.title = win.title;
                    primary_target = Some((win.win_bus, win.win_path));
                }
            } else if !self.win_bus.is_empty()
                && !self.win_path.is_empty()
                && is_atspi_window_alive(conn, &self.win_bus, &self.win_path)
            {
                primary_target = Some((self.win_bus.clone(), self.win_path.clone()));
            } else if self.pid > 0
                && is_unix_pid_alive(self.pid)
                && let Ok(Some(win)) =
                    find_atspi_window(conn, self.x11.as_ref(), Some(self.pid), None, None)
            {
                self.win_bus.clone_from(&win.win_bus);
                self.win_path.clone_from(&win.win_path);
                if win.hwnd != 0 {
                    self.hwnd = win.hwnd;
                }
                self.title = win.title;
                primary_target = Some((win.win_bus, win.win_path));
            }

            if let Some((bus, path)) = primary_target {
                collect_atspi_subtree_into(
                    conn,
                    &bus,
                    &path,
                    0,
                    0,
                    Some(0),
                    1,
                    &mut nodes,
                    &mut live_refs,
                    &mut truncated,
                    &mut visited,
                );
            }
        }

        // Append remaining visible top-level windows across applications for multi-window visibility.
        let list_args = ListWindowsArgs {
            title_contains: None,
            executable: None,
            limit: 32,
        };
        if let Ok(win_list) =
            collect_linux_windows(self.x11.as_ref(), self.conn.as_ref(), &list_args)
        {
            for w in win_list {
                if nodes.len() >= MAX_COLLECTED_NODES {
                    truncated = true;
                    break;
                }
                let key = format!("x11:{}", w.hwnd);
                if !visited.insert(key.clone()) {
                    continue;
                }
                let idx = nodes.len();
                nodes.push(SharedNodeData {
                    index: idx,
                    parent: Some(0),
                    depth: 1,
                    subtree_end: idx + 1,
                    runtime_key: key,
                    role: DesktopRole::Window,
                    name: w.title,
                    automation_id: None,
                    class_name: w.executable.unwrap_or_else(|| "Window".to_string()),
                    value: None,
                    enabled: true,
                    offscreen: false,
                    is_password: false,
                    screen_rect: (
                        w.bounds.x,
                        w.bounds.y,
                        w.bounds.x.saturating_add(w.bounds.width.max(0)),
                        w.bounds.y.saturating_add(w.bounds.height.max(0)),
                    ),
                    bounds: w.bounds,
                });
                live_refs.push(LiveNodeRef {
                    bus: String::new(),
                    path: String::new(),
                    interfaces: Vec::new(),
                    child_index_in_parent: None,
                });
            }
        }

        nodes[0].subtree_end = nodes.len();

        Ok(LiveLinuxTree {
            data: SharedTreeData {
                win_left: 0,
                win_top: 0,
                win_width: root_w,
                win_height: root_h,
                title: "Desktop Screen".to_string(),
                nodes,
                truncated,
            },
            refs: live_refs,
        })
    }
}

impl Drop for DesktopBackend {
    fn drop(&mut self) {
        if self.owned_launch
            && let Some(child) = &mut self.child
        {
            let owned_pid = self.owned_pid.unwrap_or(self.pid);
            let _ = terminate_unix_child(child, owned_pid);
        }
    }
}

fn has_non_empty_env(name: &str) -> bool {
    std::env::var(name).is_ok_and(|val| !val.trim().is_empty())
}

fn map_conn_err(ctx: &str, err: ConnectionError) -> X11OpError {
    X11OpError::Disconnected(format!("{ctx}: {err}"))
}

fn map_reply_err(ctx: &str, err: ReplyError) -> X11OpError {
    match err {
        ReplyError::ConnectionError(c) => X11OpError::Disconnected(format!("{ctx}: {c}")),
        other => X11OpError::Other(StepError::Execution(format!("{ctx}: {other}"))),
    }
}

fn classify_x11_image_err<E: std::fmt::Display>(
    conn: &RustConnection,
    ctx: &str,
    err: E,
) -> X11OpError {
    if let Err(ReplyError::ConnectionError(_)) = conn.sync() {
        return X11OpError::Disconnected(format!("{ctx}: {err}"));
    }
    X11OpError::Other(StepError::Environment(format!("{ctx}: {err}")))
}

fn run_clipboard_write_cmd(
    program: &str,
    args: &[&str],
    text: &str,
    timeout_ms: u64,
) -> Option<Result<(), StepError>> {
    // Redirect stdout and stderr to null so `xclip`/`xsel` background selection
    // owners do not inherit open pipes and block child exit.
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            return Some(Err(StepError::Environment(format!(
                "failed to spawn clipboard helper `{program}`: {err}"
            ))));
        }
    };

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(text.as_bytes())
    {
        let _ = child.kill();
        let _ = child.wait();
        return Some(Err(StepError::Execution(format!(
            "failed writing clipboard data to `{program}`: {err}"
        ))));
    }

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Some(Ok(()))
                } else {
                    Some(Err(StepError::Execution(format!(
                        "clipboard helper `{program}` exited with {status}"
                    ))))
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Some(Err(StepError::Timeout(format!(
                        "timed out after {timeout_ms}ms writing clipboard via `{program}`"
                    ))));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(Err(StepError::Execution(format!(
                    "failed waiting on clipboard helper `{program}`: {err}"
                ))));
            }
        }
    }
}

fn run_clipboard_read_cmd(
    program: &str,
    args: &[&str],
    timeout_ms: u64,
) -> Option<Result<String, StepError>> {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            return Some(Err(StepError::Environment(format!(
                "failed to spawn clipboard helper `{program}`: {err}"
            ))));
        }
    };

    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Some(Err(StepError::Timeout(format!(
                        "timed out after {timeout_ms}ms reading clipboard via `{program}`"
                    ))));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(Err(StepError::Execution(format!(
                    "failed waiting on clipboard helper `{program}`: {err}"
                ))));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if status.success() {
        return Some(Ok(String::from_utf8_lossy(&stdout_bytes).into_owned()));
    }
    let stderr_lower = String::from_utf8_lossy(&stderr_bytes).to_ascii_lowercase();
    if stderr_lower.contains("target")
        || stderr_lower.contains("not available")
        || stderr_lower.contains("nothing is copied")
        || stderr_lower.contains("no selection")
    {
        return Some(Ok(String::new()));
    }
    Some(Err(StepError::Execution(format!(
        "clipboard helper `{program}` exited with {status}"
    ))))
}

fn connect_atspi_bus() -> Result<Connection, StepError> {
    if let Ok(addr) = std::env::var("AT_SPI_BUS_ADDRESS") {
        let trimmed = addr.trim();
        if !trimmed.is_empty() {
            let builder = ConnectionBuilder::address(trimmed).map_err(|err| {
                StepError::Environment(format!("invalid `AT_SPI_BUS_ADDRESS` `{trimmed}`: {err}"))
            })?;
            return builder
                .method_timeout(Duration::from_secs(5))
                .build()
                .map_err(|err| {
                    StepError::Environment(format!(
                        "failed to connect to AT-SPI2 bus at `{trimmed}`: {err}"
                    ))
                });
        }
    }

    let session_builder = ConnectionBuilder::session().map_err(|err| {
        StepError::Environment(format!(
            "failed to open Linux session D-Bus for AT-SPI2 discovery: {err} — ensure `dbus-run-session` and `at-spi2-core` are running"
        ))
    })?;
    let session = session_builder
        .method_timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| {
            StepError::Environment(format!(
                "failed to connect to Linux session D-Bus: {err} — ensure `dbus-run-session` and `at-spi2-core` are running"
            ))
        })?;

    let _ = dbus_set_bool_prop(
        &session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.a11y.Status",
        "IsEnabled",
        true,
    );
    let _ = dbus_set_bool_prop(
        &session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.a11y.Status",
        "ScreenReaderEnabled",
        true,
    );

    let a11y_addr: String = dbus_call(
        &session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.a11y.Bus",
        "GetAddress",
        &(),
    )
    .map_err(|err| {
        StepError::Environment(format!(
            "failed to query `org.a11y.Bus.GetAddress`: {err} — install `at-spi2-core` and run inside an active D-Bus session"
        ))
    })?;

    let a11y_trimmed = a11y_addr.trim();
    if a11y_trimmed.is_empty() {
        return Err(StepError::Environment(
            "`org.a11y.Bus.GetAddress` returned an empty AT-SPI2 bus address".to_string(),
        ));
    }

    let a11y_builder = ConnectionBuilder::address(a11y_trimmed).map_err(|err| {
        StepError::Environment(format!(
            "invalid AT-SPI2 bus address `{a11y_trimmed}` returned by `org.a11y.Bus`: {err}"
        ))
    })?;
    a11y_builder
        .method_timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| {
            StepError::Environment(format!(
                "failed to connect to AT-SPI2 bus `{a11y_trimmed}`: {err}"
            ))
        })
}

fn dbus_call<B, R>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<R>
where
    B: serde::ser::Serialize + zbus::zvariant::DynamicType,
    R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
{
    let reply = conn.call_method(Some(dest), path, Some(iface), method, body)?;
    reply.body().deserialize::<R>()
}

fn dbus_get_prop<T>(conn: &Connection, dest: &str, path: &str, iface: &str, prop: &str) -> Option<T>
where
    T: TryFrom<OwnedValue>,
{
    let val: OwnedValue = dbus_call(
        conn,
        dest,
        path,
        "org.freedesktop.DBus.Properties",
        "Get",
        &(iface, prop),
    )
    .ok()?;
    T::try_from(val).ok()
}

fn dbus_set_bool_prop(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    prop: &str,
    val: bool,
) -> zbus::Result<()> {
    let variant = ZValue::from(val);
    let _reply = conn.call_method(
        Some(dest),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &(iface, prop, variant),
    )?;
    Ok(())
}

fn get_children(conn: &Connection, bus: &str, path: &str) -> Vec<AtspiRef> {
    if let Ok(children) =
        dbus_call::<_, Vec<AtspiRef>>(conn, bus, path, ATSPI_ACCESSIBLE_IFACE, "GetChildren", &())
    {
        return children
            .into_iter()
            .filter(|(b, p)| !b.is_empty() && p.as_str() != "/org/a11y/atspi/null")
            .collect();
    }

    let count = dbus_get_prop::<i32>(conn, bus, path, ATSPI_ACCESSIBLE_IFACE, "ChildCount")
        .unwrap_or(0)
        .clamp(0, 512);
    let mut out = Vec::new();
    for idx in 0..count {
        if let Ok((b, p)) = dbus_call::<_, AtspiRef>(
            conn,
            bus,
            path,
            ATSPI_ACCESSIBLE_IFACE,
            "GetChildAtIndex",
            &(idx,),
        ) && !b.is_empty()
            && p.as_str() != "/org/a11y/atspi/null"
        {
            out.push((b, p));
        }
    }
    out
}

fn bus_owner_pid(conn: &Connection, bus_name: &str) -> Option<u32> {
    dbus_call::<_, u32>(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetConnectionUnixProcessID",
        &(bus_name,),
    )
    .ok()
    .filter(|&pid| pid > 0)
}

fn linux_proc_ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse::<u32>().ok()
}

fn is_same_or_descendant_pid(candidate: u32, root_pid: u32) -> bool {
    let mut cur = candidate;
    for _ in 0..6 {
        if cur == root_pid {
            return true;
        }
        let Some(ppid) = linux_proc_ppid(cur) else {
            break;
        };
        if ppid <= 1 || ppid == cur {
            break;
        }
        cur = ppid;
    }
    false
}

fn linux_proc_start_token(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_comm) = stat.rsplit_once(')')?;
    // Field 3 (`state`) is index 0 after `(comm)`; field 22 (`starttime`) is index 19.
    after_comm
        .split_whitespace()
        .nth(19)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

fn linux_proc_executable(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    if let Ok(exe_link) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && let Some(name) = exe_link.file_name().and_then(|s| s.to_str())
        && !name.is_empty()
    {
        return Some(name.to_string());
    }
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        let trimmed = comm.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn pid_matches_executable(pid: u32, needle_lower: &str) -> bool {
    if let Ok(exe_link) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && let Some(name) = exe_link.file_name().and_then(|s| s.to_str())
        && name.to_ascii_lowercase() == needle_lower
    {
        return true;
    }
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        && comm.trim().to_ascii_lowercase() == needle_lower
    {
        return true;
    }
    if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        for part in cmdline.split(|&b| b == 0) {
            if let Ok(arg) = std::str::from_utf8(part)
                && let Some(base) = Path::new(arg).file_name().and_then(|s| s.to_str())
                && base.to_ascii_lowercase() == needle_lower
            {
                return true;
            }
        }
    }
    false
}

fn has_state(states: &[u32], bit: u32) -> bool {
    let idx = (bit / 32) as usize;
    let rem = bit % 32;
    states
        .get(idx)
        .is_some_and(|word| (word & (1u32 << rem)) != 0)
}

fn is_atspi_window_alive(conn: &Connection, bus: &str, path: &str) -> bool {
    let Ok(states) =
        dbus_call::<_, Vec<u32>>(conn, bus, path, ATSPI_ACCESSIBLE_IFACE, "GetState", &())
    else {
        return false;
    };
    if has_state(&states, STATE_DEFUNCT) {
        return false;
    }
    has_state(&states, STATE_SHOWING) || has_state(&states, STATE_VISIBLE)
}

fn find_atspi_window(
    conn: &Connection,
    x11: Option<&X11State>,
    pid_filter: Option<u32>,
    exe_filter: Option<&str>,
    title_contains: Option<&str>,
) -> Result<Option<FoundLinuxWindow>, StepError> {
    let apps = get_children(conn, ATSPI_REGISTRY_DEST, ATSPI_ROOT_PATH);
    let exe_lower = exe_filter.map(|s| {
        Path::new(s)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(s)
            .to_ascii_lowercase()
    });
    let title_lower = title_contains.map(str::to_ascii_lowercase);

    for (app_bus, app_path) in apps {
        let Some(app_pid) = bus_owner_pid(conn, &app_bus) else {
            continue;
        };
        if let Some(expected_pid) = pid_filter
            && !is_same_or_descendant_pid(app_pid, expected_pid)
        {
            continue;
        }
        if let Some(needle_exe) = &exe_lower
            && !pid_matches_executable(app_pid, needle_exe)
        {
            continue;
        }

        let windows = get_children(conn, &app_bus, app_path.as_str());
        for (win_bus, win_path) in windows {
            let win_path_str = win_path.as_str();
            let states = dbus_call::<_, Vec<u32>>(
                conn,
                &win_bus,
                win_path_str,
                ATSPI_ACCESSIBLE_IFACE,
                "GetState",
                &(),
            )
            .unwrap_or_default();
            if has_state(&states, STATE_DEFUNCT) {
                continue;
            }
            if !states.is_empty()
                && !has_state(&states, STATE_SHOWING)
                && !has_state(&states, STATE_VISIBLE)
            {
                continue;
            }

            let (_, _, ww, wh) = dbus_call::<_, (i32, i32, i32, i32)>(
                conn,
                &win_bus,
                win_path_str,
                ATSPI_COMPONENT_IFACE,
                "GetExtents",
                &(ATSPI_COORD_SCREEN,),
            )
            .unwrap_or((0, 0, 0, 0));
            if ww <= 0 || wh <= 0 {
                continue;
            }

            let title = dbus_get_prop::<String>(
                conn,
                &win_bus,
                win_path_str,
                ATSPI_ACCESSIBLE_IFACE,
                "Name",
            )
            .unwrap_or_default();
            if let Some(needle) = &title_lower
                && !title.to_ascii_lowercase().contains(needle)
            {
                continue;
            }

            let hwnd = i64::from(
                x11.and_then(|state| find_x11_window_on_state(state, app_pid, Some(&title)))
                    .unwrap_or(0),
            );
            return Ok(Some(FoundLinuxWindow {
                pid: app_pid,
                hwnd,
                win_bus,
                win_path: win_path_str.to_string(),
                title,
                width: ww as u32,
                height: wh as u32,
            }));
        }
    }
    Ok(None)
}

fn map_atspi_role(role_name: &str) -> (DesktopRole, bool) {
    let lower = role_name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "password text" => (DesktopRole::Edit, true),
        "text" | "entry" | "paragraph" | "terminal" => (DesktopRole::Edit, false),
        "push button" | "button" => (DesktopRole::Button, false),
        "split pane" => (DesktopRole::Pane, false),
        "check box" => (DesktopRole::CheckBox, false),
        "radio button" | "toggle button" => (DesktopRole::RadioButton, false),
        "combo box" => (DesktopRole::ComboBox, false),
        "label" | "static" | "caption" | "heading" => (DesktopRole::Text, false),
        "frame" | "dialog" | "window" | "alert" | "file chooser" | "color chooser"
        | "font chooser" => (DesktopRole::Window, false),
        "panel" | "filler" | "drawing area" | "canvas" | "viewport" | "scroll pane"
        | "layered pane" | "root pane" | "glass pane" | "section" | "form" => {
            (DesktopRole::Pane, false)
        }
        "grouping" => (DesktopRole::Group, false),
        "list" | "description list" => (DesktopRole::List, false),
        "list item" | "description value" => (DesktopRole::ListItem, false),
        "menu" | "popup menu" => (DesktopRole::Menu, false),
        "menu bar" => (DesktopRole::MenuBar, false),
        "menu item" | "check menu item" | "radio menu item" | "tearoff menu item" => {
            (DesktopRole::MenuItem, false)
        }
        "progress bar" | "level bar" => (DesktopRole::ProgressBar, false),
        "scroll bar" => (DesktopRole::ScrollBar, false),
        "slider" => (DesktopRole::Slider, false),
        "spin button" => (DesktopRole::Spinner, false),
        "status bar" | "statusbar" => (DesktopRole::StatusBar, false),
        "page tab list" => (DesktopRole::Tab, false),
        "page tab" => (DesktopRole::TabItem, false),
        "tool bar" | "toolbar" => (DesktopRole::ToolBar, false),
        "tool tip" | "tooltip" => (DesktopRole::ToolTip, false),
        "tree" => (DesktopRole::Tree, false),
        "tree item" => (DesktopRole::TreeItem, false),
        "tree table" => (DesktopRole::DataGrid, false),
        "table" => (DesktopRole::Table, false),
        "table row" | "table cell" => (DesktopRole::DataItem, false),
        "column header" | "row header" | "table column header" | "table row header" => {
            (DesktopRole::HeaderItem, false)
        }
        "header" => (DesktopRole::Header, false),
        "separator" => (DesktopRole::Separator, false),
        "link" => (DesktopRole::Hyperlink, false),
        "image" | "icon" | "desktop icon" => (DesktopRole::Image, false),
        "calendar" | "date editor" => (DesktopRole::Calendar, false),
        "document frame"
        | "document web"
        | "document text"
        | "document spreadsheet"
        | "document presentation"
        | "document email" => (DesktopRole::Document, false),
        "title bar" => (DesktopRole::TitleBar, false),
        _ => (DesktopRole::Custom, false),
    }
}

// Walks one AT-SPI2 subtree into caller-provided buffers using an explicit coordinate origin.
#[allow(clippy::too_many_arguments)]
fn collect_atspi_subtree_into(
    conn: &Connection,
    win_bus: &str,
    win_path: &str,
    origin_x: i32,
    origin_y: i32,
    root_parent: Option<usize>,
    root_depth: usize,
    nodes: &mut Vec<SharedNodeData>,
    live_refs: &mut Vec<LiveNodeRef>,
    truncated: &mut bool,
    visited: &mut HashSet<String>,
) {
    struct WalkCtx<'a> {
        conn: &'a Connection,
        win_left: i32,
        win_top: i32,
        nodes: &'a mut Vec<SharedNodeData>,
        live_refs: &'a mut Vec<LiveNodeRef>,
        truncated: &'a mut bool,
        visited: &'a mut HashSet<String>,
    }

    fn walk_node(
        ctx: &mut WalkCtx<'_>,
        bus: &str,
        path: &str,
        parent: Option<usize>,
        depth: usize,
        child_idx_in_parent: Option<i32>,
    ) {
        if ctx.nodes.len() >= MAX_COLLECTED_NODES {
            *ctx.truncated = true;
            return;
        }
        let runtime_key = format!("{bus}|{path}");
        if !ctx.visited.insert(runtime_key.clone()) {
            return;
        }

        let states =
            dbus_call::<_, Vec<u32>>(ctx.conn, bus, path, ATSPI_ACCESSIBLE_IFACE, "GetState", &())
                .unwrap_or_default();
        if has_state(&states, STATE_DEFUNCT) {
            return;
        }

        let role_name = dbus_call::<_, String>(
            ctx.conn,
            bus,
            path,
            ATSPI_ACCESSIBLE_IFACE,
            "GetRoleName",
            &(),
        )
        .unwrap_or_default();
        let (mut role, is_password) = map_atspi_role(&role_name);
        if depth == 0 {
            role = DesktopRole::Window;
        } else if role == DesktopRole::Text && has_state(&states, STATE_EDITABLE) {
            role = DesktopRole::Edit;
        }

        let interfaces = dbus_call::<_, Vec<String>>(
            ctx.conn,
            bus,
            path,
            ATSPI_ACCESSIBLE_IFACE,
            "GetInterfaces",
            &(),
        )
        .unwrap_or_default();

        let attrs = dbus_call::<_, HashMap<String, String>>(
            ctx.conn,
            bus,
            path,
            ATSPI_ACCESSIBLE_IFACE,
            "GetAttributes",
            &(),
        )
        .unwrap_or_default();

        let mut name = dbus_get_prop::<String>(ctx.conn, bus, path, ATSPI_ACCESSIBLE_IFACE, "Name")
            .unwrap_or_default();

        let automation_id =
            dbus_get_prop::<String>(ctx.conn, bus, path, ATSPI_ACCESSIBLE_IFACE, "AccessibleId")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    attrs
                        .get("id")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                });

        let class_name = attrs
            .get("class")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or(role_name);

        let (sx, sy, sw, sh) =
            if interfaces.iter().any(|i| i == ATSPI_COMPONENT_IFACE) || depth == 0 {
                dbus_call::<_, (i32, i32, i32, i32)>(
                    ctx.conn,
                    bus,
                    path,
                    ATSPI_COMPONENT_IFACE,
                    "GetExtents",
                    &(ATSPI_COORD_SCREEN,),
                )
                .unwrap_or((ctx.win_left, ctx.win_top, 0, 0))
            } else {
                (ctx.win_left, ctx.win_top, 0, 0)
            };

        let value = if is_password {
            None
        } else if interfaces.iter().any(|i| i == ATSPI_TEXT_IFACE) {
            read_atspi_text(ctx.conn, bus, path)
        } else if interfaces.iter().any(|i| i == ATSPI_VALUE_IFACE) {
            dbus_get_prop::<f64>(ctx.conn, bus, path, ATSPI_VALUE_IFACE, "CurrentValue")
                .map(|v| v.to_string())
        } else {
            None
        };

        if role == DesktopRole::Text
            && name.is_empty()
            && let Some(txt) = &value
            && !txt.is_empty()
        {
            name.clone_from(txt);
        }

        let enabled = if states.is_empty() {
            true
        } else {
            has_state(&states, STATE_ENABLED) && has_state(&states, STATE_SENSITIVE)
        };
        let showing = states.is_empty() || has_state(&states, STATE_SHOWING);
        let offscreen = !showing || sw <= 0 || sh <= 0;

        let idx = ctx.nodes.len();
        ctx.nodes.push(SharedNodeData {
            index: idx,
            parent,
            depth,
            subtree_end: idx + 1,
            runtime_key,
            role,
            name,
            automation_id,
            class_name,
            value,
            enabled,
            offscreen,
            is_password,
            screen_rect: (
                sx,
                sy,
                sx.saturating_add(sw.max(0)),
                sy.saturating_add(sh.max(0)),
            ),
            bounds: BoundsRect {
                x: sx.saturating_sub(ctx.win_left),
                y: sy.saturating_sub(ctx.win_top),
                width: sw.max(0),
                height: sh.max(0),
            },
        });
        ctx.live_refs.push(LiveNodeRef {
            bus: bus.to_string(),
            path: path.to_string(),
            interfaces,
            child_index_in_parent: child_idx_in_parent,
        });

        let children = get_children(ctx.conn, bus, path);
        for (c_pos, (c_bus, c_path)) in children.into_iter().enumerate() {
            if ctx.nodes.len() >= MAX_COLLECTED_NODES {
                *ctx.truncated = true;
                break;
            }
            walk_node(
                ctx,
                &c_bus,
                c_path.as_str(),
                Some(idx),
                depth + 1,
                i32::try_from(c_pos).ok(),
            );
        }
        ctx.nodes[idx].subtree_end = ctx.nodes.len();
    }

    let mut ctx = WalkCtx {
        conn,
        win_left: origin_x,
        win_top: origin_y,
        nodes,
        live_refs,
        truncated,
        visited,
    };
    walk_node(&mut ctx, win_bus, win_path, root_parent, root_depth, None);
}

fn collect_atspi_tree(
    conn: &Connection,
    win_bus: &str,
    win_path: &str,
) -> Result<LiveLinuxTree, StepError> {
    let (win_left, win_top, win_w_i32, win_h_i32) = dbus_call::<_, (i32, i32, i32, i32)>(
        conn,
        win_bus,
        win_path,
        ATSPI_COMPONENT_IFACE,
        "GetExtents",
        &(ATSPI_COORD_SCREEN,),
    )
    .map_err(|err| {
        StepError::Environment(format!(
            "desktop window closed: failed to query AT-SPI2 window extents: {err}"
        ))
    })?;
    if win_w_i32 <= 0 || win_h_i32 <= 0 {
        return Err(StepError::Environment(
            "desktop window closed: AT-SPI2 window has empty bounds".to_string(),
        ));
    }

    let win_width = win_w_i32 as u32;
    let win_height = win_h_i32 as u32;
    let win_title =
        dbus_get_prop::<String>(conn, win_bus, win_path, ATSPI_ACCESSIBLE_IFACE, "Name")
            .unwrap_or_default();

    let mut nodes = Vec::new();
    let mut live_refs = Vec::new();
    let mut truncated = false;
    let mut visited = HashSet::new();

    collect_atspi_subtree_into(
        conn,
        win_bus,
        win_path,
        win_left,
        win_top,
        None,
        0,
        &mut nodes,
        &mut live_refs,
        &mut truncated,
        &mut visited,
    );

    if nodes.is_empty() {
        return Err(StepError::Environment(
            "desktop window closed: AT-SPI2 window disappeared during tree walk".to_string(),
        ));
    }

    Ok(LiveLinuxTree {
        data: SharedTreeData {
            win_left,
            win_top,
            win_width,
            win_height,
            title: win_title,
            nodes,
            truncated,
        },
        refs: live_refs,
    })
}

fn read_atspi_text(conn: &Connection, bus: &str, path: &str) -> Option<String> {
    if let Ok(txt) =
        dbus_call::<_, String>(conn, bus, path, ATSPI_TEXT_IFACE, "GetText", &(0i32, -1i32))
    {
        return Some(txt);
    }
    let count = dbus_get_prop::<i32>(conn, bus, path, ATSPI_TEXT_IFACE, "CharacterCount")?;
    if count <= 0 {
        return Some(String::new());
    }
    dbus_call::<_, String>(conn, bus, path, ATSPI_TEXT_IFACE, "GetText", &(0i32, count)).ok()
}

fn try_atspi_semantic_click(conn: &Connection, live: &LiveLinuxTree, idx: usize) -> bool {
    let node = &live.data.nodes[idx];
    let live_ref = &live.refs[idx];
    if live_ref.bus.is_empty() || live_ref.path.is_empty() {
        return false;
    }
    if matches!(
        node.role,
        DesktopRole::Edit | DesktopRole::Pane | DesktopRole::Window | DesktopRole::Document
    ) {
        return false;
    }

    if live_ref.interfaces.iter().any(|i| i == ATSPI_ACTION_IFACE) {
        let n_actions = dbus_get_prop::<i32>(
            conn,
            &live_ref.bus,
            &live_ref.path,
            ATSPI_ACTION_IFACE,
            "NActions",
        )
        .or_else(|| {
            dbus_call::<_, Vec<(String, String, String)>>(
                conn,
                &live_ref.bus,
                &live_ref.path,
                ATSPI_ACTION_IFACE,
                "GetActions",
                &(),
            )
            .ok()
            .and_then(|actions| i32::try_from(actions.len()).ok())
        })
        .unwrap_or(0);
        if n_actions > 0 {
            let count = n_actions.min(16);
            let mut chosen = 0i32;
            for action_idx in 0..count {
                if let Ok(name) = dbus_call::<_, String>(
                    conn,
                    &live_ref.bus,
                    &live_ref.path,
                    ATSPI_ACTION_IFACE,
                    "GetName",
                    &(action_idx,),
                ) {
                    let lower = name.trim().to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "click" | "activate" | "press" | "toggle" | "jump" | "open"
                    ) {
                        chosen = action_idx;
                        break;
                    }
                }
            }
            if dbus_call::<_, bool>(
                conn,
                &live_ref.bus,
                &live_ref.path,
                ATSPI_ACTION_IFACE,
                "DoAction",
                &(chosen,),
            )
            .unwrap_or(false)
            {
                return true;
            }
        }
    }

    if matches!(
        node.role,
        DesktopRole::ListItem | DesktopRole::TabItem | DesktopRole::RadioButton
    ) && let Some(parent_idx) = node.parent
        && parent_idx < live.refs.len()
        && let Some(child_pos) = live_ref.child_index_in_parent
    {
        let parent_ref = &live.refs[parent_idx];
        if parent_ref
            .interfaces
            .iter()
            .any(|i| i == ATSPI_SELECTION_IFACE)
            && dbus_call::<_, bool>(
                conn,
                &parent_ref.bus,
                &parent_ref.path,
                ATSPI_SELECTION_IFACE,
                "SelectChild",
                &(child_pos,),
            )
            .unwrap_or(false)
        {
            return true;
        }
    }

    false
}

fn try_atspi_set_text(conn: &Connection, live_ref: &LiveNodeRef, text: &str) -> bool {
    if live_ref.bus.is_empty()
        || live_ref.path.is_empty()
        || !live_ref
            .interfaces
            .iter()
            .any(|i| i == ATSPI_EDITABLE_TEXT_IFACE)
    {
        return false;
    }
    let _ = dbus_call::<_, bool>(
        conn,
        &live_ref.bus,
        &live_ref.path,
        ATSPI_COMPONENT_IFACE,
        "GrabFocus",
        &(),
    );
    dbus_call::<_, bool>(
        conn,
        &live_ref.bus,
        &live_ref.path,
        ATSPI_EDITABLE_TEXT_IFACE,
        "SetTextContents",
        &(text,),
    )
    .unwrap_or(false)
}

fn connect_x11() -> Result<(RustConnection, usize), StepError> {
    let display = std::env::var("DISPLAY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(dpy) = display else {
        return Err(StepError::Environment(
            "X11 display is unavailable (`DISPLAY` is unset; pure Wayland restricts global window capture and synthetic XTEST input) — run under X11, XWayland, or `xvfb-run -a` for screenshots, `desktop.press`, and `at:` coordinate actions"
                .to_string(),
        ));
    };

    x11rb::connect(Some(&dpy)).map_err(|err| {
        StepError::Environment(format!(
            "failed to connect to X11 display `{dpy}`: {err} — pure Wayland without XWayland restricts X11 window capture and XTEST input; use X11, XWayland, or `xvfb-run -a`"
        ))
    })
}

fn intern_atom_required(conn: &RustConnection, name: &[u8]) -> Result<u32, StepError> {
    conn.intern_atom(false, name)
        .map_err(|e| StepError::Environment(format!("X11 InternAtom failed: {e}")))?
        .reply()
        .map_err(|e| StepError::Environment(format!("X11 InternAtom reply failed: {e}")))
        .map(|r| r.atom)
}

fn intern_x11_atoms(conn: &RustConnection) -> Result<X11Atoms, StepError> {
    Ok(X11Atoms {
        net_wm_pid: intern_atom_required(conn, b"_NET_WM_PID")?,
        net_wm_name: intern_atom_required(conn, b"_NET_WM_NAME")?,
        utf8_string: intern_atom_required(conn, b"UTF8_STRING")?,
        net_client_list: intern_atom_required(conn, b"_NET_CLIENT_LIST")?,
        net_active_window: intern_atom_required(conn, b"_NET_ACTIVE_WINDOW")?,
    })
}

fn x11_active_window_id(state: &X11State) -> Option<X11Window> {
    state
        .conn
        .get_property(
            false,
            state.root,
            state.atoms.net_active_window,
            AtomEnum::WINDOW,
            0,
            1,
        )
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
        .filter(|&w| w != 0)
}

fn x11_active_window_pid(state: &X11State) -> Option<u32> {
    let win = x11_active_window_id(state)?;
    x11_window_pid(state, win)
}

fn x11_window_pid(state: &X11State, win: X11Window) -> Option<u32> {
    state
        .conn
        .get_property(false, win, state.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
        .filter(|&pid| pid > 0)
}

fn x11_window_bounds(state: &X11State, win: X11Window) -> Option<BoundsRect> {
    let geom = state.conn.get_geometry(win).ok()?.reply().ok()?;
    if geom.width == 0 || geom.height == 0 {
        return None;
    }
    let (x, y) = state
        .conn
        .translate_coordinates(win, state.root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (i32::from(r.dst_x), i32::from(r.dst_y)))
        .unwrap_or((i32::from(geom.x), i32::from(geom.y)));
    Some(BoundsRect {
        x,
        y,
        width: i32::from(geom.width),
        height: i32::from(geom.height),
    })
}

fn x11_client_list_windows(state: &X11State) -> Vec<X11Window> {
    if let Ok(cookie) = state.conn.get_property(
        false,
        state.root,
        state.atoms.net_client_list,
        AtomEnum::WINDOW,
        0,
        1024,
    ) && let Ok(reply) = cookie.reply()
        && let Some(iter) = reply.value32()
    {
        let list: Vec<X11Window> = iter.filter(|&w| w != 0).collect();
        if !list.is_empty() {
            return list;
        }
    }

    // Fallback when running under bare Xvfb without an EWMH window manager.
    let mut out = Vec::new();
    let mut stack = vec![state.root];
    while let Some(win) = stack.pop() {
        if win != state.root {
            let viewable = state
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE);
            if viewable && x11_window_pid(state, win).is_some() {
                out.push(win);
            }
        }
        if let Ok(cookie) = state.conn.query_tree(win)
            && let Ok(reply) = cookie.reply()
        {
            for child in reply.children {
                stack.push(child);
            }
        }
    }
    out
}

fn collect_linux_windows(
    x11: Option<&X11State>,
    atspi: Option<&Connection>,
    args: &ListWindowsArgs,
) -> Result<Vec<LinuxWindowInfo>, StepError> {
    let title_lower = args.title_contains.as_deref().map(str::to_ascii_lowercase);
    let exe_lower = args.executable.as_deref().map(|s| {
        Path::new(s)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(s)
            .to_ascii_lowercase()
    });

    let mut out = Vec::new();
    if let Some(state) = x11 {
        let active_win = x11_active_window_id(state).unwrap_or(0);
        for win in x11_client_list_windows(state) {
            let viewable = state
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE);
            if !viewable {
                continue;
            }
            let Some(bounds) = x11_window_bounds(state, win) else {
                continue;
            };
            let title = read_x11_window_title(
                &state.conn,
                win,
                state.atoms.net_wm_name,
                state.atoms.utf8_string,
            );
            let pid = x11_window_pid(state, win).unwrap_or(0);
            if title.is_empty() && pid == 0 {
                continue;
            }
            if let Some(needle) = &title_lower
                && !title.to_ascii_lowercase().contains(needle)
            {
                continue;
            }
            if let Some(needle_exe) = &exe_lower
                && (pid == 0 || !pid_matches_executable(pid, needle_exe))
            {
                continue;
            }
            out.push(LinuxWindowInfo {
                pid,
                hwnd: i64::from(win),
                title,
                executable: linux_proc_executable(pid),
                bounds,
                active: active_win != 0 && win == active_win,
            });
            if out.len() >= args.limit {
                return Ok(out);
            }
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }

    // Fallback to AT-SPI2 window enumeration (pure Wayland or X11 without matching clients).
    if let Some(conn) = atspi {
        let apps = get_children(conn, ATSPI_REGISTRY_DEST, ATSPI_ROOT_PATH);
        for (app_bus, app_path) in apps {
            let Some(app_pid) = bus_owner_pid(conn, &app_bus) else {
                continue;
            };
            if let Some(needle_exe) = &exe_lower
                && !pid_matches_executable(app_pid, needle_exe)
            {
                continue;
            }
            let exe_name = linux_proc_executable(app_pid);
            for (win_bus, win_path) in get_children(conn, &app_bus, app_path.as_str()) {
                let win_path_str = win_path.as_str();
                let states = dbus_call::<_, Vec<u32>>(
                    conn,
                    &win_bus,
                    win_path_str,
                    ATSPI_ACCESSIBLE_IFACE,
                    "GetState",
                    &(),
                )
                .unwrap_or_default();
                if has_state(&states, STATE_DEFUNCT) {
                    continue;
                }
                if !states.is_empty()
                    && !has_state(&states, STATE_SHOWING)
                    && !has_state(&states, STATE_VISIBLE)
                {
                    continue;
                }
                let (wx, wy, ww, wh) = dbus_call::<_, (i32, i32, i32, i32)>(
                    conn,
                    &win_bus,
                    win_path_str,
                    ATSPI_COMPONENT_IFACE,
                    "GetExtents",
                    &(ATSPI_COORD_SCREEN,),
                )
                .unwrap_or((0, 0, 0, 0));
                if ww <= 0 || wh <= 0 {
                    continue;
                }
                let title = dbus_get_prop::<String>(
                    conn,
                    &win_bus,
                    win_path_str,
                    ATSPI_ACCESSIBLE_IFACE,
                    "Name",
                )
                .unwrap_or_default();
                if let Some(needle) = &title_lower
                    && !title.to_ascii_lowercase().contains(needle)
                {
                    continue;
                }
                let hwnd = i64::from(
                    x11.and_then(|s| find_x11_window_on_state(s, app_pid, Some(&title)))
                        .unwrap_or(0),
                );
                out.push(LinuxWindowInfo {
                    pid: app_pid,
                    hwnd,
                    title,
                    executable: exe_name.clone(),
                    bounds: BoundsRect {
                        x: wx,
                        y: wy,
                        width: ww,
                        height: wh,
                    },
                    active: false,
                });
                if out.len() >= args.limit {
                    return Ok(out);
                }
            }
        }
        return Ok(out);
    }

    if x11.is_none() {
        return Err(StepError::Environment(
            "neither X11 (`DISPLAY`) nor AT-SPI2 is available to enumerate Linux windows"
                .to_string(),
        ));
    }
    Ok(out)
}

fn format_linux_windows_json(windows: &[LinuxWindowInfo]) -> Value {
    let items: Vec<Value> = windows
        .iter()
        .map(|w| {
            let mut obj = json!({
                "pid": w.pid,
                "hwnd": w.hwnd,
                "title": w.title,
                "bounds": w.bounds,
                "active": w.active,
            });
            if let Some(exe) = &w.executable
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("executable".to_string(), json!(exe));
            }
            obj
        })
        .collect();
    json!({
        "count": items.len(),
        "windows": items,
    })
}

fn poll_linux_focus_window(
    x11: Option<&X11State>,
    atspi: Option<&Connection>,
    args: &FocusWindowArgs,
) -> Result<LinuxWindowInfo, StepError> {
    let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);
    let list_args = ListWindowsArgs {
        title_contains: args.title_contains.clone(),
        executable: args.executable.clone(),
        limit: 256,
    };
    loop {
        let candidates = collect_linux_windows(x11, atspi, &list_args)?;
        for win in candidates {
            if let Some(expected_pid) = args.pid
                && !is_same_or_descendant_pid(win.pid, expected_pid)
            {
                continue;
            }
            if let Some(expected_hwnd) = args.hwnd
                && win.hwnd != expected_hwnd
            {
                continue;
            }
            return Ok(win);
        }
        if Instant::now() >= deadline {
            return Err(StepError::Timeout(format!(
                "timed out after {}ms waiting for Linux window matching focus criteria",
                args.timeout_ms
            )));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn find_x11_window_on_state(
    state: &X11State,
    pid: u32,
    title_hint: Option<&str>,
) -> Option<X11Window> {
    let hint_lower = title_hint.map(str::to_ascii_lowercase);
    let mut fallback_match = None;

    for win in x11_client_list_windows(state) {
        if x11_window_pid(state, win) == Some(pid) {
            if let Some(needle) = &hint_lower {
                let name = read_x11_window_title(
                    &state.conn,
                    win,
                    state.atoms.net_wm_name,
                    state.atoms.utf8_string,
                );
                if name.to_ascii_lowercase().contains(needle) {
                    return Some(win);
                }
                if fallback_match.is_none() {
                    fallback_match = Some(win);
                }
            } else {
                return Some(win);
            }
        }
    }
    fallback_match
}

fn read_x11_window_title(
    conn: &RustConnection,
    win: X11Window,
    net_wm_name_atom: u32,
    utf8_atom: u32,
) -> String {
    if let Ok(cookie) = conn.get_property(false, win, net_wm_name_atom, utf8_atom, 0, 256)
        && let Ok(reply) = cookie.reply()
        && !reply.value.is_empty()
    {
        return String::from_utf8_lossy(&reply.value).into_owned();
    }
    if let Ok(cookie) = conn.get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
        && let Ok(reply) = cookie.reply()
        && !reply.value.is_empty()
    {
        return String::from_utf8_lossy(&reply.value).into_owned();
    }
    String::new()
}

fn x11_activate_window(state: &X11State, win: X11Window) -> Result<(), X11OpError> {
    let event = ClientMessageEvent::new(
        32,
        win,
        state.atoms.net_active_window,
        ClientMessageData::from([2u32, x11rb::CURRENT_TIME, 0, 0, 0]),
    );
    let _ = state
        .conn
        .send_event(
            false,
            state.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .map_err(|e| map_conn_err("X11 EWMH _NET_ACTIVE_WINDOW failed", e))?;
    let _ = state
        .conn
        .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
        .map_err(|e| map_conn_err("X11 ConfigureWindow raise failed", e))?;
    let _ = state
        .conn
        .set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME)
        .map_err(|e| map_conn_err("X11 SetInputFocus failed", e))?;
    state
        .conn
        .sync()
        .map_err(|e| map_reply_err("X11 sync after window focus failed", e))
}

fn raise_and_focus_x11_state(state: &X11State, pid: u32, hwnd: i64) -> Result<(), X11OpError> {
    let target = if hwnd > 0 {
        u32::try_from(hwnd).ok()
    } else {
        None
    }
    .or_else(|| find_x11_window_on_state(state, pid, None));

    if let Some(win) = target
        && let Err(X11OpError::Disconnected(msg)) = x11_activate_window(state, win)
    {
        return Err(X11OpError::Disconnected(msg));
    }
    Ok(())
}

fn capture_x11_root_png(
    state: &mut X11State,
    tree: Option<&SharedTreeData>,
    mask_inputs: bool,
) -> Result<(Vec<u8>, u32, u32, usize), X11OpError> {
    let crop_w = state.root_width.max(1);
    let crop_h = state.root_height.max(1);
    let (img, visual_id) =
        X11Image::get(&state.conn, state.root, 0, 0, crop_w, crop_h).map_err(|err| {
            classify_x11_image_err(&state.conn, "X11 root GetImage capture failed", err)
        })?;

    let layout = state
        .pixel_layout_for_visual(visual_id)
        .map_err(X11OpError::Other)?;
    let width = u32::from(crop_w);
    let height = u32::from(crop_h);
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    for cy in 0..crop_h {
        for cx in 0..crop_w {
            let pixel = img.get_pixel(cx, cy);
            let (r16, g16, b16) = layout.decode(pixel);
            let offset = ((u32::from(cy) * width + u32::from(cx)) * 4) as usize;
            rgba[offset] = (r16 >> 8) as u8;
            rgba[offset + 1] = (g16 >> 8) as u8;
            rgba[offset + 2] = (b16 >> 8) as u8;
            rgba[offset + 3] = 255;
        }
    }

    let masked_count = if mask_inputs && let Some(t) = tree {
        mask_tree_inputs(&mut rgba, width, height, t)
    } else {
        0
    };
    let png_bytes = encode_rgba_png(&rgba, width, height).map_err(X11OpError::Other)?;
    Ok((png_bytes, width, height, masked_count))
}

fn capture_x11_window_png(
    state: &mut X11State,
    pid: u32,
    hwnd: i64,
    tree: &SharedTreeData,
    mask_inputs: bool,
) -> Result<(Vec<u8>, u32, u32, usize), X11OpError> {
    raise_and_focus_x11_state(state, pid, hwnd)?;

    let width = tree.win_width.max(1);
    let height = tree.win_height.max(1);
    let root_w = i32::from(state.root_width);
    let root_h = i32::from(state.root_height);

    let vis_x0 = tree.win_left.clamp(0, root_w);
    let vis_y0 = tree.win_top.clamp(0, root_h);
    let vis_x1 = tree.win_left.saturating_add(width as i32).clamp(0, root_w);
    let vis_y1 = tree.win_top.saturating_add(height as i32).clamp(0, root_h);

    if vis_x1 <= vis_x0 || vis_y1 <= vis_y0 {
        return Err(X11OpError::Other(StepError::Environment(format!(
            "target X11 window at ({}, {}) {}x{} lies completely outside root screen {}x{}",
            tree.win_left, tree.win_top, width, height, root_w, root_h
        ))));
    }

    let crop_w = (vis_x1 - vis_x0) as u16;
    let crop_h = (vis_y1 - vis_y0) as u16;
    let (img, visual_id) = X11Image::get(
        &state.conn,
        state.root,
        vis_x0 as i16,
        vis_y0 as i16,
        crop_w,
        crop_h,
    )
    .map_err(|err| classify_x11_image_err(&state.conn, "X11 GetImage capture failed", err))?;

    let layout = state
        .pixel_layout_for_visual(visual_id)
        .map_err(X11OpError::Other)?;

    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }

    let dst_off_x = (vis_x0 - tree.win_left) as u32;
    let dst_off_y = (vis_y0 - tree.win_top) as u32;
    for cy in 0..crop_h {
        for cx in 0..crop_w {
            let pixel = img.get_pixel(cx, cy);
            let (r16, g16, b16) = layout.decode(pixel);
            let dx = dst_off_x + u32::from(cx);
            let dy = dst_off_y + u32::from(cy);
            if dx < width && dy < height {
                let offset = ((dy * width + dx) * 4) as usize;
                rgba[offset] = (r16 >> 8) as u8;
                rgba[offset + 1] = (g16 >> 8) as u8;
                rgba[offset + 2] = (b16 >> 8) as u8;
                rgba[offset + 3] = 255;
            }
        }
    }

    let masked_count = if mask_inputs {
        mask_tree_inputs(&mut rgba, width, height, tree)
    } else {
        0
    };

    let png_bytes = encode_rgba_png(&rgba, width, height).map_err(X11OpError::Other)?;
    Ok((png_bytes, width, height, masked_count))
}

fn x11_coord_i16(axis: &str, value: i32) -> Result<i16, X11OpError> {
    i16::try_from(value).map_err(|_| {
        X11OpError::Other(StepError::Execution(format!(
            "X11 {axis} coordinate `{value}` overflows i16"
        )))
    })
}

fn x11_move_on_state(
    state: &mut X11State,
    focus_target: Option<(u32, i64)>,
    sx: i32,
    sy: i32,
) -> Result<(), X11OpError> {
    if let Some((pid, hwnd)) = focus_target {
        raise_and_focus_x11_state(state, pid, hwnd)?;
    }
    let rx = x11_coord_i16("X", sx)?;
    let ry = x11_coord_i16("Y", sy)?;
    let _ = state
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            state.root,
            rx,
            ry,
            0,
        )
        .map_err(|err| map_conn_err("XTEST pointer move failed", err))?;
    state
        .conn
        .sync()
        .map_err(|err| map_reply_err("X11 sync after hover failed", err))
}

fn x11_click_on_state(
    state: &mut X11State,
    focus_target: Option<(u32, i64)>,
    sx: i32,
    sy: i32,
    button: ClickButton,
    modifiers: &[DesktopModifier],
) -> Result<(), X11OpError> {
    if let Some((pid, hwnd)) = focus_target {
        raise_and_focus_x11_state(state, pid, hwnd)?;
    }
    let rx = x11_coord_i16("X", sx)?;
    let ry = x11_coord_i16("Y", sy)?;

    let mut mod_keycodes = Vec::with_capacity(modifiers.len());
    for &m in modifiers {
        let keysym = desktop_modifier_keysym(m);
        let (kc, _, _) = state.resolve_keycode(keysym)?;
        mod_keycodes.push(kc);
    }

    let _ = state
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            state.root,
            rx,
            ry,
            0,
        )
        .map_err(|err| map_conn_err("XTEST pointer move failed", err))?;

    let mut pressed_mods = Vec::with_capacity(mod_keycodes.len());
    let mut click_result: Result<(), X11OpError> = Ok(());
    for &kc in &mod_keycodes {
        match state
            .conn
            .xtest_fake_input(
                xproto::KEY_PRESS_EVENT,
                kc,
                x11rb::CURRENT_TIME,
                state.root,
                0,
                0,
                0,
            )
            .map_err(|err| map_conn_err("XTEST click modifier press failed", err))
        {
            Ok(_) => pressed_mods.push(kc),
            Err(err) => {
                click_result = Err(err);
                break;
            }
        }
    }

    let (btn_detail, clicks) = match button {
        ClickButton::Left => (1u8, 1usize),
        ClickButton::Right => (3u8, 1usize),
        ClickButton::Double => (1u8, 2usize),
        ClickButton::Triple => (1u8, 3usize),
    };

    if click_result.is_ok() {
        for idx in 0..clicks {
            if idx > 0 {
                thread::sleep(Duration::from_millis(25));
            }
            if let Err(err) = state
                .conn
                .xtest_fake_input(
                    xproto::BUTTON_PRESS_EVENT,
                    btn_detail,
                    x11rb::CURRENT_TIME,
                    state.root,
                    0,
                    0,
                    0,
                )
                .map_err(|err| map_conn_err("XTEST button press failed", err))
            {
                click_result = Err(err);
                break;
            }
            if let Err(err) = state
                .conn
                .xtest_fake_input(
                    xproto::BUTTON_RELEASE_EVENT,
                    btn_detail,
                    x11rb::CURRENT_TIME,
                    state.root,
                    0,
                    0,
                    0,
                )
                .map_err(|err| map_conn_err("XTEST button release failed", err))
            {
                click_result = Err(err);
                break;
            }
            if let Err(err) = state
                .conn
                .sync()
                .map_err(|err| map_reply_err("X11 sync after click failed", err))
            {
                click_result = Err(err);
                break;
            }
        }
    }

    // Always release held modifier keys in reverse order even if a press or click failed.
    for &kc in pressed_mods.iter().rev() {
        let _ = state.conn.xtest_fake_input(
            xproto::KEY_RELEASE_EVENT,
            kc,
            x11rb::CURRENT_TIME,
            state.root,
            0,
            0,
            0,
        );
    }
    if !pressed_mods.is_empty() {
        let _ = state.conn.sync();
    }
    click_result
}

fn x11_scroll_on_state(
    state: &mut X11State,
    focus_target: Option<(u32, i64)>,
    sx: i32,
    sy: i32,
    delta_x: f64,
    delta_y: f64,
) -> Result<(), X11OpError> {
    if let Some((pid, hwnd)) = focus_target {
        raise_and_focus_x11_state(state, pid, hwnd)?;
    }
    let rx = x11_coord_i16("X", sx)?;
    let ry = x11_coord_i16("Y", sy)?;
    let _ = state
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            state.root,
            rx,
            ry,
            0,
        )
        .map_err(|err| map_conn_err("XTEST scroll move failed", err))?;

    // X11 mouse wheel buttons: 4 = up, 5 = down, 6 = left, 7 = right.
    let v_notches = scroll_delta_to_notches(delta_y);
    if v_notches != 0 {
        let btn = if v_notches > 0 { 5u8 } else { 4u8 };
        for _ in 0..v_notches.unsigned_abs() {
            let _ = state
                .conn
                .xtest_fake_input(
                    xproto::BUTTON_PRESS_EVENT,
                    btn,
                    x11rb::CURRENT_TIME,
                    state.root,
                    0,
                    0,
                    0,
                )
                .map_err(|err| map_conn_err("XTEST vertical scroll press failed", err))?;
            let _ = state
                .conn
                .xtest_fake_input(
                    xproto::BUTTON_RELEASE_EVENT,
                    btn,
                    x11rb::CURRENT_TIME,
                    state.root,
                    0,
                    0,
                    0,
                )
                .map_err(|err| map_conn_err("XTEST vertical scroll release failed", err))?;
        }
    }

    let h_notches = scroll_delta_to_notches(delta_x);
    if h_notches != 0 {
        let btn = if h_notches > 0 { 7u8 } else { 6u8 };
        for _ in 0..h_notches.unsigned_abs() {
            let _ = state
                .conn
                .xtest_fake_input(
                    xproto::BUTTON_PRESS_EVENT,
                    btn,
                    x11rb::CURRENT_TIME,
                    state.root,
                    0,
                    0,
                    0,
                )
                .map_err(|err| map_conn_err("XTEST horizontal scroll press failed", err))?;
            let _ = state
                .conn
                .xtest_fake_input(
                    xproto::BUTTON_RELEASE_EVENT,
                    btn,
                    x11rb::CURRENT_TIME,
                    state.root,
                    0,
                    0,
                    0,
                )
                .map_err(|err| map_conn_err("XTEST horizontal scroll release failed", err))?;
        }
    }

    state
        .conn
        .sync()
        .map_err(|err| map_reply_err("X11 sync after scroll failed", err))
}

fn x11_drag_on_state(
    state: &mut X11State,
    focus_target: Option<(u32, i64)>,
    from: (i32, i32),
    to: (i32, i32),
    button: DragButton,
    steps: u32,
    duration_ms: u64,
) -> Result<(), X11OpError> {
    if let Some((pid, hwnd)) = focus_target {
        raise_and_focus_x11_state(state, pid, hwnd)?;
    }
    let btn_detail = match button {
        DragButton::Left => 1u8,
        DragButton::Middle => 2u8,
        DragButton::Right => 3u8,
    };
    let fx = x11_coord_i16("X", from.0)?;
    let fy = x11_coord_i16("Y", from.1)?;
    let _ = state
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            state.root,
            fx,
            fy,
            0,
        )
        .map_err(|err| map_conn_err("XTEST drag start move failed", err))?;
    let _ = state
        .conn
        .xtest_fake_input(
            xproto::BUTTON_PRESS_EVENT,
            btn_detail,
            x11rb::CURRENT_TIME,
            state.root,
            0,
            0,
            0,
        )
        .map_err(|err| map_conn_err("XTEST drag button press failed", err))?;
    state
        .conn
        .sync()
        .map_err(|err| map_reply_err("X11 sync after drag press failed", err))?;

    let delay = drag_step_delay(duration_ms, steps);
    let mut motion_err: Option<X11OpError> = None;
    for (x, y) in interpolate_drag_points(from, to, steps) {
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        let (rx, ry) = match (x11_coord_i16("X", x), x11_coord_i16("Y", y)) {
            (Ok(rx), Ok(ry)) => (rx, ry),
            (Err(err), _) | (_, Err(err)) => {
                motion_err = Some(err);
                break;
            }
        };
        if let Err(err) = state
            .conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                state.root,
                rx,
                ry,
                0,
            )
            .map_err(|err| map_conn_err("XTEST drag motion failed", err))
        {
            motion_err = Some(err);
            break;
        }
        if let Err(err) = state
            .conn
            .flush()
            .map_err(|err| map_conn_err("X11 flush during drag failed", err))
        {
            motion_err = Some(err);
            break;
        }
    }

    let release_res = state
        .conn
        .xtest_fake_input(
            xproto::BUTTON_RELEASE_EVENT,
            btn_detail,
            x11rb::CURRENT_TIME,
            state.root,
            0,
            0,
            0,
        )
        .map_err(|err| map_conn_err("XTEST drag button release failed", err))
        .and_then(|_| {
            state
                .conn
                .sync()
                .map_err(|err| map_reply_err("X11 sync after drag release failed", err))
        });

    if let Some(err) = motion_err {
        return Err(err);
    }
    release_res
}

fn desktop_modifier_keysym(modifier: DesktopModifier) -> u32 {
    match modifier {
        DesktopModifier::Ctrl => 0xffe3,
        DesktopModifier::Shift => 0xffe1,
        DesktopModifier::Alt => 0xffe9,
        DesktopModifier::Meta => 0xffeb,
    }
}

fn modifier_keysym(modifier: KeyModifier) -> u32 {
    match modifier {
        KeyModifier::Ctrl => 0xffe3,
        KeyModifier::RCtrl => 0xffe4,
        KeyModifier::Alt => 0xffe9,
        KeyModifier::RAlt => 0xffea,
        KeyModifier::Shift => 0xffe1,
        KeyModifier::RShift => 0xffe2,
        KeyModifier::Meta => 0xffeb,
        KeyModifier::RMeta => 0xffec,
    }
}

fn main_key_keysym(key: &MainKey) -> u32 {
    match key {
        MainKey::Enter => 0xff0d,
        MainKey::Tab => 0xff09,
        MainKey::Escape => 0xff1b,
        MainKey::Backspace => 0xff08,
        MainKey::Delete => 0xffff,
        MainKey::Insert => 0xff63,
        MainKey::Space => 0x0020,
        MainKey::Home => 0xff50,
        MainKey::Left => 0xff51,
        MainKey::Up => 0xff52,
        MainKey::Right => 0xff53,
        MainKey::Down => 0xff54,
        MainKey::PageUp => 0xff55,
        MainKey::PageDown => 0xff56,
        MainKey::End => 0xff57,
        MainKey::PrintScreen => 0xff61,
        MainKey::CapsLock => 0xffe5,
        MainKey::Pause => 0xff13,
        MainKey::F(n) => 0xffbe + u32::from(n.saturating_sub(1)),
        MainKey::Char(ch) => char_to_x11_keysym(*ch),
    }
}

fn char_to_x11_keysym(ch: char) -> u32 {
    match ch {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        c if ('\u{0020}'..='\u{007e}').contains(&c) || ('\u{00a0}'..='\u{00ff}').contains(&c) => {
            c as u32
        }
        c => 0x0100_0000 | (c as u32),
    }
}

fn x11_send_key_chord_on_state(
    state: &mut X11State,
    focus_target: Option<(u32, i64)>,
    mods: &[KeyModifier],
    main_key: &MainKey,
) -> Result<(), X11OpError> {
    if let Some((pid, hwnd)) = focus_target {
        raise_and_focus_x11_state(state, pid, hwnd)?;
    }

    let mut mod_keycodes = Vec::with_capacity(mods.len() + 1);
    for &m in mods {
        let (kc, _, _) = state.resolve_keycode(modifier_keysym(m))?;
        mod_keycodes.push(kc);
    }

    let (main_kc, needs_shift, _) = state.resolve_keycode(main_key_keysym(main_key))?;
    if needs_shift && !mods.contains(&KeyModifier::Shift) && !mods.contains(&KeyModifier::RShift) {
        let (shift_kc, _, _) = state.resolve_keycode(modifier_keysym(KeyModifier::Shift))?;
        mod_keycodes.push(shift_kc);
    }

    let root = state.root;
    for &kc in &mod_keycodes {
        let _ = state
            .conn
            .xtest_fake_input(
                xproto::KEY_PRESS_EVENT,
                kc,
                x11rb::CURRENT_TIME,
                root,
                0,
                0,
                0,
            )
            .map_err(|e| map_conn_err("XTEST modifier press failed", e))?;
    }
    let _ = state
        .conn
        .xtest_fake_input(
            xproto::KEY_PRESS_EVENT,
            main_kc,
            x11rb::CURRENT_TIME,
            root,
            0,
            0,
            0,
        )
        .map_err(|e| map_conn_err("XTEST key press failed", e))?;
    let _ = state
        .conn
        .xtest_fake_input(
            xproto::KEY_RELEASE_EVENT,
            main_kc,
            x11rb::CURRENT_TIME,
            root,
            0,
            0,
            0,
        )
        .map_err(|e| map_conn_err("XTEST key release failed", e))?;
    for &kc in mod_keycodes.iter().rev() {
        let _ = state
            .conn
            .xtest_fake_input(
                xproto::KEY_RELEASE_EVENT,
                kc,
                x11rb::CURRENT_TIME,
                root,
                0,
                0,
                0,
            )
            .map_err(|e| map_conn_err("XTEST modifier release failed", e))?;
    }
    state
        .conn
        .sync()
        .map_err(|e| map_reply_err("X11 sync after key chord failed", e))
}

fn x11_type_string_on_state(
    state: &mut X11State,
    focus_target: Option<(u32, i64)>,
    text: &str,
    clear_existing: bool,
) -> Result<(), X11OpError> {
    if let Some((pid, hwnd)) = focus_target {
        raise_and_focus_x11_state(state, pid, hwnd)?;
    }

    // Load keyboard mapping once across the whole string and reuse cached lookups.
    let (shift_kc, _, _) = state.resolve_keycode(modifier_keysym(KeyModifier::Shift))?;
    let root = state.root;

    if clear_existing {
        let (ctrl_kc, _, _) = state.resolve_keycode(modifier_keysym(KeyModifier::Ctrl))?;
        let (a_kc, _, _) = state.resolve_keycode(u32::from(b'a'))?;
        let (bs_kc, _, _) = state.resolve_keycode(0xff08)?;
        for (ev, kc) in [
            (xproto::KEY_PRESS_EVENT, ctrl_kc),
            (xproto::KEY_PRESS_EVENT, a_kc),
            (xproto::KEY_RELEASE_EVENT, a_kc),
            (xproto::KEY_RELEASE_EVENT, ctrl_kc),
            (xproto::KEY_PRESS_EVENT, bs_kc),
            (xproto::KEY_RELEASE_EVENT, bs_kc),
        ] {
            let _ = state
                .conn
                .xtest_fake_input(ev, kc, x11rb::CURRENT_TIME, root, 0, 0, 0)
                .map_err(|e| map_conn_err("XTEST clear field failed", e))?;
        }
        state
            .conn
            .sync()
            .map_err(|e| map_reply_err("X11 sync after clear failed", e))?;
    }

    let mut pending_in_batch = 0usize;
    for ch in text.chars() {
        let keysym = char_to_x11_keysym(ch);
        let (kc, needs_shift, used_scratch) = state.resolve_keycode(keysym)?;
        if needs_shift {
            let _ = state
                .conn
                .xtest_fake_input(
                    xproto::KEY_PRESS_EVENT,
                    shift_kc,
                    x11rb::CURRENT_TIME,
                    root,
                    0,
                    0,
                    0,
                )
                .map_err(|e| map_conn_err("XTEST shift press failed", e))?;
        }
        let _ = state
            .conn
            .xtest_fake_input(
                xproto::KEY_PRESS_EVENT,
                kc,
                x11rb::CURRENT_TIME,
                root,
                0,
                0,
                0,
            )
            .map_err(|e| map_conn_err("XTEST char press failed", e))?;
        let _ = state
            .conn
            .xtest_fake_input(
                xproto::KEY_RELEASE_EVENT,
                kc,
                x11rb::CURRENT_TIME,
                root,
                0,
                0,
                0,
            )
            .map_err(|e| map_conn_err("XTEST char release failed", e))?;
        if needs_shift {
            let _ = state
                .conn
                .xtest_fake_input(
                    xproto::KEY_RELEASE_EVENT,
                    shift_kc,
                    x11rb::CURRENT_TIME,
                    root,
                    0,
                    0,
                    0,
                )
                .map_err(|e| map_conn_err("XTEST shift release failed", e))?;
        }
        pending_in_batch += 1;
        if used_scratch || pending_in_batch >= X11_TYPE_BATCH_CHARS {
            state
                .conn
                .sync()
                .map_err(|e| map_reply_err("X11 sync after typed batch failed", e))?;
            pending_in_batch = 0;
        }
    }

    if pending_in_batch > 0 {
        state
            .conn
            .sync()
            .map_err(|e| map_reply_err("X11 sync after typing failed", e))?;
    }
    Ok(())
}
