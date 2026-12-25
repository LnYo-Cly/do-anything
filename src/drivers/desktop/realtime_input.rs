//! Real-time desktop input primitives and cooperative `CancelToken` interruption.
//!
//! Adds split press/release actions (`desktop.mouse_down`, `desktop.mouse_up`,
//! `desktop.key_down`, `desktop.key_up`), multi-point smooth pointer trajectories
//! (`desktop.move_path`), and millisecond-granularity cancellation checks for
//! long-running desktop gestures (`drag`, `wait`, `move_path`).

use std::thread;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::registry::{
    Registry, StepDefinition, StepError, disallow_retry, no_lint_warnings,
};
use crate::core::runner::CancelToken;
use crate::core::session::Sessions;

use super::{
    DEFAULT_DRAG_DURATION_MS, DEFAULT_STEP_TIMEOUT_MS, DesktopPoint, DesktopSession, DragButton,
    MAX_DRAG_DURATION_MS, active_backend, check_timeout, parse_args, parse_validate, schema_value,
};

fn check_point(pt: &DesktopPoint) -> Result<(), String> {
    if pt.x < 0 || pt.y < 0 {
        return Err("invalid arguments: coordinates `x` and `y` must be >= 0".to_string());
    }
    if let Some(win) = pt.window
        && (win.width == 0 || win.height == 0)
    {
        return Err(
            "invalid arguments: `window.width` and `window.height` must be >= 1".to_string(),
        );
    }
    Ok(())
}

/// Default number of interpolated pointer steps per path segment.
pub const DEFAULT_PATH_STEPS_PER_SEGMENT: u32 = 8;
/// Maximum number of interpolated pointer steps per path segment.
pub const MAX_PATH_STEPS_PER_SEGMENT: u32 = 100;
/// Maximum number of waypoints accepted by `desktop.move_path`.
pub const MAX_PATH_WAYPOINTS: usize = 256;
/// Maximum sleep slice used when checking a [`CancelToken`], ensuring
/// sub-15ms interruption responsiveness.
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(10);

fn default_step_timeout_ms() -> u64 {
    DEFAULT_STEP_TIMEOUT_MS
}

fn default_path_steps_per_segment() -> u32 {
    DEFAULT_PATH_STEPS_PER_SEGMENT
}

fn default_path_duration_ms() -> u64 {
    DEFAULT_DRAG_DURATION_MS
}

fn default_true() -> bool {
    true
}

/// Checks whether cooperative cancellation has been requested for `action`.
pub(crate) fn check_cancelled(cancel: Option<&CancelToken>, action: &str) -> Result<(), StepError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(StepError::Execution(format!(
            "{action} interrupted by cancellation"
        )));
    }
    Ok(())
}

