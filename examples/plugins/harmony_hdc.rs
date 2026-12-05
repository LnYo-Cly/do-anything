//! Reference external `--plugin` driver for HarmonyOS via `hdc` + `uitest`.
//!
//! Speaks `do-anything`'s newline-delimited stdio JSON-RPC 2.0 plugin protocol
//! and translates the shared mobile step contract (`harmony.*`) into `hdc`
//! commands (`DA_HDC`, default `hdc`; device target via `DA_HARMONY_TARGET` or
//! per-step `target`).
//!
//! Uses only `std` and `serde_json` so it builds without extra crates on Linux,
//! macOS, and Windows:
//!
//! ```sh
//! cargo build --release --bin da-plugin-harmony
//! da run --plugin target/release/da-plugin-harmony case.yaml
//! ```

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

const HDC_ENV: &str = "DA_HDC";
const TARGET_ENV: &str = "DA_HARMONY_TARGET";
const SESSION_KIND: &str = "harmony";
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_WAIT_POLL_MS: u64 = 300;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bounds {
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
}

impl Bounds {
    fn width(self) -> i64 {
        self.right.saturating_sub(self.left).max(0)
    }

    fn height(self) -> i64 {
        self.bottom.saturating_sub(self.top).max(0)
    }

    fn center(self) -> (i64, i64) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }

    fn area(self) -> i64 {
        self.width().saturating_mul(self.height())
    }

    fn contains(self, x: f64, y: f64) -> bool {
        x >= self.left as f64
            && x <= self.right as f64
            && y >= self.top as f64
            && y <= self.bottom as f64
    }

    fn to_json(self) -> Value {
        json!({
            "left": self.left,
            "top": self.top,
            "right": self.right,
            "bottom": self.bottom,
        })
    }
}

#[derive(Debug, Clone)]
struct MobileNode {
    text: Option<String>,
    resource_id: Option<String>,
    content_desc: Option<String>,
    class: Option<String>,
    bounds: Option<Bounds>,
    clickable: bool,
    password: bool,
}

impl MobileNode {
    fn to_json(&self) -> Value {
        let safe_text = if self.password {
            None
        } else {
            self.text.clone()
        };
        let center = self.bounds.map(|b| {
            let (x, y) = b.center();
            json!({ "x": x, "y": y })
        });
        json!({
            "text": safe_text,
            "resource_id": self.resource_id,
            "content_desc": self.content_desc,
            "class": self.class,
            "bounds": self.bounds.map(Bounds::to_json),
            "center": center,
        })
    }
}

#[derive(Debug, Clone)]
struct RefEntry {
    ref_id: String,
    locator: Value,
    fragile: bool,
    bounds: Bounds,
}

impl RefEntry {
    fn to_json(&self) -> Value {
        json!({
            "ref_id": self.ref_id,
            "locator": self.locator,
            "fragile": self.fragile,
            "bounds": self.bounds.to_json(),
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        let b = value.get("bounds")?;
        Some(Self {
            ref_id: value.get("ref_id")?.as_str()?.to_string(),
            locator: value.get("locator")?.clone(),
            fragile: value
                .get("fragile")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            bounds: Bounds {
                left: b.get("left")?.as_i64()?,
                top: b.get("top")?.as_i64()?,
                right: b.get("right")?.as_i64()?,
                bottom: b.get("bottom")?.as_i64()?,
            },
        })
    }
}

#[derive(Debug, Clone)]
struct HarmonySessionState {
    target: Option<String>,
    viewport: Option<(u32, u32)>,
    last_focus: Option<(i64, i64)>,
    nodes: Vec<MobileNode>,
    refs: Vec<RefEntry>,
}

impl HarmonySessionState {
    fn new(target: Option<String>) -> Self {
        Self {
            target,
            viewport: None,
            last_focus: None,
            nodes: Vec::new(),
            refs: Vec::new(),
        }
    }

    fn to_handle(&self) -> Value {
        json!({
            "target": self.target,
            "viewport": self.viewport.map(|(w, h)| json!([w, h])),
            "last_focus": self.last_focus.map(|(x, y)| json!([x, y])),
            "refs": self.refs.iter().map(RefEntry::to_json).collect::<Vec<_>>(),
        })
    }

    fn from_handle(handle: &Value) -> Self {
        let target = handle
            .get("target")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(default_target);
        let mut state = Self::new(target);
        if let Some(arr) = handle.get("viewport").and_then(Value::as_array)
            && arr.len() == 2
            && let (Some(w), Some(h)) = (arr[0].as_u64(), arr[1].as_u64())
            && let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h))
        {
            state.viewport = Some((w, h));
        }
        if let Some(arr) = handle.get("last_focus").and_then(Value::as_array)
            && arr.len() == 2
            && let (Some(x), Some(y)) = (arr[0].as_i64(), arr[1].as_i64())
        {
            state.last_focus = Some((x, y));
        }
        if let Some(arr) = handle.get("refs").and_then(Value::as_array) {
            state.refs = arr.iter().filter_map(RefEntry::from_json).collect();
        }
        state
    }

