//! Synchronous stdin/stdout JSON-RPC 2.0 host for external model hooks.
//!
//! Model hooks assist interactive exploration (`da session` and `da mcp`) across
//! five operations — `model/select_ref`, `model/locate`, `model/judge`,
//! `model/extract`, and `model/act_step` — without bringing an async runtime or
//! model SDK into `da` and without running during `da run` case replay.
//!
//! Every outgoing prompt/evidence payload and every incoming rationale, model
//! name, usage block, trace identifier, or error message passes through
//! [`Secrets`] before crossing the boundary or being persisted.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::core::secrets::Secrets;
use crate::core::session::{MaskedSomMark, MaskedViewportCapture};
use crate::exit::ExitCode;
use crate::report::base64_encode;

/// Default per-invocation timeout for an external model hook, in milliseconds.
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 30_000;

/// JSON-RPC 2.0 method name for candidate `ref` selection (e.g., Jev).
pub const METHOD_SELECT_REF: &str = "model/select_ref";

/// JSON-RPC 2.0 method name for visual coordinate grounding (e.g., UI-TARS / Qwen-VL).
pub const METHOD_LOCATE: &str = "model/locate";

/// JSON-RPC 2.0 method name for exploration-time semantic verdicts (e.g., vLLM / LLM).
pub const METHOD_JUDGE: &str = "model/judge";

/// JSON-RPC 2.0 method name for exploration-time structured data extraction.
pub const METHOD_EXTRACT: &str = "model/extract";

/// JSON-RPC 2.0 method name for one iteration of a bounded autonomous `act` loop.
pub const METHOD_ACT_STEP: &str = "model/act_step";

/// JSON-RPC 2.0 method name for tiered YAML flow optimization (`da optimize`).
pub const METHOD_OPTIMIZE: &str = "model/optimize";

/// Action name recorded in `steps.jsonl` for `select-ref` diagnostics.
pub const STEP_ACTION_SELECT_REF: &str = "model.select_ref";

/// Action name recorded in `steps.jsonl` for `locate` diagnostics.
pub const STEP_ACTION_LOCATE: &str = "model.locate";

/// Action name recorded in `steps.jsonl` for `judge` diagnostics.
pub const STEP_ACTION_JUDGE: &str = "model.judge";

/// Action name recorded in `steps.jsonl` for `extract` diagnostics.
pub const STEP_ACTION_EXTRACT: &str = "model.extract";

/// Action name recorded in `steps.jsonl` for bounded `act` loop summaries.
pub const STEP_ACTION_ACT: &str = "model.act";

/// Action name recorded in `steps.jsonl` for exploration-time `wait-for` loops.
pub const STEP_ACTION_WAIT_FOR: &str = "model.wait_for";

/// Maximum number of sequential actions allowed in one `model/act_step` `actions` chunk.
pub const MAX_ACT_CHUNK_ACTIONS: usize = 5;

/// History length above which `da session act` folds older turns into `compacted_summary`.
pub const ACT_HISTORY_COMPACT_THRESHOLD: usize = 20;

/// Number of most-recent history entries preserved verbatim during sliding-window compaction.
pub const ACT_HISTORY_VERBATIM_WINDOW: usize = 12;

/// Accepted reasoning effort keywords forwarded to the built-in `genai` model layer.
pub const VALID_REASONING_EFFORTS: &[&str] = &[
    "none", "zero", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// Accepted coordinate mode keywords for visual grounding adapters.
pub const VALID_COORD_MODES: &[&str] = &[
    "auto",
    "pixels",
    "norm1000",
    "norm1",
    "bbox-pixels",
    "bbox-1000",
];

/// Coordinate system used to prompt and decode visual grounding models.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoordMode {
    /// Infer coordinate family from model name (`bbox-1000` for DeepSeek/Qwen/Doubao/GLM/Gemini/UI-TARS, `pixels` otherwise).
    #[default]
    Auto,
    /// Viewport CSS pixels (`0 <= x < width`, `0 <= y < height`).
    Pixels,
    /// Normalized `0..=1000` point or bounding-box coordinates.
    Norm1000,
    /// Normalized `0.0..=1.0` point or bounding-box coordinates.
    Norm1,
    /// `[x1, y1, x2, y2]` bounding box in viewport CSS pixels.
    BboxPixels,
    /// `[x1, y1, x2, y2]` bounding box on a `0..=1000` grid.
    Bbox1000,
}

impl CoordMode {
    /// Parses a CLI or JSON coordinate-mode keyword.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "pixels" | "pixel" | "px" => Ok(Self::Pixels),
            "norm1000" | "norm-1000" | "norm_1000" | "0..1000" => Ok(Self::Norm1000),
            "norm1" | "norm-1" | "norm_1" | "0..1" => Ok(Self::Norm1),
            "bbox-pixels" | "bbox_pixels" | "bbox-px" => Ok(Self::BboxPixels),
            "bbox-1000" | "bbox_1000" | "bbox" => Ok(Self::Bbox1000),
            _ => Err(format!(
                "unsupported coord mode `{raw}`; expected one of: {}",
                VALID_COORD_MODES.join(", ")
            )),
        }
    }

    /// Canonical kebab-case keyword for reports and serialization.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pixels => "pixels",
            Self::Norm1000 => "norm1000",
            Self::Norm1 => "norm1",
            Self::BboxPixels => "bbox-pixels",
            Self::Bbox1000 => "bbox-1000",
        }
    }

    /// Resolves `Auto` to a concrete coordinate family for the target model name.
    pub fn resolve_for_model(self, model: &str) -> Self {
        if self != Self::Auto {
            return self;
        }
        let lower = model.to_ascii_lowercase();
        if [
            "deepseek", "qwen", "doubao", "seed", "glm", "gemini", "ui-tars", "uitars", "internvl",
            "minicpm",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            Self::Bbox1000
        } else {
            Self::Pixels
        }
    }

    /// Resolves `Auto` for external JSON-RPC hooks (preserving pixel compatibility).
    pub fn resolve_for_hook(self) -> Self {
        match self {
            Self::Auto => Self::Pixels,
            other => other,
        }
    }
}

/// Normalizes and validates a `reasoning_effort` keyword (`none`/`zero`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`).
pub fn validate_reasoning_effort(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("`--reasoning-effort` must not be empty".to_string());
    }
    if VALID_REASONING_EFFORTS.contains(&normalized.as_str()) {
        Ok(normalized)
    } else {
        Err(format!(
            "unsupported reasoning effort `{raw}`; expected one of: {}",
            VALID_REASONING_EFFORTS.join(", ")
        ))
    }
}

const READ_CHUNK: usize = 8 * 1024;
const MAX_HOOK_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const POLL_SLEEP: Duration = Duration::from_millis(10);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Executable command and optional arguments for an external model hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelHookSpec {
    /// Executable program name or path (started directly without a shell).
    pub command: String,
    /// Optional arguments passed directly to `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

/// Configuration for the built-in `genai` model access layer (`ai` feature).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinModelSpec {
    /// Model name, optionally namespaced (`openai::gpt-4o-mini`, `deepseek::deepseek-chat`, `omlx::ui-tars-1.5-7b`, `genai_1::custom`).
    pub model: String,
    /// Optional explicit `genai` adapter override (`openai`, `openai_resp`, `anthropic`, `gemini`, `gemini_ix`, `deepseek`, `ollama`, `omlx`, `open_router`, `genai_<n>`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// Optional custom endpoint URL (supports `${env:NAME}`; persisted unexpanded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Optional environment variable name storing the API key (never the literal secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Optional reasoning effort keyword (`none`, `zero`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Optional default coordinate mode for visual grounding (`auto`, `pixels`, `norm1000`, `norm1`, `bbox-pixels`, `bbox-1000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coord_mode: Option<CoordMode>,
}

/// Categorized failure from invoking or validating an external model hook.
#[derive(Debug, Clone, PartialEq)]
pub enum HookError {
    /// Invalid CLI/tool invocation (such as missing hook or zero timeout).
    Usage(String),
    /// The hook process exceeded `timeout_ms` and was terminated.
    Timeout(String),
    /// The hook failed to spawn, exited non-zero, or hit a transport/provider failure.
    Environment(String),
    /// The model responded, but its structured payload failed schema or action validation.
    ///
    /// Multi-step loops (`da session act`) can feed this back into `history` for
    /// bounded self-correction while single-shot commands map it to `Environment`.
    InvalidOutput {
        message: String,
        audit: Option<Box<ModelAudit>>,
    },
}

impl HookError {
    /// Constructs a recoverable model-output validation error without audit metadata.
    pub(crate) fn invalid_output(message: impl Into<String>) -> Self {
        Self::InvalidOutput {
            message: message.into(),
            audit: None,
        }
    }

    /// Constructs a recoverable model-output validation error carrying boxed audit metadata.
    #[cfg(feature = "ai")]
    pub(crate) fn invalid_output_with_audit(
        message: impl Into<String>,
        audit: Option<ModelAudit>,
    ) -> Self {
        Self::InvalidOutput {
            message: message.into(),
            audit: audit.map(Box::new),
        }
    }

    /// Maps this error to its process [`ExitCode`] and JSON error kind string.
    pub fn into_code_and_kind(self) -> (ExitCode, &'static str, String) {
        match self {
            Self::Usage(msg) => (ExitCode::Usage, "usage", msg),
            Self::Timeout(msg) => (ExitCode::Timeout, "timeout", msg),
            Self::Environment(msg) | Self::InvalidOutput { message: msg, .. } => {
                (ExitCode::Environment, "environment", msg)
            }
        }
    }
}

/// Redacted audit metadata returned by a model hook invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelAudit {
    /// Identifier of the model that produced the decision.
    pub model: String,
    /// Optional calibrated confidence in `0.0..=1.0`.
    pub confidence: Option<f64>,
    /// Hook-reported inference latency in ms, or measured RPC round-trip ms if omitted.
    pub latency_ms: u64,
    /// Optional token/compute usage object.
    pub usage: Option<Value>,
    /// Optional provider or adapter trace identifier.
    pub trace_id: Option<String>,
}

/// Input parameters for [`METHOD_SELECT_REF`].
pub struct SelectRefParams<'a> {
    pub session_id: &'a str,
    pub session_kind: &'a str,
    pub query: &'a str,
    pub candidates: &'a [Value],
}

/// Validated response from [`METHOD_SELECT_REF`].
#[derive(Debug, Clone)]
pub struct SelectRefOutcome {
    pub selected_ref: String,
    pub audit: ModelAudit,
}

/// Stage-1 anchor position inside a zoomed Stage-2 crop (normalized `0..=1000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropAnchor {
    /// Horizontal position of the Stage-1 target inside the cropped image (`0..=1000`).
    pub rel_x_1000: u16,
    /// Vertical position of the Stage-1 target inside the cropped image (`0..=1000`).
    pub rel_y_1000: u16,
    /// True when viewport edge clamping shifted the Stage-1 target away from the crop center.
    pub edge_clamped: bool,
}

/// Input parameters for [`METHOD_LOCATE`].
pub struct LocateParams<'a> {
    pub session_id: &'a str,
    pub session_kind: &'a str,
    pub query: &'a str,
    pub masked_png: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub coord_mode: CoordMode,
    pub som_marks: Option<&'a [MaskedSomMark]>,
    pub crop_hint: Option<&'a str>,
    pub crop_anchor: Option<CropAnchor>,
}

/// Located logical viewport point (and optional bbox / SoM badge ID) returned by [`METHOD_LOCATE`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocatedPoint {
    pub x: f64,
    pub y: f64,
    pub bbox: Option<[f64; 4]>,
    pub som_id: Option<usize>,
}

/// Validated response from [`METHOD_LOCATE`].
#[derive(Debug, Clone)]
pub struct LocateOutcome {
    /// Located target coordinates, or `None` when the model reports `found: false`.
    pub target: Option<LocatedPoint>,
    /// Optional redacted explanation returned when `target` is `None`.
    pub refusal_reason: Option<String>,
    pub effective_coord_mode: CoordMode,
    pub audit: ModelAudit,
}

/// Input parameters for [`METHOD_JUDGE`].
pub struct JudgeParams<'a> {
    pub session_id: &'a str,
    pub session_kind: &'a str,
    pub rubric: &'a str,
    pub snapshot: Option<&'a Value>,
    pub evidence: Option<&'a Value>,
    pub masked_capture: Option<&'a MaskedViewportCapture>,
}

/// Validated response from [`METHOD_JUDGE`].
#[derive(Debug, Clone)]
pub struct JudgeOutcome {
    pub passed: bool,
    pub rationale: String,
    pub audit: ModelAudit,
}

/// Input parameters for [`METHOD_EXTRACT`].
pub struct ExtractParams<'a> {
    pub session_id: &'a str,
    pub session_kind: &'a str,
    pub query: &'a str,
    pub schema: Option<&'a Value>,
    pub snapshot: Option<&'a Value>,
    pub evidence: Option<&'a Value>,
    pub masked_capture: Option<&'a MaskedViewportCapture>,
}

/// Validated response from [`METHOD_EXTRACT`].
#[derive(Debug, Clone)]
pub struct ExtractOutcome {
    pub data: Value,
    pub audit: ModelAudit,
}

/// Input parameters for [`METHOD_ACT_STEP`].
pub struct ActStepParams<'a> {
    pub session_id: &'a str,
    pub session_kind: &'a str,
    pub goal: &'a str,
    pub step_index: usize,
    pub max_steps: usize,
    pub available_actions: &'a [String],
    pub history: &'a [Value],
    pub snapshot: Option<&'a Value>,
    pub evidence: Option<&'a Value>,
    pub masked_capture: Option<&'a MaskedViewportCapture>,
    pub coord_mode: CoordMode,
    pub som_marks: Option<&'a [MaskedSomMark]>,
}