/// Sleeps up to `duration` in short slices, aborting promptly when `cancel` fires.
pub(crate) fn sleep_cancellable(
    duration: Duration,
    cancel: Option<&CancelToken>,
    action: &str,
) -> Result<(), StepError> {
    check_cancelled(cancel, action)?;
    if duration.is_zero() {
        return Ok(());
    }
    let Some(token) = cancel else {
        thread::sleep(duration);
        return Ok(());
    };
    let deadline = Instant::now() + duration;
    loop {
        if token.is_cancelled() {
            return Err(StepError::Execution(format!(
                "{action} interrupted by cancellation"
            )));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        thread::sleep((deadline - now).min(CANCEL_POLL_SLICE));
    }
}

/// Interpolates `steps` intermediate points from `from` to `to`, ending exactly at `to`.
#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
pub(super) fn interpolate_drag_points(
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
) -> Vec<(i32, i32)> {
    let count = steps.max(1);
    let mut out = Vec::with_capacity(count as usize);
    for idx in 1..=count {
        if idx == count {
            out.push(to);
        } else {
            let t = f64::from(idx) / f64::from(count);
            let x = (f64::from(from.0) + f64::from(to.0 - from.0) * t).round() as i32;
            let y = (f64::from(from.1) + f64::from(to.1 - from.1) * t).round() as i32;
            out.push((x, y));
        }
    }
    out
}

/// Computes per-step sleep interval for a drag or path gesture across `steps` segments.
#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
pub(super) fn drag_step_delay(duration_ms: u64, steps: u32) -> Duration {
    if duration_ms == 0 {
        return Duration::ZERO;
    }
    let count = u64::from(steps.max(1));
    Duration::from_micros(duration_ms.saturating_mul(1_000) / count)
}

/// Interpolates a multi-point pointer trajectory using either centripetal-safe
/// Catmull-Rom splines (`smooth == true`) or piecewise linear segments (`smooth == false`).
///
/// Always starts at `points[0]` and ends at the last waypoint.
pub(crate) fn interpolate_path_points(
    points: &[(i32, i32)],
    steps_per_segment: u32,
    smooth: bool,
) -> Vec<(i32, i32)> {
    if points.is_empty() {
        return Vec::new();
    }
    if points.len() == 1 {
        return vec![points[0]];
    }
    let steps = steps_per_segment.max(1);
    let segments = points.len() - 1;
    let mut out = Vec::with_capacity(1 + segments * steps as usize);
    out.push(points[0]);

    for seg in 0..segments {
        let p0 = if seg == 0 { points[0] } else { points[seg - 1] };
        let p1 = points[seg];
        let p2 = points[seg + 1];
        let p3 = if seg + 2 < points.len() {
            points[seg + 2]
        } else {
            points[seg + 1]
        };

        for idx in 1..=steps {
            if idx == steps {
                out.push(p2);
            } else {
                let t = f64::from(idx) / f64::from(steps);
                let (x, y) = if smooth && points.len() >= 3 {
                    (
                        catmull_rom(
                            f64::from(p0.0),
                            f64::from(p1.0),
                            f64::from(p2.0),
                            f64::from(p3.0),
                            t,
                        )
                        .round() as i32,
                        catmull_rom(
                            f64::from(p0.1),
                            f64::from(p1.1),
                            f64::from(p2.1),
                            f64::from(p3.1),
                            t,
                        )
                        .round() as i32,
                    )
                } else {
                    (
                        (f64::from(p1.0) + f64::from(p2.0 - p1.0) * t).round() as i32,
                        (f64::from(p1.1) + f64::from(p2.1 - p1.1) * t).round() as i32,
                    )
                };
                out.push((x, y));
            }
        }
    }
    out
}

fn catmull_rom(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

/// Modifier keys supported by split `desktop.key_down` / `desktop.key_up`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldModifier {
    Ctrl,
    RCtrl,
    Alt,
    RAlt,
    Shift,
    RShift,
    Meta,
    RMeta,
}

/// Non-modifier keys supported by split `desktop.key_down` / `desktop.key_up`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldMainKey {
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Insert,
    Space,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    PrintScreen,
    CapsLock,
    Pause,
    F(u8),
    Char(char),
}

/// Parsed single key target for `desktop.key_down` and `desktop.key_up`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SingleKey {
    Modifier(HoldModifier),
    Main(HoldMainKey),
}

