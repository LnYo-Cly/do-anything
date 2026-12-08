//! The `android.*` steps: drive one device through the `adb` binary.
//!
//! Plain adb is the cheapest surface an Android device offers, but it is also
//! the least semantic one: `input tap` takes pixels, and only `uiautomator`
//! knows which element sits under them. On the measured Android 14 container a
//! dump costs about 2.0 s and the cost is fixed — compression halves the bytes
//! and not the time — while `input tap` costs 24 ms. Every action therefore
//! stays a pure adb call, and reading the UI tree is its own step
//! ([`STEP_NAMES`]`[4]`) that only the cases needing text or resource ids pay
//! for. `android.tap_on` is the one convenience that spends the two seconds
//! knowingly: it dumps, resolves one node and taps its centre in one step.
//!
//! The device is reached through one configurable binary, `DA_ADB` (default
//! `adb`), and one optional serial, `DA_ANDROID_SERIAL` or the step's `serial`.
//! No step softens a missing adb, a missing device or a second attached device
//! into a skip: each fails with the action that fixes it, because a green run
//! that drove nothing is worse than a red one.
//!
//! Every step has a deadline, `timeout_ms`, 30 seconds unless the case asks for
//! another. A device that stops answering holds an adb command open for as long
//! as nobody kills it, so the deadline kills the command and fails the step with
//! the step, the deadline, the time that passed and the command it ran: the run
//! ends, and the message says what to change.
//!
//! A step that fails on a device that still answers records what the device
//! showed: a screenshot and the current UI tree, written into the case directory
//! and named in the error. A failure without those files costs a debugging cycle
//! — the report says a tap found no node, and nothing says which screen the tap
//! was on — while a device that does not answer at all, or a command that spent
//! its whole deadline, is not asked again: the step fails at once with what adb
//! printed.

mod adb;
mod dump;
mod mask;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::adb::{Adb, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS};
use self::dump::{Filter, Node, PrimaryFilter, ResolveError, SnapshotRefEntry};
use crate::core::lock::{LockError, ResourceLease};
use crate::core::paths;
use crate::core::registry::{
    Registry, SessionDefinition, StepDefinition, StepError, allow_retry, disallow_retry,
    no_lint_warnings,
};
use crate::core::session::{Evidence, MaskedViewportCapture, Session, Sessions, SynthesizedTarget};
use crate::drivers::vision::{self, ImageLocator, OcrLocator, VisionOffset, ocr};
use crate::report::base64_encode;

/// Registered session kind for Android `adb` trace evidence and cached screen geometry.
pub const SESSION_KIND: &str = "android";

/// Short settle window after switching the active Android IME to ADBKeyboard so
/// `AdbIME` finishes registering its broadcast receiver before `ADB_INPUT_B64`.
const IME_SWITCH_SETTLE: Duration = Duration::from_millis(100);

/// Android `KeyEvent.KEYCODE_PASTE`.
const KEYCODE_PASTE: &str = "279";

/// Step names, in the order they are registered.
pub const STEP_NAMES: [&str; 15] = [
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
];

/// Default swipe gesture duration in milliseconds.
const DEFAULT_SWIPE_DURATION_MS: u64 = 300;
/// Maximum swipe gesture duration in milliseconds.
const MAX_SWIPE_DURATION_MS: u64 = 60_000;
/// Default long-press duration in milliseconds.
const DEFAULT_LONG_PRESS_DURATION_MS: u64 = 800;
/// Minimum long-press duration in milliseconds.
const MIN_LONG_PRESS_DURATION_MS: u64 = 200;
/// Maximum long-press duration in milliseconds.
const MAX_LONG_PRESS_DURATION_MS: u64 = 10_000;
/// Default poll interval for `android.wait`, in milliseconds.
const DEFAULT_WAIT_POLL_MS: u64 = 500;
/// Minimum poll interval for `android.wait`, in milliseconds.
const MIN_WAIT_POLL_MS: u64 = 50;
/// Maximum poll interval for `android.wait`, in milliseconds.
const MAX_WAIT_POLL_MS: u64 = 10_000;
/// Maximum fixed sleep duration for `android.wait` (`ms`), in milliseconds.
const MAX_WAIT_SLEEP_MS: u64 = 60_000;
/// Resource lease namespace for per-device exclusive execution locks.
const DEVICE_LEASE_NAMESPACE: &str = "android-device";

/// The eight bytes every PNG starts with.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The longest one evidence command of a failed step may take.
///
/// Evidence is a record, not the work: a screenshot costs about 160 ms and a
/// dump about 2 s on the measured container, so ten seconds is already generous,
/// and a device that has stopped answering cannot add a second full deadline to
/// a failure that already took one.
const EVIDENCE_TIMEOUT: Duration = Duration::from_secs(10);

/// One active `adb forward` or `adb reverse` mapping owned by a session and
/// removed automatically when the session closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveForward {
    reverse: bool,
    target: String,
}

/// Serializable handle persisted across `da session` invocations.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AndroidSessionHandle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    serial: Option<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewport: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refs: Vec<SnapshotRefEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    forwards: Vec<ActiveForward>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_ime: Option<String>,
}

/// Per-case / persistent interactive session state for Android `adb` steps.
///
/// Holds an exclusive cross-process [`ResourceLease`] for the target device
/// while active, tracks `adb forward`/`adb reverse` tunnels and temporarily
/// switched IMEs for cleanup on close, caches screen `(width, height)`, the
/// most recent parsed UI hierarchy and interactive `ref` table for `da session`,
/// and captures password-masked screenshots when `--trace-steps`, `--record`,
/// or visual `da session` is used.
struct AndroidSession {
    adb: Adb,
    viewport: Option<(u32, u32)>,
    dirty: bool,
    last_step_ok: bool,
    last_nodes: Vec<Node>,
    refs: Vec<SnapshotRefEntry>,
    last_step_metadata: Option<Value>,
    forwards: Vec<ActiveForward>,
    previous_ime: Option<String>,
    lease: Option<ResourceLease>,
    lease_key: Option<String>,
}

impl AndroidSession {
    fn new(adb: Adb) -> Self {
        Self {
            adb,
            viewport: None,
            dirty: false,
            last_step_ok: false,
            last_nodes: Vec::new(),
            refs: Vec::new(),
            last_step_metadata: None,
            forwards: Vec::new(),
            previous_ime: None,
            lease: None,
            lease_key: None,
        }
    }

    fn ensure_lease(&mut self, adb: &Adb) -> Result<(), StepError> {
        let key = adb.lease_key();
        if self.lease.is_some() && self.lease_key.as_deref() == Some(key.as_str()) {
            return Ok(());
        }
        self.lease = None;
        self.lease_key = None;
        let lease =
            ResourceLease::acquire(DEVICE_LEASE_NAMESPACE, &key, adb.timeout()).map_err(|err| {
                match err {
                    LockError::Timeout { .. } => StepError::Timeout(err.to_string()),
                    LockError::InvalidKey(msg) => StepError::InvalidArguments(msg),
                    LockError::Io(msg) => StepError::Environment(msg),
                }
            })?;
        self.lease = Some(lease);
        self.lease_key = Some(key);
        Ok(())
    }

    fn record_forward(&mut self, entry: ActiveForward) {
        if !self.forwards.contains(&entry) {
            self.forwards.push(entry);
        }
    }

    fn remove_forward(&mut self, entry: &ActiveForward) {
        self.forwards.retain(|existing| existing != entry);
    }

    fn cleanup_forwards(&mut self) -> Result<(), String> {
        let forwards = std::mem::take(&mut self.forwards);
        cleanup_forward_list(&self.adb, &forwards)
    }

    fn restore_previous_ime(&mut self) -> Result<(), String> {
        let previous = self.previous_ime.take();
        restore_ime_if_set(&self.adb, previous.as_deref())
    }

    fn capture_png(&mut self) -> Result<Vec<Evidence>, String> {
        let evidence = self.adb.bounded_by(EVIDENCE_TIMEOUT);
        let Ok(raw_png) = evidence.exec_out(&["screencap", "-p"], "capture the Android screen")
        else {
            return Ok(Vec::new());
        };
        if !raw_png.starts_with(PNG_SIGNATURE) {
            return Ok(Vec::new());
        }
        if self.viewport.is_none()
            && let Some(dims) = png_dimensions(&raw_png)
        {
            self.viewport = Some(dims);
        }
        let png = mask::mask_password_rects(&raw_png, &self.last_nodes)
            .map(|(masked, _)| masked)
            .unwrap_or(raw_png);
        Ok(vec![Evidence::bytes("screenshot.png", png)?])
    }

    fn lookup_ref(&self, ref_id: &str) -> Option<&SnapshotRefEntry> {
        let needle = ref_id.trim();
        self.refs.iter().find(|entry| entry.ref_id == needle)
    }

    /// Reads the live UI hierarchy, retrying once after a short settle delay if
    /// Android 15 reports a transient animation `could not get idle state`.
    fn read_hierarchy_settled(&self) -> Result<Vec<Node>, StepError> {
        read_hierarchy_settled_with(&self.adb)
    }
}

