//! Native point-and-click desktop action recorder (`CH3`).
//!
//! Pure locator synthesis, window scope filtering, password/secret guarding,
//! shortcut chord classification, typing-commit tracking, and capability
//! discovery compile unconditionally across all targets and feature flags.
//!
//! Live Windows native capture (`#[cfg(all(windows, feature = "desktop"))]`)
//! uses zero `unsafe` code and zero new crates:
//! - ~20 ms polling thread (`winsafe::GetAsyncKeyState`, `GetCursorPos`,
//!   `HWND::GetForegroundWindow`, `HWND::WindowFromPoint`, `EnumWindows`)
//! - Dedicated `COINIT_MULTITHREADED` UIA worker thread (`uiautomation`)
//! - Bounded `96x48` PNG template crop fallback (`win-screenshot` + `png`)
//!   for custom-drawn or unlabeled controls (never for password/secret fields)
//! - Global hotkeys: `F9` (pause/resume), `F10` (stop), `Ctrl+Shift+E`
//!   (extract control text via `desktop.read` + `save:`)
//! - Deduplicated UIPI (`E_ACCESSDENIED`) elevation warnings.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::data::is_auto_secret_column;

use super::{
    RecordResult, RecordedDesktopLocator, RecordedDesktopWithin, RecordedEvent, fingerprint_value,
    hint_looks_sensitive,
};

/// Default visual template crop width (pixels) for custom-drawn controls.
pub const DEFAULT_FALLBACK_CROP_WIDTH: u32 = 96;
/// Default visual template crop height (pixels) for custom-drawn controls.
pub const DEFAULT_FALLBACK_CROP_HEIGHT: u32 = 48;
/// Default idle pause (ms) before committing a buffered text-typing burst.
pub const DEFAULT_TYPING_IDLE_COMMIT_MS: u64 = 600;
/// Periodic UIA value-refresh interval (ms) while a non-sensitive typing burst is active.
pub const TYPING_VALUE_REFRESH_MS: u64 = 80;
/// Maximum interval (ms) between two left clicks on the same spot to upgrade to `double`.
pub const DOUBLE_CLICK_MAX_MS: u64 = 400;
/// Maximum pixel delta (Chebyshev distance) for double-click coalescing.
pub const DOUBLE_CLICK_MAX_PX: i32 = 8;

/// Returns `true` when this binary can perform live native desktop recording.
pub const fn is_live_desktop_supported() -> bool {
    cfg!(all(windows, feature = "desktop"))
}

/// Human-readable reason when live native desktop recording is unavailable.
pub const fn desktop_live_unavailable_reason() -> Option<&'static str> {
    #[cfg(all(windows, feature = "desktop"))]
    {
        None
    }
    #[cfg(all(windows, not(feature = "desktop")))]
    {
        Some("live Windows desktop recording requires compiling with `--features desktop`")
    }
    #[cfg(not(windows))]
    {
        Some(
            "live native desktop recording is currently supported on Windows with `--features desktop`",
        )
    }
}

/// Metadata for one visible top-level native desktop window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub executable: String,
    pub title: String,
    pub class_name: String,
    pub width: u32,
    pub height: u32,
}

/// Optional target filter entry matching one desktop window or process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWindowTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<isize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_contains: Option<String>,
}

/// Exclusion and optional allowlist filter shared by standalone desktop recording
/// (`CH3`) and unified browser+desktop mixed recording (`CH4`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopScopeFilter {
    /// Process IDs excluded from desktop capture (for example managed browser PIDs).
    pub exclude_pids: BTreeSet<u32>,
    /// Specific top-level HWNDs excluded from desktop capture.
    pub exclude_hwnds: BTreeSet<isize>,
    /// Case-insensitive window title substrings excluded from desktop capture
    /// (for example `"da studio"` so clicking Studio Pause/Stop never records).
    pub exclude_title_substrings: Vec<String>,
    /// When empty, captures all non-excluded desktop windows; when non-empty,
    /// only captures windows matching at least one target entry.
    pub allow_targets: Vec<DesktopWindowTarget>,
}

impl DesktopScopeFilter {
    /// Returns `true` when events inside `win` should be recorded.
    pub fn allows_window(&self, win: &DesktopWindowInfo) -> bool {
        if self.exclude_pids.contains(&win.pid) || self.exclude_hwnds.contains(&win.hwnd) {
            return false;
        }
        let title_lower = win.title.to_ascii_lowercase();
        for excluded in &self.exclude_title_substrings {
            let needle = excluded.trim().to_ascii_lowercase();
            if !needle.is_empty() && title_lower.contains(&needle) {
                return false;
            }
        }
        if self.allow_targets.is_empty() {
            return true;
        }
        let exec_lower = win.executable.to_ascii_lowercase();
        self.allow_targets.iter().any(|target| {
            if let Some(hwnd) = target.hwnd
                && hwnd != 0
                && win.hwnd == hwnd
            {
                return true;
            }
            let has_exec = target
                .executable
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            let has_title = target
                .title_contains
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if !has_exec && !has_title {
                return false;
            }
            let exec_ok = target
                .executable
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|want| {
                    let want_lower = want.to_ascii_lowercase();
                    let want_stem = want_lower.strip_suffix(".exe").unwrap_or(&want_lower);
                    let exec_stem = exec_lower.strip_suffix(".exe").unwrap_or(&exec_lower);
                    exec_lower == want_lower || exec_stem == want_stem
                });
            let title_ok = target
                .title_contains
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|needle| title_lower.contains(&needle.to_ascii_lowercase()));
            exec_ok && title_ok
        })
    }
}

/// Thread-safe live exclusion registry shared between `MixedRecorder`, managed
/// browser contexts, `da studio`, and `desktop_live` so events landing inside
/// managed browser windows or the Studio UI are never double-recorded as
/// `desktop.*` steps (while keeping global `F9` / `F10` hotkeys active).
#[derive(Debug, Default)]
pub struct LiveDesktopExclusions {
    inner: RwLock<LiveExclusionState>,
}

#[derive(Debug, Default)]
struct LiveExclusionState {
    exclude_pids: BTreeSet<u32>,
    exclude_hwnds: BTreeSet<isize>,
    exclude_title_substrings: Vec<String>,
}

impl LiveDesktopExclusions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn exclude_pid(&self, pid: u32) {
        if pid == 0 {
            return;
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.exclude_pids.insert(pid);
    }

    pub fn exclude_pids(&self, pids: &[u32]) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        for &pid in pids {
            if pid != 0 {
                guard.exclude_pids.insert(pid);
            }
        }
    }

    pub fn exclude_hwnd(&self, hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.exclude_hwnds.insert(hwnd);
    }

    pub fn exclude_title_substring(&self, needle: &str) {
        let clean = needle.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return;
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !guard.exclude_title_substrings.contains(&clean) {
            guard.exclude_title_substrings.push(clean);
        }
    }

    /// Returns `true` when `win` is excluded from desktop capture.
    pub fn is_excluded(&self, win: &DesktopWindowInfo) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if guard.exclude_pids.contains(&win.pid) || guard.exclude_hwnds.contains(&win.hwnd) {
            return true;
        }
        if guard.exclude_title_substrings.is_empty() {
            return false;
        }
        let title_lower = win.title.to_ascii_lowercase();
        guard
            .exclude_title_substrings
            .iter()
            .any(|needle| !needle.is_empty() && title_lower.contains(needle))
    }

    /// Returns a snapshot of currently excluded PIDs (useful for diagnostics/tests).
    pub fn excluded_pids(&self) -> Vec<u32> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.exclude_pids.iter().copied().collect()
    }
}

/// Evaluates both the static [`DesktopScopeFilter`] and any dynamic
/// [`LiveDesktopExclusions`] registry against `win`.
pub fn window_allowed_for_capture(
    scope: &DesktopScopeFilter,
    live_exclusions: Option<&LiveDesktopExclusions>,
    win: &DesktopWindowInfo,
) -> bool {
    if live_exclusions.is_some_and(|ex| ex.is_excluded(win)) {
        return false;
    }
    scope.allows_window(win)
}

/// Maximum UTF-16LE clipboard bytes decoded during transient mixed-mode correlation.
pub const MAX_CLIPBOARD_DECODE_BYTES: usize = 65_536;

/// Safely decodes a Windows `CF_UNICODETEXT` UTF-16LE byte buffer up to the
/// first NUL code unit, bounded to [`MAX_CLIPBOARD_DECODE_BYTES`].
pub fn decode_utf16le_clipboard_bytes(raw: &[u8]) -> Option<String> {
    let limit = raw.len().min(MAX_CLIPBOARD_DECODE_BYTES);
    let mut units = Vec::with_capacity(limit / 2);
    for pair in raw[..limit].as_chunks::<2>().0 {
        let u = u16::from_le_bytes(*pair);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    if units.is_empty() {
        return None;
    }
    let decoded = String::from_utf16_lossy(&units);
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Returns `true` when raw clipboard text matches high-confidence credential or
/// secret patterns whose plaintext must never be persisted or logged.
pub fn clipboard_text_looks_sensitive(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("bearer ")
        || lower.starts_with("basic ")
        || lower.starts_with("-----begin ")
        || trimmed.starts_with("sk-")
        || trimmed.starts_with("ghp_")
        || trimmed.starts_with("gho_")
        || trimmed.starts_with("github_pat_")
        || trimmed.starts_with("AKIA")
        || trimmed.starts_with("xoxb-")
        || trimmed.starts_with("xoxp-")
        || trimmed.starts_with("AIza")
    {
        return true;
    }
    // JWT shape: three dot-separated base64url segments starting with `eyJ`.
    if trimmed.starts_with("eyJ") {
        let mut segs = trimmed.split('.');
        if let (Some(h), Some(p), Some(s), None) =
            (segs.next(), segs.next(), segs.next(), segs.next())
            && h.len() >= 10
            && p.len() >= 10
            && s.len() >= 10
            && [h, p, s].iter().all(|part| {
                part.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=')
            })
        {
            return true;
        }
    }
    // URL containing inline `user:password@host` credentials.
    if let Some(scheme_pos) = trimmed.find("://") {
        let after_scheme = &trimmed[scheme_pos + 3..];
        let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        if let Some((userinfo, _)) = authority.split_once('@')
            && userinfo.contains(':')
        {
            return true;
        }
    }
    false
}

/// Classifies transient clipboard text into `(optional_non_sensitive_plaintext, value_hash, sensitive)`.
///
/// Sensitive text NEVER returns plaintext (`None`) while still computing the
/// non-reversible fingerprint so `Ctrl+C` -> `Ctrl+V` variable correlation works
/// without exposing secrets.
pub fn sanitize_clipboard_text(
    raw: &str,
    force_sensitive: bool,
) -> Option<(Option<String>, Option<String>, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sensitive = force_sensitive || clipboard_text_looks_sensitive(trimmed);
    let value_hash = fingerprint_value(trimmed);
    let plaintext = if sensitive {
        None
    } else {
        Some(trimmed.to_string())
    };
    Some((plaintext, value_hash, sensitive))
}

/// Structured cross-app clipboard / copy / paste signal emitted when
/// [`DesktopLiveOptions::emit_clipboard_hooks`] is enabled (Phase S4 mixed mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCopyPasteSignal {
    ClipboardChanged {
        seq: u32,
        text: Option<String>,
        value_hash: Option<String>,
        sensitive: bool,
    },
    Copy {
        window: DesktopWindowInfo,
        locator: Option<RecordedDesktopLocator>,
        field: Option<String>,
        value: Option<String>,
        value_hash: Option<String>,
        sensitive: bool,
        hint: Option<String>,
    },
    Paste {
        window: DesktopWindowInfo,
        focused_locator: Option<RecordedDesktopLocator>,
        focused_sensitive: bool,
        clipboard_text: Option<String>,
        clipboard_hash: Option<String>,
        clipboard_sensitive: bool,
    },
}

/// Focused-control metadata captured at the instant `Ctrl+C` is pressed on a
/// native desktop window, awaiting clipboard sequence settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDesktopCopyMeta {
    pub window: DesktopWindowInfo,
    pub locator: Option<RecordedDesktopLocator>,
    pub field: Option<String>,
    pub sensitive: bool,
    pub hint: Option<String>,
}

/// Pure outcome of settling a pending Windows desktop `Ctrl+C` capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedDesktopCopy {
    /// The OS clipboard sequence advanced with non-empty Unicode text.
    CopySignal(Box<DesktopCopyPasteSignal>),
    /// Either the OS clipboard sequence did not advance (no-op, empty selection,
    /// or terminal interrupt) or the new clipboard payload contained no Unicode
    /// text (e.g. an image or file); preserve a literal `desktop.press: Ctrl+C`
    /// instead of attributing stale clipboard contents to the focused control.
    LiteralPress { window: DesktopWindowInfo },
}

/// Resolves a pending desktop `Ctrl+C` capture into either a
/// [`DesktopCopyPasteSignal::Copy`] or a literal [`ResolvedDesktopCopy::LiteralPress`].
///
/// When `clipboard_changed` is `false` (i.e. `GetClipboardSequenceNumber()` did
/// not advance), this function NEVER attributes `clipboard_text` to the focused
/// control, preventing stale clipboard values from shadowing an earlier source.
pub fn resolve_desktop_copy_capture(
    meta: PendingDesktopCopyMeta,
    clipboard_changed: bool,
    clipboard_text: Option<&str>,
) -> ResolvedDesktopCopy {
    if !clipboard_changed {
        return ResolvedDesktopCopy::LiteralPress {
            window: meta.window,
        };
    }
    match clipboard_text.and_then(|s| sanitize_clipboard_text(s, meta.sensitive)) {
        Some((value, value_hash, sensitive)) => {
            ResolvedDesktopCopy::CopySignal(Box::new(DesktopCopyPasteSignal::Copy {
                window: meta.window,
                locator: meta.locator,
                field: meta.field,
                value,
                value_hash,
                sensitive,
                hint: meta.hint,
            }))
        }
        None => ResolvedDesktopCopy::LiteralPress {
            window: meta.window,
        },
    }
}

/// Structured non-fatal warning emitted during live desktop capture (for example
/// UIPI `E_ACCESSDENIED` when targeting an elevated administrator window).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopRecordWarning {
    pub code: String,
    pub message: String,
    pub hwnd: isize,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Live incremental update delivered to `da studio` or Phase S4 `MixedRecorder`.
#[derive(Debug, Clone)]
pub struct DesktopLiveUpdate {
    pub event: Option<RecordedEvent>,
    pub window: Option<DesktopWindowInfo>,
    pub step_summary: Option<Value>,
    pub step_count: usize,
    pub paused: bool,
    pub warning: Option<DesktopRecordWarning>,
    pub copy_paste: Option<DesktopCopyPasteSignal>,
    /// When `true`, `event` replaces the previous desktop click (e.g., double-click upgrade).
    pub replace_last_event: bool,
}