/// Parses a single key name (modifier, named key, function key `F1`..`F24`, or single
/// printable character). Rejects chord expressions such as `Ctrl+S`.
pub fn parse_single_key(raw: &str) -> Result<SingleKey, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid arguments: `key` must not be empty".to_string());
    }
    if trimmed.len() > 1 && trimmed.contains('+') {
        return Err(format!(
            "invalid arguments: `key` `{raw}` must name a single key, not a chord; use `desktop.press` for chords or call `desktop.key_down` once per key"
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    let parsed = match lower.as_str() {
        "ctrl" | "control" | "lctrl" => SingleKey::Modifier(HoldModifier::Ctrl),
        "rctrl" | "rcontrol" => SingleKey::Modifier(HoldModifier::RCtrl),
        "alt" | "option" | "opt" | "lalt" => SingleKey::Modifier(HoldModifier::Alt),
        "ralt" | "roption" => SingleKey::Modifier(HoldModifier::RAlt),
        "shift" | "lshift" => SingleKey::Modifier(HoldModifier::Shift),
        "rshift" => SingleKey::Modifier(HoldModifier::RShift),
        "meta" | "win" | "windows" | "cmd" | "command" | "super" | "lmeta" => {
            SingleKey::Modifier(HoldModifier::Meta)
        }
        "rmeta" | "rwin" | "rcommand" => SingleKey::Modifier(HoldModifier::RMeta),
        "enter" | "return" => SingleKey::Main(HoldMainKey::Enter),
        "tab" => SingleKey::Main(HoldMainKey::Tab),
        "esc" | "escape" => SingleKey::Main(HoldMainKey::Escape),
        "backspace" | "bksp" => SingleKey::Main(HoldMainKey::Backspace),
        "delete" | "del" => SingleKey::Main(HoldMainKey::Delete),
        "insert" | "ins" => SingleKey::Main(HoldMainKey::Insert),
        "space" | "spacebar" => SingleKey::Main(HoldMainKey::Space),
        "home" => SingleKey::Main(HoldMainKey::Home),
        "end" => SingleKey::Main(HoldMainKey::End),
        "pageup" | "pgup" => SingleKey::Main(HoldMainKey::PageUp),
        "pagedown" | "pgdn" => SingleKey::Main(HoldMainKey::PageDown),
        "up" | "arrowup" => SingleKey::Main(HoldMainKey::Up),
        "down" | "arrowdown" => SingleKey::Main(HoldMainKey::Down),
        "left" | "arrowleft" => SingleKey::Main(HoldMainKey::Left),
        "right" | "arrowright" => SingleKey::Main(HoldMainKey::Right),
        "printscreen" | "prtsc" => SingleKey::Main(HoldMainKey::PrintScreen),
        "capslock" => SingleKey::Main(HoldMainKey::CapsLock),
        "pause" => SingleKey::Main(HoldMainKey::Pause),
        other => {
            if let Some(num) = other
                .strip_prefix('f')
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|&n| (1..=24).contains(&n))
            {
                SingleKey::Main(HoldMainKey::F(num))
            } else {
                let mut chars = trimmed.chars();
                let Some(ch) = chars.next() else {
                    return Err("invalid arguments: `key` must not be empty".to_string());
                };
                if chars.next().is_some() || ch.is_control() {
                    return Err(format!(
                        "invalid arguments: unknown single key `{raw}`; expected a named key (e.g. `Shift`, `Ctrl`, `Enter`, `Escape`, `Space`, `Up`, `F1`..`F24`) or a single printable character"
                    ));
                }
                SingleKey::Main(HoldMainKey::Char(ch))
            }
        }
    };
    Ok(parsed)
}

/// Arguments of `desktop.mouse_down` and `desktop.mouse_up`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MouseButtonArgs {
    /// Optional window/screen-relative coordinate to move to before pressing or releasing.
    #[serde(default)]
    pub at: Option<DesktopPoint>,
    /// Mouse button to press or release. Defaults to `left`.
    #[serde(default)]
    pub button: DragButton,
    /// Step timeout in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_step_timeout_ms")]
    pub timeout_ms: u64,
}

/// Arguments of `desktop.key_down` and `desktop.key_up`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyHoldArgs {
    /// Single key name (e.g. `Shift`, `Ctrl`, `a`, `Space`, `Enter`, `Up`, `F5`).
    #[schemars(extend("minLength" = 1))]
    pub key: String,
    /// Step timeout in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_step_timeout_ms")]
    pub timeout_ms: u64,
}