fn cleanup_forward_list(adb: &Adb, forwards: &[ActiveForward]) -> Result<(), String> {
    if forwards.is_empty() {
        return Ok(());
    }
    let bounded = adb.bounded_by(EVIDENCE_TIMEOUT);
    let mut errors = Vec::new();
    for entry in forwards.iter().rev() {
        let (subcmd, label) = if entry.reverse {
            ("reverse", "remove reverse port forward")
        } else {
            ("forward", "remove port forward")
        };
        if let Err(err) = bounded.run_device(&[subcmd, "--remove", &entry.target], label) {
            errors.push(err.message().to_string());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn restore_ime_if_set(adb: &Adb, ime: Option<&str>) -> Result<(), String> {
    let Some(ime) = ime.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    let bounded = adb.bounded_by(EVIDENCE_TIMEOUT);
    let quoted = shell_quote(ime);
    bounded
        .shell_combined(
            &["ime", "set", &quoted],
            "restore previous Android input method",
        )
        .map_err(|err| err.message().to_string())
        .and_then(|out| {
            if let Some(line) = broadcast_error_line(&out) {
                Err(format!(
                    "could not restore previous Android input method: {line}"
                ))
            } else {
                Ok(())
            }
        })
}

impl Session for AndroidSession {
    fn close(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Err(err) = self.cleanup_forwards() {
            errors.push(err);
        }
        if let Err(err) = self.restore_previous_ime() {
            errors.push(err);
        }
        self.lease = None;
        self.lease_key = None;
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        if !self.last_step_ok {
            return Ok(Vec::new());
        }
        self.capture_png()
    }

    fn step_evidence(&mut self) -> Result<Vec<Evidence>, String> {
        if !self.dirty || !self.last_step_ok {
            return Ok(Vec::new());
        }
        self.dirty = false;
        self.capture_png()
    }

    fn detach(&mut self) -> Result<Option<Value>, String> {
        // Release the exclusive OS file lease on detach so the next `da session`
        // command can reattach without deadlocking itself. Tracked port forwards
        // stay serialized in the handle and are cleaned up on `da session stop`.
        self.lease = None;
        self.lease_key = None;
        let handle = AndroidSessionHandle {
            serial: self.adb.explicit_serial().map(str::to_string),
            timeout_ms: self.adb.timeout_ms(),
            viewport: self.viewport,
            refs: self.refs.clone(),
            forwards: self.forwards.clone(),
            previous_ime: self.previous_ime.clone(),
        };
        serde_json::to_value(handle)
            .map(Some)
            .map_err(|err| format!("failed to serialize Android session handle: {err}"))
    }

    fn snapshot(
        &mut self,
        _scope_ref: Option<&str>,
        _max_depth: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        let nodes = self
            .read_hierarchy_settled()
            .map_err(|err| err.message().to_string())?;
        if let Some(dims) = dump::viewport_bounds(&nodes) {
            self.viewport = Some(dims);
        }
        let (snap, refs) = dump::build_snapshot(&nodes, self.viewport, max_nodes);
        self.last_nodes = nodes;
        self.refs = refs;
        Ok(Some(snap))
    }

    fn take_step_metadata(&mut self) -> Option<Value> {
        self.last_step_metadata.take()
    }

    fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
        if self.last_nodes.is_empty()
            && let Ok(nodes) = self.read_hierarchy_settled()
        {
            if let Some(dims) = dump::viewport_bounds(&nodes) {
                self.viewport = Some(dims);
            }
            self.last_nodes = nodes;
        }
        let bounded = self.adb.bounded_by(EVIDENCE_TIMEOUT);
        let raw_png = bounded
            .exec_out(&["screencap", "-p"], "capture the Android screen")
            .map_err(|err| err.message().to_string())?;
        if !raw_png.starts_with(PNG_SIGNATURE) {
            return Err(format!(
                "could not capture the Android screen: device returned {} non-PNG bytes; check that the screen is on",
                raw_png.len()
            ));
        }
        let (png, _) = mask::mask_password_rects(&raw_png, &self.last_nodes)?;
        let (width, height) = png_dimensions(&png).ok_or_else(|| {
            "could not read Android screenshot dimensions from PNG header".to_string()
        })?;
        self.viewport = Some((width, height));
        Ok(Some(MaskedViewportCapture { png, width, height }))
    }

    fn synthesize_ref(&mut self, ref_id: &str) -> Result<Option<SynthesizedTarget>, String> {
        Ok(self.lookup_ref(ref_id).map(|entry| SynthesizedTarget {
            locator: entry.locator.clone(),
            fragile: entry.fragile,
        }))
    }

    fn synthesize_at_point(&mut self, x: f64, y: f64) -> Result<Option<SynthesizedTarget>, String> {
        if self.last_nodes.is_empty()
            && let Ok(nodes) = self.read_hierarchy_settled()
        {
            if let Some(dims) = dump::viewport_bounds(&nodes) {
                self.viewport = Some(dims);
            }
            self.last_nodes = nodes;
        }
        let Some(idx) = dump::node_at_point(&self.last_nodes, x, y, self.viewport) else {
            return Ok(None);
        };
        Ok(dump::synthesize_locator(&self.last_nodes, idx)
            .map(|(locator, fragile)| SynthesizedTarget { locator, fragile }))
    }
}

fn reattach_session(handle: &Value) -> Result<Box<dyn Session>, String> {
    let parsed: AndroidSessionHandle = serde_json::from_value(handle.clone())
        .map_err(|err| format!("invalid Android session handle: {err}"))?;
    let adb = Adb::from_arguments(
        "android.session",
        parsed.serial.as_deref(),
        parsed.timeout_ms.clamp(1, MAX_TIMEOUT_MS),
    );
    let mut session = AndroidSession::new(adb);
    session.viewport = parsed.viewport;
    session.refs = parsed.refs;
    session.forwards = parsed.forwards;
    session.previous_ime = parsed.previous_ime;
    Ok(Box::new(session))
}

fn dispose_session_handle(handle: &Value) -> Result<(), String> {
    let parsed: AndroidSessionHandle = serde_json::from_value(handle.clone())
        .map_err(|err| format!("invalid Android session handle: {err}"))?;
    if parsed.forwards.is_empty() && parsed.previous_ime.is_none() {
        return Ok(());
    }
    let adb = Adb::from_arguments(
        "android.session",
        parsed.serial.as_deref(),
        parsed.timeout_ms.clamp(1, MAX_TIMEOUT_MS),
    );
    let mut errors = Vec::new();
    if let Err(err) = cleanup_forward_list(&adb, &parsed.forwards) {
        errors.push(err);
    }
    if let Err(err) = restore_ime_if_set(&adb, parsed.previous_ime.as_deref()) {
        errors.push(err);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Registers every Android step, persistent session lifecycle handler, and
/// interactive session validators.
pub fn register(registry: &mut Registry) -> Result<(), String> {
    registry.register_session(SessionDefinition {
        kind: SESSION_KIND,
        reattach: reattach_session,
        dispose_handle: dispose_session_handle,
    })?;
    for definition in [
        launch_step()?,
        tap_step()?,
        input_text_step()?,
        screenshot_step()?,
        dump_step()?,
        tap_on_step()?,
        swipe_step()?,
        press_step()?,
        read_step()?,
        wait_step()?,
        devices_step()?,
        stop_step()?,
        clear_step()?,
        forward_step()?,
        long_press_step()?,
    ] {
        registry.register(definition)?;
    }
    registry.register_session_validator("android.tap_on", validate_tap_on_session)?;
    registry.register_session_validator("android.read", validate_read_session)?;
    registry.register_session_validator("android.wait", validate_wait_session)?;
    registry.register_session_validator("android.long_press", validate_long_press_session)?;
    Ok(())
}

/// Builds `android.launch`, which takes a package, a component, or both.
fn launch_step() -> Result<StepDefinition, String> {
    let mut definition = step::<LaunchArgs>(
        STEP_NAMES[0],
        "Starts `package`, or the component `package`/`activity`, on the device and returns the `package` and the `component` it started.",
        validate_launch,
        run_launch,
    )?;
    strings(
        &mut definition.args_schema,
        &["package", "activity", "serial"],
    );
    Ok(definition)
}

/// Builds `android.tap`, which takes only pixels.
fn tap_step() -> Result<StepDefinition, String> {
    let mut definition = step::<TapArgs>(
        STEP_NAMES[1],
        "Taps the screen at `x`, `y` in pixels and returns the point; it reads no UI tree, so it costs one adb call.",
        validate_tap,
        run_tap,
    )?;
    strings(&mut definition.args_schema, &["serial"]);
    Ok(definition)
}

/// Builds `android.input_text`, which types into the focused field.
fn input_text_step() -> Result<StepDefinition, String> {
    let mut definition = step::<InputTextArgs>(
        STEP_NAMES[2],
        "Types `text` into the focused field (`method`: `auto`, `input`, `adb_keyboard`, or `clipboard`) and returns the number of `characters` sent and the resolved `method`.",
        validate_input_text,
        run_input_text,
    )?;
    strings(&mut definition.args_schema, &["serial"]);
    Ok(definition)
}

/// Builds `android.screenshot`, which takes only the output path.
fn screenshot_step() -> Result<StepDefinition, String> {
    let mut definition = step::<ScreenshotArgs>(
        STEP_NAMES[3],
        "Writes a PNG of the screen to `path`, which resolves against the case file's directory, and returns the `path` and the number of `bytes` written.",
        validate_screenshot,
        run_screenshot,
    )?;
    strings(&mut definition.args_schema, &["serial"]);
    Ok(definition)
}

/// Builds `android.dump`, the one step that pays the dump cost on purpose.
fn dump_step() -> Result<StepDefinition, String> {
    let mut definition = step::<DumpArgs>(
        STEP_NAMES[4],
        "Dumps the UI hierarchy and returns its `nodes` — each with `text`, `resource_id`, `content_desc`, `class`, `bounds` and `center` — plus, when a locator (`text`, `contains`, `resource_id`, `content_desc` or `class`, optionally qualified by `nth`) is given, the resolved node as `target`; one dump costs about two seconds.",
        validate_dump,
        run_dump,
    )?;
    strings(
        &mut definition.args_schema,
        &[
            "text",
            "contains",
            "resource_id",
            "content_desc",
            "class",
            "serial",
        ],
    );
    integers(&mut definition.args_schema, &["nth"]);
    definition.check_retry = allow_retry;
    Ok(definition)
}

/// Builds `android.tap_on`, which dumps, resolves one node (or matches a local
/// `image:` / `ocr:` visual locator) and taps its centre.
fn tap_on_step() -> Result<StepDefinition, String> {
    let mut definition = step::<TapOnArgs>(
        STEP_NAMES[5],
        "Resolves a UI node (`text`, `contains`, `resource_id`, `content_desc`, or `class`) or a local zero-token `image:` / `ocr:` visual locator and taps its centre.",
        validate_tap_on,
        run_tap_on,
    )?;
    strings(
        &mut definition.args_schema,
        &[
            "text",
            "contains",
            "resource_id",
            "content_desc",
            "class",
            "serial",
        ],
    );
    integers(&mut definition.args_schema, &["nth"]);
    apply_android_vision_schema(&mut definition.args_schema, true, false);
    Ok(definition)
}

/// Builds `android.swipe`, which swipes between two screen coordinates in pixels.
fn swipe_step() -> Result<StepDefinition, String> {
    let mut definition = step::<SwipeArgs>(
        STEP_NAMES[6],
        "Swipes from (`from_x`, `from_y`) to (`to_x`, `to_y`) over `duration_ms` milliseconds with `input swipe`; costs one adb call and reads no UI tree.",
        validate_swipe,
        run_swipe,
    )?;
    strings(&mut definition.args_schema, &["serial"]);
    Ok(definition)
}

/// Builds `android.press`, which sends a key event to the device.
fn press_step() -> Result<StepDefinition, String> {
    let mut definition = step::<PressArgs>(
        STEP_NAMES[7],
        "Sends an Android key event (for example `back`, `home`, `enter`, `recent`, `delete`, a `KEYCODE_*` name or numeric keycode) with `input keyevent`.",
        validate_press,
        run_press,
    )?;
    strings(&mut definition.args_schema, &["serial"]);
    Ok(definition)
}

/// Builds `android.read`, which dumps and reads one UI node, or reads via local `image:` / `ocr:`.
fn read_step() -> Result<StepDefinition, String> {
    let mut definition = step::<ReadArgs>(
        STEP_NAMES[8],
        "Resolves a UI node (`text`, `contains`, `resource_id`, `content_desc`, or `class`) and returns its metadata, or performs local zero-token `image:` template matching or `ocr:` text extraction over the screen.",
        validate_read,
        run_read,
    )?;
    strings(
        &mut definition.args_schema,
        &[
            "text",
            "contains",
            "resource_id",
            "content_desc",
            "class",
            "serial",
        ],
    );
    integers(&mut definition.args_schema, &["nth"]);
    apply_android_vision_schema(&mut definition.args_schema, false, false);
    definition.check_retry = allow_retry;
    Ok(definition)
}

/// Builds `android.wait`, which polls for a UI node or visual `image:` / `ocr:` target to appear or disappear, or sleeps `ms`.
fn wait_step() -> Result<StepDefinition, String> {
    let mut definition = step::<WaitArgs>(
        STEP_NAMES[9],
        "Waits until a UI node or local zero-token `image:` / `ocr:` target reaches `state` (`present` or `gone`), or sleeps for a fixed `ms` duration.",
        validate_wait,
        run_wait,
    )?;
    strings(
        &mut definition.args_schema,
        &[
            "text",
            "contains",
            "resource_id",
            "content_desc",
            "class",
            "serial",
        ],
    );
    integers(&mut definition.args_schema, &["nth", "ms"]);
    apply_android_vision_schema(&mut definition.args_schema, true, true);
    definition.check_retry = allow_retry;
    Ok(definition)
}

/// Builds `android.devices`, which lists connected Android devices via `adb devices -l`.
fn devices_step() -> Result<StepDefinition, String> {
    let mut definition = step::<DevicesArgs>(
        STEP_NAMES[10],
        "Lists Android devices reported by `adb devices -l` (with `serial`, `state`, `product`, `model`, `device` and `transport_id`), optionally filtered by `state`.",
        validate_devices,
        run_devices,
    )?;
    strings(&mut definition.args_schema, &["state"]);
    definition.check_retry = allow_retry;
    Ok(definition)
}

/// Builds `android.stop`, which force-stops an application package.
fn stop_step() -> Result<StepDefinition, String> {
    let mut definition = step::<StopArgs>(
        STEP_NAMES[11],
        "Force-stops `package` on the device with `am force-stop` and returns `package` and `stopped`.",
        validate_stop,
        run_stop,
    )?;
    strings(&mut definition.args_schema, &["serial"]);
    Ok(definition)
}

/// Builds `android.clear`, which clears an application's data only with explicit opt-in.
fn clear_step() -> Result<StepDefinition, String> {
    let mut definition = step::<ClearArgs>(
        STEP_NAMES[12],
        "Clears all stored data of `package` with `pm clear`; because clearing app data is destructive, `confirm: true` is required.",
        validate_clear,
        run_clear,
    )?;
    strings(&mut definition.args_schema, &["serial"]);
    Ok(definition)
}

/// Builds `android.forward`, which creates or removes `adb forward` / `adb reverse` tunnels.
fn forward_step() -> Result<StepDefinition, String> {
    let mut definition = step::<ForwardArgs>(
        STEP_NAMES[13],
        "Creates or removes an `adb forward` (or `adb reverse` when `reverse: true`) port mapping; active mappings created in a session are removed automatically when the case or session closes.",
        validate_forward,
        run_forward,
    )?;
    strings(&mut definition.args_schema, &["local", "remote", "serial"]);
    Ok(definition)
}

/// Builds `android.long_press`, which long-presses pixel coordinates or a located UI node.
fn long_press_step() -> Result<StepDefinition, String> {
    let mut definition = step::<LongPressArgs>(
        STEP_NAMES[14],
        "Long-presses at pixel coordinates (`x`, `y`) or on the node matching `text`, `contains`, `resource_id`, `content_desc` or `class` (with optional `nth`) for `duration_ms` milliseconds using `input swipe`.",
        validate_long_press,
        run_long_press,
    )?;
    strings(
        &mut definition.args_schema,
        &[
            "text",
            "contains",
            "resource_id",
            "content_desc",
            "class",
            "serial",
        ],
    );
    integers(&mut definition.args_schema, &["x", "y", "nth"]);
    if let Value::Object(entries) = &mut definition.args_schema {
        entries.insert("oneOf".to_string(), long_press_one_of());
    }
    Ok(definition)
}

/// Builds the JSON Schema `oneOf` branches for `android.long_press`:
/// either `(x, y)` coordinates or a UI node locator.
fn long_press_one_of() -> Value {
    let no_coords = json!({
        "anyOf": [
            { "required": ["x"] },
            { "required": ["y"] }
        ]
    });
    let branches = vec![
        json!({
            "required": ["x", "y"],
            "not": {
                "anyOf": [
                    { "required": ["text"] },
                    { "required": ["contains"] },
                    { "required": ["resource_id"] },
                    { "required": ["content_desc"] },
                    { "required": ["class"] },
                    { "required": ["nth"] }
                ]
            }
        }),
        json!({ "required": ["text"], "not": no_coords }),
        json!({ "required": ["contains"], "not": no_coords }),
        json!({ "required": ["resource_id"], "not": no_coords }),
        json!({ "required": ["content_desc"], "not": no_coords }),
        json!({
            "required": ["class"],
            "not": {
                "anyOf": [
                    { "required": ["x"] },
                    { "required": ["y"] },
                    { "required": ["text"] },
                    { "required": ["contains"] },
                    { "required": ["resource_id"] },
                    { "required": ["content_desc"] }
                ]
            }
        }),
    ];
    Value::Array(branches)
}

/// Builds the JSON Schema `oneOf` branches for Android node locators.
///
/// Primary locators (`text`, `contains`, `resource_id`, `content_desc`) are
/// mutually exclusive. `class` may be combined with any primary locator to
/// narrow it, or used on its own (for example `class: EditText, nth: 0`).
fn apply_android_vision_schema(schema: &mut Value, require_ocr_text: bool, include_ms: bool) {
    if let Value::Object(entries) = schema {
        entries.remove("$defs");
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("image".to_string(), vision::image_locator_schema());
        properties.insert(
            "ocr".to_string(),
            vision::ocr_locator_schema(require_ocr_text),
        );
    }
    let mut branches = Vec::new();
    let mut ui_excl = vec![
        json!({ "required": ["image"] }),
        json!({ "required": ["ocr"] }),
    ];
    if include_ms {
        ui_excl.push(json!({ "required": ["ms"] }));
    }
    for primary in ["text", "contains", "resource_id", "content_desc"] {
        branches.push(json!({
            "required": [primary],
            "not": { "anyOf": ui_excl.clone() }
        }));
    }
    let mut class_excl = vec![
        json!({ "required": ["text"] }),
        json!({ "required": ["contains"] }),
        json!({ "required": ["resource_id"] }),
        json!({ "required": ["content_desc"] }),
        json!({ "required": ["image"] }),
        json!({ "required": ["ocr"] }),
    ];
    if include_ms {
        class_excl.push(json!({ "required": ["ms"] }));
    }
    branches.push(json!({
        "required": ["class"],
        "not": { "anyOf": class_excl }
    }));

    let mut image_excl = vec![
        json!({ "required": ["text"] }),
        json!({ "required": ["contains"] }),
        json!({ "required": ["resource_id"] }),
        json!({ "required": ["content_desc"] }),
        json!({ "required": ["class"] }),
        json!({ "required": ["nth"] }),
        json!({ "required": ["ocr"] }),
    ];
    if include_ms {
        image_excl.push(json!({ "required": ["ms"] }));
    }
    branches.push(json!({
        "required": ["image"],
        "not": { "anyOf": image_excl }
    }));

    let mut ocr_excl = vec![
        json!({ "required": ["text"] }),
        json!({ "required": ["contains"] }),
        json!({ "required": ["resource_id"] }),
        json!({ "required": ["content_desc"] }),
        json!({ "required": ["class"] }),
        json!({ "required": ["nth"] }),
        json!({ "required": ["image"] }),
    ];
    if include_ms {
        ocr_excl.push(json!({ "required": ["ms"] }));
    }
    branches.push(json!({
        "required": ["ocr"],
        "not": { "anyOf": ocr_excl }
    }));

    if include_ms {
        branches.push(json!({
            "required": ["ms"],
            "not": {
                "anyOf": [
                    { "required": ["text"] },
                    { "required": ["contains"] },
                    { "required": ["resource_id"] },
                    { "required": ["content_desc"] },
                    { "required": ["class"] },
                    { "required": ["nth"] },
                    { "required": ["image"] },
                    { "required": ["ocr"] },
                    { "required": ["state"] }
                ]
            }
        }));
    }

    if let Value::Object(entries) = schema {
        entries.insert("oneOf".to_string(), Value::Array(branches));
    }
}

/// Builds one step from its argument type.
fn step<T: JsonSchema>(
    name: &'static str,
    description: &'static str,
    validate: fn(&Value) -> Result<(), String>,
    run: fn(&Value, &mut Sessions) -> Result<Value, StepError>,
) -> Result<StepDefinition, String> {
    let args_schema = serde_json::to_value(schema_for!(T))
        .map_err(|error| format!("could not build the schema of `{name}`: {error}"))?;
    Ok(StepDefinition {
        name,
        description,
        args_schema,
        validate,
        check_retry: disallow_retry,
        lint_warnings: no_lint_warnings,
        run,
    })
}

/// Makes optional string properties plain strings in the emitted schema.
///
/// `Option<String>` would otherwise also accept `null`; `validate` refuses it,
/// so the schema must refuse it too.
fn strings(schema: &mut Value, fields: &[&str]) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    for field in fields {
        if let Some(property) = properties.get_mut(*field).and_then(Value::as_object_mut) {
            property.insert("type".to_string(), json!("string"));
        }
    }
}

/// Makes optional integer properties plain integers in the emitted schema.
fn integers(schema: &mut Value, fields: &[&str]) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    for field in fields {
        if let Some(property) = properties.get_mut(*field).and_then(Value::as_object_mut) {
            property.insert("type".to_string(), json!("integer"));
        }
    }
}

/// The deadline of one adb command when the step names none.
fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// Arguments of `android.launch`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LaunchArgs {
    /// Package to launch, for example `com.android.settings`. Alone it starts
    /// the package's launcher activity; with `activity` it names the component.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    package: Option<String>,
    /// Activity to start: `.MainActivity`, `com.example.app.MainActivity`, or a
    /// full `com.example.app/.MainActivity` component.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    activity: Option<String>,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.tap`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TapArgs {
    /// Horizontal pixel, from the left edge of the screen.
    x: u32,
    /// Vertical pixel, from the top edge of the screen.
    y: u32,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Delivery method used by `android.input_text`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
enum InputTextMethod {
    /// Use native `adb shell input text` for single-line printable ASCII
    /// without `%`; otherwise use an installed ADBKeyboard IME (`ADB_INPUT_B64`)
    /// or Clipper clipboard paste (`clipper.set` + `KEYCODE_PASTE`).
    #[default]
    Auto,
    /// Force native `adb shell input text` (single-line printable ASCII without `%`).
    Input,
    /// Force open-source ADBKeyboard UTF-8 Base64 broadcast (`ADB_INPUT_B64`).
    AdbKeyboard,
    /// Force Clipper clipboard broadcast (`clipper.set`) followed by `KEYCODE_PASTE`.
    Clipboard,
}

impl InputTextMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Input => "input",
            Self::AdbKeyboard => "adb_keyboard",
            Self::Clipboard => "clipboard",
        }
    }
}

/// Arguments of `android.input_text`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InputTextArgs {
    /// Text to type into the field that currently has focus.
    #[schemars(extend("minLength" = 1))]
    text: String,
    /// Delivery method: `auto` (default), `input`, `adb_keyboard`, or `clipboard`.
    #[serde(default)]
    method: InputTextMethod,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

fn default_true() -> bool {
    true
}

fn default_long_press_duration_ms() -> u64 {
    DEFAULT_LONG_PRESS_DURATION_MS
}

/// Arguments of `android.screenshot`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScreenshotArgs {
    /// PNG file to write; a relative path resolves against the case file's directory.
    #[schemars(extend("minLength" = 1))]
    path: String,
    /// Mask `password="true"` UI nodes with solid `#000000` when an element tree
    /// is available. Defaults to `true`; pass `false` to skip the UI dump for
    /// raw captures on non-sensitive screens.
    #[serde(default = "default_true")]
    mask_passwords: bool,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.dump`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DumpArgs {
    /// Text that must name one node, for example `Search settings`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    text: Option<String>,
    /// Substring matched against a node's `text` or `content_desc`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    contains: Option<String>,
    /// Resource id that must name one node, for example
    /// `com.android.settings:id/search_bar`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    resource_id: Option<String>,
    /// Content description (`content-desc`) that must name one node.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    content_desc: Option<String>,
    /// Android widget class name (`android.widget.EditText`) or short suffix (`EditText`).
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    class: Option<String>,
    /// Optional 0-based match index when multiple nodes match the locator.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<usize>,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.tap_on`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TapOnArgs {
    /// Exact trimmed text of the node to tap.
    #[serde(default)]
    text: Option<String>,
    /// Substring matched against a node's `text` or `content_desc`.
    #[serde(default)]
    contains: Option<String>,
    /// Exact resource id of the node to tap.
    #[serde(default)]
    resource_id: Option<String>,
    /// Exact trimmed content description (`content-desc`) of the node to tap.
    #[serde(default)]
    content_desc: Option<String>,
    /// Android widget class name (`android.widget.Button`) or short suffix (`Button`).
    #[serde(default)]
    class: Option<String>,
    /// Optional 0-based match index when multiple nodes match the locator.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<usize>,
    /// Local zero-token PNG template anchor locator.
    #[serde(default)]
    image: Option<ImageLocator>,
    /// Local zero-token OCR text locator.
    #[serde(default)]
    ocr: Option<OcrLocator>,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

fn default_swipe_duration_ms() -> u64 {
    DEFAULT_SWIPE_DURATION_MS
}

/// Arguments of `android.swipe`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SwipeArgs {
    /// Starting horizontal pixel.
    from_x: u32,
    /// Starting vertical pixel.
    from_y: u32,
    /// Ending horizontal pixel.
    to_x: u32,
    /// Ending vertical pixel.
    to_y: u32,
    /// Swipe duration in milliseconds. Defaults to 300.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_SWIPE_DURATION_MS))]
    #[serde(default = "default_swipe_duration_ms")]
    duration_ms: u64,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.press`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PressArgs {
    /// Android key name (`back`, `home`, `enter`, `recent`, `delete`, ...),
    /// `KEYCODE_*` constant, or numeric keycode (`0`-`1000`).
    #[schemars(extend("minLength" = 1))]
    key: String,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.read`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    /// Exact trimmed text of the node to read.
    #[serde(default)]
    text: Option<String>,
    /// Substring matched against a node's `text` or `content_desc`.
    #[serde(default)]
    contains: Option<String>,
    /// Exact resource id of the node to read.
    #[serde(default)]
    resource_id: Option<String>,
    /// Exact trimmed content description (`content-desc`) of the node to read.
    #[serde(default)]
    content_desc: Option<String>,
    /// Android widget class name (`android.widget.TextView`) or short suffix (`TextView`).
    #[serde(default)]
    class: Option<String>,
    /// Optional 0-based match index when multiple nodes match the locator.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<usize>,
    /// Local zero-token PNG template anchor locator.
    #[serde(default)]
    image: Option<ImageLocator>,
    /// Local zero-token OCR text locator (omit `ocr.text` to extract all visible text).
    #[serde(default)]
    ocr: Option<OcrLocator>,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000, and
    /// the command is killed when the deadline passes.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Target state waited on by `android.wait`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum WaitState {
    /// Wait until a matching node appears in the UI hierarchy.
    #[default]
    Present,
    /// Wait until no matching node remains in the UI hierarchy.
    Gone,
}

impl WaitState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Gone => "gone",
        }
    }
}

fn default_wait_poll_ms() -> u64 {
    DEFAULT_WAIT_POLL_MS
}

