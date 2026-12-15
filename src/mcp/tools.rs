//! The base tools `da mcp` exposes (and optional model tools when configured)
//! and how each one reaches the session engine.
//!
//! The base list is fixed at six on purpose: one tool per registered step would
//! grow with every driver and would differ between builds, which spends a
//! model's context on tool descriptions it cannot use. Instead `step` takes the
//! same `use`/`with`/`expect`/`save` shape a case file holds and validates it
//! with the case parser, so a new driver needs no protocol change. When model
//! access is enabled, `definitions_for` appends `select_ref`, `locate`,
//! `judge`, `extract`, and `act`.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::core::case::{self, CaseError, LoadedCase};
use crate::core::events::EventBus;
use crate::core::filter::Filters;
use crate::core::output::{self, Format};
use crate::core::registry::Registry;
use crate::core::report::RunOutcome;
use crate::core::secrets::Secrets;
use crate::session::export::ExportOptions;
use crate::session::model_hook::{
    BuiltinModelSpec, CoordMode, DEFAULT_HOOK_TIMEOUT_MS, ModelHookSpec, VALID_COORD_MODES,
    validate_reasoning_effort,
};
use crate::session::{
    self, ActOptions, ActRequest, DEFAULT_ACT_MAX_STEPS, DEFAULT_REPLAY_HEAL_MAX_STEPS,
    DEFAULT_WAIT_FOR_INTERVAL_MS, DEFAULT_WAIT_FOR_TIMEOUT_MS, ExtractRequest, JudgeRequest,
    LocateRequest, MAX_ACT_MAX_STEPS, MAX_WAIT_FOR_TIMEOUT_MS, MIN_WAIT_FOR_INTERVAL_MS,
    ReplayOnFailure, ReplayRequest, SelectRefAction, SelectRefRequest, SessionRequest, StepInput,
    WaitForRequest,
};

/// Names of the base tools, in the order `tools/list` reports them without server model config.
pub const NAMES: [&str; 11] = [
    "session_start",
    "step",
    "snapshot",
    "freeze_context",
    "unfreeze_context",
    "pause_for_human",
    "resume",
    "replay",
    "export",
    "run",
    "session_stop",
];

/// Names of all tools exposed when `--model-hook`, `--model`, or `DA_MODEL` is configured on `da mcp`.
pub const ALL_NAMES: [&str; 17] = [
    "session_start",
    "step",
    "snapshot",
    "freeze_context",
    "unfreeze_context",
    "pause_for_human",
    "resume",
    "select_ref",
    "locate",
    "judge",
    "extract",
    "act",
    "wait_for",
    "replay",
    "export",
    "run",
    "session_stop",
];

/// What one `tools/call` needs from the server that owns it.
pub struct Context<'a> {
    /// Steps, observers and detachable sessions this build registered.
    pub registry: &'a Registry,
    /// Directory that stores session state.
    pub sessions_dir: &'a Path,
    /// Idle timeout `session_start` applies, in milliseconds.
    pub idle_timeout_ms: u64,
    /// Optional server-default model hook configured on `da mcp`.
    pub model_hook: Option<&'a ModelHookSpec>,
    /// Optional server-default built-in model access configuration on `da mcp`.
    pub model: Option<&'a BuiltinModelSpec>,
    /// Absolute paths of the explicit plugins this server was started with.
    pub plugins: &'a [String],
}

/// The result of one tool call, before redaction and framing.
pub struct ToolOutcome {
    /// The JSON document the caller reads.
    pub payload: Value,
    /// Whether the call failed, which MCP reports as `isError`.
    pub is_error: bool,
}

impl ToolOutcome {
    /// A call that could not finish, with a payload that says why.
    fn failed(payload: Value) -> Self {
        Self {
            payload,
            is_error: true,
        }
    }
}

/// Describes the six base tools for `tools/list`.
///
/// Use [`definitions_for`] to include the optional model tools (`select_ref`,
/// `locate`, `judge`, `extract`, `act`). The schemas are written by hand
/// because they describe this protocol, not a step: a step's own arguments
/// schema comes from the registry and is echoed back when a `step` call is
/// refused.
pub fn definitions() -> Vec<Value> {
    vec![
        session_start_definition(),
        step_definition(),
        snapshot_definition(),
        freeze_context_definition(),
        unfreeze_context_definition(),
        pause_for_human_definition(),
        resume_definition(),
        replay_definition(),
        export_definition(),
        run_definition(),
        session_stop_definition(),
    ]
}

fn session_start_definition() -> Value {
    json!({
        "name": "session_start",
        "description": "Starts an interactive session and returns its `session_id`. The session keeps live resources such as a browser open across calls and stores its state under `.da/sessions`.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "preview_frames": {
                    "type": "boolean",
                    "description": "When true, atomically write input-masked `.da/sessions/<id>/preview.png` and `preview.json` after mutating UI steps without adding base64 images to LLM `content`.",
                },
                "model_hook": {
                    "type": "string",
                    "description": "Optional external JSON-RPC 2.0 model hook executable persisted for `select_ref`, `locate`, and `judge`.",
                },
                "model_hook_args": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional arguments passed to `model_hook`.",
                },
                "model": {
                    "type": "string",
                    "description": "Optional built-in `genai` model identifier (`openai::gpt-4o-mini`, `deepseek::deepseek-chat`, `omlx::ui-tars-1.5-7b`, ...).",
                },
                "model_adapter": {
                    "type": "string",
                    "description": "Optional `genai` adapter override (`openai`, `openai_resp`, `anthropic`, `gemini`, `deepseek`, `ollama`, `omlx`, `genai_<n>`, ...).",
                },
                "model_endpoint": {
                    "type": "string",
                    "description": "Optional custom HTTP endpoint URL for `model` (supports `${env:NAME}`).",
                },
                "model_api_key_env": {
                    "type": "string",
                    "description": "Optional environment variable name holding the API key for `model`.",
                },
                "model_reasoning_effort": {
                    "type": "string",
                    "enum": ["none", "zero", "minimal", "low", "medium", "high", "xhigh", "max"],
                    "description": "Optional reasoning effort level forwarded to the built-in `genai` model (`none`/`zero`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`).",
                },
                "model_coord_mode": {
                    "type": "string",
                    "enum": VALID_COORD_MODES,
                    "description": "Optional default visual coordinate adapter for `locate` and `act` (`auto`/`pixels`/`norm1000`/`norm1`/`bbox-pixels`/`bbox-1000`).",
                },
            },
        },
    })
}

fn step_definition() -> Value {
    json!({
        "name": "step",
        "description": "Runs one step in an existing session. `use` names a registered step and `with` holds its arguments, exactly as a case file nests them under the step name; `expect` and `save` behave as in a case file. When the arguments do not satisfy the step's schema, the error result carries that schema so the call can be corrected.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id", "use"],
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "Identifier returned by `session_start`.",
                },
                "use": {
                    "type": "string",
                    "description": "Registered step name, for example `browser.open` or `cli.run`.",
                },
                "with": {
                    "type": "object",
                    "description": "Arguments of the step, as the mapping a case file nests under the step name.",
                },
                "expect": {
                    "type": "array",
                    "description": "Assertions evaluated against the step result, as in a case file.",
                    "items": {"type": "object"},
                },
                "save": {
                    "type": "object",
                    "description": "Variables filled from the step result as `NAME` to JSONPath, as in a case file.",
                    "additionalProperties": {"type": "string"},
                },
            },
        },
    })
}

fn snapshot_definition() -> Value {
    json!({
        "name": "snapshot",
        "description": "Captures an accessibility snapshot of the session's browser without running a step. Only a session with an open browser page can answer; the result is the same compact tree `da session snapshot` prints.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
                "ref": {
                    "type": "string",
                    "description": "Element reference from a previous snapshot to expand within.",
                },
                "max_depth": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum traversal depth, relative to the root or `ref`.",
                },
                "max_nodes": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum nodes included before the tree is truncated.",
                },
            },
        },
    })
}

