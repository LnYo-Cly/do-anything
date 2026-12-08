//! Reference external `--plugin` driver for arbitrary physical screens and
//! hardware devices exposed over a minimal HTTP screen/input bridge.
//!
//! Speaks `do-anything`'s newline-delimited stdio JSON-RPC 2.0 plugin protocol
//! and translates `device.*` steps into HTTP/1.1 requests against a local, LAN,
//! or tunneled device bridge (`DA_DEVICE_URL`, default `http://127.0.0.1:9100`,
//! optional Bearer auth via `DA_DEVICE_TOKEN` or per-step `token`).
//!
//! Uses only `std` and `serde_json` so it builds without extra crates on Linux,
//! macOS, and Windows without bloating the default `da` binary:
//!
//! ```sh
//! cargo build --release --bin da-plugin-http-device
//! da run --plugin target/release/da-plugin-http-device case.yaml
//! ```
//!
//! See `docs/http-device-protocol.md` for the HTTP bridge contract.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

const DEFAULT_DEVICE_URL: &str = "http://127.0.0.1:9100";
const DEVICE_URL_ENV: &str = "DA_DEVICE_URL";
const DEVICE_TOKEN_ENV: &str = "DA_DEVICE_TOKEN";
const DEVICE_TIMEOUT_ENV: &str = "DA_DEVICE_TIMEOUT_MS";
const SESSION_KIND: &str = "device";
const DEFAULT_HTTP_TIMEOUT_MS: u64 = 15_000;
const MAX_HTTP_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_SWIPE_DURATION_MS: u64 = 300;
const MAX_SWIPE_DURATION_MS: u64 = 60_000;
const MAX_TAP_DURATION_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 60_000;
const DEFAULT_WAIT_POLL_MS: u64 = 250;
const MIN_WAIT_POLL_MS: u64 = 50;
const MAX_WAIT_POLL_MS: u64 = 10_000;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone)]
struct DeviceSessionState {
    url: String,
    token: Option<String>,
    viewport: Option<(u32, u32)>,
    timeout_ms: u64,
}

impl DeviceSessionState {
    fn new(url: String, token: Option<String>, timeout_ms: u64) -> Self {
        Self {
            url,
            token,
            viewport: None,
            timeout_ms,
        }
    }

    /// Serializes non-secret session state for `da session` persistence.
    ///
    /// Never writes `token` to disk; reattached sessions inherit `DA_DEVICE_TOKEN`
    /// or per-step `${env:...}` overrides.
    fn to_handle(&self) -> Value {
        json!({
            "url": self.url,
            "viewport": self.viewport.map(|(w, h)| json!([w, h])),
            "timeout_ms": self.timeout_ms,
        })
    }

    fn from_handle(handle: &Value) -> Self {
        let url = handle
            .get("url")
            .and_then(Value::as_str)
            .map(normalize_url)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(default_device_url);
        let timeout_ms = handle
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| (1..=MAX_HTTP_TIMEOUT_MS).contains(&ms))
            .unwrap_or_else(default_timeout_ms);
        let mut state = Self::new(url, default_device_token(), timeout_ms);
        if let Some(arr) = handle.get("viewport").and_then(Value::as_array)
            && arr.len() == 2
            && let (Some(w), Some(h)) = (arr[0].as_u64(), arr[1].as_u64())
            && let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h))
            && w > 0
            && h > 0
        {
            state.viewport = Some((w, h));
        }
        state
    }

    fn apply_overrides(&mut self, args: &Map<String, Value>) {
        if let Some(url) = args
            .get("url")
            .and_then(Value::as_str)
            .map(normalize_url)
            .filter(|v| !v.is_empty())
        {
            self.url = url;
        }
        if let Some(token) = args
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            self.token = Some(token.to_string());
        }
        if let Some(ms) = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| (1..=MAX_HTTP_TIMEOUT_MS).contains(&ms))
        {
            self.timeout_ms = ms;
        }
    }

    fn effective_timeout(&self, args: &Map<String, Value>) -> Duration {
        let ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| (1..=MAX_HTTP_TIMEOUT_MS).contains(&ms))
            .unwrap_or(self.timeout_ms);
        Duration::from_millis(ms)
    }

    fn update_viewport_from_health(&mut self, health: &Value) {
        if let (Some(w), Some(h)) = (
            health.get("width").and_then(Value::as_u64),
            health.get("height").and_then(Value::as_u64),
        ) && let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h))
            && w > 0
            && h > 0
        {
            self.viewport = Some((w, h));
        }
    }

    fn attach_viewport(&self, bounds: &mut Value) {
        if let Some((w, h)) = self.viewport
            && let Value::Object(map) = bounds
        {
            map.insert("viewport".to_string(), json!({ "width": w, "height": h }));
        }
    }
}