/// Arguments of `android.wait`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    /// Exact trimmed text of the node to wait for.
    #[serde(default)]
    text: Option<String>,
    /// Substring matched against a node's `text` or `content_desc`.
    #[serde(default)]
    contains: Option<String>,
    /// Exact resource id of the node to wait for.
    #[serde(default)]
    resource_id: Option<String>,
    /// Exact trimmed content description (`content-desc`) of the node to wait for.
    #[serde(default)]
    content_desc: Option<String>,
    /// Android widget class name (`android.widget.Button`) or short suffix (`Button`).
    #[serde(default)]
    class: Option<String>,
    /// Optional 0-based match index when multiple nodes match the locator.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<usize>,
    /// Local zero-token PNG template anchor locator.
    #[serde(default)]
    image: Option<ImageLocator>,
    /// Local zero-token OCR text locator.
    #[serde(default)]
    ocr: Option<OcrLocator>,
    /// Whether to wait until the target is `present` (default) or `gone`.
    #[serde(default)]
    state: Option<WaitState>,
    /// Fixed sleep duration in milliseconds when no target locator is given.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_WAIT_SLEEP_MS))]
    #[serde(default)]
    ms: Option<u64>,
    /// Delay between UI dump polls, in milliseconds. Defaults to 500.
    #[schemars(extend("minimum" = MIN_WAIT_POLL_MS, "maximum" = MAX_WAIT_POLL_MS))]
    #[serde(default = "default_wait_poll_ms")]
    poll_ms: u64,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Total deadline for the wait, in milliseconds. Defaults to 30000.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Session-only arguments of `android.tap_on` targeting a snapshot `ref`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefTapOnArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Session-only arguments of `android.read` targeting a snapshot `ref`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefReadArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Session-only arguments of `android.wait` targeting a snapshot `ref`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefWaitArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    state: Option<WaitState>,
    #[serde(default = "default_wait_poll_ms")]
    poll_ms: u64,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.devices`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DevicesArgs {
    /// Optional device state filter (for example `device`, `offline` or `unauthorized`).
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    state: Option<String>,
    /// Deadline for `adb devices -l`, in milliseconds. Defaults to 30000.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.stop`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StopArgs {
    /// Package name to force-stop, for example `com.android.settings`.
    #[schemars(extend("minLength" = 1))]
    package: String,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.clear`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClearArgs {
    /// Package name whose stored data should be wiped with `pm clear`.
    #[schemars(extend("minLength" = 1))]
    package: String,
    /// Explicit opt-in required because `pm clear` destroys all application data.
    #[serde(default)]
    confirm: bool,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.forward`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ForwardArgs {
    /// Host-side socket spec (for example `tcp:8080`).
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    local: Option<String>,
    /// Device-side socket spec (for example `tcp:8080`).
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    remote: Option<String>,
    /// When `true`, uses `adb reverse` (device-to-host) instead of `adb forward` (host-to-device).
    #[serde(default)]
    reverse: bool,
    /// When `true`, removes an existing forward/reverse mapping instead of creating one.
    #[serde(default)]
    remove: bool,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `android.long_press`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LongPressArgs {
    /// Horizontal pixel, from the left edge of the screen.
    #[serde(default)]
    x: Option<u32>,
    /// Vertical pixel, from the top edge of the screen.
    #[serde(default)]
    y: Option<u32>,
    /// Exact trimmed text of the node to long-press.
    #[serde(default)]
    text: Option<String>,
    /// Substring matched against a node's `text` or `content_desc`.
    #[serde(default)]
    contains: Option<String>,
    /// Exact resource id of the node to long-press.
    #[serde(default)]
    resource_id: Option<String>,
    /// Exact trimmed content description (`content-desc`) of the node to long-press.
    #[serde(default)]
    content_desc: Option<String>,
    /// Android widget class name (`android.widget.TextView`) or short suffix (`TextView`).
    #[serde(default)]
    class: Option<String>,
    /// Optional 0-based match index when multiple nodes match the locator.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<usize>,
    /// Press-and-hold duration in milliseconds. Defaults to 800.
    #[schemars(extend("minimum" = MIN_LONG_PRESS_DURATION_MS, "maximum" = MAX_LONG_PRESS_DURATION_MS))]
    #[serde(default = "default_long_press_duration_ms")]
    duration_ms: u64,
    /// Device serial for this step; overrides `DA_ANDROID_SERIAL`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    serial: Option<String>,
    /// Deadline for one adb command, in milliseconds. Defaults to 30000.
    #[schemars(extend("minimum" = 1, "maximum" = MAX_TIMEOUT_MS))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Session-only arguments of `android.long_press` targeting a snapshot `ref`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefLongPressArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default = "default_long_press_duration_ms")]
    duration_ms: u64,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

fn has_ref_field(args: &Value) -> bool {
    args.as_object().is_some_and(|map| map.contains_key("ref"))
}

fn check_ref_id(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("invalid arguments: `ref` must not be blank".to_string());
    }
    Ok(())
}

fn validate_launch(args: &Value) -> Result<(), String> {
    check_launch(&parse_for_validate(args)?)
}

fn validate_tap(args: &Value) -> Result<(), String> {
    check_tap(&parse_for_validate(args)?)
}

fn validate_input_text(args: &Value) -> Result<(), String> {
    check_input_text(&parse_for_validate(args)?)
}

fn validate_screenshot(args: &Value) -> Result<(), String> {
    check_screenshot(&parse_for_validate(args)?)
}

fn validate_dump(args: &Value) -> Result<(), String> {
    check_dump(&parse_for_validate(args)?)
}

fn validate_tap_on(args: &Value) -> Result<(), String> {
    check_tap_on(&parse_for_validate(args)?)
}

fn validate_tap_on_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefTapOnArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_serial(parsed.serial.as_deref())?;
        return check_timeout(parsed.timeout_ms);
    }
    validate_tap_on(args)
}

fn validate_swipe(args: &Value) -> Result<(), String> {
    check_swipe(&parse_for_validate(args)?)
}

fn validate_press(args: &Value) -> Result<(), String> {
    check_press(&parse_for_validate(args)?)
}

fn validate_read(args: &Value) -> Result<(), String> {
    check_read(&parse_for_validate(args)?)
}

fn validate_read_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefReadArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_serial(parsed.serial.as_deref())?;
        return check_timeout(parsed.timeout_ms);
    }
    validate_read(args)
}

fn validate_wait(args: &Value) -> Result<(), String> {
    check_wait(&parse_for_validate(args)?)
}

fn validate_wait_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefWaitArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_serial(parsed.serial.as_deref())?;
        check_timeout(parsed.timeout_ms)?;
        if parsed.poll_ms < MIN_WAIT_POLL_MS || parsed.poll_ms > MAX_WAIT_POLL_MS {
            return Err(format!(
                "invalid arguments: `poll_ms` must be between {MIN_WAIT_POLL_MS} and {MAX_WAIT_POLL_MS} ms"
            ));
        }
        return Ok(());
    }
    validate_wait(args)
}

fn validate_devices(args: &Value) -> Result<(), String> {
    check_devices(&parse_for_validate(args)?)
}

fn validate_stop(args: &Value) -> Result<(), String> {
    check_stop(&parse_for_validate(args)?)
}

fn validate_clear(args: &Value) -> Result<(), String> {
    check_clear(&parse_for_validate(args)?)
}

fn validate_forward(args: &Value) -> Result<(), String> {
    check_forward(&parse_for_validate(args)?)
}

fn validate_long_press(args: &Value) -> Result<(), String> {
    check_long_press(&parse_for_validate(args)?)
}

fn validate_long_press_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefLongPressArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_long_press_duration(parsed.duration_ms)?;
        check_serial(parsed.serial.as_deref())?;
        return check_timeout(parsed.timeout_ms);
    }
    validate_long_press(args)
}

fn check_devices(args: &DevicesArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    text_argument(
        args.state.as_deref(),
        "state",
        "a device state such as `device`, `offline` or `unauthorized`",
    )?;
    Ok(())
}

fn check_package_name(raw: &str, step: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "invalid arguments: `{step}` needs a non-empty `package`"
        ));
    }
    if trimmed.starts_with('-') || trimmed.chars().any(char::is_whitespace) {
        return Err(format!(
            "invalid arguments: `package` `{trimmed}` must be a single Android package name without whitespace or a leading `-`"
        ));
    }
    Ok(trimmed.to_string())
}

fn check_stop(args: &StopArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    check_package_name(&args.package, "android.stop")?;
    Ok(())
}

fn check_clear(args: &ClearArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    check_package_name(&args.package, "android.clear")?;
    if !args.confirm {
        return Err(
            "invalid arguments: `android.clear` wipes all stored app data with `pm clear` and requires explicit `confirm: true`"
                .to_string(),
        );
    }
    Ok(())
}

fn check_socket_spec(raw: Option<&str>, field: &str) -> Result<Option<String>, String> {
    let Some(value) = text_argument(raw, field, "an adb socket spec such as `tcp:8080`")? else {
        return Ok(None);
    };
    if value.starts_with('-') || value.chars().any(char::is_whitespace) {
        return Err(format!(
            "invalid arguments: `{field}` `{value}` must be a valid adb socket spec (for example `tcp:8080`) without whitespace or a leading `-`"
        ));
    }
    Ok(Some(value.to_string()))
}

fn check_forward(args: &ForwardArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    let local = check_socket_spec(args.local.as_deref(), "local")?;
    let remote = check_socket_spec(args.remote.as_deref(), "remote")?;
    if args.remove {
        if args.reverse {
            if remote.is_none() {
                return Err(
                    "invalid arguments: removing a reverse mapping requires `remote` (for example `tcp:8080`)"
                        .to_string(),
                );
            }
        } else if local.is_none() {
            return Err(
                "invalid arguments: removing a forward mapping requires `local` (for example `tcp:8080`)"
                    .to_string(),
            );
        }
    } else if local.is_none() || remote.is_none() {
        return Err(
            "invalid arguments: creating a port mapping requires both `local` and `remote` (for example `tcp:8080`)"
                .to_string(),
        );
    }
    Ok(())
}

fn check_long_press_duration(duration_ms: u64) -> Result<(), String> {
    if !(MIN_LONG_PRESS_DURATION_MS..=MAX_LONG_PRESS_DURATION_MS).contains(&duration_ms) {
        return Err(format!(
            "invalid arguments: `duration_ms` must be between {MIN_LONG_PRESS_DURATION_MS} and {MAX_LONG_PRESS_DURATION_MS} ms"
        ));
    }
    Ok(())
}

fn check_long_press(args: &LongPressArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    check_long_press_duration(args.duration_ms)?;
    let has_x = args.x.is_some();
    let has_y = args.y.is_some();
    if has_x != has_y {
        return Err(
            "invalid arguments: `android.long_press` needs both `x` and `y` when targeting pixels"
                .to_string(),
        );
    }
    let locator = check_optional_locator(
        &LocatorInput {
            text: args.text.as_deref(),
            contains: args.contains.as_deref(),
            resource_id: args.resource_id.as_deref(),
            content_desc: args.content_desc.as_deref(),
            class: args.class.as_deref(),
            nth: args.nth,
        },
        "`android.long_press` resolves one node from the UI tree",
    )?;
    if has_x && (locator.is_some() || args.nth.is_some()) {
        return Err(
            "invalid arguments: pass either (`x`, `y`) coordinates or a UI locator (`text`, `contains`, `resource_id`, `content_desc`, `class`), not both"
                .to_string(),
        );
    }
    if !has_x && locator.is_none() {
        return Err(
            "invalid arguments: `android.long_press` needs either (`x`, `y`) pixels or a node locator (`text`, `contains`, `resource_id`, `content_desc`, or `class`)"
                .to_string(),
        );
    }
    Ok(())
}

/// Checks the arguments of `android.launch`.
///
/// `am start` takes a component, so a package alone and a full component are
/// the two forms that reach the device; everything else is refused before an
/// adb call is made.
fn check_launch(args: &LaunchArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    let package = text_argument(args.package.as_deref(), "package", "the package to launch")?;
    let activity = text_argument(
        args.activity.as_deref(),
        "activity",
        "the activity to start",
    )?;
    check_serial(args.serial.as_deref())?;
    let Some(activity) = activity else {
        if package.is_none() {
            return Err(
                "invalid arguments: `android.launch` needs `package` and/or `activity`".to_string(),
            );
        }
        return Ok(());
    };
    match activity.split_once('/') {
        Some((component_package, component_activity)) => {
            if component_package.trim().is_empty() || component_activity.trim().is_empty() {
                return Err(format!(
                    "invalid arguments: `activity` `{activity}` must name both the package and the activity, as `com.example.app/.MainActivity`"
                ));
            }
            if let Some(package) = package
                && package != component_package
            {
                return Err(format!(
                    "invalid arguments: `activity` `{activity}` names package `{component_package}`, which is not `package` `{package}`; pass the component alone, or make both name the same package"
                ));
            }
        }
        None => {
            if package.is_none() {
                return Err(format!(
                    "invalid arguments: `activity` `{activity}` is not a component; give `package` as well, or write `com.example.app/.MainActivity`"
                ));
            }
        }
    }
    Ok(())
}

/// Checks the arguments of `android.tap`.
///
/// The coordinates are typed as unsigned integers, so a negative or fractional
/// pixel is refused while the arguments are parsed; only the serial is left.
fn check_tap(args: &TapArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())
}

/// Checks the arguments of `android.input_text`.
///
/// Non-whitespace control characters (such as NUL or escape codes) are refused
/// for every method. Under `method: input`, newlines, tabs, `%` and non-ASCII
/// characters are also rejected at validation time because `adb shell input
/// text` sends ASCII key events and interprets `%s` as a space.
fn check_input_text(args: &InputTextArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    if args.text.is_empty() {
        return Err(
            "invalid arguments: `text` must not be empty; `android.input_text` types characters into the field that has focus"
                .to_string(),
        );
    }
    if let Some(character) = args
        .text
        .chars()
        .find(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(format!(
            "invalid arguments: `text` contains the unsupported control character `{}`",
            character.escape_default()
        ));
    }
    if args.method == InputTextMethod::Input {
        if let Some(character) = args.text.chars().find(|character| character.is_control()) {
            return Err(format!(
                "invalid arguments: `text` contains the control character `{}`; `input text` has no key for a newline, a tab or another control character; use `method: auto`, `adb_keyboard` or `clipboard`",
                character.escape_default()
            ));
        }
        if args.text.contains('%') {
            return Err(
                "invalid arguments: `text` contains `%`; `input text` reads `%s` as a space and has no escape for a literal percent sign; use `method: auto`, `adb_keyboard` or `clipboard`"
                    .to_string(),
            );
        }
        if let Some(character) = args.text.chars().find(|character| !character.is_ascii()) {
            return Err(format!(
                "invalid arguments: `text` contains non-ASCII character `{character}`; `input text` only supports printable ASCII; use `method: auto`, `adb_keyboard` or `clipboard`"
            ));
        }
    }
    Ok(())
}

fn check_screenshot(args: &ScreenshotArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    if args.path.trim().is_empty() {
        return Err("invalid arguments: `path` must name the PNG file to write".to_string());
    }
    Ok(())
}

/// Borrowed locator arguments shared across `android.dump`, `android.tap_on`,
/// `android.read`, and `android.wait`.
struct LocatorInput<'a> {
    text: Option<&'a str>,
    contains: Option<&'a str>,
    resource_id: Option<&'a str>,
    content_desc: Option<&'a str>,
    class: Option<&'a str>,
    nth: Option<usize>,
}

/// Checks optional target locators (`text`, `contains`, `resource_id`,
/// `content_desc`, `class`, and optional 0-based `nth`).
fn check_optional_locator(
    input: &LocatorInput<'_>,
    purpose: &str,
) -> Result<Option<Filter>, String> {
    let text = text_argument(input.text, "text", "the text to resolve")?;
    let contains = text_argument(input.contains, "contains", "the substring to resolve")?;
    let resource_id = text_argument(
        input.resource_id,
        "resource_id",
        "the resource id to resolve",
    )?;
    let content_desc = text_argument(
        input.content_desc,
        "content_desc",
        "the content description to resolve",
    )?;
    let class = text_argument(input.class, "class", "the Android widget class to resolve")?;
    let primary_count = usize::from(text.is_some())
        + usize::from(contains.is_some())
        + usize::from(resource_id.is_some())
        + usize::from(content_desc.is_some());
    if primary_count > 1 {
        return Err(format!(
            "invalid arguments: give at most one of `text`, `contains`, `resource_id` or `content_desc`, not both; {purpose}"
        ));
    }
    let filter = filter_of(LocatorInput {
        text,
        contains,
        resource_id,
        content_desc,
        class,
        nth: input.nth,
    });
    if filter.is_none() && input.nth.is_some() {
        return Err(
            "invalid arguments: `nth` requires a locator (`text`, `contains`, `resource_id`, `content_desc` or `class`)"
                .to_string(),
        );
    }
    Ok(filter)
}

/// Checks that at least one locator criterion is provided.
fn check_required_locator(
    step_name: &str,
    input: &LocatorInput<'_>,
    verb: &str,
) -> Result<Filter, String> {
    match check_optional_locator(input, &format!("a {verb} has one target"))? {
        Some(filter) => Ok(filter),
        None => Err(format!(
            "invalid arguments: `{step_name}` needs `text`, `contains`, `resource_id`, `content_desc` or `class` to name the node to {verb}"
        )),
    }
}

/// Checks the arguments of `android.dump`.
fn check_dump(args: &DumpArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    check_optional_locator(
        &LocatorInput {
            text: args.text.as_deref(),
            contains: args.contains.as_deref(),
            resource_id: args.resource_id.as_deref(),
            content_desc: args.content_desc.as_deref(),
            class: args.class.as_deref(),
            nth: args.nth,
        },
        "a dump resolves one target",
    )?;
    Ok(())
}

fn check_android_vision_combo(
    step_name: &str,
    input: &LocatorInput<'_>,
    image: &Option<ImageLocator>,
    ocr_loc: &Option<OcrLocator>,
    require_ocr_text: bool,
) -> Result<bool, String> {
    if image.is_none() && ocr_loc.is_none() {
        return Ok(false);
    }
    if image.is_some() && ocr_loc.is_some() {
        return Err(format!(
            "invalid arguments: choose only one of `image` or `ocr` in `{step_name}`"
        ));
    }
    let has_ui = input.text.is_some()
        || input.contains.is_some()
        || input.resource_id.is_some()
        || input.content_desc.is_some()
        || input.class.is_some()
        || input.nth.is_some();
    if has_ui {
        let kind = if image.is_some() { "image" } else { "ocr" };
        return Err(format!(
            "invalid arguments: `{kind}` cannot be combined with UI tree locator fields (`text`, `contains`, `resource_id`, `content_desc`, `class`, `nth`) in `{step_name}`"
        ));
    }
    if let Some(img) = image {
        vision::validate_image_locator(img)?;
    }
    if let Some(ocr) = ocr_loc {
        vision::validate_ocr_locator(ocr, require_ocr_text)?;
    }
    Ok(true)
}

/// Checks the arguments of `android.tap_on`.
fn check_tap_on(args: &TapOnArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    let loc = LocatorInput {
        text: args.text.as_deref(),
        contains: args.contains.as_deref(),
        resource_id: args.resource_id.as_deref(),
        content_desc: args.content_desc.as_deref(),
        class: args.class.as_deref(),
        nth: args.nth,
    };
    if check_android_vision_combo("android.tap_on", &loc, &args.image, &args.ocr, true)? {
        return Ok(());
    }
    check_required_locator("android.tap_on", &loc, "tap")?;
    Ok(())
}

/// Checks the arguments of `android.swipe`.
fn check_swipe(args: &SwipeArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    if args.duration_ms == 0 || args.duration_ms > MAX_SWIPE_DURATION_MS {
        return Err(format!(
            "invalid arguments: `duration_ms` must be between 1 and {MAX_SWIPE_DURATION_MS} ms"
        ));
    }
    Ok(())
}

/// Resolves a key name, `KEYCODE_*` constant, or integer keycode (`0`-`1000`)
/// into the canonical token passed to `input keyevent`.
fn resolve_keycode(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "invalid arguments: `key` must not be blank; pass an Android key name such as `back`, `home` or `enter`"
                .to_string(),
        );
    }
    let mapped = match trimmed.to_ascii_lowercase().as_str() {
        "back" => Some("KEYCODE_BACK"),
        "home" => Some("KEYCODE_HOME"),
        "enter" | "return" => Some("KEYCODE_ENTER"),
        "tab" => Some("KEYCODE_TAB"),
        "space" => Some("KEYCODE_SPACE"),
        "escape" | "esc" => Some("KEYCODE_ESCAPE"),
        "backspace" | "del" => Some("KEYCODE_DEL"),
        "delete" | "forward_del" => Some("KEYCODE_FORWARD_DEL"),
        "menu" => Some("KEYCODE_MENU"),
        "recent" | "recents" | "app_switch" => Some("KEYCODE_APP_SWITCH"),
        "search" => Some("KEYCODE_SEARCH"),
        "up" | "dpad_up" => Some("KEYCODE_DPAD_UP"),
        "down" | "dpad_down" => Some("KEYCODE_DPAD_DOWN"),
        "left" | "dpad_left" => Some("KEYCODE_DPAD_LEFT"),
        "right" | "dpad_right" => Some("KEYCODE_DPAD_RIGHT"),
        "center" | "dpad_center" => Some("KEYCODE_DPAD_CENTER"),
        "volume_up" => Some("KEYCODE_VOLUME_UP"),
        "volume_down" => Some("KEYCODE_VOLUME_DOWN"),
        "mute" | "volume_mute" => Some("KEYCODE_VOLUME_MUTE"),
        "power" => Some("KEYCODE_POWER"),
        "wakeup" => Some("KEYCODE_WAKEUP"),
        "sleep" => Some("KEYCODE_SLEEP"),
        _ => None,
    };
    if let Some(code) = mapped {
        return Ok(code.to_string());
    }
    let upper = trimmed.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix("KEYCODE_")
        && !rest.is_empty()
        && rest
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
    {
        return Ok(upper);
    }
    if let Ok(code) = trimmed.parse::<u16>()
        && code <= 1000
    {
        return Ok(code.to_string());
    }
    Err(format!(
        "invalid arguments: unknown Android key `{trimmed}`; pass a key name such as `back`, `home`, `enter`, `recent`, `delete`, a `KEYCODE_*` constant, or a numeric keycode (0-1000)"
    ))
}

