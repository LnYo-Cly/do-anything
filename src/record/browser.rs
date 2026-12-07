//! Live CDP browser interaction recorder for `da record`.

use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::drivers::browser::cdp::{CdpError, Connection, Deadline};
use crate::drivers::browser::connect::{CONNECT_TIMEOUT, ConnectTarget};
use crate::drivers::browser::launch::Launched;

use super::{
    RecordResult, RecordedEvent, RecordedLocator, synthesize_recording, urls_canonically_equal,
    write_yaml_output,
};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const LAUNCH_TIMEOUT_ENV: &str = "DA_BROWSER_LAUNCH_TIMEOUT_MS";
const POLL_SLEEP: Duration = Duration::from_millis(25);
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;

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
    pub case_name: Option<String>,
    pub out_path: Option<PathBuf>,
    pub connect: Option<String>,
    pub profile: Option<String>,
    pub headless: bool,
    pub width: u32,
    pub height: u32,
    pub max_events: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub keep_open: bool,
    pub quiet: bool,
}

impl Default for BrowserRecordOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            case_name: None,
            out_path: None,
            connect: None,
            profile: None,
            headless: false,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            max_events: None,
            timeout_ms: None,
            keep_open: false,
            quiet: false,
        }
    }
}

#[derive(Debug, Deserialize)]
struct JsRecordedMessage {
    kind: String,
    #[serde(default)]
    locator: RecordedLocator,
    #[serde(default)]
    value: Option<String>,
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
}

/// Capture script injected via `Page.addScriptToEvaluateOnNewDocument` and
/// `Runtime.evaluate`. Uses `window.__da_record` (installed by `Runtime.addBinding`)
/// to report normalized interactive clicks, input fills, selects, and action keys.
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
  var extractLocator = function (el) {
    var tag = el.tagName ? el.tagName.toLowerCase() : 'div';
    var ty = tag === 'input' ? String(el.type || 'text').toLowerCase() : '';
    var testid = norm(el.getAttribute('data-testid') || '');
    var role = inferredRole(el, tag);
    var ariaName = norm(el.getAttribute('aria-label') || '');
    var lbl = labelFor(el);
    var isButtonInput = tag === 'input' && (ty === 'submit' || ty === 'button' || ty === 'reset');
    var isForm = (tag === 'input' && !isButtonInput) || tag === 'textarea' || tag === 'select';
    var txt = (tag === 'input' || tag === 'textarea' || tag === 'select') ? '' : norm(el.innerText || el.textContent || '');
    if (txt.length > 80) txt = '';
    var accName = ariaName || lbl || (isButtonInput ? norm(el.getAttribute('value') || '') : (isForm ? '' : txt));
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
  var sensitiveTokens = { pin: 1, otp: 1, cvv: 1, cvc: 1, pwd: 1 };
  var hasSensitiveToken = function (raw) {
    var spaced = String(raw || '').replace(/([a-z0-9])([A-Z])/g, '$1 $2').toLowerCase();
    var parts = spaced.split(/[^a-z0-9]+/);
    for (var i = 0; i < parts.length; i++) {
      if (parts[i] && sensitiveTokens[parts[i]]) return true;
    }
    return false;
  };
  var isSensitiveInput = function (el) {
    var ty = String(el.type || '').toLowerCase();
    if (ty === 'password') return true;
    var ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
    if (ac.indexOf('password') >= 0 || ac.indexOf('one-time-code') >= 0 || ac.indexOf('cc-') >= 0) return true;
    var hint = String(el.name || '') + ' ' + String(el.id || '') + ' ' + String(el.getAttribute('aria-label') || '') + ' ' + labelFor(el);
    if (/password|passwd|passcode|secret|token/i.test(hint)) return true;
    return hasSensitiveToken(hint);
  };
  var emit = function (payload) {
    try {
      if (typeof window.__da_record === 'function') {
        window.__da_record(JSON.stringify(payload));
      }
    } catch (e) {}
  };

  document.addEventListener('click', function (ev) {
    if (!ev.isTrusted) return;
    var el = nearestInteractive(ev.target);
    if (!el) return;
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
    var sens = isSensitiveInput(el);
    var hint = norm(el.getAttribute('name') || el.id || el.getAttribute('aria-label') || labelFor(el) || '');
    emit({
      kind: 'fill',
      locator: extractLocator(el),
      value: sens ? '' : (el.isContentEditable ? String(el.innerText || '') : String(el.value || '')),
      sensitive: sens,
      secret_hint: hint || null
    });
  }, true);

  document.addEventListener('change', function (ev) {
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

  document.addEventListener('keydown', function (ev) {
    if (!ev.isTrusted) return;
    if (ev.key === 'Enter' || ev.key === 'Escape') {
      var tag = ev.target && ev.target.tagName ? ev.target.tagName.toLowerCase() : '';
      if (ev.key === 'Enter' && (tag === 'button' || tag === 'a')) return;
      emit({ kind: 'press', key: ev.key });
    }
  }, true);
})();"#;

/// Launches or attaches to Chrome/Edge, records real DOM interactions over CDP,
/// and exports a coalesced, secret-safe, `da lint`-clean YAML case.
pub fn record_browser(options: &BrowserRecordOptions) -> Result<RecordResult, String> {
    if options.url.trim().is_empty() {
        return Err("`--url` is required for browser recording".to_string());
    }
    if options.connect.is_some() && options.profile.is_some() {
        return Err("`--connect` cannot be combined with `--profile`".to_string());
    }

    let launch_deadline = Deadline::after(resolve_launch_timeout());
    let mut launched: Option<Launched> = None;
    let ws_url = if let Some(connect_raw) = options.connect.as_deref() {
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
            options.profile.as_deref(),
        )?;
        let url = browser.websocket_url().to_string();
        launched = Some(browser);
        url
    };

    let outcome = record_browser_on_ws(&ws_url, options, launched.is_some());

    if let Some(browser) = launched
        && !options.keep_open
    {
        let _ = browser.shutdown();
    }

    outcome
}

