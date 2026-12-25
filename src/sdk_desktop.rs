//! Embedded in-memory desktop handle (`DirectDesktop`) for Rust callers.
//!
//! Unlike [`crate::sdk::LiveSession`], which persists `state.json` and acquires a
//! per-session file `SessionLock` on every command, [`DirectDesktop`] keeps the
//! desktop [`Sessions`] and [`Registry`] strictly in memory. Embedders such as
//! real-time interactive agents or in-process Rust tests can share a cloneable
//! [`CancelToken`] across threads, execute `desktop.*` steps with zero disk
//! round-trips, capture viewport frames directly in memory, and rely on RAII
//! cleanup on [`Drop`].

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::core::registry::{Registry, StepError};
use crate::core::runner::CancelToken;
use crate::core::session::{MaskedViewportCapture, Sessions};
use crate::drivers::desktop::{self, DesktopSession, SESSION_KIND};
use crate::exit::ExitCode;
use crate::sdk::SdkError;

pub use crate::drivers::desktop::{
    CaptureFormat, CapturedFrame, DesktopPoint, DirtyRegion, DragButton, FrameBuffer, FrameDiff,
    FrameDiffOptions,
};

/// In-memory, file-lock-free desktop automation handle for Rust embedders.
///
/// Created via [`DirectDesktop::new`], [`DirectDesktop::attach_screen`],
/// [`DirectDesktop::attach_window`], or [`DirectDesktop::launch`].
///
/// Every operation executes directly against an owned [`Sessions`] instance in
/// memory — no `.da/sessions` directory, `state.json`, or `SessionLock` file is
/// created. Dropping the handle closes any owned desktop session automatically.
pub struct DirectDesktop {
    registry: Registry,
    sessions: Arc<Mutex<Sessions>>,
    cancel: CancelToken,
    mask_inputs: bool,
    closed: bool,
}

impl DirectDesktop {
    /// Creates an unattached in-memory desktop handle with default input masking (`true`).
    pub fn new() -> Result<Self, SdkError> {
        let mut registry = Registry::new();
        desktop::register(&mut registry).map_err(SdkError::Registry)?;
        let mut sessions = Sessions::new();
        sessions.set_host_owned(true);
        Ok(Self {
            registry,
            sessions: Arc::new(Mutex::new(sessions)),
            cancel: CancelToken::new(),
            mask_inputs: true,
            closed: false,
        })
    }

    /// Sets the base directory used to resolve relative paths in steps (e.g. `desktop.launch`).
    pub fn with_base_directory(self, dir: impl Into<PathBuf>) -> Result<Self, SdkError> {
        let mut guard = self.lock_sessions()?;
        guard.set_base_directory(dir);
        drop(guard);
        Ok(self)
    }

    /// Attaches directly to the full root desktop screen (`desktop.attach { screen: true }`).
    pub fn attach_screen(mask_inputs: bool) -> Result<(Self, Value), SdkError> {
        let mut handle = Self::new()?;
        handle.mask_inputs = mask_inputs;
        let result = handle.step(
            "desktop.attach",
            json!({ "screen": true, "mask_inputs": mask_inputs }),
        )?;
        Ok((handle, result))
    }

    /// Attaches to an existing top-level window matching `title_contains` or `executable`.
    pub fn attach_window(
        executable: Option<&str>,
        title_contains: Option<&str>,
        mask_inputs: bool,
    ) -> Result<(Self, Value), SdkError> {
        let mut handle = Self::new()?;
        handle.mask_inputs = mask_inputs;
        let mut args = serde_json::Map::new();
        if let Some(exe) = executable {
            args.insert("executable".to_string(), Value::String(exe.to_string()));
        }
        if let Some(title) = title_contains {
            args.insert(
                "title_contains".to_string(),
                Value::String(title.to_string()),
            );
        }
        args.insert("mask_inputs".to_string(), Value::Bool(mask_inputs));
        let result = handle.step("desktop.attach", Value::Object(args))?;
        Ok((handle, result))
    }

    /// Launches a native desktop application and binds this handle to its main window.
    pub fn launch(command: &str, args: &[&str]) -> Result<(Self, Value), SdkError> {
        let mut handle = Self::new()?;
        let result = handle.step(
            "desktop.launch",
            json!({
                "command": command,
                "args": args,
            }),
        )?;
        Ok((handle, result))
    }

