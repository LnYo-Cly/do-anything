//! Windows real-time desktop input primitives and cancellable drag/path execution.
//!
//! Uses safe `winsafe::SendInput` bindings (`#![forbid(unsafe_code)]`) and
//! `MouseButtonHoldGuard` RAII cleanup so interrupted drags never leave a button stuck.

use serde_json::{Value, json};
use uiautomation::types::Point;
use winsafe::{HwKbMouse, KEYBDINPUT, MOUSEINPUT, co};

use crate::core::registry::StepError;
use crate::core::runner::CancelToken;

use super::realtime_input::{
    HoldMainKey, HoldModifier, SingleKey, check_cancelled, drag_step_delay,
    interpolate_drag_points, interpolate_path_points, sleep_cancellable,
};
use super::windows::{
    DesktopBackend, MouseButtonHoldGuard, acquire_desktop_input_lock, check_window_point_bounds,
    classify_uia_error, collect_active_tree, ensure_window_alive, focus_window,
    format_desktop_input_error, send_mouse_move, send_winsafe_inputs,
};
use super::{DesktopPoint, DragButton, ResolvedDragEndpoint};

fn mouse_button_flags(button: DragButton) -> (co::MOUSEEVENTF, co::MOUSEEVENTF) {
    match button {
        DragButton::Left => (co::MOUSEEVENTF::LEFTDOWN, co::MOUSEEVENTF::LEFTUP),
        DragButton::Right => (co::MOUSEEVENTF::RIGHTDOWN, co::MOUSEEVENTF::RIGHTUP),
        DragButton::Middle => (co::MOUSEEVENTF::MIDDLEDOWN, co::MOUSEEVENTF::MIDDLEUP),
    }
}

/// Executes a Windows mouse drag with cooperative cancellation checks between
/// every interpolated step; `MouseButtonHoldGuard` guarantees release on abort.
pub(super) fn send_mouse_drag(
    from: Point,
    to: Point,
    button: DragButton,
    steps: u32,
    duration_ms: u64,
    cancel: Option<&CancelToken>,
) -> Result<(), StepError> {
    check_cancelled(cancel, "desktop.drag")?;
    let (down, up) = mouse_button_flags(button);
    send_mouse_move(from).map_err(|msg| {
        StepError::Execution(format_desktop_input_error("desktop mouse drag", &msg))
    })?;
    let btn_guard = MouseButtonHoldGuard::press(down, up).map_err(|msg| {
        StepError::Execution(format_desktop_input_error("desktop mouse drag", &msg))
    })?;
    let delay = drag_step_delay(duration_ms, steps);
    for (x, y) in interpolate_drag_points(
        (from.get_x(), from.get_y()),
        (to.get_x(), to.get_y()),
        steps,
    ) {
        sleep_cancellable(delay, cancel, "desktop.drag")?;
        send_mouse_move(Point::new(x, y)).map_err(|msg| {
            StepError::Execution(format_desktop_input_error("desktop mouse drag", &msg))
        })?;
    }
    btn_guard
        .release()
        .map_err(|msg| StepError::Execution(format_desktop_input_error("desktop mouse drag", &msg)))
}

fn send_mouse_button_event(
    pt: Option<Point>,
    button: DragButton,
    down: bool,
) -> Result<(), String> {
    if let Some(target) = pt {
        send_mouse_move(target)?;
    }
    let (down_flag, up_flag) = mouse_button_flags(button);
    send_winsafe_inputs(&[HwKbMouse::Mouse(MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouseData: 0,
        dwFlags: if down { down_flag } else { up_flag },
        time: 0,
        dwExtraInfo: 0,
    })])
}

