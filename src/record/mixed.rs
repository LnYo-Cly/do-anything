//! Unified browser + Windows desktop mixed-timeline recorder (`CH4`).
//!
//! Coordinates simultaneous live CDP browser capture (`src/record/browser.rs`)
//! and live Windows native desktop capture (`src/record/desktop_live.rs`) over
//! a single bounded `mpsc` coordinator channel into one deterministic timeline:
//!
//! - **Anti-double-recording**: managed browser context PIDs/HWNDs and `da studio`
//!   windows are registered in [`LiveDesktopExclusions`] before desktop capture
//!   begins, so browser interactions emit one high-precision `browser.*` CDP step
//!   and native desktop interactions emit one `desktop.*` step (while global
//!   `F9` / `F10` hotkeys remain active everywhere).
//! - **Domain transitions**: automatically emits `browser.switch_context` across
//!   managed browser contexts and `desktop.attach` on every browser -> desktop or
//!   desktop -> desktop window switch (including returning to a previously attached
//!   desktop window after browser actions).
//! - **Transient in-memory clipboard correlation (`Ctrl+C` -> `Ctrl+V`)**:
//!   watches clipboard sequence changes strictly in memory (cleared immediately on
//!   stop and `Drop`, never logged in plaintext, secret patterns redacted via
//!   [`Secrets`] and credential heuristics) and links copied/extracted values
//!   across browser and desktop boundaries via `save: var_n` and `${var_n}`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::{Value, json};

use crate::core::secrets::Secrets;

use super::desktop_live::summarize_desktop_event_for_ui;
pub use super::desktop_live::{
    DesktopCopyPasteSignal, DesktopRecordWarning, DesktopScopeFilter, DesktopWindowInfo,
    DesktopWindowTarget, LiveDesktopExclusions, MAX_CLIPBOARD_DECODE_BYTES,
    clipboard_text_looks_sensitive, decode_utf16le_clipboard_bytes, sanitize_clipboard_text,
    window_allowed_for_capture,
};
use super::{
    ContextRecordSpec, RecordResult, RecordedEvent, fingerprint_value, synthesize_recording,
};

/// Bounded coordinator channel capacity separating live collectors from timeline assembly.
pub const MIXED_TIMELINE_CHANNEL_BOUND: usize = 1024;

/// Returns `true` when this binary supports live unified browser + desktop mixed recording.
pub const fn is_mixed_recording_supported() -> bool {
    cfg!(all(windows, feature = "browser", feature = "desktop"))
}

/// Human-readable reason when live unified browser + desktop mixed recording is unavailable.
pub const fn mixed_recording_unavailable_reason() -> Option<&'static str> {
    #[cfg(all(windows, feature = "browser", feature = "desktop"))]
    {
        None
    }
    #[cfg(not(all(windows, feature = "browser", feature = "desktop")))]
    {
        Some(
            "live browser + desktop mixed recording requires Windows with both `browser` and `desktop` features enabled",
        )
    }
}

/// Real-time redacted status/step/warning update emitted by [`record_mixed`].
#[derive(Debug, Clone)]
pub enum MixedLiveUpdate {
    State {
        status: String,
        paused: bool,
        step_count: usize,
        captured_requests: usize,
    },
    Step {
        index: usize,
        context: String,
        kind: String,
        summary: String,
        visual_fallback: bool,
        step_count: usize,
        captured_requests: usize,
        paused: bool,
    },
    Warning {
        warning: DesktopRecordWarning,
        step_count: usize,
        paused: bool,
    },
}

/// Configuration for [`record_mixed`].
#[derive(Clone, Default)]
pub struct MixedRecordOptions {
    /// Single browser starting URL (used when `contexts` is empty).
    pub url: String,
    /// Named multi-context browser targets (`--context NAME=SPEC`).
    pub contexts: Vec<ContextRecordSpec>,
    /// Optional top-level DevTools endpoint (single-context browser mode).
    pub connect: Option<String>,
    /// Optional top-level persistent browser profile (single-context browser mode).
    pub profile: Option<String>,
    /// Optional sanitized network capture JSONL path (browser contexts).
    pub capture_network: Option<PathBuf>,
    /// Run managed browsers headless (default `false` for interactive recording).
    pub headless: bool,
    /// Show/hide the in-browser Closed Shadow DOM recording HUD.
    pub show_hud: Option<bool>,
    /// Keep browser windows open when recording finishes.
    pub keep_open: bool,
    /// Optional native desktop executable + args to launch before capture starts.
    pub desktop_launch: Vec<String>,
    /// Desktop scope filter (defaults to full-desktop capture minus exclusions).
    pub desktop_scope: DesktopScopeFilter,
    /// Optional extra title substrings to exclude dynamically (for example `"da studio"`).
    pub exclude_title_substrings: Vec<String>,
    /// Optional YAML `name:` override.
    pub case_name: Option<String>,
    /// Optional output YAML file path.
    pub out_path: Option<PathBuf>,
    /// Optional visual fallback crop directory (`<out-dir>/assets` by default).
    pub assets_dir: Option<PathBuf>,
    /// Optional event cap across the merged timeline.
    pub max_events: Option<usize>,
    /// Optional recording timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Suppress stderr status prompts.
    pub quiet: bool,
    /// Disable terminal stdin Enter-to-stop listener (used by `da studio`).
    pub disable_stdin_stop: bool,
    /// Optional cooperative stop flag shared with HUD, `F10`, and `da studio`.
    pub stop_flag: Option<Arc<AtomicBool>>,
    /// Optional cooperative pause flag shared with HUD, `F9`, and `da studio`.
    pub paused_flag: Option<Arc<AtomicBool>>,
    /// Optional live update callback.
    pub on_update: Option<Arc<dyn Fn(MixedLiveUpdate) + Send + Sync>>,
}

/// Snapshot of the latest transient in-memory clipboard entry observed during
/// an active recording session. Never serialized to disk or logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    pub seq: u32,
    pub text: Option<String>,
    pub value_hash: Option<String>,
    pub sensitive: bool,
}

/// Transient in-memory clipboard state tracker cleared immediately on stop and `Drop`.
#[derive(Debug, Default)]
pub struct InMemoryClipboardTracker {
    latest: Option<ClipboardSnapshot>,
    secrets: Secrets,
}