/// Configuration for [`record_desktop_live`].
#[derive(Clone, Default)]
pub struct DesktopLiveOptions {
    /// Optional executable + arguments to launch before starting live capture.
    pub launch_command: Vec<String>,
    /// Window inclusion/exclusion filter.
    pub scope: DesktopScopeFilter,
    /// Optional thread-safe live exclusion registry (used by Phase S4 `MixedRecorder`
    /// to exclude managed browser PIDs/HWNDs dynamically).
    pub live_exclusions: Option<Arc<LiveDesktopExclusions>>,
    /// Optional YAML `name:` override.
    pub case_name: Option<String>,
    /// Optional output YAML file path.
    pub out_path: Option<PathBuf>,
    /// Optional directory where visual fallback crops (`rec-step-N.png`) are written.
    /// Defaults to `<out_path.parent()>/assets` when `out_path` is set, else `assets`.
    pub assets_dir: Option<PathBuf>,
    /// Optional cap on captured raw events before stopping automatically.
    pub max_events: Option<usize>,
    /// Optional recording timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Suppress stderr status prompts (for example in `--output json` mode).
    pub quiet: bool,
    /// When `true`, skips writing `out_path` so a parent coordinator (`MixedRecorder`)
    /// performs unified synthesis and file emission.
    pub skip_synthesis_write: bool,
    /// When `true`, watches Windows clipboard sequence changes in memory and emits
    /// structured `DesktopCopyPasteSignal` updates on `Ctrl+C` / `Ctrl+V` for
    /// cross-app variable correlation.
    pub emit_clipboard_hooks: bool,
    /// External cooperative stop flag (also triggered by pressing `F10`).
    pub stop_flag: Option<Arc<AtomicBool>>,
    /// External pause/resume flag (also toggled by pressing `F9`).
    pub paused_flag: Option<Arc<AtomicBool>>,
    /// Optional live event/state/warning callback.
    pub on_update: Option<Arc<dyn Fn(DesktopLiveUpdate) + Send + Sync>>,
}

/// Pure `Send` metadata describing a parent container used for `within:` scoping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectedContainer {
    pub automation_id: Option<String>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub class_name: Option<String>,
    pub nth: Option<u64>,
}

/// Pure `Send` snapshot of a single inspected UIA control.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectedControl {
    pub runtime_id: Vec<i32>,
    pub role: Option<String>,
    pub automation_id: Option<String>,
    pub name: Option<String>,
    pub class_name: Option<String>,
    pub is_password: bool,
    /// Live control value — guaranteed `None` when `is_password` or sensitive.
    pub value: Option<String>,
    pub within: Option<InspectedContainer>,
    pub nth: Option<u64>,
    pub bounds: Option<(i32, i32, i32, i32)>,
}

/// Returns `true` when `ctrl` represents a password or secret input whose
/// plaintext value and unmasked pixels must never be captured.
pub fn is_sensitive_desktop_control(ctrl: &InspectedControl) -> bool {
    if ctrl.is_password {
        return true;
    }
    let name_sensitive = ctrl
        .name
        .as_deref()
        .is_some_and(|n| is_auto_secret_column(n) || hint_looks_sensitive(Some(n)));
    let id_sensitive = ctrl
        .automation_id
        .as_deref()
        .is_some_and(|id| is_auto_secret_column(id) || hint_looks_sensitive(Some(id)));
    name_sensitive || id_sensitive
}

/// Returns `true` when `ctrl` appears to be an editable text-input surface.
pub fn is_editable_desktop_control(ctrl: &InspectedControl) -> bool {
    ctrl.role
        .as_deref()
        .is_some_and(|r| matches!(r, "Edit" | "Document" | "ComboBox"))
}

fn looks_like_volatile_automation_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return true;
    }
    // Purely long hex/GUID-like strings (32+ hex/dash chars) tend to change across sessions.
    let hex_or_dash = trimmed
        .bytes()
        .all(|b| b.is_ascii_hexdigit() || b == b'-' || b == b'{' || b == b'}');
    hex_or_dash && trimmed.len() >= 24
}

fn is_generic_surface_class(class_name: &str) -> bool {
    let lower = class_name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "" | "chrome_renderwidgethosthwnd"
            | "chrome_widgetwin_0"
            | "chrome_widgetwin_1"
            | "intermediate d3d window"
            | "wechatmainwndforpc"
            | "wechatloginwndforpc"
            | "chatwnd"
            | "qt5qwindowicon"
            | "qt6qwindowicon"
            | "directuihwnd"
            | "netuihwnd"
            | "hwndwrapper"
            | "windows.ui.core.corewindow"
            | "applicationframeinputsitewindow"
            | "sunawtframe"
            | "sunawtcanvas"
            | "sdl_app"
    ) || lower.starts_with("hwndwrapper[")
        || lower.starts_with("qt515")
}

/// Returns `true` when UIA produced only a generic/unlabeled custom-drawn canvas
/// (such as WeChat custom widgets or unlabeled Electron/Qt panes) where a visual
/// PNG crop fallback gives a much more reliable locator than raw UIA properties.
pub fn is_custom_drawn_or_generic_surface(ctrl: &InspectedControl) -> bool {
    let has_stable_id = ctrl
        .automation_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|id| !looks_like_volatile_automation_id(id));
    if has_stable_id {
        return false;
    }
    let has_usable_name = ctrl
        .name
        .as_deref()
        .map(str::trim)
        .is_some_and(|n| !n.is_empty() && n.chars().count() <= 120);
    let generic_role = ctrl
        .role
        .as_deref()
        .is_none_or(|r| matches!(r, "Pane" | "Window" | "Custom" | "Document" | "Group"));
    let generic_class = ctrl
        .class_name
        .as_deref()
        .is_none_or(is_generic_surface_class);

    if !has_usable_name && (generic_role || generic_class) {
        return true;
    }
    if generic_role && generic_class {
        return true;
    }
    false
}

fn container_to_within(container: &InspectedContainer) -> Option<RecordedDesktopWithin> {
    let auto_id = container
        .automation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !looks_like_volatile_automation_id(id))
        .map(str::to_string);
    let role = container
        .role
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let name = container
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 80)
        .map(str::to_string);
    let class_name = container
        .class_name
        .as_deref()
        .map(str::trim)
        .filter(|c| !is_generic_surface_class(c))
        .map(str::to_string);

    if auto_id.is_none() && (role.is_none() || name.is_none()) && class_name.is_none() {
        return None;
    }
    let fallback_class = if auto_id.is_none() && name.is_none() {
        class_name
    } else {
        None
    };
    Some(RecordedDesktopWithin {
        automation_id: auto_id,
        role,
        name,
        text: None,
        class_name: fallback_class,
        nth: container.nth,
    })
}

/// Returns `true` when [`synthesize_desktop_locator`] will consume a bounded visual
/// PNG crop fallback for `ctrl` (non-sensitive control lacking a stable
/// `automation_id`, semantic `role + name`, and non-generic `class_name`).
///
/// Checking this before calling the screen-crop helper ensures no orphaned
/// `assets/rec-step-N.png` files are written for controls resolved structurally.
pub fn needs_visual_crop_fallback(ctrl: &InspectedControl) -> bool {
    if is_sensitive_desktop_control(ctrl) {
        return false;
    }
    let has_stable_id = ctrl
        .automation_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|id| !looks_like_volatile_automation_id(id));
    if has_stable_id {
        return false;
    }
    let has_semantic_role_name = !is_custom_drawn_or_generic_surface(ctrl)
        && ctrl
            .role
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        && ctrl
            .name
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 120);
    if has_semantic_role_name {
        return false;
    }
    let has_meaningful_class = ctrl
        .class_name
        .as_deref()
        .map(str::trim)
        .is_some_and(|c| !is_generic_surface_class(c));
    !has_meaningful_class
}

/// Synthesizes the highest-stability `RecordedDesktopLocator` for an inspected
/// UIA control, following the `CH3` priority ladder:
/// 1. Stable `automation_id` (optionally scoped by `within`)
/// 2. Semantic `role + name` (with optional `within` container and `nth`)
/// 3. Meaningful non-generic `class_name` (+ `role` + `nth` + `within`)
/// 4. Visual crop `image` fallback (never emitted for sensitive/password controls)
pub fn synthesize_desktop_locator(
    ctrl: &InspectedControl,
    fallback_image_rel: Option<String>,
) -> Option<RecordedDesktopLocator> {
    let within = ctrl.within.as_ref().and_then(container_to_within);
    let sensitive = is_sensitive_desktop_control(ctrl);

    // 1. Stable `automation_id`.
    if let Some(auto_id) = ctrl
        .automation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !looks_like_volatile_automation_id(id))
    {
        return Some(RecordedDesktopLocator {
            automation_id: Some(auto_id.to_string()),
            within,
            nth: ctrl.nth,
            ..Default::default()
        });
    }

    // 2. Semantic `role + name` (excluding generic surface panes when custom-drawn).
    if !is_custom_drawn_or_generic_surface(ctrl)
        && let (Some(role), Some(name)) = (
            ctrl.role
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            ctrl.name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 120),
        )
    {
        return Some(RecordedDesktopLocator {
            role: Some(role.to_string()),
            name: Some(name.to_string()),
            within,
            nth: ctrl.nth,
            ..Default::default()
        });
    }

    // 3. Meaningful `class_name` + optional `role` / `nth` (non-generic surfaces).
    if let Some(class_name) = ctrl
        .class_name
        .as_deref()
        .map(str::trim)
        .filter(|c| !is_generic_surface_class(c))
    {
        return Some(RecordedDesktopLocator {
            role: ctrl
                .role
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            class_name: Some(class_name.to_string()),
            within,
            nth: ctrl.nth,
            ..Default::default()
        });
    }

    // 4. Visual crop fallback for custom-drawn controls (strictly forbidden for passwords!).
    if !sensitive
        && let Some(img) = fallback_image_rel
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(RecordedDesktopLocator {
            image: Some(img.to_string()),
            ..Default::default()
        });
    }

    // 5. Last-resort structural fallback (for example a sensitive Edit lacking id/name).
    if let Some(role) = ctrl
        .role
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(RecordedDesktopLocator {
            role: Some(role.to_string()),
            name: ctrl
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 120)
                .map(str::to_string),
            class_name: ctrl
                .class_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            within,
            nth: ctrl.nth,
            ..Default::default()
        });
    }

    None
}

/// Special recorder control hotkeys intercepted before step emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecorderHotkey {
    /// `F9`: toggle pause / resume.
    TogglePause,
    /// `F10`: stop recording cleanly.
    Stop,
    /// `Ctrl+Shift+E`: extract text under cursor into `desktop.read` + `save:`.
    ExtractUnderCursor,
}

/// Detects reserved global desktop recorder hotkeys from modifier state + Win32 VK code.
pub fn classify_recorder_hotkey(
    ctrl: bool,
    alt: bool,
    shift: bool,
    vk: u16,
) -> Option<RecorderHotkey> {
    // VK_F9 = 0x78, VK_F10 = 0x79, VK_E = 0x45.
    if vk == 0x78 && !ctrl && !alt && !shift {
        return Some(RecorderHotkey::TogglePause);
    }
    if vk == 0x79 && !ctrl && !alt && !shift {
        return Some(RecorderHotkey::Stop);
    }
    if vk == 0x45 && ctrl && shift && !alt {
        return Some(RecorderHotkey::ExtractUnderCursor);
    }
    None
}

/// Maps a Win32 virtual-key code + modifier state into a canonical `desktop.press`
/// key chord (accepted by `drivers::desktop::parse_key_spec`), or returns `None`
/// when the keystroke is ordinary text typing.
pub fn classify_shortcut_chord(ctrl: bool, alt: bool, shift: bool, vk: u16) -> Option<String> {
    if classify_recorder_hotkey(ctrl, alt, shift, vk).is_some() {
        return None;
    }
    // Standalone modifier keys never emit a step on their own.
    if matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5) {
        return None;
    }

    let key_name: Option<String> = match vk {
        0x0D => Some("Enter".to_string()),
        0x09 => Some("Tab".to_string()),
        0x1B => Some("Esc".to_string()),
        0x08 if ctrl || alt => Some("Backspace".to_string()),
        0x2E if ctrl || alt => Some("Delete".to_string()),
        0x2D if ctrl || alt => Some("Insert".to_string()),
        0x24 if ctrl || alt => Some("Home".to_string()),
        0x23 if ctrl || alt => Some("End".to_string()),
        0x21 if ctrl || alt => Some("PageUp".to_string()),
        0x22 if ctrl || alt => Some("PageDown".to_string()),
        0x25 if ctrl || alt => Some("Left".to_string()),
        0x26 if ctrl || alt => Some("Up".to_string()),
        0x27 if ctrl || alt => Some("Right".to_string()),
        0x28 if ctrl || alt => Some("Down".to_string()),
        0x70..=0x7B => Some(format!("F{}", vk - 0x6F)),
        0x30..=0x39 if ctrl || alt => char::from_u32(u32::from(vk)).map(|c| c.to_string()),
        0x41..=0x5A if ctrl || alt => char::from_u32(u32::from(vk)).map(|c| c.to_string()),
        _ => None,
    };

    let main_key = key_name?;
    let mut parts: Vec<&str> = Vec::new();
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if parts.is_empty() {
        Some(main_key)
    } else {
        let mut chord = parts.join("+");
        chord.push('+');
        chord.push_str(&main_key);
        Some(chord)
    }
}

/// Returns `true` when `vk` (with no `Ctrl`/`Alt`) represents printable or editing
/// keystroke activity that should arm the [`TypingCommitTracker`].
pub fn is_typing_activity_vk(ctrl: bool, alt: bool, vk: u16) -> bool {
    if ctrl || alt {
        return false;
    }
    matches!(
        vk,
        0x08 // Backspace
            | 0x20 // Space
            | 0x2E // Delete
            | 0x30..=0x39 // 0-9
            | 0x41..=0x5A // A-Z
            | 0x60..=0x6F // Numpad
            | 0xBA..=0xC0 // OEM punctuation
            | 0xDB..=0xDF // OEM brackets/quotes
            | 0xE2 // OEM 102
            | 0xE5 // IME PROCESSKEY (CJK input composition)
    )
}

fn secret_hint_from_control(ctrl: &InspectedControl) -> Option<String> {
    ctrl.name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ctrl.automation_id.clone().filter(|s| !s.trim().is_empty()))
        .or_else(|| Some("DESKTOP_PASSWORD".to_string()))
}

/// Pure, deterministic state machine that buffers typing bursts on a focused
/// desktop control and emits a single `RecordedEvent::DesktopType` (containing
/// the full control value, matching `UIValuePattern::set_value` replay semantics
/// and `coalesce_events`) on focus loss, `Enter`/`Tab`, pause/stop, or an idle
/// pause (`DEFAULT_TYPING_IDLE_COMMIT_MS`).
#[derive(Debug, Default)]
pub struct TypingCommitTracker {
    active: Option<PendingTyping>,
}

#[derive(Debug, Clone)]
struct PendingTyping {
    window: DesktopWindowInfo,
    locator: RecordedDesktopLocator,
    runtime_id: Vec<i32>,
    role: Option<String>,
    automation_id: Option<String>,
    name: Option<String>,
    class_name: Option<String>,
    sensitive: bool,
    secret_hint: Option<String>,
    /// Pre-typing value captured BEFORE any keystroke via `prime_on_focus`.
    /// Always `None` for unprimed bursts (e.g., after `Tab` or after an idle flush)
    /// so post-keystroke values are never mistaken for a pre-typing baseline.
    initial_value: Option<String>,
    /// Latest verified non-sensitive value observed while this exact control held
    /// focus. Used as a safe fallback if focus moves away before flush runs.
    last_observed_value: Option<String>,
    had_keystrokes: bool,
    last_keystroke_ms: u64,
    last_value_refresh_ms: u64,
}