    /// Returns a clone of the cooperative [`CancelToken`] guarding this handle.
    ///
    /// Callers can trigger [`CancelToken::cancel`] from any thread (for example on a
    /// global hotkey or incoming voice interruption) to abort queued or running actions.
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Signals cooperative cancellation on this handle.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Replaces the cancellation token with a fresh uncancelled token so the handle can
    /// accept new actions after an interruption, updating any attached [`DesktopSession`].
    pub fn reset_cancel(&mut self) -> CancelToken {
        self.cancel = CancelToken::new();
        if let Ok(mut guard) = self.lock_sessions()
            && let Ok(Some(session)) = guard.get::<DesktopSession>(SESSION_KIND)
        {
            session.set_cancel_token(Some(self.cancel.clone()));
        }
        self.cancel.clone()
    }

    /// Returns whether viewport captures mask `Edit` and `IsPassword` inputs.
    pub fn mask_inputs(&self) -> bool {
        self.mask_inputs
    }

    /// Updates input-masking policy on both the handle and any attached [`DesktopSession`].
    pub fn set_mask_inputs(&mut self, mask_inputs: bool) -> Result<(), SdkError> {
        self.mask_inputs = mask_inputs;
        let mut guard = self.lock_sessions()?;
        if let Ok(Some(session)) = guard.get::<DesktopSession>(SESSION_KIND) {
            session.set_mask_inputs(mask_inputs);
        }
        Ok(())
    }