fn replay_definition() -> Value {
    let mut properties = Map::new();
    properties.insert(
        "session_id".to_string(),
        json!({"type": "string", "description": "Identifier returned by `session_start`."}),
    );
    properties.insert(
        "case".to_string(),
        json!({"type": "string", "description": "Path to a YAML case file to replay inside the live session at 0 tokens."}),
    );
    properties.insert(
        "vars".to_string(),
        json!({"type": "object", "additionalProperties": {"type": ["string", "number", "boolean"]}, "description": "Optional variable overrides merged on top of the case's `vars:` block."}),
    );
    properties.insert(
        "vars_files".to_string(),
        json!({"type": "array", "items": {"type": "string"}, "description": "Optional YAML variable files merged before `vars`."}),
    );
    properties.insert(
        "from_step".to_string(),
        json!({"type": "integer", "minimum": 1, "description": "Optional 1-based first step index to replay (defaults to 1)."}),
    );
    properties.insert(
        "until_step".to_string(),
        json!({"type": "integer", "minimum": 1, "description": "Optional 1-based inclusive last step index to replay (defaults to last step)."}),
    );
    properties.insert(
        "on_failure".to_string(),
        json!({"type": "string", "enum": ["stop", "ai-heal"], "description": "Failure mode: `stop` (default, keeps live session open at the failed step) or `ai-heal` (runs bounded local `act` recovery and continues replaying)."}),
    );
    properties.insert(
        "heal_max_steps".to_string(),
        json!({"type": "integer", "minimum": 1, "maximum": MAX_ACT_MAX_STEPS, "description": "Maximum AI steps spent healing one failed replay step when `on_failure` is `ai-heal` (default 4)."}),
    );
    properties.insert(
        "screenshot".to_string(),
        json!({"type": "boolean", "description": "Attach an input-masked PNG screenshot when `on_failure: ai-heal` triggers on a visual session."}),
    );
    properties.insert(
        "som".to_string(),
        json!({"type": "boolean", "description": "Draw Set-of-Mark badges during `ai-heal` (implies `screenshot: true`)."}),
    );
    properties.insert(
        "coord_mode".to_string(),
        json!({"type": "string", "enum": VALID_COORD_MODES, "description": "Coordinate adapter override during `ai-heal`."}),
    );
    insert_model_call_properties(
        &mut properties,
        "Maximum model/hook runtime per healing call in milliseconds (default 30000).",
    );
    json!({
        "name": "replay",
        "description": "Replays a parameterized YAML case (or 1-based step slice) inside an open session at 0 tokens while keeping live resources and saved variables active for follow-up `step`, `act`, or `export`. Pass `on_failure: \"ai-heal\"` to recover from drifted controls or unexpected popups with bounded AI steps.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id", "case"],
            "properties": properties,
        },
    })
}

fn export_definition() -> Value {
    json!({
        "name": "export",
        "description": "Exports the session's passed steps as one deterministic, replayable YAML case. The YAML is byte for byte what `da session export --yaml` writes for the same steps: transient browser `ref` values become stable locators and `${env:...}` references stay references.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
                "name": {
                    "type": "string",
                    "description": "Case `name:` written into the exported YAML. Defaults to a name derived from the session id.",
                },
                "include_reads": {
                    "type": "boolean",
                    "description": "Include read-only `browser.read` steps that have neither `expect` nor `save`.",
                },
                "out": {
                    "type": "string",
                    "description": "Also write the YAML to this file path.",
                },
            },
        },
    })
}

fn run_definition() -> Value {
    json!({
        "name": "run",
        "description": "Runs case files or directories and returns the same JSON report `da --output json run` prints: one object with every case, step, assertion and the summary.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["paths"],
            "properties": {
                "paths": {
                    "type": "array",
                    "minItems": 1,
                    "items": {"type": "string"},
                    "description": "Case files or directories that contain `.yaml` or `.yml` cases.",
                },
                "vars": {
                    "type": "object",
                    "description": "Case variables that override the ones declared in the case files.",
                    "additionalProperties": {"type": ["string", "number", "boolean"]},
                },
                "jobs": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Runs up to N cases at the same time. Defaults to 1.",
                },
            },
        },
    })
}

fn session_stop_definition() -> Value {
    json!({
        "name": "session_stop",
        "description": "Closes every resource the session holds and removes its state directory, the same cleanup `da session stop` performs.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            },
        },
    })
}

fn freeze_context_definition() -> Value {
    json!({
        "name": "freeze_context",
        "description": "Captures and caches one redacted snapshot and optional input-masked screenshot for consecutive read-only `snapshot`, `select_ref`, `judge`, `extract`, and `locate` calls. Automatically invalidated by any mutating step.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
                "screenshot": {"type": "boolean", "description": "Capture an input-masked screenshot along with the snapshot (default true)."},
            },
        },
    })
}

fn unfreeze_context_definition() -> Value {
    json!({
        "name": "unfreeze_context",
        "description": "Clears any cached frozen exploration context on the session so subsequent queries read live state.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            },
        },
    })
}

fn pause_for_human_definition() -> Value {
    json!({
        "name": "pause_for_human",
        "description": "Pauses an active session for human takeover (`paused_for_human: true`). Queued agent steps are immediately refused until `resume` is called.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
                "reason": {
                    "type": "string",
                    "description": "Optional reason for pausing (for example login, 2FA, or visual confirmation).",
                },
            },
        },
    })
}

fn resume_definition() -> Value {
    json!({
        "name": "resume",
        "description": "Resumes a session paused by `pause_for_human` so agent steps can proceed again.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            },
        },
    })
}

/// Describes `tools/list`, including `select_ref`, `locate`, `judge`, `extract`,
/// and `act` when `--model-hook`, `--model`, or `DA_MODEL` is configured on `da mcp`.
pub fn definitions_for(include_model_hooks: bool) -> Vec<Value> {
    let mut base = definitions();
    if !include_model_hooks {
        return base;
    }
    let hook_defs = model_hook_definitions();
    // Insert right after `resume` (index 7) so exploration tools stay grouped.
    base.splice(7..7, hook_defs);
    base
}

fn insert_model_call_properties(properties: &mut Map<String, Value>, timeout_description: &str) {
    properties.insert(
        "hook".to_string(),
        json!({"type": "string", "description": "Per-call model hook executable override."}),
    );
    properties.insert(
        "hook_args".to_string(),
        json!({"type": "array", "items": {"type": "string"}, "description": "Arguments passed to `hook`."}),
    );
    properties.insert(
        "model".to_string(),
        json!({"type": "string", "description": "Per-call built-in `genai` model override."}),
    );
    properties.insert(
        "adapter".to_string(),
        json!({"type": "string", "description": "Optional `genai` adapter override for `model`."}),
    );
    properties.insert(
        "endpoint".to_string(),
        json!({"type": "string", "description": "Optional custom endpoint URL override for `model` (supports `${env:NAME}`)."}),
    );
    properties.insert(
        "api_key_env".to_string(),
        json!({"type": "string", "description": "Optional environment variable name holding the API key for `model`."}),
    );
    properties.insert(
        "reasoning_effort".to_string(),
        json!({"type": "string", "enum": ["none", "zero", "minimal", "low", "medium", "high", "xhigh", "max"], "description": "Optional reasoning effort level for the built-in `genai` model."}),
    );
    properties.insert(
        "timeout_ms".to_string(),
        json!({"type": "integer", "minimum": 1, "description": timeout_description}),
    );
}

fn model_tool_definition(
    name: &str,
    description: &str,
    required: &[&str],
    extra_properties: Value,
    timeout_description: &str,
) -> Value {
    let mut properties = match extra_properties {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    insert_model_call_properties(&mut properties, timeout_description);
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": required,
            "properties": properties,
        },
    })
}

fn select_ref_definition() -> Value {
    let mut def = model_tool_definition(
        "select_ref",
        "Invokes `model/select_ref` (built-in `genai` model or external JSON-RPC 2.0 hook) over the session's active snapshot candidates, verifies the chosen `ref`, and returns its deterministic `synthesized_locator`.",
        &["session_id", "query"],
        json!({
            "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            "query": {"type": "string", "description": "Natural-language target description (redacted via `Secrets`)."},
            "ref": {"type": "string", "description": "Optional snapshot `ref` to scope candidates within."},
            "max_depth": {"type": "integer", "minimum": 1, "description": "Maximum snapshot traversal depth."},
            "max_nodes": {"type": "integer", "minimum": 1, "description": "Maximum snapshot nodes."},
        }),
        "Hook timeout in milliseconds (default 30000).",
    );
    if let Some(props) = def
        .pointer_mut("/inputSchema/properties")
        .and_then(Value::as_object_mut)
    {
        props.insert(
            "act".to_string(),
            json!({"type": "string", "description": "Optional step name (such as `browser.click`) to execute immediately with the selected `ref`."}),
        );
        props.insert(
            "with".to_string(),
            json!({"type": "object", "description": "Optional step arguments merged when `act` is set."}),
        );
    }
    def
}