impl PendingTyping {
    fn matches_control(&self, fg_hwnd: isize, snap: &InspectedControl) -> bool {
        if self.window.hwnd != fg_hwnd {
            return false;
        }
        if !self.runtime_id.is_empty() && !snap.runtime_id.is_empty() {
            return self.runtime_id == snap.runtime_id;
        }
        if let (Some(a), Some(b)) = (
            self.automation_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !looks_like_volatile_automation_id(id)),
            snap.automation_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !looks_like_volatile_automation_id(id)),
        ) {
            return a == b && self.role == snap.role;
        }
        let has_identity = self.role.is_some()
            || self.automation_id.is_some()
            || self.name.is_some()
            || self.class_name.is_some();
        if !has_identity {
            return false;
        }
        self.role == snap.role
            && self.automation_id == snap.automation_id
            && self.name == snap.name
            && self.class_name == snap.class_name
    }

    fn apply_matching_snapshot(&mut self, snap: &InspectedControl, now_ms: u64) {
        self.last_value_refresh_ms = now_ms;
        if is_sensitive_desktop_control(snap) {
            self.sensitive = true;
            self.initial_value = None;
            self.last_observed_value = None;
            if self.secret_hint.is_none() {
                self.secret_hint = secret_hint_from_control(snap);
            }
            return;
        }
        if !self.sensitive {
            self.last_observed_value = snap.value.clone();
        }
    }
}

impl TypingCommitTracker {
    pub fn new() -> Self {
        Self { active: None }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn is_active_sensitive(&self) -> bool {
        self.active.as_ref().is_some_and(|p| p.sensitive)
    }

    pub fn active_window_hwnd(&self) -> Option<isize> {
        self.active.as_ref().map(|p| p.window.hwnd)
    }

    /// Returns `true` when `(fg_hwnd, snap)` refers to the exact control currently
    /// buffered by this tracker.
    pub fn matches_active(&self, fg_hwnd: isize, snap: &InspectedControl) -> bool {
        self.active
            .as_ref()
            .is_some_and(|p| p.matches_control(fg_hwnd, snap))
    }

    /// Returns `true` when the active non-sensitive typing burst should refresh its
    /// cached UIA control value (immediately after a keystroke so `WM_CHAR` settles,
    /// and periodically at `refresh_ms` cadence while typing continues).
    pub fn needs_value_refresh(&self, now_ms: u64, refresh_ms: u64) -> bool {
        self.active.as_ref().is_some_and(|p| {
            p.had_keystrokes
                && !p.sensitive
                && ((p.last_value_refresh_ms <= p.last_keystroke_ms
                    && now_ms > p.last_keystroke_ms)
                    || now_ms.saturating_sub(p.last_value_refresh_ms) >= refresh_ms)
        })
    }

    /// Primes the tracker when the operator clicks an editable control, storing
    /// its pre-typing value ONLY if the control is non-sensitive.
    pub fn prime_on_focus(
        &mut self,
        window: DesktopWindowInfo,
        ctrl: &InspectedControl,
        locator: RecordedDesktopLocator,
        now_ms: u64,
    ) {
        let sensitive = is_sensitive_desktop_control(ctrl);
        let secret_hint = if sensitive {
            secret_hint_from_control(ctrl)
        } else {
            None
        };
        let initial_value = if sensitive { None } else { ctrl.value.clone() };
        self.active = Some(PendingTyping {
            window,
            locator,
            runtime_id: ctrl.runtime_id.clone(),
            role: ctrl.role.clone(),
            automation_id: ctrl.automation_id.clone(),
            name: ctrl.name.clone(),
            class_name: ctrl.class_name.clone(),
            sensitive,
            secret_hint,
            initial_value: initial_value.clone(),
            last_observed_value: initial_value,
            had_keystrokes: false,
            last_keystroke_ms: now_ms,
            last_value_refresh_ms: now_ms,
        });
    }

    /// Starts tracking an unprimed typing burst (for example after `Tab` focus
    /// navigation or resuming typing in the same control after an idle flush).
    ///
    /// Because Windows may have already delivered the triggering keystroke into
    /// `ctrl.value`, `initial_value` stays `None` and the observed value is cached
    /// directly in `last_observed_value`.
    pub fn start_unprimed(
        &mut self,
        now_ms: u64,
        window: DesktopWindowInfo,
        ctrl: &InspectedControl,
        locator: RecordedDesktopLocator,
    ) {
        let sensitive = is_sensitive_desktop_control(ctrl);
        let secret_hint = if sensitive {
            secret_hint_from_control(ctrl)
        } else {
            None
        };
        let last_observed_value = if sensitive { None } else { ctrl.value.clone() };
        self.active = Some(PendingTyping {
            window,
            locator,
            runtime_id: ctrl.runtime_id.clone(),
            role: ctrl.role.clone(),
            automation_id: ctrl.automation_id.clone(),
            name: ctrl.name.clone(),
            class_name: ctrl.class_name.clone(),
            sensitive,
            secret_hint,
            initial_value: None,
            last_observed_value,
            had_keystrokes: true,
            last_keystroke_ms: now_ms,
            last_value_refresh_ms: now_ms,
        });
    }

    /// Refreshes the cached value from a focused UIA snapshot ONLY when `(fg_hwnd, snap)`
    /// matches the currently tracked control. Returns `true` if it matched.
    pub fn observe_focused_value(
        &mut self,
        fg_hwnd: isize,
        snap: &InspectedControl,
        now_ms: u64,
    ) -> bool {
        let Some(pending) = self.active.as_mut() else {
            return false;
        };
        if !pending.matches_control(fg_hwnd, snap) {
            return false;
        }
        pending.apply_matching_snapshot(snap, now_ms);
        true
    }

    /// Marks keystroke activity on the currently active buffer when UIA inspection
    /// is skipped (sensitive control) or temporarily unavailable.
    pub fn touch_keystroke(&mut self, now_ms: u64) {
        if let Some(pending) = self.active.as_mut() {
            pending.had_keystrokes = true;
            pending.last_keystroke_ms = now_ms;
        }
    }

    /// Records a typing keystroke on the currently active control (refreshing its
    /// cached value when `ctrl` matches), or starts an unprimed burst when the
    /// operator began typing without a preceding recorded click.
    pub fn note_keystroke(
        &mut self,
        now_ms: u64,
        window: DesktopWindowInfo,
        ctrl: Option<&InspectedControl>,
        locator: Option<RecordedDesktopLocator>,
    ) {
        if let Some(pending) = self.active.as_mut()
            && pending.window.hwnd == window.hwnd
        {
            match ctrl {
                Some(c) if pending.matches_control(window.hwnd, c) => {
                    pending.had_keystrokes = true;
                    pending.last_keystroke_ms = now_ms;
                    pending.apply_matching_snapshot(c, now_ms);
                    return;
                }
                None => {
                    pending.had_keystrokes = true;
                    pending.last_keystroke_ms = now_ms;
                    return;
                }
                Some(_) => {}
            }
        }
        if let (Some(c), Some(loc)) = (ctrl, locator) {
            self.start_unprimed(now_ms, window, c, loc);
        }
    }

    /// Returns `true` when a typing burst has been idle for at least `idle_ms`.
    pub fn is_idle_ready(&self, now_ms: u64, idle_ms: u64) -> bool {
        self.active.as_ref().is_some_and(|p| {
            p.had_keystrokes && now_ms.saturating_sub(p.last_keystroke_ms) >= idle_ms
        })
    }

    /// Commits any buffered typing burst using an optional `(fg_hwnd, focused_snap)`
    /// read at flush time and clears the active buffer.
    ///
    /// `focused` is accepted ONLY when it matches the active control's window HWND
    /// and UIA identity (`runtime_id` / structural fields); otherwise the tracker
    /// falls back to the last verified value cached while the control still held
    /// focus. Emits the full control value so `desktop.type` (`UIValuePattern::set_value`)
    /// and `coalesce_events` preserve complete input across idle pauses.
    pub fn flush_with_snapshot(
        &mut self,
        focused: Option<(isize, &InspectedControl)>,
    ) -> Option<(DesktopWindowInfo, RecordedEvent)> {
        let mut pending = self.active.take()?;
        if !pending.had_keystrokes {
            return None;
        }
        if let Some((fg_hwnd, snap)) = focused
            && pending.matches_control(fg_hwnd, snap)
        {
            pending.apply_matching_snapshot(snap, pending.last_value_refresh_ms);
        }
        if pending.sensitive {
            let hint = pending
                .secret_hint
                .or_else(|| Some("DESKTOP_PASSWORD".to_string()));
            return Some((
                pending.window,
                RecordedEvent::DesktopType {
                    locator: pending.locator,
                    text: String::new(),
                    sensitive: true,
                    secret_hint: hint,
                    value_hash: None,
                },
            ));
        }

        let final_val = pending.last_observed_value?;
        if final_val.is_empty() {
            return None;
        }
        if pending.initial_value.as_deref() == Some(final_val.as_str()) {
            return None;
        }
        let value_hash = fingerprint_value(&final_val);
        Some((
            pending.window,
            RecordedEvent::DesktopType {
                locator: pending.locator,
                text: final_val,
                sensitive: false,
                secret_hint: None,
                value_hash,
            },
        ))
    }
}

/// Crops a bounded opaque RGBA sub-rectangle around `(center_x, center_y)` and
/// encodes it to PNG bytes without panicking on edge coordinates or tiny windows.
#[cfg(feature = "desktop")]
pub fn crop_rgba_to_png(
    rgba: &[u8],
    img_w: u32,
    img_h: u32,
    center_x: i32,
    center_y: i32,
    crop_w: u32,
    crop_h: u32,
) -> Result<Vec<u8>, String> {
    if img_w == 0 || img_h == 0 || crop_w == 0 || crop_h == 0 {
        return Err("cannot crop empty image dimensions".to_string());
    }
    let expected_len = (img_w as usize)
        .saturating_mul(img_h as usize)
        .saturating_mul(4);
    if rgba.len() < expected_len {
        return Err("incomplete RGBA buffer for visual crop".to_string());
    }

    let w = crop_w.min(img_w);
    let h = crop_h.min(img_h);
    let max_x = img_w.saturating_sub(w) as i64;
    let max_y = img_h.saturating_sub(h) as i64;
    let left = (i64::from(center_x) - i64::from(w / 2)).clamp(0, max_x) as u32;
    let top = (i64::from(center_y) - i64::from(h / 2)).clamp(0, max_y) as u32;

    let mut cropped = Vec::with_capacity((w as usize).saturating_mul(h as usize).saturating_mul(4));
    for row in top..(top + h) {
        let row_start = (row as usize)
            .saturating_mul(img_w as usize)
            .saturating_add(left as usize)
            .saturating_mul(4);
        let row_end = row_start.saturating_add((w as usize).saturating_mul(4));
        if row_end > expected_len {
            return Err("visual crop row out of bounds".to_string());
        }
        for px in rgba[row_start..row_end].as_chunks::<4>().0 {
            // GDI PrintWindow can leave alpha at 0; normalize to fully opaque.
            cropped.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }

    let mut png_bytes = Vec::new();
    {
        let writer = std::io::BufWriter::new(&mut png_bytes);
        let mut encoder = png::Encoder::new(writer, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png_writer = encoder
            .write_header()
            .map_err(|err| format!("PNG crop header error: {err}"))?;
        png_writer
            .write_image_data(&cropped)
            .map_err(|err| format!("PNG crop encode error: {err}"))?;
    }
    Ok(png_bytes)
}

/// Summarizes one desktop `RecordedEvent` into a compact redacted JSON object for
/// live `/ws/studio` feeds (never containing sensitive plaintext).
pub fn summarize_desktop_event_for_ui(event: &RecordedEvent) -> Value {
    match event {
        RecordedEvent::DesktopLaunch {
            command,
            window_title_contains,
            ..
        } => json!({
            "kind": "desktop.launch",
            "summary": format!(
                "启动桌面应用 {}",
                window_title_contains.as_deref().unwrap_or(command)
            ),
        }),
        RecordedEvent::DesktopAttach {
            executable,
            title_contains,
        } => json!({
            "kind": "desktop.attach",
            "summary": format!(
                "切换桌面窗口 {}",
                title_contains
                    .as_deref()
                    .or(executable.as_deref())
                    .unwrap_or("desktop")
            ),
        }),
        RecordedEvent::DesktopClick { locator, button } => {
            let btn_label = match button.as_deref() {
                Some("right") => "右键点击",
                Some("double") => "双击",
                _ => "点击",
            };
            let target = describe_desktop_locator(locator);
            json!({
                "kind": "desktop.click",
                "summary": format!("{btn_label} {target}"),
                "visual_fallback": locator.image.is_some(),
                "image": locator.image,
            })
        }
        RecordedEvent::DesktopType {
            locator, sensitive, ..
        } => {
            let target = describe_desktop_locator(locator);
            json!({
                "kind": "desktop.type",
                "summary": if *sensitive {
                    format!("输入密码/敏感值 -> {target} (${{env:...}})")
                } else {
                    format!("输入文本 -> {target}")
                },
                "sensitive": sensitive,
            })
        }
        RecordedEvent::DesktopPress { key } => json!({
            "kind": "desktop.press",
            "summary": format!("快捷键 {key}"),
        }),
        RecordedEvent::DesktopRead {
            locator,
            field,
            sensitive,
            ..
        } => {
            let target = describe_desktop_locator(locator);
            json!({
                "kind": "desktop.read",
                "summary": format!(
                    "提取文本 ({}) <- {target}",
                    field.as_deref().unwrap_or("name")
                ),
                "sensitive": sensitive,
            })
        }
        RecordedEvent::DesktopCopy {
            locator, sensitive, ..
        } => {
            let target = describe_desktop_locator(locator);
            json!({
                "kind": "desktop.copy",
                "summary": format!("复制文本 <- {target}（待跨应用关联）"),
                "sensitive": sensitive,
            })
        }
        _ => json!({
            "kind": "desktop",
            "summary": "桌面操作",
        }),
    }
}

fn describe_desktop_locator(loc: &RecordedDesktopLocator) -> String {
    if let Some(img) = loc.image.as_deref().filter(|s| !s.is_empty()) {
        return format!("[图像锚点 {img}]");
    }
    if let Some(ocr) = loc.ocr.as_deref().filter(|s| !s.is_empty()) {
        return format!("[OCR \"{ocr}\"]");
    }
    if let Some(id) = loc.automation_id.as_deref().filter(|s| !s.is_empty()) {
        return format!("#{id}");
    }
    if let (Some(role), Some(name)) = (
        loc.role.as_deref().filter(|s| !s.is_empty()),
        loc.name.as_deref().filter(|s| !s.is_empty()),
    ) {
        return format!("{role} \"{name}\"");
    }
    if let Some(class_name) = loc.class_name.as_deref().filter(|s| !s.is_empty()) {
        return format!(".{class_name}");
    }
    loc.role
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("控件")
        .to_string()
}

/// Enumerates currently visible top-level native desktop windows (`hwnd`, `pid`,
/// `executable`, `title`, `class_name`, `width`, `height`). Returns an empty list
/// on non-Windows targets or when built without `--features desktop`.
pub fn enumerate_visible_windows() -> Vec<DesktopWindowInfo> {
    #[cfg(all(windows, feature = "desktop"))]
    {
        win_live::enumerate_visible_windows_win32()
    }
    #[cfg(not(all(windows, feature = "desktop")))]
    {
        Vec::new()
    }
}

/// Runs a live native point-and-click desktop recording session and synthesizes a
/// deterministic `da lint`-clean YAML flow.
pub fn record_desktop_live(options: &DesktopLiveOptions) -> Result<RecordResult, String> {
    #[cfg(all(windows, feature = "desktop"))]
    {
        win_live::record_desktop_live_win32(options)
    }
    #[cfg(not(all(windows, feature = "desktop")))]
    {
        let _ = options;
        Err(desktop_live_unavailable_reason()
            .unwrap_or("live native desktop recording is not available on this target")
            .to_string())
    }
}

#[cfg(all(windows, feature = "desktop"))]
mod win_live {
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Once, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    use uiautomation::UIAutomation;
    use uiautomation::core::{UIElement, UITreeWalker};
    use uiautomation::patterns::{UILegacyIAccessiblePattern, UIValuePattern};
    use uiautomation::types::{ControlType, Point};
    use winsafe::prelude::Handle;
    use winsafe::{HCLIPBOARD, HWND, POINT, co};

    use super::{
        DEFAULT_FALLBACK_CROP_HEIGHT, DEFAULT_FALLBACK_CROP_WIDTH, DEFAULT_TYPING_IDLE_COMMIT_MS,
        DOUBLE_CLICK_MAX_MS, DOUBLE_CLICK_MAX_PX, DesktopCopyPasteSignal, DesktopLiveOptions,
        DesktopLiveUpdate, DesktopRecordWarning, DesktopWindowInfo, InspectedContainer,
        InspectedControl, PendingDesktopCopyMeta, RecorderHotkey, ResolvedDesktopCopy,
        TYPING_VALUE_REFRESH_MS, TypingCommitTracker, classify_recorder_hotkey,
        classify_shortcut_chord, crop_rgba_to_png, decode_utf16le_clipboard_bytes,
        is_editable_desktop_control, is_sensitive_desktop_control, is_typing_activity_vk,
        needs_visual_crop_fallback, resolve_desktop_copy_capture, sanitize_clipboard_text,
        summarize_desktop_event_for_ui, synthesize_desktop_locator, window_allowed_for_capture,
    };
    use crate::record::{
        RecordResult, RecordedEvent, fingerprint_value, synthesize_recording, write_yaml_output,
    };

    const E_ACCESSDENIED_HRESULT: i32 = 0x8007_0005_u32 as i32;
    const POLL_CADENCE: Duration = Duration::from_millis(20);
    const UIA_CALL_TIMEOUT: Duration = Duration::from_millis(850);
    const PENDING_COPY_SETTLE_TIMEOUT: Duration = Duration::from_millis(300);

    struct PendingDesktopCopyCapture {
        meta: PendingDesktopCopyMeta,
        started_at: Instant,
    }

    fn clipboard_sequence_number() -> u32 {
        HCLIPBOARD::NULL.GetClipboardSequenceNumber()
    }

    fn read_clipboard_unicode_text() -> Option<String> {
        let clip = HWND::NULL.OpenClipboard().ok()?;
        let bytes = clip.GetClipboardData(co::CF::UNICODETEXT).ok()?;
        decode_utf16le_clipboard_bytes(&bytes)
    }

    fn emit_copy_paste_signal(
        signal: DesktopCopyPasteSignal,
        step_count: usize,
        paused_flag: &Arc<AtomicBool>,
        on_update: &Option<Arc<dyn Fn(DesktopLiveUpdate) + Send + Sync>>,
    ) {
        if let Some(cb) = on_update {
            cb(DesktopLiveUpdate {
                event: None,
                window: None,
                step_summary: None,
                step_count,
                paused: paused_flag.load(Ordering::SeqCst),
                warning: None,
                copy_paste: Some(signal),
                replace_last_event: false,
            });
        }
    }

    static LIVE_DPI_INIT: Once = Once::new();

    fn is_helper_window_class(class_name: &str) -> bool {
        let lower = class_name.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "tooltips_class32"
                | "sysshadow"
                | "ime"
                | "msctfime ui"
                | "cicerouiwndframe"
                | "progman"
                | "workerw"
                | "shell_traywnd"
                | "shell_secondarytraywnd"
                | "windows.ui.core.corewindow"
        )
    }

    fn build_pid_executable_map() -> HashMap<u32, String> {
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        let mut map = HashMap::new();
        for (pid, proc_info) in sys.processes() {
            let name = proc_info.name().to_string_lossy().trim().to_string();
            if !name.is_empty() {
                map.insert(pid.as_u32(), name);
            }
        }
        map
    }

    fn lookup_executable(cache: &mut HashMap<u32, String>, pid: u32) -> String {
        if let Some(found) = cache.get(&pid) {
            return found.clone();
        }
        let mut sys = System::new();
        let spid = Pid::from_u32(pid);
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[spid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        let name = sys
            .process(spid)
            .map(|p| p.name().to_string_lossy().trim().to_string())
            .unwrap_or_default();
        if !name.is_empty() {
            cache.insert(pid, name.clone());
        }
        name
    }

    fn inspect_hwnd_info(
        hwnd: HWND,
        pid_cache: &mut HashMap<u32, String>,
    ) -> Option<DesktopWindowInfo> {
        let raw_hwnd = hwnd.ptr() as isize;
        if raw_hwnd == 0 {
            return None;
        }
        let (_, pid) = hwnd.GetWindowThreadProcessId();
        if pid == 0 {
            return None;
        }
        let title = hwnd.GetWindowText().unwrap_or_default().trim().to_string();
        let class_name = hwnd.GetClassName().unwrap_or_default().trim().to_string();
        let (width, height) = hwnd
            .GetWindowRect()
            .map(|rc| {
                (
                    (rc.right - rc.left).max(0) as u32,
                    (rc.bottom - rc.top).max(0) as u32,
                )
            })
            .unwrap_or((0, 0));
        let executable = lookup_executable(pid_cache, pid);
        Some(DesktopWindowInfo {
            hwnd: raw_hwnd,
            pid,
            executable,
            title,
            class_name,
            width,
            height,
        })
    }

    pub(super) fn enumerate_visible_windows_win32() -> Vec<DesktopWindowInfo> {
        let mut pid_map = build_pid_executable_map();
        let mut out = Vec::new();
        let _ = winsafe::EnumWindows(|hwnd| {
            if !hwnd.IsWindowVisible() || hwnd.IsIconic() {
                return true;
            }
            let (_, pid) = hwnd.GetWindowThreadProcessId();
            if pid == 0 {
                return true;
            }
            let title = hwnd.GetWindowText().unwrap_or_default().trim().to_string();
            if title.is_empty() {
                return true;
            }
            let class_name = hwnd.GetClassName().unwrap_or_default().trim().to_string();
            if is_helper_window_class(&class_name) {
                return true;
            }
            let (width, height) = hwnd
                .GetWindowRect()
                .map(|rc| {
                    (
                        (rc.right - rc.left).max(0) as u32,
                        (rc.bottom - rc.top).max(0) as u32,
                    )
                })
                .unwrap_or((0, 0));
            if width < 40 || height < 24 {
                return true;
            }
            let executable = lookup_executable(&mut pid_map, pid);
            out.push(DesktopWindowInfo {
                hwnd: hwnd.ptr() as isize,
                pid,
                executable,
                title,
                class_name,
                width,
                height,
            });
            true
        });
        out.sort_by(|a, b| {
            a.executable
                .to_ascii_lowercase()
                .cmp(&b.executable.to_ascii_lowercase())
                .then_with(|| {
                    a.title
                        .to_ascii_lowercase()
                        .cmp(&b.title.to_ascii_lowercase())
                })
                .then_with(|| a.hwnd.cmp(&b.hwnd))
        });
        out
    }

    fn control_type_to_canonical_role(ct: ControlType) -> Option<&'static str> {
        match ct {
            ControlType::Button => Some("Button"),
            ControlType::Calendar => Some("Calendar"),
            ControlType::CheckBox => Some("CheckBox"),
            ControlType::ComboBox => Some("ComboBox"),
            ControlType::Edit => Some("Edit"),
            ControlType::Hyperlink => Some("Hyperlink"),
            ControlType::Image => Some("Image"),
            ControlType::ListItem => Some("ListItem"),
            ControlType::List => Some("List"),
            ControlType::Menu => Some("Menu"),
            ControlType::MenuBar => Some("MenuBar"),
            ControlType::MenuItem => Some("MenuItem"),
            ControlType::ProgressBar => Some("ProgressBar"),
            ControlType::RadioButton => Some("RadioButton"),
            ControlType::ScrollBar => Some("ScrollBar"),
            ControlType::Slider => Some("Slider"),
            ControlType::Spinner => Some("Spinner"),
            ControlType::StatusBar => Some("StatusBar"),
            ControlType::Tab => Some("Tab"),
            ControlType::TabItem => Some("TabItem"),
            ControlType::Text => Some("Text"),
            ControlType::ToolBar => Some("ToolBar"),
            ControlType::ToolTip => Some("ToolTip"),
            ControlType::Tree => Some("Tree"),
            ControlType::TreeItem => Some("TreeItem"),
            ControlType::Custom => Some("Custom"),
            ControlType::Group => Some("Group"),
            ControlType::Thumb => Some("Thumb"),
            ControlType::DataGrid => Some("DataGrid"),
            ControlType::DataItem => Some("DataItem"),
            ControlType::Document => Some("Document"),
            ControlType::SplitButton => Some("SplitButton"),
            ControlType::Window => Some("Window"),
            ControlType::Pane => Some("Pane"),
            ControlType::Header => Some("Header"),
            ControlType::HeaderItem => Some("HeaderItem"),
            ControlType::Table => Some("Table"),
            ControlType::TitleBar => Some("TitleBar"),
            ControlType::Separator => Some("Separator"),
            ControlType::SemanticZoom => Some("SemanticZoom"),
            ControlType::AppBar => Some("AppBar"),
        }
    }

    #[derive(Debug)]
    enum UiaInspectOutcome {
        Ok(Box<InspectedControl>),
        AccessDenied,
        Unavailable,
    }

    type UiaJob = Box<dyn FnOnce(&UIAutomation) + Send>;

    struct UiaInspectWorker {
        tx: Option<mpsc::SyncSender<UiaJob>>,
        join: Option<JoinHandle<()>>,
        detached: bool,
    }

    impl UiaInspectWorker {
        fn new() -> Result<Self, String> {
            LIVE_DPI_INIT.call_once(|| {
                let _ = win_screenshot::capture::capture_window(0);
            });
            let (tx, rx) = mpsc::sync_channel::<UiaJob>(16);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let join = thread::Builder::new()
                .name("da-desktop-rec-uia".to_string())
                .spawn(move || {
                    let automation = match UIAutomation::new() {
                        Ok(auto) => {
                            let _ = ready_tx.send(Ok(()));
                            auto
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(format!(
                                "could not initialize Windows UI Automation recorder worker: {err}"
                            )));
                            return;
                        }
                    };
                    while let Ok(job) = rx.recv() {
                        job(&automation);
                    }
                })
                .map_err(|err| format!("could not spawn desktop UIA recorder worker: {err}"))?;

            match ready_rx.recv() {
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
                    Err(format!("desktop UIA recorder worker exited early: {err}"))
                }
            }
        }

        fn call_with_timeout<R, F>(&mut self, f: F) -> Option<R>
        where
            R: Send + 'static,
            F: FnOnce(&UIAutomation) -> R + Send + 'static,
        {
            let tx = self.tx.as_ref()?;
            let (res_tx, res_rx) = mpsc::sync_channel::<R>(1);
            if tx
                .try_send(Box::new(move |auto| {
                    let _ = res_tx.send(f(auto));
                }))
                .is_err()
            {
                return None;
            }
            match res_rx.recv_timeout(UIA_CALL_TIMEOUT) {
                Ok(val) => Some(val),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Replace stalled COM thread so slow third-party apps never block teardown.
                    if let Ok(fresh) = Self::new() {
                        self.detached = true;
                        *self = fresh;
                    }
                    None
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            }
        }

        fn inspect_point(&mut self, x: i32, y: i32) -> UiaInspectOutcome {
            self.call_with_timeout(
                move |auto| match auto.element_from_point(Point::new(x, y)) {
                    Ok(el) => {
                        UiaInspectOutcome::Ok(Box::new(extract_control_snapshot(auto, &el, false)))
                    }
                    Err(err) if err.code() == E_ACCESSDENIED_HRESULT => {
                        UiaInspectOutcome::AccessDenied
                    }
                    Err(_) => UiaInspectOutcome::Unavailable,
                },
            )
            .unwrap_or(UiaInspectOutcome::Unavailable)
        }

        fn inspect_focused(&mut self, skip_value_read: bool) -> UiaInspectOutcome {
            self.call_with_timeout(move |auto| match auto.get_focused_element() {
                Ok(el) => UiaInspectOutcome::Ok(Box::new(extract_control_snapshot(
                    auto,
                    &el,
                    skip_value_read,
                ))),
                Err(err) if err.code() == E_ACCESSDENIED_HRESULT => UiaInspectOutcome::AccessDenied,
                Err(_) => UiaInspectOutcome::Unavailable,
            })
            .unwrap_or(UiaInspectOutcome::Unavailable)
        }
    }