/// Decision status returned by [`METHOD_ACT_STEP`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActStepStatus {
    Continue,
    Done,
    Failed,
}

impl ActStepStatus {
    /// Returns the canonical lowercase status string (`continue`, `done`, or `failed`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// Concrete step or visual action returned by [`METHOD_ACT_STEP`] when `status` is `continue`.
#[derive(Debug, Clone, PartialEq)]
pub enum ActStepAction {
    /// Invoke a registered non-diagnostic `da` action (`use` + `with`).
    Step { use_action: String, with: Value },
    /// Click visual coordinates `(x, y)` (with optional button/modifiers) and synthesize a deterministic locator.
    LocateClick {
        x: f64,
        y: f64,
        button: Option<String>,
        modifiers: Vec<String>,
    },
    /// Type text at visual coordinates `(x, y)` and synthesize a deterministic locator.
    LocateType { x: f64, y: f64, text: String },
    /// Drag from visual coordinates `(from_x, from_y)` to `(to_x, to_y)` (CoordMode-aware).
    LocateDrag {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        button: Option<String>,
        steps: Option<u32>,
        duration_ms: Option<u64>,
    },
    /// Move pointer onto visual coordinates `(x, y)` (CoordMode-aware).
    LocateHover { x: f64, y: f64 },
    /// Scroll wheel at visual coordinates `(x, y)` by `(delta_x, delta_y)` (CoordMode-aware).
    LocateScroll {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    },
}

/// Optional visual grounding metadata parsed alongside visual `locate_*` actions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActVisualHint {
    /// Logical viewport bounding box `[x1, y1, x2, y2]` when returned by the model or SoM legend.
    pub bbox: Option<[f64; 4]>,
    /// Matched Set-of-Mark badge identifier when the action targeted a SoM badge.
    pub som_id: Option<usize>,
    /// True when the model explicitly requested ROI zoom-in refinement (`"zoom": true`).
    pub zoom: bool,
    /// Optional redacted target description (`target` / `query` / `from_target`) used for Stage-2 ROI refinement.
    pub target_description: Option<String>,
    /// Optional logical viewport bounding box for a `locate_drag` destination endpoint.
    pub to_bbox: Option<[f64; 4]>,
    /// Optional redacted target description for a `locate_drag` destination (`to_target`).
    pub to_target_description: Option<String>,
}

/// Optional extended context attached to [`METHOD_ACT_STEP`] requests for hybrid,
/// long-horizon, verification-gated, unmasked-sandbox, and ROI-zoom sessions.
#[derive(Debug, Clone, Default)]
pub struct ActStepExtras<'a> {
    /// Whether the session is running in hybrid multi-driver mode.
    pub hybrid: bool,
    /// Pinned constraints carried verbatim on every iteration (never compacted out).
    pub constraints: &'a [String],
    /// Structured summary of older history turns folded out of the verbatim window.
    pub compacted_summary: Option<&'a str>,
    /// Count of older history turns folded into `compacted_summary`.
    pub compacted_steps_count: usize,
    /// Whether the verify-before-done completion gate is enabled.
    pub verify_before_done: bool,
    /// Whether opt-in input masking is enabled (`mask_inputs: true`).
    pub mask_inputs: bool,
    /// Whether legacy explicit unmasked sandbox capture flag is active (`mask_inputs: false`).
    pub allow_unmasked: bool,
    /// Whether opt-in two-stage ROI zoom-in grounding refinement is enabled.
    pub roi_zoom: bool,
}

/// Validated response from [`METHOD_ACT_STEP`].
#[derive(Debug, Clone)]
pub struct ActStepOutcome {
    pub status: ActStepStatus,
    pub summary: String,
    pub reason: Option<String>,
    /// Primary (or sole) action returned when `status` is `continue`.
    pub action: Option<ActStepAction>,
    /// Full bounded sequence (`1..=5`) of actions returned when `status` is `continue`.
    pub actions: Vec<ActStepAction>,
    /// Optional visual grounding metadata parallel to `actions`.
    pub visual_hints: Vec<Option<ActVisualHint>>,
    pub audit: ModelAudit,
}

/// Parsed fields validated from a `model/act_step` JSON object.
#[derive(Debug, Clone)]
pub(crate) struct ValidatedActStep {
    pub status: ActStepStatus,
    pub summary: String,
    pub reason: Option<String>,
    pub actions: Vec<ActStepAction>,
    pub visual_hints: Vec<Option<ActVisualHint>>,
}

/// Input parameters for [`METHOD_OPTIMIZE`].
pub struct OptimizeParams<'a> {
    pub case_file: &'a str,
    pub case_yaml: &'a str,
    pub allow_api_shortcuts: bool,
    pub available_steps: &'a [String],
    pub trace_summary: &'a [Value],
    pub network_entries: &'a [Value],
}

/// One structured optimization change reported by [`METHOD_OPTIMIZE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptimizationChange {
    pub category: String,
    pub description: String,
    #[serde(default)]
    pub steps_before: Vec<usize>,
    #[serde(default)]
    pub steps_after: Vec<usize>,
}

/// One advisory Tier-2 API shortcut opportunity identified by [`METHOD_OPTIMIZE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiShortcutSuggestion {
    #[serde(default)]
    pub steps: Vec<usize>,
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub auth_dependencies: Vec<String>,
    pub rationale: String,
}

/// Validated response from [`METHOD_OPTIMIZE`].
#[derive(Debug, Clone)]
pub struct OptimizeModelOutcome {
    /// Raw candidate YAML text (unredacted so the caller's credential gate can
    /// detect and reject any leaked secrets before writing or returning).
    pub optimized_yaml: String,
    pub summary: String,
    pub changes: Vec<OptimizationChange>,
    pub api_shortcut_suggestions: Vec<ApiShortcutSuggestion>,
    pub audit: ModelAudit,
}