/// Checks the arguments of `android.press`.
fn check_press(args: &PressArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    resolve_keycode(&args.key)?;
    Ok(())
}

/// Checks the arguments of `android.read`.
fn check_read(args: &ReadArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    let loc = LocatorInput {
        text: args.text.as_deref(),
        contains: args.contains.as_deref(),
        resource_id: args.resource_id.as_deref(),
        content_desc: args.content_desc.as_deref(),
        class: args.class.as_deref(),
        nth: args.nth,
    };
    if check_android_vision_combo("android.read", &loc, &args.image, &args.ocr, false)? {
        return Ok(());
    }
    check_required_locator("android.read", &loc, "read")?;
    Ok(())
}

/// Checks the arguments of `android.wait`.
fn check_wait(args: &WaitArgs) -> Result<(), String> {
    check_timeout(args.timeout_ms)?;
    check_serial(args.serial.as_deref())?;
    if args.poll_ms < MIN_WAIT_POLL_MS || args.poll_ms > MAX_WAIT_POLL_MS {
        return Err(format!(
            "invalid arguments: `poll_ms` must be between {MIN_WAIT_POLL_MS} and {MAX_WAIT_POLL_MS} ms"
        ));
    }
    let loc = LocatorInput {
        text: args.text.as_deref(),
        contains: args.contains.as_deref(),
        resource_id: args.resource_id.as_deref(),
        content_desc: args.content_desc.as_deref(),
        class: args.class.as_deref(),
        nth: args.nth,
    };
    let has_vision =
        check_android_vision_combo("android.wait", &loc, &args.image, &args.ocr, true)?;
    if has_vision {
        if args.ms.is_some() {
            return Err(
                "invalid arguments: `android.wait` accepts `image`/`ocr` or `ms`, not both"
                    .to_string(),
            );
        }
        return Ok(());
    }
    let locator = check_optional_locator(&loc, "a wait resolves one target")?;
    match (locator, args.ms) {
        (Some(_), Some(_)) => Err(
            "invalid arguments: `android.wait` accepts a locator (`text`, `contains`, `resource_id`, `content_desc`, `class`, `image` or `ocr`) or `ms`, not both"
                .to_string(),
        ),
        (None, None) => Err(
            "invalid arguments: `android.wait` needs a locator (`text`, `contains`, `resource_id`, `content_desc`, `class`, `image` or `ocr`) or `ms`"
                .to_string(),
        ),
        (None, Some(ms)) => {
            if ms == 0 || ms > MAX_WAIT_SLEEP_MS {
                return Err(format!(
                    "invalid arguments: `ms` must be between 1 and {MAX_WAIT_SLEEP_MS} ms"
                ));
            }
            if args.state.is_some() {
                return Err(
                    "invalid arguments: `state` applies only when waiting for a locator, not with fixed `ms`"
                        .to_string(),
                );
            }
            Ok(())
        }
        (Some(_), None) => Ok(()),
    }
}

/// One text argument, trimmed, or `None` when it is absent.
///
/// A value that is present but blank is refused: a blank package or a blank
/// selector would otherwise reach the device as an empty argument.
fn text_argument<'a>(
    value: Option<&'a str>,
    field: &str,
    expectation: &str,
) -> Result<Option<&'a str>, String> {
    match value {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Err(format!(
            "invalid arguments: `{field}` must not be blank; give {expectation}"
        )),
        Some(text) => Ok(Some(text.trim())),
    }
}

fn check_serial(serial: Option<&str>) -> Result<(), String> {
    text_argument(
        serial,
        "serial",
        "the device serial, or omit it to use `DA_ANDROID_SERIAL`",
    )
    .map(|_| ())
}

/// Checks the deadline every step accepts.
///
/// The bounds equal the bounds of the emitted schema, so a value the schema
/// accepts is never refused later for this argument. Zero would kill every
/// command before it ran, and a value above [`MAX_TIMEOUT_MS`] is a typo rather
/// than a slow device: the deadline exists to fail when the device hangs, and
/// one that outlives the run cannot do that.
fn check_timeout(timeout_ms: u64) -> Result<(), String> {
    if timeout_ms == 0 {
        return Err(
            "invalid arguments: `timeout_ms` must be at least 1; it is the deadline of one adb command, in milliseconds"
                .to_string(),
        );
    }
    if timeout_ms > MAX_TIMEOUT_MS {
        return Err(format!(
            "invalid arguments: `timeout_ms` must be at most {MAX_TIMEOUT_MS} ms (ten minutes); a longer deadline cannot rescue a hung device, and `uiautomator dump` costs about two seconds"
        ));
    }
    Ok(())
}

/// Parses a step's arguments.
fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, StepError> {
    if let Some(message) = boolean_key_hint(args) {
        return Err(StepError::InvalidArguments(message));
    }
    reject_null_fields(args).map_err(StepError::InvalidArguments)?;
    serde_json::from_value(args.clone())
        .map_err(|error| StepError::InvalidArguments(format!("invalid arguments: {error}")))
}

/// Parses a step's arguments for `validate`.
fn parse_for_validate<T: DeserializeOwned>(args: &Value) -> Result<T, String> {
    if let Some(message) = boolean_key_hint(args) {
        return Err(message);
    }
    reject_null_fields(args)?;
    serde_json::from_value(args.clone()).map_err(|error| format!("invalid arguments: {error}"))
}

/// Explains the one YAML trap this step's arguments can hit.
///
/// The case format reads YAML 1.1 scalars, where an unquoted `y`, `n`, `on` or
/// `off` is a boolean. `android.tap` names its vertical pixel `y`, so a case
/// that writes it without quotes reaches the step as the key `true`, and serde
/// alone would report an unknown field called `true`.
fn boolean_key_hint(value: &Value) -> Option<String> {
    let key = value
        .as_object()?
        .keys()
        .find(|key| matches!(key.as_str(), "true" | "false"))?;
    Some(format!(
        "invalid arguments: a key was read as the boolean `{key}`; the case format reads an unquoted `y`, `n`, `on` or `off` key as a boolean, so quote it, for example `\"y\": 640`"
    ))
}

/// Rejects explicit `null` values in step arguments.
///
/// `serde` maps `null` into `Option::None` while the emitted schema refuses it,
/// so the two would disagree about `serial:` written with no value.
fn reject_null_fields(value: &Value) -> Result<(), String> {
    match value {
        Value::Object(entries) => {
            for (key, field) in entries {
                if field.is_null() {
                    return Err(format!("invalid arguments: `{key}` must not be null"));
                }
                reject_null_fields(field)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                if item.is_null() {
                    return Err("invalid arguments: array elements must not be null".to_string());
                }
                reject_null_fields(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn run_launch(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: LaunchArgs = parse(args)?;
    check_launch(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[0], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[0], sessions, |_sessions| {
        let package = args.package.as_deref().map(str::trim);
        let activity = args.activity.as_deref().map(str::trim);
        match (package, activity) {
            (Some(package), Some(activity)) => {
                let component = if activity.contains('/') {
                    activity.to_string()
                } else {
                    format!("{package}/{activity}")
                };
                start_component(&adb, &component, Some(package))
            }
            (Some(package), None) => launch_package(&adb, package),
            (None, Some(activity)) => start_component(&adb, activity, None),
            (None, None) => Err(StepError::InvalidArguments(
                "invalid arguments: `android.launch` needs `package` and/or `activity`".to_string(),
            )),
        }
    })
}

/// Starts one component with `am start`.
///
/// `-W` makes `am` wait until the launch finishes, so the step after this one
/// sees the screen the launch produced instead of the one it replaced.
fn start_component(adb: &Adb, component: &str, package: Option<&str>) -> Result<Value, StepError> {
    let action = format!("start `{component}`");
    let output = adb.shell_combined(&["am", "start", "-W", "-n", component], &action)?;
    check_device_refusal(&output, &action)?;
    Ok(json!({
        "package": package.or_else(|| component.split_once('/').map(|(package, _)| package)),
        "component": component,
    }))
}

/// Trims a device message for an error: first non-empty line, bounded length.
fn excerpt(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(200).collect())
        .unwrap_or_default()
}

/// Starts a package's launcher activity.
///
/// `am start` needs a component, so a package without an `activity` is resolved
/// on the device with `cmd package resolve-activity` and then started with
/// `am start -W -n`. Resolution is used instead of `monkey` because `monkey` is
/// absent from container Android images, where it fails with an unhelpful
/// argument dump. A case that needs a different entry point passes `activity`
/// and reaches `am start` directly.
fn launch_package(adb: &Adb, package: &str) -> Result<Value, StepError> {
    let action = format!("launch package `{package}`");
    let resolved = adb.shell(
        &[
            "cmd",
            "package",
            "resolve-activity",
            "--brief",
            "-c",
            "android.intent.category.LAUNCHER",
            package,
        ],
        &format!("resolve the launcher activity of `{package}`"),
    )?;
    let component = resolved
        .lines()
        .map(str::trim)
        .rev()
        .find(|line| line.contains('/'))
        .unwrap_or_default()
        .to_string();
    if component.is_empty() {
        let detail = excerpt(&resolved);
        return Err(StepError::Execution(format!(
            "could not {action}: the device resolved no launcher activity for it; check the package name, or pass `activity` to name the activity to start{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(" (the device said: {detail})")
            }
        )));
    }
    let output = adb.shell_combined(&["am", "start", "-W", "-n", &component], &action)?;
    if let Some(line) = output
        .lines()
        .map(str::trim)
        .find(|line| line.contains("Error") || line.contains("does not exist"))
    {
        return Err(StepError::Execution(format!(
            "could not {action}: the device refused to start `{component}` (it said: {line})"
        )));
    }
    Ok(json!({ "package": package, "component": component }))
}

/// Fails when the device printed an error while the command still exited 0.
///
/// `am start` reports a component that does not exist on standard output and
/// exits successfully, so the exit code alone would make a launch that started
/// nothing look like a pass.
fn check_device_refusal(output: &str, action: &str) -> Result<(), StepError> {
    let refusal = output.lines().map(str::trim).find(|line| {
        line.starts_with("Error:") || line.starts_with("Error type") || line.contains("Exception")
    });
    match refusal {
        Some(line) => Err(StepError::Execution(format!(
            "could not {action}: the device said: {line}"
        ))),
        None => Ok(()),
    }
}

fn run_tap(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: TapArgs = parse(args)?;
    check_tap(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[1], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[1], sessions, |sessions| {
        let x = args.x.to_string();
        let y = args.y.to_string();
        adb.shell(
            &["input", "tap", &x, &y],
            &format!("tap ({}, {})", args.x, args.y),
        )?;
        let mut bounds = json!({
            "x": args.x,
            "y": args.y,
            "width": 0,
            "height": 0,
            "point": { "x": args.x, "y": args.y },
        });
        attach_viewport(&mut bounds, cached_viewport(sessions));
        sessions.record_target_bounds(bounds);
        Ok(json!({ "x": args.x, "y": args.y }))
    })
}

fn run_input_text(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: InputTextArgs = parse(args)?;
    check_input_text(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[2], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[2], sessions, |sessions| {
        let resolved = match args.method {
            InputTextMethod::Input => {
                send_via_native_input(&adb, &args.text)?;
                InputTextMethod::Input
            }
            InputTextMethod::AdbKeyboard => {
                if ensure_adb_keyboard_active(&adb, sessions)?.is_none() {
                    return Err(StepError::Execution(
                        "no ADBKeyboard input method is installed on the device: install open-source ADBKeyboard (`adb install ADBKeyboard.apk`) and run `adb shell ime enable com.android.adbkeyboard/.AdbIME` (da never silently installs APKs), or pass `method: clipboard` if Clipper is installed"
                            .to_string(),
                    ));
                }
                broadcast_adb_keyboard(&adb, &args.text)?;
                InputTextMethod::AdbKeyboard
            }
            InputTextMethod::Clipboard => {
                if !try_send_via_clipboard(&adb, &args.text)? {
                    return Err(StepError::Execution(
                        "Android clipboard broadcast (`clipper.set`) had no receiver: install and start Clipper (`ca.zgrs.clipper`) on the device (da never silently installs APKs), or install ADBKeyboard and pass `method: adb_keyboard`"
                            .to_string(),
                    ));
                }
                InputTextMethod::Clipboard
            }
            InputTextMethod::Auto => {
                if !needs_unicode_transport(&args.text) {
                    send_via_native_input(&adb, &args.text)?;
                    InputTextMethod::Input
                } else if ensure_adb_keyboard_active(&adb, sessions)?.is_some() {
                    broadcast_adb_keyboard(&adb, &args.text)?;
                    InputTextMethod::AdbKeyboard
                } else if try_send_via_clipboard(&adb, &args.text)? {
                    InputTextMethod::Clipboard
                } else {
                    return Err(StepError::Execution(
                        "could not type non-ASCII, `%`, or multiline text: native `adb shell input text` only supports single-line printable ASCII without `%`, and neither ADBKeyboard nor Clipper is installed on the device (da never silently installs APKs); install open-source ADBKeyboard (`adb install ADBKeyboard.apk && adb shell ime enable com.android.adbkeyboard/.AdbIME`) or Clipper (`ca.zgrs.clipper`) and retry"
                            .to_string(),
                    ));
                }
            }
        };
        Ok(json!({
            "characters": args.text.chars().count(),
            "method": resolved.as_str(),
        }))
    })
}

/// Returns true when `text` cannot be sent losslessly through native
/// `adb shell input text` (non-ASCII Unicode, `%`, newlines, or tabs).
fn needs_unicode_transport(text: &str) -> bool {
    text.chars()
        .any(|character| !character.is_ascii() || character.is_control() || character == '%')
}

fn send_via_native_input(adb: &Adb, text: &str) -> Result<(), StepError> {
    adb.shell(
        &["input", "text", &escape_input_text(text)],
        "type the text into the field that has focus",
    )
    .map(|_| ())
    .map_err(|err| scrub_input_error(err, text, None))
}

fn is_adb_keyboard_ime(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    !lower.is_empty() && lower != "null" && lower.contains("adbkeyboard")
}

fn find_adb_keyboard_in_list(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|line| is_adb_keyboard_ime(line))
        .map(str::to_string)
}

fn broadcast_error_line(output: &str) -> Option<&str> {
    output
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("Error:") || line.contains("Exception"))
}

/// Returns true when `am broadcast -a clipper.set` reports that a receiver
/// accepted the copy (Clipper sets `RESULT_OK = -1` and `data=`). A bare
/// `result=0` with no data means no Clipper receiver handled the broadcast.
fn clipper_broadcast_accepted(output: &str) -> bool {
    if broadcast_error_line(output).is_some() {
        return false;
    }
    output.contains("result=-1") || output.contains("data=")
}

fn scrub_input_error(error: StepError, raw_text: &str, encoded_b64: Option<&str>) -> StepError {
    let scrub = |mut msg: String| -> String {
        if !raw_text.is_empty() {
            msg = msg.replace(raw_text, "<redacted>");
        }
        let escaped = escape_input_text(raw_text);
        if !escaped.is_empty() {
            msg = msg.replace(&escaped, "<redacted>");
        }
        let quoted = shell_quote(raw_text);
        if !quoted.is_empty() {
            msg = msg.replace(&quoted, "<redacted>");
        }
        if let Some(b64) = encoded_b64
            && !b64.is_empty()
        {
            msg = msg.replace(b64, "<redacted>");
        }
        msg
    };
    match error {
        StepError::InvalidArguments(m) => StepError::InvalidArguments(scrub(m)),
        StepError::Environment(m) => StepError::Environment(scrub(m)),
        StepError::Timeout(m) => StepError::Timeout(scrub(m)),
        StepError::Execution(m) => StepError::Execution(scrub(m)),
    }
}

fn read_default_ime(adb: &Adb) -> Result<Option<String>, StepError> {
    let out = adb.shell_combined(
        &["settings", "get", "secure", "default_input_method"],
        "read the active Android input method",
    )?;
    if let Some(line) = broadcast_error_line(&out) {
        return Err(StepError::Execution(format!(
            "could not read the active Android input method: {line}"
        )));
    }
    let active = out
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .filter(|line| !line.eq_ignore_ascii_case("null"))
        .map(str::to_string);
    Ok(active)
}

fn record_previous_ime(sessions: &mut Sessions, ime: &str) {
    let trimmed = ime.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") || is_adb_keyboard_ime(trimmed) {
        return;
    }
    if let Ok(Some(session)) = sessions.get::<AndroidSession>(SESSION_KIND)
        && session.previous_ime.is_none()
    {
        session.previous_ime = Some(trimmed.to_string());
    }
}

fn ensure_adb_keyboard_active(
    adb: &Adb,
    sessions: &mut Sessions,
) -> Result<Option<String>, StepError> {
    let active = read_default_ime(adb)?;
    if let Some(ref current) = active
        && is_adb_keyboard_ime(current)
    {
        return Ok(Some(current.clone()));
    }
    let list_out = adb.shell_combined(
        &["ime", "list", "-a", "-s"],
        "list installed Android input methods",
    )?;
    if let Some(line) = broadcast_error_line(&list_out) {
        return Err(StepError::Execution(format!(
            "could not list installed Android input methods: {line}"
        )));
    }
    let Some(adb_ime) = find_adb_keyboard_in_list(&list_out) else {
        return Ok(None);
    };
    if let Some(prev) = active.as_deref() {
        record_previous_ime(sessions, prev);
    }
    let quoted_ime = shell_quote(&adb_ime);
    let enable_out = adb.shell_combined(
        &["ime", "enable", &quoted_ime],
        "enable ADBKeyboard input method",
    )?;
    if let Some(line) = broadcast_error_line(&enable_out) {
        return Err(StepError::Execution(format!(
            "could not enable ADBKeyboard input method `{adb_ime}`: {line}"
        )));
    }
    let set_out = adb.shell_combined(
        &["ime", "set", &quoted_ime],
        "activate ADBKeyboard input method",
    )?;
    if let Some(line) = broadcast_error_line(&set_out) {
        return Err(StepError::Execution(format!(
            "could not activate ADBKeyboard input method `{adb_ime}`: {line}"
        )));
    }
    thread::sleep(IME_SWITCH_SETTLE);
    Ok(Some(adb_ime))
}

fn broadcast_adb_keyboard(adb: &Adb, text: &str) -> Result<(), StepError> {
    let encoded = base64_encode(text.as_bytes());
    let out = adb
        .shell_combined(
            &[
                "am",
                "broadcast",
                "-a",
                "ADB_INPUT_B64",
                "--es",
                "msg",
                &encoded,
            ],
            "send Unicode text via ADBKeyboard",
        )
        .map_err(|err| scrub_input_error(err, text, Some(&encoded)))?;
    if let Some(line) = broadcast_error_line(&out) {
        return Err(scrub_input_error(
            StepError::Execution(format!(
                "could not send text via ADBKeyboard (`ADB_INPUT_B64`): {line}"
            )),
            text,
            Some(&encoded),
        ));
    }
    Ok(())
}