    fn refresh_nodes(&mut self) -> Result<Vec<MobileNode>, (i64, String)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let remote = format!(
            "/data/local/tmp/da-harmony-layout-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        hdc_run(
            self.target.as_deref(),
            &["shell", "uitest", "dumpLayout", "-p", &remote],
            "dump HarmonyOS layout",
        )?;
        let raw = hdc_run(
            self.target.as_deref(),
            &["shell", "cat", &remote],
            "read HarmonyOS layout",
        );
        let _ = hdc_run(
            self.target.as_deref(),
            &["shell", "rm", "-f", &remote],
            "remove HarmonyOS layout temp file",
        );
        let text = String::from_utf8_lossy(&raw?).into_owned();
        let tree: Value = serde_json::from_str(&text).map_err(|e| {
            (
                -32000,
                format!("HarmonyOS layout dump was not valid JSON: {e}"),
            )
        })?;
        let mut nodes = Vec::new();
        collect_harmony_nodes(&tree, &mut nodes);
        if let Some(dims) = viewport_from_nodes(&nodes) {
            self.viewport = Some(dims);
        }
        self.nodes = nodes.clone();
        Ok(nodes)
    }

    fn capture_png(&mut self) -> Result<Vec<u8>, (i64, String)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let remote = format!(
            "/data/local/tmp/da-harmony-shot-{}-{id}.png",
            std::process::id()
        );
        let local =
            std::env::temp_dir().join(format!("da-harmony-shot-{}-{id}.png", std::process::id()));
        let local_str = local.to_string_lossy().into_owned();
        hdc_run(
            self.target.as_deref(),
            &["shell", "snapshot_display", "-f", &remote],
            "capture HarmonyOS screenshot",
        )?;
        let recv = hdc_run(
            self.target.as_deref(),
            &["file", "recv", &remote, &local_str],
            "pull HarmonyOS screenshot",
        );
        let _ = hdc_run(
            self.target.as_deref(),
            &["shell", "rm", "-f", &remote],
            "remove remote HarmonyOS screenshot",
        );
        recv?;
        let bytes = std::fs::read(&local)
            .map_err(|e| (-32000, format!("could not read pulled screenshot: {e}")))?;
        let _ = std::fs::remove_file(&local);
        if !bytes.starts_with(PNG_SIGNATURE) {
            return Err((
                -32000,
                format!("HarmonyOS snapshot returned {} non-PNG bytes", bytes.len()),
            ));
        }
        if let Some(dims) = png_dimensions(&bytes) {
            self.viewport = Some(dims);
        }
        Ok(bytes)
    }

    fn attach_viewport(&self, bounds: &mut Value) {
        if let Some((w, h)) = self.viewport
            && let Value::Object(map) = bounds
        {
            map.insert("viewport".to_string(), json!({ "width": w, "height": h }));
        }
    }
}

