//! Live CDP browser interaction recorder for `da record`.
//!
//! Supports single-context (`--url`) and simultaneous multi-context
//! (`--context <NAME>=<SPEC>`) recording, automatic `browser.switch_context`
//! and opener-owned `browser.switch_tab` instrumentation, explicit `Alt+Shift+E`
//! / `Alt+Shift+U` extraction into `save:`, copy-to-paste/navigation `${var}`
//! correlation, and optional credential-stripped `--capture-network` JSONL capture.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::secrets::{MARKER as SECRET_MARKER, Secrets};
use crate::drivers::browser::cdp::{CdpError, Connection, Deadline};
use crate::drivers::browser::connect::{CONNECT_TIMEOUT, ConnectTarget};
use crate::drivers::browser::launch::Launched;

pub use super::{ContextRecordSpec, parse_context_spec, validate_context_specs};
use super::{
    DEFAULT_CONTEXT_NAME, RecordResult, RecordedEvent, RecordedLocator, identifier_tokens,
    synthesize_recording, urls_canonically_equal, write_yaml_output,
};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const LAUNCH_TIMEOUT_ENV: &str = "DA_BROWSER_LAUNCH_TIMEOUT_MS";
const POLL_SLEEP: Duration = Duration::from_millis(25);
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;
const MAX_PENDING_NETWORK_ENTRIES: usize = 2048;
const MAX_CAPTURED_POST_DATA_BYTES: usize = 4096;
const MAX_POST_DATA_PARSE_BYTES: usize = 1024 * 1024;

fn resolve_launch_timeout() -> Duration {
    std::env::var(LAUNCH_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(LAUNCH_TIMEOUT)
}

/// Options controlling a live browser recording session.
#[derive(Debug, Clone)]
pub struct BrowserRecordOptions {
    pub url: String,
    pub contexts: Vec<ContextRecordSpec>,
    pub case_name: Option<String>,
    pub out_path: Option<PathBuf>,
    pub connect: Option<String>,
    pub profile: Option<String>,
    pub capture_network: Option<PathBuf>,
    pub headless: bool,
    pub width: u32,
    pub height: u32,
    pub max_events: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub keep_open: bool,
    pub quiet: bool,
    /// Explicitly show or hide the in-browser Closed Shadow DOM recording HUD.
    /// `None` enables the HUD automatically in headed mode and hides it in headless mode.
    pub show_hud: Option<bool>,
}

impl Default for BrowserRecordOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            contexts: Vec::new(),
            case_name: None,
            out_path: None,
            connect: None,
            profile: None,
            capture_network: None,
            headless: false,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            max_events: None,
            timeout_ms: None,
            keep_open: false,
            quiet: false,
            show_hud: None,
        }
    }
}

/// Real-time recording update streamed to external consumers (such as `da studio`).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum LiveRecordUpdate {
    State {
        status: String,
        paused: bool,
        step_count: usize,
        captured_requests: usize,
    },
    Step {
        index: usize,
        context: String,
        summary: String,
        step_count: usize,
        captured_requests: usize,
    },
}

/// Raw chronological browser interaction forwarded to [`super::mixed::MixedTimelineAssembler`].
#[derive(Debug, Clone)]
pub struct BrowserRawEvent {
    pub context: String,
    pub event: RecordedEvent,
    pub summary: String,
    pub captured_requests: usize,
}

/// External lifecycle controls and streaming observer for [`record_browser_controlled`].
pub struct BrowserRecordControl {
    pub stop_flag: Arc<AtomicBool>,
    pub paused_flag: Arc<AtomicBool>,
    pub on_update: Option<Arc<dyn Fn(LiveRecordUpdate) + Send + Sync>>,
    /// Optional raw event stream invoked for every pushed `RecordedEvent` (used by `MixedRecorder`).
    pub on_raw_event: Option<Arc<dyn Fn(BrowserRawEvent) + Send + Sync>>,
    /// Optional hook invoked immediately after all browser contexts open, reporting every
    /// discovered OS process ID belonging to the managed browser contexts for desktop exclusion.
    pub on_browser_pids: Option<Arc<dyn Fn(Vec<u32>) + Send + Sync>>,
    /// Disable reading terminal stdin (Studio controls lifecycle via `stop_flag` and HUD).
    pub disable_stdin_stop: bool,
    /// When `true`, skips writing `options.out_path` so a parent coordinator (`MixedRecorder`)
    /// owns unified synthesis and file emission.
    pub skip_synthesis_write: bool,
}

impl Default for BrowserRecordControl {
    fn default() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            paused_flag: Arc::new(AtomicBool::new(false)),
            on_update: None,
            on_raw_event: None,
            on_browser_pids: None,
            disable_stdin_stop: false,
            skip_synthesis_write: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudControlAction {
    Pause,
    Resume,
    Stop,
}

enum ParsedJsMessage {
    Interaction(Box<RecordedEvent>, Option<f64>),
    Control(HudControlAction),
}

#[derive(Debug, Deserialize)]
struct JsRecordedMessage {
    kind: String,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    locator: RecordedLocator,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    value_hash: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    input_type: Option<String>,
    #[serde(default)]
    sensitive: bool,
    #[serde(default)]
    secret_hint: Option<String>,
    #[serde(default)]
    var_name: Option<String>,
    #[serde(default)]
    field: Option<String>,
    #[serde(default)]
    attribute: Option<String>,
    #[serde(default)]
    hint: Option<String>,
    #[serde(default)]
    ts: Option<f64>,
}

/// Capture script injected via `Page.addScriptToEvaluateOnNewDocument` and
/// `Runtime.evaluate`. Uses `window.__da_record` (installed by `Runtime.addBinding`)
/// to report normalized interactive clicks, input fills, selects, action keys,
/// explicit `Alt+Shift+E`/`Alt+Shift+U` extractions, and `copy` events.
const RECORDER_JS: &str = r#"(function () {
  if (window.__daRecorderInstalled) return;
  window.__daRecorderInstalled = true;