/// Arguments of `desktop.move_path`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MovePathArgs {
    /// Ordered waypoints in window/screen-relative pixels (at least 2, at most 256).
    #[schemars(extend("minItems" = 2, "maxItems" = 256))]
    pub points: Vec<DesktopPoint>,
    /// Number of interpolated pointer steps per segment (`1..=100`). Defaults to 8.
    #[schemars(extend("minimum" = 1, "maximum" = 100))]
    #[serde(default = "default_path_steps_per_segment")]
    pub steps_per_segment: u32,
    /// Total path traversal duration in milliseconds (`0..=30000`). Defaults to 200.
    #[schemars(extend("minimum" = 0, "maximum" = 30000))]
    #[serde(default = "default_path_duration_ms")]
    pub duration_ms: u64,
    /// Smooth the path with Catmull-Rom splines when 3+ waypoints are given. Defaults to true.
    #[serde(default = "default_true")]
    pub smooth: bool,
    /// Step timeout in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_step_timeout_ms")]
    pub timeout_ms: u64,
}

fn validate_mouse_button(args: &Value) -> Result<(), String> {
    let parsed: MouseButtonArgs = parse_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    if let Some(at) = &parsed.at {
        check_point(at)?;
    }
    Ok(())
}

fn validate_key_hold(args: &Value) -> Result<(), String> {
    let parsed: KeyHoldArgs = parse_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    parse_single_key(&parsed.key)?;
    Ok(())
}

fn validate_move_path(args: &Value) -> Result<(), String> {
    let parsed: MovePathArgs = parse_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    if parsed.points.len() < 2 {
        return Err(
            "invalid arguments: `desktop.move_path` requires at least 2 points in `points`"
                .to_string(),
        );
    }
    if parsed.points.len() > MAX_PATH_WAYPOINTS {
        return Err(format!(
            "invalid arguments: `desktop.move_path` accepts at most {MAX_PATH_WAYPOINTS} waypoints"
        ));
    }
    for pt in &parsed.points {
        check_point(pt)?;
    }
    if parsed.steps_per_segment == 0 || parsed.steps_per_segment > MAX_PATH_STEPS_PER_SEGMENT {
        return Err(format!(
            "invalid arguments: `steps_per_segment` must be between 1 and {MAX_PATH_STEPS_PER_SEGMENT}"
        ));
    }
    if parsed.duration_ms > MAX_DRAG_DURATION_MS {
        return Err(format!(
            "invalid arguments: `duration_ms` must be at most {MAX_DRAG_DURATION_MS}"
        ));
    }
    Ok(())
}

fn run_mouse_down(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    validate_mouse_button(args).map_err(StepError::InvalidArguments)?;
    let parsed: MouseButtonArgs = parse_args(args)?;
    let (_, session) = active_backend(sessions)?;
    session.mouse_down(parsed.at.as_ref(), parsed.button, parsed.timeout_ms)
}

fn run_mouse_up(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    validate_mouse_button(args).map_err(StepError::InvalidArguments)?;
    let parsed: MouseButtonArgs = parse_args(args)?;
    let (_, session) = active_backend(sessions)?;
    session.mouse_up(parsed.at.as_ref(), parsed.button, parsed.timeout_ms)
}

fn run_key_down(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    validate_key_hold(args).map_err(StepError::InvalidArguments)?;
    let parsed: KeyHoldArgs = parse_args(args)?;
    let (_, session) = active_backend(sessions)?;
    session.key_down(&parsed.key, parsed.timeout_ms)
}

fn run_key_up(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    validate_key_hold(args).map_err(StepError::InvalidArguments)?;
    let parsed: KeyHoldArgs = parse_args(args)?;
    let (_, session) = active_backend(sessions)?;
    session.key_up(&parsed.key, parsed.timeout_ms)
}

fn run_move_path(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    validate_move_path(args).map_err(StepError::InvalidArguments)?;
    let parsed: MovePathArgs = parse_args(args)?;
    let (_, session) = active_backend(sessions)?;
    session.move_path(
        &parsed.points,
        parsed.steps_per_segment,
        parsed.duration_ms,
        parsed.smooth,
        parsed.timeout_ms,
    )
}