fn locate_definition() -> Value {
    let mut def = model_tool_definition(
        "locate",
        "Captures an input-masked PNG screenshot, invokes `model/locate` for `(x, y)` coordinates, and reverse-queries the live DOM/UI tree to return a deterministic `synthesized_locator` (falling back to `at` on `<canvas>`).",
        &["session_id", "query"],
        json!({
            "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            "query": {"type": "string", "description": "Visual grounding query (redacted via `Secrets`)."},
        }),
        "Hook timeout in milliseconds (default 30000).",
    );
    if let Some(props) = def
        .pointer_mut("/inputSchema/properties")
        .and_then(Value::as_object_mut)
    {
        props.insert(
            "click".to_string(),
            json!({"type": "boolean", "description": "Immediately click the located target and record the step for export."}),
        );
        props.insert(
            "deep_think".to_string(),
            json!({"type": "boolean", "description": "Enable two-stage coarse-to-fine CDP `clip + scale` crop locate for tiny icons and dense UIs."}),
        );
        props.insert(
            "som".to_string(),
            json!({"type": "boolean", "description": "Draw Set-of-Mark (SoM) badges over interactive elements (safe non-value labels over `#000000`-masked inputs)."}),
        );
        props.insert(
            "coord_mode".to_string(),
            json!({"type": "string", "enum": VALID_COORD_MODES, "description": "Coordinate adapter override (`auto`, `pixels`, `norm1000`, `norm1`, `bbox-pixels`, `bbox-1000`)."}),
        );
    }
    def
}

fn judge_definition() -> Value {
    model_tool_definition(
        "judge",
        "Invokes `model/judge` over redacted session evidence (and an optional masked screenshot when `screenshot` is `true`) and returns `{ passed, rationale, model, ... }`; recorded in `steps.jsonl` and omitted from `export`.",
        &["session_id", "rubric"],
        json!({
            "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            "rubric": {"type": "string", "description": "Evaluation rubric (redacted via `Secrets`)."},
            "evidence": {"description": "Optional custom JSON evidence; defaults to redacted session steps and variables."},
            "screenshot": {"type": "boolean", "description": "Attach an input-masked PNG viewport/window screenshot from the active visual session (default false)."},
        }),
        "Hook timeout in milliseconds (default 30000).",
    )
}

fn extract_definition() -> Value {
    model_tool_definition(
        "extract",
        "Invokes `model/extract` over redacted session evidence (and an optional masked screenshot when `screenshot` is `true`), returns structured `data` (optionally constrained by `schema`), and optionally saves to session variable `save`; omitted from `export`.",
        &["session_id", "query"],
        json!({
            "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            "query": {"type": "string", "description": "What structured information to extract (redacted via `Secrets`)."},
            "schema": {"type": "object", "description": "Optional JSON Schema object describing the expected `data` shape."},
            "evidence": {"description": "Optional custom JSON evidence; defaults to redacted session steps and variables."},
            "screenshot": {"type": "boolean", "description": "Attach an input-masked PNG viewport/window screenshot from the active visual session (default false)."},
            "save": {"type": "string", "description": "Optional session variable name in which to store the extracted value for subsequent `${var}` steps."},
        }),
        "Hook timeout in milliseconds (default 30000).",
    )
}

fn act_definition() -> Value {
    model_tool_definition(
        "act",
        "Runs a bounded observe → decide (`model/act_step`) → execute loop up to `max_steps` (default 8, up to 500) toward `goal`, supporting optional hybrid multi-driver routing, pinned constraints, automatic history compaction, bounded action chunking, verify-before-done gating, and ROI zoom-in grounding.",
        &["session_id", "goal"],
        json!({
            "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            "goal": {"type": "string", "description": "Autonomous goal description (redacted via `Secrets`)."},
            "max_steps": {"type": "integer", "minimum": 1, "maximum": MAX_ACT_MAX_STEPS, "description": "Maximum autonomous steps before stopping (1..=500; default 8)."},
            "evidence": {"description": "Optional extra JSON context made available to every iteration."},
            "screenshot": {"type": "boolean", "description": "Capture and attach an input-masked PNG screenshot on every iteration (default false)."},
            "som": {"type": "boolean", "description": "Draw Set-of-Mark (SoM) badges on each iteration's masked screenshot (implies `screenshot: true`)."},
            "coord_mode": {"type": "string", "enum": VALID_COORD_MODES, "description": "Coordinate adapter override for visual actions (`auto`, `pixels`, `norm1000`, `norm1`, `bbox-pixels`, `bbox-1000`)."},
            "hybrid": {"type": "boolean", "description": "Expose all registered automation drivers together (`desktop.*`, `browser.*`, `cli.run`, `shell.*`, `proc.*`, `db.query`, `http.request`) with hybrid routing guidance (default false)."},
            "constraints": {"type": "array", "items": {"type": "string"}, "description": "Pinned constraints carried verbatim in every `act_step` iteration so long-horizon runs never drop requirements."},
            "verify_before_done": {"type": "boolean", "description": "Require at least one deterministic read-only verification step since the last mutating action before accepting `status: \"done\"` (bounded to 1 interception; default false)."},
            "allow_unmasked": {"type": "boolean", "description": "Opt-in sandbox flag allowing unmasked screenshot capture policy (`mask_inputs: false`; input masking remains enabled by default)."},
            "roi_zoom": {"type": "boolean", "description": "Enable opt-in two-stage ROI PNG crop refinement for small or zoom-requested visual targets (default false)."},
        }),
        "Per-iteration model/hook timeout in milliseconds (default 30000).",
    )
}

fn wait_for_definition() -> Value {
    model_tool_definition(
        "wait_for",
        "Polls a semantic `assertion` during exploration up to `timeout_ms` (default 15000) at `interval_ms` (default 1000), skipping redundant model calls when the page state fingerprint is unchanged; recorded in `steps.jsonl` and omitted from `export`.",
        &["session_id", "assertion"],
        json!({
            "session_id": {"type": "string", "description": "Identifier returned by `session_start`."},
            "assertion": {"type": "string", "description": "Semantic condition to wait for until true (redacted via `Secrets`)."},
            "interval_ms": {"type": "integer", "minimum": MIN_WAIT_FOR_INTERVAL_MS, "description": "Polling interval in milliseconds (default 1000)."},
            "call_timeout_ms": {"type": "integer", "minimum": 1, "description": "Per-check model/hook timeout in milliseconds (default 30000)."},
            "evidence": {"description": "Optional custom JSON evidence; defaults to redacted session steps and variables."},
            "screenshot": {"type": "boolean", "description": "Attach an input-masked PNG screenshot on each changed poll (default false)."},
        }),
        "Total wait timeout in milliseconds (1 to 300000; default 15000).",
    )
}

fn model_hook_definitions() -> Vec<Value> {
    vec![
        select_ref_definition(),
        locate_definition(),
        judge_definition(),
        extract_definition(),
        act_definition(),
        wait_for_definition(),
    ]
}

/// Runs the tool called `name`.
///
/// `None` means this server has no such tool; an argument problem is a tool
/// result with `isError`, because the protocol error codes describe the
/// transport, not the arguments a model can fix.
pub fn call(context: &Context, name: &str, arguments: &Map<String, Value>) -> Option<ToolOutcome> {
    let outcome = match name {
        "session_start" => session_start(context, arguments),
        "step" => step(context, arguments),
        "snapshot" => snapshot(context, arguments),
        "freeze_context" => freeze_context(context, arguments),
        "unfreeze_context" => unfreeze_context(context, arguments),
        "pause_for_human" => pause_for_human(context, arguments),
        "resume" => resume(context, arguments),
        "select_ref" => select_ref(context, arguments),
        "locate" => locate(context, arguments),
        "judge" => judge(context, arguments),
        "extract" => extract(context, arguments),
        "act" => act(context, arguments),
        "wait_for" => wait_for(context, arguments),
        "replay" => replay(context, arguments),
        "export" => export(context, arguments),
        "run" => run(context, arguments),
        "session_stop" => session_stop(context, arguments),
        _ => return None,
    };
    Some(outcome)
}

/// Starts one session and reports the identifier to use from now on.
fn session_start(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "preview_frames",
            "model_hook",
            "model_hook_args",
            "model",
            "model_adapter",
            "model_endpoint",
            "model_api_key_env",
            "model_reasoning_effort",
            "model_coord_mode",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let preview_frames = match optional_flag(arguments, "preview_frames") {
        Ok(value) => value.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_start_models(context, arguments, &START_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    from_response(session::handle(
        SessionRequest::Start {
            sessions_dir: context.sessions_dir.to_path_buf(),
            idle_timeout_ms: context.idle_timeout_ms,
            observe: Vec::new(),
            model_hook: resolved_models.hook,
            model: resolved_models.model,
            plugins: context.plugins.to_vec(),
            preview_frames,
        },
        context.registry,
    ))
}

/// Freezes one redacted snapshot and optional input-masked screenshot for consecutive read-only queries.
fn freeze_context(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id", "screenshot"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let screenshot = match optional_flag(arguments, "screenshot") {
        Ok(flag) => flag.unwrap_or(true),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        SessionRequest::FreezeContext {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            screenshot,
        },
        context.registry,
    ))
}