fn normalize_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

fn default_device_url() -> String {
    std::env::var(DEVICE_URL_ENV)
        .ok()
        .map(|v| normalize_url(&v))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_DEVICE_URL.to_string())
}

fn default_device_token() -> Option<String> {
    std::env::var(DEVICE_TOKEN_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn default_timeout_ms() -> u64 {
    std::env::var(DEVICE_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| (1..=MAX_HTTP_TIMEOUT_MS).contains(&ms))
        .unwrap_or(DEFAULT_HTTP_TIMEOUT_MS)
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut sessions: BTreeMap<String, DeviceSessionState> = BTreeMap::new();

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = request.get("params").cloned().unwrap_or(Value::Null);

        let result = match method.as_str() {
            "plugin/manifest" => Ok(manifest()),
            "step/validate" => validate_step(&params),
            "step/run" => run_step(&params, &mut sessions),
            "session/snapshot" => handle_snapshot(&params, &mut sessions),
            "session/capture" => handle_capture(&params, &mut sessions),
            "session/evidence" => handle_evidence(&params, &mut sessions),
            "session/detach" => handle_detach(&params, &sessions),
            "session/reattach" => handle_reattach(&params, &mut sessions),
            "session/close" => handle_close(&params, &mut sessions),
            other => Err((-32601, format!("unknown method `{other}`"))),
        };

        let response = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message },
            }),
        };
        let _ = writeln!(out, "{response}");
        let _ = out.flush();
    }
}

fn common_connection_properties() -> Map<String, Value> {
    let mut props = Map::new();
    props.insert(
        "url".to_string(),
        json!({
            "type": "string",
            "minLength": 1,
            "description": "HTTP device bridge base URL (overrides DA_DEVICE_URL; default http://127.0.0.1:9100)."
        }),
    );
    props.insert(
        "token".to_string(),
        json!({
            "type": "string",
            "minLength": 1,
            "description": "Optional Bearer token (prefer ${env:DEVICE_TOKEN} or DA_DEVICE_TOKEN)."
        }),
    );
    props.insert(
        "timeout_ms".to_string(),
        json!({
            "type": "integer",
            "minimum": 1,
            "maximum": MAX_HTTP_TIMEOUT_MS,
            "description": "Per-request HTTP timeout in milliseconds."
        }),
    );
    props
}

fn object_schema(props: Map<String, Value>, required: &[&str]) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("additionalProperties".to_string(), json!(false));
    schema.insert("properties".to_string(), Value::Object(props));
    if !required.is_empty() {
        schema.insert("required".to_string(), json!(required));
    }
    Value::Object(schema)
}

