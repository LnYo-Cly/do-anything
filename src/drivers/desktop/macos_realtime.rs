//! macOS `CGEvent` (`enigo`) real-time desktop input primitives and cancellable drag/path execution.

use enigo::{Button, Coordinate, Direction, Key, Keyboard, Mouse};
use serde_json::{Value, json};

use crate::core::registry::StepError;
use crate::core::runner::CancelToken;

use super::macos::{DesktopBackend, focus_live_window, new_enigo};
use super::realtime_input::{
    HoldMainKey, HoldModifier, SingleKey, check_cancelled, drag_step_delay,
    interpolate_drag_points, interpolate_path_points, sleep_cancellable,
};
use super::shared::{acquire_desktop_input_lock, check_window_point_bounds};
use super::{DesktopPoint, DragButton, ResolvedDragEndpoint};

fn map_macos_button(button: DragButton) -> Button {
    match button {
        DragButton::Left => Button::Left,
        DragButton::Middle => Button::Middle,
        DragButton::Right => Button::Right,
    }
}

fn map_macos_single_key(key: &SingleKey) -> Result<Key, StepError> {
    let mapped = match key {
        SingleKey::Modifier(m) => match m {
            HoldModifier::Ctrl => Key::Control,
            HoldModifier::RCtrl => Key::RControl,
            HoldModifier::Alt => Key::Option,
            HoldModifier::RAlt => Key::ROption,
            HoldModifier::Shift => Key::Shift,
            HoldModifier::RShift => Key::RShift,
            HoldModifier::Meta => Key::Meta,
            HoldModifier::RMeta => Key::RCommand,
        },
        SingleKey::Main(main) => match main {
            HoldMainKey::Enter => Key::Return,
            HoldMainKey::Tab => Key::Tab,
            HoldMainKey::Escape => Key::Escape,
            HoldMainKey::Backspace => Key::Backspace,
            HoldMainKey::Delete => Key::Delete,
            HoldMainKey::Insert => Key::Help,
            HoldMainKey::Space => Key::Space,
            HoldMainKey::Home => Key::Home,
            HoldMainKey::End => Key::End,
            HoldMainKey::PageUp => Key::PageUp,
            HoldMainKey::PageDown => Key::PageDown,
            HoldMainKey::Up => Key::UpArrow,
            HoldMainKey::Down => Key::DownArrow,
            HoldMainKey::Left => Key::LeftArrow,
            HoldMainKey::Right => Key::RightArrow,
            HoldMainKey::PrintScreen => Key::F13,
            HoldMainKey::CapsLock => Key::CapsLock,
            HoldMainKey::Pause => Key::F15,
            HoldMainKey::F(1) => Key::F1,
            HoldMainKey::F(2) => Key::F2,
            HoldMainKey::F(3) => Key::F3,
            HoldMainKey::F(4) => Key::F4,
            HoldMainKey::F(5) => Key::F5,
            HoldMainKey::F(6) => Key::F6,
            HoldMainKey::F(7) => Key::F7,
            HoldMainKey::F(8) => Key::F8,
            HoldMainKey::F(9) => Key::F9,
            HoldMainKey::F(10) => Key::F10,
            HoldMainKey::F(11) => Key::F11,
            HoldMainKey::F(12) => Key::F12,
            HoldMainKey::F(13) => Key::F13,
            HoldMainKey::F(14) => Key::F14,
            HoldMainKey::F(15) => Key::F15,
            HoldMainKey::F(16) => Key::F16,
            HoldMainKey::F(17) => Key::F17,
            HoldMainKey::F(18) => Key::F18,
            HoldMainKey::F(19) => Key::F19,
            HoldMainKey::F(20) => Key::F20,
            HoldMainKey::F(n) => {
                return Err(StepError::InvalidArguments(format!(
                    "macOS CGEvent supports function keys F1..F20, got F{n}"
                )));
            }
            HoldMainKey::Char(ch) => Key::Unicode(*ch),
        },
    };
    Ok(mapped)
}

/// Executes a macOS `CGEvent` drag with cooperative cancellation; guarantees
/// button release even when interrupted mid-motion.
pub(super) fn enigo_mouse_drag(
    from: (i32, i32),
    to: (i32, i32),
    button: DragButton,
    steps: u32,
    duration_ms: u64,
    cancel: Option<&CancelToken>,
) -> Result<(), StepError> {
    check_cancelled(cancel, "desktop.drag")?;
    let mut enigo = new_enigo()?;
    let btn = map_macos_button(button);
    enigo
        .move_mouse(from.0, from.1, Coordinate::Abs)
        .map_err(|e| StepError::Execution(format!("macOS drag start move failed: {e}")))?;
    enigo
        .button(btn, Direction::Press)
        .map_err(|e| StepError::Execution(format!("macOS drag button press failed: {e}")))?;

    let delay = drag_step_delay(duration_ms, steps);
    let mut motion_err: Option<StepError> = None;
    for (x, y) in interpolate_drag_points(from, to, steps) {
        if let Err(err) = sleep_cancellable(delay, cancel, "desktop.drag") {
            motion_err = Some(err);
            break;
        }
        if let Err(e) = enigo.move_mouse(x, y, Coordinate::Abs) {
            motion_err = Some(StepError::Execution(format!("macOS drag move failed: {e}")));
            break;
        }
    }

    let release_res = enigo
        .button(btn, Direction::Release)
        .map_err(|e| StepError::Execution(format!("macOS drag button release failed: {e}")));
    if let Some(err) = motion_err {
        return Err(err);
    }
    release_res
}