/// Clears any frozen exploration context on a session.
fn unfreeze_context(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    from_response(session::handle(
        SessionRequest::UnfreezeContext {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
        },
        context.registry,
    ))
}

fn pause_for_human(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id", "reason"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let reason = match optional_text(arguments, "reason") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    from_response(session::handle(
        SessionRequest::Pause {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            reason,
        },
        context.registry,
    ))
}

fn resume(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    from_response(session::handle(
        SessionRequest::Resume {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
        },
        context.registry,
    ))
}

/// Runs one step, reporting the step's own schema when its arguments are wrong.
fn step(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id", "use", "with", "expect", "save"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let use_name = match text_argument(arguments, "use") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let Some(schema) = context
        .registry
        .get(&use_name)
        .map(|definition| definition.args_schema.clone())
    else {
        let mut payload = refusal(format!(
            "`{use_name}` is not a step this build registered; registered steps are {}",
            names_or_none(&context.registry.names())
        ));
        payload["available_steps"] = json!(context.registry.names());
        payload["hint"] = json!("Send one of `available_steps` as `use`.");
        return ToolOutcome::failed(payload);
    };

    // The step the model sends is parsed by the case parser, so a session step
    // and a case step cannot accept different shapes.
    let text = step_envelope(&use_name, arguments).to_string();
    if let Err(message) = case::parse_single_step(&text) {
        return ToolOutcome::failed(invalid_step(&session_id, &message, &use_name, &schema));
    }

    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let response = session::handle(
        SessionRequest::Step {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id.clone(),
            base_directory,
            step: StepInput::Text(text),
        },
        context.registry,
    );

    let payload = response.payload;
    let invalid_input = payload
        .pointer("/step/error/kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "invalid_input");
    if invalid_input {
        let message = payload
            .pointer("/step/error/message")
            .and_then(Value::as_str)
            .unwrap_or("the step arguments are invalid")
            .to_string();
        return ToolOutcome::failed(invalid_step(&session_id, &message, &use_name, &schema));
    }
    let is_error = payload.get("ok").and_then(Value::as_bool) != Some(true);
    ToolOutcome { payload, is_error }
}

/// Captures an accessibility snapshot of the session's browser.
fn snapshot(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id", "ref", "max_depth", "max_nodes"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let scope_ref = match optional_text(arguments, "ref") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let max_depth = match optional_count(arguments, "max_depth") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let max_nodes = match optional_count(arguments, "max_nodes") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    from_response(session::handle(
        SessionRequest::Snapshot {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            scope_ref,
            max_depth,
            max_nodes,
        },
        context.registry,
    ))
}

/// Invokes `model/select_ref` against the session's active snapshot candidates.
fn select_ref(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "session_id",
            "query",
            "ref",
            "max_depth",
            "max_nodes",
            "hook",
            "hook_args",
            "model",
            "adapter",
            "endpoint",
            "api_key_env",
            "reasoning_effort",
            "timeout_ms",
            "act",
            "with",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let query = match text_argument(arguments, "query") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let scope_ref = match optional_text(arguments, "ref") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let max_depth = match optional_count(arguments, "max_depth") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let max_nodes = match optional_count(arguments, "max_nodes") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_call_models(arguments, &CALL_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let timeout_ms = match optional_timeout_ms(arguments) {
        Ok(ms) => ms,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let act_name = match optional_text(arguments, "act") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let with_raw = match arguments.get("with") {
        None | Some(Value::Null) => None,
        Some(obj @ Value::Object(_)) => Some(obj.to_string()),
        Some(_) => return ToolOutcome::failed(refusal("`with` must be an object".to_string())),
    };
    if with_raw.is_some() && act_name.is_none() {
        return ToolOutcome::failed(refusal("`with` requires `act`".to_string()));
    }
    let act = act_name.map(|action| SelectRefAction {
        action,
        with_raw,
        args: Vec::new(),
        save: Vec::new(),
    });
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        SessionRequest::SelectRef(SelectRefRequest {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            query,
            scope_ref,
            max_depth,
            max_nodes,
            hook_override: resolved_models.hook,
            model_override: resolved_models.model,
            reasoning_effort_override: resolved_models.reasoning_effort,
            timeout_ms,
            act,
        }),
        context.registry,
    ))
}

/// Captures an input-masked screenshot and invokes `model/locate`.
fn locate(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "session_id",
            "query",
            "hook",
            "hook_args",
            "model",
            "adapter",
            "endpoint",
            "api_key_env",
            "reasoning_effort",
            "timeout_ms",
            "click",
            "deep_think",
            "som",
            "coord_mode",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let query = match text_argument(arguments, "query") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_call_models(arguments, &CALL_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let timeout_ms = match optional_timeout_ms(arguments) {
        Ok(ms) => ms,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let click = match optional_flag(arguments, "click") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let deep_think = match optional_flag(arguments, "deep_think") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let som = match optional_flag(arguments, "som") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let coord_mode = match optional_text(arguments, "coord_mode")
        .and_then(|opt| opt.as_deref().map(CoordMode::parse).transpose())
    {
        Ok(mode) => mode,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        SessionRequest::Locate(LocateRequest {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            query,
            hook_override: resolved_models.hook,
            model_override: resolved_models.model,
            reasoning_effort_override: resolved_models.reasoning_effort,
            coord_mode,
            deep_think,
            som,
            timeout_ms,
            click,
        }),
        context.registry,
    ))
}

/// Invokes `model/judge` over redacted session evidence and optional screenshot.
fn judge(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "session_id",
            "rubric",
            "evidence",
            "screenshot",
            "hook",
            "hook_args",
            "model",
            "adapter",
            "endpoint",
            "api_key_env",
            "reasoning_effort",
            "timeout_ms",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let rubric = match text_argument(arguments, "rubric") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let evidence = arguments.get("evidence").filter(|v| !v.is_null()).cloned();
    let screenshot = match optional_flag(arguments, "screenshot") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_call_models(arguments, &CALL_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let timeout_ms = match optional_timeout_ms(arguments) {
        Ok(ms) => ms,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        SessionRequest::Judge(JudgeRequest {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            rubric,
            evidence,
            screenshot,
            hook_override: resolved_models.hook,
            model_override: resolved_models.model,
            reasoning_effort_override: resolved_models.reasoning_effort,
            timeout_ms,
        }),
        context.registry,
    ))
}

/// Invokes `model/extract` over redacted session evidence and optional schema/screenshot.
fn extract(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "session_id",
            "query",
            "schema",
            "evidence",
            "screenshot",
            "save",
            "hook",
            "hook_args",
            "model",
            "adapter",
            "endpoint",
            "api_key_env",
            "reasoning_effort",
            "timeout_ms",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let query = match text_argument(arguments, "query") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let schema = match arguments.get("schema") {
        None | Some(Value::Null) => None,
        Some(val @ Value::Object(_)) => Some(val.clone()),
        Some(_) => {
            return ToolOutcome::failed(refusal(
                "`schema` must be a JSON Schema object".to_string(),
            ));
        }
    };
    let evidence = arguments.get("evidence").filter(|v| !v.is_null()).cloned();
    let screenshot = match optional_flag(arguments, "screenshot") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let save = match optional_text(arguments, "save") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_call_models(arguments, &CALL_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let timeout_ms = match optional_timeout_ms(arguments) {
        Ok(ms) => ms,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        SessionRequest::Extract(ExtractRequest {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            query,
            schema,
            evidence,
            screenshot,
            save,
            hook_override: resolved_models.hook,
            model_override: resolved_models.model,
            reasoning_effort_override: resolved_models.reasoning_effort,
            timeout_ms,
        }),
        context.registry,
    ))
}

/// Executes a bounded autonomous loop toward `goal` via `model/act_step`.
fn act(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "session_id",
            "goal",
            "max_steps",
            "evidence",
            "screenshot",
            "som",
            "coord_mode",
            "hybrid",
            "constraints",
            "verify_before_done",
            "allow_unmasked",
            "roi_zoom",
            "hook",
            "hook_args",
            "model",
            "adapter",
            "endpoint",
            "api_key_env",
            "reasoning_effort",
            "timeout_ms",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let goal = match text_argument(arguments, "goal") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let max_steps = match optional_count(arguments, "max_steps") {
        Ok(Some(n)) if n <= MAX_ACT_MAX_STEPS => n,
        Ok(Some(_)) => {
            return ToolOutcome::failed(refusal(format!(
                "`max_steps` must be between 1 and {MAX_ACT_MAX_STEPS}"
            )));
        }
        Ok(None) => DEFAULT_ACT_MAX_STEPS,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let evidence = arguments.get("evidence").filter(|v| !v.is_null()).cloned();
    let screenshot = match optional_flag(arguments, "screenshot") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let som = match optional_flag(arguments, "som") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let coord_mode = match optional_text(arguments, "coord_mode")
        .and_then(|opt| opt.as_deref().map(CoordMode::parse).transpose())
    {
        Ok(mode) => mode,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let hybrid = match optional_flag(arguments, "hybrid") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let constraints = match arguments.get("constraints") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str().filter(|s| !s.trim().is_empty()) else {
                    return ToolOutcome::failed(refusal(
                        "`constraints` must be an array of non-empty strings".to_string(),
                    ));
                };
                out.push(text.to_string());
            }
            out
        }
        Some(_) => {
            return ToolOutcome::failed(refusal(
                "`constraints` must be an array of non-empty strings".to_string(),
            ));
        }
    };
    let verify_before_done = match optional_flag(arguments, "verify_before_done") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let allow_unmasked = match optional_flag(arguments, "allow_unmasked") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let roi_zoom = match optional_flag(arguments, "roi_zoom") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_call_models(arguments, &CALL_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let timeout_ms = match optional_timeout_ms(arguments) {
        Ok(ms) => ms,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        ActRequest {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            goal,
            max_steps,
            evidence,
            screenshot,
            som,
            coord_mode,
            hook_override: resolved_models.hook,
            model_override: resolved_models.model,
            reasoning_effort_override: resolved_models.reasoning_effort,
            timeout_ms,
        }
        .with_options(ActOptions {
            hybrid,
            constraints,
            verify_before_done,
            allow_unmasked,
            roi_zoom,
        }),
        context.registry,
    ))
}