fn record_browser_on_ws(
    ws_url: &str,
    options: &BrowserRecordOptions,
    owns_browser: bool,
) -> Result<RecordResult, String> {
    let setup_deadline = Deadline::after(Duration::from_secs(15));
    let mut conn = Connection::connect(ws_url, setup_deadline)
        .map_err(|err| format!("could not connect to Chrome DevTools WebSocket: {err}"))?;

    let created = conn
        .call(
            "Target.createTarget",
            json!({ "url": "about:blank" }),
            None,
            setup_deadline,
        )
        .map_err(|err| format!("Target.createTarget failed: {err}"))?;
    let target_id = created
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Target.createTarget returned no targetId".to_string())?
        .to_string();

    let attached = conn
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
            setup_deadline,
        )
        .map_err(|err| format!("Target.attachToTarget failed: {err}"))?;
    let session_id = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Target.attachToTarget returned no sessionId".to_string())?
        .to_string();

    conn.call("Page.enable", json!({}), Some(&session_id), setup_deadline)
        .map_err(|err| format!("Page.enable failed: {err}"))?;
    conn.call(
        "Runtime.enable",
        json!({}),
        Some(&session_id),
        setup_deadline,
    )
    .map_err(|err| format!("Runtime.enable failed: {err}"))?;
    let _ = conn.call(
        "Target.setDiscoverTargets",
        json!({ "discover": true }),
        None,
        setup_deadline,
    );
    conn.call(
        "Runtime.addBinding",
        json!({ "name": "__da_record" }),
        Some(&session_id),
        setup_deadline,
    )
    .map_err(|err| format!("Runtime.addBinding failed: {err}"))?;
    conn.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": RECORDER_JS }),
        Some(&session_id),
        setup_deadline,
    )
    .map_err(|err| format!("Page.addScriptToEvaluateOnNewDocument failed: {err}"))?;

    conn.call(
        "Page.navigate",
        json!({ "url": options.url }),
        Some(&session_id),
        setup_deadline,
    )
    .map_err(|err| format!("Page.navigate failed: {err}"))?;

    let _ = conn.call(
        "Runtime.evaluate",
        json!({ "expression": RECORDER_JS }),
        Some(&session_id),
        setup_deadline,
    );

    let mut events = vec![RecordedEvent::Open {
        url: options.url.clone(),
        connect: options.connect.clone(),
        profile: options.profile.clone(),
    }];

    if !options.quiet {
        let _ = writeln!(
            io::stderr(),
            "Recording browser at {}. Close the tab/browser or press Enter to finish...",
            options.url
        );
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    if options.max_events.is_none() && io::stdin().is_terminal() {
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
    let mut last_nav_url = options.url.clone();
    let mut awaiting_initial_nav = true;
    let mut last_user_action: Option<Instant> = None;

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

        match conn.poll_messages() {
            Ok(()) => {}
            Err(CdpError::Transport(_) | CdpError::Aborted { .. }) => break,
            Err(_) => {}
        }

        let messages = conn.take_messages();
        let mut target_closed = false;
        for msg in messages {
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let msg_session = msg.get("sessionId").and_then(Value::as_str);
            match method {
                "Runtime.bindingCalled" if msg_session == Some(session_id.as_str()) => {
                    let params = msg.get("params");
                    let name = params
                        .and_then(|p| p.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if name == "__da_record"
                        && let Some(payload_str) = params
                            .and_then(|p| p.get("payload"))
                            .and_then(Value::as_str)
                        && let Some(ev) = parse_js_event(payload_str)
                    {
                        if matches!(
                            ev,
                            RecordedEvent::Click { .. }
                                | RecordedEvent::Press { .. }
                                | RecordedEvent::Select { .. }
                        ) {
                            last_user_action = Some(Instant::now());
                        }
                        captured_interactions += 1;
                        if !options.quiet {
                            let _ = writeln!(
                                io::stderr(),
                                "  [{}] recorded {}",
                                captured_interactions,
                                describe_event(&ev)
                            );
                        }
                        events.push(ev);
                    }
                }
                "Page.frameNavigated" if msg_session == Some(session_id.as_str()) => {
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
                        if awaiting_initial_nav
                            && (urls_canonically_equal(&last_nav_url, nav_url)
                                || started.elapsed() < Duration::from_secs(3))
                        {
                            awaiting_initial_nav = false;
                            last_nav_url = nav_url.to_string();
                        } else if urls_canonically_equal(&last_nav_url, nav_url) {
                            // Ignore duplicate canonical navigations.
                        } else if last_user_action
                            .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
                        {
                            // Navigation resulted from a recorded click/submit/key press;
                            // emitting `browser.open` would abort POSTs or replay extra GETs.
                            last_nav_url = nav_url.to_string();
                        } else {
                            last_nav_url = nav_url.to_string();
                            events.push(RecordedEvent::Navigate {
                                url: nav_url.to_string(),
                            });
                        }
                    }
                }
                "Target.targetDestroyed" => {
                    let destroyed = msg
                        .get("params")
                        .and_then(|p| p.get("targetId"))
                        .and_then(Value::as_str);
                    if destroyed == Some(target_id.as_str()) {
                        target_closed = true;
                    }
                }
                "Target.detachedFromTarget" => {
                    let detached = msg
                        .get("params")
                        .and_then(|p| p.get("sessionId"))
                        .and_then(Value::as_str);
                    if detached == Some(session_id.as_str()) {
                        target_closed = true;
                    }
                }
                _ => {}
            }
        }
        if target_closed {
            break;
        }
        thread::sleep(POLL_SLEEP);
    }

    if !owns_browser && !options.keep_open {
        let close_deadline = Deadline::after(Duration::from_secs(2));
        let _ = conn.call(
            "Target.closeTarget",
            json!({ "targetId": target_id }),
            None,
            close_deadline,
        );
    }

    let default_name = options
        .out_path
        .as_deref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Recorded Browser Flow");
    let mut result = synthesize_recording(
        options.case_name.as_deref().unwrap_or(default_name),
        &events,
    )?;
    if let Some(dest) = options.out_path.as_deref() {
        write_yaml_output(dest, &result.yaml)?;
        result.output_path = Some(dest.to_path_buf());
    }
    Ok(result)
}

fn parse_js_event(payload: &str) -> Option<RecordedEvent> {
    let msg: JsRecordedMessage = serde_json::from_str(payload).ok()?;
    match msg.kind.as_str() {
        "click" => Some(RecordedEvent::Click {
            locator: msg.locator,
            tag: msg.tag,
            input_type: msg.input_type,
        }),
        "fill" => Some(RecordedEvent::Fill {
            locator: msg.locator,
            value: msg.value.unwrap_or_default(),
            sensitive: msg.sensitive,
            secret_hint: msg.secret_hint,
        }),
        "select" => Some(RecordedEvent::Select {
            locator: msg.locator,
            value: msg.value,
            label: msg.label,
        }),
        "press" => Some(RecordedEvent::Press {
            key: msg.key.unwrap_or_default(),
        }),
        _ => None,
    }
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
        _ => "event".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::Mutex;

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

    fn wait_for_recorder_ready(
        driver: &mut Connection,
        url_match: &str,
        require_element: &str,
    ) -> String {
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_secs(10) {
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
    fn live_cdp_records_trusted_interactions_masks_secrets_and_replays() {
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
}