impl InMemoryClipboardTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a known runtime secret value so matching clipboard contents are
    /// always treated as sensitive (redacted to hash-only correlation).
    pub fn register_secret(&mut self, secret_value: &str) {
        self.secrets.record(secret_value);
    }

    /// Records a newly observed clipboard state in memory, enforcing secret
    /// redaction so sensitive plaintext is never retained.
    pub fn record(
        &mut self,
        seq: u32,
        text: Option<String>,
        value_hash: Option<String>,
        sensitive: bool,
    ) {
        let mut is_sensitive = sensitive;
        let mut computed_hash = value_hash.filter(|s| !s.trim().is_empty());
        let clean_text = match text {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    if computed_hash.is_none() {
                        computed_hash = fingerprint_value(trimmed);
                    }
                    let redacted = self.secrets.redact(trimmed);
                    if redacted != trimmed || clipboard_text_looks_sensitive(trimmed) {
                        is_sensitive = true;
                        None
                    } else if is_sensitive {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                }
            }
            None => None,
        };
        if clean_text.is_some() || computed_hash.is_some() {
            self.latest = Some(ClipboardSnapshot {
                seq,
                text: clean_text,
                value_hash: computed_hash,
                sensitive: is_sensitive,
            });
        }
    }

    pub fn latest(&self) -> Option<&ClipboardSnapshot> {
        self.latest.as_ref()
    }

    /// Immediately clears all transient clipboard text and secret state from memory.
    pub fn clear(&mut self) {
        if let Some(mut prev) = self.latest.take() {
            if let Some(mut s) = prev.text.take() {
                s.clear();
            }
            if let Some(mut h) = prev.value_hash.take() {
                h.clear();
            }
        }
        self.secrets = Secrets::new();
    }
}

impl Drop for InMemoryClipboardTracker {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Incoming chronological item placed on the bounded `MixedRecorder` channel.
#[derive(Debug, Clone)]
pub enum MixedTimelineInput {
    Browser {
        context: String,
        event: RecordedEvent,
        summary: String,
        captured_requests: usize,
    },
    Desktop {
        window: Option<DesktopWindowInfo>,
        event: RecordedEvent,
        summary: Value,
        replace_last: bool,
    },
    CopyPaste(DesktopCopyPasteSignal),
    Warning(DesktopRecordWarning),
    PauseState {
        paused: bool,
    },
}

/// Redacted step notification emitted by [`MixedTimelineAssembler`] whenever
/// a visible step is committed to the unified timeline.
#[derive(Debug, Clone)]
pub struct AssembledStepSummary {
    pub context: String,
    pub kind: String,
    pub summary: String,
    pub visual_fallback: bool,
    pub step_count: usize,
    pub captured_requests: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveDomain {
    Browser(String),
    Desktop {
        hwnd: isize,
        executable: String,
        title: String,
    },
}

/// Pure, deterministic unified timeline assembler combining browser CDP events,
/// Windows native desktop events, domain transitions, and in-memory clipboard
/// `Ctrl+C` -> `Ctrl+V` correlation.
#[derive(Debug)]
pub struct MixedTimelineAssembler {
    multi_browser_context: bool,
    events: Vec<RecordedEvent>,
    active_domain: Option<ActiveDomain>,
    last_browser_context: Option<String>,
    known_value_hashes: BTreeSet<String>,
    clipboard: InMemoryClipboardTracker,
    captured_requests: usize,
}

impl MixedTimelineAssembler {
    pub fn new(multi_browser_context: bool) -> Self {
        Self {
            multi_browser_context,
            events: Vec::new(),
            active_domain: None,
            last_browser_context: None,
            known_value_hashes: BTreeSet::new(),
            clipboard: InMemoryClipboardTracker::new(),
            captured_requests: 0,
        }
    }

    /// Registers a known secret value in the transient clipboard redactor.
    pub fn register_secret(&mut self, secret: &str) {
        self.clipboard.register_secret(secret);
    }

    pub fn events(&self) -> &[RecordedEvent] {
        &self.events
    }

    pub fn clipboard(&self) -> &InMemoryClipboardTracker {
        &self.clipboard
    }

    pub fn captured_requests(&self) -> usize {
        self.captured_requests
    }

    /// Clears transient in-memory clipboard state (automatically invoked on stop).
    pub fn clear_transient_state(&mut self) {
        self.clipboard.clear();
    }

    /// Applies one chronological [`MixedTimelineInput`] to the unified timeline,
    /// returning zero or more redacted live step summaries for UI streaming.
    pub fn push(&mut self, input: MixedTimelineInput) -> Vec<AssembledStepSummary> {
        match input {
            MixedTimelineInput::Browser {
                context,
                event,
                summary,
                captured_requests,
            } => {
                self.captured_requests = captured_requests.max(self.captured_requests);
                self.push_browser_event(context, event, summary)
            }
            MixedTimelineInput::Desktop {
                window,
                event,
                summary,
                replace_last,
            } => self.push_desktop_event(window, event, summary, replace_last),
            MixedTimelineInput::CopyPaste(signal) => self.push_copy_paste_signal(signal),
            MixedTimelineInput::Warning(_) | MixedTimelineInput::PauseState { .. } => Vec::new(),
        }
    }

    fn push_browser_event(
        &mut self,
        context: String,
        event: RecordedEvent,
        summary: String,
    ) -> Vec<AssembledStepSummary> {
        let mut out = Vec::new();
        match &event {
            RecordedEvent::Open { context: ctx, .. } => {
                let effective = ctx.clone().unwrap_or_else(|| context.clone());
                self.last_browser_context = Some(effective.clone());
                self.active_domain = Some(ActiveDomain::Browser(effective));
                self.events.push(event);
                out.push(AssembledStepSummary {
                    context,
                    kind: "browser.open".to_string(),
                    summary,
                    visual_fallback: false,
                    step_count: self.events.len(),
                    captured_requests: self.captured_requests,
                });
                return out;
            }
            RecordedEvent::SwitchContext { context: target } => {
                let target_name = target.clone();
                if self.last_browser_context.as_deref() == Some(target_name.as_str()) {
                    self.active_domain = Some(ActiveDomain::Browser(target_name));
                    return out;
                }
                self.last_browser_context = Some(target_name.clone());
                self.active_domain = Some(ActiveDomain::Browser(target_name.clone()));
                self.events.push(event);
                out.push(AssembledStepSummary {
                    context: target_name.clone(),
                    kind: "browser.switch_context".to_string(),
                    summary: format!("切换浏览器窗口 {target_name}"),
                    visual_fallback: false,
                    step_count: self.events.len(),
                    captured_requests: self.captured_requests,
                });
                return out;
            }
            _ => {}
        }

        // Ensure `browser.switch_context` is emitted whenever multi-context focus changes
        // between managed browser contexts (even across intervening desktop steps).
        if self.multi_browser_context
            && self.last_browser_context.as_deref() != Some(context.as_str())
        {
            self.events.push(RecordedEvent::SwitchContext {
                context: context.clone(),
            });
            self.last_browser_context = Some(context.clone());
            out.push(AssembledStepSummary {
                context: context.clone(),
                kind: "browser.switch_context".to_string(),
                summary: format!("切换浏览器窗口 {context}"),
                visual_fallback: false,
                step_count: self.events.len(),
                captured_requests: self.captured_requests,
            });
        }
        self.active_domain = Some(ActiveDomain::Browser(context.clone()));

        // Track value hashes produced by browser `read` / `copy` so subsequent desktop
        // `Ctrl+V` pastes correlate automatically across the browser -> desktop boundary.
        match &event {
            RecordedEvent::Read {
                value, value_hash, ..
            }
            | RecordedEvent::Copy {
                value, value_hash, ..
            } => {
                self.remember_source_hash(value.as_deref(), value_hash.as_deref());
            }
            _ => {}
        }

        let kind = browser_event_kind(&event).to_string();
        self.events.push(event);
        out.push(AssembledStepSummary {
            context,
            kind,
            summary,
            visual_fallback: false,
            step_count: self.events.len(),
            captured_requests: self.captured_requests,
        });
        out
    }