/// Polls a semantic assertion during exploration until true or timed out.
fn wait_for(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "session_id",
            "assertion",
            "timeout_ms",
            "interval_ms",
            "call_timeout_ms",
            "evidence",
            "screenshot",
            "hook",
            "hook_args",
            "model",
            "adapter",
            "endpoint",
            "api_key_env",
            "reasoning_effort",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let assertion = match text_argument(arguments, "assertion") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let timeout_ms = match optional_u64_positive(arguments, "timeout_ms") {
        Ok(Some(ms)) if ms <= MAX_WAIT_FOR_TIMEOUT_MS => ms,
        Ok(Some(_)) => {
            return ToolOutcome::failed(refusal(format!(
                "`timeout_ms` must be between 1 and {MAX_WAIT_FOR_TIMEOUT_MS}"
            )));
        }
        Ok(None) => DEFAULT_WAIT_FOR_TIMEOUT_MS,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let interval_ms = match optional_u64_positive(arguments, "interval_ms") {
        Ok(Some(ms)) if ms >= MIN_WAIT_FOR_INTERVAL_MS => ms,
        Ok(Some(_)) => {
            return ToolOutcome::failed(refusal(format!(
                "`interval_ms` must be at least {MIN_WAIT_FOR_INTERVAL_MS}"
            )));
        }
        Ok(None) => DEFAULT_WAIT_FOR_INTERVAL_MS,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let call_timeout_ms = match optional_u64_positive(arguments, "call_timeout_ms") {
        Ok(Some(ms)) => ms,
        Ok(None) => DEFAULT_HOOK_TIMEOUT_MS,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let evidence = arguments.get("evidence").filter(|v| !v.is_null()).cloned();
    let screenshot = match optional_flag(arguments, "screenshot") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_call_models(arguments, &CALL_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        SessionRequest::WaitFor(WaitForRequest {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            assertion,
            timeout_ms,
            interval_ms,
            evidence,
            screenshot,
            hook_override: resolved_models.hook,
            model_override: resolved_models.model,
            reasoning_effort_override: resolved_models.reasoning_effort,
            call_timeout_ms,
        }),
        context.registry,
    ))
}

fn optional_u64_positive(arguments: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_u64() {
            Some(ms) if ms >= 1 => Ok(Some(ms)),
            _ => Err(format!("`{key}` must be a positive integer")),
        },
    }
}

/// Replays a parameterized YAML case inside an existing live session.
fn replay(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(
        arguments,
        &[
            "session_id",
            "case",
            "vars",
            "vars_files",
            "from_step",
            "until_step",
            "on_failure",
            "heal_max_steps",
            "screenshot",
            "som",
            "coord_mode",
            "hook",
            "hook_args",
            "model",
            "adapter",
            "endpoint",
            "api_key_env",
            "reasoning_effort",
            "timeout_ms",
        ],
    ) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let case_path = match text_argument(arguments, "case") {
        Ok(value) => PathBuf::from(value),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let vars = match vars_argument(arguments) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let vars_files = match arguments.get("vars_files") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut files = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str().filter(|s| !s.trim().is_empty()) else {
                    return ToolOutcome::failed(refusal(
                        "`vars_files` must be an array of non-empty file paths".to_string(),
                    ));
                };
                files.push(PathBuf::from(text));
            }
            files
        }
        Some(_) => {
            return ToolOutcome::failed(refusal(
                "`vars_files` must be an array of file paths".to_string(),
            ));
        }
    };
    let from_step = match optional_count(arguments, "from_step") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let until_step = match optional_count(arguments, "until_step") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let on_failure = match optional_text(arguments, "on_failure") {
        Ok(Some(raw)) => match ReplayOnFailure::parse(&raw) {
            Ok(mode) => mode,
            Err(message) => return ToolOutcome::failed(refusal(message)),
        },
        Ok(None) => ReplayOnFailure::Stop,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let heal_max_steps = match optional_count(arguments, "heal_max_steps") {
        Ok(Some(n)) => n,
        Ok(None) => DEFAULT_REPLAY_HEAL_MAX_STEPS,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let screenshot = match optional_flag(arguments, "screenshot") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let som = match optional_flag(arguments, "som") {
        Ok(flag) => flag.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let coord_mode = match optional_text(arguments, "coord_mode") {
        Ok(Some(raw)) => match CoordMode::parse(&raw) {
            Ok(mode) => Some(mode),
            Err(message) => return ToolOutcome::failed(refusal(message)),
        },
        Ok(None) => None,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let resolved_models = match resolve_call_models(arguments, &CALL_MODEL_KEYS) {
        Ok(models) => models,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let timeout_ms = match optional_timeout_ms(arguments) {
        Ok(ms) => ms,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    from_response(session::handle(
        SessionRequest::Replay(ReplayRequest {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            base_directory,
            case_path,
            vars,
            vars_files,
            from_step,
            until_step,
            on_failure,
            heal_max_steps,
            screenshot,
            som,
            coord_mode,
            hook_override: resolved_models.hook,
            model_override: resolved_models.model,
            reasoning_effort_override: resolved_models.reasoning_effort,
            timeout_ms,
        }),
        context.registry,
    ))
}

/// Exports the session's passed steps as a replayable case.
fn export(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id", "name", "include_reads", "out"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let case_name = match optional_text(arguments, "name") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let include_reads = match optional_flag(arguments, "include_reads") {
        Ok(value) => value.unwrap_or(false),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let out_path = match optional_text(arguments, "out") {
        Ok(value) => value.map(PathBuf::from),
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    from_response(session::handle(
        SessionRequest::Export {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
            options: ExportOptions {
                case_name,
                include_reads,
            },
            out_path,
        },
        context.registry,
    ))
}

/// Runs case files or directories and returns the JSON report.
fn run(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["paths", "vars", "jobs"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let paths = match paths_argument(arguments) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let overrides = match vars_argument(arguments) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    let jobs = match optional_count(arguments, "jobs") {
        Ok(Some(jobs)) => jobs,
        Ok(None) => 1,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };

    let mut secrets = Secrets::new();
    let (cases, errors) = load_cases(&paths, &overrides, &mut secrets);
    let outcome = if errors.is_empty() {
        let bus = EventBus::new();
        let filters = Filters::default();
        crate::core::runner::run_with_record(
            &cases,
            context.registry,
            &bus,
            None,
            None,
            &filters,
            &mut secrets,
            jobs,
        )
    } else {
        RunOutcome::Rejected { errors }
    };
    let is_error = !outcome.is_ok();
    let rendered = output::render(&outcome, Format::Json, &secrets);
    let payload = serde_json::from_str::<Value>(rendered.stdout.trim())
        .unwrap_or_else(|_| json!({"ok": !is_error, "output": rendered.stdout.trim().to_string()}));
    ToolOutcome { payload, is_error }
}

/// Closes the session's resources and removes its state directory.
fn session_stop(context: &Context, arguments: &Map<String, Value>) -> ToolOutcome {
    if let Err(message) = only(arguments, &["session_id"]) {
        return ToolOutcome::failed(refusal(message));
    }
    let session_id = match text_argument(arguments, "session_id") {
        Ok(value) => value,
        Err(message) => return ToolOutcome::failed(refusal(message)),
    };
    from_response(session::handle(
        SessionRequest::Stop {
            sessions_dir: context.sessions_dir.to_path_buf(),
            id: session_id,
        },
        context.registry,
    ))
}

/// Reports a session response, which already carries `ok` and a redacted payload.
fn from_response(response: session::SessionResponse) -> ToolOutcome {
    let is_error = response.payload.get("ok").and_then(Value::as_bool) != Some(true);
    ToolOutcome {
        payload: response.payload,
        is_error,
    }
}

/// The step envelope the case parser reads: `use`, `with`, `expect`, `save`.
fn step_envelope(use_name: &str, arguments: &Map<String, Value>) -> Value {
    let mut envelope = Map::new();
    envelope.insert("use".to_string(), Value::String(use_name.to_string()));
    for key in ["with", "expect", "save"] {
        if let Some(value) = arguments.get(key) {
            envelope.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(envelope)
}

/// The error result of a step whose arguments the schema refuses.
///
/// The schema travels with the message because the caller is usually a model:
/// it cannot read the case format, but it can follow the schema it is handed.
fn invalid_step(session_id: &str, message: &str, use_name: &str, schema: &Value) -> Value {
    json!({
        "ok": false,
        "session_id": session_id,
        "error": {"kind": "invalid_input", "message": message},
        "arguments_schema": schema,
        "hint": format!(
            "`with` must satisfy `arguments_schema` for `{use_name}`; fix the arguments and call `step` again with the same `session_id`."
        ),
    })
}

/// The payload of a tool call refused before it reached the engine.
fn refusal(message: String) -> Value {
    json!({"ok": false, "error": {"kind": "invalid_arguments", "message": message}})
}

/// Refuses an argument the tool does not accept.
fn only(arguments: &Map<String, Value>, accepted: &[&str]) -> Result<(), String> {
    let Some(unknown) = arguments
        .keys()
        .find(|key| !accepted.contains(&key.as_str()))
    else {
        return Ok(());
    };
    Err(format!(
        "`{unknown}` is not an argument of this tool; the accepted arguments are {}",
        names_or_none(accepted)
    ))
}

/// A required non-empty text argument.
fn text_argument(arguments: &Map<String, Value>, name: &str) -> Result<String, String> {
    match arguments.get(name) {
        None => Err(format!("`{name}` is required")),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(format!("`{name}` must not be empty")),
        Some(_) => Err(format!("`{name}` must be a string")),
    }
}

/// An optional non-empty text argument.
fn optional_text(arguments: &Map<String, Value>, name: &str) -> Result<Option<String>, String> {
    match arguments.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        Some(Value::String(_)) => Err(format!("`{name}` must not be empty")),
        Some(_) => Err(format!("`{name}` must be a string")),
    }
}

/// An optional count argument of at least one.
fn optional_count(arguments: &Map<String, Value>, name: &str) -> Result<Option<usize>, String> {
    match arguments.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_u64() {
            Some(count) if count >= 1 => usize::try_from(count)
                .map(Some)
                .map_err(|_| format!("`{name}` is too large for this platform")),
            Some(_) => Err(format!("`{name}` must be at least 1")),
            None => Err(format!("`{name}` must be a whole number")),
        },
    }
}

/// An optional boolean argument.
fn optional_flag(arguments: &Map<String, Value>, name: &str) -> Result<Option<bool>, String> {
    match arguments.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("`{name}` must be `true` or `false`")),
    }
}

fn optional_timeout_ms(arguments: &Map<String, Value>) -> Result<u64, String> {
    match arguments.get("timeout_ms") {
        None | Some(Value::Null) => Ok(DEFAULT_HOOK_TIMEOUT_MS),
        Some(value) => match value.as_u64() {
            Some(ms) if ms >= 1 => Ok(ms),
            Some(_) => Err("`timeout_ms` must be at least 1".to_string()),
            None => Err("`timeout_ms` must be a whole number".to_string()),
        },
    }
}

struct ModelOptionKeys<'a> {
    hook: &'a str,
    hook_args: &'a str,
    model: &'a str,
    adapter: &'a str,
    endpoint: &'a str,
    api_key_env: &'a str,
    reasoning_effort: &'a str,
}

const START_MODEL_KEYS: ModelOptionKeys<'static> = ModelOptionKeys {
    hook: "model_hook",
    hook_args: "model_hook_args",
    model: "model",
    adapter: "model_adapter",
    endpoint: "model_endpoint",
    api_key_env: "model_api_key_env",
    reasoning_effort: "model_reasoning_effort",
};

const CALL_MODEL_KEYS: ModelOptionKeys<'static> = ModelOptionKeys {
    hook: "hook",
    hook_args: "hook_args",
    model: "model",
    adapter: "adapter",
    endpoint: "endpoint",
    api_key_env: "api_key_env",
    reasoning_effort: "reasoning_effort",
};

fn optional_hook_spec(
    arguments: &Map<String, Value>,
    cmd_key: &str,
    args_key: &str,
) -> Result<Option<ModelHookSpec>, String> {
    let command = optional_text(arguments, cmd_key)?;
    let args = match arguments.get(args_key) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(format!("every entry of `{args_key}` must be a string"));
                };
                out.push(s.to_string());
            }
            out
        }
        Some(_) => return Err(format!("`{args_key}` must be an array of strings")),
    };
    match command {
        Some(command) => Ok(Some(ModelHookSpec { command, args })),
        None if args.is_empty() => Ok(None),
        None => Err(format!("`{args_key}` requires `{cmd_key}`")),
    }
}