fn default_target() -> Option<String> {
    std::env::var(TARGET_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn hdc_program() -> String {
    std::env::var(HDC_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "hdc".to_string())
}

fn hdc_run(target: Option<&str>, args: &[&str], action: &str) -> Result<Vec<u8>, (i64, String)> {
    let program = hdc_program();
    let mut cmd = Command::new(&program);
    if let Some(t) = target {
        cmd.arg("-t").arg(t);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| (-32000, format!("could not run hdc to {action}: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err((-32000, format!("could not {action}: {detail}")));
    }
    Ok(out.stdout)
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut sessions: BTreeMap<String, HarmonySessionState> = BTreeMap::new();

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
            "session/synthesize_ref" => handle_synthesize_ref(&params, &sessions),
            "session/synthesize_point" => handle_synthesize_point(&params, &mut sessions),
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

fn locator_properties() -> Map<String, Value> {
    let mut props = Map::new();
    props.insert(
        "text".to_string(),
        json!({"type": "string", "minLength": 1}),
    );
    props.insert(
        "contains".to_string(),
        json!({"type": "string", "minLength": 1}),
    );
    props.insert(
        "resource_id".to_string(),
        json!({"type": "string", "minLength": 1}),
    );
    props.insert(
        "content_desc".to_string(),
        json!({"type": "string", "minLength": 1}),
    );
    props.insert(
        "class".to_string(),
        json!({"type": "string", "minLength": 1}),
    );
    props.insert("nth".to_string(), json!({"type": "integer", "minimum": 0}));
    props.insert(
        "target".to_string(),
        json!({"type": "string", "minLength": 1}),
    );
    props
}

fn manifest() -> Value {
    let loc_props = locator_properties();
    let mut wait_props = loc_props.clone();
    wait_props.insert(
        "state".to_string(),
        json!({"type": "string", "enum": ["present", "gone"]}),
    );
    wait_props.insert(
        "ms".to_string(),
        json!({"type": "integer", "minimum": 1, "maximum": 60000}),
    );
    wait_props.insert(
        "poll_ms".to_string(),
        json!({"type": "integer", "minimum": 50, "maximum": 10000}),
    );
    wait_props.insert(
        "timeout_ms".to_string(),
        json!({"type": "integer", "minimum": 1, "maximum": 600000}),
    );

    let mut lp_props = loc_props.clone();
    lp_props.insert("x".to_string(), json!({"type": "integer", "minimum": 0}));
    lp_props.insert("y".to_string(), json!({"type": "integer", "minimum": 0}));

    json!({
        "name": "da-plugin-harmony",
        "version": "0.1.0",
        "sessions": [
            { "kind": SESSION_KIND, "detachable": true }
        ],
        "steps": [
            {
                "name": "harmony.devices",
                "summary": "Lists attached HarmonyOS devices via `hdc list targets`.",
                "allow_retry": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {}
                }
            },
            {
                "name": "harmony.launch",
                "summary": "Starts a HarmonyOS ability (`bundle` + `ability`) with `aa start`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["bundle", "ability"],
                    "properties": {
                        "bundle": { "type": "string", "minLength": 1 },
                        "ability": { "type": "string", "minLength": 1 },
                        "target": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "harmony.stop",
                "summary": "Force-stops a HarmonyOS bundle with `aa force-stop`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["bundle"],
                    "properties": {
                        "bundle": { "type": "string", "minLength": 1 },
                        "target": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "harmony.dump",
                "summary": "Dumps the HarmonyOS `uitest` layout tree and optionally resolves one node.",
                "allow_retry": true,
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": loc_props
                }
            },
            {
                "name": "harmony.tap",
                "summary": "Taps screen coordinates (`x`, `y`) via `uitest uiInput click`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["x", "y"],
                    "properties": {
                        "x": { "type": "integer", "minimum": 0 },
                        "y": { "type": "integer", "minimum": 0 },
                        "target": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "harmony.tap_on",
                "summary": "Resolves one HarmonyOS layout node and taps its center.",
                "session_kind": SESSION_KIND,
                "session_ref": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": loc_props
                }
            },
            {
                "name": "harmony.long_press",
                "summary": "Long-clicks (`x`, `y`) or a located HarmonyOS node via `uitest uiInput longClick`.",
                "session_kind": SESSION_KIND,
                "session_ref": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": lp_props
                }
            },
            {
                "name": "harmony.input_text",
                "summary": "Types `text` at (`x`, `y`) or the last tapped point via `uitest uiInput inputText`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["text"],
                    "properties": {
                        "text": { "type": "string", "minLength": 1 },
                        "x": { "type": "integer", "minimum": 0 },
                        "y": { "type": "integer", "minimum": 0 },
                        "target": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "harmony.swipe",
                "summary": "Swipes from (`from_x`, `from_y`) to (`to_x`, `to_y`) via `uitest uiInput swipe`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["from_x", "from_y", "to_x", "to_y"],
                    "properties": {
                        "from_x": { "type": "integer", "minimum": 0 },
                        "from_y": { "type": "integer", "minimum": 0 },
                        "to_x": { "type": "integer", "minimum": 0 },
                        "to_y": { "type": "integer", "minimum": 0 },
                        "velocity": { "type": "integer", "minimum": 200, "maximum": 40000 },
                        "target": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "harmony.press",
                "summary": "Sends a HarmonyOS key event (`back`, `home`, `enter`, `power`, or numeric keycode).",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["key"],
                    "properties": {
                        "key": { "type": "string", "minLength": 1 },
                        "target": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "harmony.read",
                "summary": "Resolves one HarmonyOS layout node and returns its text, id, class, and bounds.",
                "allow_retry": true,
                "session_kind": SESSION_KIND,
                "session_ref": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": loc_props
                }
            },
            {
                "name": "harmony.wait",
                "summary": "Polls `uitest dumpLayout` until a node becomes `present` or `gone`, or sleeps `ms`.",
                "allow_retry": true,
                "session_kind": SESSION_KIND,
                "session_ref": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": wait_props
                }
            },
            {
                "name": "harmony.screenshot",
                "summary": "Captures a HarmonyOS PNG screenshot with `snapshot_display` and saves it to `path`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "target": { "type": "string", "minLength": 1 }
                    }
                }
            }
        ]
    })
}

fn validate_step(params: &Value) -> Result<Value, (i64, String)> {
    let step = params
        .get("step")
        .and_then(Value::as_str)
        .ok_or((-32602, "missing `step`".to_string()))?;
    let args = params
        .get("args")
        .and_then(Value::as_object)
        .ok_or((-32602, "`args` must be an object".to_string()))?;
    let in_session = params
        .get("in_session")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if args.contains_key("ref") && !in_session {
        return Err((
            -32602,
            format!(
                "`{step}` does not accept `ref` in static cases; export replaces refs with locators"
            ),
        ));
    }

    match step {
        "harmony.devices" => Ok(json!({"valid": true})),
        "harmony.launch" => {
            require_non_empty_str(args, "bundle")?;
            require_non_empty_str(args, "ability")?;
            Ok(json!({"valid": true}))
        }
        "harmony.stop" => {
            require_non_empty_str(args, "bundle")?;
            Ok(json!({"valid": true}))
        }
        "harmony.tap" => {
            require_u64(args, "x")?;
            require_u64(args, "y")?;
            Ok(json!({"valid": true}))
        }
        "harmony.input_text" => {
            require_non_empty_str(args, "text")?;
            Ok(json!({"valid": true}))
        }
        "harmony.swipe" => {
            for field in ["from_x", "from_y", "to_x", "to_y"] {
                require_u64(args, field)?;
            }
            Ok(json!({"valid": true}))
        }
        "harmony.press" => {
            let key = require_non_empty_str(args, "key")?;
            let _ = map_harmony_key(key)?;
            Ok(json!({"valid": true}))
        }
        "harmony.screenshot" => {
            require_non_empty_str(args, "path")?;
            Ok(json!({"valid": true}))
        }
        "harmony.dump" => {
            let _ = parse_locator(args)?;
            Ok(json!({"valid": true}))
        }
        "harmony.tap_on" | "harmony.read" => {
            if in_session && args.contains_key("ref") {
                require_non_empty_str(args, "ref")?;
                return Ok(json!({"valid": true}));
            }
            if parse_locator(args)?.is_none() {
                return Err((
                    -32602,
                    format!(
                        "`{step}` requires one of `text`, `contains`, `resource_id`, `content_desc`, or `class`"
                    ),
                ));
            }
            Ok(json!({"valid": true}))
        }
        "harmony.long_press" => {
            if in_session && args.contains_key("ref") {
                require_non_empty_str(args, "ref")?;
                return Ok(json!({"valid": true}));
            }
            let has_coords = args.contains_key("x") || args.contains_key("y");
            let loc = parse_locator(args)?;
            if has_coords {
                require_u64(args, "x")?;
                require_u64(args, "y")?;
                if loc.is_some() {
                    return Err((
                        -32602,
                        "`harmony.long_press` accepts either (`x`, `y`) or a locator, not both"
                            .to_string(),
                    ));
                }
            } else if loc.is_none() {
                return Err((
                    -32602,
                    "`harmony.long_press` requires (`x`, `y`) or a node locator".to_string(),
                ));
            }
            Ok(json!({"valid": true}))
        }
        "harmony.wait" => {
            if in_session && args.contains_key("ref") {
                require_non_empty_str(args, "ref")?;
                return Ok(json!({"valid": true}));
            }
            let has_ms = args.contains_key("ms");
            let loc = parse_locator(args)?;
            if has_ms == loc.is_some() {
                return Err((
                    -32602,
                    "`harmony.wait` requires either `ms` or a node locator, not both".to_string(),
                ));
            }
            Ok(json!({"valid": true}))
        }
        other => Err((-32602, format!("unknown step `{other}`"))),
    }
}

fn map_harmony_key(key: &str) -> Result<String, (i64, String)> {
    match key.to_ascii_lowercase().as_str() {
        "back" => Ok("Back".to_string()),
        "home" => Ok("Home".to_string()),
        "enter" => Ok("2054".to_string()),
        "power" => Ok("Power".to_string()),
        other if other.chars().all(|c| c.is_ascii_digit()) && !other.is_empty() => {
            Ok(other.to_string())
        }
        _ => Err((
            -32602,
            format!(
                "unknown HarmonyOS key `{key}`; use `back`, `home`, `enter`, `power`, or a numeric keycode"
            ),
        )),
    }
}

fn run_step(
    params: &Value,
    sessions: &mut BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let step = params
        .get("step")
        .and_then(Value::as_str)
        .ok_or((-32602, "missing `step`".to_string()))?;
    let args = params
        .get("args")
        .and_then(Value::as_object)
        .ok_or((-32602, "`args` must be an object".to_string()))?;

    if step == "harmony.devices" {
        let out = hdc_run(None, &["list", "targets"], "list HarmonyOS devices")?;
        let text = String::from_utf8_lossy(&out);
        let devices: Vec<Value> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("[Empty]"))
            .map(|target| json!({ "target": target, "state": "device" }))
            .collect();
        return Ok(json!({
            "result": {
                "count": devices.len(),
                "devices": devices,
            }
        }));
    }

    let handle_in = params
        .get("session")
        .and_then(|s| s.get("handle"))
        .cloned()
        .unwrap_or(Value::Null);
    let key = handle_in
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();

    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| HarmonySessionState::from_handle(&handle_in));
    if let Some(t) = opt_str(args.get("target")) {
        state.target = Some(t);
    }

    let mut target_bounds: Option<Value> = None;
    let mut step_metadata: Option<Value> = None;

    let result = match step {
        "harmony.launch" => {
            let bundle = require_non_empty_str(args, "bundle")?;
            let ability = require_non_empty_str(args, "ability")?;
            hdc_run(
                state.target.as_deref(),
                &["shell", "aa", "start", "-b", bundle, "-a", ability],
                "launch HarmonyOS ability",
            )?;
            json!({ "bundle": bundle, "ability": ability })
        }
        "harmony.stop" => {
            let bundle = require_non_empty_str(args, "bundle")?;
            hdc_run(
                state.target.as_deref(),
                &["shell", "aa", "force-stop", bundle],
                "stop HarmonyOS bundle",
            )?;
            json!({ "bundle": bundle, "stopped": true })
        }
        "harmony.dump" => {
            let nodes = state.refresh_nodes()?;
            let mut out = json!({
                "count": nodes.len(),
                "nodes": nodes.iter().map(MobileNode::to_json).collect::<Vec<_>>(),
            });
            if let Some(loc) = parse_locator(args)? {
                out["target"] = resolve_node(&nodes, &loc)?.to_json();
            }
            out
        }
        "harmony.tap" => {
            let x = require_u64(args, "x")?;
            let y = require_u64(args, "y")?;
            let xs = x.to_string();
            let ys = y.to_string();
            hdc_run(
                state.target.as_deref(),
                &["shell", "uitest", "uiInput", "click", &xs, &ys],
                "tap HarmonyOS coordinates",
            )?;
            state.last_focus = Some((x as i64, y as i64));
            let mut tb = json!({
                "x": x, "y": y, "width": 0, "height": 0,
                "point": { "x": x, "y": y },
            });
            state.attach_viewport(&mut tb);
            target_bounds = Some(tb);
            json!({ "x": x, "y": y })
        }
        "harmony.tap_on" => {
            if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
                let entry = lookup_ref(&state.refs, ref_id)?.clone();
                let (x, y) = entry.bounds.center();
                let xs = x.to_string();
                let ys = y.to_string();
                hdc_run(
                    state.target.as_deref(),
                    &["shell", "uitest", "uiInput", "click", &xs, &ys],
                    "tap HarmonyOS ref",
                )?;
                state.last_focus = Some((x, y));
                let mut tb = json!({
                    "x": entry.bounds.left,
                    "y": entry.bounds.top,
                    "width": entry.bounds.width(),
                    "height": entry.bounds.height(),
                    "point": { "x": x, "y": y },
                });
                state.attach_viewport(&mut tb);
                target_bounds = Some(tb);
                step_metadata = Some(json!({
                    "used_ref": entry.ref_id,
                    "synthesized_locator": entry.locator,
                    "fragile": entry.fragile,
                }));
                json!({ "ref": entry.ref_id, "center": { "x": x, "y": y } })
            } else {
                let loc = parse_locator(args)?.ok_or((-32602, "missing locator".to_string()))?;
                let nodes = state.refresh_nodes()?;
                let node = resolve_node(&nodes, &loc)?;
                let bounds = node
                    .bounds
                    .ok_or((-32000, "matched HarmonyOS node has no bounds".to_string()))?;
                let (x, y) = bounds.center();
                let xs = x.to_string();
                let ys = y.to_string();
                hdc_run(
                    state.target.as_deref(),
                    &["shell", "uitest", "uiInput", "click", &xs, &ys],
                    "tap HarmonyOS node",
                )?;
                state.last_focus = Some((x, y));
                let mut tb = json!({
                    "x": bounds.left,
                    "y": bounds.top,
                    "width": bounds.width(),
                    "height": bounds.height(),
                    "point": { "x": x, "y": y },
                });
                state.attach_viewport(&mut tb);
                target_bounds = Some(tb);
                json!({ "target": node.to_json(), "center": { "x": x, "y": y } })
            }
        }
        "harmony.long_press" => {
            if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
                let entry = lookup_ref(&state.refs, ref_id)?.clone();
                let (x, y) = entry.bounds.center();
                let xs = x.to_string();
                let ys = y.to_string();
                hdc_run(
                    state.target.as_deref(),
                    &["shell", "uitest", "uiInput", "longClick", &xs, &ys],
                    "long-press HarmonyOS ref",
                )?;
                let mut tb = json!({
                    "x": entry.bounds.left,
                    "y": entry.bounds.top,
                    "width": entry.bounds.width(),
                    "height": entry.bounds.height(),
                    "point": { "x": x, "y": y },
                });
                state.attach_viewport(&mut tb);
                target_bounds = Some(tb);
                step_metadata = Some(json!({
                    "used_ref": entry.ref_id,
                    "synthesized_locator": entry.locator,
                    "fragile": entry.fragile,
                }));
                json!({ "ref": entry.ref_id, "center": { "x": x, "y": y } })
            } else if let (Some(x), Some(y)) = (
                args.get("x").and_then(Value::as_u64),
                args.get("y").and_then(Value::as_u64),
            ) {
                let xs = x.to_string();
                let ys = y.to_string();
                hdc_run(
                    state.target.as_deref(),
                    &["shell", "uitest", "uiInput", "longClick", &xs, &ys],
                    "long-press HarmonyOS coordinates",
                )?;
                let mut tb = json!({
                    "x": x, "y": y, "width": 0, "height": 0,
                    "point": { "x": x, "y": y },
                });
                state.attach_viewport(&mut tb);
                target_bounds = Some(tb);
                json!({ "x": x, "y": y })
            } else {
                let loc = parse_locator(args)?.ok_or((-32602, "missing locator".to_string()))?;
                let nodes = state.refresh_nodes()?;
                let node = resolve_node(&nodes, &loc)?;
                let bounds = node
                    .bounds
                    .ok_or((-32000, "matched HarmonyOS node has no bounds".to_string()))?;
                let (x, y) = bounds.center();
                let xs = x.to_string();
                let ys = y.to_string();
                hdc_run(
                    state.target.as_deref(),
                    &["shell", "uitest", "uiInput", "longClick", &xs, &ys],
                    "long-press HarmonyOS node",
                )?;
                let mut tb = json!({
                    "x": bounds.left,
                    "y": bounds.top,
                    "width": bounds.width(),
                    "height": bounds.height(),
                    "point": { "x": x, "y": y },
                });
                state.attach_viewport(&mut tb);
                target_bounds = Some(tb);
                json!({ "target": node.to_json(), "center": { "x": x, "y": y } })
            }
        }
        "harmony.input_text" => {
            let text = require_non_empty_str(args, "text")?;
            let (x, y) = match (
                args.get("x").and_then(Value::as_i64),
                args.get("y").and_then(Value::as_i64),
            ) {
                (Some(x), Some(y)) => (x, y),
                _ => state.last_focus.unwrap_or((100, 100)),
            };
            let xs = x.to_string();
            let ys = y.to_string();
            hdc_run(
                state.target.as_deref(),
                &["shell", "uitest", "uiInput", "inputText", &xs, &ys, text],
                "input text on HarmonyOS",
            )?;
            json!({ "characters": text.chars().count() })
        }
        "harmony.swipe" => {
            let fx = require_u64(args, "from_x")?;
            let fy = require_u64(args, "from_y")?;
            let tx = require_u64(args, "to_x")?;
            let ty = require_u64(args, "to_y")?;
            let vel = args.get("velocity").and_then(Value::as_u64).unwrap_or(600);
            let fxs = fx.to_string();
            let fys = fy.to_string();
            let txs = tx.to_string();
            let tys = ty.to_string();
            let vs = vel.to_string();
            hdc_run(
                state.target.as_deref(),
                &[
                    "shell", "uitest", "uiInput", "swipe", &fxs, &fys, &txs, &tys, &vs,
                ],
                "swipe on HarmonyOS",
            )?;
            let mut tb = json!({
                "x": fx.min(tx),
                "y": fy.min(ty),
                "width": fx.abs_diff(tx),
                "height": fy.abs_diff(ty),
                "from": { "x": fx, "y": fy },
                "to": { "x": tx, "y": ty },
            });
            state.attach_viewport(&mut tb);
            target_bounds = Some(tb);
            json!({
                "from": { "x": fx, "y": fy },
                "to": { "x": tx, "y": ty },
                "velocity": vel,
            })
        }
        "harmony.press" => {
            let key = require_non_empty_str(args, "key")?;
            let mapped = map_harmony_key(key)?;
            hdc_run(
                state.target.as_deref(),
                &["shell", "uitest", "uiInput", "keyEvent", &mapped],
                "press HarmonyOS key",
            )?;
            json!({ "key": key, "keycode": mapped })
        }
        "harmony.read" => {
            let (loc, ref_meta) = if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
                let entry = lookup_ref(&state.refs, ref_id)?.clone();
                let loc = parse_locator_value(&entry.locator)?;
                (loc, Some(entry))
            } else {
                (
                    parse_locator(args)?.ok_or((-32602, "missing locator".to_string()))?,
                    None,
                )
            };
            let nodes = state.refresh_nodes()?;
            let node = resolve_node(&nodes, &loc)?.to_json();
            if let Some(entry) = ref_meta {
                step_metadata = Some(json!({
                    "used_ref": entry.ref_id,
                    "synthesized_locator": entry.locator,
                    "fragile": entry.fragile,
                }));
            }
            json!({
                "text": node["text"],
                "resource_id": node["resource_id"],
                "content_desc": node["content_desc"],
                "class": node["class"],
                "bounds": node["bounds"],
                "center": node["center"],
                "target": node,
            })
        }
        "harmony.wait" => {
            if let Some(ms) = args.get("ms").and_then(Value::as_u64) {
                let started = Instant::now();
                thread::sleep(Duration::from_millis(ms));
                json!({ "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(ms) })
            } else {
                let (loc, ref_meta) = if let Some(ref_id) = args.get("ref").and_then(Value::as_str)
                {
                    let entry = lookup_ref(&state.refs, ref_id)?.clone();
                    let loc = parse_locator_value(&entry.locator)?;
                    (loc, Some(entry))
                } else {
                    (
                        parse_locator(args)?.ok_or((-32602, "missing locator".to_string()))?,
                        None,
                    )
                };
                let want_gone = args.get("state").and_then(Value::as_str) == Some("gone");
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
                let poll_ms = args
                    .get("poll_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_WAIT_POLL_MS);
                let started = Instant::now();
                let deadline = started + Duration::from_millis(timeout_ms);
                let mut attempts = 0u64;
                loop {
                    attempts += 1;
                    let nodes = state.refresh_nodes()?;
                    let found = resolve_node(&nodes, &loc);
                    match (want_gone, found) {
                        (false, Ok(node)) => {
                            if let Some(entry) = ref_meta {
                                step_metadata = Some(json!({
                                    "used_ref": entry.ref_id,
                                    "synthesized_locator": entry.locator,
                                    "fragile": entry.fragile,
                                }));
                            }
                            break json!({
                                "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                                "attempts": attempts,
                                "state": "present",
                                "target": node.to_json(),
                            });
                        }
                        (true, Err(_)) => {
                            if let Some(entry) = ref_meta {
                                step_metadata = Some(json!({
                                    "used_ref": entry.ref_id,
                                    "synthesized_locator": entry.locator,
                                    "fragile": entry.fragile,
                                }));
                            }
                            break json!({
                                "waited_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                                "attempts": attempts,
                                "state": "gone",
                                "target": Value::Null,
                            });
                        }
                        _ => {}
                    }
                    if Instant::now() >= deadline {
                        return Err((
                            -32000,
                            format!(
                                "`harmony.wait` timed out after {timeout_ms} ms ({attempts} attempts)"
                            ),
                        ));
                    }
                    thread::sleep(Duration::from_millis(poll_ms));
                }
            }
        }
        "harmony.screenshot" => {
            let path = PathBuf::from(require_non_empty_str(args, "path")?);
            let png = state.capture_png()?;
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .map_err(|e| (-32000, format!("could not create screenshot dir: {e}")))?;
            }
            std::fs::write(&path, &png)
                .map_err(|e| (-32000, format!("could not write screenshot: {e}")))?;
            json!({
                "path": path.to_string_lossy(),
                "bytes": png.len(),
            })
        }
        other => return Err((-32602, format!("unknown step `{other}`"))),
    };

    let new_key = state
        .target
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let handle = state.to_handle();
    sessions.insert(new_key, state);

    let mut response = json!({
        "result": result,
        "session": handle,
    });
    if let Some(tb) = target_bounds {
        response["target_bounds"] = tb;
    }
    if let Some(meta) = step_metadata {
        response["step_metadata"] = meta;
    }
    Ok(response)
}

