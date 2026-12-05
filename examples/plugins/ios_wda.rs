//! Reference external `--plugin` driver for iOS via WebDriverAgent (WDA).
//!
//! Speaks `do-anything`'s newline-delimited stdio JSON-RPC 2.0 plugin protocol
//! and translates the shared mobile step contract (`ios.*`) into WDA HTTP calls
//! over loopback/LAN (`DA_IOS_WDA_URL`, default `http://127.0.0.1:8100`).
//!
//! Uses only `std` and `serde_json` so it builds without extra crates on Linux,
//! macOS, and Windows:
//!
//! ```sh
//! cargo build --release --bin da-plugin-ios
//! da run --plugin target/release/da-plugin-ios case.yaml
//! ```

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

const DEFAULT_WDA_URL: &str = "http://127.0.0.1:8100";
const WDA_URL_ENV: &str = "DA_IOS_WDA_URL";
const SESSION_KIND: &str = "ios";
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_WAIT_POLL_MS: u64 = 300;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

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
struct IosSessionState {
    wda_url: String,
    wda_session_id: Option<String>,
    viewport: Option<(u32, u32)>,
    nodes: Vec<MobileNode>,
    refs: Vec<RefEntry>,
}

impl IosSessionState {
    fn new(wda_url: String) -> Self {
        Self {
            wda_url,
            wda_session_id: None,
            viewport: None,
            nodes: Vec::new(),
            refs: Vec::new(),
        }
    }

    fn to_handle(&self) -> Value {
        json!({
            "wda_url": self.wda_url,
            "wda_session_id": self.wda_session_id,
            "viewport": self.viewport.map(|(w, h)| json!([w, h])),
            "refs": self.refs.iter().map(RefEntry::to_json).collect::<Vec<_>>(),
        })
    }

    fn from_handle(handle: &Value) -> Self {
        let url = handle
            .get("wda_url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(default_wda_url);
        let mut state = Self::new(url);
        state.wda_session_id = handle
            .get("wda_session_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(arr) = handle.get("viewport").and_then(Value::as_array)
            && arr.len() == 2
            && let (Some(w), Some(h)) = (arr[0].as_u64(), arr[1].as_u64())
            && let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h))
        {
            state.viewport = Some((w, h));
        }
        if let Some(arr) = handle.get("refs").and_then(Value::as_array) {
            state.refs = arr.iter().filter_map(RefEntry::from_json).collect();
        }
        state
    }

    fn ensure_wda_session(&mut self) -> Result<String, (i64, String)> {
        if let Some(id) = &self.wda_session_id {
            return Ok(id.clone());
        }
        let body = json!({ "capabilities": {} });
        let resp = wda_request(&self.wda_url, "POST", "/session", Some(&body))?;
        let id = resp
            .get("sessionId")
            .and_then(Value::as_str)
            .or_else(|| {
                resp.get("value")
                    .and_then(|v| v.get("sessionId"))
                    .and_then(Value::as_str)
            })
            .ok_or_else(|| {
                (
                    -32000,
                    format!("WDA POST /session returned no sessionId: {resp}"),
                )
            })?
            .to_string();
        self.wda_session_id = Some(id.clone());
        Ok(id)
    }

    fn refresh_nodes(&mut self) -> Result<Vec<MobileNode>, (i64, String)> {
        let resp = wda_request(&self.wda_url, "GET", "/source?format=json", None)?;
        let tree = resp.get("value").unwrap_or(&resp);
        let mut nodes = Vec::new();
        collect_wda_nodes(tree, &mut nodes);
        if let Some(dims) = viewport_from_nodes(&nodes) {
            self.viewport = Some(dims);
        }
        self.nodes = nodes.clone();
        Ok(nodes)
    }

    fn attach_viewport(&self, bounds: &mut Value) {
        if let Some((w, h)) = self.viewport
            && let Value::Object(map) = bounds
        {
            map.insert("viewport".to_string(), json!({ "width": w, "height": h }));
        }
    }
}