    fn ensure_desktop_attached(
        &mut self,
        win: &DesktopWindowInfo,
        out: &mut Vec<AssembledStepSummary>,
    ) {
        let already_attached = matches!(
            &self.active_domain,
            Some(ActiveDomain::Desktop {
                hwnd,
                executable,
                ..
            }) if *hwnd == win.hwnd && executable == &win.executable
        );
        if already_attached {
            return;
        }
        let executable = if win.executable.trim().is_empty() {
            None
        } else {
            Some(win.executable.clone())
        };
        let title_contains = if win.title.trim().is_empty() {
            None
        } else {
            Some(win.title.clone())
        };
        if executable.is_none() && title_contains.is_none() {
            return;
        }
        let attach_ev = RecordedEvent::DesktopAttach {
            title_contains: title_contains.clone(),
            executable: executable.clone(),
        };
        let summary_val = summarize_desktop_event_for_ui(&attach_ev);
        self.events.push(attach_ev);
        self.active_domain = Some(ActiveDomain::Desktop {
            hwnd: win.hwnd,
            executable: win.executable.clone(),
            title: win.title.clone(),
        });
        out.push(AssembledStepSummary {
            context: "desktop".to_string(),
            kind: "desktop.attach".to_string(),
            summary: summary_val
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("切换桌面窗口")
                .to_string(),
            visual_fallback: false,
            step_count: self.events.len(),
            captured_requests: self.captured_requests,
        });
    }

    fn push_desktop_event(
        &mut self,
        window: Option<DesktopWindowInfo>,
        event: RecordedEvent,
        summary: Value,
        replace_last: bool,
    ) -> Vec<AssembledStepSummary> {
        let mut out = Vec::new();

        if matches!(event, RecordedEvent::DesktopAttach { .. }) {
            if let Some(win) = window.as_ref() {
                self.ensure_desktop_attached(win, &mut out);
                return out;
            }
            if self.events.last() == Some(&event) {
                return out;
            }
            self.events.push(event);
            out.push(AssembledStepSummary {
                context: "desktop".to_string(),
                kind: "desktop.attach".to_string(),
                summary: summary
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("切换桌面窗口")
                    .to_string(),
                visual_fallback: false,
                step_count: self.events.len(),
                captured_requests: self.captured_requests,
            });
            return out;
        }

        if replace_last
            && let RecordedEvent::DesktopClick {
                locator: new_loc,
                button: new_btn,
            } = &event
            && let Some(RecordedEvent::DesktopClick {
                locator: prev_loc,
                button: prev_btn,
            }) = self.events.last_mut()
            && prev_loc == new_loc
        {
            *prev_btn = new_btn.clone();
            out.push(AssembledStepSummary {
                context: "desktop".to_string(),
                kind: "desktop.click".to_string(),
                summary: summary
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("双击")
                    .to_string(),
                visual_fallback: summary
                    .get("visual_fallback")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                step_count: self.events.len(),
                captured_requests: self.captured_requests,
            });
            return out;
        }

        if let Some(win) = window.as_ref() {
            self.ensure_desktop_attached(win, &mut out);
        }

        if let RecordedEvent::DesktopRead {
            value, value_hash, ..
        }
        | RecordedEvent::DesktopCopy {
            value, value_hash, ..
        } = &event
        {
            self.remember_source_hash(value.as_deref(), value_hash.as_deref());
        }

        let kind = summary
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("desktop")
            .to_string();
        let text_summary = summary
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("桌面操作")
            .to_string();
        let visual_fallback = summary
            .get("visual_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.events.push(event);
        out.push(AssembledStepSummary {
            context: "desktop".to_string(),
            kind,
            summary: text_summary,
            visual_fallback,
            step_count: self.events.len(),
            captured_requests: self.captured_requests,
        });
        out
    }

    fn push_copy_paste_signal(
        &mut self,
        signal: DesktopCopyPasteSignal,
    ) -> Vec<AssembledStepSummary> {
        let mut out = Vec::new();
        match signal {
            DesktopCopyPasteSignal::ClipboardChanged {
                seq,
                text,
                value_hash,
                sensitive,
            } => {
                self.clipboard.record(seq, text, value_hash, sensitive);
            }
            DesktopCopyPasteSignal::Copy {
                window,
                locator,
                field,
                value,
                value_hash,
                sensitive,
                hint,
            } => {
                self.ensure_desktop_attached(&window, &mut out);
                let next_seq = self.clipboard.latest().map_or(1, |c| c.seq.wrapping_add(1));
                self.clipboard
                    .record(next_seq, value.clone(), value_hash.clone(), sensitive);
                let effective_sensitive =
                    sensitive || self.clipboard.latest().is_some_and(|c| c.sensitive);
                let effective_hash = self
                    .clipboard
                    .latest()
                    .and_then(|c| c.value_hash.clone())
                    .or(value_hash);
                let effective_text = if effective_sensitive {
                    None
                } else {
                    self.clipboard
                        .latest()
                        .and_then(|c| c.text.clone())
                        .or(value)
                };
                if let Some(h) = effective_hash.as_deref() {
                    self.known_value_hashes.insert(h.to_string());
                }
                if let Some(loc) = locator {
                    let ev = RecordedEvent::DesktopCopy {
                        locator: loc,
                        field,
                        value: effective_text,
                        value_hash: effective_hash,
                        hint,
                        sensitive: effective_sensitive,
                    };
                    let summary_val = summarize_desktop_event_for_ui(&ev);
                    self.events.push(ev);
                    out.push(AssembledStepSummary {
                        context: "desktop".to_string(),
                        kind: "desktop.copy".to_string(),
                        summary: summary_val
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or("复制文本")
                            .to_string(),
                        visual_fallback: false,
                        step_count: self.events.len(),
                        captured_requests: self.captured_requests,
                    });
                } else {
                    let ev = RecordedEvent::DesktopPress {
                        key: "Ctrl+C".to_string(),
                    };
                    self.events.push(ev);
                    out.push(AssembledStepSummary {
                        context: "desktop".to_string(),
                        kind: "desktop.press".to_string(),
                        summary: "快捷键 Ctrl+C".to_string(),
                        visual_fallback: false,
                        step_count: self.events.len(),
                        captured_requests: self.captured_requests,
                    });
                }
            }
            DesktopCopyPasteSignal::Paste {
                window,
                focused_locator,
                focused_sensitive,
                clipboard_text,
                clipboard_hash,
                clipboard_sensitive,
            } => {
                self.ensure_desktop_attached(&window, &mut out);
                let resolved_hash = clipboard_hash
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| clipboard_text.as_deref().and_then(fingerprint_value))
                    .or_else(|| self.clipboard.latest().and_then(|c| c.value_hash.clone()));
                let resolved_text = clipboard_text
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| self.clipboard.latest().and_then(|c| c.text.clone()));
                let resolved_sensitive = focused_sensitive
                    || clipboard_sensitive
                    || self.clipboard.latest().is_some_and(|c| c.sensitive);
                let hash_matches_source = resolved_hash
                    .as_deref()
                    .is_some_and(|h| self.known_value_hashes.contains(h));

                if hash_matches_source && let Some(loc) = focused_locator {
                    let ev = RecordedEvent::DesktopType {
                        locator: loc,
                        text: if resolved_sensitive {
                            String::new()
                        } else {
                            resolved_text.unwrap_or_default()
                        },
                        sensitive: resolved_sensitive,
                        secret_hint: if resolved_sensitive {
                            Some("DESKTOP_SECRET".to_string())
                        } else {
                            None
                        },
                        value_hash: resolved_hash,
                    };
                    let summary_val = summarize_desktop_event_for_ui(&ev);
                    self.events.push(ev);
                    out.push(AssembledStepSummary {
                        context: "desktop".to_string(),
                        kind: "desktop.type".to_string(),
                        summary: summary_val
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or("粘贴关联变量")
                            .to_string(),
                        visual_fallback: false,
                        step_count: self.events.len(),
                        captured_requests: self.captured_requests,
                    });
                } else {
                    let ev = RecordedEvent::DesktopPress {
                        key: "Ctrl+V".to_string(),
                    };
                    self.events.push(ev);
                    out.push(AssembledStepSummary {
                        context: "desktop".to_string(),
                        kind: "desktop.press".to_string(),
                        summary: "快捷键 Ctrl+V".to_string(),
                        visual_fallback: false,
                        step_count: self.events.len(),
                        captured_requests: self.captured_requests,
                    });
                }
            }
        }
        out
    }