    impl Drop for UiaInspectWorker {
        fn drop(&mut self) {
            self.tx.take();
            if !self.detached
                && let Some(join) = self.join.take()
            {
                let _ = join.join();
            }
        }
    }

    fn extract_control_snapshot(
        auto: &UIAutomation,
        el: &UIElement,
        skip_value_read: bool,
    ) -> InspectedControl {
        let runtime_id = el.get_runtime_id().unwrap_or_default();
        let role = el
            .get_control_type()
            .ok()
            .and_then(control_type_to_canonical_role)
            .map(str::to_string);
        let automation_id = el
            .get_automation_id()
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let name = el
            .get_name()
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let class_name = el
            .get_classname()
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let is_password = el.is_password().unwrap_or(false);
        let bounds = el
            .get_bounding_rectangle()
            .ok()
            .map(|r| (r.get_left(), r.get_top(), r.get_right(), r.get_bottom()));

        let mut snapshot = InspectedControl {
            runtime_id,
            role,
            automation_id,
            name,
            class_name,
            is_password,
            value: None,
            within: None,
            nth: None,
            bounds,
        };

        // Hard password guard: never read `UIValuePattern` or legacy accessible value
        // when `is_password` or name/id sensitivity rules trigger!
        if !skip_value_read && !is_sensitive_desktop_control(&snapshot) {
            snapshot.value = read_element_text_value(el);
        }

        if let Ok(walker) = auto.get_control_view_walker() {
            snapshot.within = find_container_scope(&walker, el);
            snapshot.nth = compute_sibling_nth(&walker, el, &snapshot);
        }
        snapshot
    }

    fn read_element_text_value(el: &UIElement) -> Option<String> {
        if let Ok(vp) = el.get_pattern::<UIValuePattern>()
            && let Ok(val) = vp.get_value()
            && !val.is_empty()
        {
            return Some(val);
        }
        if let Ok(legacy) = el.get_pattern::<UILegacyIAccessiblePattern>()
            && let Ok(val) = legacy.get_value()
            && !val.is_empty()
        {
            return Some(val);
        }
        None
    }