  var roles = {
    button: 1, link: 1, textbox: 1, searchbox: 1, checkbox: 1, radio: 1,
    switch: 1, combobox: 1, listbox: 1, option: 1, menuitem: 1, tab: 1
  };
  var norm = function (s) {
    return String(s === null || s === undefined ? '' : s).replace(/\s+/g, ' ').trim();
  };
  var fnv1a = function (s, seed) {
    var h = seed >>> 0;
    for (var i = 0; i < s.length; i++) {
      h ^= s.charCodeAt(i);
      h = Math.imul(h, 16777619) >>> 0;
    }
    return ('00000000' + h.toString(16)).slice(-8);
  };
  var fingerprintValue = function (raw) {
    var t = String(raw === null || raw === undefined ? '' : raw).trim();
    if (t.length < 6) return null;
    return 'v1:' + t.length + ':' + fnv1a(t, 0x811c9dc5) + fnv1a(t, 0x050c5d1f);
  };
  var isInteractive = function (el) {
    if (!el || el.nodeType !== 1) return false;
    var tag = el.tagName ? el.tagName.toLowerCase() : '';
    if (tag === 'button' || tag === 'select' || tag === 'textarea' || tag === 'summary') return true;
    if (tag === 'a' && el.hasAttribute('href')) return true;
    if (tag === 'input' && String(el.type || 'text').toLowerCase() !== 'hidden') return true;
    if (el.isContentEditable) return true;
    var r = (el.getAttribute('role') || '').trim().toLowerCase();
    return Boolean(r && roles[r]);
  };
  var nearestInteractive = function (start) {
    var cur = start;
    if (cur && cur.nodeType !== 1) cur = cur.parentElement || cur.parentNode;
    while (cur && cur.nodeType === 1) {
      if (isInteractive(cur)) return cur;
      cur = cur.parentElement;
    }
    return (start && start.nodeType === 1) ? start : null;
  };
  var nearestElement = function (node) {
    var cur = node;
    while (cur && cur.nodeType !== 1) {
      cur = cur.parentElement || cur.parentNode;
    }
    return (cur && cur.nodeType === 1) ? cur : null;
  };
  var labelFor = function (el) {
    if (el.labels && el.labels.length > 0) {
      var parts = [];
      for (var i = 0; i < el.labels.length; i++) {
        var t = norm(el.labels[i].innerText || el.labels[i].textContent);
        if (t) parts.push(t);
      }
      if (parts.length > 0) return parts.join(' ');
    }
    var wrap = el.closest ? el.closest('label') : null;
    if (wrap) return norm(wrap.innerText || wrap.textContent);
    return '';
  };
  var inferredRole = function (el, tag) {
    var explicit = (el.getAttribute('role') || '').trim().toLowerCase();
    if (explicit) return explicit;
    if (tag === 'button') return 'button';
    if (tag === 'a' && el.hasAttribute('href')) return 'link';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return 'combobox';
    if (tag === 'input') {
      var ty = String(el.type || 'text').toLowerCase();
      if (ty === 'checkbox') return 'checkbox';
      if (ty === 'radio') return 'radio';
      if (ty === 'search') return 'searchbox';
      if (ty === 'submit' || ty === 'button' || ty === 'reset') return 'button';
      return 'textbox';
    }
    return '';
  };
  var cssEsc = function (s) {
    if (window.CSS && typeof window.CSS.escape === 'function') return window.CSS.escape(s);
    return String(s).replace(/([^a-zA-Z0-9_-])/g, '\\$1');
  };
  var buildCss = function (el) {
    var tag = el.tagName ? el.tagName.toLowerCase() : 'div';
    if (el.id) {
      var byId = '#' + cssEsc(el.id);
      try { if (document.querySelectorAll(byId).length === 1) return byId; } catch (e) {}
    }
    var altAttrs = ['data-test-id', 'data-test'];
    for (var ai = 0; ai < altAttrs.length; ai++) {
      var aName = altAttrs[ai];
      var aVal = el.getAttribute(aName);
      if (aVal) {
        var byAttr = '[' + aName + '="' + String(aVal).replace(/\\/g, '\\\\').replace(/"/g, '\\"') + '"]';
        try { if (document.querySelectorAll(byAttr).length === 1) return byAttr; } catch (e) {}
      }
    }
    var nameAttr = el.getAttribute('name');
    if (nameAttr) {
      var byName = tag + '[name="' + String(nameAttr).replace(/\\/g, '\\\\').replace(/"/g, '\\"') + '"]';
      try { if (document.querySelectorAll(byName).length === 1) return byName; } catch (e) {}
    }
    var segs = [];
    var cur = el;
    while (cur && cur.nodeType === 1 && segs.length < 6) {
      var cTag = cur.tagName.toLowerCase();
      if (cTag === 'html' || cTag === 'body') break;
      if (cur.id && cur !== el) {
        segs.unshift('#' + cssEsc(cur.id));
        break;
      }
      var parent = cur.parentElement;
      var seg = cTag;
      if (parent) {
        var same = 0, idx = 0;
        for (var i = 0; i < parent.children.length; i++) {
          if (parent.children[i].tagName === cur.tagName) {
            same++;
            if (parent.children[i] === cur) idx = same;
          }
        }
        if (same > 1) seg = cTag + ':nth-of-type(' + idx + ')';
      }
      segs.unshift(seg);
      cur = parent;
    }
    return segs.join(' > ') || tag;
  };
  var sensitiveTokens = { pin: 1, otp: 1, cvv: 1, cvc: 1, pwd: 1 };
  var hasSensitiveToken = function (raw) {
    var spaced = String(raw || '').replace(/([a-z0-9])([A-Z])/g, '$1 $2').toLowerCase();
    var parts = spaced.split(/[^a-z0-9]+/);
    for (var i = 0; i < parts.length; i++) {
      if (parts[i] && sensitiveTokens[parts[i]]) return true;
    }
    return false;
  };
  var isPasswordOrHidden = function (el) {
    if (!el || !el.tagName) return false;
    if (el.tagName.toLowerCase() !== 'input') return false;
    var ty = String(el.type || '').toLowerCase();
    var attrTy = String(el.getAttribute('type') || '').toLowerCase();
    return ty === 'password' || ty === 'hidden' || attrTy === 'password' || attrTy === 'hidden';
  };
  var isSensitiveElement = function (el) {
    if (!el || el.nodeType !== 1) return false;
    if (isPasswordOrHidden(el)) return true;
    var ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
    if (ac.indexOf('password') >= 0 || ac.indexOf('one-time-code') >= 0 || ac.indexOf('cc-') >= 0) return true;
    var hint = String(el.getAttribute('name') || '') + ' ' +
      String(el.id || '') + ' ' +
      String(el.getAttribute('data-testid') || '') + ' ' +
      String(el.getAttribute('aria-label') || '') + ' ' +
      labelFor(el);
    if (/password|passwd|passcode|secret|token/i.test(hint)) return true;
    return hasSensitiveToken(hint);
  };
  var extractLocator = function (el, structuralOnly) {
    var tag = el.tagName ? el.tagName.toLowerCase() : 'div';
    var ty = tag === 'input' ? String(el.type || 'text').toLowerCase() : '';
    var testid = norm(el.getAttribute('data-testid') || '');
    var role = inferredRole(el, tag);
    var ariaName = norm(el.getAttribute('aria-label') || '');
    var lbl = labelFor(el);
    var isButtonInput = tag === 'input' && (ty === 'submit' || ty === 'button' || ty === 'reset');
    var isForm = (tag === 'input' && !isButtonInput) || tag === 'textarea' || tag === 'select';
    var omitText = Boolean(structuralOnly) || isSensitiveElement(el);
    var txt = (omitText || tag === 'input' || tag === 'textarea' || tag === 'select') ? '' : norm(el.innerText || el.textContent || '');
    if (txt.length > 80) txt = '';
    var accName = ariaName || lbl || (omitText ? '' : (isButtonInput ? norm(el.getAttribute('value') || '') : (isForm ? '' : txt)));
    var css = buildCss(el);
    return {
      testid: testid || null,
      role: role || null,
      name: accName || null,
      text: txt || null,
      css: css || null,
      nth: null
    };
  };
  var readableValueOf = function (el) {
    if (!el || el.nodeType !== 1) return '';
    if (isPasswordOrHidden(el)) return '';
    var tag = el.tagName ? el.tagName.toLowerCase() : '';
    if (tag === 'input' || tag === 'textarea') {
      return String(el.value === undefined || el.value === null ? '' : el.value).trim();
    }
    return norm(el.innerText || el.textContent || '');
  };
  var hintForElement = function (el) {
    if (!el || el.nodeType !== 1) return null;
    var h = norm(
      el.getAttribute('data-testid') ||
      el.id ||
      el.getAttribute('name') ||
      el.getAttribute('aria-label') ||
      labelFor(el) ||
      ''
    );
    return h || null;
  };
  var nowTs = function () {
    if (window.performance && typeof window.performance.now === 'function' && typeof window.performance.timeOrigin === 'number') {
      return window.performance.timeOrigin + window.performance.now();
    }
    return Date.now();
  };
  var emit = function (payload) {
    try {
      if (typeof window.__da_record === 'function') {
        payload.ts = nowTs();
        window.__da_record(JSON.stringify(payload));
      }
    } catch (e) {}
  };

  var hudCfg = window.__da_record_hud_cfg || { enabled: false, label: '', incognito: false, paused: false };
  window.__da_record_paused = Boolean(hudCfg.paused);

  var hudHost = null;
  var hudStatusDot = null;
  var hudStatusText = null;
  var hudPauseBtn = null;
  var hudExtractBtn = null;

  var isHudEvent = function (ev) {
    if (!hudHost || !ev) return false;
    if (ev.target === hudHost) return true;
    if (typeof ev.composedPath === 'function') {
      var path = ev.composedPath();
      if (path && path.indexOf(hudHost) !== -1) return true;
    }
    return false;
  };

  var emitControl = function (action) {
    try {
      if (typeof window.__da_record === 'function') {
        window.__da_record(JSON.stringify({ kind: 'control', action: action, ts: Date.now() }));
      }
    } catch (e) {}
  };

  var refreshHudUi = function () {
    var paused = Boolean(window.__da_record_paused);
    if (hudStatusDot) {
      hudStatusDot.style.background = paused ? '#f59e0b' : '#ef4444';
    }
    if (hudStatusText) {
      var ctxLabel = hudCfg.label ? (' · ' + hudCfg.label + (hudCfg.incognito ? ' (隐私)' : '')) : '';
      hudStatusText.textContent = (paused ? '已暂停' : '录制中') + ctxLabel;
    }
    if (hudPauseBtn) {
      hudPauseBtn.textContent = paused ? '继续' : '暂停';
    }
    if (hudExtractBtn) {
      hudExtractBtn.style.background = pickerActive ? '#2563eb' : 'rgba(255,255,255,0.12)';
    }
  };

  window.__da_record_set_paused = function (paused) {
    window.__da_record_paused = Boolean(paused);
    refreshHudUi();
  };

  var pickerActive = false;
  var pickerBadge = null;
  var pickerBox = null;
  var clearPickerOverlay = function () {
    pickerActive = false;
    if (pickerBadge && pickerBadge.parentNode) pickerBadge.parentNode.removeChild(pickerBadge);
    if (pickerBox && pickerBox.parentNode) pickerBox.parentNode.removeChild(pickerBox);
    pickerBadge = null;
    pickerBox = null;
    refreshHudUi();
  };
  var showPickerOverlay = function () {
    pickerActive = true;
    var root = document.body || document.documentElement;
    if (!root) return;
    if (!pickerBadge) {
      pickerBadge = document.createElement('div');
      pickerBadge.id = '__da_record_picker_badge';
      pickerBadge.textContent = 'DA Extract: click element to save (Esc / Alt+Shift+E to cancel)';
      pickerBadge.style.cssText = 'position:fixed;bottom:14px;right:14px;z-index:2147483647;background:#1d4ed8;color:#fff;font:12px/1.4 sans-serif;padding:6px 10px;border-radius:6px;pointer-events:none;box-shadow:0 2px 8px rgba(0,0,0,0.25);';
      root.appendChild(pickerBadge);
    }
    if (!pickerBox) {
      pickerBox = document.createElement('div');
      pickerBox.id = '__da_record_picker_hl';
      pickerBox.style.cssText = 'position:fixed;left:0;top:0;width:0;height:0;z-index:2147483646;border:2px solid #2563eb;background:rgba(37,99,235,0.12);pointer-events:none;display:none;box-sizing:border-box;';
      root.appendChild(pickerBox);
    }
    refreshHudUi();
  };

  var triggerCaptureUrl = function () {
    if (pickerActive) clearPickerOverlay();
    var href = String(window.location && window.location.href ? window.location.href : '');
    emit({
      kind: 'read',
      var_name: 'page_url',
      field: 'url',
      value: href || null,
      value_hash: fingerprintValue(href),
      sensitive: false
    });
  };

  var mountHud = function () {
    if (!hudCfg || !hudCfg.enabled) return;
    if (hudHost && hudHost.parentNode) return;
    var container = document.documentElement || document.body;
    if (!container) return;
    hudHost = document.createElement('div');
    hudHost.id = '__da_record_hud_host';
    hudHost.setAttribute('data-da-hud', '1');
    hudHost.style.cssText = 'position:fixed;top:12px;right:12px;z-index:2147483647;pointer-events:auto;';
    var shadow = hudHost.attachShadow({ mode: 'closed' });
    var style = document.createElement('style');
    style.textContent = [
      ':host{all:initial;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;}',
      '.bar{display:flex;align-items:center;gap:6px;padding:6px 10px;border-radius:999px;background:rgba(15,23,42,0.92);color:#f8fafc;box-shadow:0 6px 20px rgba(0,0,0,0.32);border:1px solid rgba(255,255,255,0.14);font-size:12px;line-height:1;user-select:none;backdrop-filter:blur(6px);white-space:nowrap;}',
      '.drag{display:flex;align-items:center;gap:6px;cursor:grab;padding-right:4px;}',
      '.drag:active{cursor:grabbing;}',
      '.dot{width:8px;height:8px;border-radius:50%;background:#ef4444;display:inline-block;flex:0 0 auto;}',
      '.lbl{font-weight:600;max-width:160px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}',
      'button{appearance:none;border:none;border-radius:999px;padding:5px 9px;font-size:11px;font-weight:600;cursor:pointer;color:#f8fafc;background:rgba(255,255,255,0.12);transition:background 0.12s;white-space:nowrap;}',
      'button:hover{background:rgba(255,255,255,0.24);}',
      'button.stop{background:#dc2626;}',
      'button.stop:hover{background:#b91c1c;}'
    ].join('');
    var bar = document.createElement('div');
    bar.className = 'bar';
    var drag = document.createElement('div');
    drag.className = 'drag';
    drag.title = '拖动悬浮条';
    hudStatusDot = document.createElement('span');
    hudStatusDot.className = 'dot';
    hudStatusText = document.createElement('span');
    hudStatusText.className = 'lbl';
    drag.appendChild(hudStatusDot);
    drag.appendChild(hudStatusText);

    hudExtractBtn = document.createElement('button');
    hudExtractBtn.type = 'button';
    hudExtractBtn.textContent = '取文本';
    hudExtractBtn.title = '点击后选择页面元素保存为变量 (Alt+Shift+E)';
    hudExtractBtn.addEventListener('click', function (ev) {
      ev.preventDefault();
      ev.stopPropagation();
      if (pickerActive) clearPickerOverlay(); else showPickerOverlay();
    });

    var urlBtn = document.createElement('button');
    urlBtn.type = 'button';
    urlBtn.textContent = '取网址';
    urlBtn.title = '保存当前页面 URL 为变量 (Alt+Shift+U)';
    urlBtn.addEventListener('click', function (ev) {
      ev.preventDefault();
      ev.stopPropagation();
      if (!window.__da_record_paused) triggerCaptureUrl();
    });

    hudPauseBtn = document.createElement('button');
    hudPauseBtn.type = 'button';
    hudPauseBtn.title = '暂停或继续录制';
    hudPauseBtn.addEventListener('click', function (ev) {
      ev.preventDefault();
      ev.stopPropagation();
      var next = !window.__da_record_paused;
      window.__da_record_paused = next;
      refreshHudUi();
      emitControl(next ? 'pause' : 'resume');
    });

    var stopBtn = document.createElement('button');
    stopBtn.type = 'button';
    stopBtn.className = 'stop';
    stopBtn.textContent = '结束';
    stopBtn.title = '停止录制并生成流程';
    stopBtn.addEventListener('click', function (ev) {
      ev.preventDefault();
      ev.stopPropagation();
      emitControl('stop');
    });

    var dragging = false;
    var offsetX = 0;
    var offsetY = 0;
    drag.addEventListener('mousedown', function (ev) {
      dragging = true;
      var rect = hudHost.getBoundingClientRect();
      offsetX = ev.clientX - rect.left;
      offsetY = ev.clientY - rect.top;
      ev.preventDefault();
      ev.stopPropagation();
    });
    window.addEventListener('mousemove', function (ev) {
      if (!dragging || !hudHost) return;
      hudHost.style.right = 'auto';
      hudHost.style.left = Math.max(4, ev.clientX - offsetX) + 'px';
      hudHost.style.top = Math.max(4, ev.clientY - offsetY) + 'px';
    }, true);
    window.addEventListener('mouseup', function () {
      dragging = false;
    }, true);

    bar.appendChild(drag);
    bar.appendChild(hudExtractBtn);
    bar.appendChild(urlBtn);
    bar.appendChild(hudPauseBtn);
    bar.appendChild(stopBtn);
    shadow.appendChild(style);
    shadow.appendChild(bar);
    container.appendChild(hudHost);
    refreshHudUi();
  };

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', mountHud, { once: true });
  } else {
    mountHud();
  }

  document.addEventListener('mousemove', function (ev) {
    if (isHudEvent(ev)) return;
    if (!pickerActive || !pickerBox) return;
    var el = nearestElement(ev.target);
    if (!el || el === pickerBadge || el === pickerBox || el === hudHost) return;
    var rect = el.getBoundingClientRect();
    pickerBox.style.display = 'block';
    pickerBox.style.left = rect.left + 'px';
    pickerBox.style.top = rect.top + 'px';
    pickerBox.style.width = rect.width + 'px';
    pickerBox.style.height = rect.height + 'px';
  }, true);

  document.addEventListener('click', function (ev) {
    if (isHudEvent(ev)) return;
    if (!ev.isTrusted) return;
    if (pickerActive) {
      ev.preventDefault();
      ev.stopPropagation();
      if (typeof ev.stopImmediatePropagation === 'function') ev.stopImmediatePropagation();
      var target = nearestElement(ev.target);
      clearPickerOverlay();
      if (!target || target === hudHost) return;
      var sens = isSensitiveElement(target);
      var rawVal = readableValueOf(target);
      emit({
        kind: 'read',
        locator: extractLocator(target, true),
        var_name: hintForElement(target),
        field: 'text',
        value: sens ? null : (rawVal || null),
        value_hash: fingerprintValue(rawVal),
        sensitive: sens
      });
      return;
    }
    if (window.__da_record_paused) return;
    var el = nearestInteractive(ev.target);
    if (!el || el === hudHost) return;
    var tag = el.tagName ? el.tagName.toLowerCase() : '';
    var ty = tag === 'input' ? String(el.type || 'text').toLowerCase() : null;
    emit({
      kind: 'click',
      locator: extractLocator(el),
      tag: tag,
      input_type: ty
    });
  }, true);

  document.addEventListener('input', function (ev) {
    if (isHudEvent(ev) || window.__da_record_paused) return;
    if (!ev.isTrusted) return;
    var el = ev.target;
    if (!el || el.nodeType !== 1) return;
    var tag = el.tagName ? el.tagName.toLowerCase() : '';
    if (tag === 'input') {
      var ty = String(el.type || 'text').toLowerCase();
      if (ty === 'checkbox' || ty === 'radio' || ty === 'button' || ty === 'submit' || ty === 'file') return;
    } else if (tag !== 'textarea' && !el.isContentEditable) {
      return;
    }
    var sens = isSensitiveElement(el);
    var hint = norm(el.getAttribute('name') || el.id || el.getAttribute('aria-label') || labelFor(el) || '');
    var rawVal = el.isContentEditable ? String(el.innerText || '') : String(el.value || '');
    emit({
      kind: 'fill',
      locator: extractLocator(el),
      value: sens ? '' : rawVal,
      value_hash: fingerprintValue(rawVal),
      sensitive: sens,
      secret_hint: hint || null
    });
  }, true);

  document.addEventListener('change', function (ev) {
    if (isHudEvent(ev) || window.__da_record_paused) return;
    if (!ev.isTrusted) return;
    var el = ev.target;
    if (!el || el.nodeType !== 1) return;
    var tag = el.tagName ? el.tagName.toLowerCase() : '';
    if (tag === 'select') {
      var opt = el.options && el.selectedIndex >= 0 ? el.options[el.selectedIndex] : null;
      emit({
        kind: 'select',
        locator: extractLocator(el),
        value: String(el.value || ''),
        label: opt ? norm(opt.textContent || '') : null
      });
    }
  }, true);

  document.addEventListener('copy', function (ev) {
    if (isHudEvent(ev) || window.__da_record_paused) return;
    if (!ev.isTrusted) return;
    var sourceEl = null;
    var copied = '';
    var active = document.activeElement;
    if (active && active.nodeType === 1) {
      var activeTag = active.tagName ? active.tagName.toLowerCase() : '';
      if ((activeTag === 'input' || activeTag === 'textarea') && !isPasswordOrHidden(active)) {
        var start = typeof active.selectionStart === 'number' ? active.selectionStart : 0;
        var end = typeof active.selectionEnd === 'number' ? active.selectionEnd : 0;
        if (end > start) {
          sourceEl = active;
          copied = String(active.value || '').slice(start, end).trim();
        }
      }
    }
    if (!copied && window.getSelection) {
      var sel = window.getSelection();
      if (sel && !sel.isCollapsed) {
        copied = norm(sel.toString());
        sourceEl = nearestElement(sel.anchorNode) || nearestElement(ev.target);
      }
    }
    if (!copied) {
      var fallback = nearestElement(ev.target);
      if (fallback && !isPasswordOrHidden(fallback)) {
        sourceEl = fallback;
        copied = readableValueOf(fallback);
      }
    }
    if (!sourceEl || isPasswordOrHidden(sourceEl) || copied.length < 6) return;
    var sens = isSensitiveElement(sourceEl);
    emit({
      kind: 'copy',
      locator: extractLocator(sourceEl, true),
      value: sens ? null : copied,
      value_hash: fingerprintValue(copied),
      hint: hintForElement(sourceEl),
      sensitive: sens
    });
  }, true);

  document.addEventListener('keydown', function (ev) {
    if (isHudEvent(ev)) return;
    if (!ev.isTrusted) return;
    var keyLower = String(ev.key || '').toLowerCase();
    if (ev.altKey && ev.shiftKey && (ev.code === 'KeyE' || keyLower === 'e')) {
      ev.preventDefault();
      ev.stopPropagation();
      if (pickerActive) {
        clearPickerOverlay();
      } else {
        showPickerOverlay();
      }
      return;
    }
    if (ev.altKey && ev.shiftKey && (ev.code === 'KeyU' || keyLower === 'u')) {
      ev.preventDefault();
      ev.stopPropagation();
      if (!window.__da_record_paused) triggerCaptureUrl();
      return;
    }
    if (pickerActive && ev.key === 'Escape') {
      ev.preventDefault();
      ev.stopPropagation();
      clearPickerOverlay();
      return;
    }
    if (window.__da_record_paused) return;
    if (ev.key === 'Enter' || ev.key === 'Escape') {
      var tag = ev.target && ev.target.tagName ? ev.target.tagName.toLowerCase() : '';
      if (ev.key === 'Enter' && (tag === 'button' || tag === 'a')) return;
      emit({ kind: 'press', key: ev.key });
    }
  }, true);
})();"#;

fn build_recorder_script(ctx_name: &str, incognito: bool, show_hud: bool, paused: bool) -> String {
    let cfg = json!({
        "enabled": show_hud,
        "label": ctx_name,
        "incognito": incognito,
        "paused": paused,
    });
    format!("window.__da_record_hud_cfg = {cfg};\n{RECORDER_JS}")
}

/// One sanitized network request/response entry written to `--capture-network`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedNetworkEntry {
    pub timestamp_ms: u64,
    pub context: String,
    pub target_id: String,
    pub method: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub request_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_data: Option<String>,
}

struct NetworkCaptureWriter {
    path: PathBuf,
    writer: BufWriter<File>,
    secrets: Secrets,
    count: usize,
}

impl NetworkCaptureWriter {
    fn create(path: PathBuf, secrets: Secrets) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "could not create directory for `--capture-network` `{}`: {err}",
                    parent.display()
                )
            })?;
        }
        let file = File::create(&path).map_err(|err| {
            format!(
                "could not open `--capture-network` output `{}`: {err}",
                path.display()
            )
        })?;
        Ok(Self {
            path,
            writer: BufWriter::new(file),
            secrets,
            count: 0,
        })
    }

    fn write_entry(&mut self, mut entry: CapturedNetworkEntry) -> Result<(), String> {
        sanitize_network_entry(&mut entry, &self.secrets);
        let value = serde_json::to_value(&entry)
            .map_err(|err| format!("could not serialize network capture entry: {err}"))?;
        let redacted = self.secrets.redact_json(&value);
        let line = serde_json::to_string(&redacted)
            .map_err(|err| format!("could not format network capture JSONL: {err}"))?;
        writeln!(self.writer, "{line}").map_err(|err| {
            format!(
                "could not write to `--capture-network` `{}`: {err}",
                self.path.display()
            )
        })?;
        self.count += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<(PathBuf, usize), String> {
        self.writer.flush().map_err(|err| {
            format!(
                "could not flush `--capture-network` `{}`: {err}",
                self.path.display()
            )
        })?;
        Ok((self.path, self.count))
    }
}

fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "cookie" | "set-cookie" | "authorization" | "proxy-authorization"
    ) || lower.contains("cookie")
        || lower.contains("auth")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("session")
}

fn is_sensitive_param_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if [
        "password",
        "passwd",
        "passcode",
        "secret",
        "token",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "authorization",
        "cookie",
        "session_id",
        "sessionid",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    identifier_tokens(key)
        .iter()
        .any(|tok| matches!(tok.as_str(), "pwd" | "pin" | "otp" | "cvv" | "cvc" | "auth"))
}

fn sanitize_headers(raw: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut clean = BTreeMap::new();
    for (k, v) in raw {
        if !is_sensitive_header_name(k) {
            clean.insert(k.clone(), v.clone());
        }
    }
    clean
}

fn parse_cdp_headers(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(obj) = value.and_then(Value::as_object) {
        for (k, v) in obj {
            if is_sensitive_header_name(k) {
                continue;
            }
            let rendered = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            headers.insert(k.clone(), rendered);
        }
    }
    headers
}

fn redact_query_pairs(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            if let Some((k, _v)) = pair.split_once('=')
                && is_sensitive_param_key(k)
            {
                return format!("{k}={SECRET_MARKER}");
            }
            pair.to_string()
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn redact_url_userinfo(url: &str) -> String {
    let Some(scheme_idx) = url.find("://") else {
        return url.to_string();
    };
    let after_scheme = &url[scheme_idx + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let Some(at_idx) = authority.rfind('@') else {
        return url.to_string();
    };
    let prefix = &url[..scheme_idx + 3];
    let host_and_rest = &after_scheme[at_idx + 1..];
    format!("{prefix}{SECRET_MARKER}@{host_and_rest}")
}

fn redact_url_fragment(fragment: &str) -> String {
    if let Some((prefix, query)) = fragment.split_once('?') {
        let clean_prefix = if prefix.contains('=') {
            redact_query_pairs(prefix)
        } else {
            prefix.to_string()
        };
        format!("{clean_prefix}?{}", redact_query_pairs(query))
    } else if fragment.contains('=') {
        redact_query_pairs(fragment)
    } else {
        fragment.to_string()
    }
}

fn redact_sensitive_url(url: &str) -> String {
    let without_userinfo = redact_url_userinfo(url);
    let (before_hash, fragment) = match without_userinfo.split_once('#') {
        Some((b, f)) => (b, Some(redact_url_fragment(f))),
        None => (without_userinfo.as_str(), None),
    };
    let base = match before_hash.split_once('?') {
        Some((path, query)) => format!("{path}?{}", redact_query_pairs(query)),
        None => before_hash.to_string(),
    };
    match fragment {
        Some(f) => format!("{base}#{f}"),
        None => base,
    }
}

fn redact_json_sensitive_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_param_key(k) {
                    *v = Value::String(SECRET_MARKER.to_string());
                } else {
                    redact_json_sensitive_keys(v);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_json_sensitive_keys(item);
            }
        }
        _ => {}
    }
}

fn truncate_utf8(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    &raw[..end]
}

fn bound_redacted_body(redacted: String) -> String {
    if redacted.len() <= MAX_CAPTURED_POST_DATA_BYTES {
        return redacted;
    }
    format!(
        "{}...[truncated]",
        truncate_utf8(&redacted, MAX_CAPTURED_POST_DATA_BYTES)
    )
}