fn handle_snapshot(
    params: &Value,
    sessions: &mut BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| HarmonySessionState::from_handle(&handle));
    let nodes = state.refresh_nodes()?;
    let max_nodes = params
        .get("max_nodes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(120);
    let (elements, refs) = build_snapshot_elements(&nodes, max_nodes);
    state.refs = refs;
    let viewport = state
        .viewport
        .map(|(w, h)| json!({ "width": w, "height": h }));
    let snapshot = json!({
        "kind": SESSION_KIND,
        "viewport": viewport,
        "element_count": elements.len(),
        "elements": elements,
    });
    sessions.insert(key, state);
    Ok(json!({ "snapshot": snapshot }))
}

fn handle_capture(
    params: &Value,
    sessions: &mut BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| HarmonySessionState::from_handle(&handle));
    let png = state.capture_png()?;
    let (width, height) = png_dimensions(&png)
        .or(state.viewport)
        .unwrap_or((1080, 2340));
    state.viewport = Some((width, height));
    sessions.insert(key, state);
    Ok(json!({
        "png_base64": encode_base64(&png),
        "width": width,
        "height": height,
    }))
}

fn handle_synthesize_ref(
    params: &Value,
    sessions: &BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let ref_id = params
        .get("ref")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let state = sessions
        .get(key)
        .cloned()
        .unwrap_or_else(|| HarmonySessionState::from_handle(&handle));
    match state.refs.iter().find(|r| r.ref_id == ref_id) {
        Some(entry) => Ok(json!({
            "locator": entry.locator,
            "fragile": entry.fragile,
        })),
        None => Ok(json!({ "locator": Value::Null })),
    }
}