/// Extracts flat candidate objects with a `ref` from a session snapshot JSON.
pub fn extract_snapshot_candidates(snapshot: &Value) -> Vec<Value> {
    if let Some(elements) = snapshot.get("elements").and_then(Value::as_array) {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for item in elements {
            if let Some(obj) = item.as_object()
                && let Some(r) = obj.get("ref").and_then(Value::as_str)
                && !r.is_empty()
                && seen.insert(r.to_string())
            {
                let mut clean = obj.clone();
                clean.remove("children");
                out.push(Value::Object(clean));
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    if let Some(tree) = snapshot.get("tree").and_then(Value::as_array) {
        collect_tree_candidates(tree, &mut seen, &mut out);
    }
    out
}

fn collect_tree_candidates(nodes: &[Value], seen: &mut BTreeSet<String>, out: &mut Vec<Value>) {
    for node in nodes {
        let Some(obj) = node.as_object() else {
            continue;
        };
        if let Some(r) = obj.get("ref").and_then(Value::as_str)
            && !r.is_empty()
            && seen.insert(r.to_string())
        {
            let mut clean = Map::new();
            for (k, v) in obj {
                if k != "children" {
                    clean.insert(k.clone(), v.clone());
                }
            }
            out.push(Value::Object(clean));
        }
        if let Some(children) = obj.get("children").and_then(Value::as_array) {
            collect_tree_candidates(children, seen, out);
        }
    }
}

/// Invokes `model/select_ref` and verifies that the chosen `ref` belongs to `candidates`.
pub fn call_select_ref(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    params: SelectRefParams<'_>,
    secrets: &Secrets,
) -> Result<SelectRefOutcome, HookError> {
    let valid_refs: BTreeSet<&str> = params
        .candidates
        .iter()
        .filter_map(|c| c.get("ref").and_then(Value::as_str))
        .collect();

    let raw_params = json!({
        "session_id": params.session_id,
        "session_kind": params.session_kind,
        "query": params.query,
        "candidates": params.candidates,
    });
    let redacted_params = secrets.redact_json(&raw_params);

    let (result, elapsed_ms) = invoke_jsonrpc(
        hook,
        timeout_ms,
        METHOD_SELECT_REF,
        redacted_params,
        secrets,
    )?;
    let obj = expect_result_object(&result, METHOD_SELECT_REF, secrets)?;
    let selected_ref = validate_select_ref_choice(obj, &valid_refs, secrets)?;
    let audit = parse_audit(obj, METHOD_SELECT_REF, elapsed_ms, secrets)?;
    Ok(SelectRefOutcome {
        selected_ref,
        audit,
    })
}

/// Invokes `model/locate` with an input-masked PNG and validates `(x, y)` bounds.
pub fn call_locate(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    params: LocateParams<'_>,
    secrets: &Secrets,
) -> Result<LocateOutcome, HookError> {
    if params.width == 0 || params.height == 0 {
        return Err(HookError::Environment(
            "cannot call `model/locate` with a zero-sized viewport".to_string(),
        ));
    }
    let effective_mode = params.coord_mode.resolve_for_hook();
    let image_base64 = base64_encode(params.masked_png);
    let mut rpc_params = json!({
        "session_id": secrets.redact(params.session_id),
        "session_kind": secrets.redact(params.session_kind),
        "query": secrets.redact(params.query),
        "image_base64": image_base64,
        "mime_type": "image/png",
        "viewport": {
            "width": params.width,
            "height": params.height,
        },
        "coord_mode": effective_mode.as_str(),
    });
    if let Some(marks) = params.som_marks
        && let Some(map) = rpc_params.as_object_mut()
    {
        map.insert("som_marks".to_string(), som_legend_json(marks, secrets));
    }
    if let Some(hint) = params.crop_hint
        && let Some(map) = rpc_params.as_object_mut()
    {
        map.insert("crop_hint".to_string(), Value::String(secrets.redact(hint)));
    }
    if let Some(anchor) = params.crop_anchor
        && let Some(map) = rpc_params.as_object_mut()
    {
        map.insert(
            "crop_anchor".to_string(),
            json!({
                "x_1000": anchor.rel_x_1000,
                "y_1000": anchor.rel_y_1000,
                "edge_clamped": anchor.edge_clamped,
            }),
        );
    }

    let (result, elapsed_ms) =
        invoke_jsonrpc(hook, timeout_ms, METHOD_LOCATE, rpc_params, secrets)?;
    let obj = expect_result_object(&result, METHOD_LOCATE, secrets)?;
    let decoded = decode_locate_response(
        obj,
        params.width,
        params.height,
        effective_mode,
        params.som_marks,
        METHOD_LOCATE,
        secrets,
    )?;
    let audit = parse_audit(obj, METHOD_LOCATE, elapsed_ms, secrets)?;
    let (target, refusal_reason) = match decoded {
        DecodedLocate::Found(pt) => (Some(pt), None),
        DecodedLocate::NotFound { reason } => (None, reason),
    };
    Ok(LocateOutcome {
        target,
        refusal_reason,
        effective_coord_mode: effective_mode,
        audit,
    })
}

/// Builds a compact redacted Set-of-Mark legend array suitable for prompts and RPC payloads.
pub(crate) fn som_legend_json(marks: &[MaskedSomMark], secrets: &Secrets) -> Value {
    let items: Vec<Value> = marks
        .iter()
        .map(|mark| {
            let mut obj = Map::new();
            obj.insert("id".to_string(), json!(mark.id));
            obj.insert("role".to_string(), json!(mark.role));
            if !mark.label.is_empty() {
                obj.insert("label".to_string(), json!(secrets.redact(&mark.label)));
            }
            if let Some(ref_id) = &mark.ref_id {
                obj.insert("ref".to_string(), json!(ref_id));
            }
            obj.insert(
                "bbox".to_string(),
                json!([mark.x, mark.y, mark.x + mark.width, mark.y + mark.height]),
            );
            Value::Object(obj)
        })
        .collect();
    Value::Array(items)
}

/// Sums numeric token/counter fields across two optional usage JSON objects.
pub(crate) fn merge_usage(acc: Option<Value>, next: Option<&Value>) -> Option<Value> {
    match (acc, next) {
        (None, None) => None,
        (Some(existing), None) => Some(existing),
        (None, Some(incoming)) => Some(incoming.clone()),
        (Some(Value::Object(mut left)), Some(Value::Object(right))) => {
            for (k, v) in right {
                if let (Some(a), Some(b)) = (left.get(k).and_then(Value::as_u64), v.as_u64()) {
                    left.insert(k.clone(), json!(a.saturating_add(b)));
                } else if let (Some(a), Some(b)) = (left.get(k).and_then(Value::as_f64), v.as_f64())
                    && a.is_finite()
                    && b.is_finite()
                {
                    left.insert(k.clone(), json!(a + b));
                } else if !left.contains_key(k) {
                    left.insert(k.clone(), v.clone());
                }
            }
            Some(Value::Object(left))
        }
        (Some(existing), Some(_)) => Some(existing),
    }
}

fn insert_optional_json(map: &mut Map<String, Value>, key: &str, val: Option<&Value>) {
    if let Some(v) = val {
        map.insert(key.to_string(), v.clone());
    }
}

pub(crate) fn build_judge_payload(params: &JudgeParams<'_>, secrets: &Secrets) -> Value {
    let mut map = Map::new();
    map.insert(
        "session_id".to_string(),
        Value::String(params.session_id.to_string()),
    );
    map.insert(
        "session_kind".to_string(),
        Value::String(params.session_kind.to_string()),
    );
    map.insert(
        "rubric".to_string(),
        Value::String(params.rubric.to_string()),
    );
    insert_optional_json(&mut map, "snapshot", params.snapshot);
    insert_optional_json(&mut map, "evidence", params.evidence);
    secrets.redact_json(&Value::Object(map))
}

pub(crate) fn build_extract_payload(params: &ExtractParams<'_>, secrets: &Secrets) -> Value {
    let mut map = Map::new();
    map.insert(
        "session_id".to_string(),
        Value::String(params.session_id.to_string()),
    );
    map.insert(
        "session_kind".to_string(),
        Value::String(params.session_kind.to_string()),
    );
    map.insert("query".to_string(), Value::String(params.query.to_string()));
    insert_optional_json(&mut map, "schema", params.schema);
    insert_optional_json(&mut map, "snapshot", params.snapshot);
    insert_optional_json(&mut map, "evidence", params.evidence);
    secrets.redact_json(&Value::Object(map))
}

#[allow(
    dead_code,
    reason = "kept as zero-extras wrapper for callers without extended act options"
)]
pub(crate) fn build_act_step_payload(params: &ActStepParams<'_>, secrets: &Secrets) -> Value {
    build_act_step_payload_with_extras(params, &ActStepExtras::default(), secrets)
}

pub(crate) fn build_act_step_payload_with_extras(
    params: &ActStepParams<'_>,
    extras: &ActStepExtras<'_>,
    secrets: &Secrets,
) -> Value {
    let mut map = Map::new();
    map.insert(
        "session_id".to_string(),
        Value::String(params.session_id.to_string()),
    );
    map.insert(
        "session_kind".to_string(),
        Value::String(params.session_kind.to_string()),
    );
    map.insert("goal".to_string(), Value::String(params.goal.to_string()));
    map.insert("step_index".to_string(), json!(params.step_index));
    map.insert("max_steps".to_string(), json!(params.max_steps));
    map.insert(
        "available_actions".to_string(),
        json!(params.available_actions),
    );
    if extras.hybrid {
        map.insert("hybrid".to_string(), Value::Bool(true));
    }
    if !extras.constraints.is_empty() {
        map.insert("constraints".to_string(), json!(extras.constraints));
    }
    if extras.compacted_steps_count > 0 {
        let count = json!(extras.compacted_steps_count);
        map.insert("compacted_steps_count".to_string(), count);
        if let Some(s) = extras.compacted_summary {
            map.insert(
                "compacted_summary".to_string(),
                Value::String(s.to_string()),
            );
        }
    }
    if extras.verify_before_done {
        map.insert("verify_before_done".to_string(), Value::Bool(true));
    }
    if extras.mask_inputs {
        map.insert("capture_policy".to_string(), json!({ "mask_inputs": true }));
    } else if extras.allow_unmasked {
        map.insert(
            "capture_policy".to_string(),
            json!({ "mask_inputs": false, "allow_unmasked": true }),
        );
    }
    if extras.roi_zoom {
        map.insert("roi_zoom".to_string(), Value::Bool(true));
    }
    map.insert("history".to_string(), Value::Array(params.history.to_vec()));
    insert_optional_json(&mut map, "snapshot", params.snapshot);
    insert_optional_json(&mut map, "evidence", params.evidence);
    secrets.redact_json(&Value::Object(map))
}

fn attach_masked_capture(
    payload: &mut Value,
    capture: Option<&MaskedViewportCapture>,
    method: &str,
) -> Result<(), HookError> {
    let Some(capture) = capture else {
        return Ok(());
    };
    if capture.width == 0 || capture.height == 0 {
        return Err(HookError::Environment(format!(
            "cannot call `{method}` with a zero-sized viewport"
        )));
    }
    if let Value::Object(obj) = payload {
        obj.insert(
            "image_base64".to_string(),
            Value::String(base64_encode(&capture.png)),
        );
        obj.insert(
            "mime_type".to_string(),
            Value::String("image/png".to_string()),
        );
        obj.insert(
            "viewport".to_string(),
            json!({ "width": capture.width, "height": capture.height }),
        );
    }
    Ok(())
}

/// Invokes `model/judge` over redacted session evidence and parses the verdict.
pub fn call_judge(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    params: JudgeParams<'_>,
    secrets: &Secrets,
) -> Result<JudgeOutcome, HookError> {
    let mut redacted_params = build_judge_payload(&params, secrets);
    attach_masked_capture(&mut redacted_params, params.masked_capture, METHOD_JUDGE)?;

    let (result, elapsed_ms) =
        invoke_jsonrpc(hook, timeout_ms, METHOD_JUDGE, redacted_params, secrets)?;
    let obj = expect_result_object(&result, METHOD_JUDGE, secrets)?;
    let (passed, rationale) = validate_judge_fields(obj, secrets)?;
    let audit = parse_audit(obj, METHOD_JUDGE, elapsed_ms, secrets)?;
    Ok(JudgeOutcome {
        passed,
        rationale,
        audit,
    })
}

/// Invokes `model/extract` over redacted session evidence and validates extracted JSON `data`.
pub fn call_extract(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    params: ExtractParams<'_>,
    secrets: &Secrets,
) -> Result<ExtractOutcome, HookError> {
    let mut redacted_params = build_extract_payload(&params, secrets);
    attach_masked_capture(&mut redacted_params, params.masked_capture, METHOD_EXTRACT)?;

    let (result, elapsed_ms) =
        invoke_jsonrpc(hook, timeout_ms, METHOD_EXTRACT, redacted_params, secrets)?;
    let obj = expect_result_object(&result, METHOD_EXTRACT, secrets)?;
    let data = validate_extract_fields(obj, secrets)?;
    let audit = parse_audit(obj, METHOD_EXTRACT, elapsed_ms, secrets)?;
    Ok(ExtractOutcome { data, audit })
}

/// Invokes `model/optimize` over redacted case YAML, trace summaries, and
/// captured network metadata, returning the validated optimization proposal.
pub fn call_optimize(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    params: OptimizeParams<'_>,
    secrets: &Secrets,
) -> Result<OptimizeModelOutcome, HookError> {
    let redacted_params = build_optimize_payload(&params, secrets);
    let (result, elapsed_ms) =
        invoke_jsonrpc(hook, timeout_ms, METHOD_OPTIMIZE, redacted_params, secrets)?;
    let obj = expect_result_object(&result, METHOD_OPTIMIZE, secrets)?;
    let (optimized_yaml, summary, changes, api_shortcut_suggestions) =
        validate_optimize_fields(obj, secrets)?;
    let audit = parse_audit(obj, METHOD_OPTIMIZE, elapsed_ms, secrets)?;
    Ok(OptimizeModelOutcome {
        optimized_yaml,
        summary,
        changes,
        api_shortcut_suggestions,
        audit,
    })
}

/// Invokes `model/act_step` to choose the next step, visual target, or terminal status.
pub fn call_act_step(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    params: ActStepParams<'_>,
    secrets: &Secrets,
) -> Result<ActStepOutcome, HookError> {
    call_act_step_with_extras(hook, timeout_ms, params, &ActStepExtras::default(), secrets)
}

/// Invokes `model/act_step` with extended hybrid/compaction/policy context.
pub fn call_act_step_with_extras(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    params: ActStepParams<'_>,
    extras: &ActStepExtras<'_>,
    secrets: &Secrets,
) -> Result<ActStepOutcome, HookError> {
    let effective_mode = if params.masked_capture.is_some() {
        params.coord_mode.resolve_for_hook()
    } else {
        CoordMode::Pixels
    };
    let mut redacted_params = build_act_step_payload_with_extras(&params, extras, secrets);
    attach_masked_capture(&mut redacted_params, params.masked_capture, METHOD_ACT_STEP)?;
    if let Some(marks) = params.som_marks
        && let Some(map) = redacted_params.as_object_mut()
    {
        map.insert("som_marks".to_string(), som_legend_json(marks, secrets));
    }
    if params.masked_capture.is_some()
        && effective_mode != CoordMode::Pixels
        && let Some(map) = redacted_params.as_object_mut()
    {
        map.insert("coord_mode".to_string(), json!(effective_mode.as_str()));
    }

    let (result, elapsed_ms) =
        invoke_jsonrpc(hook, timeout_ms, METHOD_ACT_STEP, redacted_params, secrets)?;
    let obj = expect_result_object(&result, METHOD_ACT_STEP, secrets)?;
    let viewport = params.masked_capture.map(|c| (c.width, c.height));
    let validated =
        match validate_act_step_with_mode(obj, viewport, effective_mode, params.som_marks, secrets)
        {
            Ok(fields) => fields,
            Err(HookError::InvalidOutput { message, audit }) => {
                let best_audit = audit.or_else(|| {
                    parse_audit(obj, METHOD_ACT_STEP, elapsed_ms, secrets)
                        .ok()
                        .map(Box::new)
                });
                return Err(HookError::InvalidOutput {
                    message,
                    audit: best_audit,
                });
            }
            Err(err) => return Err(err),
        };
    let audit = parse_audit(obj, METHOD_ACT_STEP, elapsed_ms, secrets)?;
    let action = validated.actions.first().cloned();
    Ok(ActStepOutcome {
        status: validated.status,
        summary: validated.summary,
        reason: validated.reason,
        action,
        actions: validated.actions,
        visual_hints: validated.visual_hints,
        audit,
    })
}

pub(crate) fn validate_select_ref_choice(
    obj: &Map<String, Value>,
    valid_refs: &BTreeSet<&str>,
    secrets: &Secrets,
) -> Result<String, HookError> {
    let selected_ref = required_non_empty_str(obj, "ref", METHOD_SELECT_REF, secrets)?;
    if !valid_refs.contains(selected_ref.as_str()) {
        return Err(HookError::Environment(secrets.redact(&format!(
            "model `{METHOD_SELECT_REF}` returned ref `{selected_ref}`, which is not in the active snapshot candidates"
        ))));
    }
    Ok(selected_ref)
}

pub(crate) fn validate_point_in_viewport(
    x: f64,
    y: f64,
    width: u32,
    height: u32,
    method: &str,
) -> Result<(), HookError> {
    if x < 0.0 || y < 0.0 || x >= f64::from(width) || y >= f64::from(height) {
        return Err(HookError::invalid_output(format!(
            "model `{method}` returned coordinates ({x}, {y}) outside the {width}x{height} viewport"
        )));
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn validate_locate_coords(
    obj: &Map<String, Value>,
    width: u32,
    height: u32,
) -> Result<(f64, f64), HookError> {
    let secrets = Secrets::new();
    match decode_locate_response(
        obj,
        width,
        height,
        CoordMode::Pixels,
        None,
        METHOD_LOCATE,
        &secrets,
    )? {
        DecodedLocate::Found(pt) => Ok((pt.x, pt.y)),
        DecodedLocate::NotFound { reason } => {
            Err(HookError::invalid_output(reason.unwrap_or_else(|| {
                "target not found on screen".to_string()
            })))
        }
    }
}

/// Decoded visual grounding decision: either located viewport coordinates or an explicit refusal.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DecodedLocate {
    Found(LocatedPoint),
    NotFound { reason: Option<String> },
}

/// Decodes a locate response supporting explicit `found: false` refusal as well as
/// `som_id`, `[x1, y1, x2, y2]` `bbox`, or `(x, y)` points across all [`CoordMode`]
/// adapters into logical viewport pixels.
pub(crate) fn decode_locate_response(
    obj: &Map<String, Value>,
    width: u32,
    height: u32,
    mode: CoordMode,
    som_marks: Option<&[MaskedSomMark]>,
    method: &str,
    secrets: &Secrets,
) -> Result<DecodedLocate, HookError> {
    decode_location(obj, Some((width, height)), mode, som_marks, method, secrets)
}

fn decode_location(
    obj: &Map<String, Value>,
    viewport: Option<(u32, u32)>,
    mode: CoordMode,
    som_marks: Option<&[MaskedSomMark]>,
    method: &str,
    secrets: &Secrets,
) -> Result<DecodedLocate, HookError> {
    match obj.get("found") {
        Some(Value::Bool(false)) => {
            let reason = match obj.get("reason") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => {
                    let trimmed = raw.trim();
                    (!trimmed.is_empty()).then(|| secrets.redact(trimmed))
                }
                Some(_) => {
                    return Err(HookError::invalid_output(format!(
                        "model `{method}` field `reason` must be a string"
                    )));
                }
            };
            return Ok(DecodedLocate::NotFound { reason });
        }
        None | Some(Value::Bool(true)) => {}
        Some(_) => {
            return Err(HookError::invalid_output(format!(
                "model `{method}` field `found` must be a boolean"
            )));
        }
    }

    let Some((width, height)) = viewport else {
        if obj.get("som_id").is_some_and(|v| !v.is_null())
            || obj.get("bbox").is_some_and(|v| !v.is_null())
        {
            return Err(HookError::invalid_output(format!(
                "model `{method}` returned `bbox` or `som_id` without an active screenshot viewport; re-run with `--screenshot` or `--som`"
            )));
        }
        if matches!(
            mode,
            CoordMode::Bbox1000 | CoordMode::Norm1000 | CoordMode::Norm1
        ) {
            return Err(HookError::invalid_output(format!(
                "model `{method}` coordinate mode `{}` requires an active screenshot viewport; re-run with `--screenshot`",
                mode.as_str()
            )));
        }
        let x = required_finite_f64(obj, "x", method)?;
        let y = required_finite_f64(obj, "y", method)?;
        if x < 0.0 || y < 0.0 {
            return Err(HookError::invalid_output(format!(
                "model `{method}` coordinates ({x}, {y}) must be non-negative"
            )));
        }
        return Ok(DecodedLocate::Found(LocatedPoint {
            x,
            y,
            bbox: None,
            som_id: None,
        }));
    };
    let w = f64::from(width);
    let h = f64::from(height);
    let max_x = (w - 0.001).max(0.0);
    let max_y = (h - 0.001).max(0.0);

    if let Some(som_val) = obj.get("som_id").filter(|v| !v.is_null()) {
        let raw_id = som_val.as_u64().ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{method}` field `som_id` must be a positive integer"
            ))
        })?;
        let id = usize::try_from(raw_id).map_err(|_| {
            HookError::invalid_output(format!("model `{method}` field `som_id` is out of range"))
        })?;
        let marks = som_marks.ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{method}` returned `som_id` ({id}), but Set-of-Mark overlays were not active"
            ))
        })?;
        let mark = marks.iter().find(|m| m.id == id).ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{method}` returned `som_id` ({id}) not present in the active SoM legend"
            ))
        })?;
        let cx = (mark.x + mark.width / 2.0).clamp(0.0, max_x);
        let cy = (mark.y + mark.height / 2.0).clamp(0.0, max_y);
        let bbox = [
            mark.x.clamp(0.0, w),
            mark.y.clamp(0.0, h),
            (mark.x + mark.width).clamp(0.0, w),
            (mark.y + mark.height).clamp(0.0, h),
        ];
        return Ok(DecodedLocate::Found(LocatedPoint {
            x: cx,
            y: cy,
            bbox: Some(bbox),
            som_id: Some(id),
        }));
    }

    if let Some(bbox_val) = obj.get("bbox").filter(|v| !v.is_null()) {
        let arr = bbox_val.as_array().ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{method}` field `bbox` must be an array `[x1, y1, x2, y2]`"
            ))
        })?;
        if arr.len() != 4 {
            return Err(HookError::invalid_output(format!(
                "model `{method}` field `bbox` must contain exactly 4 numbers `[x1, y1, x2, y2]`"
            )));
        }
        let mut raw = [0.0_f64; 4];
        for (i, item) in arr.iter().enumerate() {
            raw[i] = item.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
                HookError::invalid_output(format!(
                    "model `{method}` field `bbox[{i}]` must be a finite number"
                ))
            })?;
        }
        let [rx1, ry1, rx2, ry2] = raw;
        if rx1 > rx2 || ry1 > ry2 {
            return Err(HookError::invalid_output(format!(
                "model `{method}` returned inverted `bbox` [{rx1}, {ry1}, {rx2}, {ry2}]"
            )));
        }
        let (px1, py1, px2, py2) = match mode {
            CoordMode::Norm1000 | CoordMode::Bbox1000 => {
                if rx1 < 0.0 || ry1 < 0.0 || rx2 > 1000.0 || ry2 > 1000.0 {
                    return Err(HookError::invalid_output(format!(
                        "model `{method}` returned `bbox` [{rx1}, {ry1}, {rx2}, {ry2}] outside 0..=1000"
                    )));
                }
                (
                    rx1 * w / 1000.0,
                    ry1 * h / 1000.0,
                    rx2 * w / 1000.0,
                    ry2 * h / 1000.0,
                )
            }
            CoordMode::Norm1 => {
                if rx1 < 0.0 || ry1 < 0.0 || rx2 > 1.0 || ry2 > 1.0 {
                    return Err(HookError::invalid_output(format!(
                        "model `{method}` returned `bbox` [{rx1}, {ry1}, {rx2}, {ry2}] outside 0..=1"
                    )));
                }
                (rx1 * w, ry1 * h, rx2 * w, ry2 * h)
            }
            CoordMode::Auto | CoordMode::Pixels | CoordMode::BboxPixels => {
                if rx1 < 0.0 || ry1 < 0.0 || rx2 > w || ry2 > h {
                    return Err(HookError::invalid_output(format!(
                        "model `{method}` returned `bbox` [{rx1}, {ry1}, {rx2}, {ry2}] outside the {width}x{height} viewport"
                    )));
                }
                (rx1, ry1, rx2, ry2)
            }
        };
        let cx = ((px1 + px2) / 2.0).clamp(0.0, max_x);
        let cy = ((py1 + py2) / 2.0).clamp(0.0, max_y);
        validate_point_in_viewport(cx, cy, width, height, method)?;
        return Ok(DecodedLocate::Found(LocatedPoint {
            x: cx,
            y: cy,
            bbox: Some([px1, py1, px2, py2]),
            som_id: None,
        }));
    }

    let rx = required_finite_f64(obj, "x", method)?;
    let ry = required_finite_f64(obj, "y", method)?;
    let (px, py) = match mode {
        CoordMode::Norm1000 | CoordMode::Bbox1000 => {
            if !(0.0..=1000.0).contains(&rx) || !(0.0..=1000.0).contains(&ry) {
                return Err(HookError::invalid_output(format!(
                    "model `{method}` returned coordinates ({rx}, {ry}) outside 0..=1000"
                )));
            }
            (
                (rx * w / 1000.0).clamp(0.0, max_x),
                (ry * h / 1000.0).clamp(0.0, max_y),
            )
        }
        CoordMode::Norm1 => {
            if !(0.0..=1.0).contains(&rx) || !(0.0..=1.0).contains(&ry) {
                return Err(HookError::invalid_output(format!(
                    "model `{method}` returned coordinates ({rx}, {ry}) outside 0..=1"
                )));
            }
            ((rx * w).clamp(0.0, max_x), (ry * h).clamp(0.0, max_y))
        }
        CoordMode::Auto | CoordMode::Pixels | CoordMode::BboxPixels => {
            validate_point_in_viewport(rx, ry, width, height, method)?;
            (rx, ry)
        }
    };
    Ok(DecodedLocate::Found(LocatedPoint {
        x: px,
        y: py,
        bbox: None,
        som_id: None,
    }))
}