fn manifest() -> Value {
    let health_schema = object_schema(common_connection_properties(), &[]);

    let mut screenshot_props = common_connection_properties();
    screenshot_props.insert(
        "path".to_string(),
        json!({
            "type": "string",
            "minLength": 1,
            "description": "Destination PNG file path."
        }),
    );
    let screenshot_schema = object_schema(screenshot_props, &["path"]);

    let mut tap_props = common_connection_properties();
    tap_props.insert("x".to_string(), json!({"type": "integer", "minimum": 0}));
    tap_props.insert("y".to_string(), json!({"type": "integer", "minimum": 0}));
    tap_props.insert(
        "duration_ms".to_string(),
        json!({"type": "integer", "minimum": 1, "maximum": MAX_TAP_DURATION_MS}),
    );
    let tap_schema = object_schema(tap_props, &["x", "y"]);

    let mut swipe_props = common_connection_properties();
    swipe_props.insert(
        "from_x".to_string(),
        json!({"type": "integer", "minimum": 0}),
    );
    swipe_props.insert(
        "from_y".to_string(),
        json!({"type": "integer", "minimum": 0}),
    );
    swipe_props.insert("to_x".to_string(), json!({"type": "integer", "minimum": 0}));
    swipe_props.insert("to_y".to_string(), json!({"type": "integer", "minimum": 0}));
    swipe_props.insert(
        "duration_ms".to_string(),
        json!({"type": "integer", "minimum": 1, "maximum": MAX_SWIPE_DURATION_MS}),
    );
    let swipe_schema = object_schema(swipe_props, &["from_x", "from_y", "to_x", "to_y"]);

    let mut input_props = common_connection_properties();
    input_props.insert(
        "text".to_string(),
        json!({"type": "string", "minLength": 1}),
    );
    let input_schema = object_schema(input_props, &["text"]);

    let mut key_props = common_connection_properties();
    key_props.insert("key".to_string(), json!({"type": "string", "minLength": 1}));
    let key_schema = object_schema(key_props, &["key"]);

    let mut wait_props = common_connection_properties();
    wait_props.insert(
        "ms".to_string(),
        json!({
            "type": "integer",
            "minimum": 1,
            "maximum": MAX_WAIT_MS,
            "description": "Fixed sleep duration in milliseconds."
        }),
    );
    wait_props.insert(
        "health".to_string(),
        json!({
            "type": "boolean",
            "description": "When true, poll GET /health until the device responds with HTTP 200."
        }),
    );
    wait_props.insert(
        "poll_ms".to_string(),
        json!({
            "type": "integer",
            "minimum": MIN_WAIT_POLL_MS,
            "maximum": MAX_WAIT_POLL_MS,
            "description": "Delay between /health polls in milliseconds (default 250)."
        }),
    );
    let wait_schema = object_schema(wait_props, &[]);

    json!({
        "protocol_version": 1,
        "name": "http-device",
        "version": env!("CARGO_PKG_VERSION"),
        "prefix": "device",
        "sessions": [
            { "kind": SESSION_KIND, "detachable": true }
        ],
        "steps": [
            {
                "name": "device.health",
                "summary": "Check HTTP device bridge readiness via GET /health and cache screen dimensions.",
                "args_schema": health_schema,
                "session_kind": SESSION_KIND,
                "allow_retry": true
            },
            {
                "name": "device.screenshot",
                "summary": "Capture a PNG screenshot from GET /screenshot and write it to `path`.",
                "args_schema": screenshot_schema,
                "session_kind": SESSION_KIND,
                "allow_retry": true
            },
            {
                "name": "device.tap",
                "summary": "Tap or press pixel coordinates (`x`, `y`) via POST /tap.",
                "args_schema": tap_schema,
                "session_kind": SESSION_KIND,
                "allow_retry": false
            },
            {
                "name": "device.swipe",
                "summary": "Swipe or drag from (`from_x`, `from_y`) to (`to_x`, `to_y`) via POST /swipe.",
                "args_schema": swipe_schema,
                "session_kind": SESSION_KIND,
                "allow_retry": false
            },
            {
                "name": "device.input_text",
                "summary": "Send text input via POST /input_text without echoing the text in results.",
                "args_schema": input_schema,
                "session_kind": SESSION_KIND,
                "allow_retry": false
            },
            {
                "name": "device.key",
                "summary": "Send a hardware or HID key name via POST /key.",
                "args_schema": key_schema,
                "session_kind": SESSION_KIND,
                "allow_retry": false
            },
            {
                "name": "device.wait",
                "summary": "Wait a fixed `ms` duration or poll GET /health until ready (`health: true`).",
                "args_schema": wait_schema,
                "session_kind": SESSION_KIND,
                "allow_retry": true
            }
        ],
        "observers": []
    })
}

fn validate_common(args: &Map<String, Value>) -> Result<(), (i64, String)> {
    if let Some(url) = args.get("url") {
        let raw = url
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or((-32602, "`url` must be a non-empty string".to_string()))?;
        validate_http_url(raw)?;
    }
    if let Some(token) = args.get("token") {
        let valid = token.as_str().is_some_and(|s| !s.trim().is_empty());
        if !valid {
            return Err((-32602, "`token` must be a non-empty string".to_string()));
        }
    }
    if let Some(timeout) = args.get("timeout_ms") {
        let ms = timeout.as_u64().ok_or((
            -32602,
            format!("`timeout_ms` must be an integer between 1 and {MAX_HTTP_TIMEOUT_MS}"),
        ))?;
        if !(1..=MAX_HTTP_TIMEOUT_MS).contains(&ms) {
            return Err((
                -32602,
                format!("`timeout_ms` must be between 1 and {MAX_HTTP_TIMEOUT_MS}"),
            ));
        }
    }
    Ok(())
}

fn validate_http_url(raw: &str) -> Result<(), (i64, String)> {
    let Some(rest) = raw.strip_prefix("http://") else {
        return Err((
            -32602,
            format!(
                "`url` `{raw}` must start with `http://` (use an SSH tunnel or local TLS proxy for remote HTTPS bridges)"
            ),
        ));
    };
    let host_port = rest.split('/').next().unwrap_or("").trim();
    if host_port.is_empty() {
        return Err((-32602, format!("`url` `{raw}` is missing a host")));
    }
    Ok(())
}

fn check_allowed_fields(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), (i64, String)> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err((-32602, format!("unknown argument `{key}`")));
        }
    }
    Ok(())
}