fn optional_model_spec(
    arguments: &Map<String, Value>,
    keys: &ModelOptionKeys<'_>,
    require_model_for_effort: bool,
) -> Result<(Option<BuiltinModelSpec>, Option<String>), String> {
    let model = optional_text(arguments, keys.model)?;
    let adapter = optional_text(arguments, keys.adapter)?;
    let endpoint = optional_text(arguments, keys.endpoint)?;
    let api_key_env = optional_text(arguments, keys.api_key_env)?;
    let reasoning_effort = match optional_text(arguments, keys.reasoning_effort)? {
        Some(raw) => Some(validate_reasoning_effort(&raw)?),
        None => None,
    };
    let coord_mode = match optional_text(arguments, "model_coord_mode")? {
        Some(raw) => Some(CoordMode::parse(&raw)?),
        None => None,
    };
    match model {
        Some(model) => Ok((
            Some(BuiltinModelSpec {
                model,
                adapter,
                endpoint,
                api_key_env,
                reasoning_effort,
                coord_mode,
            }),
            None,
        )),
        None => {
            for (present, name) in [
                (adapter.is_some(), keys.adapter),
                (endpoint.is_some(), keys.endpoint),
                (api_key_env.is_some(), keys.api_key_env),
                (
                    require_model_for_effort && reasoning_effort.is_some(),
                    keys.reasoning_effort,
                ),
                (coord_mode.is_some(), "model_coord_mode"),
            ] {
                if present {
                    return Err(format!("`{name}` requires `{}`", keys.model));
                }
            }
            Ok((None, reasoning_effort))
        }
    }
}

#[derive(Debug)]
struct ResolvedToolModels {
    hook: Option<ModelHookSpec>,
    model: Option<BuiltinModelSpec>,
    reasoning_effort: Option<String>,
}

/// Parses per-call model/hook/reasoning-effort overrides without substituting
/// server defaults, so session-level `model` / `model_hook` persisted at
/// `session_start` remain authoritative unless explicitly overridden on the
/// call.
fn resolve_call_models(
    arguments: &Map<String, Value>,
    keys: &ModelOptionKeys<'_>,
) -> Result<ResolvedToolModels, String> {
    let hook = optional_hook_spec(arguments, keys.hook, keys.hook_args)?;
    let (model, reasoning_effort_override) = optional_model_spec(arguments, keys, false)?;
    if hook.is_some() && model.is_some() {
        return Err(format!(
            "pass either `{}` or `{}`, not both",
            keys.hook, keys.model
        ));
    }
    if hook.is_some() && reasoning_effort_override.is_some() {
        return Err(format!(
            "`{}` applies only to built-in `{}`, not `{}`",
            keys.reasoning_effort, keys.model, keys.hook
        ));
    }
    Ok(ResolvedToolModels {
        hook,
        model,
        reasoning_effort: reasoning_effort_override,
    })
}