fn map_windows_single_vk(key: &SingleKey) -> Option<co::VK> {
    match key {
        SingleKey::Modifier(m) => Some(match m {
            HoldModifier::Ctrl => co::VK::LCONTROL,
            HoldModifier::RCtrl => co::VK::RCONTROL,
            HoldModifier::Alt => co::VK::LMENU,
            HoldModifier::RAlt => co::VK::RMENU,
            HoldModifier::Shift => co::VK::LSHIFT,
            HoldModifier::RShift => co::VK::RSHIFT,
            HoldModifier::Meta => co::VK::LWIN,
            HoldModifier::RMeta => co::VK::RWIN,
        }),
        SingleKey::Main(main) => match main {
            HoldMainKey::Enter => Some(co::VK::RETURN),
            HoldMainKey::Tab => Some(co::VK::TAB),
            HoldMainKey::Escape => Some(co::VK::ESCAPE),
            HoldMainKey::Backspace => Some(co::VK::BACK),
            HoldMainKey::Delete => Some(co::VK::DELETE),
            HoldMainKey::Insert => Some(co::VK::INSERT),
            HoldMainKey::Space => Some(co::VK::SPACE),
            HoldMainKey::Home => Some(co::VK::HOME),
            HoldMainKey::End => Some(co::VK::END),
            HoldMainKey::PageUp => Some(co::VK::PRIOR),
            HoldMainKey::PageDown => Some(co::VK::NEXT),
            HoldMainKey::Up => Some(co::VK::UP),
            HoldMainKey::Down => Some(co::VK::DOWN),
            HoldMainKey::Left => Some(co::VK::LEFT),
            HoldMainKey::Right => Some(co::VK::RIGHT),
            HoldMainKey::PrintScreen => Some(co::VK::SNAPSHOT),
            HoldMainKey::CapsLock => Some(co::VK::CAPITAL),
            HoldMainKey::Pause => Some(co::VK::PAUSE),
            HoldMainKey::F(1) => Some(co::VK::F1),
            HoldMainKey::F(2) => Some(co::VK::F2),
            HoldMainKey::F(3) => Some(co::VK::F3),
            HoldMainKey::F(4) => Some(co::VK::F4),
            HoldMainKey::F(5) => Some(co::VK::F5),
            HoldMainKey::F(6) => Some(co::VK::F6),
            HoldMainKey::F(7) => Some(co::VK::F7),
            HoldMainKey::F(8) => Some(co::VK::F8),
            HoldMainKey::F(9) => Some(co::VK::F9),
            HoldMainKey::F(10) => Some(co::VK::F10),
            HoldMainKey::F(11) => Some(co::VK::F11),
            HoldMainKey::F(12) => Some(co::VK::F12),
            HoldMainKey::F(13) => Some(co::VK::F13),
            HoldMainKey::F(14) => Some(co::VK::F14),
            HoldMainKey::F(15) => Some(co::VK::F15),
            HoldMainKey::F(16) => Some(co::VK::F16),
            HoldMainKey::F(17) => Some(co::VK::F17),
            HoldMainKey::F(18) => Some(co::VK::F18),
            HoldMainKey::F(19) => Some(co::VK::F19),
            HoldMainKey::F(20) => Some(co::VK::F20),
            HoldMainKey::F(21) => Some(co::VK::F21),
            HoldMainKey::F(22) => Some(co::VK::F22),
            HoldMainKey::F(23) => Some(co::VK::F23),
            HoldMainKey::F(24) => Some(co::VK::F24),
            HoldMainKey::Char(ch) => map_ascii_alnum_vk(*ch),
            _ => None,
        },
    }
}

fn map_ascii_alnum_vk(ch: char) -> Option<co::VK> {
    Some(match ch.to_ascii_uppercase() {
        '0' => co::VK::CHAR_0,
        '1' => co::VK::CHAR_1,
        '2' => co::VK::CHAR_2,
        '3' => co::VK::CHAR_3,
        '4' => co::VK::CHAR_4,
        '5' => co::VK::CHAR_5,
        '6' => co::VK::CHAR_6,
        '7' => co::VK::CHAR_7,
        '8' => co::VK::CHAR_8,
        '9' => co::VK::CHAR_9,
        'A' => co::VK::CHAR_A,
        'B' => co::VK::CHAR_B,
        'C' => co::VK::CHAR_C,
        'D' => co::VK::CHAR_D,
        'E' => co::VK::CHAR_E,
        'F' => co::VK::CHAR_F,
        'G' => co::VK::CHAR_G,
        'H' => co::VK::CHAR_H,
        'I' => co::VK::CHAR_I,
        'J' => co::VK::CHAR_J,
        'K' => co::VK::CHAR_K,
        'L' => co::VK::CHAR_L,
        'M' => co::VK::CHAR_M,
        'N' => co::VK::CHAR_N,
        'O' => co::VK::CHAR_O,
        'P' => co::VK::CHAR_P,
        'Q' => co::VK::CHAR_Q,
        'R' => co::VK::CHAR_R,
        'S' => co::VK::CHAR_S,
        'T' => co::VK::CHAR_T,
        'U' => co::VK::CHAR_U,
        'V' => co::VK::CHAR_V,
        'W' => co::VK::CHAR_W,
        'X' => co::VK::CHAR_X,
        'Y' => co::VK::CHAR_Y,
        'Z' => co::VK::CHAR_Z,
        _ => return None,
    })
}