pub(crate) fn validate_judge_fields(
    obj: &Map<String, Value>,
    secrets: &Secrets,
) -> Result<(bool, String), HookError> {
    let passed = obj.get("passed").and_then(Value::as_bool).ok_or_else(|| {
        HookError::Environment(format!(
            "model `{METHOD_JUDGE}` response must carry boolean `passed`"
        ))
    })?;
    let rationale = obj
        .get("rationale")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            HookError::Environment(format!(
                "model `{METHOD_JUDGE}` response must carry string `rationale`"
            ))
        })?;
    Ok((passed, secrets.redact(rationale)))
}

pub(crate) fn validate_extract_fields(
    obj: &Map<String, Value>,
    secrets: &Secrets,
) -> Result<Value, HookError> {
    let data = obj.get("data").ok_or_else(|| {
        HookError::Environment(format!(
            "model `{METHOD_EXTRACT}` response must carry field `data`"
        ))
    })?;
    Ok(secrets.redact_json(data))
}

pub(crate) fn build_optimize_payload(params: &OptimizeParams<'_>, secrets: &Secrets) -> Value {
    let tier = if params.allow_api_shortcuts {
        "tier2_api_shortcuts"
    } else {
        "tier1_ui_only"
    };
    secrets.redact_json(&json!({
        "case_file": params.case_file,
        "case_yaml": params.case_yaml,
        "tier": tier,
        "allow_api_shortcuts": params.allow_api_shortcuts,
        "available_steps": params.available_steps,
        "trace_summary": params.trace_summary,
        "network_entries": params.network_entries,
    }))
}

fn strip_yaml_fences(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = match rest.find('\n') {
            Some(idx) => &rest[idx + 1..],
            None => rest,
        };
        if let Some(body) = after_lang.trim_end().strip_suffix("```") {
            return format!("{}\n", body.trim_end());
        }
    }
    if raw.ends_with('\n') {
        raw.to_string()
    } else {
        format!("{raw}\n")
    }
}

fn parse_step_index_array(val: Option<&Value>) -> Vec<usize> {
    val.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_u64().and_then(|n| usize::try_from(n).ok()))
                .filter(|n| *n > 0)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn validate_optimize_fields(
    obj: &Map<String, Value>,
    secrets: &Secrets,
) -> Result<
    (
        String,
        String,
        Vec<OptimizationChange>,
        Vec<ApiShortcutSuggestion>,
    ),
    HookError,