fn handle_synthesize_point(
    params: &Value,
    sessions: &mut BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let x = params.get("x").and_then(Value::as_f64).unwrap_or(-1.0);
    let y = params.get("y").and_then(Value::as_f64).unwrap_or(-1.0);
    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| HarmonySessionState::from_handle(&handle));
    if state.nodes.is_empty() {
        let _ = state.refresh_nodes();
    }
    let result = match node_at_point(&state.nodes, x, y, state.viewport)
        .and_then(|idx| synthesize_locator(&state.nodes, idx))
    {
        Some((locator, fragile)) => json!({ "locator": locator, "fragile": fragile }),
        None => json!({ "locator": Value::Null }),
    };
    sessions.insert(key, state);
    Ok(result)
}

fn handle_evidence(
    params: &Value,
    sessions: &mut BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| HarmonySessionState::from_handle(&handle));
    let out = match state.capture_png() {
        Ok(png) => json!({
            "files": [{ "name": "screenshot.png", "bytes_base64": encode_base64(&png) }]
        }),
        Err(_) => json!({ "files": [] }),
    };
    sessions.insert(key, state);
    Ok(out)
}

fn handle_detach(
    params: &Value,
    sessions: &BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let out = sessions
        .get(key)
        .map(HarmonySessionState::to_handle)
        .unwrap_or(handle);
    Ok(json!({ "handle": out }))
}