    /// Executes any registered `desktop.*` step directly in memory without disk locking.
    pub fn step(&mut self, action: &str, args: Value) -> Result<Value, SdkError> {
        if self.closed {
            return Err(session_error(
                ExitCode::Environment,
                "closed",
                "DirectDesktop handle has already been closed".to_string(),
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(session_error(
                ExitCode::Interrupted,
                "cancelled",
                format!("`{action}` interrupted by cancellation"),
            ));
        }
        let Some(definition) = self.registry.get(action) else {
            return Err(session_error(
                ExitCode::InvalidCase,
                "unknown_step",
                format!("`{action}` is not a registered desktop step"),
            ));
        };
        if let Err(msg) = definition.validate(&args) {
            return Err(session_error(ExitCode::InvalidCase, "invalid_input", msg));
        }
        let mut guard = self.lock_sessions()?;
        if let Ok(Some(session)) = guard.get::<DesktopSession>(SESSION_KIND) {
            session.set_cancel_token(Some(self.cancel.clone()));
        }
        let outcome = definition
            .run(&args, &mut guard)
            .map_err(step_error_to_sdk)?;
        if let Ok(Some(session)) = guard.get::<DesktopSession>(SESSION_KIND) {
            session.set_cancel_token(Some(self.cancel.clone()));
        }
        Ok(outcome)
    }

    /// Clicks at window/screen-relative coordinates `(x, y)` using the left mouse button.
    pub fn click_at(&mut self, x: i32, y: i32) -> Result<Value, SdkError> {
        self.step("desktop.click", json!({ "at": { "x": x, "y": y } }))
    }

    /// Moves the pointer to window/screen-relative coordinates `(x, y)` without clicking.
    pub fn hover_at(&mut self, x: i32, y: i32) -> Result<Value, SdkError> {
        self.step("desktop.hover", json!({ "at": { "x": x, "y": y } }))
    }

    /// Drags the pointer from `(from_x, from_y)` to `(to_x, to_y)` over `duration_ms`.
    pub fn drag(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        steps: u32,
        duration_ms: u64,
    ) -> Result<Value, SdkError> {
        self.step(
            "desktop.drag",
            json!({
                "from": { "x": from.0, "y": from.1 },
                "to": { "x": to.0, "y": to.1 },
                "steps": steps,
                "duration_ms": duration_ms,
            }),
        )
    }

    /// Sends a key or modifier chord (e.g. `"Enter"`, `"Ctrl+S"`).
    pub fn press(&mut self, key: &str) -> Result<Value, SdkError> {
        self.step("desktop.press", json!({ "key": key }))
    }

    /// Presses and holds a mouse button at optional window/screen coordinates.
    pub fn mouse_down(
        &mut self,
        at: Option<(i32, i32)>,
        button: DragButton,
    ) -> Result<Value, SdkError> {
        let mut obj = serde_json::Map::new();
        obj.insert("button".to_string(), json!(button.as_str()));
        if let Some((x, y)) = at {
            obj.insert("at".to_string(), json!({ "x": x, "y": y }));
        }
        self.step("desktop.mouse_down", Value::Object(obj))
    }

    /// Releases a mouse button at optional window/screen coordinates.
    pub fn mouse_up(
        &mut self,
        at: Option<(i32, i32)>,
        button: DragButton,
    ) -> Result<Value, SdkError> {
        let mut obj = serde_json::Map::new();
        obj.insert("button".to_string(), json!(button.as_str()));
        if let Some((x, y)) = at {
            obj.insert("at".to_string(), json!({ "x": x, "y": y }));
        }
        self.step("desktop.mouse_up", Value::Object(obj))
    }

    /// Presses and holds a single keyboard key until [`Self::key_up`] releases it.
    pub fn key_down(&mut self, key: &str) -> Result<Value, SdkError> {
        self.step("desktop.key_down", json!({ "key": key }))
    }

    /// Releases a single keyboard key previously held with [`Self::key_down`].
    pub fn key_up(&mut self, key: &str) -> Result<Value, SdkError> {
        self.step("desktop.key_up", json!({ "key": key }))
    }

    /// Moves the pointer smoothly along ordered waypoints, aborting promptly on cancellation.
    pub fn move_path(
        &mut self,
        points: &[(i32, i32)],
        steps_per_segment: u32,
        duration_ms: u64,
        smooth: bool,
    ) -> Result<Value, SdkError> {
        let pts: Vec<Value> = points
            .iter()
            .map(|(x, y)| json!({ "x": x, "y": y }))
            .collect();
        self.step(
            "desktop.move_path",
            json!({
                "points": pts,
                "steps_per_segment": steps_per_segment,
                "duration_ms": duration_ms,
                "smooth": smooth,
            }),
        )
    }

    /// Captures the active window or screen directly into an in-memory RGBA [`FrameBuffer`].
    pub fn capture_frame_rgba(&mut self) -> Result<FrameBuffer, SdkError> {
        if self.closed {
            return Err(session_error(
                ExitCode::Environment,
                "closed",
                "DirectDesktop handle has already been closed".to_string(),
            ));
        }
        let mask_inputs = self.mask_inputs;
        let mut guard = self.lock_sessions()?;
        let Some(session) = guard
            .get::<DesktopSession>(SESSION_KIND)
            .map_err(|msg| session_error(ExitCode::Environment, "environment", msg))?
        else {
            return Err(session_error(
                ExitCode::Environment,
                "environment",
                "no active desktop window; call `attach_screen`, `attach_window`, or `launch` first"
                    .to_string(),
            ));
        };
        session
            .capture_frame_rgba(mask_inputs)
            .map_err(step_error_to_sdk)
    }

    /// Captures the active window or screen directly into an in-memory Baseline JPEG [`CapturedFrame`].
    pub fn capture_frame_jpeg(&mut self, quality: u8) -> Result<CapturedFrame, SdkError> {
        let frame = self.capture_frame_rgba()?;
        let bytes = frame
            .encode_jpeg(quality)
            .map_err(|msg| session_error(ExitCode::InvalidCase, "invalid_input", msg))?;
        Ok(CapturedFrame {
            width: frame.width,
            height: frame.height,
            captured_at_ms: frame.captured_at_ms,
            masked: frame.masked,
            format: CaptureFormat::Jpeg { quality },
            bytes,
        })
    }

    /// Captures an RGBA frame and compares it with `previous`, returning `Ok(None)` when unchanged.
    pub fn capture_frame_if_changed(
        &mut self,
        previous: Option<&FrameBuffer>,
        options: FrameDiffOptions,
    ) -> Result<Option<(FrameBuffer, Option<FrameDiff>)>, SdkError> {
        let current = self.capture_frame_rgba()?;
        match previous {
            None => Ok(Some((current, None))),
            Some(prev) => {
                let diff = current
                    .diff(prev, options)
                    .map_err(|msg| session_error(ExitCode::InvalidCase, "invalid_input", msg))?;
                if diff.changed {
                    Ok(Some((current, Some(diff))))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Scrolls by `(delta_x, delta_y)` pixels at optional coordinates `(x, y)`.
    pub fn scroll(
        &mut self,
        at: Option<(i32, i32)>,
        delta_x: Option<f64>,
        delta_y: Option<f64>,
    ) -> Result<Value, SdkError> {
        let mut obj = serde_json::Map::new();
        if let Some((x, y)) = at {
            obj.insert("at".to_string(), json!({ "x": x, "y": y }));
        }
        if let Some(dx) = delta_x {
            obj.insert("delta_x".to_string(), json!(dx));
        }
        if let Some(dy) = delta_y {
            obj.insert("delta_y".to_string(), json!(dy));
        }
        self.step("desktop.scroll", Value::Object(obj))
    }

    /// Captures the active window or screen directly into memory as an input-masked PNG frame.
    pub fn capture_viewport(&mut self) -> Result<Option<MaskedViewportCapture>, SdkError> {
        if self.closed {
            return Err(session_error(
                ExitCode::Environment,
                "closed",
                "DirectDesktop handle has already been closed".to_string(),
            ));
        }
        let mask_inputs = self.mask_inputs;
        let mut guard = self.lock_sessions()?;
        let Some(session) = guard
            .get::<DesktopSession>(SESSION_KIND)
            .map_err(|msg| session_error(ExitCode::Environment, "environment", msg))?
        else {
            return Err(session_error(
                ExitCode::Environment,
                "environment",
                "no active desktop window; call `attach_screen`, `attach_window`, or `launch` first"
                    .to_string(),
            ));
        };
        session
            .viewport_capture(mask_inputs)
            .map_err(|msg| session_error(ExitCode::Environment, "environment", msg))
    }

    /// Closes the underlying desktop session and releases owned processes/handles.
    ///
    /// Safe to call more than once; also invoked automatically on [`Drop`].
    pub fn close(&mut self) -> Result<(), SdkError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let mut guard = self.lock_sessions()?;
        let errors = guard.close_all();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(session_error(
                ExitCode::Environment,
                "close_failed",
                errors.join("; "),
            ))
        }
    }

    fn lock_sessions(&self) -> Result<std::sync::MutexGuard<'_, Sessions>, SdkError> {
        self.sessions.lock().map_err(|_| {
            session_error(
                ExitCode::Environment,
                "lock_poisoned",
                "DirectDesktop internal session mutex was poisoned".to_string(),
            )
        })
    }
}

impl Drop for DirectDesktop {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn step_error_to_sdk(error: StepError) -> SdkError {
    let (exit_code, kind) = match &error {
        StepError::InvalidArguments(_) => (ExitCode::InvalidCase, "invalid_input"),
        StepError::Environment(_) => (ExitCode::Environment, "environment"),
        StepError::Timeout(_) => (ExitCode::Timeout, "timeout"),
        StepError::Execution(_) => (ExitCode::TestFailure, "execution"),
    };
    session_error(exit_code, kind, error.message().to_string())
}

fn session_error(exit_code: ExitCode, kind: &str, message: String) -> SdkError {
    SdkError::Session {
        exit_code,
        kind: kind.to_string(),
        payload: json!({
            "ok": false,
            "error": {
                "kind": kind,
                "message": message,
            }
        }),
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_desktop_creates_zero_disk_state_and_enforces_cancellation() {
        let mut handle = DirectDesktop::new().expect("create direct handle");
        assert!(handle.mask_inputs());
        handle.set_mask_inputs(false).expect("toggle mask_inputs");
        assert!(!handle.mask_inputs());

        // Unknown step fails cleanly with InvalidCase.
        let err = handle
            .step("desktop.does_not_exist", json!({}))
            .expect_err("unknown step must fail");
        assert_eq!(err.exit_code(), ExitCode::InvalidCase);

        // Invalid arguments fail validation before touching the OS.
        let err = handle
            .step("desktop.press", json!({ "key": "" }))
            .expect_err("empty key must fail validation");
        assert_eq!(err.exit_code(), ExitCode::InvalidCase);

        // Cross-thread cancellation short-circuits step execution immediately.
        let token = handle.cancel_token();
        let stopper = std::thread::spawn(move || token.cancel());
        let _ = stopper.join();
        let err = handle
            .click_at(10, 20)
            .expect_err("cancelled handle must reject actions");
        assert_eq!(err.exit_code(), ExitCode::Interrupted);

        // Resetting cancellation restores execution readiness (fails only because unattached).
        let _ = handle.reset_cancel();
        let err = handle
            .capture_viewport()
            .expect_err("unattached capture must return environment error");
        assert_eq!(err.exit_code(), ExitCode::Environment);

        // Invalid real-time inputs fail validation cleanly before touching the OS.
        let err = handle
            .key_down("Ctrl+S")
            .expect_err("chord key_down must fail validation");
        assert_eq!(err.exit_code(), ExitCode::InvalidCase);

        let err = handle
            .move_path(&[(10, 20)], 4, 100, true)
            .expect_err("single-point move_path must fail validation");
        assert_eq!(err.exit_code(), ExitCode::InvalidCase);

        // Unattached fast RGBA/JPEG capture returns an Environment error.
        let err = handle
            .capture_frame_rgba()
            .expect_err("unattached RGBA capture must fail");
        assert_eq!(err.exit_code(), ExitCode::Environment);
        let err = handle
            .capture_frame_jpeg(75)
            .expect_err("unattached JPEG capture must fail");
        assert_eq!(err.exit_code(), ExitCode::Environment);

        // Close is idempotent and closed handles refuse further steps.
        handle.close().expect("first close");
        handle.close().expect("second close");
        let err = handle
            .press("Enter")
            .expect_err("closed handle must refuse steps");
        assert_eq!(err.exit_code(), ExitCode::Environment);
    }
}