> {
    let raw_yaml = obj
        .get("optimized_yaml")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{METHOD_OPTIMIZE}` response must carry non-empty string `optimized_yaml`"
            ))
        })?;
    let optimized_yaml = strip_yaml_fences(raw_yaml);
    let summary = required_non_empty_str(obj, "summary", METHOD_OPTIMIZE, secrets)?;

    let mut changes = Vec::new();
    if let Some(raw_changes) = obj.get("changes")
        && !raw_changes.is_null()
    {
        let arr = raw_changes.as_array().ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{METHOD_OPTIMIZE}` field `changes` must be an array"
            ))
        })?;
        for item in arr {
            let Some(entry) = item.as_object() else {
                return Err(HookError::invalid_output(format!(
                    "model `{METHOD_OPTIMIZE}` each item in `changes` must be an object"
                )));
            };
            let category = entry
                .get("category")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| secrets.redact(s))
                .unwrap_or_else(|| "other".to_string());
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    HookError::invalid_output(format!(
                        "model `{METHOD_OPTIMIZE}` each `changes` item must carry non-empty string `description`"
                    ))
                })?;
            changes.push(OptimizationChange {
                category,
                description: secrets.redact(description),
                steps_before: parse_step_index_array(entry.get("steps_before")),
                steps_after: parse_step_index_array(entry.get("steps_after")),
            });
        }
    }

    let mut suggestions = Vec::new();
    if let Some(raw_suggestions) = obj.get("api_shortcut_suggestions")
        && !raw_suggestions.is_null()
    {
        let arr = raw_suggestions.as_array().ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{METHOD_OPTIMIZE}` field `api_shortcut_suggestions` must be an array"
            ))
        })?;
        for item in arr {
            let Some(entry) = item.as_object() else {
                return Err(HookError::invalid_output(format!(
                    "model `{METHOD_OPTIMIZE}` each item in `api_shortcut_suggestions` must be an object"
                )));
            };
            let method = entry
                .get("method")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    HookError::invalid_output(format!(
                        "model `{METHOD_OPTIMIZE}` each `api_shortcut_suggestions` item must carry non-empty string `method`"
                    ))
                })?;
            let url = entry
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    HookError::invalid_output(format!(
                        "model `{METHOD_OPTIMIZE}` each `api_shortcut_suggestions` item must carry non-empty string `url`"
                    ))
                })?;
            let rationale = entry
                .get("rationale")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    HookError::invalid_output(format!(
                        "model `{METHOD_OPTIMIZE}` each `api_shortcut_suggestions` item must carry non-empty string `rationale`"
                    ))
                })?;
            let auth_dependencies = entry
                .get("auth_dependencies")
                .and_then(Value::as_array)
                .map(|deps| {
                    deps.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| secrets.redact(s))
                        .collect()
                })
                .unwrap_or_default();
            suggestions.push(ApiShortcutSuggestion {
                steps: parse_step_index_array(entry.get("steps")),
                method: secrets.redact(&method.to_ascii_uppercase()),
                url: secrets.redact(url),
                auth_dependencies,
                rationale: secrets.redact(rationale),
            });
        }
    }

    Ok((optimized_yaml, summary, changes, suggestions))
}

#[allow(
    dead_code,
    reason = "legacy single-action validation helper used by unit tests"
)]
pub(crate) fn validate_act_step_fields(
    obj: &Map<String, Value>,
    viewport: Option<(u32, u32)>,
    secrets: &Secrets,
) -> Result<(ActStepStatus, String, Option<String>, Option<ActStepAction>), HookError> {
    validate_act_step_fields_with_mode(obj, viewport, CoordMode::Pixels, None, secrets)
}

#[allow(
    dead_code,
    reason = "legacy single-action validation helper used by unit tests"
)]
pub(crate) fn validate_act_step_fields_with_mode(
    obj: &Map<String, Value>,
    viewport: Option<(u32, u32)>,
    coord_mode: CoordMode,
    som_marks: Option<&[MaskedSomMark]>,
    secrets: &Secrets,
) -> Result<(ActStepStatus, String, Option<String>, Option<ActStepAction>), HookError> {
    let validated = validate_act_step_with_mode(obj, viewport, coord_mode, som_marks, secrets)?;
    let first = validated.actions.into_iter().next();
    Ok((validated.status, validated.summary, validated.reason, first))
}

pub(crate) fn validate_act_step_with_mode(
    obj: &Map<String, Value>,
    viewport: Option<(u32, u32)>,
    coord_mode: CoordMode,
    som_marks: Option<&[MaskedSomMark]>,
    secrets: &Secrets,
) -> Result<ValidatedActStep, HookError> {
    let status_raw = required_non_empty_str(obj, "status", METHOD_ACT_STEP, secrets)?;
    let status = match status_raw.trim() {
        "continue" => ActStepStatus::Continue,
        "done" => ActStepStatus::Done,
        "failed" => ActStepStatus::Failed,
        other => {
            return Err(HookError::invalid_output(secrets.redact(&format!(
                "model `{METHOD_ACT_STEP}` status `{other}` must be `continue`, `done`, or `failed`"
            ))));
        }
    };
    let summary = required_non_empty_str(obj, "summary", METHOD_ACT_STEP, secrets)?;
    let reason = match obj.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(secrets.redact(trimmed))
            }
        }
        Some(_) => {
            return Err(HookError::invalid_output(format!(
                "model `{METHOD_ACT_STEP}` field `reason` must be a string"
            )));
        }
    };

    let raw_action = obj.get("action").filter(|v| !v.is_null());
    let raw_actions = obj.get("actions").filter(|v| !v.is_null());
    match status {
        ActStepStatus::Done | ActStepStatus::Failed => {
            if raw_action.is_some() {
                return Err(HookError::invalid_output(format!(
                    "model `{METHOD_ACT_STEP}` must omit `action` when `status` is `{}`",
                    status.as_str()
                )));
            }
            if let Some(actions_val) = raw_actions {
                let Some(arr) = actions_val.as_array() else {
                    return Err(HookError::invalid_output(format!(
                        "model `{METHOD_ACT_STEP}` field `actions` must be an array"
                    )));
                };
                if !arr.is_empty() {
                    return Err(HookError::invalid_output(format!(
                        "model `{METHOD_ACT_STEP}` must omit `actions` when `status` is `{}`",
                        status.as_str()
                    )));
                }
            }
            Ok(ValidatedActStep {
                status,
                summary,
                reason,
                actions: Vec::new(),
                visual_hints: Vec::new(),
            })
        }
        ActStepStatus::Continue => {
            if let Some(actions_val) = raw_actions {
                let Some(arr) = actions_val.as_array() else {
                    return Err(HookError::invalid_output(format!(
                        "model `{METHOD_ACT_STEP}` field `actions` must be an array"
                    )));
                };
                if raw_action.is_some() && !arr.is_empty() {
                    return Err(HookError::invalid_output(format!(
                        "model `{METHOD_ACT_STEP}` must provide either `action` or non-empty `actions`, not both"
                    )));
                }
                if !arr.is_empty() {
                    if arr.len() > MAX_ACT_CHUNK_ACTIONS {
                        return Err(HookError::invalid_output(format!(
                            "model `{METHOD_ACT_STEP}` `actions` chunk may contain at most {MAX_ACT_CHUNK_ACTIONS} actions per turn (got {})",
                            arr.len()
                        )));
                    }
                    let mut actions = Vec::with_capacity(arr.len());
                    let mut visual_hints = Vec::with_capacity(arr.len());
                    for (idx, item) in arr.iter().enumerate() {
                        let Some(action_obj) = item.as_object() else {
                            return Err(HookError::invalid_output(format!(
                                "model `{METHOD_ACT_STEP}` `actions[{idx}]` must be a JSON object"
                            )));
                        };
                        let (action, hint) = parse_act_step_action_with_hint(
                            action_obj, viewport, coord_mode, som_marks, secrets,
                        )?;
                        actions.push(action);
                        visual_hints.push(hint);
                    }
                    return Ok(ValidatedActStep {
                        status,
                        summary,
                        reason,
                        actions,
                        visual_hints,
                    });
                }
                if raw_action.is_none() {
                    return Err(HookError::invalid_output(format!(
                        "model `{METHOD_ACT_STEP}` `actions` must contain between 1 and {MAX_ACT_CHUNK_ACTIONS} actions when `status` is `continue`"
                    )));
                }
            }

            let action_obj = raw_action.and_then(Value::as_object).ok_or_else(|| {
                HookError::invalid_output(format!(
                    "model `{METHOD_ACT_STEP}` must carry an `action` object or non-empty `actions` array when `status` is `continue`"
                ))
            })?;
            let (action, hint) = parse_act_step_action_with_hint(
                action_obj, viewport, coord_mode, som_marks, secrets,
            )?;
            Ok(ValidatedActStep {
                status,
                summary,
                reason,
                actions: vec![action],
                visual_hints: vec![hint],
            })
        }
    }
}

fn parse_act_step_action_with_hint(
    action_obj: &Map<String, Value>,
    viewport: Option<(u32, u32)>,
    coord_mode: CoordMode,
    som_marks: Option<&[MaskedSomMark]>,
    secrets: &Secrets,
) -> Result<(ActStepAction, Option<ActVisualHint>), HookError> {
    let kind = required_non_empty_str(action_obj, "kind", METHOD_ACT_STEP, secrets)?;
    match kind.trim() {
        "step" => {
            let use_action = required_non_empty_str(action_obj, "use", METHOD_ACT_STEP, secrets)?;
            let with = match action_obj.get("with") {
                None | Some(Value::Null) => Value::Object(Map::new()),
                Some(val @ Value::Object(_)) => secrets.redact_json(val),
                Some(_) => {
                    return Err(HookError::invalid_output(format!(
                        "model `{METHOD_ACT_STEP}` `action.with` must be a JSON object"
                    )));
                }
            };
            Ok((ActStepAction::Step { use_action, with }, None))
        }
        "locate_click" | "locate_type" | "locate_hover" | "locate_scroll" => {
            let trimmed_kind = kind.trim();
            let zoom = parse_optional_zoom_flag(action_obj, trimmed_kind)?;
            let target_description = parse_redacted_target_hint(action_obj, &["target", "query"], secrets);
            let LocatedPoint {
                x,
                y,
                bbox,
                som_id,
            } = decode_visual_point_obj(
                action_obj,
                viewport,
                coord_mode,
                som_marks,
                trimmed_kind,
                secrets,
            )?;
            let hint = if bbox.is_some()
                || som_id.is_some()
                || zoom
                || target_description.is_some()
            {
                Some(ActVisualHint {
                    bbox,
                    som_id,
                    zoom,
                    target_description,
                    to_bbox: None,
                    to_target_description: None,
                })
            } else {
                None
            };
            match trimmed_kind {
                "locate_click" => {
                    let button = parse_visual_click_button(action_obj)?;
                    let modifiers = parse_visual_modifiers(action_obj)?;
                    Ok((
                        ActStepAction::LocateClick {
                            x,
                            y,
                            button,
                            modifiers,
                        },
                        hint,
                    ))
                }
                "locate_type" => {
                    let text = action_obj
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            HookError::invalid_output(format!(
                                "model `{METHOD_ACT_STEP}` `locate_type` action must carry string `text`"
                            ))
                        })?;
                    Ok((
                        ActStepAction::LocateType {
                            x,
                            y,
                            text: secrets.redact(text),
                        },
                        hint,
                    ))
                }
                "locate_hover" => Ok((ActStepAction::LocateHover { x, y }, hint)),
                _ => {
                    let delta_x = parse_optional_finite_f64(action_obj, "delta_x", "locate_scroll")?;
                    let delta_y = parse_optional_finite_f64(action_obj, "delta_y", "locate_scroll")?;
                    if delta_x == 0.0 && delta_y == 0.0 {
                        return Err(HookError::invalid_output(format!(
                            "model `{METHOD_ACT_STEP}` `locate_scroll` action requires a non-zero `delta_x` or `delta_y`"
                        )));
                    }
                    Ok((
                        ActStepAction::LocateScroll {
                            x,
                            y,
                            delta_x,
                            delta_y,
                        },
                        hint,
                    ))
                }
            }
        }
        "locate_drag" => {
            let zoom = parse_optional_zoom_flag(action_obj, "locate_drag")?;
            let from_target = parse_redacted_target_hint(
                action_obj,
                &["from_target", "target", "query"],
                secrets,
            );
            let to_target = parse_redacted_target_hint(action_obj, &["to_target"], secrets);
            let LocatedPoint {
                x: from_x,
                y: from_y,
                bbox: from_bbox,
                som_id: from_som_id,
            } = decode_drag_endpoint(
                action_obj,
                "from",
                "from_x",
                "from_y",
                viewport,
                coord_mode,
                som_marks,
                secrets,
            )?;
            let LocatedPoint {
                x: to_x,
                y: to_y,
                bbox: to_bbox,
                som_id: _to_som_id,
            } = decode_drag_endpoint(
                action_obj,
                "to",
                "to_x",
                "to_y",
                viewport,
                coord_mode,
                som_marks,
                secrets,
            )?;
            let button = parse_visual_drag_button(action_obj)?;
            let steps = match action_obj.get("steps") {
                None | Some(Value::Null) => None,
                Some(val) => {
                    let raw = val.as_u64().ok_or_else(|| {
                        HookError::invalid_output(format!(
                            "model `{METHOD_ACT_STEP}` `locate_drag` field `steps` must be an integer in 1..=200"
                        ))
                    })?;
                    if !(1..=200).contains(&raw) {
                        return Err(HookError::invalid_output(format!(
                            "model `{METHOD_ACT_STEP}` `locate_drag` field `steps` ({raw}) must be in 1..=200"
                        )));
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    // Checked strictly within 1..=200.
                    Some(raw as u32)
                }
            };
            let duration_ms = match action_obj.get("duration_ms") {
                None | Some(Value::Null) => None,
                Some(val) => {
                    let raw = val.as_u64().ok_or_else(|| {
                        HookError::invalid_output(format!(
                            "model `{METHOD_ACT_STEP}` `locate_drag` field `duration_ms` must be an integer in 0..=30000"
                        ))
                    })?;
                    if raw > 30_000 {
                        return Err(HookError::invalid_output(format!(
                            "model `{METHOD_ACT_STEP}` `locate_drag` field `duration_ms` ({raw}) must be <= 30000"
                        )));
                    }
                    Some(raw)
                }
            };
            let hint = if from_bbox.is_some()
                || from_som_id.is_some()
                || to_bbox.is_some()
                || zoom
                || from_target.is_some()
                || to_target.is_some()
            {
                Some(ActVisualHint {
                    bbox: from_bbox,
                    som_id: from_som_id,
                    zoom,
                    target_description: from_target,
                    to_bbox,
                    to_target_description: to_target,
                })
            } else {
                None
            };
            Ok((
                ActStepAction::LocateDrag {
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    button,
                    steps,
                    duration_ms,
                },
                hint,
            ))
        }
        other => Err(HookError::invalid_output(secrets.redact(&format!(
            "model `{METHOD_ACT_STEP}` action kind `{other}` must be `step`, `locate_click`, `locate_type`, `locate_drag`, `locate_hover`, or `locate_scroll` (to run a tool action, return `{{\"kind\":\"step\",\"use\":\"<action from available_actions>\",\"with\":{{...}}}}`, e.g. `{{\"kind\":\"step\",\"use\":\"browser.click\",\"with\":{{\"ref\":\"e1\"}}}}`)"
        )))),
    }
}

fn parse_optional_zoom_flag(
    action_obj: &Map<String, Value>,
    kind: &str,
) -> Result<bool, HookError> {
    match action_obj.get("zoom") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(HookError::invalid_output(format!(
            "model `{METHOD_ACT_STEP}` `{kind}` field `zoom` must be a boolean"
        ))),
    }
}

fn parse_redacted_target_hint(
    action_obj: &Map<String, Value>,
    keys: &[&str],
    secrets: &Secrets,
) -> Option<String> {
    keys.iter()
        .find_map(|key| action_obj.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| secrets.redact(s))
}

fn parse_optional_finite_f64(
    action_obj: &Map<String, Value>,
    key: &str,
    kind: &str,
) -> Result<f64, HookError> {
    match action_obj.get(key) {
        None | Some(Value::Null) => Ok(0.0),
        Some(val) => val.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{METHOD_ACT_STEP}` `{kind}` field `{key}` must be a finite number"
            ))
        }),
    }
}

fn parse_visual_click_button(action_obj: &Map<String, Value>) -> Result<Option<String>, HookError> {
    match action_obj.get("button") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let norm = raw.trim().to_ascii_lowercase();
            match norm.as_str() {
                "left" | "right" | "middle" | "double" | "triple" => Ok(Some(norm)),
                _ => Err(HookError::invalid_output(format!(
                    "model `{METHOD_ACT_STEP}` `locate_click` field `button` (`{raw}`) must be `left`, `right`, `middle`, `double`, or `triple`"
                ))),
            }
        }
        Some(_) => Err(HookError::invalid_output(format!(
            "model `{METHOD_ACT_STEP}` `locate_click` field `button` must be a string"
        ))),
    }
}

fn parse_visual_drag_button(action_obj: &Map<String, Value>) -> Result<Option<String>, HookError> {
    match action_obj.get("button") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let norm = raw.trim().to_ascii_lowercase();
            match norm.as_str() {
                "left" | "right" | "middle" => Ok(Some(norm)),
                _ => Err(HookError::invalid_output(format!(
                    "model `{METHOD_ACT_STEP}` `locate_drag` field `button` (`{raw}`) must be `left`, `right`, or `middle`"
                ))),
            }
        }
        Some(_) => Err(HookError::invalid_output(format!(
            "model `{METHOD_ACT_STEP}` `locate_drag` field `button` must be a string"
        ))),
    }
}

fn parse_visual_modifiers(action_obj: &Map<String, Value>) -> Result<Vec<String>, HookError> {
    let Some(raw_val) = action_obj.get("modifiers").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = raw_val.as_array().ok_or_else(|| {
        HookError::invalid_output(format!(
            "model `{METHOD_ACT_STEP}` `locate_click` field `modifiers` must be an array of strings"
        ))
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let token = item.as_str().ok_or_else(|| {
            HookError::invalid_output(format!(
                "model `{METHOD_ACT_STEP}` `locate_click` `modifiers` entries must be strings"
            ))
        })?;
        let canonical = match token.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "ctrl",
            "shift" => "shift",
            "alt" | "option" | "opt" => "alt",
            "meta" | "win" | "windows" | "cmd" | "command" | "super" => "meta",
            _ => {
                return Err(HookError::invalid_output(format!(
                    "model `{METHOD_ACT_STEP}` `locate_click` unknown modifier `{token}`; expected `ctrl`, `shift`, `alt`, or `meta`"
                )));
            }
        };
        if !out.iter().any(|existing| existing == canonical) {
            out.push(canonical.to_string());
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn decode_visual_point_obj(
    obj: &Map<String, Value>,
    viewport: Option<(u32, u32)>,
    mode: CoordMode,
    som_marks: Option<&[MaskedSomMark]>,
    kind: &str,
    secrets: &Secrets,
) -> Result<LocatedPoint, HookError> {
    match decode_location(obj, viewport, mode, som_marks, METHOD_ACT_STEP, secrets)? {
        DecodedLocate::Found(pt) => Ok(pt),
        DecodedLocate::NotFound { reason } => {
            let detail = reason.unwrap_or_else(|| "target absent".to_string());
            Err(HookError::invalid_output(format!(
                "model `{METHOD_ACT_STEP}` `{kind}` action cannot set `found: false` ({detail}); return `status: \"failed\"` or choose another step"
            )))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_drag_endpoint(
    action_obj: &Map<String, Value>,
    nested_key: &str,
    x_key: &str,
    y_key: &str,
    viewport: Option<(u32, u32)>,
    coord_mode: CoordMode,
    som_marks: Option<&[MaskedSomMark]>,
    secrets: &Secrets,
) -> Result<LocatedPoint, HookError> {
    if let Some(val) = action_obj.get(nested_key).filter(|v| !v.is_null()) {
        match val {
            Value::Object(obj) => {
                return decode_visual_point_obj(
                    obj,
                    viewport,
                    coord_mode,
                    som_marks,
                    "locate_drag",
                    secrets,
                );
            }
            Value::Array(arr) => {
                if arr.len() != 2 {
                    return Err(HookError::invalid_output(format!(
                        "model `{METHOD_ACT_STEP}` `locate_drag` field `{nested_key}` array must have 2 numbers `[x, y]`"
                    )));
                }
                let mut synthetic = Map::new();
                synthetic.insert("x".to_string(), arr[0].clone());
                synthetic.insert("y".to_string(), arr[1].clone());
                return decode_visual_point_obj(
                    &synthetic,
                    viewport,
                    coord_mode,
                    som_marks,
                    "locate_drag",
                    secrets,
                );
            }
            _ => {
                return Err(HookError::invalid_output(format!(
                    "model `{METHOD_ACT_STEP}` `locate_drag` field `{nested_key}` must be an object `{{\"x\":...,\"y\":...}}` or `[x, y]` array"
                )));
            }
        }
    }
    if action_obj.contains_key(x_key) || action_obj.contains_key(y_key) {
        let mut synthetic = Map::new();
        if let Some(vx) = action_obj.get(x_key) {
            synthetic.insert("x".to_string(), vx.clone());
        }
        if let Some(vy) = action_obj.get(y_key) {
            synthetic.insert("y".to_string(), vy.clone());
        }
        return decode_visual_point_obj(
            &synthetic,
            viewport,
            coord_mode,
            som_marks,
            "locate_drag",
            secrets,
        );
    }
    Err(HookError::invalid_output(format!(
        "model `{METHOD_ACT_STEP}` `locate_drag` requires `{nested_key}` (`[x, y]` or `{{\"x\":...,\"y\":...}}`) or `{x_key}`/`{y_key}`"
    )))
}