fn handle_reattach(
    params: &Value,
    sessions: &mut BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let state = HarmonySessionState::from_handle(&handle);
    let key = state
        .target
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let out = state.to_handle();
    sessions.insert(key, state);
    Ok(json!({ "handle": out }))
}

fn handle_close(
    params: &Value,
    sessions: &mut BTreeMap<String, HarmonySessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("default");
    sessions.remove(key);
    Ok(json!({ "closed": true }))
}

// =========================================================================
// HarmonyOS uitest layout JSON parsing, locator matching, and base64 encoding
// =========================================================================

fn collect_harmony_nodes(node: &Value, out: &mut Vec<MobileNode>) {
    let Some(obj) = node.as_object() else {
        return;
    };
    if let Some(attrs) = obj.get("attributes").and_then(Value::as_object) {
        let class = opt_str(attrs.get("type"));
        let password = attrs
            .get("password")
            .and_then(|v| v.as_str().map(|s| s == "true").or_else(|| v.as_bool()))
            .unwrap_or(false)
            || attrs
                .get("inputType")
                .and_then(Value::as_str)
                .is_some_and(|s| s.to_ascii_lowercase().contains("password"));
        let text = if password {
            None
        } else {
            opt_str(attrs.get("text"))
        };
        let resource_id = opt_str(attrs.get("id"));
        let content_desc = opt_str(attrs.get("description"));
        let bounds = attrs
            .get("bounds")
            .and_then(Value::as_str)
            .and_then(parse_bounds_str);
        let clickable = attrs
            .get("clickable")
            .and_then(|v| v.as_str().map(|s| s == "true").or_else(|| v.as_bool()))
            .unwrap_or(false);
        out.push(MobileNode {
            text,
            resource_id,
            content_desc,
            class,
            bounds,
            clickable,
            password,
        });
    }
    if let Some(children) = obj.get("children").and_then(Value::as_array) {
        for child in children {
            collect_harmony_nodes(child, out);
        }
    }
}