fn try_send_via_clipboard(adb: &Adb, text: &str) -> Result<bool, StepError> {
    let quoted = shell_quote(text);
    let out = adb
        .shell_combined(
            &[
                "am",
                "broadcast",
                "-a",
                "clipper.set",
                "--es",
                "text",
                &quoted,
            ],
            "copy text to Android clipboard via Clipper",
        )
        .map_err(|err| scrub_input_error(err, text, None))?;
    if let Some(line) = broadcast_error_line(&out) {
        return Err(scrub_input_error(
            StepError::Execution(format!(
                "could not copy text via Clipper (`clipper.set`): {line}"
            )),
            text,
            None,
        ));
    }
    if !clipper_broadcast_accepted(&out) {
        return Ok(false);
    }
    let paste_out = adb.shell_combined(
        &["input", "keyevent", KEYCODE_PASTE],
        "paste clipboard text into the focused field",
    )?;
    if let Some(line) = broadcast_error_line(&paste_out) {
        return Err(StepError::Execution(format!(
            "could not paste clipboard text with KEYCODE_PASTE ({KEYCODE_PASTE}): {line}"
        )));
    }
    Ok(true)
}

/// Prepares text for `input text`.
///
/// Two layers read the value: adb joins its arguments into one command line for
/// the device's shell, and `input text` reads `%s` as a space. The text is
/// therefore quoted for the shell and every space becomes `%s`.
fn escape_input_text(text: &str) -> String {
    shell_quote(&text.replace(' ', "%s"))
}

/// Quotes one argument for the device's `sh`.
fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

fn run_screenshot(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: ScreenshotArgs = parse(args)?;
    check_screenshot(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[3], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[3], sessions, |sessions| {
        let raw_png = adb.exec_out(&["screencap", "-p"], "capture the screen")?;
        if !raw_png.starts_with(PNG_SIGNATURE) {
            return Err(StepError::Execution(format!(
                "could not capture the screen: the device returned {} bytes that are not a PNG file; check that the screen is on",
                raw_png.len()
            )));
        }
        let (png, masked_regions, masked_from_tree) = if args.mask_passwords {
            let tree_nodes = match read_hierarchy_settled_with(&adb) {
                Ok(nodes) => {
                    if let Some(dims) = dump::viewport_bounds(&nodes) {
                        cache_viewport(sessions, &adb, dims);
                    }
                    cache_nodes(sessions, &adb, nodes.clone());
                    Some(nodes)
                }
                Err(_) => cached_nodes(sessions),
            };
            if let Some(nodes) = tree_nodes {
                let (masked, count) =
                    mask::mask_password_rects(&raw_png, &nodes).map_err(StepError::Execution)?;
                (masked, count, true)
            } else {
                (raw_png, 0, false)
            }
        } else {
            (raw_png, 0, false)
        };
        let path = resolve_path(args.path.trim(), sessions);
        write_bytes(&path, &png)?;
        if let Some(dims) = png_dimensions(&png) {
            cache_viewport(sessions, &adb, dims);
        }
        Ok(json!({
            "path": paths::display(&path),
            "bytes": png.len(),
            "masked_regions": masked_regions,
            "masked_from_tree": masked_from_tree,
        }))
    })
}

fn run_dump(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: DumpArgs = parse(args)?;
    check_dump(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[4], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[4], sessions, |sessions| {
        let nodes = read_hierarchy(&adb)?;
        if let Some(dims) = dump::viewport_bounds(&nodes) {
            cache_viewport(sessions, &adb, dims);
        }
        cache_nodes(sessions, &adb, nodes.clone());
        let mut result = json!({
            "count": nodes.len(),
            "nodes": nodes_value(&nodes),
        });
        if let Some(filter) = filter_of(LocatorInput {
            text: args.text.as_deref(),
            contains: args.contains.as_deref(),
            resource_id: args.resource_id.as_deref(),
            content_desc: args.content_desc.as_deref(),
            class: args.class.as_deref(),
            nth: args.nth,
        }) {
            result["target"] = node_value(resolve_one(&nodes, &filter)?);
        }
        Ok(result)
    })
}

fn resolve_session_ref(
    sessions: &mut Sessions,
    ref_id: &str,
) -> Result<SnapshotRefEntry, StepError> {
    let needle = ref_id.trim();
    let found = sessions
        .get::<AndroidSession>(SESSION_KIND)
        .map_err(StepError::Execution)?
        .and_then(|session| session.lookup_ref(needle).cloned());
    found.ok_or_else(|| {
        StepError::Execution(format!(
            "unknown Android snapshot ref `{needle}`; run `da session snapshot` first to refresh element refs"
        ))
    })
}

fn record_ref_metadata(sessions: &mut Sessions, adb: &Adb, entry: &SnapshotRefEntry) {
    if let Ok(session) = sessions
        .get_or_create::<AndroidSession>(SESSION_KIND, || Ok(AndroidSession::new(adb.clone())))
    {
        session.last_step_metadata = Some(json!({
            "used_ref": entry.ref_id,
            "synthesized_locator": entry.locator,
            "fragile": entry.fragile,
        }));
    }
}

fn filter_from_locator(locator: &Value) -> Result<Filter, StepError> {
    let obj = locator.as_object().ok_or_else(|| {
        StepError::Execution("synthesized Android locator is not a JSON object".to_string())
    })?;
    let input = LocatorInput {
        text: obj.get("text").and_then(Value::as_str),
        contains: obj.get("contains").and_then(Value::as_str),
        resource_id: obj.get("resource_id").and_then(Value::as_str),
        content_desc: obj.get("content_desc").and_then(Value::as_str),
        class: obj.get("class").and_then(Value::as_str),
        nth: obj
            .get("nth")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
    };
    filter_of(input).ok_or_else(|| {
        StepError::Execution(format!(
            "synthesized Android locator `{locator}` has no matching criterion"
        ))
    })
}

fn run_tap_on(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        let parsed: RefTapOnArgs = parse(args)?;
        check_ref_id(&parsed.ref_id).map_err(StepError::InvalidArguments)?;
        check_serial(parsed.serial.as_deref()).map_err(StepError::InvalidArguments)?;
        check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
        let adb = Adb::from_arguments(STEP_NAMES[5], parsed.serial.as_deref(), parsed.timeout_ms);
        return with_evidence(&adb, STEP_NAMES[5], sessions, |sessions| {
            let entry = resolve_session_ref(sessions, &parsed.ref_id)?;
            let viewport = cached_viewport(sessions);
            let (x, y) = entry.bounds.center();
            adb.shell(
                &["input", "tap", &x.to_string(), &y.to_string()],
                &format!("tap Android ref `{}`", entry.ref_id),
            )?;
            let mut tb = json!({
                "x": entry.bounds.left,
                "y": entry.bounds.top,
                "width": entry.bounds.width(),
                "height": entry.bounds.height(),
                "point": { "x": x, "y": y },
            });
            attach_viewport(&mut tb, viewport);
            sessions.record_target_bounds(tb);
            record_ref_metadata(sessions, &adb, &entry);
            Ok(json!({
                "ref": entry.ref_id,
                "locator": entry.locator,
                "center": { "x": x, "y": y },
            }))
        });
    }
    let args: TapOnArgs = parse(args)?;
    check_tap_on(&args).map_err(StepError::InvalidArguments)?;
    if args.image.is_some() || args.ocr.is_some() {
        let adb = Adb::from_arguments(STEP_NAMES[5], args.serial.as_deref(), args.timeout_ms);
        return run_tap_on_visual(&adb, &args, sessions);
    }
    let Some(filter) = filter_of(LocatorInput {
        text: args.text.as_deref(),
        contains: args.contains.as_deref(),
        resource_id: args.resource_id.as_deref(),
        content_desc: args.content_desc.as_deref(),
        class: args.class.as_deref(),
        nth: args.nth,
    }) else {
        return Err(StepError::InvalidArguments(
            "invalid arguments: `android.tap_on` needs `text`, `contains`, `resource_id`, `content_desc` or `class` to name the node to tap"
                .to_string(),
        ));
    };
    let adb = Adb::from_arguments(STEP_NAMES[5], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[5], sessions, |sessions| {
        let nodes = read_hierarchy(&adb)?;
        let viewport = dump::viewport_bounds(&nodes).or_else(|| cached_viewport(sessions));
        if let Some(dims) = viewport {
            cache_viewport(sessions, &adb, dims);
        }
        cache_nodes(sessions, &adb, nodes.clone());
        let target = resolve_one(&nodes, &filter)?;
        let Some(bounds) = target.bounds else {
            return Err(StepError::Execution(format!(
                "the node {} has no bounds in the dump, so there is no point to tap; run `android.dump` to see the tree",
                filter.describe()
            )));
        };
        let (x, y) = bounds.center();
        adb.shell(
            &["input", "tap", &x.to_string(), &y.to_string()],
            &format!("tap the node {}", filter.describe()),
        )?;
        let mut tb = json!({
            "x": bounds.left,
            "y": bounds.top,
            "width": bounds.right.saturating_sub(bounds.left).max(0),
            "height": bounds.bottom.saturating_sub(bounds.top).max(0),
            "point": { "x": x, "y": y },
        });
        attach_viewport(&mut tb, viewport);
        sessions.record_target_bounds(tb);
        Ok(json!({
            "target": node_value(target),
            "center": { "x": x, "y": y },
        }))
    })
}

fn run_swipe(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: SwipeArgs = parse(args)?;
    check_swipe(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[6], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[6], sessions, |sessions| {
        let fx = args.from_x.to_string();
        let fy = args.from_y.to_string();
        let tx = args.to_x.to_string();
        let ty = args.to_y.to_string();
        let dur = args.duration_ms.to_string();
        adb.shell(
            &["input", "swipe", &fx, &fy, &tx, &ty, &dur],
            &format!(
                "swipe ({}, {}) -> ({}, {})",
                args.from_x, args.from_y, args.to_x, args.to_y
            ),
        )?;
        let mut tb = json!({
            "x": args.from_x.min(args.to_x),
            "y": args.from_y.min(args.to_y),
            "width": args.from_x.abs_diff(args.to_x),
            "height": args.from_y.abs_diff(args.to_y),
            "from": { "x": args.from_x, "y": args.from_y },
            "to": { "x": args.to_x, "y": args.to_y },
        });
        attach_viewport(&mut tb, cached_viewport(sessions));
        sessions.record_target_bounds(tb);
        Ok(json!({
            "from": { "x": args.from_x, "y": args.from_y },
            "to": { "x": args.to_x, "y": args.to_y },
            "duration_ms": args.duration_ms,
        }))
    })
}

fn run_press(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: PressArgs = parse(args)?;
    check_press(&args).map_err(StepError::InvalidArguments)?;
    let keycode = resolve_keycode(&args.key).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[7], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[7], sessions, |_sessions| {
        adb.shell(
            &["input", "keyevent", &keycode],
            &format!("press key `{}`", args.key.trim()),
        )?;
        Ok(json!({
            "key": args.key.trim(),
            "keycode": keycode,
        }))
    })
}

fn run_read(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let (filter, adb, ref_entry) = if has_ref_field(args) {
        let parsed: RefReadArgs = parse(args)?;
        check_ref_id(&parsed.ref_id).map_err(StepError::InvalidArguments)?;
        check_serial(parsed.serial.as_deref()).map_err(StepError::InvalidArguments)?;
        check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
        let entry = resolve_session_ref(sessions, &parsed.ref_id)?;
        let filter = filter_from_locator(&entry.locator)?;
        let adb = Adb::from_arguments(STEP_NAMES[8], parsed.serial.as_deref(), parsed.timeout_ms);
        (filter, adb, Some(entry))
    } else {
        let args: ReadArgs = parse(args)?;
        check_read(&args).map_err(StepError::InvalidArguments)?;
        if args.image.is_some() || args.ocr.is_some() {
            let adb = Adb::from_arguments(STEP_NAMES[8], args.serial.as_deref(), args.timeout_ms);
            return run_read_visual(&adb, &args, sessions);
        }
        let Some(filter) = filter_of(LocatorInput {
            text: args.text.as_deref(),
            contains: args.contains.as_deref(),
            resource_id: args.resource_id.as_deref(),
            content_desc: args.content_desc.as_deref(),
            class: args.class.as_deref(),
            nth: args.nth,
        }) else {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `android.read` needs `text`, `contains`, `resource_id`, `content_desc` or `class` to name the node to read"
                    .to_string(),
            ));
        };
        let adb = Adb::from_arguments(STEP_NAMES[8], args.serial.as_deref(), args.timeout_ms);
        (filter, adb, None)
    };
    with_evidence(&adb, STEP_NAMES[8], sessions, |sessions| {
        let nodes = read_hierarchy(&adb)?;
        if let Some(dims) = dump::viewport_bounds(&nodes) {
            cache_viewport(sessions, &adb, dims);
        }
        cache_nodes(sessions, &adb, nodes.clone());
        let target = resolve_one(&nodes, &filter)?;
        let node = node_value(target);
        if let Some(entry) = &ref_entry {
            record_ref_metadata(sessions, &adb, entry);
        }
        Ok(json!({
            "text": node["text"],
            "resource_id": node["resource_id"],
            "content_desc": node["content_desc"],
            "class": node["class"],
            "bounds": node["bounds"],
            "center": node["center"],
            "target": node,
        }))
    })
}

fn run_wait(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let (filter, state, timeout_ms, poll_ms, adb, ref_entry) = if has_ref_field(args) {
        let parsed: RefWaitArgs = parse(args)?;
        check_ref_id(&parsed.ref_id).map_err(StepError::InvalidArguments)?;
        check_serial(parsed.serial.as_deref()).map_err(StepError::InvalidArguments)?;
        check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
        if parsed.poll_ms < MIN_WAIT_POLL_MS || parsed.poll_ms > MAX_WAIT_POLL_MS {
            return Err(StepError::InvalidArguments(format!(
                "invalid arguments: `poll_ms` must be between {MIN_WAIT_POLL_MS} and {MAX_WAIT_POLL_MS} ms"
            )));
        }
        let entry = resolve_session_ref(sessions, &parsed.ref_id)?;
        let filter = filter_from_locator(&entry.locator)?;
        let adb = Adb::from_arguments(STEP_NAMES[9], parsed.serial.as_deref(), parsed.timeout_ms);
        (
            filter,
            parsed.state.unwrap_or(WaitState::Present),
            parsed.timeout_ms,
            parsed.poll_ms,
            adb,
            Some(entry),
        )
    } else {
        let args: WaitArgs = parse(args)?;
        check_wait(&args).map_err(StepError::InvalidArguments)?;
        if args.image.is_some() || args.ocr.is_some() {
            let adb = Adb::from_arguments(STEP_NAMES[9], args.serial.as_deref(), args.timeout_ms);
            return run_wait_visual(&adb, &args, sessions);
        }
        if let Some(ms) = args.ms {
            let started = Instant::now();
            thread::sleep(Duration::from_millis(ms));
            if let Ok(Some(session)) = sessions.get::<AndroidSession>(SESSION_KIND) {
                session.dirty = true;
                session.last_step_ok = true;
            }
            return Ok(json!({
                "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            }));
        }

        let Some(filter) = filter_of(LocatorInput {
            text: args.text.as_deref(),
            contains: args.contains.as_deref(),
            resource_id: args.resource_id.as_deref(),
            content_desc: args.content_desc.as_deref(),
            class: args.class.as_deref(),
            nth: args.nth,
        }) else {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `android.wait` needs a locator (`text`, `contains`, `resource_id`, `content_desc` or `class`) or `ms`"
                    .to_string(),
            ));
        };
        let adb = Adb::from_arguments(STEP_NAMES[9], args.serial.as_deref(), args.timeout_ms);
        (
            filter,
            args.state.unwrap_or(WaitState::Present),
            args.timeout_ms,
            args.poll_ms,
            adb,
            None,
        )
    };
    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);
    let poll = Duration::from_millis(poll_ms);
    let mut attempts: u64 = 0;
    let mut last_reason = String::new();

    with_evidence(&adb, STEP_NAMES[9], sessions, |sessions| {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let detail = if last_reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({last_reason})")
                };
                return Err(StepError::Timeout(format!(
                    "`android.wait` timed out after {timeout_ms} ms ({attempts} poll attempt{}) waiting for node {} to become `{}`{detail}",
                    if attempts == 1 { "" } else { "s" },
                    filter.describe(),
                    state.as_str()
                )));
            }
            attempts += 1;
            let bounded = adb.bounded_by(remaining);
            match read_hierarchy(&bounded) {
                Ok(nodes) => {
                    if let Some(dims) = dump::viewport_bounds(&nodes) {
                        cache_viewport(sessions, &adb, dims);
                    }
                    cache_nodes(sessions, &adb, nodes.clone());
                    match (state, dump::resolve(&nodes, &filter)) {
                        (WaitState::Present, Ok(node)) => {
                            if let Some(entry) = &ref_entry {
                                record_ref_metadata(sessions, &adb, entry);
                            }
                            return Ok(json!({
                                "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                                "attempts": attempts,
                                "state": "present",
                                "target": node_value(node),
                            }));
                        }
                        (WaitState::Present, Err(ResolveError::NotFound)) => {
                            last_reason =
                                format!("no node {} in {} nodes", filter.describe(), nodes.len());
                        }
                        (WaitState::Present, Err(ResolveError::OutOfRange { index, count })) => {
                            last_reason = format!(
                                "only {count} node{} matched while waiting for nth {index}",
                                if count == 1 { "" } else { "s" }
                            );
                        }
                        (WaitState::Present, Err(ResolveError::Ambiguous(indexes))) => {
                            return Err(StepError::Execution(format!(
                                "{} matched {} nodes while waiting; pass `nth` (0-based) or `class`: {}",
                                filter.describe(),
                                indexes.len(),
                                candidates(&nodes, &indexes)
                            )));
                        }
                        (
                            WaitState::Gone,
                            Err(ResolveError::NotFound | ResolveError::OutOfRange { .. }),
                        ) => {
                            if let Some(entry) = &ref_entry {
                                record_ref_metadata(sessions, &adb, entry);
                            }
                            return Ok(json!({
                                "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                                "attempts": attempts,
                                "state": "gone",
                                "target": Value::Null,
                            }));
                        }
                        (WaitState::Gone, Ok(_) | Err(ResolveError::Ambiguous(_))) => {
                            last_reason = format!("node {} is still present", filter.describe());
                        }
                    }
                }
                Err(StepError::Timeout(_)) => {
                    last_reason = "dump reached remaining wait deadline".to_string();
                }
                Err(StepError::Execution(msg)) if is_transient_idle_error(&msg) => {
                    last_reason = msg;
                }
                Err(other) => return Err(other),
            }

            let remaining_after = deadline.saturating_duration_since(Instant::now());
            if remaining_after.is_zero() {
                continue;
            }
            thread::sleep(poll.min(remaining_after));
        }
    })
}

fn run_devices(args: &Value, _sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: DevicesArgs = parse(args)?;
    check_devices(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[10], None, args.timeout_ms);
    let state_filter = args.state.as_deref().map(str::trim);
    let devices: Vec<Value> = adb
        .devices()?
        .into_iter()
        .filter(|entry| state_filter.is_none_or(|wanted| entry.state == wanted))
        .map(|entry| {
            json!({
                "serial": entry.serial,
                "state": entry.state,
                "product": entry.product,
                "model": entry.model,
                "device": entry.device,
                "transport_id": entry.transport_id,
            })
        })
        .collect();
    Ok(json!({
        "count": devices.len(),
        "devices": devices,
    }))
}

fn run_stop(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: StopArgs = parse(args)?;
    check_stop(&args).map_err(StepError::InvalidArguments)?;
    let package = args.package.trim().to_string();
    let adb = Adb::from_arguments(STEP_NAMES[11], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[11], sessions, |_sessions| {
        let output = adb.shell_combined(
            &["am", "force-stop", &package],
            &format!("force-stop package `{package}`"),
        )?;
        check_device_refusal(&output, &format!("force-stop package `{package}`"))?;
        Ok(json!({
            "package": package,
            "stopped": true,
        }))
    })
}