/// Resolves session-start model/hook config, falling back to the MCP server's
/// startup defaults only when the caller omits both `model_hook` and `model`.
fn resolve_start_models(
    context: &Context,
    arguments: &Map<String, Value>,
    keys: &ModelOptionKeys<'_>,
) -> Result<ResolvedToolModels, String> {
    let hook = optional_hook_spec(arguments, keys.hook, keys.hook_args)?;
    let (model, _) = optional_model_spec(arguments, keys, true)?;
    if hook.is_some() && model.is_some() {
        return Err(format!(
            "pass either `{}` or `{}`, not both",
            keys.hook, keys.model
        ));
    }
    if hook.is_some() || model.is_some() {
        Ok(ResolvedToolModels {
            hook,
            model,
            reasoning_effort: None,
        })
    } else {
        Ok(ResolvedToolModels {
            hook: context.model_hook.cloned(),
            model: context.model.cloned(),
            reasoning_effort: None,
        })
    }
}

/// The `paths` argument of `run`.
fn paths_argument(arguments: &Map<String, Value>) -> Result<Vec<PathBuf>, String> {
    let Some(value) = arguments.get("paths") else {
        return Err("`paths` is required: pass the case files or directories to run".to_string());
    };
    let Some(items) = value.as_array() else {
        return Err("`paths` must be an array of case files or directories".to_string());
    };
    if items.is_empty() {
        return Err("`paths` must name at least one case file or directory".to_string());
    }
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err("every entry of `paths` must be a string".to_string());
        };
        if text.trim().is_empty() {
            return Err("an entry of `paths` is empty".to_string());
        }
        paths.push(PathBuf::from(text));
    }
    Ok(paths)
}

/// The `vars` argument of `run`, as `--var NAME=VALUE` pairs.
fn vars_argument(arguments: &Map<String, Value>) -> Result<Vec<(String, String)>, String> {
    let Some(value) = arguments.get("vars") else {
        return Ok(Vec::new());
    };
    let Some(entries) = value.as_object() else {
        return Err("`vars` must be an object that maps names to values".to_string());
    };
    let mut pairs = Vec::with_capacity(entries.len());
    for (name, value) in entries {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            Value::Null | Value::Array(_) | Value::Object(_) => {
                return Err(format!(
                    "variable `{name}` must be a string, number or boolean"
                ));
            }
        };
        pairs.push((name.clone(), text));
    }
    Ok(pairs)
}

/// Discovers, loads and parses the cases of a `run` call.
///
/// It mirrors what `da run` does so the two cannot disagree about which cases
/// are valid: every file that fails to parse becomes an error and the rest
/// still load, which is what `da lint` reports the same way.
fn load_cases(
    paths: &[PathBuf],
    overrides: &[(String, String)],
    secrets: &mut Secrets,
) -> (Vec<LoadedCase>, Vec<CaseError>) {
    let files = match case::discover(paths) {
        Ok(files) => files,
        Err(error) => return (Vec::new(), vec![error]),
    };
    if files.is_empty() {
        return (
            Vec::new(),
            vec![CaseError::invalid(
                paths.first().cloned().unwrap_or_default(),
                "no `.yaml` or `.yml` case files found; pass a case file or a directory that contains one",
            )],
        );
    }

    let mut expanded = Vec::with_capacity(overrides.len());
    let mut overridden_names = std::collections::BTreeSet::new();
    let mut errors = Vec::new();
    for (name, value) in overrides {
        overridden_names.insert(name.clone());
        match case::expand_env(value, secrets) {
            Ok(value) => expanded.push((name.clone(), value)),
            Err(message) => errors.push(CaseError::invalid(
                PathBuf::from("<vars>"),
                format!("variable `{name}`: {message}"),
            )),
        }
    }
    let overridden_vars: Vec<String> = overridden_names.into_iter().collect();

    let mut cases = Vec::with_capacity(files.len());
    for file in &files {
        match case::load_file(file) {
            Ok(mut loaded) => {
                if let Err(message) = case::expand_vars(&mut loaded.case.vars, secrets) {
                    errors.push(CaseError::invalid(loaded.path.clone(), message));
                    continue;
                }
                // A case that does not use the name ignores it.
                for (name, value) in &expanded {
                    loaded.case.vars.insert(name.clone(), value.clone());
                }
                loaded.overridden_vars = overridden_vars.clone();
                cases.push(loaded);
            }
            Err(error) => errors.push(error),
        }
    }
    (cases, errors)
}