fn validate_step(params: &Value) -> Result<Value, (i64, String)> {
    let step = params
        .get("step")
        .and_then(Value::as_str)
        .ok_or((-32602, "missing `step`".to_string()))?;
    let args = params
        .get("args")
        .and_then(Value::as_object)
        .ok_or((-32602, "`args` must be a JSON object".to_string()))?;

    validate_common(args)?;

    match step {
        "device.health" => {
            check_allowed_fields(args, &["url", "token", "timeout_ms"])?;
        }
        "device.screenshot" => {
            check_allowed_fields(args, &["path", "url", "token", "timeout_ms"])?;
            require_non_empty_str(args, "path")?;
        }
        "device.tap" => {
            check_allowed_fields(
                args,
                &["x", "y", "duration_ms", "url", "token", "timeout_ms"],
            )?;
            require_u64(args, "x")?;
            require_u64(args, "y")?;
            if let Some(dur) = args.get("duration_ms") {
                let ms = dur.as_u64().ok_or((
                    -32602,
                    format!("`duration_ms` must be an integer between 1 and {MAX_TAP_DURATION_MS}"),
                ))?;
                if !(1..=MAX_TAP_DURATION_MS).contains(&ms) {
                    return Err((
                        -32602,
                        format!("`duration_ms` must be between 1 and {MAX_TAP_DURATION_MS}"),
                    ));
                }
            }
        }
        "device.swipe" => {
            check_allowed_fields(
                args,
                &[
                    "from_x",
                    "from_y",
                    "to_x",
                    "to_y",
                    "duration_ms",
                    "url",
                    "token",
                    "timeout_ms",
                ],
            )?;
            require_u64(args, "from_x")?;
            require_u64(args, "from_y")?;
            require_u64(args, "to_x")?;
            require_u64(args, "to_y")?;
            if let Some(dur) = args.get("duration_ms") {
                let ms = dur.as_u64().ok_or((
                    -32602,
                    format!(
                        "`duration_ms` must be an integer between 1 and {MAX_SWIPE_DURATION_MS}"
                    ),
                ))?;
                if !(1..=MAX_SWIPE_DURATION_MS).contains(&ms) {
                    return Err((
                        -32602,
                        format!("`duration_ms` must be between 1 and {MAX_SWIPE_DURATION_MS}"),
                    ));
                }
            }
        }
        "device.input_text" => {
            check_allowed_fields(args, &["text", "url", "token", "timeout_ms"])?;
            require_non_empty_str(args, "text")?;
        }
        "device.key" => {
            check_allowed_fields(args, &["key", "url", "token", "timeout_ms"])?;
            require_non_empty_str(args, "key")?;
        }
        "device.wait" => {
            check_allowed_fields(
                args,
                &["ms", "health", "poll_ms", "url", "token", "timeout_ms"],
            )?;
            let has_ms = args.contains_key("ms");
            let health_mode = args.get("health").and_then(Value::as_bool);
            if args.contains_key("health") && health_mode.is_none() {
                return Err((-32602, "`health` must be a boolean".to_string()));
            }
            let wants_health = health_mode == Some(true);
            if has_ms && wants_health {
                return Err((
                    -32602,
                    "`device.wait` accepts either `ms` or `health: true`, not both".to_string(),
                ));
            }
            if !has_ms && !wants_health {
                return Err((
                    -32602,
                    "`device.wait` requires either `ms` (1..=60000) or `health: true`".to_string(),
                ));
            }
            if let Some(ms_val) = args.get("ms") {
                let ms = ms_val.as_u64().ok_or((
                    -32602,
                    format!("`ms` must be an integer between 1 and {MAX_WAIT_MS}"),
                ))?;
                if !(1..=MAX_WAIT_MS).contains(&ms) {
                    return Err((-32602, format!("`ms` must be between 1 and {MAX_WAIT_MS}")));
                }
            }
            if let Some(poll_val) = args.get("poll_ms") {
                if !wants_health {
                    return Err((
                        -32602,
                        "`poll_ms` is only valid when `health: true`".to_string(),
                    ));
                }
                let poll = poll_val.as_u64().ok_or((
                    -32602,
                    format!(
                        "`poll_ms` must be an integer between {MIN_WAIT_POLL_MS} and {MAX_WAIT_POLL_MS}"
                    ),
                ))?;
                if !(MIN_WAIT_POLL_MS..=MAX_WAIT_POLL_MS).contains(&poll) {
                    return Err((
                        -32602,
                        format!(
                            "`poll_ms` must be between {MIN_WAIT_POLL_MS} and {MAX_WAIT_POLL_MS}"
                        ),
                    ));
                }
            }
        }
        other => return Err((-32602, format!("unknown step `{other}`"))),
    }

    Ok(json!({}))
}