    fn find_container_scope(walker: &UITreeWalker, el: &UIElement) -> Option<InspectedContainer> {
        let mut cursor = el.clone();
        for _ in 0..4 {
            let Ok(parent) = walker.get_parent(&cursor) else {
                break;
            };
            let role = parent
                .get_control_type()
                .ok()
                .and_then(control_type_to_canonical_role);
            if matches!(role, Some("Window" | "Pane") | None) {
                cursor = parent;
                continue;
            }
            let auto_id = parent
                .get_automation_id()
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let name = parent
                .get_name()
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s.chars().count() <= 80);
            let class_name = parent
                .get_classname()
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if auto_id.is_some() || (role.is_some() && name.is_some()) {
                return Some(InspectedContainer {
                    automation_id: auto_id,
                    role: role.map(str::to_string),
                    name,
                    class_name,
                    nth: None,
                });
            }
            cursor = parent;
        }
        None
    }

    fn compute_sibling_nth(
        walker: &UITreeWalker,
        el: &UIElement,
        snap: &InspectedControl,
    ) -> Option<u64> {
        // Count preceding siblings matching the same `(role, name)` or `(role, class_name)`
        // up to a tight cap so we emit `nth` only when disambiguation is actually needed.
        let mut matches_before = 0u64;
        let mut cur = el.clone();
        for _ in 0..24 {
            let Ok(prev) = walker.get_previous_sibling(&cur) else {
                break;
            };
            let prev_role = prev
                .get_control_type()
                .ok()
                .and_then(control_type_to_canonical_role);
            let role_same = prev_role == snap.role.as_deref();
            if role_same {
                if let Some(target_name) = snap.name.as_deref() {
                    if prev.get_name().ok().as_deref().map(str::trim) == Some(target_name) {
                        matches_before += 1;
                    }
                } else if let Some(target_class) = snap.class_name.as_deref()
                    && prev.get_classname().ok().as_deref().map(str::trim) == Some(target_class)
                {
                    matches_before += 1;
                }
            }
            cur = prev;
        }
        if matches_before > 0 {
            Some(matches_before)
        } else {
            None
        }
    }

    fn try_capture_visual_crop(
        hwnd: isize,
        win_left: i32,
        win_top: i32,
        screen_x: i32,
        screen_y: i32,
        assets_dir: &PathBuf,
        crop_index: usize,
    ) -> Result<String, i32> {
        let capture = match win_screenshot::capture::capture_window(hwnd) {
            Ok(buf) => buf,
            Err(err) => return Err(err.code().0),
        };
        let local_x = screen_x.saturating_sub(win_left);
        let local_y = screen_y.saturating_sub(win_top);
        let Ok(png_bytes) = crop_rgba_to_png(
            &capture.pixels,
            capture.width,
            capture.height,
            local_x,
            local_y,
            DEFAULT_FALLBACK_CROP_WIDTH,
            DEFAULT_FALLBACK_CROP_HEIGHT,
        ) else {
            return Err(0);
        };
        if fs::create_dir_all(assets_dir).is_err() {
            return Err(0);
        }
        let filename = format!("rec-step-{crop_index}.png");
        let dest = assets_dir.join(&filename);
        if fs::write(&dest, &png_bytes).is_err() {
            return Err(0);
        }
        Ok(format!("assets/{filename}"))
    }

    /// Key set monitored by the 20 ms `GetAsyncKeyState` polling loop.
    pub(super) fn monitored_vks() -> &'static [(u16, co::VK)] {
        &[
            // Mouse buttons
            (0x01, co::VK::LBUTTON),
            (0x02, co::VK::RBUTTON),
            // Control/nav keys
            (0x08, co::VK::BACK),
            (0x09, co::VK::TAB),
            (0x0D, co::VK::RETURN),
            (0x1B, co::VK::ESCAPE),
            (0x20, co::VK::SPACE),
            (0x21, co::VK::PRIOR),
            (0x22, co::VK::NEXT),
            (0x23, co::VK::END),
            (0x24, co::VK::HOME),
            (0x25, co::VK::LEFT),
            (0x26, co::VK::UP),
            (0x27, co::VK::RIGHT),
            (0x28, co::VK::DOWN),
            (0x2D, co::VK::INSERT),
            (0x2E, co::VK::DELETE),
            // Digits 0-9
            (0x30, co::VK::CHAR_0),
            (0x31, co::VK::CHAR_1),
            (0x32, co::VK::CHAR_2),
            (0x33, co::VK::CHAR_3),
            (0x34, co::VK::CHAR_4),
            (0x35, co::VK::CHAR_5),
            (0x36, co::VK::CHAR_6),
            (0x37, co::VK::CHAR_7),
            (0x38, co::VK::CHAR_8),
            (0x39, co::VK::CHAR_9),
            // Letters A-Z
            (0x41, co::VK::CHAR_A),
            (0x42, co::VK::CHAR_B),
            (0x43, co::VK::CHAR_C),
            (0x44, co::VK::CHAR_D),
            (0x45, co::VK::CHAR_E),
            (0x46, co::VK::CHAR_F),
            (0x47, co::VK::CHAR_G),
            (0x48, co::VK::CHAR_H),
            (0x49, co::VK::CHAR_I),
            (0x4A, co::VK::CHAR_J),
            (0x4B, co::VK::CHAR_K),
            (0x4C, co::VK::CHAR_L),
            (0x4D, co::VK::CHAR_M),
            (0x4E, co::VK::CHAR_N),
            (0x4F, co::VK::CHAR_O),
            (0x50, co::VK::CHAR_P),
            (0x51, co::VK::CHAR_Q),
            (0x52, co::VK::CHAR_R),
            (0x53, co::VK::CHAR_S),
            (0x54, co::VK::CHAR_T),
            (0x55, co::VK::CHAR_U),
            (0x56, co::VK::CHAR_V),
            (0x57, co::VK::CHAR_W),
            (0x58, co::VK::CHAR_X),
            (0x59, co::VK::CHAR_Y),
            (0x5A, co::VK::CHAR_Z),
            // Numpad 0-9 & operators
            (0x60, co::VK::NUMPAD0),
            (0x61, co::VK::NUMPAD1),
            (0x62, co::VK::NUMPAD2),
            (0x63, co::VK::NUMPAD3),
            (0x64, co::VK::NUMPAD4),
            (0x65, co::VK::NUMPAD5),
            (0x66, co::VK::NUMPAD6),
            (0x67, co::VK::NUMPAD7),
            (0x68, co::VK::NUMPAD8),
            (0x69, co::VK::NUMPAD9),
            (0x6A, co::VK::MULTIPLY),
            (0x6B, co::VK::ADD),
            (0x6C, co::VK::SEPARATOR),
            (0x6D, co::VK::SUBTRACT),
            (0x6E, co::VK::DECIMAL),
            (0x6F, co::VK::DIVIDE),
            // Function keys F1-F12
            (0x70, co::VK::F1),
            (0x71, co::VK::F2),
            (0x72, co::VK::F3),
            (0x73, co::VK::F4),
            (0x74, co::VK::F5),
            (0x75, co::VK::F6),
            (0x76, co::VK::F7),
            (0x77, co::VK::F8),
            (0x78, co::VK::F9),
            (0x79, co::VK::F10),
            (0x7A, co::VK::F11),
            (0x7B, co::VK::F12),
            // OEM punctuation & IME composition key for typing-burst detection
            (0xBA, co::VK::OEM_1),
            (0xBB, co::VK::OEM_PLUS),
            (0xBC, co::VK::OEM_COMMA),
            (0xBD, co::VK::OEM_MINUS),
            (0xBE, co::VK::OEM_PERIOD),
            (0xBF, co::VK::OEM_2),
            (0xC0, co::VK::OEM_3),
            (0xDB, co::VK::OEM_4),
            (0xDC, co::VK::OEM_5),
            (0xDD, co::VK::OEM_6),
            (0xDE, co::VK::OEM_7),
            (0xDF, co::VK::OEM_8),
            (0xE2, co::VK::OEM_102),
            (0xE5, co::VK::PROCESSKEY),
        ]
    }

    fn key_is_down(vk: co::VK) -> bool {
        winsafe::GetAsyncKeyState(vk)
    }

    fn top_level_window_at(pt: POINT) -> Option<HWND> {
        if let Some(child) = winsafe::HWND::WindowFromPoint(pt) {
            if let Some(root) = child.GetAncestor(co::GA::ROOT) {
                return Some(root);
            }
            return Some(child);
        }
        winsafe::HWND::GetForegroundWindow()
    }

    pub(super) fn record_desktop_live_win32(
        options: &DesktopLiveOptions,
    ) -> Result<RecordResult, String> {
        let mut worker = UiaInspectWorker::new()?;
        let mut pid_cache = build_pid_executable_map();
        let mut events: Vec<RecordedEvent> = Vec::new();
        let mut last_attached: Option<(isize, String, String)> = None;
        let mut warned_uipi_hwnds: HashSet<isize> = HashSet::new();
        let mut typing = TypingCommitTracker::new();
        let mut crop_counter = 0usize;
        let mut last_left_click: Option<(Instant, isize, i32, i32)> = None;

        let assets_dir = options.assets_dir.clone().unwrap_or_else(|| {
            options
                .out_path
                .as_deref()
                .and_then(|p| p.parent())
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join("assets"))
                .unwrap_or_else(|| PathBuf::from("assets"))
        });

        let stop_flag = options
            .stop_flag
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let paused_flag = options
            .paused_flag
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

        if let Some((program, extra_args)) = options.launch_command.split_first() {
            Command::new(program)
                .args(extra_args)
                .spawn()
                .map_err(|err| format!("failed to launch desktop app `{program}`: {err}"))?;
            let launch_ev = RecordedEvent::DesktopLaunch {
                command: program.clone(),
                args: extra_args.to_vec(),
                window_title_contains: options
                    .scope
                    .allow_targets
                    .first()
                    .and_then(|t| t.title_contains.clone()),
            };
            emit_event(
                &mut events,
                launch_ev,
                None,
                &paused_flag,
                &options.on_update,
            );
        }

        if !options.quiet {
            let _ = writeln!(
                io::stderr(),
                "Windows live desktop recorder active. Hotkeys: F9 = Pause/Resume | F10 = Stop | Ctrl+Shift+E = Extract Text"
            );
        }

        // Prime key states so keys already held at startup never trigger spurious edges.
        let mut prev_down: HashMap<u16, bool> = monitored_vks()
            .iter()
            .map(|&(vk_code, vk)| (vk_code, key_is_down(vk)))
            .collect();

        let started = Instant::now();
        let mut last_paused = paused_flag.load(Ordering::SeqCst);
        let mut last_clipboard_seq = if options.emit_clipboard_hooks {
            clipboard_sequence_number()
        } else {
            0
        };
        let mut pending_copy: Option<PendingDesktopCopyCapture> = None;

        loop {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            if let Some(limit_ms) = options.timeout_ms
                && started.elapsed() >= Duration::from_millis(limit_ms)
            {
                break;
            }
            if let Some(max_ev) = options.max_events
                && events.len() >= max_ev
            {
                break;
            }

            let now_ms = started.elapsed().as_millis() as u64;
            let ctrl = key_is_down(co::VK::CONTROL);
            let alt = key_is_down(co::VK::MENU);
            let shift = key_is_down(co::VK::SHIFT);

            let mut rising: Vec<u16> = Vec::new();
            for &(vk_code, vk) in monitored_vks() {
                let down = key_is_down(vk);
                let was = prev_down.insert(vk_code, down).unwrap_or(false);
                if down && !was {
                    rising.push(vk_code);
                }
            }

            // 1. Handle reserved global hotkeys (`F10` stop, `F9` pause/resume) even while paused.
            let mut should_stop = false;
            let mut should_extract = false;
            for &vk in &rising {
                match classify_recorder_hotkey(ctrl, alt, shift, vk) {
                    Some(RecorderHotkey::Stop) => {
                        stop_flag.store(true, Ordering::SeqCst);
                        should_stop = true;
                        break;
                    }
                    Some(RecorderHotkey::TogglePause) => {
                        let next = !paused_flag.load(Ordering::SeqCst);
                        paused_flag.store(next, Ordering::SeqCst);
                    }
                    Some(RecorderHotkey::ExtractUnderCursor) => {
                        should_extract = true;
                    }
                    None => {}
                }
            }
            if should_stop {
                break;
            }

            let is_paused = paused_flag.load(Ordering::SeqCst);
            if is_paused != last_paused {
                last_paused = is_paused;
                if is_paused {
                    pending_copy = None;
                    flush_typing_buffer(
                        &mut typing,
                        &mut worker,
                        &mut last_attached,
                        &mut events,
                        &paused_flag,
                        &options.on_update,
                    );
                }
                if let Some(cb) = &options.on_update {
                    cb(DesktopLiveUpdate {
                        event: None,
                        window: None,
                        step_summary: None,
                        step_count: events.len(),
                        paused: is_paused,
                        warning: None,
                        copy_paste: None,
                        replace_last_event: false,
                    });
                }
            }

            if is_paused {
                thread::sleep(POLL_CADENCE);
                continue;
            }

            // 1b. Transient in-memory clipboard sequence tracking for mixed-mode correlation.
            if options.emit_clipboard_hooks {
                let current_seq = clipboard_sequence_number();
                if current_seq != last_clipboard_seq {
                    last_clipboard_seq = current_seq;
                    let raw_clip = read_clipboard_unicode_text();
                    if let Some(pending) = pending_copy.take() {
                        match resolve_desktop_copy_capture(pending.meta, true, raw_clip.as_deref())
                        {
                            ResolvedDesktopCopy::CopySignal(sig) => {
                                emit_copy_paste_signal(
                                    *sig,
                                    events.len(),
                                    &paused_flag,
                                    &options.on_update,
                                );
                            }
                            ResolvedDesktopCopy::LiteralPress { window } => {
                                // Clipboard sequence changed to non-text/empty payload; clear
                                // stale text snapshots and preserve literal `Ctrl+C`.
                                emit_copy_paste_signal(
                                    DesktopCopyPasteSignal::ClipboardChanged {
                                        seq: current_seq,
                                        text: None,
                                        value_hash: None,
                                        sensitive: false,
                                    },
                                    events.len(),
                                    &paused_flag,
                                    &options.on_update,
                                );
                                maybe_emit_attach(
                                    &mut last_attached,
                                    &window,
                                    &mut events,
                                    &paused_flag,
                                    &options.on_update,
                                );
                                emit_event(
                                    &mut events,
                                    RecordedEvent::DesktopPress {
                                        key: "Ctrl+C".to_string(),
                                    },
                                    Some(&window),
                                    &paused_flag,
                                    &options.on_update,
                                );
                            }
                        }
                    } else if let Some(raw) = raw_clip
                        && let Some((text, value_hash, sensitive)) =
                            sanitize_clipboard_text(&raw, false)
                    {
                        emit_copy_paste_signal(
                            DesktopCopyPasteSignal::ClipboardChanged {
                                seq: current_seq,
                                text,
                                value_hash,
                                sensitive,
                            },
                            events.len(),
                            &paused_flag,
                            &options.on_update,
                        );
                    } else {
                        emit_copy_paste_signal(
                            DesktopCopyPasteSignal::ClipboardChanged {
                                seq: current_seq,
                                text: None,
                                value_hash: None,
                                sensitive: false,
                            },
                            events.len(),
                            &paused_flag,
                            &options.on_update,
                        );
                    }
                } else if let Some(pending) = pending_copy.as_ref()
                    && pending.started_at.elapsed() >= PENDING_COPY_SETTLE_TIMEOUT
                    && let Some(pending) = pending_copy.take()
                {
                    // Clipboard sequence did NOT advance: never read stale OS clipboard
                    // contents or attribute them to the focused control; preserve `Ctrl+C`.
                    if let ResolvedDesktopCopy::LiteralPress { window } =
                        resolve_desktop_copy_capture(pending.meta, false, None)
                    {
                        maybe_emit_attach(
                            &mut last_attached,
                            &window,
                            &mut events,
                            &paused_flag,
                            &options.on_update,
                        );
                        emit_event(
                            &mut events,
                            RecordedEvent::DesktopPress {
                                key: "Ctrl+C".to_string(),
                            },
                            Some(&window),
                            &paused_flag,
                            &options.on_update,
                        );
                    }
                }
            }

            // 2. Handle `Ctrl+Shift+E` text extraction under cursor.
            if should_extract
                && let Ok(pt) = winsafe::GetCursorPos()
                && let Some(top) = top_level_window_at(pt)
                && let Some(win) = inspect_hwnd_info(top, &mut pid_cache)
                && window_allowed_for_capture(
                    &options.scope,
                    options.live_exclusions.as_deref(),
                    &win,
                )
            {
                flush_typing_buffer(
                    &mut typing,
                    &mut worker,
                    &mut last_attached,
                    &mut events,
                    &paused_flag,
                    &options.on_update,
                );
                match worker.inspect_point(pt.x, pt.y) {
                    UiaInspectOutcome::AccessDenied => {
                        emit_uipi_warning(
                            &mut warned_uipi_hwnds,
                            &win,
                            events.len(),
                            is_paused,
                            options.quiet,
                            &options.on_update,
                        );
                    }
                    UiaInspectOutcome::Ok(ctrl_snap) => {
                        let sensitive = is_sensitive_desktop_control(&ctrl_snap);
                        if let Some(locator) = synthesize_desktop_locator(&ctrl_snap, None) {
                            let (field, value) = if let Some(v) = ctrl_snap.value.as_ref() {
                                (
                                    "value".to_string(),
                                    if sensitive { None } else { Some(v.clone()) },
                                )
                            } else {
                                (
                                    "name".to_string(),
                                    if sensitive {
                                        None
                                    } else {
                                        ctrl_snap.name.clone()
                                    },
                                )
                            };
                            let value_hash = value.as_deref().and_then(fingerprint_value);
                            maybe_emit_attach(
                                &mut last_attached,
                                &win,
                                &mut events,
                                &paused_flag,
                                &options.on_update,
                            );
                            emit_event(
                                &mut events,
                                RecordedEvent::DesktopRead {
                                    locator,
                                    var_name: None,
                                    field: Some(field),
                                    value,
                                    value_hash,
                                    sensitive,
                                },
                                Some(&win),
                                &paused_flag,
                                &options.on_update,
                            );
                        }
                    }
                    UiaInspectOutcome::Unavailable => {}
                }
            }

            // 3. Handle left / right mouse button clicks.
            for &vk in &rising {
                if vk != 0x01 && vk != 0x02 {
                    continue;
                }
                let Ok(pt) = winsafe::GetCursorPos() else {
                    continue;
                };
                let Some(top) = top_level_window_at(pt) else {
                    continue;
                };
                let (win_left, win_top) = top
                    .GetWindowRect()
                    .map(|rc| (rc.left, rc.top))
                    .unwrap_or((0, 0));
                let Some(win) = inspect_hwnd_info(top, &mut pid_cache) else {
                    continue;
                };
                if !window_allowed_for_capture(
                    &options.scope,
                    options.live_exclusions.as_deref(),
                    &win,
                ) {
                    continue;
                }

                flush_typing_buffer(
                    &mut typing,
                    &mut worker,
                    &mut last_attached,
                    &mut events,
                    &paused_flag,
                    &options.on_update,
                );

                // Check double-click upgrade for left button.
                if vk == 0x01
                    && let Some((prev_time, prev_hwnd, prev_x, prev_y)) = last_left_click
                    && prev_hwnd == win.hwnd
                    && prev_time.elapsed() <= Duration::from_millis(DOUBLE_CLICK_MAX_MS)
                    && (pt.x - prev_x).abs().max((pt.y - prev_y).abs()) <= DOUBLE_CLICK_MAX_PX
                    && let Some(RecordedEvent::DesktopClick { button, .. }) = events.last_mut()
                    && button.as_deref().is_none_or(|b| b == "left")
                {
                    *button = Some("double".to_string());
                    last_left_click = None;
                    if let Some(last_ev) = events.last()
                        && let Some(cb) = &options.on_update
                    {
                        cb(DesktopLiveUpdate {
                            event: Some(last_ev.clone()),
                            window: Some(win.clone()),
                            step_summary: Some(summarize_desktop_event_for_ui(last_ev)),
                            step_count: events.len(),
                            paused: is_paused,
                            warning: None,
                            copy_paste: None,
                            replace_last_event: true,
                        });
                    }
                    continue;
                }

                match worker.inspect_point(pt.x, pt.y) {
                    UiaInspectOutcome::AccessDenied => {
                        emit_uipi_warning(
                            &mut warned_uipi_hwnds,
                            &win,
                            events.len(),
                            is_paused,
                            options.quiet,
                            &options.on_update,
                        );
                    }
                    UiaInspectOutcome::Ok(ctrl_snap) => {
                        let fallback_img = if needs_visual_crop_fallback(&ctrl_snap) {
                            crop_counter += 1;
                            match try_capture_visual_crop(
                                win.hwnd,
                                win_left,
                                win_top,
                                pt.x,
                                pt.y,
                                &assets_dir,
                                crop_counter,
                            ) {
                                Ok(rel) => Some(rel),
                                Err(code) => {
                                    if code == E_ACCESSDENIED_HRESULT {
                                        emit_uipi_warning(
                                            &mut warned_uipi_hwnds,
                                            &win,
                                            events.len(),
                                            is_paused,
                                            options.quiet,
                                            &options.on_update,
                                        );
                                    }
                                    None
                                }
                            }
                        } else {
                            None
                        };

                        if let Some(locator) = synthesize_desktop_locator(&ctrl_snap, fallback_img)
                        {
                            maybe_emit_attach(
                                &mut last_attached,
                                &win,
                                &mut events,
                                &paused_flag,
                                &options.on_update,
                            );
                            let button = if vk == 0x02 {
                                Some("right".to_string())
                            } else {
                                None
                            };
                            emit_event(
                                &mut events,
                                RecordedEvent::DesktopClick {
                                    locator: locator.clone(),
                                    button,
                                },
                                Some(&win),
                                &paused_flag,
                                &options.on_update,
                            );
                            if vk == 0x01 {
                                last_left_click = Some((Instant::now(), win.hwnd, pt.x, pt.y));
                                if is_editable_desktop_control(&ctrl_snap) {
                                    typing.prime_on_focus(win, &ctrl_snap, locator, now_ms);
                                }
                            } else {
                                last_left_click = None;
                            }
                        }
                    }
                    UiaInspectOutcome::Unavailable => {
                        // Even when UIA cannot inspect a custom-drawn surface, try bounded visual crop.
                        crop_counter += 1;
                        match try_capture_visual_crop(
                            win.hwnd,
                            win_left,
                            win_top,
                            pt.x,
                            pt.y,
                            &assets_dir,
                            crop_counter,
                        ) {
                            Ok(rel) => {
                                let loc = crate::record::RecordedDesktopLocator {
                                    image: Some(rel),
                                    ..Default::default()
                                };
                                maybe_emit_attach(
                                    &mut last_attached,
                                    &win,
                                    &mut events,
                                    &paused_flag,
                                    &options.on_update,
                                );
                                let button = if vk == 0x02 {
                                    Some("right".to_string())
                                } else {
                                    None
                                };
                                emit_event(
                                    &mut events,
                                    RecordedEvent::DesktopClick {
                                        locator: loc,
                                        button,
                                    },
                                    Some(&win),
                                    &paused_flag,
                                    &options.on_update,
                                );
                            }
                            Err(code) if code == E_ACCESSDENIED_HRESULT => {
                                emit_uipi_warning(
                                    &mut warned_uipi_hwnds,
                                    &win,
                                    events.len(),
                                    is_paused,
                                    options.quiet,
                                    &options.on_update,
                                );
                            }
                            Err(_) => {}
                        }
                    }
                }
            }

            // 4. Handle keyboard shortcuts and typing-burst tracking in foreground window.
            let fg_win = winsafe::HWND::GetForegroundWindow()
                .and_then(|h| inspect_hwnd_info(h, &mut pid_cache));
            // Immediately commit any buffered typing when foreground focus leaves the
            // tracked window (including switching to an excluded window such as Studio).
            if let Some(prev_hwnd) = typing.active_window_hwnd()
                && fg_win.as_ref().is_none_or(|w| w.hwnd != prev_hwnd)
            {
                flush_typing_buffer(
                    &mut typing,
                    &mut worker,
                    &mut last_attached,
                    &mut events,
                    &paused_flag,
                    &options.on_update,
                );
            }
            if let Some(win) = fg_win
                && window_allowed_for_capture(
                    &options.scope,
                    options.live_exclusions.as_deref(),
                    &win,
                )
            {
                let mut refreshed_this_tick = false;
                for &vk in &rising {
                    if vk == 0x01 || vk == 0x02 {
                        continue;
                    }
                    if let Some(chord) = classify_shortcut_chord(ctrl, alt, shift, vk) {
                        flush_typing_buffer(
                            &mut typing,
                            &mut worker,
                            &mut last_attached,
                            &mut events,
                            &paused_flag,
                            &options.on_update,
                        );
                        if options.emit_clipboard_hooks && chord == "Ctrl+C" {
                            if let Some(prev) = pending_copy.take()
                                && let ResolvedDesktopCopy::LiteralPress { window } =
                                    resolve_desktop_copy_capture(prev.meta, false, None)
                            {
                                maybe_emit_attach(
                                    &mut last_attached,
                                    &window,
                                    &mut events,
                                    &paused_flag,
                                    &options.on_update,
                                );
                                emit_event(
                                    &mut events,
                                    RecordedEvent::DesktopPress {
                                        key: "Ctrl+C".to_string(),
                                    },
                                    Some(&window),
                                    &paused_flag,
                                    &options.on_update,
                                );
                            }
                            let (locator, field, sensitive, hint) =
                                match worker.inspect_focused(false) {
                                    UiaInspectOutcome::Ok(snap) => {
                                        let sens = is_sensitive_desktop_control(&snap);
                                        let loc = synthesize_desktop_locator(&snap, None);
                                        let fld = if snap.value.is_some() {
                                            Some("value".to_string())
                                        } else {
                                            Some("name".to_string())
                                        };
                                        let hint = snap.automation_id.clone().or_else(|| {
                                            if sens { None } else { snap.name.clone() }
                                        });
                                        (loc, fld, sens, hint)
                                    }
                                    UiaInspectOutcome::AccessDenied => {
                                        emit_uipi_warning(
                                            &mut warned_uipi_hwnds,
                                            &win,
                                            events.len(),
                                            is_paused,
                                            options.quiet,
                                            &options.on_update,
                                        );
                                        (None, None, false, None)
                                    }
                                    UiaInspectOutcome::Unavailable => (None, None, false, None),
                                };
                            pending_copy = Some(PendingDesktopCopyCapture {
                                meta: PendingDesktopCopyMeta {
                                    window: win.clone(),
                                    locator,
                                    field,
                                    sensitive,
                                    hint,
                                },
                                started_at: Instant::now(),
                            });
                            continue;
                        }
                        if options.emit_clipboard_hooks && chord == "Ctrl+V" {
                            let (focused_locator, focused_sensitive) =
                                match worker.inspect_focused(false) {
                                    UiaInspectOutcome::Ok(snap) => {
                                        let sens = is_sensitive_desktop_control(&snap);
                                        (synthesize_desktop_locator(&snap, None), sens)
                                    }
                                    UiaInspectOutcome::AccessDenied => {
                                        emit_uipi_warning(
                                            &mut warned_uipi_hwnds,
                                            &win,
                                            events.len(),
                                            is_paused,
                                            options.quiet,
                                            &options.on_update,
                                        );
                                        (None, false)
                                    }
                                    UiaInspectOutcome::Unavailable => (None, false),
                                };
                            let (clipboard_text, clipboard_hash, clipboard_sensitive) =
                                match read_clipboard_unicode_text().and_then(|raw| {
                                    sanitize_clipboard_text(&raw, focused_sensitive)
                                }) {
                                    Some((t, h, s)) => (t, h, s),
                                    None => (None, None, focused_sensitive),
                                };
                            emit_copy_paste_signal(
                                DesktopCopyPasteSignal::Paste {
                                    window: win.clone(),
                                    focused_locator,
                                    focused_sensitive,
                                    clipboard_text,
                                    clipboard_hash,
                                    clipboard_sensitive,
                                },
                                events.len(),
                                &paused_flag,
                                &options.on_update,
                            );
                            continue;
                        }
                        maybe_emit_attach(
                            &mut last_attached,
                            &win,
                            &mut events,
                            &paused_flag,
                            &options.on_update,
                        );
                        emit_event(
                            &mut events,
                            RecordedEvent::DesktopPress { key: chord },
                            Some(&win),
                            &paused_flag,
                            &options.on_update,
                        );
                    } else if is_typing_activity_vk(ctrl, alt, vk) {
                        if typing.is_active() && typing.active_window_hwnd() == Some(win.hwnd) {
                            let active_sensitive = typing.is_active_sensitive();
                            match worker.inspect_focused(active_sensitive) {
                                UiaInspectOutcome::AccessDenied => {
                                    emit_uipi_warning(
                                        &mut warned_uipi_hwnds,
                                        &win,
                                        events.len(),
                                        is_paused,
                                        options.quiet,
                                        &options.on_update,
                                    );
                                }
                                UiaInspectOutcome::Ok(ctrl_snap) => {
                                    if typing.matches_active(win.hwnd, &ctrl_snap) {
                                        typing.note_keystroke(
                                            now_ms,
                                            win.clone(),
                                            Some(&ctrl_snap),
                                            None,
                                        );
                                        refreshed_this_tick = true;
                                    } else {
                                        // Focus shifted to a different control inside the same
                                        // window (e.g., auto-advancing field). Flush the prior
                                        // control from its cached value first without letting
                                        // `ctrl_snap` overwrite it, then begin unprimed tracking
                                        // on the newly focused control.
                                        if let Some((prev_win, ev)) =
                                            typing.flush_with_snapshot(Some((win.hwnd, &ctrl_snap)))
                                        {
                                            maybe_emit_attach(
                                                &mut last_attached,
                                                &prev_win,
                                                &mut events,
                                                &paused_flag,
                                                &options.on_update,
                                            );
                                            emit_event(
                                                &mut events,
                                                ev,
                                                Some(&prev_win),
                                                &paused_flag,
                                                &options.on_update,
                                            );
                                        }
                                        let fresh_snap = if active_sensitive {
                                            match worker.inspect_focused(false) {
                                                UiaInspectOutcome::Ok(s) => s,
                                                _ => ctrl_snap,
                                            }
                                        } else {
                                            ctrl_snap
                                        };
                                        if let Some(loc) =
                                            synthesize_desktop_locator(&fresh_snap, None)
                                        {
                                            typing.start_unprimed(
                                                now_ms,
                                                win.clone(),
                                                &fresh_snap,
                                                loc,
                                            );
                                            refreshed_this_tick = true;
                                        }
                                    }
                                }
                                UiaInspectOutcome::Unavailable => {
                                    typing.touch_keystroke(now_ms);
                                }
                            }
                        } else {
                            match worker.inspect_focused(false) {
                                UiaInspectOutcome::AccessDenied => {
                                    emit_uipi_warning(
                                        &mut warned_uipi_hwnds,
                                        &win,
                                        events.len(),
                                        is_paused,
                                        options.quiet,
                                        &options.on_update,
                                    );
                                }
                                UiaInspectOutcome::Ok(ctrl_snap) => {
                                    if let Some(loc) = synthesize_desktop_locator(&ctrl_snap, None)
                                    {
                                        typing.start_unprimed(now_ms, win.clone(), &ctrl_snap, loc);
                                        refreshed_this_tick = true;
                                    }
                                }
                                UiaInspectOutcome::Unavailable => {}
                            }
                        }
                    }
                }

                // Periodically refresh the cached UIA value while the tracked non-sensitive
                // control still holds focus (including the tick right after a keystroke so
                // `WM_CHAR` / IME composition settles before an abrupt click or focus change).
                if !refreshed_this_tick
                    && typing.active_window_hwnd() == Some(win.hwnd)
                    && typing.needs_value_refresh(now_ms, TYPING_VALUE_REFRESH_MS)
                    && let UiaInspectOutcome::Ok(ctrl_snap) = worker.inspect_focused(false)
                {
                    let _ = typing.observe_focused_value(win.hwnd, &ctrl_snap, now_ms);
                }
            }

            // 5. Commit typing burst after ~600 ms idle pause.
            if typing.is_idle_ready(now_ms, DEFAULT_TYPING_IDLE_COMMIT_MS) {
                flush_typing_buffer(
                    &mut typing,
                    &mut worker,
                    &mut last_attached,
                    &mut events,
                    &paused_flag,
                    &options.on_update,
                );
            }

            thread::sleep(POLL_CADENCE);
        }

        // Final typing flush on clean exit.
        flush_typing_buffer(
            &mut typing,
            &mut worker,
            &mut last_attached,
            &mut events,
            &paused_flag,
            &options.on_update,
        );
        drop(worker);

        let default_name = options
            .out_path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Recorded Desktop Flow");
        let case_name = options.case_name.as_deref().unwrap_or(default_name);
        if options.skip_synthesis_write {
            return Ok(RecordResult {
                case_name: case_name.to_string(),
                yaml: String::new(),
                raw_events: events.len(),
                step_count: 0,
                required_env_vars: Vec::new(),
                output_path: None,
                network_capture_path: None,
                captured_requests: 0,
            });
        }
        let mut result = synthesize_recording(case_name, &events)?;
        if let Some(dest) = options.out_path.as_deref() {
            write_yaml_output(dest, &result.yaml)?;
            result.output_path = Some(dest.to_path_buf());
        }
        Ok(result)
    }

    fn flush_typing_buffer(
        typing: &mut TypingCommitTracker,
        worker: &mut UiaInspectWorker,
        last_attached: &mut Option<(isize, String, String)>,
        events: &mut Vec<RecordedEvent>,
        paused_flag: &Arc<AtomicBool>,
        on_update: &Option<Arc<dyn Fn(DesktopLiveUpdate) + Send + Sync>>,
    ) {
        if !typing.is_active() {
            return;
        }
        let focused = if typing.is_active_sensitive() {
            None
        } else if let Some(fg_hwnd) = winsafe::HWND::GetForegroundWindow().map(|h| h.ptr() as isize)
            && typing.active_window_hwnd() == Some(fg_hwnd)
        {
            match worker.inspect_focused(false) {
                UiaInspectOutcome::Ok(snap) => Some((fg_hwnd, snap)),
                _ => None,
            }
        } else {
            None
        };
        if let Some((win, ev)) =
            typing.flush_with_snapshot(focused.as_ref().map(|(hwnd, snap)| (*hwnd, snap.as_ref())))
        {
            maybe_emit_attach(last_attached, &win, events, paused_flag, on_update);
            emit_event(events, ev, Some(&win), paused_flag, on_update);
        }
    }

    fn maybe_emit_attach(
        last_attached: &mut Option<(isize, String, String)>,
        win: &DesktopWindowInfo,
        events: &mut Vec<RecordedEvent>,
        paused_flag: &Arc<AtomicBool>,
        on_update: &Option<Arc<dyn Fn(DesktopLiveUpdate) + Send + Sync>>,
    ) {
        let same_target = last_attached
            .as_ref()
            .is_some_and(|(hwnd, exec, _)| *hwnd == win.hwnd && exec == &win.executable);
        if same_target {
            return;
        }
        let exec = if win.executable.trim().is_empty() {
            None
        } else {
            Some(win.executable.clone())
        };
        let title = if win.title.trim().is_empty() {
            None
        } else {
            Some(win.title.clone())
        };
        if exec.is_none() && title.is_none() {
            return;
        }
        *last_attached = Some((win.hwnd, win.executable.clone(), win.title.clone()));
        emit_event(
            events,
            RecordedEvent::DesktopAttach {
                title_contains: title,
                executable: exec,
            },
            Some(win),
            paused_flag,
            on_update,
        );
    }

    fn emit_event(
        events: &mut Vec<RecordedEvent>,
        event: RecordedEvent,
        window: Option<&DesktopWindowInfo>,
        paused_flag: &Arc<AtomicBool>,
        on_update: &Option<Arc<dyn Fn(DesktopLiveUpdate) + Send + Sync>>,
    ) {
        let summary = summarize_desktop_event_for_ui(&event);
        events.push(event.clone());
        if let Some(cb) = on_update {
            cb(DesktopLiveUpdate {
                event: Some(event),
                window: window.cloned(),
                step_summary: Some(summary),
                step_count: events.len(),
                paused: paused_flag.load(Ordering::SeqCst),
                warning: None,
                copy_paste: None,
                replace_last_event: false,
            });
        }
    }

    fn emit_uipi_warning(
        warned: &mut HashSet<isize>,
        win: &DesktopWindowInfo,
        step_count: usize,
        paused: bool,
        quiet: bool,
        on_update: &Option<Arc<dyn Fn(DesktopLiveUpdate) + Send + Sync>>,
    ) {
        if !warned.insert(win.hwnd) {
            return;
        }
        let target_label = if !win.title.is_empty() {
            format!("`{}` ({})", win.title, win.executable)
        } else {
            format!("`{}` (pid {})", win.executable, win.pid)
        };
        let warning = DesktopRecordWarning {
            code: "uipi_access_denied".to_string(),
            message: format!(
                "UIPI E_ACCESSDENIED: window {target_label} runs at a higher Windows privilege level; restart `da` as Administrator or interact with a standard-privilege window"
            ),
            hwnd: win.hwnd,
            pid: win.pid,
            executable: if win.executable.is_empty() {
                None
            } else {
                Some(win.executable.clone())
            },
            title: if win.title.is_empty() {
                None
            } else {
                Some(win.title.clone())
            },
        };
        if !quiet {
            let _ = writeln!(io::stderr(), "  warning: {}", warning.message);
        }
        if let Some(cb) = on_update {
            cb(DesktopLiveUpdate {
                event: None,
                window: Some(win.clone()),
                step_summary: None,
                step_count,
                paused,
                warning: Some(warning),
                copy_paste: None,
                replace_last_event: false,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_win(hwnd: isize, pid: u32, exe: &str, title: &str) -> DesktopWindowInfo {
        DesktopWindowInfo {
            hwnd,
            pid,
            executable: exe.to_string(),
            title: title.to_string(),
            class_name: "TestWindow".to_string(),
            width: 1024,
            height: 768,
        }
    }

    #[test]
    fn desktop_scope_filter_applies_exclusions_and_allowlist() {
        let mut filter = DesktopScopeFilter::default();
        filter.exclude_pids.insert(999);
        filter.exclude_hwnds.insert(42);
        filter
            .exclude_title_substrings
            .push("da studio".to_string());

        let studio = sample_win(10, 100, "chrome.exe", "da studio — 可视化 RPA 工作台");
        let wechat = sample_win(20, 200, "WeChat.exe", "微信");
        let vscode = sample_win(30, 300, "Code.exe", "do-anything - Visual Studio Code");
        let excluded_pid = sample_win(40, 999, "notepad.exe", "Notes");
        let excluded_hwnd = sample_win(42, 500, "notepad.exe", "Notes 2");

        // Full-desktop mode (empty allow_targets): allows everything except exclusions.
        assert!(!filter.allows_window(&studio));
        assert!(!filter.allows_window(&excluded_pid));
        assert!(!filter.allows_window(&excluded_hwnd));
        assert!(filter.allows_window(&wechat));
        assert!(filter.allows_window(&vscode));

        // Scoped allowlist mode: allows only WeChat (case-insensitive exe stem match).
        filter.allow_targets.push(DesktopWindowTarget {
            hwnd: None,
            executable: Some("wechat".to_string()),
            title_contains: None,
        });
        assert!(filter.allows_window(&wechat));
        assert!(!filter.allows_window(&vscode));
        assert!(!filter.allows_window(&studio));
    }

    #[test]
    fn locator_synthesis_follows_priority_and_falls_back_to_visual_crop() {
        // 1. automation_id wins over role+name+class.
        let with_id = InspectedControl {
            automation_id: Some("btnSend".to_string()),
            role: Some("Button".to_string()),
            name: Some("Send".to_string()),
            class_name: Some("WinBtn".to_string()),
            ..Default::default()
        };
        let loc1 = synthesize_desktop_locator(&with_id, Some("assets/rec-step-1.png".to_string()))
            .expect("loc1");
        assert_eq!(loc1.automation_id.as_deref(), Some("btnSend"));
        assert!(loc1.image.is_none());

        // 2. role + name (+ within) when automation_id is absent or volatile GUID.
        let with_role_name = InspectedControl {
            automation_id: Some("550e8400-e29b-41d4-a716-446655440000".to_string()),
            role: Some("Button".to_string()),
            name: Some("确认发送".to_string()),
            within: Some(InspectedContainer {
                role: Some("Group".to_string()),
                name: Some("聊天栏".to_string()),
                ..Default::default()
            }),
            nth: Some(1),
            ..Default::default()
        };
        let loc2 =
            synthesize_desktop_locator(&with_role_name, Some("assets/rec-step-2.png".to_string()))
                .expect("loc2");
        assert!(loc2.automation_id.is_none());
        assert_eq!(loc2.role.as_deref(), Some("Button"));
        assert_eq!(loc2.name.as_deref(), Some("确认发送"));
        assert_eq!(loc2.nth, Some(1));
        assert_eq!(
            loc2.within.as_ref().and_then(|w| w.name.as_deref()),
            Some("聊天栏")
        );

        // 3. Custom-drawn WeChat canvas with no semantic name falls back to bounded PNG crop.
        let custom_canvas = InspectedControl {
            role: Some("Pane".to_string()),
            class_name: Some("WeChatMainWndForPC".to_string()),
            ..Default::default()
        };
        assert!(is_custom_drawn_or_generic_surface(&custom_canvas));
        let loc3 =
            synthesize_desktop_locator(&custom_canvas, Some("assets/rec-step-3.png".to_string()))
                .expect("loc3");
        assert_eq!(loc3.image.as_deref(), Some("assets/rec-step-3.png"));
    }

    #[test]
    fn hard_password_guard_blocks_image_crop_and_plaintext_typing_commit() {
        let pwd_ctrl = InspectedControl {
            runtime_id: vec![42, 7],
            role: Some("Edit".to_string()),
            name: Some("User Password".to_string()),
            class_name: Some("Chrome_RenderWidgetHostHWND".to_string()),
            is_password: true,
            value: None,
            ..Default::default()
        };
        assert!(is_sensitive_desktop_control(&pwd_ctrl));

        // Even with a fallback crop path supplied, sensitive controls NEVER emit `image:`.
        let loc = synthesize_desktop_locator(&pwd_ctrl, Some("assets/rec-step-9.png".to_string()))
            .expect("structural fallback");
        assert!(
            loc.image.is_none(),
            "password control must never emit unmasked image crop: {loc:?}"
        );

        // Typing commit on sensitive control emits empty text + sensitive=true.
        let win = sample_win(77, 1234, "Client.exe", "Login");
        let mut tracker = TypingCommitTracker::new();
        tracker.prime_on_focus(win.clone(), &pwd_ctrl, loc.clone(), 100);
        tracker.note_keystroke(150, win, None, None);
        assert!(tracker.is_active_sensitive());
        assert!(!tracker.is_idle_ready(500, DEFAULT_TYPING_IDLE_COMMIT_MS));
        assert!(tracker.is_idle_ready(800, DEFAULT_TYPING_IDLE_COMMIT_MS));

        let mut leaky_snap = pwd_ctrl.clone();
        leaky_snap.value = Some("SUPER_SECRET_RAW".to_string());
        let (_, ev) = tracker
            .flush_with_snapshot(Some((77, &leaky_snap)))
            .expect("commit sensitive type");
        match ev {
            RecordedEvent::DesktopType {
                text,
                sensitive,
                secret_hint,
                value_hash,
                ..
            } => {
                assert!(sensitive);
                assert!(
                    text.is_empty(),
                    "plaintext must never enter sensitive event"
                );
                assert!(value_hash.is_none());
                assert!(secret_hint.is_some());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn typing_commit_tracker_commits_full_value_after_idle_and_skips_unchanged() {
        let win = sample_win(88, 2345, "Code.exe", "Search");
        let edit = InspectedControl {
            runtime_id: vec![1, 2, 3],
            role: Some("Edit".to_string()),
            automation_id: Some("searchInput".to_string()),
            value: Some("prefix_".to_string()),
            ..Default::default()
        };
        let loc = synthesize_desktop_locator(&edit, None).expect("loc");
        let mut tracker = TypingCommitTracker::new();
        tracker.prime_on_focus(win.clone(), &edit, loc.clone(), 1000);
        tracker.note_keystroke(1050, win.clone(), None, None);
        assert!(tracker.needs_value_refresh(1070, TYPING_VALUE_REFRESH_MS));
        assert!(tracker.is_idle_ready(1700, DEFAULT_TYPING_IDLE_COMMIT_MS));

        let mut updated = edit.clone();
        updated.value = Some("prefix_hello world".to_string());
        let (_, ev) = tracker
            .flush_with_snapshot(Some((win.hwnd, &updated)))
            .expect("commit full value");
        match ev {
            RecordedEvent::DesktopType {
                text,
                sensitive,
                value_hash,
                ..
            } => {
                assert!(!sensitive);
                assert_eq!(text, "prefix_hello world");
                assert!(value_hash.is_some());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Unchanged click-primed value produces no noisy duplicate step.
        tracker.prime_on_focus(win.clone(), &edit, loc, 2000);
        tracker.note_keystroke(2020, win.clone(), Some(&edit), None);
        assert!(
            tracker
                .flush_with_snapshot(Some((win.hwnd, &edit)))
                .is_none()
        );
    }

    #[test]
    fn typing_commit_tracker_ignores_mismatched_control_and_preserves_cached_value_on_focus_loss() {
        let win = sample_win(88, 2345, "App.exe", "Register");
        let name_edit = InspectedControl {
            runtime_id: vec![1, 10],
            role: Some("Edit".to_string()),
            automation_id: Some("displayNameInput".to_string()),
            value: None,
            ..Default::default()
        };
        let name_loc = synthesize_desktop_locator(&name_edit, None).expect("display name loc");

        // 1. Focus moves to a DIFFERENT Edit in the SAME window with unrelated text.
        let mut tracker = TypingCommitTracker::new();
        tracker.prime_on_focus(win.clone(), &name_edit, name_loc.clone(), 100);
        let mut typed_name = name_edit.clone();
        typed_name.value = Some("Alice Chen".to_string());
        tracker.note_keystroke(150, win.clone(), Some(&typed_name), None);

        let other_edit = InspectedControl {
            runtime_id: vec![1, 20],
            role: Some("Edit".to_string()),
            automation_id: Some("otherInput".to_string()),
            value: Some("UNRELATED_VALUE".to_string()),
            ..Default::default()
        };
        assert!(!tracker.observe_focused_value(win.hwnd, &other_edit, 180));
        let (out_win, ev) = tracker
            .flush_with_snapshot(Some((win.hwnd, &other_edit)))
            .expect("commit cached display name");
        assert_eq!(out_win.hwnd, win.hwnd);
        match ev {
            RecordedEvent::DesktopType {
                locator,
                text,
                sensitive,
                ..
            } => {
                assert_eq!(locator.automation_id.as_deref(), Some("displayNameInput"));
                assert_eq!(text, "Alice Chen");
                assert!(!sensitive);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 2. Focus moves to ANOTHER window (even if runtime_id collides) -> never corrupts.
        tracker.prime_on_focus(win.clone(), &name_edit, name_loc.clone(), 200);
        tracker.note_keystroke(240, win.clone(), Some(&typed_name), None);
        let mut other_win_snap = name_edit.clone();
        other_win_snap.value = Some("OTHER_WINDOW_TEXT".to_string());
        let (out_win2, ev2) = tracker
            .flush_with_snapshot(Some((999, &other_win_snap)))
            .expect("commit cached display name across window switch");
        assert_eq!(out_win2.hwnd, win.hwnd);
        match ev2 {
            RecordedEvent::DesktopType { text, .. } => assert_eq!(text, "Alice Chen"),
            other => panic!("unexpected event: {other:?}"),
        }

        // 3. Immediate click on Submit Button (`value: None`) before 600 ms still commits typed text.
        tracker.prime_on_focus(win.clone(), &name_edit, name_loc.clone(), 300);
        tracker.note_keystroke(340, win.clone(), Some(&typed_name), None);
        let submit_btn = InspectedControl {
            runtime_id: vec![1, 30],
            role: Some("Button".to_string()),
            name: Some("Submit".to_string()),
            value: None,
            ..Default::default()
        };
        let (_, ev3) = tracker
            .flush_with_snapshot(Some((win.hwnd, &submit_btn)))
            .expect("commit typed text before button click");
        match ev3 {
            RecordedEvent::DesktopType {
                text, sensitive, ..
            } => {
                assert_eq!(text, "Alice Chen");
                assert!(!sensitive);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 4. Tabbing into a password field must not taint or discard the prior non-sensitive commit.
        tracker.prime_on_focus(win.clone(), &name_edit, name_loc, 400);
        tracker.note_keystroke(440, win.clone(), Some(&typed_name), None);
        let pwd_edit = InspectedControl {
            runtime_id: vec![1, 40],
            role: Some("Edit".to_string()),
            automation_id: Some("passwordInput".to_string()),
            is_password: true,
            value: None,
            ..Default::default()
        };
        let (_, ev4) = tracker
            .flush_with_snapshot(Some((win.hwnd, &pwd_edit)))
            .expect("commit display name before password tab");
        match ev4 {
            RecordedEvent::DesktopType {
                text, sensitive, ..
            } => {
                assert_eq!(text, "Alice Chen");
                assert!(!sensitive);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn typing_commit_tracker_preserves_unprimed_single_char_and_multi_burst_coalescing() {
        let win = sample_win(88, 2345, "App.exe", "Form");
        let base_edit = InspectedControl {
            runtime_id: vec![2, 1],
            role: Some("Edit".to_string()),
            automation_id: Some("qtyInput".to_string()),
            ..Default::default()
        };
        let loc = synthesize_desktop_locator(&base_edit, None).expect("loc");

        // 1. Unprimed single-character typing (after Tab, post-keystroke value is `"5"`).
        let mut tracker = TypingCommitTracker::new();
        let mut one_char = base_edit.clone();
        one_char.value = Some("5".to_string());
        tracker.note_keystroke(100, win.clone(), Some(&one_char), Some(loc.clone()));
        let (_, ev_one) = tracker
            .flush_with_snapshot(Some((win.hwnd, &one_char)))
            .expect("unprimed single char must not be dropped");
        match ev_one {
            RecordedEvent::DesktopType { text, .. } => assert_eq!(text, "5"),
            other => panic!("unexpected event: {other:?}"),
        }

        // 2. Unprimed multi-character typing (`"a"` -> `"ab"` -> `"abc"`) keeps char 1 intact.
        let mut a = base_edit.clone();
        a.value = Some("a".to_string());
        let mut abc = base_edit.clone();
        abc.value = Some("abc".to_string());
        tracker.note_keystroke(200, win.clone(), Some(&a), Some(loc.clone()));
        tracker.note_keystroke(230, win.clone(), Some(&abc), None);
        let (_, ev_abc) = tracker
            .flush_with_snapshot(Some((win.hwnd, &abc)))
            .expect("unprimed multi char");
        match ev_abc {
            RecordedEvent::DesktopType { text, .. } => assert_eq!(text, "abc"),
            other => panic!("unexpected event: {other:?}"),
        }

        // 3. Two >600 ms idle-separated bursts on the same control coalesce cleanly to `"hello world"`.
        let mut burst1_snap = base_edit.clone();
        burst1_snap.value = Some("hello".to_string());
        tracker.prime_on_focus(win.clone(), &base_edit, loc.clone(), 1000);
        tracker.note_keystroke(1050, win.clone(), Some(&burst1_snap), None);
        let (_, ev_b1) = tracker
            .flush_with_snapshot(Some((win.hwnd, &burst1_snap)))
            .expect("burst 1");

        // Operator resumes typing after 600 ms idle flush; first post-keystroke read is `"hello w"`.
        let mut burst2_first = base_edit.clone();
        burst2_first.value = Some("hello w".to_string());
        let mut burst2_final = base_edit.clone();
        burst2_final.value = Some("hello world".to_string());
        tracker.note_keystroke(2000, win.clone(), Some(&burst2_first), Some(loc.clone()));
        tracker.note_keystroke(2080, win.clone(), Some(&burst2_final), None);
        let (_, ev_b2) = tracker
            .flush_with_snapshot(Some((win.hwnd, &burst2_final)))
            .expect("burst 2");

        let events = vec![
            RecordedEvent::DesktopAttach {
                title_contains: Some("Form".to_string()),
                executable: Some("App.exe".to_string()),
            },
            RecordedEvent::DesktopClick {
                locator: loc,
                button: None,
            },
            ev_b1,
            ev_b2,
        ];
        let synthesized = crate::record::synthesize_recording("Multi Burst", &events)
            .expect("synthesize multi-burst typing");
        assert_eq!(synthesized.step_count, 2, "yaml:\n{}", synthesized.yaml);
        assert_eq!(
            synthesized.yaml.matches("- desktop.type:").count(),
            1,
            "consecutive bursts on same control should coalesce to 1 step:\n{}",
            synthesized.yaml
        );
        assert!(
            synthesized.yaml.contains("text: \"hello world\""),
            "full text must survive idle-pause coalescing:\n{}",
            synthesized.yaml
        );
    }

    #[test]
    fn needs_visual_crop_fallback_matches_locator_synthesis_and_blocks_orphans() {
        // Non-generic class_name is resolved structurally in step 3 -> MUST NOT request a PNG crop.
        let with_meaningful_class = InspectedControl {
            role: Some("Pane".to_string()),
            class_name: Some("CustomSendCanvas".to_string()),
            ..Default::default()
        };
        assert!(!needs_visual_crop_fallback(&with_meaningful_class));
        let loc_cls = synthesize_desktop_locator(
            &with_meaningful_class,
            Some("assets/rec-step-1.png".to_string()),
        )
        .expect("class_name locator");
        assert_eq!(loc_cls.class_name.as_deref(), Some("CustomSendCanvas"));
        assert!(loc_cls.image.is_none());

        // Generic surface (WeChat canvas without name/id) DOES need visual crop fallback.
        let custom_canvas = InspectedControl {
            role: Some("Pane".to_string()),
            class_name: Some("WeChatMainWndForPC".to_string()),
            ..Default::default()
        };
        assert!(needs_visual_crop_fallback(&custom_canvas));

        // Password surface NEVER requests visual crop fallback even if generic.
        let sensitive_canvas = InspectedControl {
            role: Some("Pane".to_string()),
            class_name: Some("WeChatMainWndForPC".to_string()),
            is_password: true,
            ..Default::default()
        };
        assert!(!needs_visual_crop_fallback(&sensitive_canvas));
    }

    #[test]
    fn shortcut_and_hotkey_classification_maps_canonical_chords() {
        assert_eq!(
            classify_recorder_hotkey(false, false, false, 0x78),
            Some(RecorderHotkey::TogglePause)
        );
        assert_eq!(
            classify_recorder_hotkey(false, false, false, 0x79),
            Some(RecorderHotkey::Stop)
        );
        assert_eq!(
            classify_recorder_hotkey(true, false, true, 0x45),
            Some(RecorderHotkey::ExtractUnderCursor)
        );
        assert_eq!(
            classify_shortcut_chord(true, false, false, 0x43).as_deref(),
            Some("Ctrl+C")
        );
        assert_eq!(
            classify_shortcut_chord(true, false, false, 0x56).as_deref(),
            Some("Ctrl+V")
        );
        assert_eq!(
            classify_shortcut_chord(true, false, false, 0x53).as_deref(),
            Some("Ctrl+S")
        );
        assert_eq!(
            classify_shortcut_chord(false, true, false, 0x73).as_deref(),
            Some("Alt+F4")
        );
        assert_eq!(
            classify_shortcut_chord(false, false, false, 0x0D).as_deref(),
            Some("Enter")
        );
        assert_eq!(
            classify_shortcut_chord(false, false, false, 0x09).as_deref(),
            Some("Tab")
        );
        assert_eq!(
            classify_shortcut_chord(false, false, false, 0x1B).as_deref(),
            Some("Esc")
        );
        assert_eq!(classify_shortcut_chord(false, false, false, 0x41), None);
        assert!(is_typing_activity_vk(false, false, 0x41));
        assert!(!is_typing_activity_vk(true, false, 0x41));

        // Exhaustively verify every emitted chord is accepted by `drivers::desktop::parse_key_spec`.
        #[cfg(feature = "desktop")]
        for ctrl in [false, true] {
            for alt in [false, true] {
                for shift in [false, true] {
                    for vk in 0x01u16..=0xFFu16 {
                        if let Some(chord) = classify_shortcut_chord(ctrl, alt, shift, vk) {
                            assert!(
                                crate::drivers::desktop::parse_key_spec(&chord).is_ok(),
                                "emitted shortcut `{chord}` rejected by desktop::parse_key_spec"
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn crop_rgba_to_png_clamps_edges_and_forces_opaque_alpha() {
        // 16x12 RGBA buffer with alpha=0 (matching GDI PrintWindow quirk).
        let mut rgba = vec![0u8; 16 * 12 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 40;
            px[1] = 120;
            px[2] = 200;
            px[3] = 0;
        }
        // Request 96x48 crop centered near corner (0, 0) -> clamps cleanly to 16x12 PNG.
        let png_bytes = crop_rgba_to_png(&rgba, 16, 12, 0, 0, 96, 48).expect("encode crop");
        assert!(png_bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));

        let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
        let mut reader = decoder.read_info().expect("read png info");
        assert_eq!(reader.info().width, 16);
        assert_eq!(reader.info().height, 12);
        let mut out = vec![0u8; reader.output_buffer_size().expect("buf size")];
        let info = reader.next_frame(&mut out).expect("decode frame");
        assert_eq!(&out[..4], &[40, 120, 200, 255]);
        assert_eq!(info.width, 16);
    }

    #[cfg(all(windows, feature = "desktop"))]
    #[test]
    fn live_windows_capability_and_enumeration_work_without_panicking() {
        assert!(is_live_desktop_supported());
        assert!(desktop_live_unavailable_reason().is_none());
        // Should cleanly enumerate without panicking even in headless CI sessions.
        let windows = enumerate_visible_windows();
        for w in &windows {
            assert_ne!(w.hwnd, 0);
            assert_ne!(w.pid, 0);
            assert!(!w.title.is_empty());
        }
    }

    #[test]
    fn resolve_desktop_copy_capture_never_attributes_stale_clipboard_and_preserves_ctrl_c() {
        let win = DesktopWindowInfo {
            hwnd: 500,
            pid: 9100,
            executable: "Terminal.exe".to_string(),
            title: "PowerShell".to_string(),
            class_name: "CASCADIA_HOSTING_WINDOW_CLASS".to_string(),
            width: 1000,
            height: 700,
        };
        let focused_loc = RecordedDesktopLocator {
            automation_id: Some("unrelatedControl".to_string()),
            ..Default::default()
        };

        // 1. Unchanged clipboard sequence (e.g. terminal interrupt / no-op Ctrl+C):
        //    MUST return `LiteralPress` even if stale text is on the OS clipboard.
        let unchanged = resolve_desktop_copy_capture(
            PendingDesktopCopyMeta {
                window: win.clone(),
                locator: Some(focused_loc.clone()),
                field: Some("value".to_string()),
                sensitive: false,
                hint: Some("unrelated".to_string()),
            },
            false,
            Some("AUTH-STALE-BROWSER-7744"),
        );
        assert_eq!(
            unchanged,
            ResolvedDesktopCopy::LiteralPress {
                window: win.clone()
            }
        );

        // 2. Clipboard sequence changed to non-text payload (image/file):
        //    MUST return `LiteralPress` so `Ctrl+C` is never silently dropped.
        let non_text = resolve_desktop_copy_capture(
            PendingDesktopCopyMeta {
                window: win.clone(),
                locator: Some(focused_loc.clone()),
                field: Some("value".to_string()),
                sensitive: false,
                hint: None,
            },
            true,
            None,
        );
        assert_eq!(
            non_text,
            ResolvedDesktopCopy::LiteralPress {
                window: win.clone()
            }
        );

        // 3. Clipboard sequence changed with non-sensitive text: returns `CopySignal`.
        let text_copy = resolve_desktop_copy_capture(
            PendingDesktopCopyMeta {
                window: win.clone(),
                locator: Some(focused_loc.clone()),
                field: Some("value".to_string()),
                sensitive: false,
                hint: Some("order_code".to_string()),
            },
            true,
            Some("ORD-2026-88421"),
        );
        assert_eq!(
            text_copy,
            ResolvedDesktopCopy::CopySignal(Box::new(DesktopCopyPasteSignal::Copy {
                window: win.clone(),
                locator: Some(focused_loc.clone()),
                field: Some("value".to_string()),
                value: Some("ORD-2026-88421".to_string()),
                value_hash: fingerprint_value("ORD-2026-88421"),
                sensitive: false,
                hint: Some("order_code".to_string()),
            }))
        );

        // 4. Sensitive focused control redacts plaintext while retaining hash.
        let secret_copy = resolve_desktop_copy_capture(
            PendingDesktopCopyMeta {
                window: win.clone(),
                locator: Some(focused_loc.clone()),
                field: Some("value".to_string()),
                sensitive: true,
                hint: Some("api_secret".to_string()),
            },
            true,
            Some("MyCustomSecret99"),
        );
        assert_eq!(
            secret_copy,
            ResolvedDesktopCopy::CopySignal(Box::new(DesktopCopyPasteSignal::Copy {
                window: win,
                locator: Some(focused_loc),
                field: Some("value".to_string()),
                value: None,
                value_hash: fingerprint_value("MyCustomSecret99"),
                sensitive: true,
                hint: Some("api_secret".to_string()),
            }))
        );
    }

    #[cfg(all(windows, feature = "desktop"))]
    #[test]
    fn monitored_vks_covers_every_typing_activity_vk() {
        let monitored: BTreeSet<u16> = win_live::monitored_vks().iter().map(|&(c, _)| c).collect();
        for vk in 0x01u16..=0xFFu16 {
            if is_typing_activity_vk(false, false, vk) {
                assert!(
                    monitored.contains(&vk),
                    "typing activity VK 0x{vk:02X} missing from win_live::monitored_vks()"
                );
            }
        }
    }
}