/// Joins names for a message, or says there are none.
fn names_or_none(names: &[&str]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::Sessions;

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry
            .register(crate::core::registry::StepDefinition {
                name: "test.echo",
                description: "Returns its arguments.",
                args_schema: json!({
                    "$schema": "dialect-placeholder",
                    "title": "Arguments",
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["value"],
                    "properties": {"value": {"type": "string"}}
                }),
                validate: |args| match args.get("value").and_then(Value::as_str) {
                    Some(_) => Ok(()),
                    None => Err("invalid arguments: `value` is required".to_string()),
                },
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _: &mut Sessions| Ok(json!({"echo": "ok"})),
            })
            .expect("the test step must register");
        registry
    }

    fn context(registry: &Registry) -> Context<'_> {
        Context {
            registry,
            sessions_dir: Path::new(".da/sessions"),
            idle_timeout_ms: 60_000,
            model_hook: None,
            model: None,
            plugins: &[],
        }
    }

    #[test]
    fn the_tool_list_is_fixed_and_complete() {
        let definitions = definitions();
        let names: Vec<&str> = definitions
            .iter()
            .filter_map(|definition| definition["name"].as_str())
            .collect();

        assert_eq!(names, NAMES);
        for definition in &definitions {
            assert!(
                definition["description"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "every tool needs a description: {definition}"
            );
            assert_eq!(definition["inputSchema"]["type"], "object");
        }

        let with_hooks = definitions_for(true);
        let hook_names: Vec<&str> = with_hooks
            .iter()
            .filter_map(|definition| definition["name"].as_str())
            .collect();
        assert_eq!(hook_names, ALL_NAMES);
        for definition in &with_hooks {
            assert!(
                definition["description"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "every tool needs a description: {definition}"
            );
            assert_eq!(definition["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn an_unknown_tool_is_not_routed() {
        let registry = registry();
        let context = context(&registry);

        assert!(call(&context, "session_reset", &Map::new()).is_none());
    }

    #[test]
    fn every_tool_refuses_an_argument_it_does_not_accept() {
        let registry = registry();
        let context = context(&registry);

        for name in ALL_NAMES {
            let mut arguments = Map::new();
            arguments.insert("surprise".to_string(), json!(1));
            let outcome = call(&context, name, &arguments).expect("the tool must be routed");

            assert!(outcome.is_error, "{name} must refuse an unknown argument");
            assert_eq!(outcome.payload["error"]["kind"], "invalid_arguments");
            assert!(
                outcome.payload["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("surprise")),
                "{name}: {}",
                outcome.payload
            );
        }
    }

    #[test]
    fn a_step_without_a_registered_use_lists_the_steps_to_choose_from() {
        let registry = registry();
        let context = context(&registry);
        let mut arguments = Map::new();
        arguments.insert("session_id".to_string(), json!("s-1"));
        arguments.insert("use".to_string(), json!("test.absent"));

        let outcome = call(&context, "step", &arguments).expect("the tool must be routed");

        assert!(outcome.is_error);
        assert_eq!(
            outcome.payload["available_steps"],
            json!(["test.echo"]),
            "{}",
            outcome.payload
        );
        assert!(
            outcome.payload["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("`use`")),
            "{}",
            outcome.payload
        );
    }

    #[test]
    fn a_step_the_case_parser_refuses_carries_the_step_schema_back() {
        let registry = registry();
        let context = context(&registry);
        let mut arguments = Map::new();
        arguments.insert("session_id".to_string(), json!("s-1"));
        arguments.insert("use".to_string(), json!("test.echo"));
        // `expect` is not a list, so the case parser refuses the step before a
        // session is touched; the schema has to come back anyway.
        arguments.insert("expect".to_string(), json!("not a list"));

        let outcome = call(&context, "step", &arguments).expect("the tool must be routed");

        assert!(outcome.is_error, "{}", outcome.payload);
        assert_eq!(outcome.payload["error"]["kind"], "invalid_input");
        assert_eq!(
            outcome.payload["arguments_schema"]["properties"]["value"]["type"], "string",
            "{}",
            outcome.payload
        );
        assert!(
            outcome.payload["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("`with`")),
            "{}",
            outcome.payload
        );
    }

    #[test]
    fn the_run_tool_refuses_a_paths_argument_that_is_not_a_list() {
        let registry = registry();
        let context = context(&registry);
        let mut arguments = Map::new();
        arguments.insert("paths".to_string(), json!("cases/"));

        let outcome = call(&context, "run", &arguments).expect("the tool must be routed");

        assert!(outcome.is_error);
        assert!(
            outcome.payload["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("array")),
            "{}",
            outcome.payload
        );
    }

    #[test]
    fn a_run_with_no_matching_file_reports_every_problem() {
        let registry = registry();
        let context = context(&registry);
        let mut arguments = Map::new();
        arguments.insert("paths".to_string(), json!(["definitely-absent.yaml"]));

        let outcome = call(&context, "run", &arguments).expect("the tool must be routed");

        assert!(outcome.is_error);
        assert_eq!(outcome.payload["ok"], false);
        assert!(
            outcome.payload["errors"]
                .as_array()
                .is_some_and(|errors| !errors.is_empty()),
            "{}",
            outcome.payload
        );
    }

    #[test]
    fn variables_are_read_as_text_and_refuse_containers() {
        let mut arguments = Map::new();
        arguments.insert(
            "vars".to_string(),
            json!({"host": "127.0.0.1", "port": 8080, "secure": false}),
        );
        let pairs = vars_argument(&arguments).expect("scalars are valid variables");
        assert_eq!(
            pairs,
            vec![
                ("host".to_string(), "127.0.0.1".to_string()),
                ("port".to_string(), "8080".to_string()),
                ("secure".to_string(), "false".to_string()),
            ]
        );

        arguments.insert("vars".to_string(), json!({"list": [1, 2]}));
        let error = vars_argument(&arguments).expect_err("a list is not a variable");
        assert!(error.contains("list"), "got: {error}");
    }

    #[test]
    fn a_count_argument_must_be_a_whole_number_of_at_least_one() {
        let mut arguments = Map::new();
        assert_eq!(optional_count(&arguments, "jobs"), Ok(None));

        arguments.insert("jobs".to_string(), json!(2));
        assert_eq!(optional_count(&arguments, "jobs"), Ok(Some(2)));

        arguments.insert("jobs".to_string(), json!(0));
        assert!(optional_count(&arguments, "jobs").is_err());

        arguments.insert("jobs".to_string(), json!(1.5));
        assert!(optional_count(&arguments, "jobs").is_err());

        arguments.insert("jobs".to_string(), json!("three"));
        assert!(optional_count(&arguments, "jobs").is_err());
    }

    #[test]
    fn model_and_hook_overrides_are_mutually_exclusive_and_preserve_session_precedence() {
        let registry = registry();
        let default_model = BuiltinModelSpec {
            model: "openai::gpt-4o-mini".to_string(),
            adapter: None,
            endpoint: None,
            api_key_env: None,
            reasoning_effort: None,
            coord_mode: None,
        };
        let mut ctx = context(&registry);
        ctx.model = Some(&default_model);

        let mut both = Map::new();
        both.insert("hook".to_string(), json!("./hook"));
        both.insert("model".to_string(), json!("deepseek::deepseek-chat"));
        let err = resolve_call_models(&both, &CALL_MODEL_KEYS)
            .expect_err("hook and model together must fail");
        assert!(err.contains("not both"), "got: {err}");

        // Omitting per-call args must leave overrides `None` so session-level
        // `model` / `model_hook` persisted by `session_start` are not shadowed.
        let empty = Map::new();
        let resolved_empty =
            resolve_call_models(&empty, &CALL_MODEL_KEYS).expect("empty call args must not fail");
        assert!(resolved_empty.hook.is_none());
        assert!(resolved_empty.model.is_none());
        assert!(resolved_empty.reasoning_effort.is_none());

        // `session_start` inherits server defaults when both args are omitted,
        // and overrides server defaults when the caller specifies `model_hook`.
        let start_default = resolve_start_models(&ctx, &empty, &START_MODEL_KEYS)
            .expect("empty session_start inherits server default");
        assert!(start_default.hook.is_none());
        assert_eq!(
            start_default.model.as_ref().map(|m| m.model.as_str()),
            Some("openai::gpt-4o-mini")
        );

        let mut start_hook_only = Map::new();
        start_hook_only.insert("model_hook".to_string(), json!("./hook"));
        let start_hook = resolve_start_models(&ctx, &start_hook_only, &START_MODEL_KEYS)
            .expect("session_start hook suppresses server default model");
        assert!(start_hook.hook.is_some());
        assert!(start_hook.model.is_none());

        let mut call_hook_only = Map::new();
        call_hook_only.insert("hook".to_string(), json!("./hook"));
        let resolved_hook = resolve_call_models(&call_hook_only, &CALL_MODEL_KEYS)
            .expect("per-call hook override succeeds");
        assert!(resolved_hook.hook.is_some());
        assert!(resolved_hook.model.is_none());
        assert!(resolved_hook.reasoning_effort.is_none());

        // Passing `reasoning_effort` alone must pass through as a per-call
        // override without substituting the server default model, so it applies
        // to the session's own persisted model.
        let mut effort_only = Map::new();
        effort_only.insert("reasoning_effort".to_string(), json!("low"));
        let resolved_effort = resolve_call_models(&effort_only, &CALL_MODEL_KEYS)
            .expect("effort alone passes through to session model");
        assert!(resolved_effort.hook.is_none());
        assert!(resolved_effort.model.is_none());
        assert_eq!(resolved_effort.reasoning_effort.as_deref(), Some("low"));

        let mut orphan_endpoint = Map::new();
        orphan_endpoint.insert("endpoint".to_string(), json!("http://127.0.0.1:8000/v1"));
        let err = resolve_call_models(&orphan_endpoint, &CALL_MODEL_KEYS)
            .expect_err("endpoint without model must fail");
        assert!(err.contains("requires `model`"), "got: {err}");
    }

    #[test]
    fn act_definition_and_validation_cover_hybrid_long_horizon_and_opt_in_flags() {
        let def = act_definition();
        let props = def["inputSchema"]["properties"]
            .as_object()
            .expect("act properties");
        assert_eq!(props["max_steps"]["maximum"], json!(500));
        for flag in ["hybrid", "verify_before_done", "allow_unmasked", "roi_zoom"] {
            assert_eq!(
                props[flag]["type"],
                json!("boolean"),
                "missing bool `{flag}`"
            );
        }
        assert_eq!(props["constraints"]["type"], json!("array"));
        assert_eq!(props["constraints"]["items"]["type"], json!("string"));

        let registry = registry();
        let ctx = context(&registry);

        // Invalid constraints (empty entry or non-array) must be refused cleanly.
        for bad_constraints in [json!("must be array"), json!([""]), json!([42])] {
            let mut args = Map::new();
            args.insert("session_id".to_string(), json!("s-1"));
            args.insert("goal".to_string(), json!("do work"));
            args.insert("constraints".to_string(), bad_constraints);
            let outcome = call(&ctx, "act", &args).expect("act routed");
            assert!(outcome.is_error, "{}", outcome.payload);
            assert_eq!(outcome.payload["error"]["kind"], "invalid_arguments");
        }

        // max_steps > 500 must be refused cleanly; non-boolean opt-in flags must be refused cleanly.
        let mut too_high = Map::new();
        too_high.insert("session_id".to_string(), json!("s-1"));
        too_high.insert("goal".to_string(), json!("do work"));
        too_high.insert("max_steps".to_string(), json!(501));
        let high_out = call(&ctx, "act", &too_high).expect("act routed");
        assert!(high_out.is_error);
        assert_eq!(high_out.payload["error"]["kind"], "invalid_arguments");

        for flag in ["hybrid", "verify_before_done", "allow_unmasked", "roi_zoom"] {
            let mut bad_flag = Map::new();
            bad_flag.insert("session_id".to_string(), json!("s-1"));
            bad_flag.insert("goal".to_string(), json!("do work"));
            bad_flag.insert(flag.to_string(), json!("yes"));
            let out = call(&ctx, "act", &bad_flag).expect("act routed");
            assert!(out.is_error, "flag `{flag}` must reject string");
            assert_eq!(out.payload["error"]["kind"], "invalid_arguments");
        }
    }
}