fn run_clear(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: ClearArgs = parse(args)?;
    check_clear(&args).map_err(StepError::InvalidArguments)?;
    let package = args.package.trim().to_string();
    let adb = Adb::from_arguments(STEP_NAMES[12], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[12], sessions, |_sessions| {
        let action = format!("clear data for package `{package}`");
        let output = adb.shell_combined(&["pm", "clear", &package], &action)?;
        check_device_refusal(&output, &action)?;
        if output
            .lines()
            .map(str::trim)
            .any(|line| line.eq_ignore_ascii_case("Failed"))
        {
            return Err(StepError::Execution(format!(
                "could not {action}: device reported `Failed`; check that `{package}` is installed and clearable"
            )));
        }
        Ok(json!({
            "package": package,
            "cleared": true,
        }))
    })
}

fn run_forward(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: ForwardArgs = parse(args)?;
    check_forward(&args).map_err(StepError::InvalidArguments)?;
    let local = args.local.as_deref().map(str::trim).map(str::to_string);
    let remote = args.remote.as_deref().map(str::trim).map(str::to_string);
    let adb = Adb::from_arguments(STEP_NAMES[13], args.serial.as_deref(), args.timeout_ms);
    with_evidence(&adb, STEP_NAMES[13], sessions, |sessions| {
        let (subcmd, direction, target) = if args.reverse {
            let remote_spec = remote.as_deref().unwrap_or_default();
            if args.remove {
                adb.run_device(
                    &["reverse", "--remove", remote_spec],
                    &format!("remove reverse forward `{remote_spec}`"),
                )?;
            } else {
                let local_spec = local.as_deref().unwrap_or_default();
                adb.run_device(
                    &["reverse", remote_spec, local_spec],
                    &format!("create reverse forward `{remote_spec}` -> `{local_spec}`"),
                )?;
            }
            ("reverse", "reverse", remote_spec.to_string())
        } else {
            let local_spec = local.as_deref().unwrap_or_default();
            if args.remove {
                adb.run_device(
                    &["forward", "--remove", local_spec],
                    &format!("remove port forward `{local_spec}`"),
                )?;
            } else {
                let remote_spec = remote.as_deref().unwrap_or_default();
                adb.run_device(
                    &["forward", local_spec, remote_spec],
                    &format!("create port forward `{local_spec}` -> `{remote_spec}`"),
                )?;
            }
            ("forward", "forward", local_spec.to_string())
        };
        let entry = ActiveForward {
            reverse: args.reverse,
            target,
        };
        if let Ok(session) = sessions
            .get_or_create::<AndroidSession>(SESSION_KIND, || Ok(AndroidSession::new(adb.clone())))
        {
            if args.remove {
                session.remove_forward(&entry);
            } else {
                session.record_forward(entry);
            }
        }
        let _ = subcmd;
        Ok(json!({
            "direction": direction,
            "local": local,
            "remote": remote,
            "active": !args.remove,
        }))
    })
}

fn run_long_press(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        let parsed: RefLongPressArgs = parse(args)?;
        check_ref_id(&parsed.ref_id).map_err(StepError::InvalidArguments)?;
        check_long_press_duration(parsed.duration_ms).map_err(StepError::InvalidArguments)?;
        check_serial(parsed.serial.as_deref()).map_err(StepError::InvalidArguments)?;
        check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
        let entry = resolve_session_ref(sessions, &parsed.ref_id)?;
        let adb = Adb::from_arguments(STEP_NAMES[14], parsed.serial.as_deref(), parsed.timeout_ms);
        return with_evidence(&adb, STEP_NAMES[14], sessions, |sessions| {
            let (x, y) = entry.bounds.center();
            let xs = x.to_string();
            let ys = y.to_string();
            let dur = parsed.duration_ms.to_string();
            adb.shell(
                &["input", "swipe", &xs, &ys, &xs, &ys, &dur],
                &format!("long-press ref `{}` at ({x}, {y})", entry.ref_id),
            )?;
            let mut target_bounds = json!({
                "x": entry.bounds.left,
                "y": entry.bounds.top,
                "width": entry.bounds.width(),
                "height": entry.bounds.height(),
                "point": { "x": x, "y": y },
            });
            attach_viewport(&mut target_bounds, cached_viewport(sessions));
            sessions.record_target_bounds(target_bounds);
            record_ref_metadata(sessions, &adb, &entry);
            Ok(json!({
                "ref": entry.ref_id,
                "duration_ms": parsed.duration_ms,
                "center": { "x": x, "y": y },
                "bounds": {
                    "left": entry.bounds.left,
                    "top": entry.bounds.top,
                    "right": entry.bounds.right,
                    "bottom": entry.bounds.bottom,
                },
            }))
        });
    }

    let args: LongPressArgs = parse(args)?;
    check_long_press(&args).map_err(StepError::InvalidArguments)?;
    let adb = Adb::from_arguments(STEP_NAMES[14], args.serial.as_deref(), args.timeout_ms);
    let dur = args.duration_ms.to_string();

    if let (Some(x), Some(y)) = (args.x, args.y) {
        return with_evidence(&adb, STEP_NAMES[14], sessions, |sessions| {
            let xs = x.to_string();
            let ys = y.to_string();
            adb.shell(
                &["input", "swipe", &xs, &ys, &xs, &ys, &dur],
                &format!("long-press ({x}, {y}) for {} ms", args.duration_ms),
            )?;
            let mut bounds = json!({
                "x": x,
                "y": y,
                "width": 0,
                "height": 0,
                "point": { "x": x, "y": y },
            });
            attach_viewport(&mut bounds, cached_viewport(sessions));
            sessions.record_target_bounds(bounds);
            Ok(json!({
                "x": x,
                "y": y,
                "duration_ms": args.duration_ms,
            }))
        });
    }

    let filter = filter_of(LocatorInput {
        text: args.text.as_deref(),
        contains: args.contains.as_deref(),
        resource_id: args.resource_id.as_deref(),
        content_desc: args.content_desc.as_deref(),
        class: args.class.as_deref(),
        nth: args.nth,
    })
    .ok_or_else(|| {
        StepError::InvalidArguments(
            "invalid arguments: `android.long_press` needs pixels or a locator".to_string(),
        )
    })?;

    with_evidence(&adb, STEP_NAMES[14], sessions, |sessions| {
        let nodes = read_hierarchy(&adb)?;
        if let Some(dims) = dump::viewport_bounds(&nodes) {
            cache_viewport(sessions, &adb, dims);
        }
        cache_nodes(sessions, &adb, nodes.clone());
        let target = resolve_one(&nodes, &filter)?;
        let Some(bounds) = target.bounds else {
            return Err(StepError::Execution(format!(
                "the node {} has no screen bounds in the UI dump, so it cannot be long-pressed",
                filter.describe()
            )));
        };
        let (x, y) = bounds.center();
        let xs = x.to_string();
        let ys = y.to_string();
        adb.shell(
            &["input", "swipe", &xs, &ys, &xs, &ys, &dur],
            &format!("long-press ({x}, {y}) for {} ms", args.duration_ms),
        )?;
        let mut target_bounds = json!({
            "x": bounds.left,
            "y": bounds.top,
            "width": bounds.width(),
            "height": bounds.height(),
            "point": { "x": x, "y": y },
        });
        attach_viewport(&mut target_bounds, cached_viewport(sessions));
        sessions.record_target_bounds(target_bounds);
        Ok(json!({
            "target": node_value(target),
            "center": { "x": x, "y": y },
            "duration_ms": args.duration_ms,
        }))
    })
}

fn is_transient_idle_error(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("could not get idle state")
}

/// Parses `(width, height)` from a PNG IHDR chunk without external crates.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || !bytes.starts_with(PNG_SIGNATURE) || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

fn cached_viewport(sessions: &mut Sessions) -> Option<(u32, u32)> {
    sessions
        .get::<AndroidSession>(SESSION_KIND)
        .ok()
        .flatten()
        .and_then(|session| session.viewport)
}

fn cache_viewport(sessions: &mut Sessions, adb: &Adb, dims: (u32, u32)) {
    if let Ok(session) = sessions
        .get_or_create::<AndroidSession>(SESSION_KIND, || Ok(AndroidSession::new(adb.clone())))
    {
        session.adb = adb.clone();
        session.viewport = Some(dims);
    }
}

fn cache_nodes(sessions: &mut Sessions, adb: &Adb, nodes: Vec<Node>) {
    if let Ok(session) = sessions
        .get_or_create::<AndroidSession>(SESSION_KIND, || Ok(AndroidSession::new(adb.clone())))
    {
        session.adb = adb.clone();
        session.last_nodes = nodes;
    }
}

fn cached_nodes(sessions: &mut Sessions) -> Option<Vec<Node>> {
    sessions
        .get::<AndroidSession>(SESSION_KIND)
        .ok()
        .flatten()
        .and_then(|session| (!session.last_nodes.is_empty()).then(|| session.last_nodes.clone()))
}

fn ensure_session_lease(sessions: &mut Sessions, adb: &Adb) -> Result<(), StepError> {
    let session = sessions
        .get_or_create::<AndroidSession>(SESSION_KIND, || Ok(AndroidSession::new(adb.clone())))
        .map_err(StepError::Environment)?;
    session.adb = adb.clone();
    session.ensure_lease(adb)
}

fn mark_session(sessions: &mut Sessions, adb: &Adb, ok: bool) {
    if ok {
        if let Ok(session) = sessions
            .get_or_create::<AndroidSession>(SESSION_KIND, || Ok(AndroidSession::new(adb.clone())))
        {
            session.adb = adb.clone();
            session.dirty = true;
            session.last_step_ok = true;
        }
    } else if let Ok(Some(session)) = sessions.get::<AndroidSession>(SESSION_KIND) {
        session.adb = adb.clone();
        session.dirty = false;
        session.last_step_ok = false;
    }
}

fn attach_viewport(bounds: &mut Value, viewport: Option<(u32, u32)>) {
    if let Some((w, h)) = viewport
        && let Value::Object(map) = bounds
    {
        map.insert("viewport".to_string(), json!({ "width": w, "height": h }));
    }
}

/// Runs one step's device work under an exclusive per-device [`ResourceLease`],
/// recording masked evidence on an execution failure.
///
/// This wrapper is the one place every device-driving step runs through. A
/// timeout has already spent its deadline against an unresponsive transport, so
/// it is returned directly instead of asking adb for evidence.
fn with_evidence<T>(
    adb: &Adb,
    step: &'static str,
    sessions: &mut Sessions,
    body: impl FnOnce(&mut Sessions) -> Result<T, StepError>,
) -> Result<T, StepError> {
    ensure_session_lease(sessions, adb)?;
    match body(sessions) {
        Ok(result) => {
            mark_session(sessions, adb, true);
            Ok(result)
        }
        Err(error) => {
            mark_session(sessions, adb, false);
            Err(record_evidence(adb, step, sessions, error))
        }
    }
}

fn read_hierarchy_settled_with(adb: &Adb) -> Result<Vec<Node>, StepError> {
    match read_hierarchy(adb) {
        Ok(nodes) => Ok(nodes),
        Err(StepError::Execution(msg)) if is_transient_idle_error(&msg) => {
            thread::sleep(Duration::from_millis(450));
            read_hierarchy(adb)
        }
        Err(other) => Err(other),
    }
}

/// Dumps the UI hierarchy and returns the XML document the device wrote.
///
/// Inspects both `stdout` and `stderr` because newer adb shell protocols
/// (`shell,v2`, Android 15) can exit `0` while printing `ERROR: could not get
/// idle state.` to `stderr` without creating a valid XML file. Always cleans up
/// the temporary `/data/local/tmp` path on both success and failure.
fn dump_xml(adb: &Adb) -> Result<Vec<u8>, StepError> {
    let path = remote_dump_path();
    let dumped = adb.shell_combined(&["uiautomator", "dump", &path], "dump the UI hierarchy")?;
    if let Some(line) = dumped
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("ERROR") || line.contains("Exception"))
    {
        let _ = adb.shell(&["rm", "-f", &path], "remove the dumped UI hierarchy");
        return Err(StepError::Execution(format!(
            "could not dump the UI hierarchy: the device said: {line}; turn the screen on and let the animation finish, then run the step again"
        )));
    }
    let xml = adb.exec_out(&["cat", &path], "read the UI hierarchy the device dumped");
    // The file is only an intermediate: a failure to remove it must not hide a
    // dump that was read successfully.
    let _ = adb.shell(&["rm", "-f", &path], "remove the dumped UI hierarchy");
    xml
}

/// Reads the UI hierarchy as nodes.
fn read_hierarchy(adb: &Adb) -> Result<Vec<Node>, StepError> {
    let xml = String::from_utf8(dump_xml(adb)?).map_err(|_| {
        StepError::Execution(
            "the UI hierarchy the device returned is not UTF-8 text; the dump may be cut off"
                .to_string(),
        )
    })?;
    dump::parse(&xml)
        .map_err(|error| StepError::Execution(format!("could not read the UI hierarchy: {error}")))
}

/// A device path for the dump file that two cases cannot share.
fn remote_dump_path() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "/data/local/tmp/da-dump-{}-{}.xml",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Builds a [`Filter`] from validated locator inputs, or `None` when no
/// matching criterion was given.
fn filter_of(input: LocatorInput<'_>) -> Option<Filter> {
    let primary = match (
        input.text,
        input.contains,
        input.resource_id,
        input.content_desc,
    ) {
        (Some(text), _, _, _) => Some(PrimaryFilter::Text(text.trim().to_string())),
        (None, Some(sub), _, _) => Some(PrimaryFilter::Contains(sub.trim().to_string())),
        (None, None, Some(resource_id), _) => {
            Some(PrimaryFilter::ResourceId(resource_id.trim().to_string()))
        }
        (None, None, None, Some(desc)) => Some(PrimaryFilter::ContentDesc(desc.trim().to_string())),
        (None, None, None, None) => None,
    };
    let class = input.class.map(|c| c.trim().to_string());
    if primary.is_none() && class.is_none() {
        return None;
    }
    Some(Filter {
        primary,
        class,
        nth: input.nth,
    })
}

/// Resolves exactly one node, with the message a case author needs when the
/// filter names none, several, or an out-of-range `nth`.
fn resolve_one<'a>(nodes: &'a [Node], filter: &Filter) -> Result<&'a Node, StepError> {
    match dump::resolve(nodes, filter) {
        Ok(node) => Ok(node),
        Err(ResolveError::NotFound) => Err(StepError::Execution(format!(
            "no node {} in the current UI tree ({} nodes); check the value, or run `android.dump` without a filter to see the tree",
            filter.describe(),
            nodes.len()
        ))),
        Err(ResolveError::Ambiguous(indexes)) => Err(StepError::Execution(format!(
            "{} matched {} nodes; pass `nth` (0-based) or `class`, or use `android.tap` with the centre of the one to tap: {}",
            filter.describe(),
            indexes.len(),
            candidates(nodes, &indexes)
        ))),
        Err(ResolveError::OutOfRange { index, count }) => Err(StepError::Execution(format!(
            "{} matched only {} node{}; `nth` index {} is out of range (valid: 0..{})",
            filter.describe(),
            count,
            if count == 1 { "" } else { "s" },
            index,
            count
        ))),
    }
}

/// Up to five of the nodes a filter matched, as one line of an error message.
fn candidates(nodes: &[Node], indexes: &[usize]) -> String {
    const SHOWN: usize = 5;
    let shown: Vec<String> = indexes
        .iter()
        .take(SHOWN)
        .map(|index| {
            let node = &nodes[*index];
            let centre = match node.bounds {
                Some(bounds) => {
                    let (x, y) = bounds.center();
                    format!(" at ({x}, {y})")
                }
                None => String::new(),
            };
            format!(
                "{index}: <{}> id `{}` text `{}`{centre}",
                node.class.as_deref().unwrap_or("unknown"),
                node.resource_id.as_deref().unwrap_or("-"),
                node.text.as_deref().unwrap_or("-")
            )
        })
        .collect();
    let mut summary = shown.join("; ");
    if indexes.len() > SHOWN {
        summary.push_str(&format!(" (showing {SHOWN} of {})", indexes.len()));
    }
    summary
}

fn nodes_value(nodes: &[Node]) -> Value {
    Value::Array(nodes.iter().map(node_value).collect())
}

fn node_value(node: &Node) -> Value {
    let (bounds, center) = match node.bounds {
        Some(bounds) => {
            let (x, y) = bounds.center();
            (
                json!({
                    "left": bounds.left,
                    "top": bounds.top,
                    "right": bounds.right,
                    "bottom": bounds.bottom,
                }),
                json!({ "x": x, "y": y }),
            )
        }
        None => (Value::Null, Value::Null),
    };
    json!({
        "text": &node.text,
        "resource_id": &node.resource_id,
        "content_desc": &node.content_desc,
        "class": &node.class,
        "bounds": bounds,
        "center": center,
    })
}

/// Resolves a relative output path against the directory that holds the case
/// file, so a case can keep its screenshots beside itself.
fn resolve_path(path: &str, sessions: &Sessions) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        return path;
    }
    match sessions.base_directory() {
        Some(directory) => directory.join(path),
        None => path,
    }
}

fn capture_android_rgba(
    adb: &Adb,
    sessions: &mut Sessions,
) -> Result<vision::RgbaImage, StepError> {
    let raw_png = adb.exec_out(&["screencap", "-p"], "capture the Android screen")?;
    if !raw_png.starts_with(PNG_SIGNATURE) {
        return Err(StepError::Execution(
            "`adb exec-out screencap -p` did not return valid PNG data".to_string(),
        ));
    }
    let scene = vision::decode_png(&raw_png).map_err(|err| {
        StepError::Execution(format!("failed to decode Android screenshot PNG: {err}"))
    })?;
    cache_viewport(sessions, adb, (scene.width, scene.height));
    Ok(scene)
}