fn get_or_init_session<'a>(
    sessions: &'a mut BTreeMap<String, DeviceSessionState>,
    handle: Option<&Value>,
) -> &'a mut DeviceSessionState {
    if let Some(h) = handle
        && h.is_object()
        && !sessions.contains_key(SESSION_KIND)
    {
        sessions.insert(SESSION_KIND.to_string(), DeviceSessionState::from_handle(h));
    }
    sessions.entry(SESSION_KIND.to_string()).or_insert_with(|| {
        DeviceSessionState::new(
            default_device_url(),
            default_device_token(),
            default_timeout_ms(),
        )
    })
}

fn run_step(
    params: &Value,
    sessions: &mut BTreeMap<String, DeviceSessionState>,
) -> Result<Value, (i64, String)> {
    validate_step(params)?;
    let step = params
        .get("step")
        .and_then(Value::as_str)
        .ok_or((-32602, "missing `step`".to_string()))?;
    let args = params
        .get("args")
        .and_then(Value::as_object)
        .ok_or((-32602, "`args` must be a JSON object".to_string()))?;
    let handle = params.get("session").and_then(|s| s.get("handle"));

    let state = get_or_init_session(sessions, handle);
    state.apply_overrides(args);
    let timeout = state.effective_timeout(args);

    let (result, target_bounds) = match step {
        "device.health" => {
            let health = http_json_request(
                &state.url,
                state.token.as_deref(),
                "GET",
                "/health",
                None,
                timeout,
            )?;
            state.update_viewport_from_health(&health);
            let mut out = json!({
                "ok": true,
                "url": state.url,
                "health": health,
            });
            if let Some((w, h)) = state.viewport
                && let Value::Object(map) = &mut out
            {
                map.insert("viewport".to_string(), json!({ "width": w, "height": h }));
            }
            (out, None)
        }
        "device.screenshot" => {
            let path = PathBuf::from(require_non_empty_str(args, "path")?);
            let (_b64, png) = fetch_screenshot(&state.url, state.token.as_deref(), timeout)?;
            let dims = png_dimensions(&png);
            if let Some(d) = dims {
                state.viewport = Some(d);
            }
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(|e| {
                    (
                        -32000,
                        format!(
                            "could not create screenshot directory `{}`: {e}",
                            parent.display()
                        ),
                    )
                })?;
            }
            std::fs::write(&path, &png).map_err(|e| {
                (
                    -32000,
                    format!("could not write screenshot `{}`: {e}", path.display()),
                )
            })?;
            let mut out = json!({
                "path": path.display().to_string(),
                "bytes": png.len(),
            });
            if let Some((w, h)) = dims
                && let Value::Object(map) = &mut out
            {
                map.insert("width".to_string(), json!(w));
                map.insert("height".to_string(), json!(h));
            }
            (out, None)
        }
        "device.tap" => {
            let x = require_u64(args, "x")?;
            let y = require_u64(args, "y")?;
            let mut body = json!({ "x": x, "y": y });
            if let Some(dur) = args.get("duration_ms").and_then(Value::as_u64)
                && let Value::Object(map) = &mut body
            {
                map.insert("duration_ms".to_string(), json!(dur));
            }
            let _ = http_json_request(
                &state.url,
                state.token.as_deref(),
                "POST",
                "/tap",
                Some(&body),
                timeout,
            )?;
            let mut bounds = json!({
                "x": x,
                "y": y,
                "width": 0,
                "height": 0,
                "point": { "x": x, "y": y },
            });
            state.attach_viewport(&mut bounds);
            (body, Some(bounds))
        }
        "device.swipe" => {
            let from_x = require_u64(args, "from_x")?;
            let from_y = require_u64(args, "from_y")?;
            let to_x = require_u64(args, "to_x")?;
            let to_y = require_u64(args, "to_y")?;
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_SWIPE_DURATION_MS);
            let body = json!({
                "from_x": from_x,
                "from_y": from_y,
                "to_x": to_x,
                "to_y": to_y,
                "duration_ms": duration_ms,
            });
            let _ = http_json_request(
                &state.url,
                state.token.as_deref(),
                "POST",
                "/swipe",
                Some(&body),
                timeout,
            )?;
            let min_x = from_x.min(to_x);
            let min_y = from_y.min(to_y);
            let max_x = from_x.max(to_x);
            let max_y = from_y.max(to_y);
            let mut bounds = json!({
                "x": min_x,
                "y": min_y,
                "width": max_x.saturating_sub(min_x),
                "height": max_y.saturating_sub(min_y),
                "from": { "x": from_x, "y": from_y },
                "to": { "x": to_x, "y": to_y },
            });
            state.attach_viewport(&mut bounds);
            (
                json!({
                    "from": { "x": from_x, "y": from_y },
                    "to": { "x": to_x, "y": to_y },
                    "duration_ms": duration_ms,
                }),
                Some(bounds),
            )
        }
        "device.input_text" => {
            let text = require_non_empty_str(args, "text")?;
            let body = json!({ "text": text });
            let _ = http_json_request(
                &state.url,
                state.token.as_deref(),
                "POST",
                "/input_text",
                Some(&body),
                timeout,
            )?;
            // Never echo typed text in step results (may contain credentials).
            (json!({ "characters": text.chars().count() }), None)
        }
        "device.key" => {
            let key = require_non_empty_str(args, "key")?;
            let body = json!({ "key": key });
            let _ = http_json_request(
                &state.url,
                state.token.as_deref(),
                "POST",
                "/key",
                Some(&body),
                timeout,
            )?;
            (json!({ "key": key }), None)
        }
        "device.wait" => {
            if let Some(ms) = args.get("ms").and_then(Value::as_u64) {
                let start = Instant::now();
                thread::sleep(Duration::from_millis(ms));
                let waited = u64::try_from(start.elapsed().as_millis()).unwrap_or(ms);
                (json!({ "waited_ms": waited }), None)
            } else {
                let poll_ms = args
                    .get("poll_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_WAIT_POLL_MS);
                let deadline = Instant::now() + timeout;
                let start = Instant::now();
                let mut attempts: u64 = 0;
                let mut last_error = String::new();
                loop {
                    attempts += 1;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err((
                            -32000,
                            format!(
                                "device.wait timed out after {} ms ({attempts} attempts) waiting for GET {}/health: {last_error}",
                                timeout.as_millis(),
                                state.url
                            ),
                        ));
                    }
                    let req_timeout = remaining.min(Duration::from_secs(5));
                    match http_json_request(
                        &state.url,
                        state.token.as_deref(),
                        "GET",
                        "/health",
                        None,
                        req_timeout,
                    ) {
                        Ok(health) => {
                            state.update_viewport_from_health(&health);
                            let waited = u64::try_from(start.elapsed().as_millis()).unwrap_or(0);
                            break (
                                json!({
                                    "ok": true,
                                    "attempts": attempts,
                                    "waited_ms": waited,
                                    "health": health,
                                }),
                                None,
                            );
                        }
                        Err((_, msg)) => {
                            last_error = msg;
                            let sleep_for = Duration::from_millis(poll_ms)
                                .min(deadline.saturating_duration_since(Instant::now()));
                            if sleep_for.is_zero() {
                                return Err((
                                    -32000,
                                    format!(
                                        "device.wait timed out after {} ms ({attempts} attempts) waiting for GET {}/health: {last_error}",
                                        timeout.as_millis(),
                                        state.url
                                    ),
                                ));
                            }
                            thread::sleep(sleep_for);
                        }
                    }
                }
            }
        }
        other => return Err((-32602, format!("unknown step `{other}`"))),
    };

    let mut resp = json!({
        "result": result,
        "session": state.to_handle(),
    });
    if let Some(bounds) = target_bounds
        && let Value::Object(map) = &mut resp
    {
        map.insert("target_bounds".to_string(), bounds);
    }
    Ok(resp)
}