fn send_windows_single_key(key: &SingleKey, down: bool) -> Result<(), String> {
    if let Some(vk) = map_windows_single_vk(key) {
        let flags = if down {
            co::KEYEVENTF::NoValue
        } else {
            co::KEYEVENTF::KEYUP
        };
        return send_winsafe_inputs(&[HwKbMouse::Kb(KEYBDINPUT {
            wVk: vk,
            wScan: 0,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        })]);
    }
    if let SingleKey::Main(HoldMainKey::Char(ch)) = key {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        let base_flag = if down {
            co::KEYEVENTF::UNICODE
        } else {
            co::KEYEVENTF::UNICODE | co::KEYEVENTF::KEYUP
        };
        let events: Vec<HwKbMouse> = units
            .iter()
            .map(|&scan| {
                HwKbMouse::Kb(KEYBDINPUT {
                    wVk: co::VK::NoValue,
                    wScan: scan,
                    dwFlags: base_flag,
                    time: 0,
                    dwExtraInfo: 0,
                })
            })
            .collect();
        return send_winsafe_inputs(&events);
    }
    Err(format!("unsupported Windows key `{key:?}`"))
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
        let from_pt = self.resolve_drag_point(from, deadline)?;
        let to_pt = self.resolve_drag_point(to, deadline)?;

        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let cancel_owned = cancel.cloned();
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
                cancel_owned.as_ref(),
            )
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
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let at_owned = at.cloned();
        let action_label = if down {
            "desktop.mouse_down"
        } else {
            "desktop.mouse_up"
        };
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let resolved = self.worker.exec(move |ctx| {
            let live =
                collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status.clone())?;
            if !screen_mode {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
            }
            let screen_pt = if let Some(pt) = &at_owned {
                check_window_point_bounds(&live.data, pt)?;
                Some((
                    Point::new(live.data.win_left + pt.x, live.data.win_top + pt.y),
                    (pt.x, pt.y),
                ))
            } else {
                None
            };
            send_mouse_button_event(screen_pt.map(|(p, _)| p), button, down).map_err(|msg| {
                StepError::Execution(format_desktop_input_error(action_label, &msg))
            })?;
            Ok::<_, StepError>((
                screen_pt.map(|(_, rel)| rel),
                live.data.win_width,
                live.data.win_height,
            ))
        })??;

        if let Some((rx, ry)) = resolved.0 {
            self.last_target_bounds = Some(super::desktop_point_target_bounds(
                rx, ry, resolved.1, resolved.2,
            ));
        }
        Ok(json!({
            "button": button.as_str(),
            "state": if down { "down" } else { "up" },
            "x": resolved.0.map(|(x, _)| x),
            "y": resolved.0.map(|(_, y)| y),
            "window": { "width": resolved.1, "height": resolved.2 },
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
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let key_owned = key.clone();
        let action_label = if down {
            "desktop.key_down"
        } else {
            "desktop.key_up"
        };
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        self.worker.exec(move |ctx| {
            if !screen_mode {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
            }
            send_windows_single_key(&key_owned, down)
                .map_err(|msg| StepError::Execution(format_desktop_input_error(action_label, &msg)))
        })??;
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
        let hwnd = self.hwnd;
        let pid = self.pid;
        let screen_mode = self.screen_mode;
        let exit_status = self.try_child_status();
        let pts_owned = points.to_vec();
        let cancel_owned = cancel.cloned();
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let (emitted, last_rel, win_w, win_h) = self.worker.exec(move |ctx| {
            let live =
                collect_active_tree(&ctx.automation, screen_mode, hwnd, pid, exit_status.clone())?;
            if !screen_mode {
                let win_el = ensure_window_alive(&ctx.automation, hwnd, pid, exit_status)?;
                focus_window(&win_el)
                    .map_err(|err| classify_uia_error(&ctx.automation, hwnd, pid, err))?;
            }
            let mut screen_waypoints = Vec::with_capacity(pts_owned.len());
            for pt in &pts_owned {
                check_window_point_bounds(&live.data, pt)?;
                screen_waypoints.push((live.data.win_left + pt.x, live.data.win_top + pt.y));
            }
            let trajectory = interpolate_path_points(&screen_waypoints, steps_per_segment, smooth);
            let total_moves = trajectory.len().saturating_sub(1).max(1) as u32;
            let delay = drag_step_delay(duration_ms, total_moves);
            for (idx, (sx, sy)) in trajectory.iter().enumerate() {
                if idx > 0 {
                    sleep_cancellable(delay, cancel_owned.as_ref(), "desktop.move_path")?;
                } else {
                    check_cancelled(cancel_owned.as_ref(), "desktop.move_path")?;
                }
                send_mouse_move(Point::new(*sx, *sy)).map_err(|msg| {
                    StepError::Execution(format_desktop_input_error("desktop.move_path", &msg))
                })?;
            }
            let last = pts_owned.last().map(|p| (p.x, p.y)).unwrap_or((0, 0));
            Ok::<_, StepError>((
                trajectory.len(),
                last,
                live.data.win_width,
                live.data.win_height,
            ))
        })??;

        self.last_target_bounds = Some(super::desktop_point_target_bounds(
            last_rel.0, last_rel.1, win_w, win_h,
        ));
        Ok(json!({
            "moved": true,
            "waypoints": points.len(),
            "points_emitted": emitted,
            "smooth": smooth,
            "duration_ms": duration_ms,
            "to": { "x": last_rel.0, "y": last_rel.1 },
            "window": { "width": win_w, "height": win_h },
        }))
    }
}