impl DesktopSession {
    /// Attaches or clears a cooperative [`CancelToken`] checked by long-running
    /// desktop actions (`drag`, `wait`, `move_path`).
    pub fn set_cancel_token(&mut self, cancel: Option<CancelToken>) {
        self.cancel = cancel;
    }

    /// Returns the cooperative [`CancelToken`] currently bound to this session, if any.
    pub fn cancel_token(&self) -> Option<&CancelToken> {
        self.cancel.as_ref()
    }

    /// Presses and holds a mouse button, optionally moving to `at` first.
    pub fn mouse_down(
        &mut self,
        at: Option<&DesktopPoint>,
        button: DragButton,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.override_target_bounds = None;
        self.active_mut()?.mouse_down(at, button, timeout_ms)
    }

    /// Releases a mouse button, optionally moving to `at` first.
    pub fn mouse_up(
        &mut self,
        at: Option<&DesktopPoint>,
        button: DragButton,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.override_target_bounds = None;
        self.active_mut()?.mouse_up(at, button, timeout_ms)
    }

    /// Presses and holds a single key until [`Self::key_up`] is called.
    pub fn key_down(&mut self, key: &str, timeout_ms: u64) -> Result<Value, StepError> {
        let parsed = parse_single_key(key).map_err(StepError::InvalidArguments)?;
        self.override_target_bounds = None;
        self.active_mut()?.key_down(&parsed, key, timeout_ms)
    }

    /// Releases a previously held single key.
    pub fn key_up(&mut self, key: &str, timeout_ms: u64) -> Result<Value, StepError> {
        let parsed = parse_single_key(key).map_err(StepError::InvalidArguments)?;
        self.override_target_bounds = None;
        self.active_mut()?.key_up(&parsed, key, timeout_ms)
    }

    /// Moves the pointer smoothly along `points`, aborting promptly if the
    /// session's [`CancelToken`] is triggered.
    pub fn move_path(
        &mut self,
        points: &[DesktopPoint],
        steps_per_segment: u32,
        duration_ms: u64,
        smooth: bool,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.override_target_bounds = None;
        let cancel = self.cancel.clone();
        self.active_mut()?.move_path(
            points,
            steps_per_segment,
            duration_ms,
            smooth,
            timeout_ms,
            cancel.as_ref(),
        )
    }
}

