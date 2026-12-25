//! Linux X11/XTEST real-time desktop input primitives and cancellable drag/path execution.

use serde_json::{Value, json};
use x11rb::connection::Connection as X11Connection;
use x11rb::protocol::xproto;
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::wrapper::ConnectionExt as _;

use crate::core::registry::StepError;
use crate::core::runner::CancelToken;

use super::linux::{
    DesktopBackend, X11OpError, X11State, char_to_x11_keysym, map_conn_err, map_reply_err,
    raise_and_focus_x11_state, x11_coord_i16,
};
use super::realtime_input::{
    HoldMainKey, HoldModifier, SingleKey, check_cancelled, drag_step_delay,
    interpolate_drag_points, interpolate_path_points, sleep_cancellable,
};
use super::shared::{acquire_desktop_input_lock, check_window_point_bounds};
use super::{DesktopPoint, DragButton, ResolvedDragEndpoint};

fn x11_button_detail(button: DragButton) -> u8 {
    match button {
        DragButton::Left => 1,
        DragButton::Middle => 2,
        DragButton::Right => 3,
    }
}

fn single_key_keysym(key: &SingleKey) -> u32 {
    match key {
        SingleKey::Modifier(m) => match m {
            HoldModifier::Ctrl => 0xffe3,
            HoldModifier::RCtrl => 0xffe4,
            HoldModifier::Alt => 0xffe9,
            HoldModifier::RAlt => 0xffea,
            HoldModifier::Shift => 0xffe1,
            HoldModifier::RShift => 0xffe2,
            HoldModifier::Meta => 0xffeb,
            HoldModifier::RMeta => 0xffec,
        },
        SingleKey::Main(main) => match main {
            HoldMainKey::Enter => 0xff0d,
            HoldMainKey::Tab => 0xff09,
            HoldMainKey::Escape => 0xff1b,
            HoldMainKey::Backspace => 0xff08,
            HoldMainKey::Delete => 0xffff,
            HoldMainKey::Insert => 0xff63,
            HoldMainKey::Space => 0x0020,
            HoldMainKey::Home => 0xff50,
            HoldMainKey::End => 0xff57,
            HoldMainKey::PageUp => 0xff55,
            HoldMainKey::PageDown => 0xff56,
            HoldMainKey::Up => 0xff52,
            HoldMainKey::Down => 0xff54,
            HoldMainKey::Left => 0xff51,
            HoldMainKey::Right => 0xff53,
            HoldMainKey::PrintScreen => 0xff61,
            HoldMainKey::CapsLock => 0xffe5,
            HoldMainKey::Pause => 0xff13,
            HoldMainKey::F(n) => 0xffbe + u32::from(n.saturating_sub(1)),
            HoldMainKey::Char(ch) => char_to_x11_keysym(*ch),
        },
    }
}

/// Executes an X11 XTEST mouse drag with cooperative cancellation; always releases
/// the held button even when interrupted mid-motion.
#[allow(clippy::too_many_arguments)]
pub(super) fn x11_drag_on_state(
    state: &mut X11State,
    focus_target: Option<(u32, i64)>,
    from: (i32, i32),
    to: (i32, i32),
    button: DragButton,
    steps: u32,
    duration_ms: u64,
    cancel: Option<&CancelToken>,
) -> Result<(), X11OpError> {
    if let Err(err) = check_cancelled(cancel, "desktop.drag") {
        return Err(X11OpError::Other(err));
    }
    if let Some((pid, hwnd)) = focus_target {
        raise_and_focus_x11_state(state, pid, hwnd)?;
    }
    let btn_detail = x11_button_detail(button);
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
        if let Err(err) = sleep_cancellable(delay, cancel, "desktop.drag") {
            motion_err = Some(X11OpError::Other(err));
            break;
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
                cancel,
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
        let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
        let detail = x11_button_detail(button);
        let ev = if down {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.with_x11(|x11| {
            if let Some((pid, hwnd)) = focus_target {
                raise_and_focus_x11_state(x11, pid, hwnd)?;
            }
            if let Some(((sx, sy), _)) = target {
                let rx = x11_coord_i16("X", sx)?;
                let ry = x11_coord_i16("Y", sy)?;
                let _ = x11
                    .conn
                    .xtest_fake_input(
                        xproto::MOTION_NOTIFY_EVENT,
                        0,
                        x11rb::CURRENT_TIME,
                        x11.root,
                        rx,
                        ry,
                        0,
                    )
                    .map_err(|err| map_conn_err("XTEST mouse move failed", err))?;
            }
            let _ = x11
                .conn
                .xtest_fake_input(ev, detail, x11rb::CURRENT_TIME, x11.root, 0, 0, 0)
                .map_err(|err| map_conn_err("XTEST mouse button event failed", err))?;
            x11.conn
                .sync()
                .map_err(|err| map_reply_err("X11 sync after mouse button event failed", err))
        })?;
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
        let keysym = single_key_keysym(key);
        let ev = if down {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        let _lock = acquire_desktop_input_lock(timeout_ms)?;
        let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
        self.with_x11(|x11| {
            if let Some((pid, hwnd)) = focus_target {
                raise_and_focus_x11_state(x11, pid, hwnd)?;
            }
            let (kc, _, _) = x11.resolve_keycode(keysym)?;
            let _ = x11
                .conn
                .xtest_fake_input(ev, kc, x11rb::CURRENT_TIME, x11.root, 0, 0, 0)
                .map_err(|err| map_conn_err("XTEST key event failed", err))?;
            x11.conn
                .sync()
                .map_err(|err| map_reply_err("X11 sync after key event failed", err))
        })?;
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
        let focus_target = (!self.screen_mode).then_some((self.pid, self.hwnd));
        self.with_x11(|x11| {
            if let Some((pid, hwnd)) = focus_target {
                raise_and_focus_x11_state(x11, pid, hwnd)?;
            }
            for (idx, (sx, sy)) in trajectory.iter().enumerate() {
                if idx > 0 {
                    sleep_cancellable(delay, cancel, "desktop.move_path")
                        .map_err(X11OpError::Other)?;
                } else {
                    check_cancelled(cancel, "desktop.move_path").map_err(X11OpError::Other)?;
                }
                let rx = x11_coord_i16("X", *sx)?;
                let ry = x11_coord_i16("Y", *sy)?;
                let _ = x11
                    .conn
                    .xtest_fake_input(
                        xproto::MOTION_NOTIFY_EVENT,
                        0,
                        x11rb::CURRENT_TIME,
                        x11.root,
                        rx,
                        ry,
                        0,
                    )
                    .map_err(|err| map_conn_err("XTEST move_path failed", err))?;
                x11.conn
                    .flush()
                    .map_err(|err| map_conn_err("X11 flush during move_path failed", err))?;
            }
            x11.conn
                .sync()
                .map_err(|err| map_reply_err("X11 sync after move_path failed", err))
        })?;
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