fn handle_snapshot(
    params: &Value,
    sessions: &mut BTreeMap<String, DeviceSessionState>,
) -> Result<Value, (i64, String)> {
    let state = get_or_init_session(sessions, params.get("handle"));
    if state.viewport.is_none()
        && let Ok((_b64, png)) = fetch_screenshot(
            &state.url,
            state.token.as_deref(),
            Duration::from_millis(state.timeout_ms),
        )
        && let Some(dims) = png_dimensions(&png)
    {
        state.viewport = Some(dims);
    }
    let viewport = state
        .viewport
        .map(|(w, h)| json!({ "width": w, "height": h }));
    Ok(json!({
        "snapshot": {
            "kind": SESSION_KIND,
            "url": state.url,
            "viewport": viewport,
            "elements": [],
        },
        "handle": state.to_handle(),
    }))
}

fn handle_capture(
    params: &Value,
    sessions: &mut BTreeMap<String, DeviceSessionState>,
) -> Result<Value, (i64, String)> {
    let state = get_or_init_session(sessions, params.get("handle"));
    let (b64, png) = fetch_screenshot(
        &state.url,
        state.token.as_deref(),
        Duration::from_millis(state.timeout_ms),
    )?;
    let (width, height) = png_dimensions(&png).or(state.viewport).ok_or((
        -32000,
        "device GET /screenshot returned invalid PNG dimensions".to_string(),
    ))?;
    state.viewport = Some((width, height));
    Ok(json!({
        "png_base64": b64,
        "width": width,
        "height": height,
    }))
}