    fn remember_source_hash(&mut self, value: Option<&str>, value_hash: Option<&str>) {
        if let Some(h) = value_hash.map(str::trim).filter(|s| !s.is_empty()) {
            self.known_value_hashes.insert(h.to_string());
            return;
        }
        if let Some(v) = value
            && let Some(h) = fingerprint_value(v)
        {
            self.known_value_hashes.insert(h);
        }
    }

    /// Synthesizes the merged timeline into deterministic `da lint`-clean YAML,
    /// immediately clearing transient clipboard data before returning.
    pub fn finish_synthesize(&mut self, case_name: &str) -> Result<RecordResult, String> {
        self.clear_transient_state();
        synthesize_recording(case_name, &self.events)
    }
}

fn browser_event_kind(event: &RecordedEvent) -> &'static str {
    match event {
        RecordedEvent::Open { .. } | RecordedEvent::Navigate { .. } => "browser.open",
        RecordedEvent::SwitchContext { .. } => "browser.switch_context",
        RecordedEvent::SwitchTab { .. } => "browser.switch_tab",
        RecordedEvent::Click { .. } => "browser.click",
        RecordedEvent::Fill { .. } => "browser.type",
        RecordedEvent::Select { .. } => "browser.select",
        RecordedEvent::Press { .. } => "browser.press",
        RecordedEvent::Read { .. } => "browser.read",
        RecordedEvent::Copy { .. } => "browser.copy",
        _ => "browser",
    }
}

/// Runs a unified browser + Windows native desktop mixed-timeline recording session.
///
/// Opens all managed browser contexts first, registers their OS PIDs into
/// [`LiveDesktopExclusions`] to guarantee zero double-recording, then launches
/// the Windows desktop collector and merges both streams over a bounded `mpsc`
/// channel into one deterministic YAML flow.
pub fn record_mixed(options: &MixedRecordOptions) -> Result<RecordResult, String> {
    #[cfg(all(windows, feature = "browser", feature = "desktop"))]
    {
        win_mixed::record_mixed_win32(options)
    }
    #[cfg(not(all(windows, feature = "browser", feature = "desktop")))]
    {
        let _ = options;
        Err(mixed_recording_unavailable_reason()
            .unwrap_or("live browser + desktop mixed recording is unavailable on this target")
            .to_string())
    }
}

/// Converts a [`MixedLiveUpdate::Step`] into a compact JSON payload suitable for
/// Studio `/ws/studio` live step feeds.
pub fn mixed_step_to_ws_json(
    index: usize,
    context: &str,
    kind: &str,
    summary: &str,
    visual_fallback: bool,
) -> Value {
    json!({
        "index": index,
        "context": context,
        "kind": kind,
        "summary": summary,
        "visual_fallback": visual_fallback,
    })
}