pub(crate) fn extract_confidence(
    obj: &Map<String, Value>,
    method: &str,
) -> Result<Option<f64>, HookError> {
    match obj.get("confidence") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let num = val.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
                HookError::invalid_output(format!(
                    "model `{method}` field `confidence` must be a number in 0.0..=1.0"
                ))
            })?;
            if !(0.0..=1.0).contains(&num) {
                return Err(HookError::invalid_output(format!(
                    "model `{method}` field `confidence` ({num}) must be in 0.0..=1.0"
                )));
            }
            Ok(Some(num))
        }
    }
}

fn expect_result_object<'a>(
    result: &'a Value,
    method: &str,
    secrets: &Secrets,
) -> Result<&'a Map<String, Value>, HookError> {
    result.as_object().ok_or_else(|| {
        HookError::Environment(secrets.redact(&format!(
            "model hook `{method}` returned a non-object `result`"
        )))
    })
}

fn required_non_empty_str(
    obj: &Map<String, Value>,
    field: &str,
    method: &str,
    secrets: &Secrets,
) -> Result<String, HookError> {
    match obj.get(field).and_then(Value::as_str) {
        Some(val) if !val.trim().is_empty() => Ok(secrets.redact(val)),
        _ => Err(HookError::invalid_output(format!(
            "model hook `{method}` response must carry non-empty string `{field}`"
        ))),
    }
}

fn required_finite_f64(
    obj: &Map<String, Value>,
    field: &str,
    method: &str,
) -> Result<f64, HookError> {
    obj.get(field)
        .and_then(Value::as_f64)
        .filter(|num| num.is_finite())
        .ok_or_else(|| {
            HookError::invalid_output(format!(
                "model hook `{method}` response must carry finite number `{field}`"
            ))
        })
}

fn parse_audit(
    obj: &Map<String, Value>,
    method: &str,
    fallback_latency_ms: u64,
    secrets: &Secrets,
) -> Result<ModelAudit, HookError> {
    let model = required_non_empty_str(obj, "model", method, secrets)?;
    let confidence = extract_confidence(obj, method)?;

    let latency_ms = match obj.get("latency_ms") {
        None | Some(Value::Null) => fallback_latency_ms,
        Some(val) => val
            .as_u64()
            .or_else(|| {
                val.as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .map(|n| n.round() as u64)
            })
            .ok_or_else(|| {
                HookError::Environment(format!(
                    "model hook `{method}` field `latency_ms` must be a non-negative number"
                ))
            })?,
    };

    let usage = match obj.get("usage") {
        None | Some(Value::Null) => None,
        Some(val @ Value::Object(_)) => Some(secrets.redact_json(val)),
        Some(_) => {
            return Err(HookError::Environment(format!(
                "model hook `{method}` field `usage` must be a JSON object"
            )));
        }
    };

    let trace_id = match obj.get("trace_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(secrets.redact(s)),
        Some(Value::String(_)) => None,
        Some(_) => {
            return Err(HookError::Environment(format!(
                "model hook `{method}` field `trace_id` must be a string"
            )));
        }
    };

    Ok(ModelAudit {
        model,
        confidence,
        latency_ms,
        usage,
        trace_id,
    })
}

/// Ensures a spawned hook process is terminated and reaped on every exit path.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match &mut self.child {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn disarm(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Reads a child pipe on a helper thread up to `MAX_HOOK_OUTPUT_BYTES`.
struct BoundedPipeReader {
    buffer: Arc<Mutex<Vec<u8>>>,
    overflowed: Arc<Mutex<bool>>,
    done: Receiver<()>,
    handle: Option<JoinHandle<()>>,
}

impl BoundedPipeReader {
    fn spawn<R: Read + Send + 'static>(mut pipe: R) -> Self {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let overflowed = Arc::new(Mutex::new(false));
        let shared_buf = Arc::clone(&buffer);
        let shared_ovf = Arc::clone(&overflowed);
        let (sender, done) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut chunk = [0_u8; READ_CHUNK];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        if let Ok(mut buf) = shared_buf.lock() {
                            let remaining = MAX_HOOK_OUTPUT_BYTES.saturating_sub(buf.len());
                            if read <= remaining {
                                buf.extend_from_slice(&chunk[..read]);
                            } else {
                                if remaining > 0 {
                                    buf.extend_from_slice(&chunk[..remaining]);
                                }
                                if let Ok(mut ovf) = shared_ovf.lock() {
                                    *ovf = true;
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = sender.send(());
        });
        Self {
            buffer,
            overflowed,
            done,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> (Vec<u8>, bool) {
        let closed = self.done.recv_timeout(DRAIN_TIMEOUT).is_ok();
        if closed && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let bytes = self.buffer.lock().map(|b| b.clone()).unwrap_or_default();
        let overflowed = self.overflowed.lock().map(|f| *f).unwrap_or(false);
        (bytes, overflowed)
    }
}

fn invoke_jsonrpc(
    hook: &ModelHookSpec,
    timeout_ms: u64,
    method: &str,
    params: Value,
    secrets: &Secrets,
) -> Result<(Value, u64), HookError> {
    if hook.command.trim().is_empty() {
        return Err(HookError::Usage(
            "model hook executable path must not be empty".to_string(),
        ));
    }
    if timeout_ms == 0 {
        return Err(HookError::Usage(
            "`--timeout-ms` must be at least 1".to_string(),
        ));
    }

    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let mut request_line = serde_json::to_vec(&request).map_err(|err| {
        HookError::Environment(format!(
            "could not serialize JSON-RPC `{method}` request: {err}"
        ))
    })?;
    request_line.push(b'\n');

    let display_cmd = secrets.redact(&hook.command);
    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);

    let mut child = Command::new(&hook.command)
        .args(&hook.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            let hint = match err.kind() {
                ErrorKind::NotFound => {
                    "check that the hook executable exists and is on `PATH`, or pass an absolute path"
                }
                ErrorKind::PermissionDenied => "check that the hook file is executable",
                _ => "check `--model-hook` / `--hook`",
            };
            HookError::Environment(secrets.redact(&format!(
                "could not start model hook `{display_cmd}`: {err}; {hint}"
            )))
        })?;

    let stdout_reader = child.stdout.take().map(BoundedPipeReader::spawn);
    let stderr_reader = child.stderr.take().map(BoundedPipeReader::spawn);

    if let Some(mut stdin) = child.stdin.take() {
        thread::spawn(move || {
            let _ = stdin.write_all(&request_line);
            let _ = stdin.flush();
        });
    }

    let mut guard = ChildGuard::new(child);
    let status = loop {
        match guard.try_wait() {
            Ok(Some(status)) => {
                guard.disarm();
                break status;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.kill_and_reap();
                    let _ = stdout_reader.map(BoundedPipeReader::finish);
                    let _ = stderr_reader.map(BoundedPipeReader::finish);
                    return Err(HookError::Timeout(format!(
                        "model hook `{display_cmd}` (`{method}`) did not finish within {timeout_ms} ms and was terminated"
                    )));
                }
                thread::sleep(POLL_SLEEP);
            }
            Err(err) => {
                guard.kill_and_reap();
                let _ = stdout_reader.map(BoundedPipeReader::finish);
                let _ = stderr_reader.map(BoundedPipeReader::finish);
                return Err(HookError::Environment(secrets.redact(&format!(
                    "could not wait for model hook `{display_cmd}`: {err}"
                ))));
            }
        }
    };

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (stdout_bytes, stdout_overflowed) = stdout_reader
        .map(BoundedPipeReader::finish)
        .unwrap_or_default();
    let (stderr_bytes, _) = stderr_reader
        .map(BoundedPipeReader::finish)
        .unwrap_or_default();

    let stderr_text = secrets.redact(String::from_utf8_lossy(&stderr_bytes).trim());

    if !status.success() {
        let code_desc = status.code().map_or_else(
            || "terminated by signal".to_string(),
            |c| format!("exit code {c}"),
        );
        let detail = if stderr_text.is_empty() {
            String::new()
        } else {
            format!(": {stderr_text}")
        };
        return Err(HookError::Environment(format!(
            "model hook `{display_cmd}` (`{method}`) failed with {code_desc}{detail}"
        )));
    }

    if stdout_overflowed {
        return Err(HookError::Environment(format!(
            "model hook `{display_cmd}` (`{method}`) exceeded the {MAX_HOOK_OUTPUT_BYTES}-byte stdout limit"
        )));
    }

    let stdout_text = String::from_utf8(stdout_bytes).map_err(|_| {
        HookError::Environment(format!(
            "model hook `{display_cmd}` (`{method}`) wrote non-UTF-8 bytes to stdout"
        ))
    })?;

    let response = parse_jsonrpc_stdout(&stdout_text).map_err(|reason| {
        let extra = if stderr_text.is_empty() {
            String::new()
        } else {
            format!(" (stderr: {stderr_text})")
        };
        HookError::Environment(secrets.redact(&format!(
            "model hook `{display_cmd}` (`{method}`) returned invalid JSON-RPC 2.0 output: {reason}{extra}"
        )))
    })?;

    let Some(envelope) = response.as_object() else {
        return Err(HookError::Environment(format!(
            "model hook `{display_cmd}` (`{method}`) response must be a JSON object"
        )));
    };

    if envelope.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(HookError::Environment(format!(
            "model hook `{display_cmd}` (`{method}`) response is missing `\"jsonrpc\": \"2.0\"`"
        )));
    }

    if envelope.get("id") != Some(&json!(1)) {
        return Err(HookError::Environment(format!(
            "model hook `{display_cmd}` (`{method}`) response `id` did not match request id `1`"
        )));
    }

    if let Some(err_val) = envelope.get("error")
        && !err_val.is_null()
    {
        let code = err_val
            .get("code")
            .and_then(Value::as_i64)
            .map_or_else(|| "unknown".to_string(), |c| c.to_string());
        let msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unspecified JSON-RPC error");
        return Err(HookError::Environment(secrets.redact(&format!(
            "model hook `{display_cmd}` (`{method}`) returned JSON-RPC error {code}: {msg}"
        ))));
    }

    let Some(result) = envelope.get("result") else {
        return Err(HookError::Environment(format!(
            "model hook `{display_cmd}` (`{method}`) response is missing `result`"
        )));
    };

    Ok((result.clone(), elapsed_ms))
}

