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
    RecordResult, RecordedEvent, RecordedLocator, synthesize_recording, write_yaml_output,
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
    var nameAttr = el.getAttribute('name');
    if (nameAttr) {
      var byName = tag + '[name="' + String(nameAttr).replace(/"/g, '\\"') + '"]';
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
    var testid = norm(el.getAttribute('data-testid') || el.getAttribute('data-test-id') || el.getAttribute('data-test') || '');
    var role = inferredRole(el, tag);
    var ariaName = norm(el.getAttribute('aria-label') || '');
    var lbl = labelFor(el);
    var isForm = tag === 'input' || tag === 'textarea' || tag === 'select';
    var txt = isForm ? '' : norm(el.innerText || el.textContent || '');
    if (txt.length > 80) txt = '';
    var accName = ariaName || lbl || (isForm ? norm(el.getAttribute('placeholder') || el.getAttribute('value') || '') : txt);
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
  var isSensitiveInput = function (el) {
    var ty = String(el.type || '').toLowerCase();
    if (ty === 'password') return true;
    var ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
    if (ac.indexOf('password') >= 0 || ac.indexOf('one-time-code') >= 0 || ac.indexOf('cc-') >= 0) return true;
    var hint = (String(el.name || '') + ' ' + String(el.id || '') + ' ' + String(el.getAttribute('aria-label') || '')).toLowerCase();
    return /password|passwd|passcode|secret|otp|token|cvv/.test(hint);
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
                        events.push(RecordedEvent::Navigate {
                            url: nav_url.to_string(),
                        });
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

    if !owns_browser {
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

    fn start_test_form_server() -> (String, Arc<Mutex<Vec<String>>>, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let submissions = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let subs_clone = Arc::clone(&submissions);
        let stop_clone = Arc::clone(&stop);

        thread::spawn(move || {
            let html = r#"<!doctype html><html><body>
<form id="f" onsubmit="event.preventDefault(); fetch('/submit?u=' + encodeURIComponent(document.getElementById('user').value) + '&p=' + encodeURIComponent(document.getElementById('pass').value)).then(() => { document.getElementById('status').textContent = 'OK'; });">
  <input id="user" data-testid="user-input" type="text" style="position:fixed;left:20px;top:20px;width:200px;height:32px;" />
  <input id="pass" name="login_secret" type="password" style="position:fixed;left:20px;top:70px;width:200px;height:32px;" />
  <button id="go" data-testid="submit-btn" type="submit" style="position:fixed;left:20px;top:120px;width:120px;height:36px;">Submit</button>
</form>
<div id="status">IDLE</div>
</body></html>"#;

            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut req_line = String::new();
                        {
                            let mut reader = io::BufReader::new(&stream);
                            let _ = reader.read_line(&mut req_line);
                        }
                        let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                        let (body, ctype) = if path.starts_with("/submit") {
                            if let Ok(mut guard) = subs_clone.lock() {
                                guard.push(path.to_string());
                            }
                            ("ok", "text/plain")
                        } else {
                            (html, "text/html; charset=utf-8")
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

        (
            format!("http://127.0.0.1:{}/form", addr.port()),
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

    #[test]
    fn live_cdp_records_trusted_interactions_and_masks_password() {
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
        let (form_url, submissions, stop_server) = start_test_form_server();

        let rec_opts = BrowserRecordOptions {
            url: form_url.clone(),
            case_name: Some("Live Recorded Login".to_string()),
            connect: Some(endpoint),
            headless: true,
            max_events: Some(5),
            timeout_ms: Some(15_000),
            quiet: true,
            ..Default::default()
        };
        let handle = thread::spawn(move || record_browser(&rec_opts));

        // Wait for the recorder's tab to open `/form` and have `__daRecorderInstalled === true`
        let mut driver = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(10)))
            .expect("driver connect");
        let mut tab_session: Option<String> = None;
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
                    if url.contains("/form") && !tid.is_empty() {
                        let att = driver
                            .call(
                                "Target.attachToTarget",
                                json!({ "targetId": tid, "flatten": true }),
                                None,
                                Deadline::after(Duration::from_secs(5)),
                            )
                            .expect("attach");
                        if let Some(sid) = att.get("sessionId").and_then(Value::as_str) {
                            let check = driver
                                .call(
                                    "Runtime.evaluate",
                                    json!({ "expression": "Boolean(window.__daRecorderInstalled)", "returnByValue": true }),
                                    Some(sid),
                                    Deadline::after(Duration::from_secs(5)),
                                )
                                .ok();
                            let ready = check
                                .and_then(|v| v.pointer("/result/value").and_then(Value::as_bool))
                                .unwrap_or(false);
                            if ready {
                                tab_session = Some(sid.to_string());
                                break;
                            }
                        }
                    }
                }
            }
            if tab_session.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        let sid = tab_session.expect("recorder tab should load /form with capture script");
        // 1. Click username input and type "alice" (2 trusted events: click + input)
        dispatch_trusted_click(&mut driver, &sid, 60.0, 36.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "alice" }),
                Some(&sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insertText user");
        // 2. Click password input and type "TopSecret!99" (2 trusted events: click + input)
        dispatch_trusted_click(&mut driver, &sid, 60.0, 86.0);
        driver
            .call(
                "Input.insertText",
                json!({ "text": "TopSecret!99" }),
                Some(&sid),
                Deadline::after(Duration::from_secs(5)),
            )
            .expect("insertText pass");
        // 3. Click Submit button (1 trusted event -> total 5 events -> recorder finishes!)
        dispatch_trusted_click(&mut driver, &sid, 60.0, 138.0);

        let result = handle
            .join()
            .expect("recorder thread")
            .expect("record_browser should succeed");

        stop_server.store(true, Ordering::SeqCst);
        let _ = launched.shutdown();

        assert!(result.yaml.contains("- browser.open:"));
        assert!(result.yaml.contains("testid: \"user-input\""));
        assert!(result.yaml.contains("text: \"alice\""));
        assert!(result.yaml.contains("${env:LOGIN_SECRET}"));
        assert!(
            !result.yaml.contains("TopSecret!99"),
            "plaintext password must never appear in YAML:\n{}",
            result.yaml
        );
        assert!(result.yaml.contains("testid: \"submit-btn\""));
        assert_eq!(result.required_env_vars, vec!["LOGIN_SECRET".to_string()]);
        assert_eq!(
            result.step_count, 4,
            "focus clicks should coalesce into 4 clean steps (open, type user, type password, click submit):\n{}",
            result.yaml
        );
        // Server received the live submission too
        let subs = submissions.lock().expect("subs lock");
        assert!(
            subs.iter().any(|s| s.contains("u=alice")),
            "expected live form submission, got {:?}",
            *subs
        );
    }
}