fn default_wda_url() -> String {
    std::env::var(WDA_URL_ENV)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_WDA_URL.to_string())
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut sessions: BTreeMap<String, IosSessionState> = BTreeMap::new();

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
        "wda_url".to_string(),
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
    lp_props.insert(
        "duration_ms".to_string(),
        json!({"type": "integer", "minimum": 200, "maximum": 10000}),
    );

    json!({
        "name": "da-plugin-ios",
        "version": "0.1.0",
        "sessions": [
            { "kind": SESSION_KIND, "detachable": true }
        ],
        "steps": [
            {
                "name": "ios.devices",
                "summary": "Checks WebDriverAgent `/status` and returns device readiness and OS metadata.",
                "allow_retry": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "wda_url": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "ios.launch",
                "summary": "Launches an iOS application by `bundle_id` via WebDriverAgent.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["bundle_id"],
                    "properties": {
                        "bundle_id": { "type": "string", "minLength": 1 },
                        "wda_url": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "ios.stop",
                "summary": "Terminates an iOS application by `bundle_id` via WebDriverAgent.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["bundle_id"],
                    "properties": {
                        "bundle_id": { "type": "string", "minLength": 1 },
                        "wda_url": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "ios.dump",
                "summary": "Fetches the WDA accessibility tree and optionally resolves one node.",
                "allow_retry": true,
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": loc_props
                }
            },
            {
                "name": "ios.tap",
                "summary": "Taps screen coordinates (`x`, `y`) via WebDriverAgent.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["x", "y"],
                    "properties": {
                        "x": { "type": "integer", "minimum": 0 },
                        "y": { "type": "integer", "minimum": 0 },
                        "wda_url": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "ios.tap_on",
                "summary": "Resolves one accessible node by locator and taps its center.",
                "session_kind": SESSION_KIND,
                "session_ref": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": loc_props
                }
            },
            {
                "name": "ios.long_press",
                "summary": "Presses and holds coordinates (`x`, `y`) or a located node for `duration_ms` milliseconds.",
                "session_kind": SESSION_KIND,
                "session_ref": true,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": lp_props
                }
            },
            {
                "name": "ios.input_text",
                "summary": "Types `text` into the focused iOS control via WDA `/wda/keys`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["text"],
                    "properties": {
                        "text": { "type": "string", "minLength": 1 },
                        "wda_url": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "ios.swipe",
                "summary": "Drags from (`from_x`, `from_y`) to (`to_x`, `to_y`) over `duration_ms` milliseconds.",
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
                        "duration_ms": { "type": "integer", "minimum": 1, "maximum": 60000 },
                        "wda_url": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "ios.press",
                "summary": "Presses a hardware iOS button (`home`, `volumeUp`, `volumeDown`).",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["key"],
                    "properties": {
                        "key": { "type": "string", "enum": ["home", "volumeUp", "volumeDown"] },
                        "wda_url": { "type": "string", "minLength": 1 }
                    }
                }
            },
            {
                "name": "ios.read",
                "summary": "Resolves one accessible iOS node and returns its text, identifiers, and geometry.",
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
                "name": "ios.wait",
                "summary": "Polls the WDA tree until a node becomes `present` or `gone`, or sleeps `ms` milliseconds.",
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
                "name": "ios.screenshot",
                "summary": "Captures a PNG screenshot from WDA `/screenshot` and writes it to `path`.",
                "session_kind": SESSION_KIND,
                "args_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "wda_url": { "type": "string", "minLength": 1 }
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
        "ios.devices" => Ok(json!({"valid": true})),
        "ios.launch" | "ios.stop" => {
            require_non_empty_str(args, "bundle_id")?;
            Ok(json!({"valid": true}))
        }
        "ios.tap" => {
            require_u64(args, "x")?;
            require_u64(args, "y")?;
            Ok(json!({"valid": true}))
        }
        "ios.input_text" => {
            require_non_empty_str(args, "text")?;
            Ok(json!({"valid": true}))
        }
        "ios.swipe" => {
            for field in ["from_x", "from_y", "to_x", "to_y"] {
                require_u64(args, field)?;
            }
            Ok(json!({"valid": true}))
        }
        "ios.press" => {
            let key = require_non_empty_str(args, "key")?;
            if !matches!(key, "home" | "volumeUp" | "volumeDown") {
                return Err((
                    -32602,
                    format!("unsupported iOS key `{key}`; use `home`, `volumeUp`, or `volumeDown`"),
                ));
            }
            Ok(json!({"valid": true}))
        }
        "ios.screenshot" => {
            require_non_empty_str(args, "path")?;
            Ok(json!({"valid": true}))
        }
        "ios.dump" => {
            let _ = parse_locator(args)?;
            Ok(json!({"valid": true}))
        }
        "ios.tap_on" | "ios.read" => {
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
        "ios.long_press" => {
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
                        "`ios.long_press` accepts either (`x`, `y`) or a locator, not both"
                            .to_string(),
                    ));
                }
            } else if loc.is_none() {
                return Err((
                    -32602,
                    "`ios.long_press` requires (`x`, `y`) or a node locator".to_string(),
                ));
            }
            Ok(json!({"valid": true}))
        }
        "ios.wait" => {
            if in_session && args.contains_key("ref") {
                require_non_empty_str(args, "ref")?;
                return Ok(json!({"valid": true}));
            }
            let has_ms = args.contains_key("ms");
            let loc = parse_locator(args)?;
            if has_ms == loc.is_some() {
                return Err((
                    -32602,
                    "`ios.wait` requires either `ms` or a node locator, not both".to_string(),
                ));
            }
            Ok(json!({"valid": true}))
        }
        other => Err((-32602, format!("unknown step `{other}`"))),
    }
}