/// Registers the split real-time desktop input steps into `registry`.
pub(super) fn register_steps(registry: &mut Registry) -> Result<(), String> {
    for definition in [
        StepDefinition {
            name: "desktop.mouse_down",
            description: "Press and hold a mouse button at the current pointer position or explicit window/screen coordinates.",
            args_schema: schema_value::<MouseButtonArgs>()?,
            validate: validate_mouse_button,
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: run_mouse_down,
        },
        StepDefinition {
            name: "desktop.mouse_up",
            description: "Release a mouse button at the current pointer position or explicit window/screen coordinates.",
            args_schema: schema_value::<MouseButtonArgs>()?,
            validate: validate_mouse_button,
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: run_mouse_up,
        },
        StepDefinition {
            name: "desktop.key_down",
            description: "Press and hold a single keyboard key until a matching `desktop.key_up` releases it.",
            args_schema: schema_value::<KeyHoldArgs>()?,
            validate: validate_key_hold,
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: run_key_down,
        },
        StepDefinition {
            name: "desktop.key_up",
            description: "Release a single keyboard key previously held with `desktop.key_down`.",
            args_schema: schema_value::<KeyHoldArgs>()?,
            validate: validate_key_hold,
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: run_key_up,
        },
        StepDefinition {
            name: "desktop.move_path",
            description: "Move the pointer along an ordered multi-point trajectory with optional Catmull-Rom smoothing and cooperative cancellation.",
            args_schema: schema_value::<MovePathArgs>()?,
            validate: validate_move_path,
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: run_move_path,
        },
    ] {
        registry.register(definition)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_single_key_accepts_modifiers_named_function_and_char() {
        assert_eq!(
            parse_single_key("Shift").expect("shift"),
            SingleKey::Modifier(HoldModifier::Shift)
        );
        assert_eq!(
            parse_single_key("rctrl").expect("rctrl"),
            SingleKey::Modifier(HoldModifier::RCtrl)
        );
        assert_eq!(
            parse_single_key("Cmd").expect("cmd"),
            SingleKey::Modifier(HoldModifier::Meta)
        );
        assert_eq!(
            parse_single_key("Enter").expect("enter"),
            SingleKey::Main(HoldMainKey::Enter)
        );
        assert_eq!(
            parse_single_key("F12").expect("f12"),
            SingleKey::Main(HoldMainKey::F(12))
        );
        assert_eq!(
            parse_single_key("a").expect("char a"),
            SingleKey::Main(HoldMainKey::Char('a'))
        );
        assert_eq!(
            parse_single_key("+").expect("plus char"),
            SingleKey::Main(HoldMainKey::Char('+'))
        );
    }

    #[test]
    fn parse_single_key_rejects_empty_chords_and_unknown_names() {
        assert!(parse_single_key("   ").is_err());
        assert!(parse_single_key("Ctrl+S").is_err());
        assert!(parse_single_key("F25").is_err());
        assert!(parse_single_key("NotAKey").is_err());
        assert!(parse_single_key("\n").is_err());
    }

    #[test]
    fn interpolate_path_points_linear_and_catmull_rom_hit_waypoints() {
        let linear = interpolate_path_points(&[(0, 0), (100, 50)], 4, false);
        assert_eq!(linear.len(), 5);
        assert_eq!(linear.first(), Some(&(0, 0)));
        assert_eq!(linear.last(), Some(&(100, 50)));
        assert_eq!(linear[2], (50, 25));

        let smooth = interpolate_path_points(&[(0, 0), (50, 100), (100, 0)], 4, true);
        assert_eq!(smooth.len(), 9);
        assert_eq!(smooth.first(), Some(&(0, 0)));
        assert_eq!(smooth[4], (50, 100));
        assert_eq!(smooth.last(), Some(&(100, 0)));
    }

    #[test]
    fn sleep_cancellable_aborts_promptly_when_token_fires() {
        let token = CancelToken::new();
        token.cancel();
        let err = sleep_cancellable(Duration::from_secs(5), Some(&token), "desktop.drag")
            .expect_err("pre-cancelled token must abort immediately");
        assert!(err.message().contains("interrupted by cancellation"));

        let delayed = CancelToken::new();
        let stopper = delayed.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            stopper.cancel();
        });
        let started = Instant::now();
        let err = sleep_cancellable(Duration::from_secs(5), Some(&delayed), "desktop.move_path")
            .expect_err("delayed cancellation must abort sleep");
        let _ = handle.join();
        assert!(err.message().contains("interrupted by cancellation"));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellable sleep took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn validate_realtime_step_arguments() {
        assert!(validate_mouse_button(&json!({})).is_ok());
        assert!(
            validate_mouse_button(&json!({ "at": { "x": 10, "y": 20 }, "button": "right" }))
                .is_ok()
        );
        assert!(validate_mouse_button(&json!({ "at": { "x": -1, "y": 20 } })).is_err());

        assert!(validate_key_hold(&json!({ "key": "Shift" })).is_ok());
        assert!(validate_key_hold(&json!({ "key": "Ctrl+C" })).is_err());

        assert!(
            validate_move_path(&json!({
                "points": [{ "x": 0, "y": 0 }, { "x": 10, "y": 20 }],
                "steps_per_segment": 4,
                "duration_ms": 100
            }))
            .is_ok()
        );
        assert!(validate_move_path(&json!({ "points": [{ "x": 0, "y": 0 }] })).is_err());
        assert!(
            validate_move_path(&json!({
                "points": [{ "x": 0, "y": 0 }, { "x": 10, "y": 20 }],
                "steps_per_segment": 0
            }))
            .is_err()
        );
    }
}