impl DesktopBackend {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn drag_cancellable(
        &mut self,
        from: &ResolvedDragEndpoint,
        to: &ResolvedDragEndpoint,
        button: DragButton,
        steps: u32,
        duration_ms: u64,
        timeout_ms: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, StepError> {
        check_cancelled(cancel, "desktop.drag")?;
        self.last_step_meta = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let from_pt = self.resolve_drag_point(from, deadline, timeout_ms)?;
        let to_pt = self.resolve_drag_point(to, deadline, timeout_ms)?;

        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        if !self.screen_mode {
            let live = self.ensure_and_collect_tree()?;
            focus_live_window(&live);
        }
        enigo_mouse_drag(
            from_pt.screen,
            to_pt.screen,
            button,
            steps,
            duration_ms,
            cancel,
        )?;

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

    pub(super) fn mouse_down(
        &mut self,
        at: Option<&DesktopPoint>,
        button: DragButton,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.mouse_button_impl(at, button, true, timeout_ms)
    }

    pub(super) fn mouse_up(
        &mut self,
        at: Option<&DesktopPoint>,
        button: DragButton,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.mouse_button_impl(at, button, false, timeout_ms)
    }

    fn mouse_button_impl(
        &mut self,
        at: Option<&DesktopPoint>,
        button: DragButton,
        down: bool,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let live = self.ensure_and_collect_tree()?;
        let target = if let Some(pt) = at {
            check_window_point_bounds(&live.data, pt)?;
            Some((
                (live.data.win_left + pt.x, live.data.win_top + pt.y),
                (pt.x, pt.y),
            ))
        } else {
            None
        };
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        if !self.screen_mode {
            focus_live_window(&live);
        }
        let mut enigo = new_enigo()?;
        if let Some(((sx, sy), _)) = target {
            enigo
                .move_mouse(sx, sy, Coordinate::Abs)
                .map_err(|e| StepError::Execution(format!("macOS mouse move failed: {e}")))?;
        }
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        enigo
            .button(map_macos_button(button), dir)
            .map_err(|e| StepError::Execution(format!("macOS mouse button event failed: {e}")))?;
        if let Some((_, (rx, ry))) = target {
            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                rx,
                ry,
                live.data.win_width,
                live.data.win_height,
            ));
        }
        Ok(json!({
            "button": button.as_str(),
            "state": if down { "down" } else { "up" },
            "x": target.map(|(_, (x, _))| x),
            "y": target.map(|(_, (_, y))| y),
            "window": { "width": live.data.win_width, "height": live.data.win_height },
        }))
    }

    pub(super) fn key_down(
        &mut self,
        key: &SingleKey,
        raw_key: &str,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.key_hold_impl(key, raw_key, true, timeout_ms)
    }

    pub(super) fn key_up(
        &mut self,
        key: &SingleKey,
        raw_key: &str,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.key_hold_impl(key, raw_key, false, timeout_ms)
    }

    fn key_hold_impl(
        &mut self,
        key: &SingleKey,
        raw_key: &str,
        down: bool,
        timeout_ms: u64,
    ) -> Result<Value, StepError> {
        self.last_step_meta = None;
        let mapped = map_macos_single_key(key)?;
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        if !self.screen_mode {
            let live = self.ensure_and_collect_tree()?;
            focus_live_window(&live);
        }
        let mut enigo = new_enigo()?;
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        enigo
            .key(mapped, dir)
            .map_err(|e| StepError::Execution(format!("macOS key event failed: {e}")))?;
        Ok(json!({
            "key": raw_key,
            "state": if down { "down" } else { "up" },
        }))
    }

    pub(super) fn move_path(
        &mut self,
        points: &[DesktopPoint],
        steps_per_segment: u32,
        duration_ms: u64,
        smooth: bool,
        timeout_ms: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, StepError> {
        check_cancelled(cancel, "desktop.move_path")?;
        self.last_step_meta = None;
        let live = self.ensure_and_collect_tree()?;
        let mut screen_waypoints = Vec::with_capacity(points.len());
        for pt in points {
            check_window_point_bounds(&live.data, pt)?;
            screen_waypoints.push((live.data.win_left + pt.x, live.data.win_top + pt.y));
        }
        let trajectory = interpolate_path_points(&screen_waypoints, steps_per_segment, smooth);
        let total_moves = trajectory.len().saturating_sub(1).max(1) as u32;
        let delay = drag_step_delay(duration_ms, total_moves);
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        if !self.screen_mode {
            focus_live_window(&live);
        }
        let mut enigo = new_enigo()?;
        for (idx, (sx, sy)) in trajectory.iter().enumerate() {
            if idx > 0 {
                sleep_cancellable(delay, cancel, "desktop.move_path")?;
            } else {
                check_cancelled(cancel, "desktop.move_path")?;
            }
            enigo
                .move_mouse(*sx, *sy, Coordinate::Abs)
                .map_err(|e| StepError::Execution(format!("macOS move_path failed: {e}")))?;
        }
        let last = points.last().map(|p| (p.x, p.y)).unwrap_or((0, 0));
        self.last_target_bounds = Some(super::desktop_point_target_bounds(
            last.0,
            last.1,
            live.data.win_width,
            live.data.win_height,
        ));
        Ok(json!({
            "moved": true,
            "waypoints": points.len(),
            "points_emitted": trajectory.len(),
            "smooth": smooth,
            "duration_ms": duration_ms,
            "to": { "x": last.0, "y": last.1 },
            "window": { "width": live.data.win_width, "height": live.data.win_height },
        }))
    }
}