fn parse_bounds_str(raw: &str) -> Option<Bounds> {
    let inner = raw.trim().strip_prefix('[')?.strip_suffix(']')?;
    let (lt, rb) = inner.split_once("][")?;
    let (l, t) = lt.split_once(',')?;
    let (r, b) = rb.split_once(',')?;
    Some(Bounds {
        left: l.trim().parse().ok()?,
        top: t.trim().parse().ok()?,
        right: r.trim().parse().ok()?,
        bottom: b.trim().parse().ok()?,
    })
}

fn opt_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn viewport_from_nodes(nodes: &[MobileNode]) -> Option<(u32, u32)> {
    let mut max_w = 0i64;
    let mut max_h = 0i64;
    for node in nodes {
        if let Some(b) = node.bounds {
            max_w = max_w.max(b.right);
            max_h = max_h.max(b.bottom);
        }
    }
    match (u32::try_from(max_w), u32::try_from(max_h)) {
        (Ok(w), Ok(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct Locator {
    text: Option<String>,
    contains: Option<String>,
    resource_id: Option<String>,
    content_desc: Option<String>,
    class: Option<String>,
    nth: Option<usize>,
}

fn parse_locator(args: &Map<String, Value>) -> Result<Option<Locator>, (i64, String)> {
    let text = opt_str(args.get("text"));
    let contains = opt_str(args.get("contains"));
    let resource_id = opt_str(args.get("resource_id"));
    let content_desc = opt_str(args.get("content_desc"));
    let class = opt_str(args.get("class"));
    let nth = match args.get("nth") {
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or((-32602, "`nth` must be a non-negative integer".to_string()))?,
        ),
        None => None,
    };
    let primary_count = usize::from(text.is_some())
        + usize::from(contains.is_some())
        + usize::from(resource_id.is_some())
        + usize::from(content_desc.is_some());
    if primary_count > 1 {
        return Err((
            -32602,
            "give at most one of `text`, `contains`, `resource_id`, or `content_desc`".to_string(),
        ));
    }
    if primary_count == 0 && class.is_none() {
        if nth.is_some() {
            return Err((
                -32602,
                "`nth` requires at least one locator field (`text`, `contains`, `resource_id`, `content_desc`, or `class`)"
                    .to_string(),
            ));
        }
        return Ok(None);
    }
    Ok(Some(Locator {
        text,
        contains,
        resource_id,
        content_desc,
        class,
        nth,
    }))
}

fn parse_locator_value(val: &Value) -> Result<Locator, (i64, String)> {
    let obj = val
        .as_object()
        .ok_or((-32000, "synthesized locator must be an object".to_string()))?;
    parse_locator(obj)?.ok_or((-32000, "synthesized locator is empty".to_string()))
}

fn matches_locator(node: &MobileNode, loc: &Locator) -> bool {
    if let Some(wanted) = &loc.class
        && node.class.as_deref() != Some(wanted.as_str())
    {
        return false;
    }
    if let Some(wanted) = &loc.text {
        return !node.password && node.text.as_deref() == Some(wanted.as_str());
    }
    if let Some(sub) = &loc.contains {
        return (!node.password
            && node
                .text
                .as_deref()
                .is_some_and(|t| t.contains(sub.as_str())))
            || node
                .content_desc
                .as_deref()
                .is_some_and(|d| d.contains(sub.as_str()));
    }
    if let Some(id) = &loc.resource_id {
        return node.resource_id.as_deref() == Some(id.as_str());
    }
    if let Some(desc) = &loc.content_desc {
        return node.content_desc.as_deref() == Some(desc.as_str());
    }
    true
}

fn resolve_node<'a>(
    nodes: &'a [MobileNode],
    loc: &Locator,
) -> Result<&'a MobileNode, (i64, String)> {
    let matched: Vec<&MobileNode> = nodes.iter().filter(|n| matches_locator(n, loc)).collect();
    if matched.is_empty() {
        return Err((
            -32000,
            format!("no HarmonyOS node matched locator ({} nodes)", nodes.len()),
        ));
    }
    if let Some(nth) = loc.nth {
        return matched.get(nth).copied().ok_or((
            -32000,
            format!(
                "`nth` {nth} is out of range (matched {} nodes)",
                matched.len()
            ),
        ));
    }
    if matched.len() > 1 {
        return Err((
            -32000,
            format!(
                "locator matched {} HarmonyOS nodes; pass `nth` (0-based) or `class`",
                matched.len()
            ),
        ));
    }
    Ok(matched[0])
}

fn synthesize_locator(nodes: &[MobileNode], idx: usize) -> Option<(Value, bool)> {
    let node = nodes.get(idx)?;
    if let Some(id) = &node.resource_id {
        let matches: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.resource_id.as_deref() == Some(id.as_str()))
            .map(|(i, _)| i)
            .collect();
        if matches.len() == 1 {
            return Some((json!({ "resource_id": id }), false));
        }
        if let Some(pos) = matches.iter().position(|&i| i == idx) {
            return Some((json!({ "resource_id": id, "nth": pos }), false));
        }
    }
    if !node.password
        && let Some(text) = &node.text
    {
        let matches: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| !n.password && n.text.as_deref() == Some(text.as_str()))
            .map(|(i, _)| i)
            .collect();
        if matches.len() == 1 {
            return Some((json!({ "text": text }), false));
        }
        if let Some(pos) = matches.iter().position(|&i| i == idx) {
            return Some((json!({ "text": text, "nth": pos }), false));
        }
    }
    if let Some(class) = &node.class {
        let matches: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.class.as_deref() == Some(class.as_str()))
            .map(|(i, _)| i)
            .collect();
        if let Some(pos) = matches.iter().position(|&i| i == idx) {
            return Some((json!({ "class": class, "nth": pos }), true));
        }
    }
    None
}