#[cfg(all(windows, feature = "browser", feature = "desktop"))]
mod win_mixed {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        LiveDesktopExclusions, MIXED_TIMELINE_CHANNEL_BOUND, MixedLiveUpdate, MixedRecordOptions,
        MixedTimelineAssembler, MixedTimelineInput,
    };
    use crate::record::browser::{
        BrowserRawEvent, BrowserRecordControl, BrowserRecordOptions, LiveRecordUpdate,
        record_browser_controlled,
    };
    use crate::record::desktop_live::{DesktopLiveOptions, DesktopLiveUpdate, record_desktop_live};
    use crate::record::{RecordResult, write_yaml_output};

    const COORD_POLL_INTERVAL: Duration = Duration::from_millis(25);
    type BrowserReadyBarrier = Arc<(Mutex<Option<Result<Vec<u32>, String>>>, Condvar)>;

    pub(super) fn record_mixed_win32(options: &MixedRecordOptions) -> Result<RecordResult, String> {
        let multi_context = !options.contexts.is_empty();
        if !multi_context && options.url.trim().is_empty() {
            return Err(
                "mixed recording requires at least one browser `--url` or `--context`".to_string(),
            );
        }

        let stop_flag = options
            .stop_flag
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let paused_flag = options
            .paused_flag
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

        // Pre-populate live exclusion registry with all static exclusions + Studio title guard.
        let live_exclusions = Arc::new(LiveDesktopExclusions::new());
        for &pid in &options.desktop_scope.exclude_pids {
            live_exclusions.exclude_pid(pid);
        }
        for &hwnd in &options.desktop_scope.exclude_hwnds {
            live_exclusions.exclude_hwnd(hwnd);
        }
        for title in &options.desktop_scope.exclude_title_substrings {
            live_exclusions.exclude_title_substring(title);
        }
        for title in &options.exclude_title_substrings {
            live_exclusions.exclude_title_substring(title);
        }

        let (tx, rx) = mpsc::sync_channel::<MixedTimelineInput>(MIXED_TIMELINE_CHANNEL_BOUND);

        // Ready barrier: register all managed browser PIDs into `live_exclusions`
        // BEFORE spawning the desktop collector so startup clicks can never double-record.
        let browser_ready: BrowserReadyBarrier = Arc::new((Mutex::new(None), Condvar::new()));

        let browser_opts = BrowserRecordOptions {
            url: options.url.clone(),
            contexts: options.contexts.clone(),
            case_name: options.case_name.clone(),
            out_path: None,
            connect: options.connect.clone(),
            profile: options.profile.clone(),
            capture_network: options.capture_network.clone(),
            headless: options.headless,
            max_events: None,
            timeout_ms: options.timeout_ms,
            keep_open: options.keep_open,
            quiet: options.quiet,
            show_hud: options.show_hud,
            ..BrowserRecordOptions::default()
        };

        let browser_tx = tx.clone();
        let browser_state_tx = tx.clone();
        let browser_stop = Arc::clone(&stop_flag);
        let browser_paused = Arc::clone(&paused_flag);
        let ready_on_pids = Arc::clone(&browser_ready);
        let ready_on_finish = Arc::clone(&browser_ready);
        let exclusions_for_browser = Arc::clone(&live_exclusions);
        let disable_stdin = options.disable_stdin_stop;

        let browser_handle = thread::Builder::new()
            .name("da-mixed-browser".to_string())
            .spawn(move || {
                let control = BrowserRecordControl {
                    stop_flag: Arc::clone(&browser_stop),
                    paused_flag: Arc::clone(&browser_paused),
                    on_update: Some(Arc::new(move |upd: LiveRecordUpdate| {
                        if let LiveRecordUpdate::State { paused, .. } = upd {
                            let _ = browser_state_tx
                                .try_send(MixedTimelineInput::PauseState { paused });
                        }
                    })),
                    on_raw_event: Some(Arc::new(move |raw: BrowserRawEvent| {
                        let _ = browser_tx.send(MixedTimelineInput::Browser {
                            context: raw.context,
                            event: raw.event,
                            summary: raw.summary,
                            captured_requests: raw.captured_requests,
                        });
                    })),
                    on_browser_pids: Some(Arc::new(move |pids: Vec<u32>| {
                        exclusions_for_browser.exclude_pids(&pids);
                        let (lock, cvar) = &*ready_on_pids;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(Ok(pids));
                            cvar.notify_all();
                        }
                    })),
                    disable_stdin_stop: disable_stdin,
                    skip_synthesis_write: true,
                };
                let res = record_browser_controlled(&browser_opts, Some(control));
                // Wake coordinator if browser failed before firing `on_browser_pids`.
                {
                    let (lock, cvar) = &*ready_on_finish;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.is_none() {
                        *guard = Some(match &res {
                            Ok(_) => Ok(Vec::new()),
                            Err(err) => Err(err.clone()),
                        });
                        cvar.notify_all();
                    }
                }
                // If all browser contexts closed, cooperate by stopping the desktop thread too.
                browser_stop.store(true, Ordering::SeqCst);
                res
            })
            .map_err(|err| format!("failed to spawn mixed browser recorder thread: {err}"))?;

        // Wait for browser contexts to finish launching and registering their PIDs.
        let browser_startup_res = {
            let (lock, cvar) = &*browser_ready;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while guard.is_none() {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            guard.clone().unwrap_or(Ok(Vec::new()))
        };
        if let Err(err) = browser_startup_res {
            stop_flag.store(true, Ordering::SeqCst);
            let _ = browser_handle.join();
            return Err(err);
        }

        // Now that every managed browser PID is registered in `live_exclusions`,
        // spawn the Windows native desktop collector.
        let desktop_tx = tx.clone();
        let desktop_stop = Arc::clone(&stop_flag);
        let desktop_paused = Arc::clone(&paused_flag);
        let desktop_opts = DesktopLiveOptions {
            launch_command: options.desktop_launch.clone(),
            scope: options.desktop_scope.clone(),
            live_exclusions: Some(Arc::clone(&live_exclusions)),
            case_name: options.case_name.clone(),
            out_path: options.out_path.clone(),
            assets_dir: options.assets_dir.clone(),
            max_events: None,
            timeout_ms: options.timeout_ms,
            quiet: options.quiet,
            skip_synthesis_write: true,
            emit_clipboard_hooks: true,
            stop_flag: Some(Arc::clone(&desktop_stop)),
            paused_flag: Some(Arc::clone(&desktop_paused)),
            on_update: Some(Arc::new(move |upd: DesktopLiveUpdate| {
                if let Some(warning) = upd.warning {
                    let _ = desktop_tx.try_send(MixedTimelineInput::Warning(warning));
                    return;
                }
                if let Some(sig) = upd.copy_paste {
                    let _ = desktop_tx.send(MixedTimelineInput::CopyPaste(sig));
                    return;
                }
                if let Some(ev) = upd.event {
                    let _ = desktop_tx.send(MixedTimelineInput::Desktop {
                        window: upd.window,
                        event: ev,
                        summary: upd.step_summary.unwrap_or_default(),
                        replace_last: upd.replace_last_event,
                    });
                } else {
                    let _ =
                        desktop_tx.try_send(MixedTimelineInput::PauseState { paused: upd.paused });
                }
            })),
        };

        let desktop_handle = match thread::Builder::new()
            .name("da-mixed-desktop".to_string())
            .spawn(move || {
                let res = record_desktop_live(&desktop_opts);
                desktop_stop.store(true, Ordering::SeqCst);
                res
            }) {
            Ok(h) => h,
            Err(err) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = browser_handle.join();
                return Err(format!(
                    "failed to spawn mixed desktop recorder thread: {err}"
                ));
            }
        };

        // Drop coordinator's sender copy so `rx` closes cleanly once both workers exit.
        drop(tx);

        let mut assembler = MixedTimelineAssembler::new(multi_context);
        let mut last_notified_paused = paused_flag.load(Ordering::SeqCst);
        let started = Instant::now();
        let max_duration = options.timeout_ms.map(Duration::from_millis);

        if let Some(cb) = &options.on_update {
            cb(MixedLiveUpdate::State {
                status: "recording".to_string(),
                paused: last_notified_paused,
                step_count: 0,
                captured_requests: 0,
            });
        }

        loop {
            if let Some(limit) = max_duration
                && started.elapsed() >= limit
            {
                stop_flag.store(true, Ordering::SeqCst);
            }
            if let Some(max_ev) = options.max_events
                && assembler.events().len() >= max_ev
            {
                stop_flag.store(true, Ordering::SeqCst);
            }

            match rx.recv_timeout(COORD_POLL_INTERVAL) {
                Ok(item) => {
                    dispatch_assembled_item(
                        item,
                        &mut assembler,
                        &paused_flag,
                        &mut last_notified_paused,
                        &options.on_update,
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let cur_paused = paused_flag.load(Ordering::SeqCst);
                    if cur_paused != last_notified_paused {
                        last_notified_paused = cur_paused;
                        if let Some(cb) = &options.on_update {
                            cb(MixedLiveUpdate::State {
                                status: if cur_paused { "paused" } else { "recording" }.to_string(),
                                paused: cur_paused,
                                step_count: assembler.events().len(),
                                captured_requests: assembler.captured_requests(),
                            });
                        }
                    }
                    if stop_flag.load(Ordering::SeqCst)
                        && browser_handle.is_finished()
                        && desktop_handle.is_finished()
                    {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        // Drain any remaining queued items after both workers finished.
        while let Ok(item) = rx.try_recv() {
            dispatch_assembled_item(
                item,
                &mut assembler,
                &paused_flag,
                &mut last_notified_paused,
                &options.on_update,
            );
        }

        stop_flag.store(true, Ordering::SeqCst);
        let browser_res = browser_handle
            .join()
            .unwrap_or_else(|_| Err("mixed browser recorder thread panicked".to_string()));
        let desktop_res = desktop_handle
            .join()
            .unwrap_or_else(|_| Err("mixed desktop recorder thread panicked".to_string()));

        // Surface worker errors cleanly while always clearing transient clipboard state.
        assembler.clear_transient_state();
        let browser_summary = browser_res?;
        let _ = desktop_res?;

        let default_name = options
            .out_path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Recorded Mixed Flow");
        let mut result =
            assembler.finish_synthesize(options.case_name.as_deref().unwrap_or(default_name))?;
        result.network_capture_path = browser_summary.network_capture_path;
        result.captured_requests = browser_summary.captured_requests;
        if let Some(dest) = options.out_path.as_deref() {
            write_yaml_output(dest, &result.yaml)?;
            result.output_path = Some(dest.to_path_buf());
        }
        if let Some(cb) = &options.on_update {
            cb(MixedLiveUpdate::State {
                status: "stopped".to_string(),
                paused: false,
                step_count: result.step_count,
                captured_requests: result.captured_requests,
            });
        }
        Ok(result)
    }

    fn dispatch_assembled_item(
        item: MixedTimelineInput,
        assembler: &mut MixedTimelineAssembler,
        paused_flag: &Arc<AtomicBool>,
        last_notified_paused: &mut bool,
        on_update: &Option<Arc<dyn Fn(MixedLiveUpdate) + Send + Sync>>,
    ) {
        match item {
            MixedTimelineInput::Warning(warning) => {
                if let Some(cb) = on_update {
                    cb(MixedLiveUpdate::Warning {
                        warning,
                        step_count: assembler.events().len(),
                        paused: paused_flag.load(Ordering::SeqCst),
                    });
                }
            }
            MixedTimelineInput::PauseState { paused } => {
                if paused != *last_notified_paused {
                    *last_notified_paused = paused;
                    if let Some(cb) = on_update {
                        cb(MixedLiveUpdate::State {
                            status: if paused { "paused" } else { "recording" }.to_string(),
                            paused,
                            step_count: assembler.events().len(),
                            captured_requests: assembler.captured_requests(),
                        });
                    }
                }
            }
            other => {
                let summaries = assembler.push(other);
                let paused = paused_flag.load(Ordering::SeqCst);
                if let Some(cb) = on_update {
                    for s in summaries {
                        cb(MixedLiveUpdate::Step {
                            index: s.step_count,
                            context: s.context,
                            kind: s.kind,
                            summary: s.summary,
                            visual_fallback: s.visual_fallback,
                            step_count: s.step_count,
                            captured_requests: s.captured_requests,
                            paused,
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{RecordedDesktopLocator, RecordedLocator};

    fn win(hwnd: isize, pid: u32, exe: &str, title: &str) -> DesktopWindowInfo {
        DesktopWindowInfo {
            hwnd,
            pid,
            executable: exe.to_string(),
            title: title.to_string(),
            class_name: "AppWindow".to_string(),
            width: 1200,
            height: 800,
        }
    }

    #[test]
    fn live_desktop_exclusions_blocks_managed_browser_pids_hwnds_and_studio_title() {
        let scope = DesktopScopeFilter::default();
        let exclusions = LiveDesktopExclusions::new();
        exclusions.exclude_pids(&[4100, 4101]);
        exclusions.exclude_hwnd(9001);
        exclusions.exclude_title_substring("da studio");

        let managed_chrome = win(100, 4100, "chrome.exe", "Registration - Google Chrome");
        let managed_popup = win(101, 4101, "chrome.exe", "Auth Popup - Google Chrome");
        let excluded_hwnd_win = win(9001, 5200, "notepad.exe", "Scratch");
        let studio_win = win(102, 5300, "msedge.exe", "da studio — RPA 工作台");
        let wechat_win = win(200, 6000, "WeChat.exe", "微信");
        let vscode_win = win(201, 6100, "Code.exe", "workspace - Visual Studio Code");

        assert!(!window_allowed_for_capture(
            &scope,
            Some(&exclusions),
            &managed_chrome
        ));
        assert!(!window_allowed_for_capture(
            &scope,
            Some(&exclusions),
            &managed_popup
        ));
        assert!(!window_allowed_for_capture(
            &scope,
            Some(&exclusions),
            &excluded_hwnd_win
        ));
        assert!(!window_allowed_for_capture(
            &scope,
            Some(&exclusions),
            &studio_win
        ));
        assert!(window_allowed_for_capture(
            &scope,
            Some(&exclusions),
            &wechat_win
        ));
        assert!(window_allowed_for_capture(
            &scope,
            Some(&exclusions),
            &vscode_win
        ));
        assert_eq!(exclusions.excluded_pids(), vec![4100, 4101]);
    }

    #[test]
    fn mixed_timeline_emits_switch_context_and_desktop_attach_across_domain_transitions() {
        let mut asm = MixedTimelineAssembler::new(true);
        let wechat = win(200, 6000, "WeChat.exe", "微信");
        let vscode = win(201, 6100, "Code.exe", "main.rs - Visual Studio Code");

        // 1. Open two browser contexts (`reg`, `platform_a`).
        asm.push(MixedTimelineInput::Browser {
            context: "reg".to_string(),
            event: RecordedEvent::Open {
                url: "http://127.0.0.1:8080/register".to_string(),
                connect: None,
                profile: None,
                context: Some("reg".to_string()),
                incognito: true,
            },
            summary: "open register".to_string(),
            captured_requests: 0,
        });
        asm.push(MixedTimelineInput::Browser {
            context: "platform_a".to_string(),
            event: RecordedEvent::Open {
                url: "http://127.0.0.1:8080/platform".to_string(),
                connect: None,
                profile: Some("work".to_string()),
                context: Some("platform_a".to_string()),
                incognito: false,
            },
            summary: "open platform".to_string(),
            captured_requests: 0,
        });

        // 2. Interact in `reg` -> emits `browser.switch_context { context: "reg" }`.
        asm.push(MixedTimelineInput::Browser {
            context: "reg".to_string(),
            event: RecordedEvent::Click {
                locator: RecordedLocator {
                    testid: Some("start-btn".to_string()),
                    ..Default::default()
                },
                tag: Some("button".to_string()),
                input_type: None,
            },
            summary: "click start-btn".to_string(),
            captured_requests: 1,
        });

        // 3. Jump to WeChat -> emits `desktop.attach` automatically.
        asm.push(MixedTimelineInput::Desktop {
            window: Some(wechat.clone()),
            event: RecordedEvent::DesktopClick {
                locator: RecordedDesktopLocator {
                    role: Some("Button".to_string()),
                    name: Some("发送".to_string()),
                    ..Default::default()
                },
                button: None,
            },
            summary: json!({ "kind": "desktop.click", "summary": "点击 发送" }),
            replace_last: false,
        });

        // 4. Jump to VS Code -> emits second `desktop.attach`.
        asm.push(MixedTimelineInput::Desktop {
            window: Some(vscode),
            event: RecordedEvent::DesktopPress {
                key: "Ctrl+S".to_string(),
            },
            summary: json!({ "kind": "desktop.press", "summary": "快捷键 Ctrl+S" }),
            replace_last: false,
        });

        // 5. Return to browser `platform_a` -> emits `browser.switch_context { context: "platform_a" }`.
        asm.push(MixedTimelineInput::Browser {
            context: "platform_a".to_string(),
            event: RecordedEvent::Click {
                locator: RecordedLocator {
                    testid: Some("confirm-btn".to_string()),
                    ..Default::default()
                },
                tag: Some("button".to_string()),
                input_type: None,
            },
            summary: "click confirm-btn".to_string(),
            captured_requests: 2,
        });

        // 6. Return to WeChat after browser -> MUST re-emit `desktop.attach` so replay re-focuses WeChat!
        asm.push(MixedTimelineInput::Desktop {
            window: Some(wechat),
            event: RecordedEvent::DesktopClick {
                locator: RecordedDesktopLocator {
                    role: Some("Button".to_string()),
                    name: Some("完成".to_string()),
                    ..Default::default()
                },
                button: None,
            },
            summary: json!({ "kind": "desktop.click", "summary": "点击 完成" }),
            replace_last: false,
        });

        let result = asm
            .finish_synthesize("Mixed Transitions")
            .expect("synthesize");
        let yaml = &result.yaml;
        assert_eq!(
            yaml.matches("- browser.switch_context:").count(),
            2,
            "{yaml}"
        );
        assert_eq!(yaml.matches("- desktop.attach:").count(), 3, "{yaml}");
        assert!(yaml.contains("executable: \"WeChat.exe\""), "{yaml}");
        assert!(yaml.contains("executable: \"Code.exe\""), "{yaml}");
    }

    #[test]
    fn mixed_timeline_correlates_browser_copy_and_read_to_desktop_ctrl_v_paste() {
        let mut asm = MixedTimelineAssembler::new(false);
        let wechat = win(200, 6000, "WeChat.exe", "微信");

        asm.push(MixedTimelineInput::Browser {
            context: "default".to_string(),
            event: RecordedEvent::Open {
                url: "http://127.0.0.1:8080/auth".to_string(),
                connect: None,
                profile: None,
                context: None,
                incognito: false,
            },
            summary: "open auth".to_string(),
            captured_requests: 0,
        });
        // Operator copies auth link in browser (`Ctrl+C` -> `RecordedEvent::Copy`).
        let copied_url = "http://127.0.0.1:8080/verify?code=AUTH-998877";
        asm.push(MixedTimelineInput::Browser {
            context: "default".to_string(),
            event: RecordedEvent::Copy {
                locator: RecordedLocator {
                    testid: Some("auth-link".to_string()),
                    ..Default::default()
                },
                value: Some(copied_url.to_string()),
                value_hash: fingerprint_value(copied_url),
                attribute: None,
                hint: Some("auth_link".to_string()),
                sensitive: false,
            },
            summary: "copy auth-link".to_string(),
            captured_requests: 0,
        });
        // Operator switches to WeChat and presses `Ctrl+V` in the message Edit box.
        asm.push(MixedTimelineInput::CopyPaste(
            DesktopCopyPasteSignal::Paste {
                window: wechat.clone(),
                focused_locator: Some(RecordedDesktopLocator {
                    automation_id: Some("chatInput".to_string()),
                    ..Default::default()
                }),
                focused_sensitive: false,
                clipboard_text: Some(copied_url.to_string()),
                clipboard_hash: fingerprint_value(copied_url),
                clipboard_sensitive: false,
            },
        ));
        // Unrelated `Ctrl+V` (value not from any recorded source) stays `desktop.press: Ctrl+V`.
        asm.push(MixedTimelineInput::CopyPaste(
            DesktopCopyPasteSignal::Paste {
                window: wechat,
                focused_locator: Some(RecordedDesktopLocator {
                    automation_id: Some("notesInput".to_string()),
                    ..Default::default()
                }),
                focused_sensitive: false,
                clipboard_text: Some("UNCORRELATED_CLIPBOARD_TEXT".to_string()),
                clipboard_hash: fingerprint_value("UNCORRELATED_CLIPBOARD_TEXT"),
                clipboard_sensitive: false,
            },
        ));

        let result = asm
            .finish_synthesize("Browser Copy To Desktop Paste")
            .expect("synthesize");
        let yaml = &result.yaml;
        assert!(yaml.contains("- browser.read:"), "{yaml}");
        assert!(yaml.contains("auth_link: \"$.text\""), "{yaml}");
        assert!(yaml.contains("- desktop.attach:"), "{yaml}");
        assert!(yaml.contains("- desktop.type:"), "{yaml}");
        assert!(yaml.contains("text: \"${auth_link}\""), "{yaml}");
        assert!(yaml.contains("key: \"Ctrl+V\""), "{yaml}");
        assert!(
            !yaml.contains(copied_url),
            "hardcoded copied url leaked:\n{yaml}"
        );
    }

    #[test]
    fn mixed_timeline_correlates_desktop_ctrl_c_to_browser_fill_and_desktop_paste() {
        let mut asm = MixedTimelineAssembler::new(false);
        let erp = win(300, 7000, "ErpClient.exe", "Order ERP");
        let wechat = win(200, 6000, "WeChat.exe", "微信");

        asm.push(MixedTimelineInput::Browser {
            context: "default".to_string(),
            event: RecordedEvent::Open {
                url: "http://127.0.0.1:8080/records".to_string(),
                connect: None,
                profile: None,
                context: None,
                incognito: false,
            },
            summary: "open records".to_string(),
            captured_requests: 0,
        });

        // Operator copies an order code in ERP via `Ctrl+C`.
        let order_code = "ORD-2026-88421";
        asm.push(MixedTimelineInput::CopyPaste(
            DesktopCopyPasteSignal::Copy {
                window: erp,
                locator: Some(RecordedDesktopLocator {
                    automation_id: Some("orderCodeBox".to_string()),
                    ..Default::default()
                }),
                field: Some("value".to_string()),
                value: Some(order_code.to_string()),
                value_hash: fingerprint_value(order_code),
                sensitive: false,
                hint: Some("order_code".to_string()),
            },
        ));

        // Operator pastes it into a browser form field (`Fill`) AND into WeChat (`Ctrl+V`).
        asm.push(MixedTimelineInput::Browser {
            context: "default".to_string(),
            event: RecordedEvent::Fill {
                locator: RecordedLocator {
                    testid: Some("order-input".to_string()),
                    ..Default::default()
                },
                value: order_code.to_string(),
                sensitive: false,
                secret_hint: None,
                value_hash: fingerprint_value(order_code),
            },
            summary: "fill order-input".to_string(),
            captured_requests: 0,
        });
        asm.push(MixedTimelineInput::CopyPaste(
            DesktopCopyPasteSignal::Paste {
                window: wechat,
                focused_locator: Some(RecordedDesktopLocator {
                    automation_id: Some("chatInput".to_string()),
                    ..Default::default()
                }),
                focused_sensitive: false,
                clipboard_text: Some(order_code.to_string()),
                clipboard_hash: fingerprint_value(order_code),
                clipboard_sensitive: false,
            },
        ));

        let result = asm
            .finish_synthesize("Desktop Copy Cross App")
            .expect("synthesize");
        let yaml = &result.yaml;
        assert!(yaml.contains("- desktop.read:"), "{yaml}");
        assert!(yaml.contains("order_code: \"$.value\""), "{yaml}");
        assert!(yaml.contains("- browser.type:"), "{yaml}");
        assert!(yaml.contains("- desktop.type:"), "{yaml}");
        assert_eq!(
            yaml.matches("text: \"${order_code}\"").count(),
            2,
            "both browser and WeChat consumers should bind `${{order_code}}`:\n{yaml}"
        );
        assert!(
            !yaml.contains(order_code),
            "raw copied value should be replaced by variable:\n{yaml}"
        );
    }

    #[test]
    fn transient_clipboard_redacts_secrets_and_clears_on_finish() {
        let mut asm = MixedTimelineAssembler::new(false);
        asm.register_secret("CustomCorpSecret99!");

        // 1. Registered secret and token-shaped clipboard entries NEVER keep plaintext.
        asm.push(MixedTimelineInput::CopyPaste(
            DesktopCopyPasteSignal::ClipboardChanged {
                seq: 10,
                text: Some("Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123def456".to_string()),
                value_hash: None,
                sensitive: false,
            },
        ));
        let snap1 = asm.clipboard().latest().expect("clipboard snapshot");
        assert!(snap1.sensitive);
        assert!(
            snap1.text.is_none(),
            "Bearer JWT plaintext must never be retained"
        );
        assert!(snap1.value_hash.is_some());

        asm.push(MixedTimelineInput::CopyPaste(
            DesktopCopyPasteSignal::ClipboardChanged {
                seq: 11,
                text: Some("CustomCorpSecret99!".to_string()),
                value_hash: None,
                sensitive: false,
            },
        ));
        let snap2 = asm.clipboard().latest().expect("secret snapshot");
        assert!(snap2.sensitive);
        assert!(
            snap2.text.is_none(),
            "Secrets-matched text must never be retained"
        );

        // 2. Finish clears transient clipboard state completely.
        asm.clear_transient_state();
        assert!(asm.clipboard().latest().is_none());
    }

    #[test]
    fn utf16le_clipboard_decoder_handles_cjk_nul_and_bounds() {
        // "你好世界\0trailing"
        let mut bytes: Vec<u8> = "你好世界"
            .encode_utf16()
            .chain(std::iter::once(0u16))
            .chain("ignored".encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            decode_utf16le_clipboard_bytes(&bytes).as_deref(),
            Some("你好世界")
        );

        // Oversized buffer is bounded without panicking.
        bytes = [b'A', 0u8].repeat(MAX_CLIPBOARD_DECODE_BYTES);
        let decoded = decode_utf16le_clipboard_bytes(&bytes).expect("bounded decode");
        assert_eq!(decoded.len(), MAX_CLIPBOARD_DECODE_BYTES / 2);

        // Credential heuristics.
        assert!(clipboard_text_looks_sensitive("sk-live-abcdef123456"));
        assert!(clipboard_text_looks_sensitive(
            "https://alice:pass123@example.com/app"
        ));
        assert!(!clipboard_text_looks_sensitive("ORD-2026-88421"));
    }
}