fn android_visual_point(
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    offset: Option<VisionOffset>,
    screen_w: u32,
    screen_h: u32,
) -> Result<(u32, u32), StepError> {
    let cx = i64::from(x) + i64::from(w) / 2;
    let cy = i64::from(y) + i64::from(h) / 2;
    let (ox, oy) = offset
        .map(|o| (i64::from(o.x), i64::from(o.y)))
        .unwrap_or((0, 0));
    let px = cx + ox;
    let py = cy + oy;
    if px < 0 || py < 0 || px >= i64::from(screen_w) || py >= i64::from(screen_h) {
        return Err(StepError::Execution(format!(
            "visual target point ({px}, {py}) after offset ({ox}, {oy}) lies outside Android screen ({screen_w}x{screen_h})"
        )));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok((px as u32, py as u32))
}

fn run_tap_on_visual(
    adb: &Adb,
    args: &TapOnArgs,
    sessions: &mut Sessions,
) -> Result<Value, StepError> {
    with_evidence(adb, STEP_NAMES[5], sessions, |sessions| {
        if let Some(image) = &args.image {
            let template_path = resolve_path(&image.path, sessions);
            let display_path = paths::display(&template_path);
            let template = vision::load_template_image(&template_path)?;
            let scene = capture_android_rgba(adb, sessions)?;
            let scales = image.scales.as_deref().unwrap_or(&[1.0]);
            let nth = image.nth.unwrap_or(0);
            let res = vision::match_template_rgba(
                &scene,
                &template,
                image.threshold,
                image.region,
                scales,
            )
            .map_err(StepError::Execution)?;
            let Some(chosen) = res.matches.get(nth) else {
                return Err(StepError::Execution(format!(
                    "image template `{display_path}` not found on Android screen (nth={nth}, threshold={:.2}, matches={}, best_score={:.3})",
                    image.threshold,
                    res.matches.len(),
                    res.best_score
                )));
            };
            let (px, py) = android_visual_point(
                chosen.x,
                chosen.y,
                chosen.width,
                chosen.height,
                image.offset,
                scene.width,
                scene.height,
            )?;
            adb.shell(
                &["input", "tap", &px.to_string(), &py.to_string()],
                &format!("tap matched image `{display_path}`"),
            )?;
            let mut tb = json!({
                "x": chosen.x,
                "y": chosen.y,
                "width": chosen.width,
                "height": chosen.height,
                "point": { "x": px, "y": py },
            });
            attach_viewport(&mut tb, Some((scene.width, scene.height)));
            sessions.record_target_bounds(tb);
            return Ok(json!({
                "center": { "x": px, "y": py },
                "image": vision::image_match_json(&display_path, chosen, res.matches.len()),
            }));
        }
        if let Some(ocr_loc) = &args.ocr {
            let query = ocr_loc.text.as_deref().ok_or_else(|| {
                StepError::InvalidArguments("invalid arguments: `ocr.text` is required".to_string())
            })?;
            let scene = capture_android_rgba(adb, sessions)?;
            let doc = ocr::recognize_rgba(&scene, ocr_loc.region, ocr_loc.lang.as_deref())?;
            let matches = ocr::match_ocr_document(&doc, query, ocr_loc.exact);
            let nth = ocr_loc.nth.unwrap_or(0);
            let Some(chosen) = matches.get(nth) else {
                let preview = vision::summarize_ocr_preview(&doc.text);
                return Err(StepError::Execution(format!(
                    "OCR text `{query}` not found on Android screen (nth={nth}, engine={}, matches={}, recognized: {preview})",
                    doc.engine,
                    matches.len()
                )));
            };
            let (px, py) = android_visual_point(
                chosen.bounds.x,
                chosen.bounds.y,
                chosen.bounds.width,
                chosen.bounds.height,
                ocr_loc.offset,
                scene.width,
                scene.height,
            )?;
            adb.shell(
                &["input", "tap", &px.to_string(), &py.to_string()],
                &format!("tap OCR text `{query}`"),
            )?;
            let mut tb = json!({
                "x": chosen.bounds.x,
                "y": chosen.bounds.y,
                "width": chosen.bounds.width,
                "height": chosen.bounds.height,
                "point": { "x": px, "y": py },
            });
            attach_viewport(&mut tb, Some((scene.width, scene.height)));
            sessions.record_target_bounds(tb);
            return Ok(json!({
                "text": chosen.text,
                "center": { "x": px, "y": py },
                "ocr": vision::ocr_match_json(&doc.engine, chosen, matches.len()),
            }));
        }
        Err(StepError::InvalidArguments(
            "invalid arguments: missing visual locator".to_string(),
        ))
    })
}

fn run_read_visual(
    adb: &Adb,
    args: &ReadArgs,
    sessions: &mut Sessions,
) -> Result<Value, StepError> {
    with_evidence(adb, STEP_NAMES[8], sessions, |sessions| {
        if let Some(image) = &args.image {
            let template_path = resolve_path(&image.path, sessions);
            let display_path = paths::display(&template_path);
            let template = vision::load_template_image(&template_path)?;
            let scene = capture_android_rgba(adb, sessions)?;
            let scales = image.scales.as_deref().unwrap_or(&[1.0]);
            let nth = image.nth.unwrap_or(0);
            let res = vision::match_template_rgba(
                &scene,
                &template,
                image.threshold,
                image.region,
                scales,
            )
            .map_err(StepError::Execution)?;
            let Some(chosen) = res.matches.get(nth) else {
                return Err(StepError::Execution(format!(
                    "image template `{display_path}` not found on Android screen (nth={nth}, threshold={:.2}, matches={}, best_score={:.3})",
                    image.threshold,
                    res.matches.len(),
                    res.best_score
                )));
            };
            let meta = vision::image_match_json(&display_path, chosen, res.matches.len());
            return Ok(json!({
                "bounds": meta["bounds"],
                "center": meta["center"],
                "image": meta,
            }));
        }
        if let Some(ocr_loc) = &args.ocr {
            let scene = capture_android_rgba(adb, sessions)?;
            let doc = ocr::recognize_rgba(&scene, ocr_loc.region, ocr_loc.lang.as_deref())?;
            if let Some(query) = ocr_loc.text.as_deref() {
                let matches = ocr::match_ocr_document(&doc, query, ocr_loc.exact);
                let nth = ocr_loc.nth.unwrap_or(0);
                let Some(chosen) = matches.get(nth) else {
                    let preview = vision::summarize_ocr_preview(&doc.text);
                    return Err(StepError::Execution(format!(
                        "OCR text `{query}` not found on Android screen (nth={nth}, engine={}, matches={}, recognized: {preview})",
                        doc.engine,
                        matches.len()
                    )));
                };
                let meta = vision::ocr_match_json(&doc.engine, chosen, matches.len());
                return Ok(json!({
                    "text": chosen.text,
                    "bounds": meta["bounds"],
                    "center": meta["center"],
                    "ocr": meta,
                }));
            }
            return Ok(json!({
                "engine": doc.engine,
                "text": doc.text,
                "lines": doc.lines,
            }));
        }
        Err(StepError::InvalidArguments(
            "invalid arguments: missing visual locator".to_string(),
        ))
    })
}

fn run_wait_visual(
    adb: &Adb,
    args: &WaitArgs,
    sessions: &mut Sessions,
) -> Result<Value, StepError> {
    let state = args.state.unwrap_or(WaitState::Present);
    let started = Instant::now();
    let deadline = started + Duration::from_millis(args.timeout_ms);
    let poll = Duration::from_millis(args.poll_ms);
    let mut attempts: u64 = 0;

    let template_loaded = if let Some(image) = &args.image {
        let path = resolve_path(&image.path, sessions);
        let disp = paths::display(&path);
        let img = vision::load_template_image(&path)?;
        Some((disp, img))
    } else {
        None
    };

    with_evidence(adb, STEP_NAMES[9], sessions, |sessions| {
        let mut last_detail = String::new();
        loop {
            attempts += 1;
            let scene = capture_android_rgba(adb, sessions)?;
            if let (Some(image), Some((display_path, template))) =
                (&args.image, template_loaded.as_ref())
            {
                let scales = image.scales.as_deref().unwrap_or(&[1.0]);
                let nth = image.nth.unwrap_or(0);
                let res = vision::match_template_rgba(
                    &scene,
                    template,
                    image.threshold,
                    image.region,
                    scales,
                )
                .map_err(StepError::Execution)?;
                let found = res.matches.get(nth);
                match (state, found) {
                    (WaitState::Present, Some(chosen)) => {
                        return Ok(json!({
                            "state": state.as_str(),
                            "attempts": attempts,
                            "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                            "image": vision::image_match_json(display_path, chosen, res.matches.len()),
                        }));
                    }
                    (WaitState::Gone, None) => {
                        return Ok(json!({
                            "state": state.as_str(),
                            "attempts": attempts,
                            "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        }));
                    }
                    _ => {
                        last_detail = format!(
                            "image `{display_path}` matches={} best_score={:.3}",
                            res.matches.len(),
                            res.best_score
                        );
                    }
                }
            } else if let Some(ocr_loc) = &args.ocr {
                let query = ocr_loc.text.as_deref().ok_or_else(|| {
                    StepError::InvalidArguments(
                        "invalid arguments: `ocr.text` is required".to_string(),
                    )
                })?;
                let doc = ocr::recognize_rgba(&scene, ocr_loc.region, ocr_loc.lang.as_deref())?;
                let matches = ocr::match_ocr_document(&doc, query, ocr_loc.exact);
                let nth = ocr_loc.nth.unwrap_or(0);
                let found = matches.get(nth);
                match (state, found) {
                    (WaitState::Present, Some(chosen)) => {
                        return Ok(json!({
                            "state": state.as_str(),
                            "attempts": attempts,
                            "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                            "text": chosen.text,
                            "ocr": vision::ocr_match_json(&doc.engine, chosen, matches.len()),
                        }));
                    }
                    (WaitState::Gone, None) => {
                        return Ok(json!({
                            "state": state.as_str(),
                            "attempts": attempts,
                            "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        }));
                    }
                    _ => {
                        last_detail = format!(
                            "OCR `{query}` engine={} matches={} recognized={}",
                            doc.engine,
                            matches.len(),
                            vision::summarize_ocr_preview(&doc.text)
                        );
                    }
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(StepError::Timeout(format!(
                    "`android.wait` timed out after {} ms ({attempts} attempts) waiting for visual target to become `{}` ({last_detail})",
                    args.timeout_ms,
                    state.as_str()
                )));
            }
            thread::sleep(poll.min(remaining));
        }
    })
}

/// Writes one screenshot, creating its directory when it is missing.
fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), StepError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            StepError::Environment(format!(
                "could not create the screenshot directory `{}`: {error}",
                paths::display(parent)
            ))
        })?;
    }
    std::fs::write(path, bytes).map_err(|error| {
        StepError::Environment(format!(
            "could not write the screenshot `{}`: {error}",
            paths::display(path)
        ))
    })
}

/// Adds the screenshot and the UI tree to a step's execution failure.
///
/// Both files go into the case directory — the directory a relative
/// `android.screenshot` path resolves against — and the error names them, so a
/// terminal, a report and a failure bundle all say what the device displayed
/// when the step failed. A timeout returns before any evidence command: the
/// transport that just missed a deadline is not asked to answer another one.
/// Otherwise the screenshot is taken first and is also the question whether the
/// device still answers: when it does not come back as a PNG the device is gone,
/// nothing is written, and the step fails with the output adb already printed
/// instead of spending a second deadline on a tree that will not come either.
fn record_evidence(
    adb: &Adb,
    step: &'static str,
    sessions: &Sessions,
    error: StepError,
) -> StepError {
    // An invalid argument never reached the device; an environment failure says
    // the device could not be reached; and a timeout says the command did not
    // answer within its deadline. None can justify another device call: against
    // a dead transport it would spend a second deadline for evidence that is
    // not there. Only an execution failure may still ask for the screen.
    if !matches!(error, StepError::Execution(_)) {
        return error;
    }
    let evidence = adb.bounded_by(EVIDENCE_TIMEOUT);
    let png = match evidence.exec_out(
        &["screencap", "-p"],
        "capture the screen of the failed step",
    ) {
        Ok(png) if png.starts_with(PNG_SIGNATURE) => png,
        // Not a failure of its own: the step already failed, and a device that
        // returns no screenshot is the answer this question asked for.
        _ => return error,
    };
    let (screenshot, tree) = evidence_paths(step, sessions);
    let mut recorded: Vec<(&str, PathBuf, usize)> = Vec::new();
    // Dump the UI tree before writing the screenshot when possible so password
    // fields in both the PNG and the persisted XML are redacted in one pass.
    let xml_opt = dump_xml(&evidence).ok();
    let (final_png, redacted_xml) = match xml_opt {
        Some(raw_xml) => {
            let xml_str = String::from_utf8_lossy(&raw_xml).into_owned();
            let nodes = dump::parse(&xml_str).unwrap_or_default();
            let masked_png = mask::mask_password_rects(&png, &nodes)
                .map(|(masked, _)| masked)
                .unwrap_or(png);
            let safe_xml = mask::redact_password_xml(&xml_str).into_bytes();
            (masked_png, Some(safe_xml))
        }
        None => (png, None),
    };
    if let Some((path, bytes)) = record(&screenshot, &final_png) {
        recorded.push(("screenshot", path, bytes));
    }
    if let Some(xml_bytes) = redacted_xml
        && let Some((path, bytes)) = record(&tree, &xml_bytes)
    {
        recorded.push(("UI tree", path, bytes));
    }
    if recorded.is_empty() {
        return error;
    }
    let named: Vec<String> = recorded
        .iter()
        .map(|(kind, path, bytes)| format!("{kind} `{}` ({bytes} bytes)", paths::display(path)))
        .collect();
    let note = format!(
        "the device still answered, so the failure was recorded in the case directory: {}",
        named.join(" and ")
    );
    match error {
        StepError::Execution(message) => StepError::Execution(format!("{message}; {note}")),
        other => other,
    }
}

/// The two evidence files of one failed step.
///
/// The names carry the process id and a counter, so two failures of one run — a
/// `retry` on the dump, or two cases that fail on the same device — never
/// overwrite each other's evidence, and the step in the name says which step
/// failed without opening the file.
fn evidence_paths(step: &'static str, sessions: &Sessions) -> (PathBuf, PathBuf) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "android-failure-{}-{}-{step}.png",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let screenshot = resolve_path(&name, sessions);
    let tree = screenshot.with_extension("xml");
    (screenshot, tree)
}

/// Writes one evidence file, and reports the path and the size when it did.
///
/// A file that cannot be written is not a failure of its own: the step has
/// already failed, and the reason it failed is what the message must keep.
fn record(path: &Path, bytes: &[u8]) -> Option<(PathBuf, usize)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).ok()?;
    }
    std::fs::write(path, bytes).ok()?;
    Some((path.to_path_buf(), bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        let mut registry = Registry::new();
        register(&mut registry).expect("the android steps must register");
        registry
    }

    fn rejects(step: &str, args: Value) -> String {
        let registry = registry();
        let definition = registry
            .get(step)
            .unwrap_or_else(|| panic!("`{step}` must be registered"));
        definition
            .validate(&args)
            .expect_err("the arguments must be refused")
    }

    fn accepts(step: &str, args: Value) {
        let registry = registry();
        let definition = registry
            .get(step)
            .unwrap_or_else(|| panic!("`{step}` must be registered"));
        if let Err(message) = definition.validate(&args) {
            panic!("`{step}` must accept {args}: {message}");
        }
    }

    #[test]
    fn every_step_is_registered() {
        let registry = registry();
        let mut names = STEP_NAMES.to_vec();
        names.sort_unstable();
        assert_eq!(registry.names(), names);
        assert_eq!(
            registry.names().len(),
            STEP_NAMES.len(),
            "every android step must be registered exactly once"
        );
    }

    #[test]
    fn every_step_accepts_its_documented_arguments() {
        accepts("android.launch", json!({"package": "com.android.settings"}));
        accepts(
            "android.launch",
            json!({"package": "com.android.settings", "activity": ".Settings"}),
        );
        accepts(
            "android.launch",
            json!({"activity": "com.android.settings/.Settings"}),
        );
        accepts("android.tap", json!({"x": 360, "y": 640}));
        accepts("android.input_text", json!({"text": "hello world"}));
        accepts("android.screenshot", json!({"path": "screens/device.png"}));
        accepts("android.dump", json!({}));
        accepts("android.dump", json!({"text": "OK"}));
        accepts(
            "android.dump",
            json!({"resource_id": "com.android.settings:id/search_bar"}),
        );
        accepts("android.tap_on", json!({"text": "OK"}));
        accepts("android.tap_on", json!({"resource_id": "app:id/ok"}));
        accepts(
            "android.tap",
            json!({"x": 1, "y": 2, "serial": "emulator-5554"}),
        );
        accepts("android.dump", json!({"timeout_ms": 5000}));
    }

    /// Every step's minimal valid arguments, for the tests that only vary the
    /// deadline.
    fn every_step() -> [(&'static str, Value); 10] {
        [
            ("android.launch", json!({"package": "com.android.settings"})),
            ("android.tap", json!({"x": 1, "y": 2})),
            ("android.input_text", json!({"text": "hello"})),
            ("android.screenshot", json!({"path": "shot.png"})),
            ("android.dump", json!({})),
            ("android.tap_on", json!({"text": "OK"})),
            (
                "android.swipe",
                json!({"from_x": 100, "from_y": 800, "to_x": 100, "to_y": 200}),
            ),
            ("android.press", json!({"key": "back"})),
            ("android.read", json!({"text": "OK"})),
            ("android.wait", json!({"text": "OK"})),
        ]
    }

    #[test]
    fn every_step_takes_a_deadline_and_refuses_zero_and_an_absurd_one() {
        for (step, args) in every_step() {
            let with_deadline = |timeout: Value| {
                let mut value = args.clone();
                value["timeout_ms"] = timeout;
                value
            };

            accepts(step, with_deadline(json!(DEFAULT_TIMEOUT_MS)));
            accepts(step, with_deadline(json!(1)));
            accepts(step, with_deadline(json!(MAX_TIMEOUT_MS)));

            let zero = rejects(step, with_deadline(json!(0)));
            assert!(
                zero.contains("`timeout_ms` must be at least 1"),
                "`{step}` must refuse a zero deadline, got: {zero}"
            );

            let absurd = rejects(step, with_deadline(json!(MAX_TIMEOUT_MS + 1)));
            assert!(
                absurd.contains("`timeout_ms` must be at most"),
                "`{step}` must refuse an absurd deadline, got: {absurd}"
            );
            assert!(absurd.contains("invalid arguments"), "got: {absurd}");
        }
    }

    #[test]
    fn the_deadline_defaults_to_thirty_seconds() {
        assert_eq!(default_timeout_ms(), 30_000);

        let args: TapArgs = parse(&json!({"x": 1, "y": 2})).expect("the arguments must parse");
        assert_eq!(args.timeout_ms, 30_000);

        let explicit: TapArgs =
            parse(&json!({"x": 1, "y": 2, "timeout_ms": 1500})).expect("the arguments must parse");
        assert_eq!(
            explicit.timeout_ms, 1500,
            "a deadline the case names must be the one that runs"
        );
    }

    #[test]
    fn the_emitted_schema_bounds_every_deadline() {
        let registry = registry();
        for (step, args) in every_step() {
            let definition = registry
                .get(step)
                .unwrap_or_else(|| panic!("`{step}` must be registered"));
            let schema = &definition.args_schema["properties"]["timeout_ms"];
            assert_eq!(
                schema["type"], "integer",
                "`{step}.timeout_ms` must be an integer in the schema: {schema}"
            );
            assert_eq!(
                schema["minimum"], 1,
                "`{step}` must refuse a zero deadline in the schema: {schema}"
            );
            assert_eq!(
                schema["maximum"], MAX_TIMEOUT_MS,
                "`{step}` must bound the deadline in the schema: {schema}"
            );
            let with_deadline = |timeout: u64| {
                let mut value = args.clone();
                value["timeout_ms"] = json!(timeout);
                value
            };
            assert!(
                jsonschema::is_valid(definition.args_schema, &with_deadline(DEFAULT_TIMEOUT_MS)),
                "the schema of `{step}` must accept the documented default"
            );
            assert!(
                !jsonschema::is_valid(definition.args_schema, &with_deadline(0)),
                "the schema of `{step}` must refuse a zero deadline"
            );
            assert!(
                !jsonschema::is_valid(definition.args_schema, &with_deadline(MAX_TIMEOUT_MS + 1)),
                "the schema of `{step}` must refuse an absurd deadline"
            );
        }
    }

    #[test]
    fn launch_needs_a_package_or_an_activity() {
        let message = rejects("android.launch", json!({}));
        assert!(
            message.contains("needs `package` and/or `activity`"),
            "got: {message}"
        );
        assert!(message.contains("invalid arguments"), "got: {message}");
    }

    #[test]
    fn launch_refuses_an_activity_that_names_no_component() {
        let message = rejects("android.launch", json!({"activity": ".Settings"}));
        assert!(message.contains("is not a component"), "got: {message}");
        assert!(
            message.contains("com.example.app/.MainActivity"),
            "got: {message}"
        );
    }

    #[test]
    fn launch_refuses_a_component_that_disagrees_with_the_package() {
        let message = rejects(
            "android.launch",
            json!({"package": "com.example.other", "activity": "com.android.settings/.Settings"}),
        );
        assert!(
            message.contains("names package `com.android.settings`"),
            "got: {message}"
        );
        assert!(message.contains("com.example.other"), "got: {message}");
    }

    #[test]
    fn launch_refuses_an_incomplete_component() {
        let message = rejects(
            "android.launch",
            json!({"activity": "com.android.settings/"}),
        );
        assert!(
            message.contains("must name both the package and the activity"),
            "got: {message}"
        );
    }

    #[test]
    fn a_blank_value_is_refused_for_every_text_argument() {
        for (step, args, expected) in [
            (
                "android.launch",
                json!({"package": "   "}),
                "must not be blank",
            ),
            (
                "android.launch",
                json!({"package": "com.android.settings", "activity": " "}),
                "must not be blank",
            ),
            (
                "android.input_text",
                json!({"text": ""}),
                "must not be empty",
            ),
            (
                "android.screenshot",
                json!({"path": "  "}),
                "must name the PNG file",
            ),
            ("android.dump", json!({"text": "  "}), "must not be blank"),
            (
                "android.dump",
                json!({"resource_id": "  "}),
                "must not be blank",
            ),
            ("android.tap_on", json!({"text": "  "}), "must not be blank"),
            (
                "android.tap",
                json!({"x": 1, "y": 2, "serial": " "}),
                "must not be blank",
            ),
        ] {
            let message = rejects(step, args.clone());
            assert!(
                message.contains(expected),
                "`{step}` must refuse {args} with `{expected}`, got: {message}"
            );
        }
    }

    #[test]
    fn tap_refuses_a_coordinate_that_is_not_an_unsigned_pixel() {
        for args in [
            json!({"x": -1, "y": 0}),
            json!({"x": 0, "y": -5}),
            json!({"x": 1.5, "y": 0}),
            json!({"x": "left", "y": 0}),
            json!({"x": 0}),
        ] {
            let message = rejects("android.tap", args.clone());
            assert!(
                message.contains("invalid arguments"),
                "`android.tap` must refuse {args}, got: {message}"
            );
        }
    }

    #[test]
    fn input_text_validates_by_method_and_accepts_unicode_and_percent_by_default() {
        // Default `auto` accepts Unicode, `%`, newlines, and tabs while refusing NUL/ESC.
        accepts("android.input_text", json!({"text": "生椰拿铁 50%糖"}));
        accepts("android.input_text", json!({"text": "line 1\nline 2\tok"}));
        accepts(
            "android.input_text",
            json!({"text": "瑞幸☕", "method": "adb_keyboard"}),
        );
        accepts(
            "android.input_text",
            json!({"text": "100% 拿铁", "method": "clipboard"}),
        );
        accepts(
            "android.input_text",
            json!({"text": "plain ascii", "method": "input"}),
        );

        let nul = rejects("android.input_text", json!({"text": "a\0b"}));
        assert!(nul.contains("unsupported control character"), "got: {nul}");
        let esc = rejects(
            "android.input_text",
            json!({"text": "a\x1bb", "method": "adb_keyboard"}),
        );
        assert!(esc.contains("unsupported control character"), "got: {esc}");

        // Explicit `method: input` still refuses newline, tab, `%`, and non-ASCII.
        let newline = rejects(
            "android.input_text",
            json!({"text": "a\nb", "method": "input"}),
        );
        assert!(newline.contains("control character"), "got: {newline}");

        let tab = rejects(
            "android.input_text",
            json!({"text": "a\tb", "method": "input"}),
        );
        assert!(tab.contains("control character"), "got: {tab}");

        let percent = rejects(
            "android.input_text",
            json!({"text": "100%", "method": "input"}),
        );
        assert!(percent.contains("literal percent sign"), "got: {percent}");

        let cjk = rejects(
            "android.input_text",
            json!({"text": "生椰拿铁", "method": "input"}),
        );
        assert!(cjk.contains("non-ASCII"), "got: {cjk}");

        let bad_method = rejects(
            "android.input_text",
            json!({"text": "hello", "method": "magic"}),
        );
        assert!(
            bad_method.contains("invalid arguments"),
            "got: {bad_method}"
        );
    }

    #[test]
    fn unicode_input_helpers_classify_transport_ime_clipper_and_redaction() {
        assert!(!needs_unicode_transport("hello world"));
        assert!(!needs_unicode_transport("it's $(ok)"));
        assert!(needs_unicode_transport("生椰拿铁"));
        assert!(needs_unicode_transport("50% sugar"));
        assert!(needs_unicode_transport("line1\nline2"));
        assert!(needs_unicode_transport("col1\tcol2"));

        assert!(is_adb_keyboard_ime("com.android.adbkeyboard/.AdbIME"));
        assert!(is_adb_keyboard_ime(
            "  com.example.ADBKeyboard/.CustomIME\n"
        ));
        assert!(!is_adb_keyboard_ime("null"));
        assert!(!is_adb_keyboard_ime(
            "com.google.android.inputmethod.latin/.LatinIME"
        ));

        let ime_list =
            "com.google.android.inputmethod.latin/.LatinIME\ncom.android.adbkeyboard/.AdbIME\n";
        assert_eq!(
            find_adb_keyboard_in_list(ime_list).as_deref(),
            Some("com.android.adbkeyboard/.AdbIME")
        );
        assert_eq!(
            find_adb_keyboard_in_list("com.google.android.inputmethod.latin/.LatinIME\n"),
            None
        );

        assert!(clipper_broadcast_accepted(
            "Broadcasting: Intent { act=clipper.set }\nBroadcast completed: result=-1, data=\"Text is copied into clipboard.\"\n"
        ));
        assert!(!clipper_broadcast_accepted(
            "Broadcasting: Intent { act=clipper.set }\nBroadcast completed: result=0\n"
        ));
        assert!(!clipper_broadcast_accepted(
            "Error: SecurityException: permission denied\nBroadcast completed: result=-1\n"
        ));

        let b64 = base64_encode("生椰拿铁 50%".as_bytes());
        let scrubbed = scrub_input_error(
            StepError::Execution(format!("failed sending 生椰拿铁 50% ({b64})")),
            "生椰拿铁 50%",
            Some(&b64),
        );
        let msg = scrubbed.message();
        assert!(!msg.contains("生椰拿铁"), "raw text leaked: {msg}");
        assert!(!msg.contains(&b64), "base64 leaked: {msg}");
        assert!(
            msg.contains("<redacted>"),
            "missing redaction marker: {msg}"
        );
    }

    #[test]
    fn dump_takes_one_target_at_most() {
        let message = rejects(
            "android.dump",
            json!({"text": "OK", "resource_id": "app:id/ok"}),
        );
        assert!(message.contains("not both"), "got: {message}");

        let message = rejects("android.dump", json!({"text": "OK", "contains": "O"}));
        assert!(message.contains("not both"), "got: {message}");

        let message = rejects("android.dump", json!({"nth": 0}));
        assert!(
            message.contains("`nth` requires a locator"),
            "got: {message}"
        );

        let message = rejects("android.tap_on", json!({}));
        assert!(
            message.contains("needs `text`, `contains`, `resource_id`, `content_desc` or `class`"),
            "got: {message}"
        );

        let message = rejects(
            "android.tap_on",
            json!({"text": "OK", "resource_id": "app:id/ok"}),
        );
        assert!(message.contains("not both"), "got: {message}");
    }

    #[test]
    fn an_explicit_null_is_refused_even_though_the_field_is_optional() {
        let message = rejects(
            "android.launch",
            json!({"package": "com.android.settings", "serial": null}),
        );
        assert!(
            message.contains("`serial` must not be null"),
            "got: {message}"
        );
    }

    #[test]
    fn a_key_yaml_read_as_a_boolean_is_explained() {
        // `y: 640` in a case file reaches the step as the key `true`, because
        // the case format reads YAML 1.1 scalars.
        let message = rejects("android.tap", json!({"x": 360, "true": 640}));
        assert!(
            message.contains("read as the boolean `true`"),
            "got: {message}"
        );
        assert!(message.contains("quote it"), "got: {message}");
        assert!(message.contains("\"y\": 640"), "got: {message}");
    }

    #[test]
    fn the_emitted_schema_refuses_null_for_every_optional_string() {
        let registry = registry();
        for (step, fields) in [
            ("android.launch", vec!["package", "activity", "serial"]),
            ("android.tap", vec!["serial"]),
            ("android.input_text", vec!["serial"]),
            ("android.screenshot", vec!["serial"]),
            (
                "android.dump",
                vec![
                    "text",
                    "contains",
                    "resource_id",
                    "content_desc",
                    "class",
                    "serial",
                ],
            ),
            (
                "android.tap_on",
                vec![
                    "text",
                    "contains",
                    "resource_id",
                    "content_desc",
                    "class",
                    "serial",
                ],
            ),
            ("android.swipe", vec!["serial"]),
            ("android.press", vec!["serial"]),
            (
                "android.read",
                vec![
                    "text",
                    "contains",
                    "resource_id",
                    "content_desc",
                    "class",
                    "serial",
                ],
            ),
            (
                "android.wait",
                vec![
                    "text",
                    "contains",
                    "resource_id",
                    "content_desc",
                    "class",
                    "serial",
                ],
            ),
        ] {
            let definition = registry
                .get(step)
                .unwrap_or_else(|| panic!("`{step}` must be registered"));
            for field in fields {
                assert_eq!(
                    definition.args_schema["properties"][field]["type"], "string",
                    "`{step}.{field}` must be a string in the schema: {}",
                    definition.args_schema
                );
                let mut args = json!({});
                args[field] = Value::Null;
                assert!(
                    !jsonschema::is_valid(definition.args_schema, &args),
                    "the schema of `{step}` must refuse a null `{field}`"
                );
            }
        }
    }

    #[test]
    fn the_steps_validate_inside_an_interactive_session_too() {
        let registry = registry();
        assert!(
            registry
                .validate_for_session("android.tap", &json!({"x": 1, "y": 2}))
                .is_ok()
        );
        assert!(
            registry
                .validate_for_session("android.tap", &json!({"x": -1, "y": 2}))
                .is_err()
        );
        for step in ["android.tap_on", "android.read", "android.wait"] {
            assert!(
                registry
                    .validate_for_session(step, &json!({"ref": "e1"}))
                    .is_ok(),
                "`{step}` must accept `ref` inside an interactive session"
            );
            let def = registry.get(step).expect("step must be registered");
            assert!(
                def.validate(&json!({"ref": "e1"})).is_err(),
                "`{step}` must refuse `ref` in static case validation"
            );
        }
    }

    #[test]
    fn android_session_detach_and_reattach_preserves_refs_and_viewport() {
        let adb = Adb::from_arguments("android.launch", None, DEFAULT_TIMEOUT_MS);
        let mut session = AndroidSession::new(adb);
        session.viewport = Some((1220, 2712));
        session.refs = vec![SnapshotRefEntry {
            ref_id: "e1".to_string(),
            locator: json!({ "content_desc": "Clear" }),
            fragile: false,
            bounds: dump::Bounds {
                left: 87,
                top: 1488,
                right: 324,
                bottom: 1679,
            },
        }];
        let handle = session
            .detach()
            .expect("detach must succeed")
            .expect("android session must be detachable");
        let mut reattached = reattach_session(&handle).expect("reattach must succeed");
        let synth = reattached
            .synthesize_ref("e1")
            .expect("synthesize_ref must succeed")
            .expect("e1 must survive detach/reattach");
        assert_eq!(synth.locator, json!({ "content_desc": "Clear" }));
        assert!(!synth.fragile);
    }

    #[test]
    fn only_the_dump_step_may_be_retried() {
        let registry = registry();
        let allows = |name: &str| {
            let definition = registry.get(name).expect("the step must be registered");
            definition.check_retry(&json!({})).is_ok()
        };
        for name in ["android.dump", "android.read", "android.wait"] {
            assert!(allows(name), "`{name}` is read-only and may retry");
        }
        for name in [
            "android.launch",
            "android.tap",
            "android.input_text",
            "android.screenshot",
            "android.tap_on",
            "android.swipe",
            "android.press",
        ] {
            assert!(!allows(name), "`{name}` changes state and must not retry");
        }
    }

    #[test]
    fn input_text_quotes_for_the_device_shell_and_spells_spaces_as_percent_s() {
        assert_eq!(escape_input_text("hello world"), "'hello%sworld'");
        assert_eq!(escape_input_text("it's"), "'it'\\''s'");
        assert_eq!(escape_input_text("a;b"), "'a;b'");
        assert_eq!(escape_input_text("$(rm -rf /)"), "'$(rm%s-rf%s/)'");
        assert_eq!(escape_input_text("plain"), "'plain'");
    }

    #[test]
    fn every_dump_writes_a_file_no_other_step_can_share() {
        let first = remote_dump_path();
        let second = remote_dump_path();
        assert_ne!(first, second);
        assert!(
            first.starts_with("/data/local/tmp/da-dump-"),
            "got: {first}"
        );
        assert!(first.ends_with(".xml"), "got: {first}");
    }

    #[test]
    fn a_screenshot_path_resolves_against_the_case_directory() {
        let mut sessions = Sessions::new();
        sessions.set_base_directory("cases/shop");
        assert_eq!(
            resolve_path("screens/a.png", &sessions),
            PathBuf::from("cases/shop/screens/a.png")
        );
        assert_eq!(
            resolve_path("/tmp/a.png", &sessions),
            PathBuf::from("/tmp/a.png")
        );
    }

    #[test]
    fn a_screenshot_is_written_into_a_directory_that_did_not_exist() {
        let dir = std::env::temp_dir().join(format!("da-android-write-{}", std::process::id()));
        let path = dir.join("screens").join("shot.png");
        write_bytes(&path, PNG_SIGNATURE)
            .expect("the screenshot must be written even when its directory is new");
        assert_eq!(
            std::fs::read(&path).expect("the screenshot must be readable"),
            PNG_SIGNATURE
        );
        std::fs::remove_dir_all(&dir).expect("the test directory must be removable");
    }

    #[test]
    fn evidence_belongs_beside_the_case_and_no_two_failures_share_it() {
        let mut sessions = Sessions::new();
        sessions.set_base_directory("cases/shop");

        let (first_png, first_xml) = evidence_paths("android.dump", &sessions);
        let (second_png, second_xml) = evidence_paths("android.dump", &sessions);

        assert_eq!(
            first_png.parent(),
            Some(Path::new("cases/shop")),
            "evidence belongs in the case directory: {}",
            first_png.display()
        );
        assert_eq!(
            first_xml,
            first_png.with_extension("xml"),
            "the two files of one failure share one name"
        );
        assert_ne!(first_png, second_png, "two failures must not overwrite");
        assert_ne!(first_xml, second_xml, "two failures must not overwrite");
        assert_eq!(
            first_png.extension().and_then(|part| part.to_str()),
            Some("png")
        );
        assert_eq!(
            first_xml.extension().and_then(|part| part.to_str()),
            Some("xml")
        );
        assert!(
            first_png
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains("android.dump")),
            "the step must be in the file name: {}",
            first_png.display()
        );
    }

    #[test]
    fn new_tier1_steps_accept_documented_arguments_and_refuse_bad_ones() {
        accepts(
            "android.swipe",
            json!({"from_x": 600, "from_y": 1800, "to_x": 600, "to_y": 900, "duration_ms": 250}),
        );
        accepts("android.press", json!({"key": "back"}));
        accepts("android.press", json!({"key": "KEYCODE_HOME"}));
        accepts("android.press", json!({"key": "4"}));
        accepts("android.read", json!({"content_desc": "Clear"}));
        accepts("android.wait", json!({"ms": 200}));
        accepts(
            "android.wait",
            json!({"content_desc": "Search", "state": "present", "poll_ms": 250}),
        );
        accepts("android.tap_on", json!({"content_desc": "Clear"}));
        accepts("android.tap_on", json!({"contains": "Studio Pro"}));
        accepts("android.tap_on", json!({"class": "EditText", "nth": 0}));
        accepts(
            "android.tap_on",
            json!({"text": "Add to Cart", "class": "Button", "nth": 1}),
        );
        accepts("android.dump", json!({"content_desc": "Clear"}));
        accepts("android.read", json!({"contains": "$149", "nth": 0}));
        accepts(
            "android.wait",
            json!({"class": "Button", "text": "Search", "nth": 0}),
        );

        let bad_nth = rejects("android.tap_on", json!({"nth": 0}));
        assert!(bad_nth.contains("invalid arguments"), "got: {bad_nth}");

        let bad_wait_nth = rejects("android.wait", json!({"ms": 100, "nth": 0}));
        assert!(
            bad_wait_nth.contains("invalid arguments"),
            "got: {bad_wait_nth}"
        );

        let bad_key = rejects("android.press", json!({"key": "back; rm -rf /"}));
        assert!(bad_key.contains("unknown Android key"), "got: {bad_key}");

        let bad_wait = rejects("android.wait", json!({"ms": 100, "text": "OK"}));
        assert!(bad_wait.contains("invalid arguments"), "got: {bad_wait}");

        let bad_wait_state = rejects("android.wait", json!({"ms": 100, "state": "gone"}));
        assert!(
            bad_wait_state.contains("invalid arguments"),
            "got: {bad_wait_state}"
        );

        let bad_read = rejects("android.read", json!({}));
        assert!(bad_read.contains("invalid arguments"), "got: {bad_read}");

        let bad_swipe = rejects(
            "android.swipe",
            json!({"from_x": 10, "from_y": 20, "to_x": 30, "to_y": 40, "duration_ms": 0}),
        );
        assert!(bad_swipe.contains("`duration_ms`"), "got: {bad_swipe}");
    }

    #[test]
    fn lifecycle_devices_forward_and_long_press_validation() {
        accepts("android.devices", json!({}));
        accepts("android.devices", json!({"state": "device"}));
        accepts("android.stop", json!({"package": "com.android.settings"}));
        accepts(
            "android.clear",
            json!({"package": "com.example.app", "confirm": true}),
        );
        accepts(
            "android.forward",
            json!({"local": "tcp:8080", "remote": "tcp:8080"}),
        );
        accepts(
            "android.forward",
            json!({"local": "tcp:8080", "remote": "tcp:8080", "reverse": true}),
        );
        accepts(
            "android.forward",
            json!({"local": "tcp:8080", "remove": true}),
        );
        accepts(
            "android.forward",
            json!({"remote": "tcp:8080", "reverse": true, "remove": true}),
        );
        accepts(
            "android.long_press",
            json!({"x": 100, "y": 200, "duration_ms": 900}),
        );
        accepts(
            "android.long_press",
            json!({"text": "Delete", "duration_ms": 1200}),
        );
        accepts("android.long_press", json!({"class": "TextView", "nth": 0}));
        accepts(
            "android.screenshot",
            json!({"path": "shot.png", "mask_passwords": false}),
        );

        let clear_no_confirm = rejects("android.clear", json!({"package": "com.example.app"}));
        assert!(
            clear_no_confirm.contains("confirm: true"),
            "got: {clear_no_confirm}"
        );
        let clear_false = rejects(
            "android.clear",
            json!({"package": "com.example.app", "confirm": false}),
        );
        assert!(clear_false.contains("confirm: true"), "got: {clear_false}");

        let bad_pkg = rejects("android.stop", json!({"package": "--flag"}));
        assert!(bad_pkg.contains("package"), "got: {bad_pkg}");

        let bad_fwd_flag = rejects(
            "android.forward",
            json!({"local": "--remove-all", "remote": "tcp:80"}),
        );
        assert!(bad_fwd_flag.contains("socket spec"), "got: {bad_fwd_flag}");

        let bad_fwd_missing = rejects("android.forward", json!({"local": "tcp:8080"}));
        assert!(
            bad_fwd_missing.contains("both `local` and `remote`"),
            "got: {bad_fwd_missing}"
        );

        let bad_lp_mixed = rejects("android.long_press", json!({"x": 10, "y": 20, "text": "A"}));
        assert!(bad_lp_mixed.contains("not both"), "got: {bad_lp_mixed}");

        let bad_lp_half = rejects("android.long_press", json!({"x": 10}));
        assert!(
            bad_lp_half.contains("both `x` and `y`"),
            "got: {bad_lp_half}"
        );

        let bad_lp_dur = rejects(
            "android.long_press",
            json!({"x": 10, "y": 20, "duration_ms": 50}),
        );
        assert!(bad_lp_dur.contains("`duration_ms`"), "got: {bad_lp_dur}");

        assert!(validate_long_press_session(&json!({"ref": "e1", "duration_ms": 900})).is_ok());
        assert!(validate_long_press_session(&json!({"ref": "   "})).is_err());
    }
}