fn build_snapshot_elements(nodes: &[MobileNode], max_nodes: usize) -> (Vec<Value>, Vec<RefEntry>) {
    let mut elements = Vec::new();
    let mut refs = Vec::new();
    for (idx, node) in nodes.iter().enumerate() {
        if elements.len() >= max_nodes {
            break;
        }
        let Some(bounds) = node.bounds else {
            continue;
        };
        if bounds.area() <= 0 {
            continue;
        }
        let informative = node.clickable
            || node.password
            || node.text.is_some()
            || node.resource_id.is_some()
            || node.content_desc.is_some();
        if !informative {
            continue;
        }
        let Some((locator, fragile)) = synthesize_locator(nodes, idx) else {
            continue;
        };
        let ref_id = format!("e{}", refs.len() + 1);
        let (cx, cy) = bounds.center();
        elements.push(json!({
            "ref": ref_id,
            "class": node.class,
            "text": if node.password { Value::Null } else { json!(node.text) },
            "resource_id": node.resource_id,
            "content_desc": node.content_desc,
            "clickable": node.clickable,
            "password": node.password,
            "center": { "x": cx, "y": cy },
            "bounds": bounds.to_json(),
        }));
        refs.push(RefEntry {
            ref_id,
            locator,
            fragile,
            bounds,
        });
    }
    (elements, refs)
}

fn node_at_point(
    nodes: &[MobileNode],
    x: f64,
    y: f64,
    viewport: Option<(u32, u32)>,
) -> Option<usize> {
    let vp_area = viewport
        .map(|(w, h)| i64::from(w).saturating_mul(i64::from(h)))
        .unwrap_or(0);
    let mut best: Option<(usize, i64)> = None;
    for (idx, node) in nodes.iter().enumerate() {
        let Some(b) = node.bounds else {
            continue;
        };
        let area = b.area();
        if area <= 0 || !b.contains(x, y) {
            continue;
        }
        let is_container = node
            .class
            .as_deref()
            .is_some_and(|c| matches!(c, "root" | "WindowScene" | "Column" | "Flex" | "Web"));
        if is_container && vp_area > 0 && area * 10 > vp_area * 7 {
            continue;
        }
        if best.is_none_or(|(_, best_area)| area < best_area) {
            best = Some((idx, area));
        }
    }
    best.map(|(idx, _)| idx)
}

fn lookup_ref<'a>(refs: &'a [RefEntry], ref_id: &str) -> Result<&'a RefEntry, (i64, String)> {
    refs.iter()
        .find(|r| r.ref_id == ref_id.trim())
        .ok_or((-32000, format!("unknown HarmonyOS snapshot ref `{ref_id}`")))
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

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