fn handle_evidence(
    params: &Value,
    sessions: &mut BTreeMap<String, DeviceSessionState>,
) -> Result<Value, (i64, String)> {
    let state = get_or_init_session(sessions, params.get("handle"));
    let mut files = Vec::new();
    let timeout = Duration::from_millis(state.timeout_ms.min(10_000));
    if let Ok((b64, png)) = fetch_screenshot(&state.url, state.token.as_deref(), timeout) {
        if let Some(dims) = png_dimensions(&png) {
            state.viewport = Some(dims);
        }
        files.push(json!({
            "name": "device-screen.png",
            "bytes_base64": b64,
        }));
    }
    Ok(json!({ "files": files }))
}

fn handle_detach(
    params: &Value,
    sessions: &BTreeMap<String, DeviceSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = sessions
        .get(SESSION_KIND)
        .map(DeviceSessionState::to_handle)
        .or_else(|| params.get("handle").cloned())
        .unwrap_or_else(|| {
            DeviceSessionState::new(
                default_device_url(),
                default_device_token(),
                default_timeout_ms(),
            )
            .to_handle()
        });
    Ok(json!({ "handle": handle }))
}

fn handle_reattach(
    params: &Value,
    sessions: &mut BTreeMap<String, DeviceSessionState>,
) -> Result<Value, (i64, String)> {
    let state = params
        .get("handle")
        .map(DeviceSessionState::from_handle)
        .unwrap_or_else(|| {
            DeviceSessionState::new(
                default_device_url(),
                default_device_token(),
                default_timeout_ms(),
            )
        });
    let handle = state.to_handle();
    sessions.insert(SESSION_KIND.to_string(), state);
    Ok(json!({ "handle": handle }))
}

fn handle_close(
    _params: &Value,
    sessions: &mut BTreeMap<String, DeviceSessionState>,
) -> Result<Value, (i64, String)> {
    sessions.remove(SESSION_KIND);
    Ok(json!({}))
}

fn require_non_empty_str<'a>(
    args: &'a Map<String, Value>,
    field: &str,
) -> Result<&'a str, (i64, String)> {
    args.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or((-32602, format!("`{field}` must be a non-empty string")))
}

fn require_u64(args: &Map<String, Value>, field: &str) -> Result<u64, (i64, String)> {
    args.get(field)
        .and_then(Value::as_u64)
        .ok_or((-32602, format!("`{field}` must be a non-negative integer")))
}

struct HttpResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

fn fetch_screenshot(
    base_url: &str,
    token: Option<&str>,
    timeout: Duration,
) -> Result<(String, Vec<u8>), (i64, String)> {
    let resp = raw_http_request(base_url, token, "GET", "/screenshot", None, timeout)?;
    check_http_status("GET", "/screenshot", resp.status, &resp.body)?;

    if resp.body.starts_with(PNG_SIGNATURE) {
        let b64 = encode_base64(&resp.body);
        return Ok((b64, resp.body));
    }

    let body_text = String::from_utf8_lossy(&resp.body);
    let parsed: Value = serde_json::from_str(&body_text).map_err(|e| {
        (
            -32000,
            format!(
                "GET /screenshot returned neither PNG bytes (content-type `{}`) nor JSON: {e}",
                resp.content_type
            ),
        )
    })?;
    let raw_b64 = parsed
        .get("png_base64")
        .or_else(|| parsed.get("data"))
        .or_else(|| parsed.get("image"))
        .and_then(Value::as_str)
        .ok_or((
            -32000,
            "GET /screenshot JSON must include `png_base64` (or `data` / `image`)".to_string(),
        ))?;
    let stripped = raw_b64
        .trim()
        .strip_prefix("data:image/png;base64,")
        .unwrap_or(raw_b64.trim());
    let png = decode_base64(stripped).map_err(|e| {
        (
            -32000,
            format!("GET /screenshot returned invalid base64 PNG: {e}"),
        )
    })?;
    if !png.starts_with(PNG_SIGNATURE) {
        return Err((
            -32000,
            "GET /screenshot decoded payload is not a valid PNG image".to_string(),
        ));
    }
    Ok((stripped.to_string(), png))
}