fn parse_jsonrpc_stdout(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("stdout was empty".to_string());
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        return Ok(parsed);
    }
    // Support Content-Length framed output as well for compatibility with #82 / MCP adapters.
    if trimmed
        .as_bytes()
        .get(..15)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"content-length:"))
        && let Some((_, body)) = raw
            .split_once("\r\n\r\n")
            .or_else(|| raw.split_once("\n\n"))
    {
        return serde_json::from_str::<Value>(body.trim())
            .map_err(|err| format!("could not parse framed JSON body: {err}"));
    }
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if line.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Value>(line)
        {
            return Ok(parsed);
        }
    }
    serde_json::from_str::<Value>(trimmed).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_snapshot_candidates_flattens_nested_tree_without_children() {
        let snap = json!({
            "tree": [
                {
                    "ref": "e1",
                    "role": "form",
                    "name": "Login",
                    "children": [
                        { "ref": "e2", "role": "textbox", "name": "Username", "value": "alice" },
                        { "ref": "e3", "role": "button", "name": "Sign In" }
                    ]
                }
            ]
        });
        let candidates = extract_snapshot_candidates(&snap);
        assert_eq!(candidates.len(), 3);
        assert_eq!(
            candidates[0],
            json!({ "ref": "e1", "role": "form", "name": "Login" })
        );
        assert_eq!(
            candidates[1],
            json!({ "ref": "e2", "role": "textbox", "name": "Username", "value": "alice" })
        );
        assert_eq!(
            candidates[2],
            json!({ "ref": "e3", "role": "button", "name": "Sign In" })
        );
    }

    #[test]
    fn parse_audit_validates_confidence_and_redacts_secrets() {
        let mut secrets = Secrets::new();
        secrets.record("secret-trace-777");
        let raw = json!({
            "model": "jev-small",
            "confidence": 0.85,
            "latency_ms": 19,
            "usage": { "prompt_tokens": 50, "tag": "secret-trace-777" },
            "trace_id": "tr-secret-trace-777"
        });
        let audit = parse_audit(
            raw.as_object().expect("object"),
            METHOD_SELECT_REF,
            100,
            &secrets,
        )
        .expect("valid audit");
        assert_eq!(audit.model, "jev-small");
        assert_eq!(audit.confidence, Some(0.85));
        assert_eq!(audit.latency_ms, 19);
        assert_eq!(
            audit.usage,
            Some(json!({ "prompt_tokens": 50, "tag": "***" }))
        );
        assert_eq!(audit.trace_id.as_deref(), Some("tr-***"));

        let bad_conf = json!({ "model": "jev-small", "confidence": 1.5 });
        assert!(
            parse_audit(
                bad_conf.as_object().expect("obj"),
                METHOD_SELECT_REF,
                5,
                &secrets
            )
            .is_err()
        );
    }

    #[test]
    fn parse_jsonrpc_stdout_accepts_line_and_content_length_frames() {
        let line = r#"{"jsonrpc":"2.0","id":1,"result":{"ref":"e1","model":"m"}}"#;
        assert_eq!(
            parse_jsonrpc_stdout(line).expect("line")["result"]["ref"],
            "e1"
        );

        let framed = format!("Content-Length: {}\r\n\r\n{line}", line.len());
        assert_eq!(
            parse_jsonrpc_stdout(&framed).expect("framed")["result"]["ref"],
            "e1"
        );
    }

    #[test]
    fn validate_reasoning_effort_normalizes_keywords_and_rejects_unknown() {
        for raw in [
            "none", "Zero", "minimal", "LOW", "medium", "high", "xhigh", "max",
        ] {
            assert_eq!(
                validate_reasoning_effort(raw).expect("valid effort"),
                raw.to_ascii_lowercase()
            );
        }
        assert!(validate_reasoning_effort("").is_err());
        assert!(validate_reasoning_effort("ultra").is_err());
    }

    #[test]
    fn validate_extract_fields_requires_data_and_redacts_secrets() {
        let mut secrets = Secrets::new();
        secrets.record("tok-secret-999");
        let missing = json!({ "model": "m" });
        assert!(validate_extract_fields(missing.as_object().expect("obj"), &secrets).is_err());

        let valid = json!({ "data": { "token": "tok-secret-999", "count": 2 } });
        let data =
            validate_extract_fields(valid.as_object().expect("obj"), &secrets).expect("data");
        assert_eq!(data, json!({ "token": "***", "count": 2 }));
    }

    #[test]
    fn validate_act_step_fields_validates_statuses_actions_and_bounds() {
        let mut secrets = Secrets::new();
        secrets.record("pw-secret-123");

        let step_resp = json!({
            "status": "continue",
            "summary": "Click button with pw-secret-123",
            "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e1" } }
        });
        let (status, summary, reason, action) = validate_act_step_fields(
            step_resp.as_object().expect("obj"),
            Some((800, 600)),
            &secrets,
        )
        .expect("valid continue");
        assert_eq!(status, ActStepStatus::Continue);
        assert_eq!(summary, "Click button with ***");
        assert_eq!(reason, None);
        assert_eq!(
            action,
            Some(ActStepAction::Step {
                use_action: "browser.click".to_string(),
                with: json!({ "ref": "e1" }),
            })
        );

        let locate_type_resp = json!({
            "status": "continue",
            "summary": "Type query",
            "action": { "kind": "locate_type", "x": 120.0, "y": 40.0, "text": "hello pw-secret-123" }
        });
        let (_, _, _, action) = validate_act_step_fields(
            locate_type_resp.as_object().expect("obj"),
            Some((800, 600)),
            &secrets,
        )
        .expect("valid locate_type");
        assert_eq!(
            action,
            Some(ActStepAction::LocateType {
                x: 120.0,
                y: 40.0,
                text: "hello ***".to_string(),
            })
        );

        let out_of_bounds = json!({
            "status": "continue",
            "summary": "OOB",
            "action": { "kind": "locate_click", "x": 900.0, "y": 40.0 }
        });
        assert!(
            validate_act_step_fields(
                out_of_bounds.as_object().expect("obj"),
                Some((800, 600)),
                &secrets,
            )
            .is_err()
        );

        let shorthand_kind = json!({
            "status": "continue",
            "summary": "Bad kind shorthand",
            "action": { "kind": "click", "ref": "e1" }
        });
        let shorthand_err = validate_act_step_fields(
            shorthand_kind.as_object().expect("obj"),
            Some((800, 600)),
            &secrets,
        )
        .expect_err("shorthand action kind must fail");
        let shorthand_msg = format!("{shorthand_err:?}");
        assert!(
            shorthand_msg.contains(r#"\"kind\":\"step\",\"use\":\"browser.click\""#)
                || shorthand_msg.contains(r#"{"kind":"step","use":"browser.click""#),
            "invalid action kind error must provide concrete JSON example: {shorthand_msg}"
        );

        let done_resp = json!({
            "status": "done",
            "summary": "All complete",
            "reason": "Order confirmed"
        });
        let (status, _, reason, action) =
            validate_act_step_fields(done_resp.as_object().expect("obj"), None, &secrets)
                .expect("valid done");
        assert_eq!(status, ActStepStatus::Done);
        assert_eq!(reason.as_deref(), Some("Order confirmed"));
        assert_eq!(action, None);
    }

    #[test]
    fn coord_mode_parsing_auto_inference_and_decoding_cover_all_families() {
        assert_eq!(CoordMode::parse("auto"), Ok(CoordMode::Auto));
        assert_eq!(CoordMode::parse("pixels"), Ok(CoordMode::Pixels));
        assert_eq!(CoordMode::parse("norm1000"), Ok(CoordMode::Norm1000));
        assert_eq!(CoordMode::parse("0..1000"), Ok(CoordMode::Norm1000));
        assert_eq!(CoordMode::parse("norm1"), Ok(CoordMode::Norm1));
        assert_eq!(CoordMode::parse("0..1"), Ok(CoordMode::Norm1));
        assert_eq!(CoordMode::parse("bbox-pixels"), Ok(CoordMode::BboxPixels));
        assert_eq!(CoordMode::parse("bbox-1000"), Ok(CoordMode::Bbox1000));
        assert!(CoordMode::parse("polar").is_err());

        assert_eq!(
            CoordMode::Auto.resolve_for_model("auto/deepseek-v4.1-flash"),
            CoordMode::Bbox1000
        );
        assert_eq!(
            CoordMode::Auto.resolve_for_model("qwen3-vl-plus"),
            CoordMode::Bbox1000
        );
        assert_eq!(
            CoordMode::Auto.resolve_for_model("gemini-2.5-pro"),
            CoordMode::Bbox1000
        );
        assert_eq!(
            CoordMode::Auto.resolve_for_model("openai::gpt-4o"),
            CoordMode::Pixels
        );
        assert_eq!(
            CoordMode::Pixels.resolve_for_model("auto/deepseek-v4.1-flash"),
            CoordMode::Pixels
        );

        let secrets = Secrets::new();
        let b1000 = json!({ "bbox": [100, 200, 300, 400] });
        let DecodedLocate::Found(decoded) = decode_locate_response(
            b1000.as_object().expect("obj"),
            1000,
            500,
            CoordMode::Bbox1000,
            None,
            METHOD_LOCATE,
            &secrets,
        )
        .expect("bbox-1000 decode") else {
            panic!("expected Found");
        };
        assert!((decoded.x - 200.0).abs() < 1e-6);
        assert!((decoded.y - 150.0).abs() < 1e-6);
        assert_eq!(decoded.bbox, Some([100.0, 100.0, 300.0, 200.0]));
        assert_eq!(decoded.som_id, None);

        let norm1 = json!({ "x": 0.5, "y": 0.25 });
        let DecodedLocate::Found(decoded) = decode_locate_response(
            norm1.as_object().expect("obj"),
            1280,
            800,
            CoordMode::Norm1,
            None,
            METHOD_LOCATE,
            &secrets,
        )
        .expect("norm1 decode") else {
            panic!("expected Found");
        };
        assert!((decoded.x - 640.0).abs() < 1e-6);
        assert!((decoded.y - 200.0).abs() < 1e-6);

        let marks = vec![MaskedSomMark {
            id: 3,
            ref_id: Some("e7".to_string()),
            role: "button".to_string(),
            label: "Retry".to_string(),
            x: 100.0,
            y: 50.0,
            width: 12.0,
            height: 12.0,
        }];
        let som_resp = json!({ "som_id": 3 });
        let DecodedLocate::Found(decoded) = decode_locate_response(
            som_resp.as_object().expect("obj"),
            1280,
            800,
            CoordMode::Bbox1000,
            Some(&marks),
            METHOD_LOCATE,
            &secrets,
        )
        .expect("som decode") else {
            panic!("expected Found");
        };
        assert!((decoded.x - 106.0).abs() < 1e-6);
        assert!((decoded.y - 56.0).abs() < 1e-6);
        assert_eq!(decoded.bbox, Some([100.0, 50.0, 112.0, 62.0]));
        assert_eq!(decoded.som_id, Some(3));

        for (bad, mode, som) in [
            (
                json!({ "bbox": [400, 100, 200, 200] }),
                CoordMode::Bbox1000,
                None,
            ),
            (
                json!({ "bbox": [0, 0, 1001, 500] }),
                CoordMode::Bbox1000,
                None,
            ),
            (json!({ "x": 1.2, "y": 0.5 }), CoordMode::Norm1, None),
            (
                json!({ "som_id": 99 }),
                CoordMode::Pixels,
                Some(marks.as_slice()),
            ),
            (json!({ "som_id": 3 }), CoordMode::Pixels, None),
        ] {
            assert!(
                decode_locate_response(
                    bad.as_object().expect("obj"),
                    1280,
                    800,
                    mode,
                    som,
                    METHOD_LOCATE,
                    &secrets,
                )
                .is_err(),
                "must reject {bad} under {mode:?}"
            );
        }

        let merged = merge_usage(
            Some(json!({ "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 })),
            Some(&json!({ "prompt_tokens": 150, "completion_tokens": 30, "total_tokens": 180 })),
        );
        assert_eq!(
            merged,
            Some(json!({ "prompt_tokens": 250, "completion_tokens": 50, "total_tokens": 300 }))
        );

        // Without an active screenshot viewport, `act_step` must reject `bbox`, `som_id`, and
        // normalized coordinate modes rather than treating them as raw CSS pixels.
        for (bad_act, mode) in [
            (
                json!({
                    "status": "continue",
                    "summary": "click via bbox without screenshot",
                    "action": { "kind": "locate_click", "bbox": [100, 100, 200, 200] }
                }),
                CoordMode::Pixels,
            ),
            (
                json!({
                    "status": "continue",
                    "summary": "click via som_id without screenshot",
                    "action": { "kind": "locate_click", "som_id": 1 }
                }),
                CoordMode::Pixels,
            ),
            (
                json!({
                    "status": "continue",
                    "summary": "click via norm1000 without screenshot",
                    "action": { "kind": "locate_click", "x": 500, "y": 500 }
                }),
                CoordMode::Bbox1000,
            ),
        ] {
            assert!(
                matches!(
                    validate_act_step_fields_with_mode(
                        bad_act.as_object().expect("obj"),
                        None,
                        mode,
                        None,
                        &secrets,
                    ),
                    Err(HookError::InvalidOutput { .. })
                ),
                "must reject {bad_act} as recoverable InvalidOutput without viewport under {mode:?}"
            );
        }
        let ok_raw = json!({
            "status": "continue",
            "summary": "click raw pixels without screenshot",
            "action": { "kind": "locate_click", "x": 120, "y": 45 }
        });
        let (_, _, _, action) = validate_act_step_fields_with_mode(
            ok_raw.as_object().expect("obj"),
            None,
            CoordMode::Pixels,
            None,
            &secrets,
        )
        .expect("raw pixels without viewport");
        assert_eq!(
            action,
            Some(ActStepAction::LocateClick {
                x: 120.0,
                y: 45.0,
                button: None,
                modifiers: Vec::new(),
            })
        );
    }

    #[test]
    fn pixel_click_rejects_refusal_with_valid_coordinates() {
        check_pixel_action_found(json!({ "kind": "locate_click", "x": 80, "y": 60 }));
    }

    #[test]
    fn pixel_type_rejects_refusal_with_valid_coordinates() {
        check_pixel_action_found(json!({ "kind": "locate_type", "x": 80, "y": 60, "text": "x" }));
    }

    fn check_pixel_action_found(action: Value) {
        let secrets = Secrets::new();
        for viewport in [Some((100, 100)), None] {
            let mut step = json!({ "status": "continue", "summary": "act", "action": action });
            let decode = |step: &Value| {
                validate_act_step_fields(step.as_object().unwrap(), viewport, &secrets)
            };
            let (_, _, _, legacy) = decode(&step).expect("omitted found");
            assert!(legacy.is_some());
            step["action"]["found"] = json!(true);
            assert_eq!(decode(&step).expect("found true").3, legacy);

            for found in [
                json!(false),
                json!("false"),
                json!(0),
                Value::Null,
                json!([]),
                json!({}),
            ] {
                step["action"]["found"] = found;
                assert!(
                    matches!(decode(&step), Err(HookError::InvalidOutput { .. })),
                    "must reject {step} with viewport {viewport:?}"
                );
            }
        }
    }

    #[test]
    fn decode_locate_response_supports_explicit_refusal_and_redacts_reason() {
        let mut secrets = Secrets::new();
        secrets.record("secret-item-99");

        let refused = json!({
            "found": false,
            "bbox": null,
            "reason": "Missing button for secret-item-99",
            "confidence": 0.91
        });
        let decoded = decode_locate_response(
            refused.as_object().expect("obj"),
            1280,
            800,
            CoordMode::Bbox1000,
            None,
            METHOD_LOCATE,
            &secrets,
        )
        .expect("refusal decode");
        assert_eq!(
            decoded,
            DecodedLocate::NotFound {
                reason: Some("Missing button for ***".to_string())
            }
        );

        let bare_refused = json!({ "found": false });
        assert_eq!(
            decode_locate_response(
                bare_refused.as_object().expect("obj"),
                1280,
                800,
                CoordMode::Pixels,
                None,
                METHOD_LOCATE,
                &secrets,
            )
            .expect("bare refusal"),
            DecodedLocate::NotFound { reason: None }
        );

        let found_true = json!({ "found": true, "bbox": [100, 200, 300, 400], "reason": null });
        assert!(matches!(
            decode_locate_response(
                found_true.as_object().expect("obj"),
                1000,
                500,
                CoordMode::Bbox1000,
                None,
                METHOD_LOCATE,
                &secrets,
            ),
            Ok(DecodedLocate::Found(_))
        ));

        let bad_found = json!({ "found": "no", "bbox": null });
        assert!(matches!(
            decode_locate_response(
                bad_found.as_object().expect("obj"),
                1000,
                500,
                CoordMode::Bbox1000,
                None,
                METHOD_LOCATE,
                &secrets,
            ),
            Err(HookError::InvalidOutput { .. })
        ));

        let act_refusal_click = json!({
            "status": "continue",
            "summary": "Click missing target",
            "action": { "kind": "locate_click", "found": false, "reason": "not visible" }
        });
        assert!(matches!(
            validate_act_step_fields_with_mode(
                act_refusal_click.as_object().expect("obj"),
                Some((1000, 800)),
                CoordMode::Bbox1000,
                None,
                &secrets,
            ),
            Err(HookError::InvalidOutput { .. })
        ));
    }

    #[test]
    fn validate_act_step_with_mode_handles_action_chunks_limits_and_visual_hints() {
        let mut secrets = Secrets::new();
        secrets.record("super-secret-val");

        // 1. Bounded chunk of 3 actions succeeds and preserves order + visual hints.
        let chunk_ok = json!({
            "status": "continue",
            "summary": "Focus, type, and press Enter",
            "actions": [
                { "kind": "locate_click", "bbox": [100, 200, 120, 220], "zoom": true, "target": "search box super-secret-val" },
                { "kind": "step", "use": "desktop.type", "with": { "text": "hello super-secret-val" } },
                { "kind": "step", "use": "desktop.press", "with": { "key": "Enter" } }
            ]
        });
        let validated = validate_act_step_with_mode(
            chunk_ok.as_object().expect("obj"),
            Some((1000, 500)),
            CoordMode::Bbox1000,
            None,
            &secrets,
        )
        .expect("valid 3-action chunk");
        assert_eq!(validated.status, ActStepStatus::Continue);
        assert_eq!(validated.actions.len(), 3);
        assert_eq!(validated.visual_hints.len(), 3);
        let hint0 = validated.visual_hints[0]
            .as_ref()
            .expect("visual hint on locate_click");
        assert!(hint0.zoom);
        assert_eq!(hint0.bbox, Some([100.0, 100.0, 120.0, 110.0]));
        assert_eq!(hint0.target_description.as_deref(), Some("search box ***"));
        assert_eq!(
            validated.actions[0],
            ActStepAction::LocateClick {
                x: 110.0,
                y: 105.0,
                button: None,
                modifiers: Vec::new(),
            }
        );
        assert_eq!(
            validated.actions[1],
            ActStepAction::Step {
                use_action: "desktop.type".to_string(),
                with: json!({ "text": "hello ***" }),
            }
        );

        // 2. Chunk with 6 actions (> MAX_ACT_CHUNK_ACTIONS) is cleanly rejected.
        let six_actions: Vec<Value> = (0..6)
            .map(|i| json!({ "kind": "step", "use": "desktop.press", "with": { "key": format!("F{}", i + 1) } }))
            .collect();
        let too_many = json!({
            "status": "continue",
            "summary": "Too many actions",
            "actions": six_actions,
        });
        assert!(matches!(
            validate_act_step_with_mode(
                too_many.as_object().expect("obj"),
                None,
                CoordMode::Pixels,
                None,
                &secrets,
            ),
            Err(HookError::InvalidOutput { .. })
        ));

        // 3. Providing both `action` and non-empty `actions` is cleanly rejected.
        let both = json!({
            "status": "continue",
            "summary": "Ambiguous",
            "action": { "kind": "step", "use": "desktop.press", "with": { "key": "Enter" } },
            "actions": [{ "kind": "step", "use": "desktop.press", "with": { "key": "Escape" } }]
        });
        assert!(matches!(
            validate_act_step_with_mode(
                both.as_object().expect("obj"),
                None,
                CoordMode::Pixels,
                None,
                &secrets,
            ),
            Err(HookError::InvalidOutput { .. })
        ));

        // 4. Empty `actions` without `action` on `continue` is rejected; `actions: []` on `done` is allowed; non-empty `actions` on `done` is rejected.
        let empty_continue = json!({ "status": "continue", "summary": "Empty", "actions": [] });
        assert!(matches!(
            validate_act_step_with_mode(
                empty_continue.as_object().expect("obj"),
                None,
                CoordMode::Pixels,
                None,
                &secrets,
            ),
            Err(HookError::InvalidOutput { .. })
        ));
        let done_empty_actions = json!({ "status": "done", "summary": "Finished", "actions": [] });
        assert!(
            validate_act_step_with_mode(
                done_empty_actions.as_object().expect("obj"),
                None,
                CoordMode::Pixels,
                None,
                &secrets,
            )
            .is_ok()
        );
        let done_nonempty_actions = json!({
            "status": "done",
            "summary": "Finished",
            "actions": [{ "kind": "step", "use": "cli.run", "with": {} }]
        });
        assert!(matches!(
            validate_act_step_with_mode(
                done_nonempty_actions.as_object().expect("obj"),
                None,
                CoordMode::Pixels,
                None,
                &secrets,
            ),
            Err(HookError::InvalidOutput { .. })
        ));
    }

    #[test]
    fn build_act_step_payload_with_extras_redacts_and_omits_default_fields() {
        let mut secrets = Secrets::new();
        secrets.record("secret-token-77");
        let actions = vec!["shell.exec".to_string(), "desktop.click".to_string()];
        let history = vec![json!({ "iteration": 1, "status": "passed" })];
        let params = ActStepParams {
            session_id: "s-1",
            session_kind: "hybrid",
            goal: "Complete task",
            step_index: 25,
            max_steps: 500,
            available_actions: &actions,
            history: &history,
            snapshot: None,
            evidence: None,
            masked_capture: None,
            coord_mode: CoordMode::Pixels,
            som_marks: None,
        };

        let legacy =
            build_act_step_payload_with_extras(&params, &ActStepExtras::default(), &secrets);
        assert!(legacy.get("hybrid").is_none());
        assert!(legacy.get("constraints").is_none());
        assert!(legacy.get("compacted_summary").is_none());
        assert!(legacy.get("compacted_steps_count").is_none());
        assert!(legacy.get("verify_before_done").is_none());
        assert!(legacy.get("capture_policy").is_none());
        assert!(legacy.get("roi_zoom").is_none());

        let constraints = vec!["Write output using secret-token-77".to_string()];
        let extras = ActStepExtras {
            hybrid: true,
            constraints: &constraints,
            compacted_summary: Some("Compacted 13 turns with secret-token-77"),
            compacted_steps_count: 13,
            verify_before_done: true,
            mask_inputs: false,
            allow_unmasked: true,
            roi_zoom: true,
        };
        let rich = build_act_step_payload_with_extras(&params, &extras, &secrets);
        assert_eq!(rich["hybrid"], true);
        assert_eq!(rich["constraints"], json!(["Write output using ***"]));
        assert_eq!(rich["compacted_steps_count"], 13);
        assert_eq!(rich["compacted_summary"], "Compacted 13 turns with ***");
        assert_eq!(rich["verify_before_done"], true);
        assert_eq!(
            rich["capture_policy"],
            json!({ "mask_inputs": false, "allow_unmasked": true })
        );
        assert_eq!(rich["roi_zoom"], true);
    }

    #[test]
    fn validate_act_step_with_mode_supports_rich_visual_actions() {
        let mut secrets = Secrets::new();
        secrets.record("secret-layer");

        // 1. locate_click with button + canonicalized deduplicated modifiers.
        let click = json!({
            "status": "continue",
            "summary": "Right click layer with Ctrl+Shift",
            "action": {
                "kind": "locate_click",
                "x": 500,
                "y": 250,
                "button": "Right",
                "modifiers": ["control", "shift", "ctrl"]
            }
        });
        let validated = validate_act_step_with_mode(
            click.as_object().expect("obj"),
            Some((1000, 800)),
            CoordMode::Norm1000,
            None,
            &secrets,
        )
        .expect("valid rich locate_click");
        assert_eq!(
            validated.actions,
            vec![ActStepAction::LocateClick {
                x: 500.0,
                y: 200.0,
                button: Some("right".to_string()),
                modifiers: vec!["ctrl".to_string(), "shift".to_string()],
            }]
        );

        // 2. locate_drag with [x, y] arrays under Norm1000 + zoom + target hints.
        let drag = json!({
            "status": "continue",
            "summary": "Drag crop selection on canvas",
            "action": {
                "kind": "locate_drag",
                "from": [100, 200],
                "to": { "bbox": [400, 500, 600, 700] },
                "button": "left",
                "steps": 15,
                "duration_ms": 300,
                "zoom": true,
                "from_target": "top-left corner of secret-layer",
                "to_target": "bottom-right corner of secret-layer"
            }
        });
        let drag_val = validate_act_step_with_mode(
            drag.as_object().expect("obj"),
            Some((1000, 500)),
            CoordMode::Norm1000,
            None,
            &secrets,
        )
        .expect("valid locate_drag");
        assert_eq!(
            drag_val.actions,
            vec![ActStepAction::LocateDrag {
                from_x: 100.0,
                from_y: 100.0,
                to_x: 500.0,
                to_y: 300.0,
                button: Some("left".to_string()),
                steps: Some(15),
                duration_ms: Some(300),
            }]
        );
        let drag_hint = drag_val.visual_hints[0].as_ref().expect("drag hint");
        assert!(drag_hint.zoom);
        assert_eq!(
            drag_hint.target_description.as_deref(),
            Some("top-left corner of ***")
        );
        assert_eq!(
            drag_hint.to_target_description.as_deref(),
            Some("bottom-right corner of ***")
        );
        assert_eq!(drag_hint.to_bbox, Some([400.0, 250.0, 600.0, 350.0]));

        // 3. locate_drag with flat from_x/from_y/to_x/to_y.
        let drag_flat = json!({
            "status": "continue",
            "summary": "Drag slider",
            "action": {
                "kind": "locate_drag",
                "from_x": 50,
                "from_y": 60,
                "to_x": 150,
                "to_y": 60
            }
        });
        let drag_flat_val = validate_act_step_with_mode(
            drag_flat.as_object().expect("obj"),
            Some((1000, 500)),
            CoordMode::Pixels,
            None,
            &secrets,
        )
        .expect("valid flat locate_drag");
        assert_eq!(
            drag_flat_val.actions,
            vec![ActStepAction::LocateDrag {
                from_x: 50.0,
                from_y: 60.0,
                to_x: 150.0,
                to_y: 60.0,
                button: None,
                steps: None,
                duration_ms: None,
            }]
        );

        // 4. locate_hover and locate_scroll (and zero-delta rejection).
        let hover = json!({
            "status": "continue",
            "summary": "Hover menu",
            "action": { "kind": "locate_hover", "x": 250, "y": 500 }
        });
        let hover_val = validate_act_step_with_mode(
            hover.as_object().expect("obj"),
            Some((800, 600)),
            CoordMode::Norm1000,
            None,
            &secrets,
        )
        .expect("valid locate_hover");
        assert_eq!(
            hover_val.actions,
            vec![ActStepAction::LocateHover { x: 200.0, y: 300.0 }]
        );

        let scroll = json!({
            "status": "continue",
            "summary": "Scroll sidebar down",
            "action": { "kind": "locate_scroll", "x": 100, "y": 500, "delta_y": 360 }
        });
        let scroll_val = validate_act_step_with_mode(
            scroll.as_object().expect("obj"),
            Some((1000, 800)),
            CoordMode::Norm1000,
            None,
            &secrets,
        )
        .expect("valid locate_scroll");
        assert_eq!(
            scroll_val.actions,
            vec![ActStepAction::LocateScroll {
                x: 100.0,
                y: 400.0,
                delta_x: 0.0,
                delta_y: 360.0,
            }]
        );

        let zero_scroll = json!({
            "status": "continue",
            "summary": "Zero scroll",
            "action": { "kind": "locate_scroll", "x": 100, "y": 100 }
        });
        assert!(matches!(
            validate_act_step_with_mode(
                zero_scroll.as_object().expect("obj"),
                Some((1000, 800)),
                CoordMode::Pixels,
                None,
                &secrets,
            ),
            Err(HookError::InvalidOutput { .. })
        ));
    }
}