fn redact_key_value_lines(raw: &str) -> String {
    raw.split('\n')
        .map(|line| {
            let (clean_line, has_cr) = match line.strip_suffix('\r') {
                Some(stripped) => (stripped, true),
                None => (line, false),
            };
            let redacted = if let Some((k, _v)) = clean_line.split_once('=') {
                if is_sensitive_param_key(k) {
                    format!("{k}={SECRET_MARKER}")
                } else {
                    redact_query_pairs(clean_line)
                }
            } else {
                clean_line.to_string()
            };
            if has_cr {
                format!("{redacted}\r")
            } else {
                redacted
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_sensitive_post_data(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if raw.contains("Content-Disposition:") {
        return "[multipart/form-data omitted]".to_string();
    }
    let trimmed = raw.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if trimmed.len() > MAX_POST_DATA_PARSE_BYTES {
            return "[json body omitted: exceeds parse limit]".to_string();
        }
        return match serde_json::from_str::<Value>(trimmed) {
            Ok(mut parsed) => {
                redact_json_sensitive_keys(&mut parsed);
                match serde_json::to_string(&parsed) {
                    Ok(serialized) => bound_redacted_body(serialized),
                    Err(_) => "[json body omitted]".to_string(),
                }
            }
            Err(_) => "[unparseable json body omitted]".to_string(),
        };
    }
    if raw.contains('=') {
        if raw.len() > MAX_POST_DATA_PARSE_BYTES {
            return "[body omitted: exceeds parse limit]".to_string();
        }
        let redacted = if raw.contains('\n') {
            redact_key_value_lines(raw)
        } else {
            redact_query_pairs(raw)
        };
        return bound_redacted_body(redacted);
    }
    if raw.len() > MAX_CAPTURED_POST_DATA_BYTES {
        return "[body omitted: exceeds size limit]".to_string();
    }
    raw.to_string()
}

/// Strips credential headers (`Cookie`, `Set-Cookie`, `Authorization`,
/// `Proxy-Authorization`, token/secret/auth headers), redacts sensitive URL
/// userinfo/query/fragments and body fields, and applies [`Secrets`] redaction
/// across the entry.
pub(crate) fn sanitize_network_entry(entry: &mut CapturedNetworkEntry, secrets: &Secrets) {
    entry.request_headers = sanitize_headers(&entry.request_headers);
    entry.response_headers = sanitize_headers(&entry.response_headers);
    entry.url = secrets.redact(&redact_sensitive_url(&entry.url));
    if let Some(body) = entry.post_data.as_deref() {
        entry.post_data = Some(secrets.redact(&redact_sensitive_post_data(body)));
    }
    for v in entry.request_headers.values_mut() {
        *v = secrets.redact(v);
    }
    for v in entry.response_headers.values_mut() {
        *v = secrets.redact(v);
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn now_epoch_ms_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

struct RecordedTab {
    target_id: String,
    session_id: String,
    new_doc_script_id: Option<String>,
    url: String,
    title: String,
    last_nav_url: String,
    awaiting_initial_nav: bool,
    created_at: Instant,
    last_user_action: Option<Instant>,
}

struct RecordedContext {
    name: String,
    spec: ContextRecordSpec,
    launched: Option<Box<Launched>>,
    conn: Connection,
    browser_context_id: Option<String>,
    tabs: Vec<RecordedTab>,
    active_tab_id: String,
    pending_network: BTreeMap<(String, String), CapturedNetworkEntry>,
    closed: bool,
    cleaned_up: bool,
}

impl RecordedContext {
    fn open(
        spec: ContextRecordSpec,
        options: &BrowserRecordOptions,
        enable_network: bool,
        show_hud: bool,
        initially_paused: bool,
    ) -> Result<Self, String> {
        let launch_deadline = Deadline::after(resolve_launch_timeout());
        let mut launched: Option<Box<Launched>> = None;
        let ws_url = if let Some(connect_raw) = spec.connect.as_deref() {
            let target = ConnectTarget::parse(connect_raw)?;
            let endpoint = target.resolve()?;
            endpoint.websocket_url(CONNECT_TIMEOUT)?
        } else {
            let browser = Launched::launch_with_mode_and_profile(
                options.headless,
                options.width,
                options.height,
                launch_deadline,
                false,
                spec.profile.as_deref(),
            )?;
            let url = browser.websocket_url().to_string();
            launched = Some(Box::new(browser));
            url
        };

        let recorder_script =
            build_recorder_script(&spec.name, spec.incognito, show_hud, initially_paused);
        match Self::attach_initial(
            spec,
            &ws_url,
            launched.take(),
            enable_network,
            recorder_script,
        ) {
            Ok(ctx) => Ok(ctx),
            Err((err, leftover_browser)) => {
                if let Some(browser) = leftover_browser {
                    let _ = browser.shutdown();
                }
                Err(err)
            }
        }
    }

    fn attach_initial(
        spec: ContextRecordSpec,
        ws_url: &str,
        launched: Option<Box<Launched>>,
        enable_network: bool,
        recorder_script: String,
    ) -> Result<Self, (String, Option<Box<Launched>>)> {
        let setup_deadline = Deadline::after(Duration::from_secs(15));
        let mut conn = match Connection::connect(ws_url, setup_deadline) {
            Ok(conn) => conn,
            Err(err) => {
                return Err((
                    format!(
                        "could not connect to Chrome DevTools WebSocket for context `{}`: {err}",
                        spec.name
                    ),
                    launched,
                ));
            }
        };

        let browser_context_id = if spec.incognito {
            match conn.call(
                "Target.createBrowserContext",
                json!({}),
                None,
                setup_deadline,
            ) {
                Ok(created_ctx) => match created_ctx
                    .get("browserContextId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    Some(id) => Some(id.to_string()),
                    None => {
                        return Err((
                            format!(
                                "Target.createBrowserContext returned no browserContextId for context `{}`",
                                spec.name
                            ),
                            launched,
                        ));
                    }
                },
                Err(err) => {
                    return Err((
                        format!(
                            "Target.createBrowserContext failed for context `{}`: {err}",
                            spec.name
                        ),
                        launched,
                    ));
                }
            }
        } else {
            None
        };

        let create_params = match &browser_context_id {
            Some(bc_id) => json!({ "url": "about:blank", "browserContextId": bc_id }),
            None => json!({ "url": "about:blank" }),
        };
        let target_id = match conn.call("Target.createTarget", create_params, None, setup_deadline)
        {
            Ok(created) => match created.get("targetId").and_then(Value::as_str) {
                Some(id) => id.to_string(),
                None => {
                    cleanup_failed_open(&mut conn, None, browser_context_id.as_deref());
                    return Err((
                        format!(
                            "Target.createTarget returned no targetId for context `{}`",
                            spec.name
                        ),
                        launched,
                    ));
                }
            },
            Err(err) => {
                cleanup_failed_open(&mut conn, None, browser_context_id.as_deref());
                return Err((
                    format!(
                        "Target.createTarget failed for context `{}`: {err}",
                        spec.name
                    ),
                    launched,
                ));
            }
        };

        let (session_id, new_doc_script_id) = match attach_recorder_tab(
            &mut conn,
            &target_id,
            enable_network,
            &recorder_script,
            setup_deadline,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                cleanup_failed_open(&mut conn, Some(&target_id), browser_context_id.as_deref());
                return Err((err, launched));
            }
        };

        let _ = conn.call(
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
            None,
            setup_deadline,
        );

        if let Err(err) = conn.call(
            "Page.navigate",
            json!({ "url": spec.url }),
            Some(&session_id),
            setup_deadline,
        ) {
            cleanup_failed_open(&mut conn, Some(&target_id), browser_context_id.as_deref());
            return Err((format!("Page.navigate failed: {err}"), launched));
        }

        let _ = conn.call(
            "Runtime.evaluate",
            json!({ "expression": recorder_script }),
            Some(&session_id),
            setup_deadline,
        );

        let initial_tab = RecordedTab {
            target_id: target_id.clone(),
            session_id,
            new_doc_script_id,
            url: spec.url.clone(),
            title: String::new(),
            last_nav_url: spec.url.clone(),
            awaiting_initial_nav: true,
            created_at: Instant::now(),
            last_user_action: None,
        };

        Ok(Self {
            name: spec.name.clone(),
            spec,
            launched,
            conn,
            browser_context_id,
            tabs: vec![initial_tab],
            active_tab_id: target_id,
            pending_network: BTreeMap::new(),
            closed: false,
            cleaned_up: false,
        })
    }

    fn tab_index_by_session(&self, session_id: &str) -> Option<usize> {
        self.tabs.iter().position(|t| t.session_id == session_id)
    }

    fn owns_target(&self, target_id: &str) -> bool {
        self.tabs.iter().any(|t| t.target_id == target_id)
    }

    fn flush_pending_network(&mut self, writer: &mut NetworkCaptureWriter) {
        let pending = std::mem::take(&mut self.pending_network);
        for (_, entry) in pending {
            let _ = writer.write_entry(entry);
        }
    }

    fn cleanup(&mut self, keep_open: bool) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        if keep_open {
            return;
        }
        if let Some(browser) = self.launched.take() {
            let _ = browser.shutdown();
            return;
        }
        // Connected external browser: close only recorder-owned tabs and
        // dispose any recorder-created incognito BrowserContext; never send
        // `Browser.close`.
        let close_deadline = Deadline::after(Duration::from_secs(2));
        for tab in &self.tabs {
            let _ = self.conn.call(
                "Target.closeTarget",
                json!({ "targetId": tab.target_id }),
                None,
                close_deadline,
            );
        }
        if let Some(bc_id) = self.browser_context_id.take() {
            let _ = self.conn.call(
                "Target.disposeBrowserContext",
                json!({ "browserContextId": bc_id }),
                None,
                close_deadline,
            );
        }
    }
}

fn cleanup_failed_open(
    conn: &mut Connection,
    target_id: Option<&str>,
    browser_context_id: Option<&str>,
) {
    let dl = Deadline::after(Duration::from_secs(2));
    if let Some(tid) = target_id {
        let _ = conn.call("Target.closeTarget", json!({ "targetId": tid }), None, dl);
    }
    if let Some(bc_id) = browser_context_id {
        let _ = conn.call(
            "Target.disposeBrowserContext",
            json!({ "browserContextId": bc_id }),
            None,
            dl,
        );
    }
}

fn attach_recorder_tab(
    conn: &mut Connection,
    target_id: &str,
    enable_network: bool,
    recorder_script: &str,
    deadline: Deadline,
) -> Result<(String, Option<String>), String> {
    let attached = conn
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
            deadline,
        )
        .map_err(|err| format!("Target.attachToTarget failed: {err}"))?;
    let session_id = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Target.attachToTarget returned no sessionId".to_string())?
        .to_string();

    conn.call("Page.enable", json!({}), Some(&session_id), deadline)
        .map_err(|err| format!("Page.enable failed: {err}"))?;
    conn.call("Runtime.enable", json!({}), Some(&session_id), deadline)
        .map_err(|err| format!("Runtime.enable failed: {err}"))?;
    if enable_network {
        conn.call("Network.enable", json!({}), Some(&session_id), deadline)
            .map_err(|err| format!("Network.enable failed: {err}"))?;
    }
    conn.call(
        "Runtime.addBinding",
        json!({ "name": "__da_record" }),
        Some(&session_id),
        deadline,
    )
    .map_err(|err| format!("Runtime.addBinding failed: {err}"))?;
    let added = conn
        .call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": recorder_script }),
            Some(&session_id),
            deadline,
        )
        .map_err(|err| format!("Page.addScriptToEvaluateOnNewDocument failed: {err}"))?;
    let script_id = added
        .get("identifier")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok((session_id, script_id))
}

/// Coordinates all live browser contexts and owned tabs during a `da record` run.
struct RecordedTargetRegistry {
    contexts: Vec<RecordedContext>,
    multi_context: bool,
    active_context: Option<String>,
    keep_open: bool,
    show_hud: bool,
}

impl RecordedTargetRegistry {
    fn open_all(
        specs: Vec<ContextRecordSpec>,
        multi_context: bool,
        options: &BrowserRecordOptions,
        enable_network: bool,
        show_hud: bool,
        initially_paused: bool,
    ) -> Result<Self, String> {
        let mut registry = Self {
            contexts: Vec::with_capacity(specs.len()),
            multi_context,
            active_context: None,
            keep_open: options.keep_open,
            show_hud,
        };
        for spec in specs {
            match RecordedContext::open(spec, options, enable_network, show_hud, initially_paused) {
                Ok(ctx) => {
                    if multi_context {
                        registry.active_context = Some(ctx.name.clone());
                    }
                    registry.contexts.push(ctx);
                }
                Err(err) => {
                    // Always tear down already-opened contexts in reverse order on startup error.
                    registry.shutdown(false);
                    return Err(err);
                }
            }
        }
        Ok(registry)
    }

    fn broadcast_paused(&mut self, paused: bool) {
        let expr = format!(
            "if (typeof window.__da_record_set_paused === 'function') window.__da_record_set_paused({});",
            if paused { "true" } else { "false" }
        );
        let dl = Deadline::after(Duration::from_secs(2));
        for ctx in &mut self.contexts {
            if ctx.closed {
                continue;
            }
            let updated_script =
                build_recorder_script(&ctx.name, ctx.spec.incognito, self.show_hud, paused);
            for tab in &mut ctx.tabs {
                if let Some(old_id) = tab.new_doc_script_id.take() {
                    let _ = ctx.conn.call(
                        "Page.removeScriptToEvaluateOnNewDocument",
                        json!({ "identifier": old_id }),
                        Some(&tab.session_id),
                        dl,
                    );
                }
                if let Ok(added) = ctx.conn.call(
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({ "source": updated_script }),
                    Some(&tab.session_id),
                    dl,
                ) {
                    tab.new_doc_script_id = added
                        .get("identifier")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                let _ = ctx.conn.call(
                    "Runtime.evaluate",
                    json!({ "expression": expr }),
                    Some(&tab.session_id),
                    dl,
                );
            }
        }
    }

    fn any_owns_target(&self, target_id: &str) -> bool {
        self.contexts.iter().any(|c| c.owns_target(target_id))
    }

    fn all_closed(&self) -> bool {
        self.contexts.iter().all(|c| c.closed || c.tabs.is_empty())
    }

    fn emit_switch_if_needed(
        &mut self,
        ctx_idx: usize,
        tab_idx: usize,
        events: &mut Vec<RecordedEvent>,
    ) {
        let ctx_name = self.contexts[ctx_idx].name.clone();
        if self.multi_context && self.active_context.as_deref() != Some(ctx_name.as_str()) {
            events.push(RecordedEvent::SwitchContext {
                context: ctx_name.clone(),
            });
            self.active_context = Some(ctx_name);
        }
        let ctx = &mut self.contexts[ctx_idx];
        let target_id = ctx.tabs[tab_idx].target_id.clone();
        if ctx.active_tab_id != target_id {
            events.push(select_tab_switch_event(&ctx.tabs, tab_idx));
            ctx.active_tab_id = target_id;
        }
    }

    fn collect_managed_pids(&mut self) -> Vec<u32> {
        let mut pids = std::collections::BTreeSet::new();
        let dl = Deadline::after(Duration::from_millis(1500));
        for ctx in &mut self.contexts {
            if let Some(pid) = ctx.launched.as_ref().and_then(|l| l.pid())
                && pid != 0
            {
                pids.insert(pid);
            }
            if let Ok(info) = ctx
                .conn
                .call("SystemInfo.getProcessInfo", json!({}), None, dl)
                && let Some(entries) = info.get("processInfo").and_then(Value::as_array)
            {
                for entry in entries {
                    if let Some(raw_id) = entry.get("id").and_then(Value::as_u64)
                        && let Ok(pid) = u32::try_from(raw_id)
                        && pid != 0
                    {
                        pids.insert(pid);
                    }
                }
            }
        }
        pids.into_iter().collect()
    }

    fn flush_all_network(&mut self, writer: &mut NetworkCaptureWriter) {
        for ctx in &mut self.contexts {
            ctx.flush_pending_network(writer);
        }
    }

    fn shutdown(&mut self, keep_open: bool) {
        for ctx in self.contexts.iter_mut().rev() {
            ctx.cleanup(keep_open);
        }
    }
}

impl Drop for RecordedTargetRegistry {
    fn drop(&mut self) {
        self.shutdown(self.keep_open);
    }
}

fn select_tab_switch_event(tabs: &[RecordedTab], tab_idx: usize) -> RecordedEvent {
    let tab = &tabs[tab_idx];
    if let Some(url_hint) = unique_tab_url_hint(tabs, tab_idx) {
        return RecordedEvent::SwitchTab {
            url_contains: Some(url_hint),
            title_contains: None,
            index: None,
        };
    }
    let title = tab.title.trim();
    if !title.is_empty()
        && tabs
            .iter()
            .enumerate()
            .all(|(i, other)| i == tab_idx || !other.title.contains(title))
    {
        return RecordedEvent::SwitchTab {
            url_contains: None,
            title_contains: Some(title.to_string()),
            index: None,
        };
    }
    RecordedEvent::SwitchTab {
        url_contains: None,
        title_contains: None,
        index: Some(tab_idx as u64),
    }
}

fn unique_tab_url_hint(tabs: &[RecordedTab], tab_idx: usize) -> Option<String> {
    let url = tabs[tab_idx].url.trim();
    if url.is_empty() || url == "about:blank" {
        return None;
    }
    // Prefer the path without query parameters so dynamic query tokens do not
    // make `browser.switch_tab` brittle across runs.
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let candidate = if let Some(scheme_end) = without_query.find("://") {
        let after_scheme = &without_query[scheme_end + 3..];
        match after_scheme.find('/') {
            Some(slash) if slash + 1 < after_scheme.len() => &after_scheme[slash..],
            _ => without_query,
        }
    } else {
        without_query
    };
    if !candidate.is_empty()
        && candidate != "/"
        && tabs
            .iter()
            .enumerate()
            .all(|(i, other)| i == tab_idx || !other.url.contains(candidate))
    {
        return Some(candidate.to_string());
    }
    if tabs
        .iter()
        .enumerate()
        .all(|(i, other)| i == tab_idx || !other.url.contains(without_query))
    {
        return Some(without_query.to_string());
    }
    None
}

/// Launches or attaches to Chrome/Edge (single-context or multi-context),
/// records real DOM interactions and optional sanitized network traces over CDP,
/// and exports a coalesced, secret-safe, `da lint`-clean YAML case.
pub fn record_browser(options: &BrowserRecordOptions) -> Result<RecordResult, String> {
    record_browser_controlled(options, None)
}

/// Same as [`record_browser`], accepting optional external pause/stop controls
/// and a real-time step/state callback (used by `da studio`).
pub fn record_browser_controlled(
    options: &BrowserRecordOptions,
    control: Option<BrowserRecordControl>,
) -> Result<RecordResult, String> {
    let multi_context = !options.contexts.is_empty();
    let specs = if multi_context {
        if !options.url.trim().is_empty() || options.connect.is_some() || options.profile.is_some()
        {
            return Err(
                "`--context` cannot be combined with top-level `--url`, `--connect`, or `--profile`"
                    .to_string(),
            );
        }
        validate_context_specs(&options.contexts)?;
        options.contexts.clone()
    } else {
        if options.url.trim().is_empty() {
            return Err("`--url` or `--context` is required for browser recording".to_string());
        }
        if options.connect.is_some() && options.profile.is_some() {
            return Err("`--connect` cannot be combined with `--profile`".to_string());
        }
        vec![ContextRecordSpec {
            name: DEFAULT_CONTEXT_NAME.to_string(),
            url: options.url.clone(),
            connect: options.connect.clone(),
            profile: options.profile.clone(),
            incognito: false,
        }]
    };

    // Open `--capture-network` writer fail-closed before launching any browsers.
    let mut net_writer = match options.capture_network.as_ref() {
        Some(path) => Some(NetworkCaptureWriter::create(path.clone(), Secrets::new())?),
        None => None,
    };

    let (
        stop_flag,
        paused_flag,
        on_update,
        on_raw_event,
        on_browser_pids,
        disable_stdin_stop,
        skip_synthesis_write,
    ) = match control {
        Some(ctrl) => (
            ctrl.stop_flag,
            ctrl.paused_flag,
            ctrl.on_update,
            ctrl.on_raw_event,
            ctrl.on_browser_pids,
            ctrl.disable_stdin_stop,
            ctrl.skip_synthesis_write,
        ),
        None => (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            None,
            false,
            false,
        ),
    };
    let show_hud = options.show_hud.unwrap_or(!options.headless);
    let mut last_pushed_paused = paused_flag.load(Ordering::SeqCst);

    let mut registry = RecordedTargetRegistry::open_all(
        specs,
        multi_context,
        options,
        net_writer.is_some(),
        show_hud,
        last_pushed_paused,
    )?;

    if let Some(cb) = &on_browser_pids {
        let managed_pids = registry.collect_managed_pids();
        cb(managed_pids);
    }

    let mut events: Vec<RecordedEvent> = Vec::new();
    for ctx in &registry.contexts {
        let open_ev = RecordedEvent::Open {
            url: ctx.spec.url.clone(),
            connect: ctx.spec.connect.clone(),
            profile: ctx.spec.profile.clone(),
            context: if multi_context {
                Some(ctx.name.clone())
            } else {
                None
            },
            incognito: ctx.spec.incognito,
        };
        if let Some(raw_cb) = &on_raw_event {
            raw_cb(BrowserRawEvent {
                context: ctx.name.clone(),
                summary: format!("open {}", ctx.spec.url),
                event: open_ev.clone(),
                captured_requests: net_writer.as_ref().map_or(0, |w| w.count),
            });
        }
        events.push(open_ev);
    }

    if let Some(cb) = &on_update {
        cb(LiveRecordUpdate::State {
            status: "recording".to_string(),
            paused: last_pushed_paused,
            step_count: events.len(),
            captured_requests: net_writer.as_ref().map_or(0, |w| w.count),
        });
    }

    if !options.quiet {
        if multi_context {
            let summary: Vec<String> = registry
                .contexts
                .iter()
                .map(|c| {
                    let mode = if c.spec.incognito { " (incognito)" } else { "" };
                    format!("{}{mode}={}", c.name, c.spec.url)
                })
                .collect();
            let _ = writeln!(
                io::stderr(),
                "Recording {} browser contexts [{}]. Use the on-page HUD or Alt+Shift+E/U to extract. Press Enter or click Stop to finish...",
                registry.contexts.len(),
                summary.join(", ")
            );
        } else {
            let _ = writeln!(
                io::stderr(),
                "Recording browser at {}. Use the on-page HUD or Alt+Shift+E/U to extract. Close the tab/browser, click Stop, or press Enter to finish...",
                options.url
            );
        }
    }

    if !disable_stdin_stop && options.max_events.is_none() && io::stdin().is_terminal() {
        let flag = Arc::clone(&stop_flag);
        let _ = thread::Builder::new()
            .name("da-record-stdin".to_string())
            .spawn(move || {
                let mut buf = [0u8; 16];
                let _ = io::stdin().read(&mut buf);
                flag.store(true, Ordering::SeqCst);
            });
    }

    let started = Instant::now();
    let max_duration = options.timeout_ms.map(Duration::from_millis);
    let mut captured_interactions = 0usize;

    enum TickAction {
        Interaction {
            session_id: String,
            event: Box<RecordedEvent>,
        },
        FrameNavigated {
            session_id: String,
            url: String,
        },
    }

    struct TickItem {
        ctx_idx: usize,
        sort_ts: f64,
        seq: usize,
        action: TickAction,
    }

    enum DeferredClose {
        TargetDestroyed { ctx_idx: usize, target_id: String },
        Detached { ctx_idx: usize, session_id: String },
    }

    loop {
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }
        if let Some(limit) = max_duration
            && started.elapsed() >= limit
        {
            break;
        }
        if let Some(max) = options.max_events
            && captured_interactions >= max
        {
            break;
        }
        if registry.all_closed() {
            break;
        }

        let current_paused = paused_flag.load(Ordering::SeqCst);
        if current_paused != last_pushed_paused {
            last_pushed_paused = current_paused;
            registry.broadcast_paused(current_paused);
            if let Some(cb) = &on_update {
                cb(LiveRecordUpdate::State {
                    status: "recording".to_string(),
                    paused: current_paused,
                    step_count: events.len(),
                    captured_requests: net_writer.as_ref().map_or(0, |w| w.count),
                });
            }
        }

        // 1. Drain all contexts first so cross-context interactions arriving in
        //    the same poll tick are ordered by their true event timestamp rather
        //    than by context index (`0..ctx_count`).
        let mut tick_items: Vec<TickItem> = Vec::new();
        let mut deferred_closes: Vec<DeferredClose> = Vec::new();
        let mut seq = 0usize;

        let ctx_count = registry.contexts.len();
        for ctx_idx in 0..ctx_count {
            if registry.contexts[ctx_idx].closed {
                continue;
            }
            let poll_res = registry.contexts[ctx_idx].conn.poll_messages();
            if matches!(
                poll_res,
                Err(CdpError::Transport(_) | CdpError::Aborted { .. })
            ) {
                registry.contexts[ctx_idx].closed = true;
                continue;
            }
            let messages = registry.contexts[ctx_idx].conn.take_messages();
            for msg in messages {
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let msg_session = msg.get("sessionId").and_then(Value::as_str);
                match method {
                    "Target.targetCreated" => {
                        let Some(info) = msg.get("params").and_then(|p| p.get("targetInfo")) else {
                            continue;
                        };
                        if info.get("type").and_then(Value::as_str) != Some("page") {
                            continue;
                        }
                        let Some(new_tid) = info.get("targetId").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(opener_id) = info.get("openerId").and_then(Value::as_str) else {
                            continue;
                        };
                        if !registry.contexts[ctx_idx].owns_target(opener_id)
                            || registry.any_owns_target(new_tid)
                        {
                            continue;
                        }
                        if let Some(expected_bc) =
                            registry.contexts[ctx_idx].browser_context_id.as_deref()
                            && info.get("browserContextId").and_then(Value::as_str)
                                != Some(expected_bc)
                        {
                            continue;
                        }
                        let new_url = info
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let new_title = info
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let attach_dl = Deadline::after(Duration::from_secs(5));
                        let popup_script = build_recorder_script(
                            &registry.contexts[ctx_idx].name,
                            registry.contexts[ctx_idx].spec.incognito,
                            show_hud,
                            paused_flag.load(Ordering::SeqCst),
                        );
                        if let Ok((new_sid, new_script_id)) = attach_recorder_tab(
                            &mut registry.contexts[ctx_idx].conn,
                            new_tid,
                            net_writer.is_some(),
                            &popup_script,
                            attach_dl,
                        ) {
                            let _ = registry.contexts[ctx_idx].conn.call(
                                "Runtime.evaluate",
                                json!({ "expression": popup_script }),
                                Some(&new_sid),
                                attach_dl,
                            );
                            registry.contexts[ctx_idx].tabs.push(RecordedTab {
                                target_id: new_tid.to_string(),
                                session_id: new_sid,
                                new_doc_script_id: new_script_id,
                                url: new_url.clone(),
                                title: new_title,
                                last_nav_url: new_url,
                                awaiting_initial_nav: true,
                                created_at: Instant::now(),
                                last_user_action: Some(Instant::now()),
                            });
                        }
                    }
                    "Target.targetInfoChanged" => {
                        if let Some(info) = msg.get("params").and_then(|p| p.get("targetInfo"))
                            && let Some(tid) = info.get("targetId").and_then(Value::as_str)
                            && let Some(tab) = registry.contexts[ctx_idx]
                                .tabs
                                .iter_mut()
                                .find(|t| t.target_id == tid)
                        {
                            if let Some(u) = info.get("url").and_then(Value::as_str)
                                && !u.is_empty()
                            {
                                tab.url = u.to_string();
                            }
                            if let Some(t) = info.get("title").and_then(Value::as_str) {
                                tab.title = t.to_string();
                            }
                        }
                    }
                    "Runtime.bindingCalled" => {
                        let Some(sid) = msg_session else { continue };
                        let params = msg.get("params");
                        let name = params
                            .and_then(|p| p.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if name == "__da_record"
                            && let Some(payload_str) = params
                                .and_then(|p| p.get("payload"))
                                .and_then(Value::as_str)
                            && let Some(parsed) = parse_js_message(payload_str)
                        {
                            match parsed {
                                ParsedJsMessage::Control(HudControlAction::Pause) => {
                                    paused_flag.store(true, Ordering::SeqCst);
                                }
                                ParsedJsMessage::Control(HudControlAction::Resume) => {
                                    paused_flag.store(false, Ordering::SeqCst);
                                }
                                ParsedJsMessage::Control(HudControlAction::Stop) => {
                                    stop_flag.store(true, Ordering::SeqCst);
                                }
                                ParsedJsMessage::Interaction(ev, ts) => {
                                    if !paused_flag.load(Ordering::SeqCst) {
                                        tick_items.push(TickItem {
                                            ctx_idx,
                                            sort_ts: ts.unwrap_or_else(now_epoch_ms_f64),
                                            seq,
                                            action: TickAction::Interaction {
                                                session_id: sid.to_string(),
                                                event: ev,
                                            },
                                        });
                                        seq += 1;
                                    }
                                }
                            }
                        }
                    }
                    "Page.frameNavigated" => {
                        let Some(sid) = msg_session else { continue };
                        let frame = msg.get("params").and_then(|p| p.get("frame"));
                        let is_main = frame
                            .and_then(|f| f.get("parentId"))
                            .is_none_or(Value::is_null);
                        if is_main
                            && let Some(nav_url) =
                                frame.and_then(|f| f.get("url")).and_then(Value::as_str)
                            && !nav_url.is_empty()
                            && nav_url != "about:blank"
                        {
                            if paused_flag.load(Ordering::SeqCst) {
                                if let Some(tab_idx) =
                                    registry.contexts[ctx_idx].tab_index_by_session(sid)
                                {
                                    let tab = &mut registry.contexts[ctx_idx].tabs[tab_idx];
                                    tab.url = nav_url.to_string();
                                    tab.last_nav_url = nav_url.to_string();
                                    tab.awaiting_initial_nav = false;
                                }
                                let sync_dl = Deadline::after(Duration::from_secs(2));
                                let _ = registry.contexts[ctx_idx].conn.call(
                                    "Runtime.evaluate",
                                    json!({
                                        "expression": "if (typeof window.__da_record_set_paused === 'function') window.__da_record_set_paused(true);"
                                    }),
                                    Some(sid),
                                    sync_dl,
                                );
                            } else {
                                tick_items.push(TickItem {
                                    ctx_idx,
                                    sort_ts: now_epoch_ms_f64(),
                                    seq,
                                    action: TickAction::FrameNavigated {
                                        session_id: sid.to_string(),
                                        url: nav_url.to_string(),
                                    },
                                });
                                seq += 1;
                            }
                        }
                    }
                    "Target.targetDestroyed" => {
                        if let Some(destroyed) = msg
                            .get("params")
                            .and_then(|p| p.get("targetId"))
                            .and_then(Value::as_str)
                        {
                            deferred_closes.push(DeferredClose::TargetDestroyed {
                                ctx_idx,
                                target_id: destroyed.to_string(),
                            });
                        }
                    }
                    "Target.detachedFromTarget" => {
                        if let Some(detached) = msg
                            .get("params")
                            .and_then(|p| p.get("sessionId"))
                            .and_then(Value::as_str)
                        {
                            deferred_closes.push(DeferredClose::Detached {
                                ctx_idx,
                                session_id: detached.to_string(),
                            });
                        }
                    }
                    "Network.requestWillBeSent" => {
                        if net_writer.is_none() {
                            continue;
                        }
                        let Some(sid) = msg_session else { continue };
                        let Some(tab_idx) = registry.contexts[ctx_idx].tab_index_by_session(sid)
                        else {
                            continue;
                        };
                        let Some(params) = msg.get("params") else {
                            continue;
                        };
                        let Some(req_id) = params.get("requestId").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(req) = params.get("request") else {
                            continue;
                        };
                        let method_str = req
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("GET")
                            .to_string();
                        let url_str = req
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if url_str.is_empty() || url_str.starts_with("data:") {
                            continue;
                        }
                        let resource_type = params
                            .get("type")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let request_headers = parse_cdp_headers(req.get("headers"));
                        let post_data = req
                            .get("postData")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let ctx = &mut registry.contexts[ctx_idx];
                        if ctx.pending_network.len() >= MAX_PENDING_NETWORK_ENTRIES
                            && let Some(oldest_key) = ctx.pending_network.keys().next().cloned()
                            && let Some(evicted) = ctx.pending_network.remove(&oldest_key)
                            && let Some(w) = net_writer.as_mut()
                        {
                            let _ = w.write_entry(evicted);
                        }
                        ctx.pending_network.insert(
                            (sid.to_string(), req_id.to_string()),
                            CapturedNetworkEntry {
                                timestamp_ms: now_epoch_ms(),
                                context: ctx.name.clone(),
                                target_id: ctx.tabs[tab_idx].target_id.clone(),
                                method: method_str,
                                url: url_str,
                                resource_type,
                                status: None,
                                mime_type: None,
                                request_headers,
                                response_headers: BTreeMap::new(),
                                post_data,
                            },
                        );
                    }
                    "Network.responseReceived" => {
                        let Some(writer) = net_writer.as_mut() else {
                            continue;
                        };
                        let Some(sid) = msg_session else { continue };
                        let Some(params) = msg.get("params") else {
                            continue;
                        };
                        let Some(req_id) = params.get("requestId").and_then(Value::as_str) else {
                            continue;
                        };
                        if let Some(mut entry) = registry.contexts[ctx_idx]
                            .pending_network
                            .remove(&(sid.to_string(), req_id.to_string()))
                        {
                            if let Some(resp) = params.get("response") {
                                entry.status = resp.get("status").and_then(Value::as_u64);
                                entry.mime_type = resp
                                    .get("mimeType")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                entry.response_headers = parse_cdp_headers(resp.get("headers"));
                            }
                            let _ = writer.write_entry(entry);
                        }
                    }
                    "Network.loadingFailed" => {
                        let Some(writer) = net_writer.as_mut() else {
                            continue;
                        };
                        let Some(sid) = msg_session else { continue };
                        let Some(req_id) = msg
                            .get("params")
                            .and_then(|p| p.get("requestId"))
                            .and_then(Value::as_str)
                        else {
                            continue;
                        };
                        if let Some(entry) = registry.contexts[ctx_idx]
                            .pending_network
                            .remove(&(sid.to_string(), req_id.to_string()))
                        {
                            let _ = writer.write_entry(entry);
                        }
                    }
                    _ => {}
                }
            }
        }

        // 2. Process all interactive/navigation events in true chronological order.
        tick_items.sort_by(|a, b| {
            a.sort_ts
                .total_cmp(&b.sort_ts)
                .then_with(|| a.seq.cmp(&b.seq))
        });
        for item in tick_items {
            if paused_flag.load(Ordering::SeqCst) {
                continue;
            }
            match item.action {
                TickAction::Interaction { session_id, event } => {
                    let event = *event;
                    let Some(tab_idx) =
                        registry.contexts[item.ctx_idx].tab_index_by_session(&session_id)
                    else {
                        continue;
                    };
                    let before_switch = events.len();
                    registry.emit_switch_if_needed(item.ctx_idx, tab_idx, &mut events);
                    let ctx_name = registry.contexts[item.ctx_idx].name.clone();
                    let req_count = net_writer.as_ref().map_or(0, |w| w.count);
                    if let Some(raw_cb) = &on_raw_event {
                        for sw in &events[before_switch..] {
                            raw_cb(BrowserRawEvent {
                                context: ctx_name.clone(),
                                summary: describe_event(sw),
                                event: sw.clone(),
                                captured_requests: req_count,
                            });
                        }
                    }
                    if matches!(
                        event,
                        RecordedEvent::Click { .. }
                            | RecordedEvent::Press { .. }
                            | RecordedEvent::Select { .. }
                    ) {
                        registry.contexts[item.ctx_idx].tabs[tab_idx].last_user_action =
                            Some(Instant::now());
                    }
                    captured_interactions += 1;
                    let summary = describe_event(&event);
                    if !options.quiet {
                        let prefix = if multi_context {
                            format!("[{ctx_name}] ")
                        } else {
                            String::new()
                        };
                        let _ = writeln!(
                            io::stderr(),
                            "  [{}] {prefix}recorded {summary}",
                            captured_interactions
                        );
                    }
                    if let Some(raw_cb) = &on_raw_event {
                        raw_cb(BrowserRawEvent {
                            context: ctx_name.clone(),
                            summary: summary.clone(),
                            event: event.clone(),
                            captured_requests: req_count,
                        });
                    }
                    events.push(event);
                    if let Some(cb) = &on_update {
                        cb(LiveRecordUpdate::Step {
                            index: captured_interactions,
                            context: ctx_name,
                            summary,
                            step_count: events.len(),
                            captured_requests: req_count,
                        });
                    }
                    if let Some(max) = options.max_events
                        && captured_interactions >= max
                    {
                        break;
                    }
                }
                TickAction::FrameNavigated { session_id, url } => {
                    let Some(tab_idx) =
                        registry.contexts[item.ctx_idx].tab_index_by_session(&session_id)
                    else {
                        continue;
                    };
                    let should_emit = {
                        let tab = &mut registry.contexts[item.ctx_idx].tabs[tab_idx];
                        tab.url = url.clone();
                        if tab.awaiting_initial_nav
                            && (urls_canonically_equal(&tab.last_nav_url, &url)
                                || tab.created_at.elapsed() < Duration::from_secs(3))
                        {
                            tab.awaiting_initial_nav = false;
                            tab.last_nav_url = url.clone();
                            false
                        } else if urls_canonically_equal(&tab.last_nav_url, &url) {
                            false
                        } else if tab
                            .last_user_action
                            .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
                        {
                            // Navigation resulted from a recorded click/submit/key press;
                            // emitting `browser.open` would abort POSTs or replay extra GETs.
                            tab.last_nav_url = url.clone();
                            false
                        } else {
                            tab.last_nav_url = url.clone();
                            true
                        }
                    };
                    if should_emit {
                        let before_switch = events.len();
                        registry.emit_switch_if_needed(item.ctx_idx, tab_idx, &mut events);
                        let ctx_name = registry.contexts[item.ctx_idx].name.clone();
                        let req_count = net_writer.as_ref().map_or(0, |w| w.count);
                        if let Some(raw_cb) = &on_raw_event {
                            for sw in &events[before_switch..] {
                                raw_cb(BrowserRawEvent {
                                    context: ctx_name.clone(),
                                    summary: describe_event(sw),
                                    event: sw.clone(),
                                    captured_requests: req_count,
                                });
                            }
                        }
                        let nav_ctx = if multi_context {
                            Some(ctx_name.clone())
                        } else {
                            None
                        };
                        let nav_summary = format!("navigate {url}");
                        let nav_ev = RecordedEvent::Navigate {
                            url,
                            context: nav_ctx,
                        };
                        if let Some(raw_cb) = &on_raw_event {
                            raw_cb(BrowserRawEvent {
                                context: ctx_name.clone(),
                                summary: nav_summary.clone(),
                                event: nav_ev.clone(),
                                captured_requests: req_count,
                            });
                        }
                        events.push(nav_ev);
                        if let Some(cb) = &on_update {
                            cb(LiveRecordUpdate::Step {
                                index: captured_interactions,
                                context: ctx_name,
                                summary: nav_summary,
                                step_count: events.len(),
                                captured_requests: req_count,
                            });
                        }
                    }
                }
            }
        }

        // 3. Apply tab closes/detaches after draining events emitted just prior to close.
        for close in deferred_closes {
            match close {
                DeferredClose::TargetDestroyed { ctx_idx, target_id } => {
                    let ctx = &mut registry.contexts[ctx_idx];
                    ctx.tabs.retain(|t| t.target_id != target_id);
                    if ctx.tabs.is_empty() {
                        ctx.closed = true;
                        ctx.active_tab_id.clear();
                    } else if ctx.active_tab_id == target_id {
                        // Leave `active_tab_id` empty so the next event on any
                        // surviving tab emits `browser.switch_tab` (required on
                        // `da run` replay because `BrowserSession` does not
                        // auto-switch after a popup calls `window.close()`).
                        ctx.active_tab_id.clear();
                    }
                }
                DeferredClose::Detached {
                    ctx_idx,
                    session_id,
                } => {
                    let ctx = &mut registry.contexts[ctx_idx];
                    ctx.tabs.retain(|t| t.session_id != session_id);
                    if ctx.tabs.is_empty() {
                        ctx.closed = true;
                        ctx.active_tab_id.clear();
                    } else if !ctx.tabs.iter().any(|t| t.target_id == ctx.active_tab_id) {
                        ctx.active_tab_id.clear();
                    }
                }
            }
        }

        if registry.all_closed() {
            break;
        }
        thread::sleep(POLL_SLEEP);
    }

    let (network_capture_path, captured_requests) = if let Some(mut writer) = net_writer.take() {
        registry.flush_all_network(&mut writer);
        let (path, count) = writer.finish()?;
        (Some(path), count)
    } else {
        (None, 0)
    };

    registry.shutdown(options.keep_open);

    let default_name = options
        .out_path
        .as_deref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Recorded Browser Flow");
    let case_name = options.case_name.as_deref().unwrap_or(default_name);
    if skip_synthesis_write {
        return Ok(RecordResult {
            case_name: case_name.to_string(),
            yaml: String::new(),
            raw_events: events.len(),
            step_count: 0,
            required_env_vars: Vec::new(),
            output_path: None,
            network_capture_path,
            captured_requests,
        });
    }
    let mut result = synthesize_recording(case_name, &events)?;
    result.network_capture_path = network_capture_path;
    result.captured_requests = captured_requests;
    if let Some(dest) = options.out_path.as_deref() {
        write_yaml_output(dest, &result.yaml)?;
        result.output_path = Some(dest.to_path_buf());
    }
    if let Some(cb) = &on_update {
        cb(LiveRecordUpdate::State {
            status: "stopped".to_string(),
            paused: false,
            step_count: result.step_count,
            captured_requests,
        });
    }
    Ok(result)
}

fn parse_js_message(payload: &str) -> Option<ParsedJsMessage> {
    let msg: JsRecordedMessage = serde_json::from_str(payload).ok()?;
    if msg.kind == "control" {
        let action = match msg.action.as_deref()? {
            "pause" => HudControlAction::Pause,
            "resume" => HudControlAction::Resume,
            "stop" => HudControlAction::Stop,
            _ => return None,
        };
        return Some(ParsedJsMessage::Control(action));
    }
    let ts = msg.ts;
    let ev = match msg.kind.as_str() {
        "click" => RecordedEvent::Click {
            locator: msg.locator,
            tag: msg.tag,
            input_type: msg.input_type,
        },
        "fill" => RecordedEvent::Fill {
            locator: msg.locator,
            value: msg.value.unwrap_or_default(),
            sensitive: msg.sensitive,
            secret_hint: msg.secret_hint,
            value_hash: msg.value_hash,
        },
        "select" => RecordedEvent::Select {
            locator: msg.locator,
            value: msg.value,
            label: msg.label,
        },
        "press" => RecordedEvent::Press {
            key: msg.key.unwrap_or_default(),
        },
        "read" => {
            let field = msg.field.unwrap_or_else(|| "text".to_string());
            let locator = if field.eq_ignore_ascii_case("url") {
                None
            } else {
                Some(msg.locator)
            };
            RecordedEvent::Read {
                locator,
                var_name: msg.var_name,
                field: Some(field),
                attribute: msg.attribute,
                value: msg.value,
                value_hash: msg.value_hash,
                sensitive: msg.sensitive,
            }
        }
        "copy" => RecordedEvent::Copy {
            locator: msg.locator,
            value: msg.value,
            value_hash: msg.value_hash,
            attribute: msg.attribute,
            hint: msg.hint,
            sensitive: msg.sensitive,
        },
        _ => return None,
    };
    Some(ParsedJsMessage::Interaction(Box::new(ev), ts))
}

fn describe_event(ev: &RecordedEvent) -> String {
    match ev {
        RecordedEvent::Click { locator, .. } => format!(
            "click {}",
            locator
                .testid
                .as_deref()
                .or(locator.name.as_deref())
                .or(locator.text.as_deref())
                .or(locator.css.as_deref())
                .unwrap_or("<element>")
        ),
        RecordedEvent::Fill {
            locator, sensitive, ..
        } => format!(
            "type {} ({})",
            locator
                .testid
                .as_deref()
                .or(locator.name.as_deref())
                .or(locator.css.as_deref())
                .unwrap_or("<input>"),
            if *sensitive { "masked" } else { "text" }
        ),
        RecordedEvent::Select {
            locator,
            label,
            value,
        } => format!(
            "select {} = {}",
            locator.css.as_deref().unwrap_or("<select>"),
            label.as_deref().or(value.as_deref()).unwrap_or("")
        ),
        RecordedEvent::Press { key } => format!("press {key}"),
        RecordedEvent::Read {
            var_name, field, ..
        } => format!(
            "extract {} ({})",
            var_name.as_deref().unwrap_or("captured"),
            field.as_deref().unwrap_or("text")
        ),
        RecordedEvent::Copy { locator, .. } => format!(
            "copy {}",
            locator
                .testid
                .as_deref()
                .or(locator.css.as_deref())
                .unwrap_or("<selection>")
        ),
        RecordedEvent::SwitchContext { context } => format!("switch_context {context}"),
        RecordedEvent::SwitchTab { .. } => "switch_tab".to_string(),
        _ => "event".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Serializes the four live-Chrome recorder unit tests so running `cargo test --lib`
    /// at full CPU parallelism never stampedes four simultaneous cold Chrome boots.
    fn live_cdp_record_guard() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    use crate::core::case::{self, LoadedCase};
    use crate::core::events::EventBus;
    use crate::core::filter::Filters;
    use crate::core::registry::Registry;
    use crate::core::report::RunOutcome;
    use crate::core::runner;
    use crate::core::secrets::Secrets;

    fn start_test_form_server() -> (String, Arc<Mutex<Vec<String>>>, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let submissions = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let subs_clone = Arc::clone(&submissions);
        let stop_clone = Arc::clone(&stop);

        thread::spawn(move || {
            let form_html = r#"<!doctype html><html><body>
<form id="f" method="POST" action="/done">
  <input id="shipping_address" name="shipping_address" type="text" style="position:fixed;left:20px;top:20px;width:200px;height:30px;" />
  <input id="preval" name="preval" type="text" value="default" style="position:fixed;left:20px;top:65px;width:200px;height:30px;" />
  <input id="pin" name="vault_pin" type="text" style="position:fixed;left:20px;top:110px;width:200px;height:30px;" />
  <input id="tos" name="tos" type="checkbox" value="yes" style="position:fixed;left:20px;top:155px;width:24px;height:24px;" />
  <button data-test-id="submit-order" type="submit" style="position:fixed;left:20px;top:195px;width:120px;height:36px;"></button>
</form>
</body></html>"#;
            let done_html = r#"<!doctype html><html><body>
<button id="done-btn" data-testid="confirm-done" type="button" style="position:fixed;left:20px;top:20px;width:140px;height:36px;">Confirm Done</button>
</body></html>"#;

            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = io::BufReader::new(stream.try_clone().expect("clone"));
                        let mut req_line = String::new();
                        let _ = reader.read_line(&mut req_line);
                        let mut content_length = 0usize;
                        loop {
                            let mut hdr = String::new();
                            match reader.read_line(&mut hdr) {
                                Ok(0) => break,
                                Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                                Ok(_) => {
                                    let lower = hdr.to_ascii_lowercase();
                                    if let Some(rest) = lower.strip_prefix("content-length:")
                                        && let Ok(len) = rest.trim().parse::<usize>()
                                    {
                                        content_length = len;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let mut req_body = vec![0u8; content_length];
                        if content_length > 0 {
                            let _ = reader.read_exact(&mut req_body);
                        }
                        let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                        let (body, ctype) = if path.starts_with("/done") {
                            let payload = String::from_utf8_lossy(&req_body).to_string();
                            if let Ok(mut guard) = subs_clone.lock() {
                                guard.push(payload);
                            }
                            (done_html, "text/html; charset=utf-8")
                        } else {
                            (form_html, "text/html; charset=utf-8")
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        // Bare-origin URL (no trailing slash) to verify canonical initial-navigation dedup.
        (
            format!("http://127.0.0.1:{}", addr.port()),
            submissions,
            stop,
        )
    }

    fn dispatch_trusted_click(conn: &mut Connection, sid: &str, x: f64, y: f64) {
        let dl = Deadline::after(Duration::from_secs(5));
        conn.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            Some(sid),
            dl,
        )
        .expect("mousePressed");
        conn.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            Some(sid),
            dl,
        )
        .expect("mouseReleased");
    }

    fn dispatch_alt_shift_key(conn: &mut Connection, sid: &str, key: &str, code: &str, vkey: i64) {
        let dl = Deadline::after(Duration::from_secs(5));
        // CDP modifiers bitmask: Alt = 1, Shift = 8 -> Alt+Shift = 9.
        conn.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "modifiers": 9,
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vkey,
                "nativeVirtualKeyCode": vkey
            }),
            Some(sid),
            dl,
        )
        .expect("alt+shift rawKeyDown");
        conn.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "modifiers": 9,
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vkey,
                "nativeVirtualKeyCode": vkey
            }),
            Some(sid),
            dl,
        )
        .expect("alt+shift keyUp");
    }

    fn wait_for_recorder_ready(
        driver: &mut Connection,
        url_match: &str,
        require_element: &str,
    ) -> String {
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_secs(20) {
            let targets = driver
                .call(
                    "Target.getTargets",
                    json!({}),
                    None,
                    Deadline::after(Duration::from_secs(5)),
                )
                .expect("getTargets");
            if let Some(infos) = targets.get("targetInfos").and_then(Value::as_array) {
                for info in infos {
                    let url = info.get("url").and_then(Value::as_str).unwrap_or("");
                    let tid = info.get("targetId").and_then(Value::as_str).unwrap_or("");
                    if url.contains(url_match) && !tid.is_empty() {
                        let att = driver
                            .call(
                                "Target.attachToTarget",
                                json!({ "targetId": tid, "flatten": true }),
                                None,
                                Deadline::after(Duration::from_secs(5)),
                            )
                            .expect("attach");
                        if let Some(sid) = att.get("sessionId").and_then(Value::as_str) {
                            let expr = format!(
                                "Boolean(window.__daRecorderInstalled && document.querySelector({:?}))",
                                require_element
                            );
                            let check = driver
                                .call(
                                    "Runtime.evaluate",
                                    json!({ "expression": expr, "returnByValue": true }),
                                    Some(sid),
                                    Deadline::after(Duration::from_secs(5)),
                                )
                                .ok();
                            let ready = check
                                .and_then(|v| v.pointer("/result/value").and_then(Value::as_bool))
                                .unwrap_or(false);
                            if ready {
                                return sid.to_string();
                            }
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("recorder tab did not load `{url_match}` with `{require_element}`");
    }

    #[test]
    fn parses_all_context_spec_variants_and_rejects_malformed_or_duplicate_specs() {
        let incog =
            parse_context_spec("reg=incognito:https://reg.example/start").expect("incognito spec");
        assert_eq!(incog.name, "reg");
        assert!(incog.incognito);
        assert_eq!(incog.connect, None);
        assert_eq!(incog.profile, None);
        assert_eq!(incog.url, "https://reg.example/start");

        let conn_incog =
            parse_context_spec("reg=connect+incognito:http://127.0.0.1:9222|https://reg.example")
                .expect("connect+incognito spec");
        assert!(conn_incog.incognito);
        assert_eq!(conn_incog.connect.as_deref(), Some("http://127.0.0.1:9222"));
        assert_eq!(conn_incog.url, "https://reg.example");

        let conn =
            parse_context_spec("platform_a=connect:http://127.0.0.1:9222|http://127.0.0.1:8080/p")
                .expect("connect spec");
        assert!(!conn.incognito);
        assert_eq!(conn.connect.as_deref(), Some("http://127.0.0.1:9222"));

        let prof =
            parse_context_spec("work=profile:corp-1|https://corp.example").expect("profile spec");
        assert!(!prof.incognito);
        assert_eq!(prof.profile.as_deref(), Some("corp-1"));

        let plain =
            parse_context_spec("browser_b=http://127.0.0.1:8080/records").expect("plain url spec");
        assert!(!plain.incognito);
        assert_eq!(plain.connect, None);
        assert_eq!(plain.profile, None);

        // Reject malformed specs.
        assert!(parse_context_spec("missing-equals").is_err());
        assert!(parse_context_spec("bad name=https://example.test").is_err());
        assert!(parse_context_spec("a=connect:http://127.0.0.1:9222").is_err());
        assert!(parse_context_spec("a=connect:http://192.168.1.5:9222|https://x.test").is_err());
        assert!(parse_context_spec("a=profile:../escape|https://x.test").is_err());
        assert!(parse_context_spec("a=bogus:https://x.test").is_err());

        // Reject duplicate context names and duplicate profiles.
        assert!(validate_context_specs(&[incog.clone(), incog]).is_err());
        let prof2 =
            parse_context_spec("work2=profile:corp-1|https://corp.example/2").expect("profile 2");
        assert!(validate_context_specs(&[prof, prof2]).is_err());
    }

    #[test]
    fn network_capture_strips_credentials_and_redacts_sensitive_params_and_secrets() {
        let mut secrets = Secrets::new();
        secrets.record("TopSecretBearer99");
        let mut entry = CapturedNetworkEntry {
            timestamp_ms: 1_700_000_000_000,
            context: "platform_a".to_string(),
            target_id: "t-1".to_string(),
            method: "POST".to_string(),
            url: "https://api.example/v1/auth?code=AUTH-123&access_token=tok_live_1&hint=TopSecretBearer99#frag".to_string(),
            resource_type: Some("Fetch".to_string()),
            status: Some(200),
            mime_type: Some("application/json".to_string()),
            request_headers: BTreeMap::from([
                ("Accept".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer TopSecretBearer99".to_string()),
                ("Cookie".to_string(), "sid=abc123".to_string()),
                ("Proxy-Authorization".to_string(), "Basic secret".to_string()),
                ("X-Api-Key".to_string(), "sk-12345".to_string()),
                ("X-Csrf-Token".to_string(), "csrf-xyz".to_string()),
            ]),
            response_headers: BTreeMap::from([
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Set-Cookie".to_string(), "session=supersecret; HttpOnly".to_string()),
            ]),
            post_data: Some(
                r#"{"email":"alice@example.com","password":"pw123","nested":{"api_key":"k9","ok":"yes"}}"#
                    .to_string(),
            ),
        };
        sanitize_network_entry(&mut entry, &secrets);

        assert!(!entry.request_headers.contains_key("Authorization"));
        assert!(!entry.request_headers.contains_key("Cookie"));
        assert!(!entry.request_headers.contains_key("Proxy-Authorization"));
        assert!(!entry.request_headers.contains_key("X-Api-Key"));
        assert!(!entry.request_headers.contains_key("X-Csrf-Token"));
        assert_eq!(
            entry.request_headers.get("Accept").map(String::as_str),
            Some("application/json")
        );
        assert!(!entry.response_headers.contains_key("Set-Cookie"));
        assert_eq!(
            entry
                .response_headers
                .get("Content-Type")
                .map(String::as_str),
            Some("application/json")
        );
        assert!(entry.url.contains("code=AUTH-123"), "{}", entry.url);
        assert!(entry.url.contains("access_token=***"), "{}", entry.url);
        assert!(!entry.url.contains("tok_live_1"), "{}", entry.url);
        assert!(!entry.url.contains("TopSecretBearer99"), "{}", entry.url);
        let body = entry.post_data.as_deref().unwrap_or("");
        assert!(body.contains("alice@example.com"), "{body}");
        assert!(!body.contains("pw123"), "{body}");
        assert!(!body.contains("k9"), "{body}");
        assert!(body.contains("\"password\":\"***\""), "{body}");
        assert!(body.contains("\"api_key\":\"***\""), "{body}");
    }

    #[test]
    fn live_cdp_records_trusted_interactions_masks_secrets_and_replays() {
        let _guard = live_cdp_record_guard();
        let launched = match Launched::launch_with_mode_and_profile(
            true,
            800,
            600,
            Deadline::after(resolve_launch_timeout()),
            false,
            None,
        ) {
            Ok(browser) => browser,
            Err(err) => {
                if std::env::var("DA_TEST_BROWSER").as_deref() == Ok("1") {
                    panic!("Chrome launch failed under DA_TEST_BROWSER=1: {err}");
                }
                return;
            }
        };

        let endpoint = format!("http://127.0.0.1:{}", launched.port());
        let ws_url = launched.websocket_url().to_string();
        let (base_url, submissions, stop_server) = start_test_form_server();

        let rec_opts = BrowserRecordOptions {
            url: base_url.clone(),
            case_name: Some("Live Recorded Order Flow".to_string()),
            connect: Some(endpoint),
            headless: true,
            max_events: Some(10),
            timeout_ms: Some(15_000),
            quiet: true,
            ..Default::default()
        };
        let handle = thread::spawn(move || record_browser(&rec_opts));

        let mut driver = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(10)))
            .expect("driver connect");
        let sid = wait_for_recorder_ready(&mut driver, &base_url, "#shipping_address");

        // 1. shipping_address (ordinary field containing "pin" substring must remain plaintext)
        dispatch_trusted_click(&mut driver, &sid, 60.0, 35.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "42 Elm St" }),
                Some(&sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insertText shipping");
        // 2. pre-populated input with value="default" and no label (must use #preval, not name="default")
        dispatch_trusted_click(&mut driver, &sid, 120.0, 80.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "X" }),
                Some(&sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insertText preval");
        // 3. vault_pin text input (token-boundary "pin" must be masked in JS before CDP transport)
        dispatch_trusted_click(&mut driver, &sid, 60.0, 125.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "998877" }),
                Some(&sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insertText pin");
        // 4. checkbox with value="yes" clicked TWICE (must use #tos and preserve both clicks)
        dispatch_trusted_click(&mut driver, &sid, 32.0, 167.0);
        dispatch_trusted_click(&mut driver, &sid, 32.0, 167.0);
        // 5. icon-style submit button with data-test-id (must use CSS attr selector & navigate via POST)
        dispatch_trusted_click(&mut driver, &sid, 60.0, 213.0);

        // 6. Wait for POST /done page to load and click confirm-done (proves Page.frameNavigated was processed!)
        let done_sid = wait_for_recorder_ready(&mut driver, "/done", "#done-btn");
        dispatch_trusted_click(&mut driver, &done_sid, 60.0, 38.0);

        let result = handle
            .join()
            .expect("recorder thread")
            .expect("record_browser should succeed");

        assert_eq!(
            result.yaml.matches("- browser.open:").count(),
            1,
            "expected exactly 1 browser.open (no bare-origin duplicate or post-submit open):\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("42 Elm St"),
            "shipping_address must stay plaintext:\n{}",
            result.yaml
        );
        assert!(
            !result.yaml.contains("998877"),
            "vault_pin plaintext must never appear in YAML:\n{}",
            result.yaml
        );
        assert!(result.yaml.contains("${env:VAULT_PIN}"), "{}", result.yaml);
        assert_eq!(result.required_env_vars, vec!["VAULT_PIN".to_string()]);
        assert!(result.yaml.contains("#preval"), "{}", result.yaml);
        assert!(
            !result.yaml.contains("name: \"default\""),
            "{}",
            result.yaml
        );
        assert_eq!(result.yaml.matches("#tos").count(), 2, "{}", result.yaml);
        assert!(!result.yaml.contains("name: \"yes\""), "{}", result.yaml);
        assert!(
            !result.yaml.contains("testid: \"submit-order\""),
            "data-test-id must not be emitted as testid:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("[data-test-id=\\\"submit-order\\\"]"),
            "expected data-test-id CSS selector:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("testid: \"confirm-done\""),
            "{}",
            result.yaml
        );

        // Validate and replay the recorded YAML through the real zero-token `da` runner!
        let replay_yaml = result.yaml.replace("${env:VAULT_PIN}", "998877");
        let parsed = case::parse(&replay_yaml).expect("parse recorded yaml for replay");
        let loaded = LoadedCase::new(PathBuf::from("recorded-live.yaml"), parsed);
        let mut registry = Registry::new();
        crate::drivers::register(&mut registry).expect("register drivers");
        let mut secrets = Secrets::new();
        let preflight_errors =
            runner::preflight(std::slice::from_ref(&loaded), &registry, &mut secrets);
        assert!(
            preflight_errors.is_empty(),
            "recorded YAML failed preflight validation: {preflight_errors:?}\nyaml:\n{replay_yaml}"
        );

        let bus = EventBus::new();
        let filters = Filters::default();
        let outcome = runner::run(
            std::slice::from_ref(&loaded),
            &registry,
            &bus,
            None,
            &filters,
            &mut secrets,
            1,
        );

        stop_server.store(true, Ordering::SeqCst);
        let _ = launched.shutdown();

        match outcome {
            RunOutcome::Completed(report) => {
                let summary = report.summary();
                assert_eq!(
                    summary.cases_passed, 1,
                    "replayed recorded YAML should pass 100%:\nreport: {report:#?}\nyaml:\n{replay_yaml}"
                );
                assert_eq!(summary.cases_failed, 0);
                assert_eq!(summary.cases_errored, 0);
            }
            other => panic!("expected Completed replay outcome, got: {other:?}"),
        }

        let recorded_posts = submissions.lock().expect("lock submissions");
        assert_eq!(
            recorded_posts.len(),
            2,
            "expected 2 POST /done requests (1 during live recording, 1 during zero-token replay): {recorded_posts:?}"
        );
        let replayed_post = &recorded_posts[1];
        assert!(
            replayed_post.contains("shipping_address=42+Elm+St")
                || replayed_post.contains("shipping_address=42%20Elm%20St"),
            "replayed POST missing shipping_address: {replayed_post}"
        );
        assert!(
            replayed_post.contains("vault_pin=998877"),
            "replayed POST missing vault_pin: {replayed_post}"
        );
        assert!(
            !replayed_post.contains("tos=yes"),
            "replayed POST should keep tos unchecked after two recorded clicks: {replayed_post}"
        );
    }

    #[test]
    fn live_cdp_records_multi_context_incognito_extraction_network_and_replays() {
        let _guard = live_cdp_record_guard();
        let launched = match Launched::launch_with_mode_and_profile(
            true,
            800,
            600,
            Deadline::after(resolve_launch_timeout()),
            false,
            None,
        ) {
            Ok(browser) => browser,
            Err(err) => {
                if std::env::var("DA_TEST_BROWSER").as_deref() == Ok("1") {
                    panic!("Chrome launch failed under DA_TEST_BROWSER=1: {err}");
                }
                return;
            }
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind multi-ctx test server");
        let port = listener.local_addr().expect("port").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let saved_codes = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop_server = Arc::new(AtomicBool::new(false));
        let codes_clone = Arc::clone(&saved_codes);
        let stop_clone = Arc::clone(&stop_server);

        thread::spawn(move || {
            let reg_html = r#"<!doctype html><html><head><title>Reg Window</title></head><body>
<input id="code-in" data-testid="code-input" type="text" style="position:fixed;left:20px;top:20px;width:220px;height:32px;" />
<button id="submit-code" data-testid="submit-code" type="button" style="position:fixed;left:20px;top:70px;width:140px;height:36px;" onclick="fetch('/api/record?code=' + encodeURIComponent(document.getElementById('code-in').value), { headers: { 'Authorization': 'Bearer super-secret-hdr', 'X-Api-Key': 'api-key-99' } }).then(() => { document.getElementById('status').textContent = 'saved'; document.getElementById('done-reg').style.display = 'block'; });">Submit Code</button>
<button id="done-reg" data-testid="done-reg" type="button" style="display:none;position:fixed;left:20px;top:120px;width:140px;height:36px;">Finish</button>
<div id="status" style="position:fixed;left:20px;top:170px;">idle</div>
</body></html>"#;
            let plat_html = r#"<!doctype html><html><head><title>Platform A</title></head><body>
<button id="gen-btn" data-testid="gen-auth" type="button" style="position:fixed;left:20px;top:20px;width:140px;height:36px;" onclick="document.getElementById('auth-code').textContent = 'AUTH-LIVE-2026';">Generate</button>
<div id="auth-code" data-testid="auth-code" style="position:fixed;left:20px;top:75px;width:200px;height:32px;background:#eef;">pending</div>
</body></html>"#;

            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let codes_conn = Arc::clone(&codes_clone);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let Ok(cloned) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = io::BufReader::new(cloned);
                            let mut req_line = String::new();
                            match reader.read_line(&mut req_line) {
                                Ok(n) if n > 0 && !req_line.trim().is_empty() => {}
                                _ => return,
                            }
                            loop {
                                let mut hdr = String::new();
                                match reader.read_line(&mut hdr) {
                                    Ok(0) => break,
                                    Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                                    Ok(_) => {}
                                    Err(_) => break,
                                }
                            }
                            let Some(path) = req_line.split_whitespace().nth(1) else {
                                return;
                            };
                            let (status, body, ctype, extra_hdr) = if path.starts_with("/platform")
                            {
                                (
                                    "200 OK",
                                    plat_html,
                                    "text/html; charset=utf-8",
                                    "Set-Cookie: plat_sess=secret_cookie_val; Path=/\r\n",
                                )
                            } else if path.starts_with("/api/record") {
                                if let Some(code) = path.split("code=").nth(1)
                                    && let Ok(mut guard) = codes_conn.lock()
                                {
                                    guard.push(code.to_string());
                                }
                                (
                                    "200 OK",
                                    r#"{"ok":true}"#,
                                    "application/json",
                                    "Set-Cookie: api_sess=another_secret; Path=/\r\n",
                                )
                            } else if path.starts_with("/reg") {
                                ("200 OK", reg_html, "text/html; charset=utf-8", "")
                            } else {
                                ("404 Not Found", "", "text/plain", "")
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let endpoint = format!("http://127.0.0.1:{}", launched.port());
        let ws_url = launched.websocket_url().to_string();
        let reg_url = format!("http://127.0.0.1:{port}/reg");
        let plat_url = format!("http://127.0.0.1:{port}/platform");
        let net_file = std::env::temp_dir().join(format!("da-record-net-{}.jsonl", now_epoch_ms()));

        let rec_opts = BrowserRecordOptions {
            contexts: vec![
                parse_context_spec(&format!("reg=connect+incognito:{endpoint}|{reg_url}"))
                    .expect("reg spec"),
                parse_context_spec(&format!("platform_a=connect:{endpoint}|{plat_url}"))
                    .expect("plat spec"),
            ],
            case_name: Some("Live Multi Context RPA".to_string()),
            capture_network: Some(net_file.clone()),
            headless: true,
            max_events: Some(7),
            timeout_ms: Some(15_000),
            quiet: true,
            ..Default::default()
        };
        let handle = thread::spawn(move || record_browser(&rec_opts));

        let mut driver = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(10)))
            .expect("driver connect");
        let reg_sid = wait_for_recorder_ready(&mut driver, "/reg", "#code-in");
        let plat_sid = wait_for_recorder_ready(&mut driver, "/platform", "#gen-btn");

        // 1. In `platform_a` (active): click Generate -> sets #auth-code to AUTH-LIVE-2026.
        dispatch_trusted_click(&mut driver, &plat_sid, 60.0, 36.0);
        // 2. Press Alt+Shift+E to enter extraction picker, then click #auth-code to emit `Read`!
        dispatch_alt_shift_key(&mut driver, &plat_sid, "E", "KeyE", 69);
        dispatch_trusted_click(&mut driver, &plat_sid, 60.0, 90.0);
        // 3. Press Alt+Shift+U to capture current page URL (`save: page_url: $.url`).
        dispatch_alt_shift_key(&mut driver, &plat_sid, "U", "KeyU", 85);

        // 4. Switch user activity to `reg` (incognito): click #code-in, type extracted value, click Submit.
        dispatch_trusted_click(&mut driver, &reg_sid, 80.0, 36.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "AUTH-LIVE-2026" }),
                Some(&reg_sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insertText auth code");
        dispatch_trusted_click(&mut driver, &reg_sid, 70.0, 86.0);
        // Wait for async fetch('/api/record') to complete before clicking #done-reg (event #7).
        let wait_done = Instant::now();
        while wait_done.elapsed() < Duration::from_secs(5) {
            let ready = driver
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": "document.getElementById('done-reg').style.display === 'block'",
                        "returnByValue": true
                    }),
                    Some(&reg_sid),
                    Deadline::after(Duration::from_secs(2)),
                )
                .ok()
                .and_then(|v| v.pointer("/result/value").and_then(Value::as_bool))
                .unwrap_or(false);
            if ready {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        dispatch_trusted_click(&mut driver, &reg_sid, 70.0, 136.0);

        let result = handle
            .join()
            .expect("recorder thread")
            .expect("multi-context record_browser should succeed");

        assert!(result.yaml.contains("context: \"reg\""), "{}", result.yaml);
        assert!(result.yaml.contains("incognito: true"), "{}", result.yaml);
        assert!(
            result.yaml.contains("context: \"platform_a\""),
            "{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("- browser.read:"),
            "Alt+Shift+E must synthesize browser.read:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("auth_code: \"$.text\""),
            "Alt+Shift+E must emit save mapping:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("page_url: \"$.url\""),
            "Alt+Shift+U must synthesize URL save:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("- browser.switch_context:"),
            "interacting with reg after platform_a must emit browser.switch_context:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("text: \"${auth_code}\""),
            "downstream Fill matching extracted auth_code must correlate to ${{auth_code}}:\n{}",
            result.yaml
        );

        // Verify `--capture-network` JSONL exists, recorded multi-context entries, and stripped ALL credentials!
        assert!(
            result.captured_requests >= 2,
            "expected captured network requests >= 2, got {}",
            result.captured_requests
        );
        let net_raw = fs::read_to_string(&net_file).expect("read network jsonl");
        let _ = fs::remove_file(&net_file);
        assert!(
            net_raw.contains("\"context\":\"reg\"")
                && net_raw.contains("\"context\":\"platform_a\""),
            "network JSONL must tag both contexts:\n{net_raw}"
        );
        assert!(
            !net_raw.contains("super-secret-hdr")
                && !net_raw.contains("api-key-99")
                && !net_raw.contains("secret_cookie_val")
                && !net_raw.contains("another_secret"),
            "credential headers leaked into network capture JSONL:\n{net_raw}"
        );

        // Replay the recorded multi-context YAML through the real zero-token `da` runner!
        let parsed = case::parse(&result.yaml).expect("parse recorded multi-ctx yaml");
        let loaded = LoadedCase::new(PathBuf::from("recorded-multi-ctx.yaml"), parsed);
        let mut reg = Registry::new();
        crate::drivers::register(&mut reg).expect("register drivers");
        let mut secrets = Secrets::new();
        let preflight_errors = runner::preflight(std::slice::from_ref(&loaded), &reg, &mut secrets);
        assert!(
            preflight_errors.is_empty(),
            "multi-context recorded YAML failed preflight: {preflight_errors:?}\nyaml:\n{}",
            result.yaml
        );

        let bus = EventBus::new();
        let filters = Filters::default();
        let outcome = runner::run(
            std::slice::from_ref(&loaded),
            &reg,
            &bus,
            None,
            &filters,
            &mut secrets,
            1,
        );

        stop_server.store(true, Ordering::SeqCst);
        let _ = launched.shutdown();

        match outcome {
            RunOutcome::Completed(report) => {
                let summary = report.summary();
                assert_eq!(
                    summary.cases_passed, 1,
                    "replayed multi-context YAML must pass 100%:\nreport: {report:#?}\nyaml:\n{}",
                    result.yaml
                );
                assert_eq!(summary.cases_failed, 0);
                assert_eq!(summary.cases_errored, 0);
            }
            other => panic!("expected Completed replay outcome, got: {other:?}"),
        }

        let recorded_api_codes = saved_codes.lock().expect("lock saved_codes");
        assert!(
            recorded_api_codes
                .iter()
                .filter(|c| c.as_str() == "AUTH-LIVE-2026")
                .count()
                >= 2,
            "expected AUTH-LIVE-2026 submitted both during live recording and zero-token replay: {recorded_api_codes:?}"
        );
    }

    #[test]
    fn live_cdp_records_popup_switch_tab_and_copy_to_paste_correlation_and_replays() {
        let _guard = live_cdp_record_guard();
        let launched = match Launched::launch_with_mode_and_profile(
            true,
            800,
            600,
            Deadline::after(resolve_launch_timeout()),
            false,
            None,
        ) {
            Ok(browser) => browser,
            Err(err) => {
                if std::env::var("DA_TEST_BROWSER").as_deref() == Ok("1") {
                    panic!("Chrome launch failed under DA_TEST_BROWSER=1: {err}");
                }
                return;
            }
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind popup test server");
        let port = listener.local_addr().expect("port").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let submitted = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop_server = Arc::new(AtomicBool::new(false));
        let subs_clone = Arc::clone(&submitted);
        let stop_clone = Arc::clone(&stop_server);

        thread::spawn(move || {
            let main_html = r#"<!doctype html><html><head><title>Main Page</title></head><body>
<button id="open-popup" data-testid="open-popup" type="button" style="position:fixed;left:20px;top:20px;width:140px;height:36px;" onclick="window.open('/popup', '_blank');">Open Popup</button>
<input id="paste-in" data-testid="paste-in" type="text" style="position:fixed;left:20px;top:75px;width:260px;height:32px;" />
<button id="go-btn" data-testid="go-btn" type="button" style="position:fixed;left:20px;top:125px;width:140px;height:36px;" onclick="fetch('/submit?val=' + encodeURIComponent(document.getElementById('paste-in').value)).then(() => { document.getElementById('done-main').style.display = 'block'; });">Go</button>
<button id="done-main" data-testid="done-main" type="button" style="display:none;position:fixed;left:20px;top:175px;width:140px;height:36px;">Done</button>
</body></html>"#;
            let popup_html = r#"<!doctype html><html><head><title>Auth Popup</title></head><body>
<input id="copy-src" data-testid="copy-src" type="text" value="COPY-TOKEN-8844" style="position:fixed;left:20px;top:20px;width:240px;height:32px;" />
</body></html>"#;

            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let subs_conn = Arc::clone(&subs_clone);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let Ok(cloned) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = io::BufReader::new(cloned);
                            let mut req_line = String::new();
                            match reader.read_line(&mut req_line) {
                                Ok(n) if n > 0 && !req_line.trim().is_empty() => {}
                                _ => return,
                            }
                            loop {
                                let mut hdr = String::new();
                                match reader.read_line(&mut hdr) {
                                    Ok(0) => break,
                                    Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                                    Ok(_) => {}
                                    Err(_) => break,
                                }
                            }
                            let Some(path) = req_line.split_whitespace().nth(1) else {
                                return;
                            };
                            let (status, body, ctype) = if path.starts_with("/popup") {
                                ("200 OK", popup_html, "text/html; charset=utf-8")
                            } else if path.starts_with("/submit") {
                                if let Some(val) = path.split("val=").nth(1)
                                    && let Ok(mut guard) = subs_conn.lock()
                                {
                                    guard.push(val.to_string());
                                }
                                ("200 OK", r#"{"ok":true}"#, "application/json")
                            } else if path.starts_with("/main") {
                                ("200 OK", main_html, "text/html; charset=utf-8")
                            } else {
                                ("404 Not Found", "", "text/plain")
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let endpoint = format!("http://127.0.0.1:{}", launched.port());
        let ws_url = launched.websocket_url().to_string();
        let main_url = format!("http://127.0.0.1:{port}/main");

        let rec_opts = BrowserRecordOptions {
            url: main_url.clone(),
            connect: Some(endpoint),
            case_name: Some("Live Popup Copy Paste".to_string()),
            headless: true,
            max_events: Some(7),
            timeout_ms: Some(15_000),
            quiet: true,
            ..Default::default()
        };
        let handle = thread::spawn(move || record_browser(&rec_opts));

        let mut driver = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(10)))
            .expect("driver connect");
        let main_sid = wait_for_recorder_ready(&mut driver, "/main", "#open-popup");

        // 1. Click Open Popup -> spawns opener-owned `/popup` tab.
        dispatch_trusted_click(&mut driver, &main_sid, 70.0, 36.0);
        let popup_sid = wait_for_recorder_ready(&mut driver, "/popup", "#copy-src");

        // 2. Click #copy-src inside popup, select its full value, and fire a real trusted Copy command!
        dispatch_trusted_click(&mut driver, &popup_sid, 80.0, 36.0);
        driver
            .call(
                "Runtime.evaluate",
                json!({ "expression": "document.getElementById('copy-src').select()" }),
                Some(&popup_sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("select copy-src");
        driver
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "rawKeyDown",
                    "modifiers": 2,
                    "key": "c",
                    "code": "KeyC",
                    "windowsVirtualKeyCode": 67,
                    "commands": ["copy"]
                }),
                Some(&popup_sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("trusted copy keyDown");
        driver
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "modifiers": 2,
                    "key": "c",
                    "code": "KeyC",
                    "windowsVirtualKeyCode": 67
                }),
                Some(&popup_sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("trusted copy keyUp");

        // 3. Back on `/main` tab: click #paste-in, insert the copied string, click Go, then click Done.
        dispatch_trusted_click(&mut driver, &main_sid, 80.0, 90.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "COPY-TOKEN-8844" }),
                Some(&main_sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insert copied text");
        dispatch_trusted_click(&mut driver, &main_sid, 70.0, 140.0);
        let wait_done = Instant::now();
        while wait_done.elapsed() < Duration::from_secs(5) {
            let ready = driver
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": "document.getElementById('done-main').style.display === 'block'",
                        "returnByValue": true
                    }),
                    Some(&main_sid),
                    Deadline::after(Duration::from_secs(2)),
                )
                .ok()
                .and_then(|v| v.pointer("/result/value").and_then(Value::as_bool))
                .unwrap_or(false);
            if ready {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        dispatch_trusted_click(&mut driver, &main_sid, 70.0, 190.0);

        let result = handle
            .join()
            .expect("recorder thread")
            .expect("popup copy-paste record_browser should succeed");

        assert!(
            result.yaml.contains("- browser.switch_tab:"),
            "popup tab interaction must synthesize browser.switch_tab:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("url_contains: \"/popup\""),
            "popup switch_tab must target /popup:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("- browser.read:") && result.yaml.contains("copy_src: \"$.text\""),
            "copied value pasted downstream must promote into browser.read + save:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("text: \"${copy_src}\""),
            "pasted input must reference ${{copy_src}}:\n{}",
            result.yaml
        );
        assert!(
            !result.yaml.contains("COPY-TOKEN-8844"),
            "copied literal must be replaced by ${{copy_src}}:\n{}",
            result.yaml
        );

        // Replay zero-token on real headless Chrome!
        let parsed = case::parse(&result.yaml).expect("parse popup copy-paste yaml");
        let loaded = LoadedCase::new(PathBuf::from("recorded-popup-copy.yaml"), parsed);
        let mut reg = Registry::new();
        crate::drivers::register(&mut reg).expect("register drivers");
        let mut secrets = Secrets::new();
        let preflight_errors = runner::preflight(std::slice::from_ref(&loaded), &reg, &mut secrets);
        assert!(
            preflight_errors.is_empty(),
            "popup copy-paste YAML failed preflight: {preflight_errors:?}\nyaml:\n{}",
            result.yaml
        );

        let bus = EventBus::new();
        let filters = Filters::default();
        let outcome = runner::run(
            std::slice::from_ref(&loaded),
            &reg,
            &bus,
            None,
            &filters,
            &mut secrets,
            1,
        );

        stop_server.store(true, Ordering::SeqCst);
        let _ = launched.shutdown();

        match outcome {
            RunOutcome::Completed(report) => {
                let summary = report.summary();
                assert_eq!(
                    summary.cases_passed, 1,
                    "replayed popup copy-paste YAML must pass 100%:\nreport: {report:#?}\nyaml:\n{}",
                    result.yaml
                );
            }
            other => panic!("expected Completed replay outcome, got: {other:?}"),
        }

        let vals = submitted.lock().expect("lock submitted");
        assert!(
            vals.iter()
                .filter(|v| v.as_str() == "COPY-TOKEN-8844")
                .count()
                >= 2,
            "expected COPY-TOKEN-8844 submitted during both live recording and zero-token replay: {vals:?}"
        );
    }

    #[test]
    fn network_capture_redacts_large_json_multiline_bodies_userinfo_and_url_fragments() {
        let secrets = Secrets::new();

        // 1. Valid JSON POST body > 4096 bytes with sensitive keys both early and after byte 4096.
        // Key names (`email`, `password` before `z_blob`, `z_nested`) preserve ordering under both
        // `serde_json` `BTreeMap` (browser-only build) and `IndexMap` (`preserve_order`) modes.
        let padding = "x".repeat(5000);
        let large_json = format!(
            r#"{{"email":"alice@example.com","password":"EarlySecret!1","z_blob":"{padding}","z_nested":{{"refresh_token":"LateSecret!2"}}}}"#
        );
        assert!(large_json.len() > MAX_CAPTURED_POST_DATA_BYTES);
        let mut large_entry = CapturedNetworkEntry {
            timestamp_ms: 1,
            context: "reg".to_string(),
            target_id: "t-1".to_string(),
            method: "POST".to_string(),
            url: "https://alice:UserPass!9@api.example/cb?state=ok&token=QueryTok99#access_token=FragTok88&ok=1".to_string(),
            resource_type: Some("Fetch".to_string()),
            status: Some(200),
            mime_type: Some("application/json".to_string()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            post_data: Some(large_json),
        };
        sanitize_network_entry(&mut large_entry, &secrets);
        assert!(
            !large_entry.url.contains("UserPass!9")
                && !large_entry.url.contains("alice:")
                && large_entry.url.starts_with("https://***@api.example/cb"),
            "URL userinfo must be stripped: {}",
            large_entry.url
        );
        assert!(
            !large_entry.url.contains("QueryTok99")
                && large_entry.url.contains("token=***")
                && large_entry.url.contains("state=ok"),
            "URL query secret must be redacted: {}",
            large_entry.url
        );
        assert!(
            !large_entry.url.contains("FragTok88")
                && large_entry.url.contains("#access_token=***&ok=1"),
            "URL fragment secret must be redacted: {}",
            large_entry.url
        );
        let body = large_entry.post_data.as_deref().unwrap_or("");
        assert!(
            !body.contains("EarlySecret!1") && !body.contains("LateSecret!2"),
            "large JSON body leaked plaintext secret: {body}"
        );
        assert!(body.contains("\"password\":\"***\""), "{body}");
        assert!(body.contains("alice@example.com"), "{body}");
        assert!(body.ends_with("...[truncated]"), "{body}");

        // 2. Unparseable / CDP-truncated JSON body must fail closed.
        let truncated_json = r#"{"password":"TruncatedSecret!3","blob":"unterminated"#;
        let mut bad_json_entry = CapturedNetworkEntry {
            timestamp_ms: 2,
            context: "reg".to_string(),
            target_id: "t-1".to_string(),
            method: "POST".to_string(),
            url: "https://app.example/#/callback?id_token=JwtSecret77&step=done".to_string(),
            resource_type: Some("Fetch".to_string()),
            status: Some(200),
            mime_type: Some("application/json".to_string()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            post_data: Some(truncated_json.to_string()),
        };
        sanitize_network_entry(&mut bad_json_entry, &secrets);
        assert!(
            !bad_json_entry.url.contains("JwtSecret77")
                && bad_json_entry
                    .url
                    .contains("#/callback?id_token=***&step=done"),
            "SPA hash-route query secret must be redacted: {}",
            bad_json_entry.url
        );
        assert_eq!(
            bad_json_entry.post_data.as_deref(),
            Some("[unparseable json body omitted]")
        );

        // 3. Multiline `text/plain` `key=value` body and bare OAuth2 fragment without `?`.
        let mut multiline_entry = CapturedNetworkEntry {
            timestamp_ms: 3,
            context: "reg".to_string(),
            target_id: "t-1".to_string(),
            method: "POST".to_string(),
            url: "https://app.example/cb#access_token=BareFragSecret&state=42".to_string(),
            resource_type: Some("XHR".to_string()),
            status: Some(200),
            mime_type: Some("text/plain".to_string()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            post_data: Some(
                "username=alice\r\npassword=Sec&Ret123\r\ncardCvv=789\r\nnote=ok".to_string(),
            ),
        };
        sanitize_network_entry(&mut multiline_entry, &secrets);
        assert!(
            !multiline_entry.url.contains("BareFragSecret")
                && multiline_entry.url.ends_with("#access_token=***&state=42"),
            "bare fragment secret must be redacted: {}",
            multiline_entry.url
        );
        let ml_body = multiline_entry.post_data.as_deref().unwrap_or("");
        assert!(
            !ml_body.contains("Sec") && !ml_body.contains("Ret123") && !ml_body.contains("789"),
            "multiline key=value body leaked secret: {ml_body}"
        );
        assert!(
            ml_body.contains("username=alice")
                && ml_body.contains("password=***")
                && ml_body.contains("cardCvv=***")
                && ml_body.contains("note=ok"),
            "{ml_body}"
        );
    }

    #[test]
    fn live_cdp_records_self_closing_popup_and_sensitive_read_without_leaks_and_replays() {
        let _guard = live_cdp_record_guard();
        let launched = match Launched::launch_with_mode_and_profile(
            true,
            800,
            600,
            Deadline::after(resolve_launch_timeout()),
            false,
            None,
        ) {
            Ok(browser) => browser,
            Err(err) => {
                if std::env::var("DA_TEST_BROWSER").as_deref() == Ok("1") {
                    panic!("Chrome launch failed under DA_TEST_BROWSER=1: {err}");
                }
                return;
            }
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind self-closing popup server");
        let port = listener.local_addr().expect("port").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let main_loads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let approvals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finished_codes = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop_server = Arc::new(AtomicBool::new(false));
        let loads_clone = Arc::clone(&main_loads);
        let approvals_clone = Arc::clone(&approvals);
        let codes_clone = Arc::clone(&finished_codes);
        let stop_clone = Arc::clone(&stop_server);

        thread::spawn(move || {
            let popup_html = r#"<!doctype html><html><head><title>Self Closing Popup</title></head><body>
<button id="approve-close" data-testid="approve-close" type="button" style="position:fixed;left:20px;top:20px;width:160px;height:36px;" onclick="var x=new XMLHttpRequest();x.open('GET','/approved',false);x.send();setTimeout(function(){window.close();},0);">Approve and Close</button>
</body></html>"#;

            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let loads_conn = Arc::clone(&loads_clone);
                        let approvals_conn = Arc::clone(&approvals_clone);
                        let codes_conn = Arc::clone(&codes_clone);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let Ok(cloned) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = io::BufReader::new(cloned);
                            let mut req_line = String::new();
                            match reader.read_line(&mut req_line) {
                                Ok(n) if n > 0 && !req_line.trim().is_empty() => {}
                                _ => return,
                            }
                            loop {
                                let mut hdr = String::new();
                                match reader.read_line(&mut hdr) {
                                    Ok(0) => break,
                                    Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                                    Ok(_) => {}
                                    Err(_) => break,
                                }
                            }
                            let Some(path) = req_line.split_whitespace().nth(1) else {
                                return;
                            };
                            let (status, body, ctype): (&str, String, &str) = if path
                                .starts_with("/popup")
                            {
                                ("200 OK", popup_html.to_string(), "text/html; charset=utf-8")
                            } else if path.starts_with("/approved") {
                                approvals_conn.fetch_add(1, Ordering::SeqCst);
                                ("200 OK", r#"{"ok":true}"#.to_string(), "application/json")
                            } else if path.starts_with("/finish") {
                                if let Some(code) = path.split("code=").nth(1)
                                    && let Ok(mut guard) = codes_conn.lock()
                                {
                                    guard.push(code.to_string());
                                }
                                ("200 OK", r#"{"ok":true}"#.to_string(), "application/json")
                            } else if path.starts_with("/main") {
                                let load_num = loads_conn.fetch_add(1, Ordering::SeqCst) + 1;
                                let dyn_code = format!("DYNAMIC-RUN-{load_num}");
                                let main_html = format!(
                                    r#"<!doctype html><html><head><title>Opener Main</title></head><body>
<span class="verify-code" style="position:fixed;left:20px;top:20px;width:220px;height:30px;display:block;background:#eef;">{dyn_code}</span>
<div id="auth-token" role="status" style="position:fixed;left:20px;top:60px;width:220px;height:30px;background:#fee;">TOK-SECRET-9988</div>
<div aria-label="Auth Token" style="position:fixed;left:20px;top:100px;width:220px;height:30px;background:#efe;">TOK-ARIA-7766</div>
<button id="open-popup" data-testid="open-popup" type="button" style="position:fixed;left:20px;top:145px;width:160px;height:36px;" onclick="window.open('/popup', '_blank');">Open Popup</button>
<input id="code-out" data-testid="code-out" type="text" style="position:fixed;left:20px;top:195px;width:220px;height:32px;" />
<button id="finish-main" data-testid="finish-main" type="button" style="position:fixed;left:20px;top:240px;width:160px;height:36px;" onclick="var x=new XMLHttpRequest();x.open('GET','/finish?code='+encodeURIComponent(document.getElementById('code-out').value),false);x.send();">Finish</button>
</body></html>"#
                                );
                                ("200 OK", main_html, "text/html; charset=utf-8")
                            } else {
                                ("404 Not Found", String::new(), "text/plain")
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let endpoint = format!("http://127.0.0.1:{}", launched.port());
        let ws_url = launched.websocket_url().to_string();
        let main_url = format!("http://127.0.0.1:{port}/main");

        let rec_opts = BrowserRecordOptions {
            url: main_url,
            connect: Some(endpoint),
            case_name: Some("Live Self Closing Popup And Safe Read".to_string()),
            headless: true,
            max_events: Some(8),
            timeout_ms: Some(15_000),
            quiet: true,
            ..Default::default()
        };
        let handle = thread::spawn(move || record_browser(&rec_opts));

        let mut driver = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(10)))
            .expect("driver connect");
        let main_sid = wait_for_recorder_ready(&mut driver, "/main", "#open-popup");

        // 1. Alt+Shift+E on dynamic `<span class="verify-code">DYNAMIC-RUN-1</span>` (event #1).
        dispatch_alt_shift_key(&mut driver, &main_sid, "E", "KeyE", 69);
        dispatch_trusted_click(&mut driver, &main_sid, 80.0, 35.0);
        // 2. Alt+Shift+E on sensitive `<div id="auth-token" role="status">` (event #2).
        dispatch_alt_shift_key(&mut driver, &main_sid, "E", "KeyE", 69);
        dispatch_trusted_click(&mut driver, &main_sid, 80.0, 75.0);
        // 3. Alt+Shift+E on sensitive `<div aria-label="Auth Token">` (event #3).
        dispatch_alt_shift_key(&mut driver, &main_sid, "E", "KeyE", 69);
        dispatch_trusted_click(&mut driver, &main_sid, 80.0, 115.0);
        // 4. Open popup tab (event #4).
        dispatch_trusted_click(&mut driver, &main_sid, 80.0, 162.0);
        let popup_sid = wait_for_recorder_ready(&mut driver, "/popup", "#approve-close");
        // 5. Click `#approve-close` inside popup -> calls `/approved` and `window.close()` (event #5).
        dispatch_trusted_click(&mut driver, &popup_sid, 80.0, 36.0);

        // Wait until the popup target is destroyed and recorder observes `Target.targetDestroyed`.
        let close_deadline = Instant::now();
        while close_deadline.elapsed() < Duration::from_secs(5) {
            let popup_still_open = driver
                .call(
                    "Target.getTargets",
                    json!({}),
                    None,
                    Deadline::after(Duration::from_secs(2)),
                )
                .ok()
                .and_then(|v| v.get("targetInfos").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .iter()
                .any(|info| {
                    info.get("url")
                        .and_then(Value::as_str)
                        .is_some_and(|u| u.contains("/popup"))
                });
            if !popup_still_open {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        thread::sleep(Duration::from_millis(120));

        // 6-8. Back on `/main` after popup self-closed: click `#code-out`, type dynamic code, click `#finish-main`.
        dispatch_trusted_click(&mut driver, &main_sid, 80.0, 210.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "DYNAMIC-RUN-1" }),
                Some(&main_sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insert dynamic code");
        dispatch_trusted_click(&mut driver, &main_sid, 80.0, 256.0);

        let result = handle
            .join()
            .expect("recorder thread")
            .expect("self-closing popup record_browser should succeed");

        assert!(
            !result.yaml.contains("TOK-SECRET-9988") && !result.yaml.contains("TOK-ARIA-7766"),
            "sensitive extracted element text leaked into recorded YAML:\n{}",
            result.yaml
        );
        assert!(
            !result.yaml.contains("DYNAMIC-RUN-1"),
            "dynamic live innerText must not be baked into browser.read locator or literal paste:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("css: \"#auth-token\""),
            "sensitive #auth-token with role=status must use #auth-token CSS:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("url_contains: \"/popup\"")
                && result.yaml.contains("url_contains: \"/main\""),
            "closing active popup must emit browser.switch_tab to /popup AND back to /main:\n{}",
            result.yaml
        );

        // Zero-token replay on real headless Chrome — `/main` now serves `DYNAMIC-RUN-2`!
        let parsed = case::parse(&result.yaml).expect("parse self-closing popup yaml");
        let loaded = LoadedCase::new(PathBuf::from("recorded-self-closing-popup.yaml"), parsed);
        let mut reg = Registry::new();
        crate::drivers::register(&mut reg).expect("register drivers");
        let mut secrets = Secrets::new();
        let preflight_errors = runner::preflight(std::slice::from_ref(&loaded), &reg, &mut secrets);
        assert!(
            preflight_errors.is_empty(),
            "self-closing popup YAML failed preflight: {preflight_errors:?}\nyaml:\n{}",
            result.yaml
        );

        let bus = EventBus::new();
        let filters = Filters::default();
        let outcome = runner::run(
            std::slice::from_ref(&loaded),
            &reg,
            &bus,
            None,
            &filters,
            &mut secrets,
            1,
        );

        stop_server.store(true, Ordering::SeqCst);
        let _ = launched.shutdown();

        match outcome {
            RunOutcome::Completed(report) => {
                let summary = report.summary();
                assert_eq!(
                    summary.cases_passed, 1,
                    "replayed self-closing popup YAML must pass 100%:\nreport: {report:#?}\nyaml:\n{}",
                    result.yaml
                );
                assert_eq!(summary.cases_failed, 0);
                assert_eq!(summary.cases_errored, 0);
            }
            other => panic!("expected Completed replay outcome, got: {other:?}"),
        }

        assert!(
            approvals.load(Ordering::SeqCst) >= 2,
            "expected /approved during both recording and replay, got {}",
            approvals.load(Ordering::SeqCst)
        );
        let codes = finished_codes.lock().expect("lock finished_codes");
        assert!(
            codes.iter().any(|c| c == "DYNAMIC-RUN-1")
                && codes.iter().any(|c| c == "DYNAMIC-RUN-2"),
            "expected DYNAMIC-RUN-1 (record) and DYNAMIC-RUN-2 (dynamic replay) in /finish requests: {codes:?}"
        );
    }

    #[test]
    fn hud_control_messages_and_script_injection_config() {
        assert!(matches!(
            parse_js_message(r#"{"kind":"control","action":"pause"}"#),
            Some(ParsedJsMessage::Control(HudControlAction::Pause))
        ));
        assert!(matches!(
            parse_js_message(r#"{"kind":"control","action":"resume"}"#),
            Some(ParsedJsMessage::Control(HudControlAction::Resume))
        ));
        assert!(matches!(
            parse_js_message(r#"{"kind":"control","action":"stop"}"#),
            Some(ParsedJsMessage::Control(HudControlAction::Stop))
        ));
        assert!(parse_js_message(r#"{"kind":"control","action":"unknown"}"#).is_none());

        let script = build_recorder_script("reg", true, true, false);
        assert!(script.contains("\"enabled\":true"));
        assert!(script.contains("\"label\":\"reg\""));
        assert!(script.contains("\"incognito\":true"));
        assert!(script.contains("attachShadow({ mode: 'closed' })"));
    }

    #[test]
    fn live_cdp_closed_shadow_hud_ignores_hud_clicks_pauses_and_stops_via_hud_button() {
        let launched = match Launched::launch_with_mode_and_profile(
            true,
            900,
            640,
            Deadline::after(resolve_launch_timeout()),
            false,
            None,
        ) {
            Ok(browser) => browser,
            Err(err) => {
                if std::env::var("DA_TEST_BROWSER").as_deref() == Ok("1") {
                    panic!("Chrome launch failed under DA_TEST_BROWSER=1: {err}");
                }
                return;
            }
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind hud test server");
        let port = listener.local_addr().expect("port").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_server);
        thread::spawn(move || {
            let html = r#"<!doctype html><html><body>
<button id="real-btn" data-testid="real-btn" type="button" style="position:fixed;left:20px;top:20px;width:140px;height:36px;">Real Click</button>
<button id="paused-btn" data-testid="paused-btn" type="button" style="position:fixed;left:20px;top:80px;width:140px;height:36px;">Paused Click</button>
</body></html>"#;
            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = stream.read(&mut buf);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                            html.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let endpoint = format!("http://127.0.0.1:{}", launched.port());
        let ws_url = launched.websocket_url().to_string();
        let page_url = format!("http://127.0.0.1:{port}/hud");
        let stop_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = Arc::new(AtomicBool::new(false));
        let saw_real_click = Arc::new(AtomicBool::new(false));
        let saw_paused_state = Arc::new(AtomicBool::new(false));

        let rec_stop = Arc::clone(&stop_flag);
        let rec_paused = Arc::clone(&paused_flag);
        let cb_real_click = Arc::clone(&saw_real_click);
        let cb_paused = Arc::clone(&saw_paused_state);
        let rec_endpoint = endpoint.clone();
        let rec_url = page_url.clone();
        let rec_handle = thread::spawn(move || {
            let opts = BrowserRecordOptions {
                url: rec_url,
                connect: Some(rec_endpoint),
                headless: true,
                show_hud: Some(true),
                keep_open: true,
                timeout_ms: Some(20_000),
                quiet: true,
                ..BrowserRecordOptions::default()
            };
            record_browser_controlled(
                &opts,
                Some(BrowserRecordControl {
                    stop_flag: rec_stop,
                    paused_flag: rec_paused,
                    on_update: Some(Arc::new(move |u| match u {
                        LiveRecordUpdate::Step { summary, .. } if summary.contains("real-btn") => {
                            cb_real_click.store(true, Ordering::SeqCst);
                        }
                        LiveRecordUpdate::State { paused: true, .. } => {
                            cb_paused.store(true, Ordering::SeqCst);
                        }
                        _ => {}
                    })),
                    disable_stdin_stop: true,
                    ..BrowserRecordControl::default()
                }),
            )
        });

        // Attach a test driver CDP client to inspect Closed Shadow DOM and send real trusted mouse clicks.
        let driver_dl = Deadline::after(Duration::from_secs(15));
        let mut driver = Connection::connect(&ws_url, driver_dl).expect("connect driver cdp");
        let mut page_sid = None;
        let find_start = Instant::now();
        while find_start.elapsed() < Duration::from_secs(10) {
            if let Ok(targets) = driver.call("Target.getTargets", json!({}), None, driver_dl)
                && let Some(arr) = targets.get("targetInfos").and_then(Value::as_array)
                && let Some(tid) = arr.iter().find_map(|t| {
                    let url = t.get("url").and_then(Value::as_str).unwrap_or("");
                    if url.contains("/hud") {
                        t.get("targetId")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    } else {
                        None
                    }
                })
                && let Ok(att) = driver.call(
                    "Target.attachToTarget",
                    json!({ "targetId": tid, "flatten": true }),
                    None,
                    driver_dl,
                )
                && let Some(sid) = att.get("sessionId").and_then(Value::as_str)
            {
                page_sid = Some(sid.to_string());
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let sid = page_sid.expect("find recorded /hud page target");

        // Wait for Closed Shadow DOM HUD host to mount and read its bounding rect.
        let mut hud_rect: Option<(f64, f64, f64, f64)> = None;
        let wait_hud = Instant::now();
        while wait_hud.elapsed() < Duration::from_secs(5) {
            if let Ok(eval) = driver.call(
                "Runtime.evaluate",
                json!({
                    "expression": "(function(){ var h = document.getElementById('__da_record_hud_host'); if (!h) return null; var r = h.getBoundingClientRect(); return { closed: h.shadowRoot === null, left: r.left, top: r.top, right: r.right, bottom: r.bottom, width: r.width, height: r.height }; })()",
                    "returnByValue": true
                }),
                Some(&sid),
                driver_dl,
            ) && let Some(val) = eval.pointer("/result/value").filter(|v| v.is_object())
            {
                assert_eq!(
                    val["closed"], true,
                    "HUD must use Closed Shadow DOM (shadowRoot === null)"
                );
                let left = val["left"].as_f64().unwrap_or(0.0);
                let top = val["top"].as_f64().unwrap_or(0.0);
                let right = val["right"].as_f64().unwrap_or(0.0);
                let bottom = val["bottom"].as_f64().unwrap_or(0.0);
                if right > left && bottom > top {
                    hud_rect = Some((left, top, right, bottom));
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        let (h_left, h_top, _h_right, h_bottom) =
            hud_rect.expect("HUD host mounted with non-zero rect");
        let mid_y = (h_top + h_bottom) / 2.0;

        let click_at = |conn: &mut Connection, x: f64, y: f64| {
            let dl = Deadline::after(Duration::from_secs(5));
            let _ = conn.call(
                "Input.dispatchMouseEvent",
                json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
                Some(&sid),
                dl,
            );
            let _ = conn.call(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
                Some(&sid),
                dl,
            );
        };

        // 1. Click HUD drag/label area (left side of HUD pill): MUST record ZERO steps!
        click_at(&mut driver, h_left + 16.0, mid_y);
        thread::sleep(Duration::from_millis(80));

        // 2. Click real page button `#real-btn`: MUST be recorded! Wait deterministically
        //    for the recorder loop to observe the step before flipping pause (prevents
        //    timing races under parallel multi-Chrome test execution).
        click_at(&mut driver, 80.0, 38.0);
        let click_wait = Instant::now();
        while !saw_real_click.load(Ordering::SeqCst)
            && click_wait.elapsed() < Duration::from_secs(3)
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_real_click.load(Ordering::SeqCst),
            "recorder loop did not observe real-btn click within 3s"
        );

        // 3. Pause recording, wait for pause broadcast, and click `#paused-btn`: MUST NOT be recorded!
        paused_flag.store(true, Ordering::SeqCst);
        let pause_wait = Instant::now();
        while !saw_paused_state.load(Ordering::SeqCst)
            && pause_wait.elapsed() < Duration::from_secs(3)
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_paused_state.load(Ordering::SeqCst),
            "recorder loop did not broadcast paused state within 3s"
        );
        click_at(&mut driver, 80.0, 98.0);
        thread::sleep(Duration::from_millis(100));

        // 4. Navigate to `/hud-next` while paused: HUD MUST remain paused on the new document
        //    and clicking `#paused-btn` after navigation MUST STILL be ignored!
        let next_url = format!("http://127.0.0.1:{port}/hud-next");
        let _ = driver.call(
            "Page.navigate",
            json!({ "url": next_url }),
            Some(&sid),
            Deadline::after(Duration::from_secs(5)),
        );
        let mut nav_hud_rect: Option<(f64, f64, f64, f64)> = None;
        let nav_wait = Instant::now();
        while nav_wait.elapsed() < Duration::from_secs(5) {
            if let Ok(eval) = driver.call(
                "Runtime.evaluate",
                json!({
                    "expression": "(function(){ if (!location.pathname.includes('/hud-next')) return null; var h = document.getElementById('__da_record_hud_host'); if (!h) return null; var r = h.getBoundingClientRect(); return { paused: Boolean(window.__da_record_paused), closed: h.shadowRoot === null, left: r.left, top: r.top, right: r.right, bottom: r.bottom }; })()",
                    "returnByValue": true
                }),
                Some(&sid),
                Deadline::after(Duration::from_secs(2)),
            ) && let Some(val) = eval.pointer("/result/value").filter(|v| v.is_object())
            {
                assert_eq!(
                    val["closed"], true,
                    "HUD after navigation must still use Closed Shadow DOM"
                );
                assert_eq!(
                    val["paused"], true,
                    "HUD pause state must persist across page navigation while paused"
                );
                let left = val["left"].as_f64().unwrap_or(0.0);
                let top = val["top"].as_f64().unwrap_or(0.0);
                let right = val["right"].as_f64().unwrap_or(0.0);
                let bottom = val["bottom"].as_f64().unwrap_or(0.0);
                if right > left && bottom > top {
                    nav_hud_rect = Some((left, top, right, bottom));
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        let (_nh_left, nh_top, nh_right, nh_bottom) =
            nav_hud_rect.expect("HUD re-mounted in paused state on /hud-next");
        let nh_mid_y = (nh_top + nh_bottom) / 2.0;
        click_at(&mut driver, 80.0, 98.0);
        thread::sleep(Duration::from_millis(100));

        // 5. Click HUD right-end Stop button (`结束`) on `/hud-next`: MUST stop recording cleanly with ZERO HUD/paused/nav steps!
        click_at(&mut driver, nh_right - 26.0, nh_mid_y);

        let recorded = rec_handle
            .join()
            .expect("join recorder thread")
            .expect("record_browser_controlled ok");
        stop_server.store(true, Ordering::SeqCst);
        let _ = launched.shutdown();

        assert!(
            recorded.yaml.contains("testid: \"real-btn\""),
            "expected real-btn click recorded:\n{}",
            recorded.yaml
        );
        assert_eq!(
            recorded.step_count, 2,
            "expected exactly 2 steps (open + real-btn click), zero HUD or paused steps:\n{}",
            recorded.yaml
        );
        assert!(
            !recorded.yaml.contains("paused-btn"),
            "click while paused must NOT be recorded:\n{}",
            recorded.yaml
        );
        assert!(
            !recorded.yaml.contains("__da_record_hud_host"),
            "HUD click must NEVER leak into YAML:\n{}",
            recorded.yaml
        );
    }
}