fn http_json_request(
    base_url: &str,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, (i64, String)> {
    let payload = body.map(ToString::to_string);
    let resp = raw_http_request(base_url, token, method, path, payload.as_deref(), timeout)?;
    check_http_status(method, path, resp.status, &resp.body)?;
    let text = String::from_utf8_lossy(&resp.body);
    if text.trim().is_empty() {
        return Ok(json!({ "ok": true }));
    }
    serde_json::from_str(&text).map_err(|e| {
        (
            -32000,
            format!("device `{method} {path}` returned non-JSON body: {e}"),
        )
    })
}

fn check_http_status(
    method: &str,
    path: &str,
    status: u16,
    body: &[u8],
) -> Result<(), (i64, String)> {
    if status < 400 {
        return Ok(());
    }
    if status == 401 || status == 403 {
        return Err((
            -32000,
            format!(
                "device `{method} {path}` rejected authentication (HTTP {status}); check `DA_DEVICE_TOKEN` or step `token`"
            ),
        ));
    }
    let snippet: String = String::from_utf8_lossy(body).chars().take(240).collect();
    Err((
        -32000,
        format!("device `{method} {path}` returned HTTP {status}: {snippet}"),
    ))
}

fn raw_http_request(
    base_url: &str,
    token: Option<&str>,
    method: &str,
    path: &str,
    json_body: Option<&str>,
    timeout: Duration,
) -> Result<HttpResponse, (i64, String)> {
    let stripped = base_url.strip_prefix("http://").ok_or((
        -32602,
        format!("device URL `{base_url}` must start with `http://`"),
    ))?;
    let (host_port_raw, prefix) = match stripped.split_once('/') {
        Some((hp, rest)) => (hp, format!("/{}", rest.trim_end_matches('/'))),
        None => (stripped, String::new()),
    };
    let connect_target = if host_port_raw.starts_with('[') {
        if host_port_raw.contains("]:") {
            host_port_raw.to_string()
        } else {
            format!("{host_port_raw}:80")
        }
    } else if host_port_raw.contains(':') {
        host_port_raw.to_string()
    } else {
        format!("{host_port_raw}:80")
    };

    let addr = connect_target
        .to_socket_addrs()
        .map_err(|e| {
            (
                -32000,
                format!("could not resolve device host `{connect_target}`: {e}"),
            )
        })?
        .next()
        .ok_or((
            -32000,
            format!("no socket addresses resolved for `{connect_target}`"),
        ))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| {
        if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
            (
                -32000,
                format!(
                    "timed out connecting to HTTP device at `{host_port_raw}` after {} ms",
                    timeout.as_millis()
                ),
            )
        } else {
            (
                -32000,
                format!("could not connect to HTTP device at `{host_port_raw}`: {e}"),
            )
        }
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let full_path = format!("{prefix}{path}");
    let payload = json_body.unwrap_or("");
    let mut req = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host_port_raw}\r\nConnection: close\r\nAccept: application/json, image/png\r\n"
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if json_body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(payload);

    stream.write_all(req.as_bytes()).map_err(|e| {
        (
            -32000,
            format!("could not send device request `{method} {path}`: {e}"),
        )
    })?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).map_err(|e| {
        if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
            (
                -32000,
                format!(
                    "timed out waiting for HTTP device `{method} {path}` after {} ms",
                    timeout.as_millis()
                ),
            )
        } else {
            (
                -32000,
                format!("could not read device response status for `{method} {path}`: {e}"),
            )
        }
    })?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or((
            -32000,
            format!("malformed HTTP status `{}`", status_line.trim()),
        ))?;

    let mut content_length: Option<usize> = None;
    let mut content_type = String::new();
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| {
            (
                -32000,
                format!("could not read response header for `{method} {path}`: {e}"),
            )
        })?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            } else if k.eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_string();
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let body = if chunked {
        read_chunked(&mut reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).map_err(|e| {
            (
                -32000,
                format!("could not read response body for `{method} {path}`: {e}"),
            )
        })?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).map_err(|e| {
            (
                -32000,
                format!("could not read response body for `{method} {path}`: {e}"),
            )
        })?;
        buf
    };

    Ok(HttpResponse {
        status,
        content_type,
        body,
    })
}

fn read_chunked<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, (i64, String)> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        reader
            .read_line(&mut size_line)
            .map_err(|e| (-32000, format!("chunked read failed: {e}")))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|e| (-32000, format!("invalid chunk size `{hex}`: {e}")))?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        reader
            .read_exact(&mut chunk)
            .map_err(|e| (-32000, format!("chunk payload read failed: {e}")))?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Ok(out)
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match rem {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !cleaned.len().is_multiple_of(4) {
        return Err("base64 length must be a multiple of 4".to_string());
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for chunk in cleaned.as_chunks::<4>().0 {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = b64_val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = b64_val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return Err("invalid base64 padding".to_string());
        }
    }
    Ok(out)
}

fn b64_val(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(format!("invalid base64 byte `0x{byte:02x}`")),
    }
}