fn run_step(
    params: &Value,
    sessions: &mut BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let step = params
        .get("step")
        .and_then(Value::as_str)
        .ok_or((-32602, "missing `step`".to_string()))?;
    let args = params
        .get("args")
        .and_then(Value::as_object)
        .ok_or((-32602, "`args` must be an object".to_string()))?;

    let arg_url = args
        .get("wda_url")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());

    if step == "ios.devices" {
        let url = arg_url.unwrap_or_else(default_wda_url);
        let status = wda_request(&url, "GET", "/status", None)?;
        let value = status.get("value").cloned().unwrap_or(status);
        let ready = value.get("ready").and_then(Value::as_bool).unwrap_or(true);
        let os = value.get("os").cloned().unwrap_or(Value::Null);
        return Ok(json!({
            "result": {
                "ready": ready,
                "wda_url": url,
                "os": os,
            }
        }));
    }

    let handle_in = params
        .get("session")
        .and_then(|s| s.get("handle"))
        .cloned()
        .unwrap_or(Value::Null);
    let session_key = handle_in
        .get("wda_session_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();

    let mut state = sessions
        .remove(&session_key)
        .unwrap_or_else(|| IosSessionState::from_handle(&handle_in));
    if let Some(url) = arg_url {
        state.wda_url = url;
    }

    let mut target_bounds: Option<Value> = None;
    let mut step_metadata: Option<Value> = None;

    let result = match step {
        "ios.launch" => {
            let bundle_id = require_non_empty_str(args, "bundle_id")?;
            let sid = state.ensure_wda_session()?;
            wda_request(
                &state.wda_url,
                "POST",
                &format!("/session/{sid}/wda/apps/launch"),
                Some(&json!({ "bundleId": bundle_id })),
            )?;
            json!({ "bundle_id": bundle_id, "session_id": sid })
        }
        "ios.stop" => {
            let bundle_id = require_non_empty_str(args, "bundle_id")?;
            let sid = state.ensure_wda_session()?;
            wda_request(
                &state.wda_url,
                "POST",
                &format!("/session/{sid}/wda/apps/terminate"),
                Some(&json!({ "bundleId": bundle_id })),
            )?;
            json!({ "bundle_id": bundle_id, "stopped": true })
        }
        "ios.dump" => {
            let _ = state.ensure_wda_session()?;
            let nodes = state.refresh_nodes()?;
            let mut out = json!({
                "count": nodes.len(),
                "nodes": nodes.iter().map(MobileNode::to_json).collect::<Vec<_>>(),
            });
            if let Some(loc) = parse_locator(args)? {
                let target = resolve_node(&nodes, &loc)?;
                out["target"] = target.to_json();
            }
            out
        }
        "ios.tap" => {
            let x = require_u64(args, "x")?;
            let y = require_u64(args, "y")?;
            let sid = state.ensure_wda_session()?;
            wda_request(
                &state.wda_url,
                "POST",
                &format!("/session/{sid}/wda/tap/0"),
                Some(&json!({ "x": x, "y": y })),
            )?;
            let mut tb = json!({
                "x": x, "y": y, "width": 0, "height": 0,
                "point": { "x": x, "y": y },
            });
            state.attach_viewport(&mut tb);
            target_bounds = Some(tb);
            json!({ "x": x, "y": y })
        }
        "ios.tap_on" => {
            let sid = state.ensure_wda_session()?;
            if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
                let entry = lookup_ref(&state.refs, ref_id)?.clone();
                let (x, y) = entry.bounds.center();
                wda_request(
                    &state.wda_url,
                    "POST",
                    &format!("/session/{sid}/wda/tap/0"),
                    Some(&json!({ "x": x, "y": y })),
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
            } else {
                let loc = parse_locator(args)?.ok_or((-32602, "missing locator".to_string()))?;
                let nodes = state.refresh_nodes()?;
                let node = resolve_node(&nodes, &loc)?;
                let bounds = node
                    .bounds
                    .ok_or((-32000, "matched iOS node has no bounds".to_string()))?;
                let (x, y) = bounds.center();
                wda_request(
                    &state.wda_url,
                    "POST",
                    &format!("/session/{sid}/wda/tap/0"),
                    Some(&json!({ "x": x, "y": y })),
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
        "ios.long_press" => {
            let sid = state.ensure_wda_session()?;
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(800);
            let duration_secs = duration_ms as f64 / 1000.0;
            if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
                let entry = lookup_ref(&state.refs, ref_id)?.clone();
                let (x, y) = entry.bounds.center();
                wda_request(
                    &state.wda_url,
                    "POST",
                    &format!("/session/{sid}/wda/touchAndHold"),
                    Some(&json!({ "x": x, "y": y, "duration": duration_secs })),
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
                json!({ "ref": entry.ref_id, "center": { "x": x, "y": y }, "duration_ms": duration_ms })
            } else if let (Some(x), Some(y)) = (
                args.get("x").and_then(Value::as_u64),
                args.get("y").and_then(Value::as_u64),
            ) {
                wda_request(
                    &state.wda_url,
                    "POST",
                    &format!("/session/{sid}/wda/touchAndHold"),
                    Some(&json!({ "x": x, "y": y, "duration": duration_secs })),
                )?;
                let mut tb = json!({
                    "x": x, "y": y, "width": 0, "height": 0,
                    "point": { "x": x, "y": y },
                });
                state.attach_viewport(&mut tb);
                target_bounds = Some(tb);
                json!({ "x": x, "y": y, "duration_ms": duration_ms })
            } else {
                let loc = parse_locator(args)?.ok_or((-32602, "missing locator".to_string()))?;
                let nodes = state.refresh_nodes()?;
                let node = resolve_node(&nodes, &loc)?;
                let bounds = node
                    .bounds
                    .ok_or((-32000, "matched iOS node has no bounds".to_string()))?;
                let (x, y) = bounds.center();
                wda_request(
                    &state.wda_url,
                    "POST",
                    &format!("/session/{sid}/wda/touchAndHold"),
                    Some(&json!({ "x": x, "y": y, "duration": duration_secs })),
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
                json!({ "target": node.to_json(), "center": { "x": x, "y": y }, "duration_ms": duration_ms })
            }
        }
        "ios.input_text" => {
            let text = require_non_empty_str(args, "text")?;
            let sid = state.ensure_wda_session()?;
            let chars: Vec<String> = text.chars().map(|c| c.to_string()).collect();
            wda_request(
                &state.wda_url,
                "POST",
                &format!("/session/{sid}/wda/keys"),
                Some(&json!({ "value": chars })),
            )?;
            json!({ "characters": text.chars().count() })
        }
        "ios.swipe" => {
            let fx = require_u64(args, "from_x")?;
            let fy = require_u64(args, "from_y")?;
            let tx = require_u64(args, "to_x")?;
            let ty = require_u64(args, "to_y")?;
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(300);
            let sid = state.ensure_wda_session()?;
            wda_request(
                &state.wda_url,
                "POST",
                &format!("/session/{sid}/wda/dragfromtoforduration"),
                Some(&json!({
                    "fromX": fx,
                    "fromY": fy,
                    "toX": tx,
                    "toY": ty,
                    "duration": duration_ms as f64 / 1000.0,
                })),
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
                "duration_ms": duration_ms,
            })
        }
        "ios.press" => {
            let key = require_non_empty_str(args, "key")?;
            let sid = state.ensure_wda_session()?;
            wda_request(
                &state.wda_url,
                "POST",
                &format!("/session/{sid}/wda/pressButton"),
                Some(&json!({ "name": key })),
            )?;
            json!({ "key": key })
        }
        "ios.read" => {
            let _ = state.ensure_wda_session()?;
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
        "ios.wait" => {
            let _ = state.ensure_wda_session()?;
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
                                "`ios.wait` timed out after {timeout_ms} ms ({attempts} attempts)"
                            ),
                        ));
                    }
                    thread::sleep(Duration::from_millis(poll_ms));
                }
            }
        }
        "ios.screenshot" => {
            let path = PathBuf::from(require_non_empty_str(args, "path")?);
            let _ = state.ensure_wda_session()?;
            let (b64, png) = fetch_wda_screenshot(&state.wda_url)?;
            let _ = b64;
            if let Some(dims) = png_dimensions(&png) {
                state.viewport = Some(dims);
            }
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
        .wda_session_id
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
    sessions: &mut BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("wda_session_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| IosSessionState::from_handle(&handle));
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
    sessions: &mut BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("wda_session_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| IosSessionState::from_handle(&handle));
    let (b64, png) = fetch_wda_screenshot(&state.wda_url)?;
    let (width, height) = png_dimensions(&png)
        .or(state.viewport)
        .unwrap_or((390, 844));
    state.viewport = Some((width, height));
    sessions.insert(key, state);
    Ok(json!({
        "png_base64": b64,
        "width": width,
        "height": height,
    }))
}

fn handle_synthesize_ref(
    params: &Value,
    sessions: &BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("wda_session_id")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let ref_id = params
        .get("ref")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let state = sessions
        .get(key)
        .cloned()
        .unwrap_or_else(|| IosSessionState::from_handle(&handle));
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
    sessions: &mut BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("wda_session_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let x = params.get("x").and_then(Value::as_f64).unwrap_or(-1.0);
    let y = params.get("y").and_then(Value::as_f64).unwrap_or(-1.0);
    let mut state = sessions
        .remove(&key)
        .unwrap_or_else(|| IosSessionState::from_handle(&handle));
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
    sessions: &mut BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let state = sessions
        .get(
            handle
                .get("wda_session_id")
                .and_then(Value::as_str)
                .unwrap_or("default"),
        )
        .cloned()
        .unwrap_or_else(|| IosSessionState::from_handle(&handle));
    match fetch_wda_screenshot(&state.wda_url) {
        Ok((b64, _)) => Ok(json!({
            "files": [{ "name": "screenshot.png", "bytes_base64": b64 }]
        })),
        Err(_) => Ok(json!({ "files": [] })),
    }
}

fn handle_detach(
    params: &Value,
    sessions: &BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("wda_session_id")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let out = sessions
        .get(key)
        .map(IosSessionState::to_handle)
        .unwrap_or(handle);
    Ok(json!({ "handle": out }))
}

fn handle_reattach(
    params: &Value,
    sessions: &mut BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let state = IosSessionState::from_handle(&handle);
    let key = state
        .wda_session_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let out = state.to_handle();
    sessions.insert(key, state);
    Ok(json!({ "handle": out }))
}

fn handle_close(
    params: &Value,
    sessions: &mut BTreeMap<String, IosSessionState>,
) -> Result<Value, (i64, String)> {
    let handle = params.get("handle").cloned().unwrap_or(Value::Null);
    let key = handle
        .get("wda_session_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let state = sessions
        .remove(&key)
        .unwrap_or_else(|| IosSessionState::from_handle(&handle));
    if let Some(sid) = &state.wda_session_id {
        let _ = wda_request(&state.wda_url, "DELETE", &format!("/session/{sid}"), None);
    }
    Ok(json!({ "closed": true }))
}

// =========================================================================
// WDA tree parsing, locator resolution, synthesis, and minimal HTTP/1.1 client
// =========================================================================

fn collect_wda_nodes(node: &Value, out: &mut Vec<MobileNode>) {
    let Some(obj) = node.as_object() else {
        return;
    };
    let class = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let password = class
        .as_deref()
        .is_some_and(|c| c.contains("SecureTextField"));
    let label = opt_str(obj.get("label"));
    let name = opt_str(obj.get("name"));
    let raw_val = opt_str(obj.get("value"));
    let text = if password {
        None
    } else {
        label.clone().or(raw_val)
    };
    let bounds = obj.get("rect").and_then(|r| {
        let x = r.get("x").and_then(Value::as_i64)?;
        let y = r.get("y").and_then(Value::as_i64)?;
        let w = r.get("width").and_then(Value::as_i64)?;
        let h = r.get("height").and_then(Value::as_i64)?;
        Some(Bounds {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        })
    });
    let clickable = obj
        .get("isEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
        && class.as_deref().is_some_and(|c| {
            c.contains("Button")
                || c.contains("TextField")
                || c.contains("SearchField")
                || c.contains("Switch")
                || c.contains("Cell")
                || c.contains("Link")
        });
    out.push(MobileNode {
        text,
        resource_id: name,
        content_desc: label,
        class,
        bounds,
        clickable,
        password,
    });
    if let Some(children) = obj.get("children").and_then(Value::as_array) {
        for child in children {
            collect_wda_nodes(child, out);
        }
    }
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

fn matches_class(actual: Option<&str>, wanted: &str) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    actual == wanted || actual.strip_prefix("XCUIElementType") == Some(wanted)
}

fn matches_locator(node: &MobileNode, loc: &Locator) -> bool {
    if let Some(wanted) = &loc.class
        && !matches_class(node.class.as_deref(), wanted)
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
            format!("no iOS node matched locator ({} nodes)", nodes.len()),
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
                "locator matched {} iOS nodes; pass `nth` (0-based) or `class`",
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
        let short = class.strip_prefix("XCUIElementType").unwrap_or(class);
        let matches: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| matches_class(n.class.as_deref(), short))
            .map(|(i, _)| i)
            .collect();
        if let Some(pos) = matches.iter().position(|&i| i == idx) {
            return Some((json!({ "class": short, "nth": pos }), true));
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
        let is_container = node.class.as_deref().is_some_and(|c| {
            c.contains("Application") || c.contains("Window") || c.contains("WebView")
        });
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
        .ok_or((-32000, format!("unknown iOS snapshot ref `{ref_id}`")))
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

fn fetch_wda_screenshot(wda_url: &str) -> Result<(String, Vec<u8>), (i64, String)> {
    let resp = wda_request(wda_url, "GET", "/screenshot", None)?;
    let b64 = resp
        .get("value")
        .and_then(Value::as_str)
        .ok_or((
            -32000,
            "WDA GET /screenshot returned no base64 `value`".to_string(),
        ))?
        .to_string();
    let png =
        decode_base64(&b64).map_err(|e| (-32000, format!("invalid WDA screenshot base64: {e}")))?;
    Ok((b64, png))
}

fn wda_request(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, (i64, String)> {
    let stripped = base_url.strip_prefix("http://").ok_or((
        -32000,
        format!("WDA URL `{base_url}` must start with `http://`"),
    ))?;
    let (host_port, prefix) = match stripped.split_once('/') {
        Some((hp, rest)) => (hp, format!("/{}", rest.trim_end_matches('/'))),
        None => (stripped, String::new()),
    };
    let full_path = format!("{prefix}{path}");
    let mut stream = TcpStream::connect(host_port).map_err(|e| {
        (
            -32000,
            format!("could not connect to WDA at `{host_port}`: {e}"),
        )
    })?;
    let _ = stream.set_read_timeout(Some(HTTP_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_TIMEOUT));

    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).map_err(|e| {
        (
            -32000,
            format!("could not send WDA request `{method} {path}`: {e}"),
        )
    })?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| (-32000, format!("could not read WDA response status: {e}")))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or((
            -32000,
            format!("malformed WDA HTTP status `{}`", status_line.trim()),
        ))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| (-32000, format!("could not read WDA header: {e}")))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let raw_body = if chunked {
        read_chunked(&mut reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .map_err(|e| (-32000, format!("could not read WDA body: {e}")))?;
        buf
    } else {
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .map_err(|e| (-32000, format!("could not read WDA body: {e}")))?;
        buf
    };

    let body_text = String::from_utf8_lossy(&raw_body);
    if status_code >= 400 {
        return Err((
            -32000,
            format!("WDA `{method} {path}` returned HTTP {status_code}: {body_text}"),
        ));
    }
    if body_text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&body_text).map_err(|e| {
        (
            -32000,
            format!("WDA `{method} {path}` returned non-JSON: {e}"),
        )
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
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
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
