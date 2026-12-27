//! Built-in multi-provider model access layer backed by `genai` (`ai` feature).
//!
//! Invokes `select_ref`, `locate`, `judge`, `extract`, and `act_step` across
//! `genai`'s adapters (OpenAI Chat/Responses, Anthropic, Gemini, DeepSeek,
//! Ollama, Omlx, and custom endpoints/`genai_<n>` adapters) using `rustls` with
//! the workspace `ring` crypto provider. Every outgoing payload and incoming
//! field/error passes through [`Secrets`], and calls remain strictly
//! exploration-time only (`da run` stays model-free).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use genai::adapter::AdapterKind;
use genai::chat::{
    ChatMessage, ChatOptions, ChatRequest, ChatResponseFormat, ContentPart, JsonSpec,
    ReasoningEffort,
};
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ModelIden, ServiceTarget, webc};
use reqwest::{StatusCode, Url};
use serde_json::{Map, Value, json};

use crate::core::case;
use crate::core::secrets::Secrets;
use crate::core::session::MaskedViewportCapture;
use crate::report::base64_encode;

use super::model_hook::{
    ActStepExtras, ActStepOutcome, ActStepParams, BuiltinModelSpec, CoordMode, CropAnchor,
    DecodedLocate, ExtractOutcome, ExtractParams, HookError, JudgeOutcome, JudgeParams,
    LocateOutcome, LocateParams, MAX_ACT_CHUNK_ACTIONS, METHOD_ACT_STEP, METHOD_EXTRACT,
    METHOD_JUDGE, METHOD_LOCATE, METHOD_OPTIMIZE, METHOD_SELECT_REF, ModelAudit,
    OptimizeModelOutcome, OptimizeParams, SelectRefOutcome, SelectRefParams,
    build_act_step_payload_with_extras, build_extract_payload, build_judge_payload,
    build_optimize_payload, decode_locate_response, extract_confidence, som_legend_json,
    validate_act_step_with_mode, validate_extract_fields, validate_judge_fields,
    validate_optimize_fields, validate_reasoning_effort, validate_select_ref_choice,
};

const VALID_ADAPTER_HINT: &str = "use a `genai` adapter name such as `openai`, `openai_resp`, `anthropic`, `gemini`, `gemini_ix`, `deepseek`, `ollama`, `ollama_cloud`, `omlx`, `open_router`, or `genai_<n>`";

/// Validates a [`BuiltinModelSpec`] before persisting or invoking it.
pub(crate) fn validate_spec(spec: &BuiltinModelSpec) -> Result<(), String> {
    if spec.model.trim().is_empty() {
        return Err("`--model` must not be empty".to_string());
    }
    if let Some(adapter) = &spec.adapter {
        parse_adapter_kind(adapter)?;
    }
    if let Some(endpoint) = &spec.endpoint {
        let trimmed = endpoint.trim();
        if trimmed.is_empty() {
            return Err("`--model-endpoint` / `--endpoint` must not be empty".to_string());
        }
        if !trimmed.contains("${env:") {
            validate_http_url(trimmed)?;
        }
    }
    if let Some(env_name) = &spec.api_key_env {
        let trimmed = env_name.trim();
        if trimmed.is_empty() || trimmed.contains('=') || trimmed.chars().any(char::is_whitespace) {
            return Err(format!(
                "invalid API key environment variable name `{env_name}`"
            ));
        }
    }
    if let Some(effort) = &spec.reasoning_effort {
        parse_reasoning_effort(effort)?;
    }
    Ok(())
}

fn parse_reasoning_effort(raw: &str) -> Result<ReasoningEffort, String> {
    let canonical = validate_reasoning_effort(raw)?;
    ReasoningEffort::from_keyword(&canonical)
        .ok_or_else(|| format!("unsupported reasoning effort `{raw}`"))
}

/// Collects environment variable names that should be tracked and redacted by [`Secrets`].
pub(crate) fn collect_env_names(spec: &BuiltinModelSpec, env_names: &mut BTreeSet<String>) {
    let parsed_endpoint = spec
        .endpoint
        .as_deref()
        .and_then(|raw| Url::parse(raw.trim()).ok());
    if let Some(endpoint) = &spec.endpoint {
        env_names.extend(case::env_references(&Value::String(endpoint.clone())));
    }
    if let Some(key_env) = &spec.api_key_env {
        let trimmed = key_env.trim();
        if !trimmed.is_empty() {
            env_names.insert(trimmed.to_string());
        }
    }
    if let Ok(adapter) = select_adapter_kind(spec, parsed_endpoint.as_ref()) {
        if let Some(default_env) = adapter.default_key_env_name() {
            env_names.insert(default_env.to_string());
        }
        if let AdapterKind::Custom(n) = adapter {
            env_names.insert(format!("GENAI_{n}_API_KEY"));
        }
    }
}

/// Chooses the best candidate `ref` via `genai` and validates membership in `candidates`.
pub(crate) fn call_select_ref(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    params: SelectRefParams<'_>,
    secrets: &mut Secrets,
) -> Result<SelectRefOutcome, HookError> {
    let valid_refs: BTreeSet<&str> = params
        .candidates
        .iter()
        .filter_map(|c| c.get("ref").and_then(Value::as_str))
        .collect();

    let payload = secrets.redact_json(&json!({
        "session_id": params.session_id,
        "session_kind": params.session_kind,
        "query": params.query,
        "candidates": params.candidates,
    }));
    let system_prompt = "You select the single best matching UI candidate `ref` from `candidates` for the user's `query`. Reply ONLY with JSON matching {\"ref\": \"<exact ref from candidates>\", \"confidence\": <number 0.0..=1.0 or null>}. Never invent a ref not in `candidates`.";
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["ref", "confidence"],
        "properties": {
            "ref": { "type": "string" },
            "confidence": { "type": ["number", "null"] }
        }
    });

    let (obj, audit) = exec_structured_op(
        spec,
        timeout_ms,
        StructuredOp {
            method: METHOD_SELECT_REF,
            response_format: StructuredFormat::JsonSpec {
                name: "select_ref_outcome",
                schema,
            },
            system_prompt,
            user_text: payload.to_string(),
            image: None,
        },
        secrets,
    )?;
    let selected_ref = validate_select_ref_choice(&obj, &valid_refs, secrets)?;
    Ok(SelectRefOutcome {
        selected_ref,
        audit,
    })
}

/// Returns the refusal instructions for Stage-1 full-frame vs Stage-2 zoomed-crop localization.
fn build_locate_refusal_clause(is_zoomed_crop: bool) -> &'static str {
    if is_zoomed_crop {
        "Context outside this zoomed crop (such as page titles, parent headings, or sibling rows) was already verified in Stage 1; only set `found` to `false` (with null coordinates and a brief `reason`) if the requested target control itself is clearly absent from this zoomed region—do NOT refuse merely because outer page context is cropped out. Otherwise set `found` to `true` and `reason` to `null`."
    } else {
        "If the requested target is genuinely absent from the screenshot, set `found` to `false`, leave coordinates `null`, and give a brief `reason`. Only set `found` to `false` when the target truly does not exist on screen; otherwise set `found` to `true` and `reason` to `null`."
    }
}

fn build_locate_prompt_and_format(
    effective_mode: CoordMode,
    width: u32,
    height: u32,
    has_som: bool,
    is_zoomed_crop: bool,
    crop_anchor: Option<CropAnchor>,
) -> (String, StructuredFormat) {
    let is_normalized_crop = is_zoomed_crop
        && matches!(
            effective_mode,
            CoordMode::Bbox1000 | CoordMode::Norm1000 | CoordMode::Norm1
        );
    let crop_prefix = match (is_zoomed_crop, crop_anchor) {
        (true, Some(anchor)) if anchor.edge_clamped => format!(
            "This image is a zoomed high-resolution crop near a viewport edge (edge-clamped, so the target is NOT at the crop center; the coarse Stage-1 candidate is around normalized position ({}, {}) on this crop's 0..1000 grid). Measure coordinates strictly relative to THIS cropped image's edges and tightly refine the exact target around that region without drifting toward the crop center. ",
            anchor.rel_x_1000, anchor.rel_y_1000
        ),
        (true, Some(anchor)) => format!(
            "This image is a zoomed high-resolution crop around the coarse Stage-1 candidate (near normalized position ({}, {}) on this crop's 0..1000 grid). Measure coordinates strictly relative to THIS cropped image's edges, and tightly refine the exact clickable target around that region rather than re-counting global row numbers that may have been cropped out. ",
            anchor.rel_x_1000, anchor.rel_y_1000
        ),
        (true, None) => "This image is a zoomed high-resolution crop around the coarse Stage-1 candidate target. Measure coordinates strictly relative to THIS cropped image's edges, and tightly refine the exact clickable target rather than re-counting global row numbers that may have been cropped out. ".to_string(),
        (false, _) => String::new(),
    };
    let screenshot_desc = if is_normalized_crop {
        "the attached zoomed screenshot".to_string()
    } else {
        format!("the attached {width}x{height} screenshot")
    };
    let refusal_clause = build_locate_refusal_clause(is_zoomed_crop);
    if has_som {
        let coord_desc = match effective_mode {
            CoordMode::Bbox1000 | CoordMode::Norm1000 => {
                "normalized 0..1000 coordinates (`bbox`: [x1, y1, x2, y2] or `x`/`y` where 0 is left/top and 1000 is right/bottom)"
            }
            CoordMode::Norm1 => {
                "normalized 0.0..1.0 coordinates (`bbox`: [x1, y1, x2, y2] or `x`/`y`)"
            }
            CoordMode::BboxPixels => {
                "viewport pixel `bbox`: [x1, y1, x2, y2] within image width/height"
            }
            CoordMode::Auto | CoordMode::Pixels => {
                "viewport pixel `x`, `y` within 0 <= x < width and 0 <= y < height"
            }
        };
        (
            format!(
                "{crop_prefix}You locate UI targets on {screenshot_desc} (sensitive fields are masked in solid black). Interactive elements have red outlines and numbered yellow Set-of-Mark badges matching `som_marks`. {refusal_clause} If the target matches a marked element, reply ONLY with JSON {{\"found\": true, \"som_id\": <integer id from som_marks>, \"reason\": null, \"confidence\": <0.0..=1.0 or null>}}. Otherwise (for unmarked canvas/graphics), omit `som_id` and return `found`: true with {coord_desc}, `reason`: null, and `confidence`. If genuinely absent, reply {{\"found\": false, \"reason\": \"<short reason>\", \"confidence\": <0.0..=1.0 or null>}}."
            ),
            StructuredFormat::JsonMode,
        )
    } else {
        match effective_mode {
            CoordMode::Bbox1000 => (
                format!(
                    "{crop_prefix}You locate UI targets on {screenshot_desc} (sensitive fields are masked in solid black). {refusal_clause} When found, return the tight bounding box [x1, y1, x2, y2] of the exact clickable target on a 0 to 1000 normalized grid (0 = left/top edge, 1000 = right/bottom edge, x1 <= x2, y1 <= y2). Reply ONLY with JSON matching {{\"found\": <boolean>, \"bbox\": [x1, y1, x2, y2] or null, \"reason\": <string or null>, \"confidence\": <number 0.0..=1.0 or null>}}."
                ),
                StructuredFormat::JsonSpec {
                    name: "locate_bbox_1000_outcome",
                    schema: json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["found", "bbox", "reason", "confidence"],
                        "properties": {
                            "found": { "type": "boolean" },
                            "bbox": {
                                "anyOf": [
                                    {
                                        "type": "array",
                                        "minItems": 4,
                                        "maxItems": 4,
                                        "items": { "type": "number" }
                                    },
                                    { "type": "null" }
                                ]
                            },
                            "reason": { "type": ["string", "null"] },
                            "confidence": { "type": ["number", "null"] }
                        }
                    }),
                },
            ),
            CoordMode::Norm1000 => (
                format!(
                    "{crop_prefix}You locate UI targets on {screenshot_desc} (sensitive fields are masked in solid black). {refusal_clause} When found, return the target center on a 0 to 1000 normalized grid (0 = left/top edge, 1000 = right/bottom edge). Reply ONLY with JSON matching {{\"found\": <boolean>, \"x\": <0..1000 or null>, \"y\": <0..1000 or null>, \"reason\": <string or null>, \"confidence\": <number 0.0..=1.0 or null>}}."
                ),
                StructuredFormat::JsonSpec {
                    name: "locate_norm1000_outcome",
                    schema: json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["found", "x", "y", "reason", "confidence"],
                        "properties": {
                            "found": { "type": "boolean" },
                            "x": { "type": ["number", "null"] },
                            "y": { "type": ["number", "null"] },
                            "reason": { "type": ["string", "null"] },
                            "confidence": { "type": ["number", "null"] }
                        }
                    }),
                },
            ),
            CoordMode::Norm1 => (
                format!(
                    "{crop_prefix}You locate UI targets on {screenshot_desc} (sensitive fields are masked in solid black). {refusal_clause} When found, return the target center on a 0.0 to 1.0 normalized grid (0.0 = left/top edge, 1.0 = right/bottom edge). Reply ONLY with JSON matching {{\"found\": <boolean>, \"x\": <0..1 or null>, \"y\": <0..1 or null>, \"reason\": <string or null>, \"confidence\": <number 0.0..=1.0 or null>}}."
                ),
                StructuredFormat::JsonSpec {
                    name: "locate_norm1_outcome",
                    schema: json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["found", "x", "y", "reason", "confidence"],
                        "properties": {
                            "found": { "type": "boolean" },
                            "x": { "type": ["number", "null"] },
                            "y": { "type": ["number", "null"] },
                            "reason": { "type": ["string", "null"] },
                            "confidence": { "type": ["number", "null"] }
                        }
                    }),
                },
            ),
            CoordMode::BboxPixels => (
                format!(
                    "{crop_prefix}You locate UI targets on the attached {width}x{height} screenshot (sensitive fields are masked in solid black). {refusal_clause} When found, return the tight bounding box [x1, y1, x2, y2] in pixel coordinates (0 <= x1 <= x2 <= {width}, 0 <= y1 <= y2 <= {height}). Reply ONLY with JSON matching {{\"found\": <boolean>, \"bbox\": [x1, y1, x2, y2] or null, \"reason\": <string or null>, \"confidence\": <number 0.0..=1.0 or null>}}."
                ),
                StructuredFormat::JsonSpec {
                    name: "locate_bbox_pixels_outcome",
                    schema: json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["found", "bbox", "reason", "confidence"],
                        "properties": {
                            "found": { "type": "boolean" },
                            "bbox": {
                                "anyOf": [
                                    {
                                        "type": "array",
                                        "minItems": 4,
                                        "maxItems": 4,
                                        "items": { "type": "number" }
                                    },
                                    { "type": "null" }
                                ]
                            },
                            "reason": { "type": ["string", "null"] },
                            "confidence": { "type": ["number", "null"] }
                        }
                    }),
                },
            ),
            CoordMode::Auto | CoordMode::Pixels => (
                format!(
                    "{crop_prefix}You locate UI targets on the attached {width}x{height} screenshot (sensitive fields are masked in solid black). {refusal_clause} When found, return the target center pixel coordinates within 0 <= x < {width} and 0 <= y < {height}. Reply ONLY with JSON matching {{\"found\": <boolean>, \"x\": <number or null>, \"y\": <number or null>, \"reason\": <string or null>, \"confidence\": <number 0.0..=1.0 or null>}}."
                ),
                StructuredFormat::JsonSpec {
                    name: "locate_outcome",
                    schema: json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["found", "x", "y", "reason", "confidence"],
                        "properties": {
                            "found": { "type": "boolean" },
                            "x": { "type": ["number", "null"] },
                            "y": { "type": ["number", "null"] },
                            "reason": { "type": ["string", "null"] },
                            "confidence": { "type": ["number", "null"] }
                        }
                    }),
                },
            ),
        }
    }
}

/// Grounds a visual query on an input-masked PNG via `genai` and validates bounds.
pub(crate) fn call_locate(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    params: LocateParams<'_>,
    secrets: &mut Secrets,
) -> Result<LocateOutcome, HookError> {
    if params.width == 0 || params.height == 0 {
        return Err(HookError::Environment(
            "cannot call `model/locate` with a zero-sized viewport".to_string(),
        ));
    }
    let requested_mode = if params.coord_mode != CoordMode::Auto {
        params.coord_mode
    } else {
        spec.coord_mode.unwrap_or_default()
    };
    let effective_mode = requested_mode.resolve_for_model(&spec.model);
    let capture = MaskedViewportCapture {
        png: params.masked_png.to_vec(),
        width: params.width,
        height: params.height,
    };
    let has_som = params.som_marks.is_some_and(|m| !m.is_empty());
    let mut raw_payload = json!({
        "session_id": params.session_id,
        "session_kind": params.session_kind,
        "query": params.query,
        "coord_mode": effective_mode.as_str(),
    });
    let is_zoomed_crop = params.crop_hint.is_some();
    let is_normalized_crop = is_zoomed_crop
        && matches!(
            effective_mode,
            CoordMode::Bbox1000 | CoordMode::Norm1000 | CoordMode::Norm1
        );
    if !is_normalized_crop && let Some(map) = raw_payload.as_object_mut() {
        map.insert(
            "viewport".to_string(),
            json!({
                "width": params.width,
                "height": params.height,
            }),
        );
    }
    if let Some(marks) = params.som_marks
        && !marks.is_empty()
        && let Some(map) = raw_payload.as_object_mut()
    {
        map.insert("som_marks".to_string(), som_legend_json(marks, secrets));
    }
    if let Some(hint) = params.crop_hint
        && let Some(map) = raw_payload.as_object_mut()
    {
        map.insert("crop_hint".to_string(), json!(hint));
    }
    if let Some(anchor) = params.crop_anchor
        && let Some(map) = raw_payload.as_object_mut()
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
    let payload = secrets.redact_json(&raw_payload);
    let (system_prompt, response_format) = build_locate_prompt_and_format(
        effective_mode,
        params.width,
        params.height,
        has_som,
        is_zoomed_crop,
        params.crop_anchor,
    );

    let (obj, audit) = exec_structured_op(
        spec,
        timeout_ms,
        StructuredOp {
            method: METHOD_LOCATE,
            response_format,
            system_prompt: &system_prompt,
            user_text: payload.to_string(),
            image: Some(&capture),
        },
        secrets,
    )?;
    let decoded = decode_locate_response(
        &obj,
        params.width,
        params.height,
        effective_mode,
        params.som_marks,
        METHOD_LOCATE,
        secrets,
    )?;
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

fn prepare_viewport_payload(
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
    if let Value::Object(map) = payload {
        map.insert(
            "viewport".to_string(),
            json!({ "width": capture.width, "height": capture.height }),
        );
    }
    Ok(())
}

/// Evaluates a judge rubric over redacted evidence (and optional masked screenshot) via `genai`.
pub(crate) fn call_judge(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    params: JudgeParams<'_>,
    secrets: &mut Secrets,
) -> Result<JudgeOutcome, HookError> {
    let mut payload = build_judge_payload(&params, secrets);
    prepare_viewport_payload(&mut payload, params.masked_capture, METHOD_JUDGE)?;

    let system_prompt = if params.masked_capture.is_some() {
        "You judge whether an interactive UI session satisfies `rubric` using the provided evidence, snapshot, and attached input-masked screenshot (sensitive inputs are blacked out). Reply ONLY with JSON matching {\"passed\": <boolean>, \"rationale\": \"<concise explanation>\", \"confidence\": <number 0.0..=1.0 or null>}."
    } else {
        "You judge whether an interactive test session satisfies `rubric` using the provided evidence and snapshot. Reply ONLY with JSON matching {\"passed\": <boolean>, \"rationale\": \"<concise explanation>\", \"confidence\": <number 0.0..=1.0 or null>}."
    };
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["passed", "rationale", "confidence"],
        "properties": {
            "passed": { "type": "boolean" },
            "rationale": { "type": "string" },
            "confidence": { "type": ["number", "null"] }
        }
    });

    let (obj, audit) = exec_structured_op(
        spec,
        timeout_ms,
        StructuredOp {
            method: METHOD_JUDGE,
            response_format: StructuredFormat::JsonSpec {
                name: "judge_outcome",
                schema,
            },
            system_prompt,
            user_text: payload.to_string(),
            image: params.masked_capture,
        },
        secrets,
    )?;
    let (passed, rationale) = validate_judge_fields(&obj, secrets)?;
    Ok(JudgeOutcome {
        passed,
        rationale,
        audit,
    })
}

/// Extracts structured JSON data from redacted session state and optional masked screenshot via `genai`.
pub(crate) fn call_extract(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    params: ExtractParams<'_>,
    secrets: &mut Secrets,
) -> Result<ExtractOutcome, HookError> {
    let mut payload = build_extract_payload(&params, secrets);
    prepare_viewport_payload(&mut payload, params.masked_capture, METHOD_EXTRACT)?;

    let (response_format, system_prompt) = match params.schema {
        Some(user_schema) => (
            StructuredFormat::JsonSpec {
                name: "extract_outcome",
                schema: json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["data", "confidence"],
                    "properties": {
                        "data": user_schema,
                        "confidence": { "type": ["number", "null"] }
                    }
                }),
            },
            if params.masked_capture.is_some() {
                "You extract structured data answering `query` from the provided session snapshot, evidence, and attached input-masked screenshot (sensitive inputs are blacked out). Follow `schema` for `data`. Reply ONLY with JSON matching {\"data\": <value matching schema>, \"confidence\": <number 0.0..=1.0 or null>}."
            } else {
                "You extract structured data answering `query` from the provided session snapshot and evidence. Follow `schema` for `data`. Reply ONLY with JSON matching {\"data\": <value matching schema>, \"confidence\": <number 0.0..=1.0 or null>}."
            },
        ),
        None => (
            StructuredFormat::JsonMode,
            if params.masked_capture.is_some() {
                "You extract structured data answering `query` from the provided session snapshot, evidence, and attached input-masked screenshot (sensitive inputs are blacked out). Reply ONLY with JSON matching {\"data\": <extracted JSON value>, \"confidence\": <number 0.0..=1.0 or null>}."
            } else {
                "You extract structured data answering `query` from the provided session snapshot and evidence. Reply ONLY with JSON matching {\"data\": <extracted JSON value>, \"confidence\": <number 0.0..=1.0 or null>}."
            },
        ),
    };

    let (obj, audit) = exec_structured_op(
        spec,
        timeout_ms,
        StructuredOp {
            method: METHOD_EXTRACT,
            response_format,
            system_prompt,
            user_text: payload.to_string(),
            image: params.masked_capture,
        },
        secrets,
    )?;
    let data = validate_extract_fields(&obj, secrets)?;
    Ok(ExtractOutcome { data, audit })
}

/// Analyzes a recorded YAML flow plus optional redacted trace/network evidence
/// and proposes a cleaner, deterministic YAML via `genai`.
pub(crate) fn call_optimize(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    params: OptimizeParams<'_>,
    secrets: &mut Secrets,
) -> Result<OptimizeModelOutcome, HookError> {
    let payload = build_optimize_payload(&params, secrets);
    let system_prompt = if params.allow_api_shortcuts {
        "You optimize a deterministic `do-anything` YAML workflow (Tier 2: UI optimization + opt-in API shortcuts). You may prune provably redundant UI steps (no-op clicks, duplicate focus clicks, unused scrolls), collapse side-effect-free navigation detours into direct `browser.open` URLs, parameterize hardcoded personal/repeated inputs into `vars:` + `${...}`, upgrade brittle CSS selectors using `trace_summary` (prefer `testid` > `role`+`name` > `text` > stable `css`), insert minimal `browser.wait` guards where needed, and replace network-evidenced UI segments with `http.request` steps. HARD RULES: (1) NEVER drop or weaken any original `expect:` assertion or delete any step carrying `expect:`; (2) EVERY original `save:` variable name must still be produced; (3) NEVER emit literal `Cookie`, `Authorization`, `X-Api-Key`, or raw tokens — auth headers MUST reference `${env:...}` or a previously `save:`d variable; (4) use ONLY step actions listed in `available_steps`; (5) return complete, valid single-case YAML in `optimized_yaml`. Reply ONLY with JSON matching the schema."
    } else {
        "You optimize a deterministic `do-anything` YAML workflow (Tier 1: safe UI optimization ONLY). You may prune provably redundant UI steps (no-op clicks, duplicate focus clicks, unused scrolls), collapse side-effect-free navigation detours into direct `browser.open` URLs, parameterize hardcoded personal/repeated inputs into `vars:` + `${...}`, upgrade brittle CSS selectors using `trace_summary` (prefer `testid` > `role`+`name` > `text` > stable `css`), and insert minimal `browser.wait` guards where needed. When `network_entries` shows clean HTTP endpoints that could replace UI segments, list them in `api_shortcut_suggestions` (with required auth/CSRF dependencies) WITHOUT adding new `http.*` steps to `optimized_yaml`. HARD RULES: (1) DO NOT add new `http.*` steps in Tier 1; (2) NEVER drop or weaken any original `expect:` assertion or delete any step carrying `expect:`; (3) EVERY original `save:` variable name must still be produced; (4) NEVER introduce hardcoded credentials, cookies, or auth tokens; (5) use ONLY step actions listed in `available_steps`; (6) return complete, valid single-case YAML in `optimized_yaml`. Reply ONLY with JSON matching the schema."
    };

    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "optimized_yaml",
            "summary",
            "changes",
            "api_shortcut_suggestions",
            "confidence"
        ],
        "properties": {
            "optimized_yaml": { "type": "string" },
            "summary": { "type": "string" },
            "changes": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["category", "description", "steps_before", "steps_after"],
                    "properties": {
                        "category": { "type": "string" },
                        "description": { "type": "string" },
                        "steps_before": { "type": "array", "items": { "type": "integer" } },
                        "steps_after": { "type": "array", "items": { "type": "integer" } }
                    }
                }
            },
            "api_shortcut_suggestions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["steps", "method", "url", "auth_dependencies", "rationale"],
                    "properties": {
                        "steps": { "type": "array", "items": { "type": "integer" } },
                        "method": { "type": "string" },
                        "url": { "type": "string" },
                        "auth_dependencies": { "type": "array", "items": { "type": "string" } },
                        "rationale": { "type": "string" }
                    }
                }
            },
            "confidence": { "type": ["number", "null"] }
        }
    });

    let (obj, audit) = exec_structured_op(
        spec,
        timeout_ms,
        StructuredOp {
            method: METHOD_OPTIMIZE,
            response_format: StructuredFormat::JsonSpec {
                name: "optimize_outcome",
                schema,
            },
            system_prompt,
            user_text: payload.to_string(),
            image: None,
        },
        secrets,
    )?;
    let (optimized_yaml, summary, changes, api_shortcut_suggestions) =
        validate_optimize_fields(&obj, secrets)?;
    Ok(OptimizeModelOutcome {
        optimized_yaml,
        summary,
        changes,
        api_shortcut_suggestions,
        audit,
    })
}

/// Appends concise prompt clauses for opt-in `act` runtime features without mutating legacy prompts.
fn append_act_extras_prompt(prompt: &mut String, extras: &ActStepExtras<'_>) {
    if !extras.constraints.is_empty() {
        prompt.push_str(
            "\nPinned constraints: satisfy every item in `constraints` on all steps and before returning `done`.",
        );
    }
    if extras.compacted_steps_count > 0 {
        prompt.push_str(
            "\nCompacted history: earlier turns are folded into `compacted_summary` (`compacted_steps_count`); rely on it plus recent `history` and do not repeat completed work.",
        );
    }
    if extras.verify_before_done {
        prompt.push_str(
            "\nVerification gate: before returning `status: \"done\"`, run at least one deterministic read-only verification step (`shell.exec`, `cli.run`, `db.query`, `desktop.read`, `browser.read`, `http.request`, `desktop.read_clipboard`, or `browser.read_clipboard`) after the final mutating action to verify persisted state.",
        );
    }
    if extras.roi_zoom {
        prompt.push_str(
            "\nROI zoom: for small, dense, or AT-SPI-blind visual controls, prefer `locate_click`/`locate_type` with a tight `bbox` (or `\"zoom\": true`) and a concise `\"target\": \"<short target description>\"` rather than guessing raw coordinates in `desktop.click`, so the runner performs two-stage high-resolution crop refinement.",
        );
    }
    if extras.mask_inputs {
        prompt.push_str("\nCapture policy: `mask_inputs: true` is active (editable fields are masked in solid black).");
    } else if extras.allow_unmasked {
        prompt.push_str(
            "\nCapture policy: sandbox `allow_unmasked` is active (`mask_inputs: false`).",
        );
    }
}

/// Requests the next bounded autonomous action or terminal verdict from `genai`.
fn build_act_step_system_prompt(
    session_kind: &str,
    has_visual: bool,
    visual_coord_hint: &str,
    som_hint: &str,
    extras: &ActStepExtras<'_>,
) -> String {
    if session_kind == "hybrid" || extras.hybrid {
        let mask_word = if extras.mask_inputs { "masked " } else { "" };
        let mut prompt = format!(
            "You drive a bounded hybrid OS automation loop to accomplish `goal` (see `step_index` of `max_steps`, `constraints`, `snapshot`, `compacted_summary`, `history`, `available_actions`, and optional {mask_word}screenshot). Reply ONLY with a JSON object.\n\
             When continuing, set `status` to \"continue\" and return EITHER a single `action` OR a bounded `actions` chunk (1..={MAX_ACT_CHUNK_ACTIONS} sequential actions; never both; stops early on any error or unexpected modal/window/origin change):\n\
             - Single: {{\"status\":\"continue\",\"summary\":\"<short step note>\",\"action\":{{\"kind\":\"step\",\"use\":\"<action from available_actions>\",\"with\":{{...}}}},\"confidence\":<0..1 or null>}}\n\
             - Chunk:  {{\"status\":\"continue\",\"summary\":\"<short chunk note>\",\"actions\":[{{\"kind\":\"step\",\"use\":\"...\",\"with\":{{...}}}}, ...],\"confidence\":<0..1 or null>}}\n\
             - {visual_coord_hint}:\n\
               {{\"kind\":\"locate_click\",\"x\":<number>,\"y\":<number>}} (optional `\"button\":\"left\"|\"right\"|\"middle\"|\"double\"|\"triple\"`, `\"modifiers\":[\"ctrl\"|\"shift\"|\"alt\"|\"meta\"]`, `\"bbox\":[x1,y1,x2,y2]`, `\"zoom\":true`, `\"target\":\"<desc>\"`), OR\n\
               {{\"kind\":\"locate_type\",\"x\":<number>,\"y\":<number>,\"text\":\"<text>\"}}, OR\n\
               {{\"kind\":\"locate_drag\",\"from\":[x1,y1],\"to\":[x2,y2]}} (optional `\"button\"`, `\"steps\"`, `\"duration_ms\"`, `\"zoom\":true`), OR\n\
               {{\"kind\":\"locate_hover\",\"x\":<number>,\"y\":<number>}}, OR\n\
               {{\"kind\":\"locate_scroll\",\"x\":<number>,\"y\":<number>,\"delta_x\":<num>,\"delta_y\":<num>}}{som_hint}\n\
             Multi-surface context: when both browser and desktop are open, `snapshot.active_surface` names the surface shown in `snapshot.elements` and the attached screenshot (so `locate_*` targets `active_surface`), while `snapshot.other_surfaces` summarizes background open surfaces; running a `browser.*` or `desktop.*` step automatically switches `active_surface`.\n\
             Hybrid routing preference (always pick the fastest, most deterministic layer in `available_actions`):\n\
             1. Shell/CLI (`shell.exec` with `{{\"command\":\"...\"}}`, `cli.run`, `db.query`, `http.request`): prefer for file edits, config changes, scripts, batch transforms, data inspection, and verifying persisted files/state.\n\
             2. Browser CDP (`browser.*`): prefer for web tasks using snapshot `ref` (`{{\"ref\":\"eN\"}}`), `browser.select`, `browser.wait`, and `browser.read`.\n\
             3. Native Desktop (`desktop.*`): prefer AT-SPI2/UIA semantic `ref`/locators, keyboard shortcuts (`desktop.press`), window management (`desktop.list_windows`/`desktop.focus_window`), clipboard (`desktop.set_clipboard`/`desktop.read_clipboard`), and `desktop.read`; use `locate_click`/`locate_type` only for custom-drawn canvas or controls absent from `snapshot.elements`.\n\
             Always honor every pinned entry in `constraints`. When `goal` is complete and verified, return {{\"status\":\"done\",\"summary\":\"<what succeeded>\",\"reason\":\"<evidence>\",\"action\":null,\"confidence\":<0..1 or null>}}.\n\
             If `goal` cannot succeed, return {{\"status\":\"failed\",\"summary\":\"<what blocked progress>\",\"reason\":\"<details>\",\"action\":null,\"confidence\":<0..1 or null>}}."
        );
        append_act_extras_prompt(&mut prompt, extras);
        return prompt;
    }

    let mut prompt = if has_visual && matches!(session_kind, "android" | "ios" | "harmony") {
        let prefix = session_kind;
        format!(
            "You drive one step of a bounded {prefix} mobile automation loop to accomplish `goal` (see `step_index` of `max_steps`, `snapshot`, `history`, `available_actions`, and optional screenshot). Reply ONLY with a JSON object.\n\
         When another action is needed, set `status` to \"continue\" and return ONE `action`:\n\
         - {{\"status\":\"continue\",\"summary\":\"<short step note>\",\"action\":{{\"kind\":\"step\",\"use\":\"<action from available_actions>\",\"with\":{{...}}}},\"confidence\":<0..1 or null>}}\n\
         - {visual_coord_hint}:\n\
           {{\"status\":\"continue\",\"summary\":\"<short note>\",\"action\":{{\"kind\":\"locate_click\",\"x\":<number>,\"y\":<number>}},\"confidence\":<0..1 or null>}}\n\
           OR {{\"status\":\"continue\",\"summary\":\"<short note>\",\"action\":{{\"kind\":\"locate_type\",\"x\":<number>,\"y\":<number>,\"text\":\"<text>\"}},\"confidence\":<0..1 or null>}}{som_hint}\n\
         Mobile conventions (`{prefix}.*`):\n\
         - Prefer `{prefix}.tap_on` with `{{\"ref\":\"eN\"}}` from `snapshot.elements` whenever the target element is listed (exports a deterministic semantic locator); otherwise use `{{\"text\":\"...\"}}`, `{{\"content_desc\":\"...\"}}`, `{{\"resource_id\":\"...\"}}`, `{{\"contains\":\"...\"}}`, or `{{\"class\":\"...\",\"nth\":0}}`.\n\
         - To type text into a field, either use `locate_type` with the field's visual coordinates OR tap the field `ref` first and then call `{prefix}.input_text` with `{{\"text\":\"...\"}}`.\n\
         - To scroll or swipe tabs, use `{prefix}.swipe` with integer coordinates `{{\"from_x\":...,\"from_y\":...,\"to_x\":...,\"to_y\":...,\"duration_ms\":300}}` inside `viewport`; for long press use `{prefix}.long_press` with `{{\"ref\":\"eN\"}}`, a locator, or `{{\"x\":...,\"y\":...}}`.\n\
         - To navigate back/home or press a system key, use `{prefix}.press`; to wait for an animation or element, use `{prefix}.wait` (`{{\"ms\":400}}` or a locator); to stop an app cleanly, use `{prefix}.stop`.\n\
         - For opaque WebView/canvas controls missing from `snapshot.elements`, use `locate_click` or `locate_type`.\n\
         When `goal` is complete and verified from the current screen/snapshot, return {{\"status\":\"done\",\"summary\":\"<what succeeded>\",\"reason\":\"<evidence>\",\"action\":null,\"confidence\":<0..1 or null>}}.\n\
         If `goal` cannot succeed, return {{\"status\":\"failed\",\"summary\":\"<what blocked progress>\",\"reason\":\"<details>\",\"action\":null,\"confidence\":<0..1 or null>}}."
        )
    } else if has_visual && session_kind == "desktop" {
        format!(
            "You drive one step of a bounded native desktop automation loop to accomplish `goal` (see `step_index` of `max_steps`, `snapshot`, `history`, `available_actions`, and optional masked screenshot). Reply ONLY with a JSON object.\n\
         When another action is needed, set `status` to \"continue\" and return ONE `action`:\n\
         - {{\"status\":\"continue\",\"summary\":\"<short step note>\",\"action\":{{\"kind\":\"step\",\"use\":\"<action from available_actions>\",\"with\":{{...}}}},\"confidence\":<0..1 or null>}}\n\
         - {visual_coord_hint}:\n\
           {{\"status\":\"continue\",\"summary\":\"<short note>\",\"action\":{{\"kind\":\"locate_click\",\"x\":<number>,\"y\":<number>}},\"confidence\":<0..1 or null>}}\n\
           OR {{\"status\":\"continue\",\"summary\":\"<short note>\",\"action\":{{\"kind\":\"locate_type\",\"x\":<number>,\"y\":<number>,\"text\":\"<text>\"}},\"confidence\":<0..1 or null>}}{som_hint}\n\
         Desktop conventions (`desktop.*`):\n\
         - Prefer top-level `ref` (`{{\"ref\":\"eN\"}}`) from `snapshot.elements` whenever the target control is listed (exports a deterministic semantic locator); otherwise pass flat top-level locator fields (never nest under `target`): `automation_id`, `role` (`Button`, `Edit`, `CheckBox`, `RadioButton`, `ComboBox`, `ListItem`, `TabItem`, `MenuItem`, `Text`, `Window`), `name`, `text`, `class_name`, `within`, or `nth`.\n\
         - Use `desktop.type` with `{{\"ref\":\"eN\",\"text\":\"...\"}}` (or a locator plus `\"text\"`, or `\"value\"` when `\"text\"` locates the control) to set text in `Edit`/`ComboBox` controls directly; note that masked inputs in screenshots still expose live non-password `value` in `snapshot.elements`.\n\
         - Use `desktop.click` with `{{\"ref\":\"eN\"}}` (plus optional `\"button\":\"left\"|\"right\"|\"double\"`) for buttons, checkboxes, radio buttons, tabs, menu items, and owned modal dialog controls (if a modal popup blocks the main window, inspect `snapshot.elements` and dismiss it first).\n\
         - Use `desktop.press` with `{{\"key\":\"Enter\"}}` or chords like `\"Ctrl+S\"` for keyboard shortcuts; use `desktop.wait` with a `ref` or locator plus optional `\"state\":\"present\"|\"gone\"|\"enabled\"|\"visible\"` and `\"timeout_ms\":5000` (never `\"timeout\"`); use `desktop.read` with a `ref` or locator to verify a label's `name` or control's `value`.\n\
         - Use `locate_click` or `locate_type` only for custom-drawn canvas or pane surfaces missing from `snapshot.elements`.\n\
         When `goal` is complete and verified from the current snapshot/screen, return {{\"status\":\"done\",\"summary\":\"<what succeeded>\",\"reason\":\"<evidence>\",\"action\":null,\"confidence\":<0..1 or null>}}.\n\
         If `goal` cannot succeed, return {{\"status\":\"failed\",\"summary\":\"<what blocked progress>\",\"reason\":\"<details>\",\"action\":null,\"confidence\":<0..1 or null>}}."
        )
    } else if has_visual {
        format!(
            "You drive one step of a bounded interactive automation loop to accomplish `goal` (see `step_index` of `max_steps`, `snapshot`, `history`, `available_actions`, and optional masked screenshot). Reply ONLY with a JSON object.\n\
         When another action is needed, set `status` to \"continue\" and return ONE `action`:\n\
         - {{\"status\":\"continue\",\"summary\":\"<short step note>\",\"action\":{{\"kind\":\"step\",\"use\":\"<action from available_actions>\",\"with\":{{...}}}},\"confidence\":<0..1 or null>}}\n\
         - {visual_coord_hint}:\n\
           {{\"status\":\"continue\",\"summary\":\"<short note>\",\"action\":{{\"kind\":\"locate_click\",\"x\":<number>,\"y\":<number>}},\"confidence\":<0..1 or null>}}\n\
           OR {{\"status\":\"continue\",\"summary\":\"<short note>\",\"action\":{{\"kind\":\"locate_type\",\"x\":<number>,\"y\":<number>,\"text\":\"<text>\"}},\"confidence\":<0..1 or null>}}{som_hint}\n\
         Action conventions for `step`: always prefer `kind:\"step\"` with a top-level `ref` from `snapshot` whenever the target control is listed (for unnamed icon controls, read the static DOM `hint` field alongside `role`/`name` to pick exact refs such as `like`, `reply`, `more`, or `send-reply`; use `locate_click` or `locate_type` only for specific coordinates inside a canvas/SVG/grid or controls missing from `snapshot`; prefer exact snapshot refs, such as a table header's inner sort button or columnheader ref, over guessing bare role/name locators that may hit non-interactive footer duplicates; e.g. `browser.click` with `{{\"ref\":\"e1\"}}` plus optional `\"button\":\"left\"|\"right\"|\"middle\"` and `\"count\":1|2`, `browser.type` with `{{\"ref\":\"e2\",\"text\":\"...\"}}`, `browser.select` with `{{\"ref\":\"e3\",\"value\":\"...\"}}` or `\"label\"`/`\"index\"`, `browser.press` with `{{\"key\":\"Enter\"}}` or chords like `\"Control+s\"`/`\"Ctrl+Shift+Z\"`, `browser.wait` with a unique locator such as `{{\"role\":\"searchbox\"}}`, `{{\"role\":\"option\",\"nth\":0}}`, `{{\"role\":\"option\",\"name\":\"...\"}}`, `{{\"text\":\"...\"}}`, `{{\"css\":\"...\"}}`, or `{{\"url_contains\":\"...\"}}` plus optional `\"timeout_ms\":5000` — never `\"timeout\"`); never nest arguments under a `target` field.\n\
         Masked inputs, reading, and typing: text inputs appear solid black in screenshots because of secret masking, and `browser.type` appends text to the current field value. Never re-type into a field just because it looks black or blank in the screenshot — check `history` and the control's live `value` and `focused` state in `snapshot`, and once `browser.type` has succeeded or `value` matches the desired text, move immediately to the next field or Submit control. Prior step return values (such as `browser.read` or `browser.read_clipboard` text) appear in `history[].result`; once you see the needed text in `snapshot` or `history[].result`, do not re-read the same element—pass it directly to `browser.type`. Multi-tab pages: when `snapshot.tab_count > 1`, inspect `snapshot.tabs` and call `browser.switch_tab` with `{{\"index\":N}}`, `{{\"title_contains\":\"...\"}}`, or `{{\"url_contains\":\"...\"}}` instead of re-clicking the link that opened the tab.\n\
         Native dropdowns, date/time inputs, and async widgets: for native `<select>` / `combobox` controls, return `{{\"kind\":\"step\",\"use\":\"browser.select\",\"with\":{{\"ref\":\"eN\",\"label\":\"...\"}}}}` (or `\"value\"`/`\"index\"` inside `with`) instead of clicking to open the dropdown (native OS select popups do not appear in headless screenshots; `action.kind` must stay `\"step\"`, never `\"browser.select\"`). For native `<input type=\"date\">` / `<input type=\"time\">`, call `browser.type` directly on the date/time input `ref` with the full date or time string (e.g. `YYYY-MM-DD`, `MM/DD/YYYY`, `HH:MM`, or `H:MM PM`) rather than typing partial segments into individual spinbuttons. For hover-triggered submenus, call `browser.hover` on the parent menuitem `ref` before clicking the revealed item. If a click fails because a datepicker/popover/overlay occludes the target, dismiss the overlay first (e.g. `browser.press` `Escape` or pick an option inside it) before retrying. For lazy modals or live search/autocomplete inputs, if the modal or suggestions have not appeared yet, call `browser.wait` for the expected control or option (e.g. `{{\"role\":\"searchbox\",\"timeout_ms\":5000}}` or `{{\"role\":\"option\",\"nth\":0,\"timeout_ms\":5000}}`) and prefer clicking the matching result `ref` once loaded rather than pressing `Enter` before results appear.\n\
         When `goal` is complete and verified (including submitting any required form), return {{\"status\":\"done\",\"summary\":\"<what succeeded>\",\"reason\":\"<evidence>\",\"action\":null,\"confidence\":<0..1 or null>}}.\n\
         If `goal` cannot succeed, return {{\"status\":\"failed\",\"summary\":\"<what blocked progress>\",\"reason\":\"<details>\",\"action\":null,\"confidence\":<0..1 or null>}}."
        )
    } else {
        "You drive one step of a bounded interactive automation loop to accomplish `goal` (see `step_index` of `max_steps`, `history`, `available_actions`, and `evidence`). Reply ONLY with a JSON object:\n\
         - Next step: {\"status\":\"continue\",\"summary\":\"<short note>\",\"action\":{\"kind\":\"step\",\"use\":\"<action from available_actions>\",\"with\":{...}},\"confidence\":<0..1 or null>}\n\
         - Complete: {\"status\":\"done\",\"summary\":\"<what succeeded>\",\"reason\":\"<evidence>\",\"action\":null,\"confidence\":<0..1 or null>}\n\
         - Impossible/blocked: {\"status\":\"failed\",\"summary\":\"<what failed>\",\"reason\":\"<details>\",\"action\":null,\"confidence\":<0..1 or null>}.".to_string()
    };
    append_act_extras_prompt(&mut prompt, extras);
    prompt
}

pub(crate) fn call_act_step(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    params: ActStepParams<'_>,
    secrets: &mut Secrets,
) -> Result<ActStepOutcome, HookError> {
    call_act_step_with_extras(spec, timeout_ms, params, &ActStepExtras::default(), secrets)
}

pub(crate) fn call_act_step_with_extras(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    params: ActStepParams<'_>,
    extras: &ActStepExtras<'_>,
    secrets: &mut Secrets,
) -> Result<ActStepOutcome, HookError> {
    let requested_mode = if params.coord_mode != CoordMode::Auto {
        params.coord_mode
    } else {
        spec.coord_mode.unwrap_or_default()
    };
    let has_capture = params.masked_capture.is_some();
    let effective_mode = if has_capture {
        requested_mode.resolve_for_model(&spec.model)
    } else {
        CoordMode::Pixels
    };
    let mut payload = build_act_step_payload_with_extras(&params, extras, secrets);
    prepare_viewport_payload(&mut payload, params.masked_capture, METHOD_ACT_STEP)?;
    if let Some(marks) = params.som_marks
        && !marks.is_empty()
        && let Some(map) = payload.as_object_mut()
    {
        map.insert("som_marks".to_string(), som_legend_json(marks, secrets));
    }
    if has_capture && let Some(map) = payload.as_object_mut() {
        map.insert("coord_mode".to_string(), json!(effective_mode.as_str()));
    }

    let has_visual = has_capture
        || extras.hybrid
        || matches!(
            params.session_kind,
            "hybrid" | "browser" | "desktop" | "android" | "ios" | "harmony"
        );
    let has_som = has_capture && params.som_marks.is_some_and(|m| !m.is_empty());
    let visual_coord_hint = if !has_capture {
        "OR visual pixel grounding (non-negative viewport pixel `x`, `y`; pass `--screenshot` to use normalized or `bbox` coordinates)"
    } else {
        match effective_mode {
            CoordMode::Bbox1000 | CoordMode::Norm1000 => {
                "OR visual grounding on a 0..1000 normalized grid (0=left/top, 1000=right/bottom; pass `\"bbox\":[x1,y1,x2,y2]` or `\"x\"`/`\"y\"`)"
            }
            CoordMode::Norm1 => {
                "OR visual grounding on a 0.0..1.0 normalized grid (pass `\"bbox\":[x1,y1,x2,y2]` or `\"x\"`/`\"y\"`)"
            }
            CoordMode::BboxPixels => {
                "OR visual pixel grounding (pass `\"bbox\":[x1,y1,x2,y2]` or `\"x\"`/`\"y\"` within viewport bounds)"
            }
            CoordMode::Auto | CoordMode::Pixels => {
                "OR visual pixel grounding (strictly 0 <= x < viewport.width, 0 <= y < viewport.height when `viewport` is present)"
            }
        }
    };
    let som_hint = if has_som {
        "\n         Set-of-Mark badges are drawn on the screenshot matching `som_marks`: `locate_click` / `locate_type` may also pass `\"som_id\": <integer>` to click or type at a numbered badge's center."
    } else {
        ""
    };
    let system_prompt = build_act_step_system_prompt(
        params.session_kind,
        has_visual,
        visual_coord_hint,
        som_hint,
        extras,
    );

    #[cfg(any(feature = "browser", feature = "android", feature = "desktop"))]
    let overview_capture_owned = params.masked_capture.and_then(|cap| {
        let overview_max_edge = if extras.roi_zoom
            && matches!(
                effective_mode,
                CoordMode::Norm1000 | CoordMode::Bbox1000 | CoordMode::Norm1
            ) {
            Some(1280)
        } else {
            None
        };
        crate::drivers::vision::prepare_vlm_overview_png(
            &cap.png,
            cap.width,
            cap.height,
            overview_max_edge,
        )
        .ok()
        .flatten()
        .map(|(scaled_png, _, _)| MaskedViewportCapture {
            png: scaled_png,
            width: cap.width,
            height: cap.height,
        })
    });
    #[cfg(not(any(feature = "browser", feature = "android", feature = "desktop")))]
    let overview_capture_owned: Option<MaskedViewportCapture> = None;
    let outgoing_image = overview_capture_owned.as_ref().or(params.masked_capture);

    let (obj, audit) = exec_structured_op(
        spec,
        timeout_ms,
        StructuredOp {
            method: METHOD_ACT_STEP,
            response_format: StructuredFormat::JsonMode,
            system_prompt: &system_prompt,
            user_text: payload.to_string(),
            image: outgoing_image,
        },
        secrets,
    )?;
    let viewport = params.masked_capture.map(|c| (c.width, c.height));
    let validated = match validate_act_step_with_mode(
        &obj,
        viewport,
        effective_mode,
        params.som_marks,
        secrets,
    ) {
        Ok(fields) => fields,
        Err(HookError::InvalidOutput { message, .. }) => {
            return Err(HookError::invalid_output_with_audit(message, Some(audit)));
        }
        Err(err) => return Err(err),
    };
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

struct ResolvedTarget {
    adapter: AdapterKind,
    model_name: String,
    endpoint: Option<String>,
    auth: AuthData,
}

enum StructuredFormat {
    JsonSpec { name: &'static str, schema: Value },
    JsonMode,
}

struct StructuredOp<'a> {
    method: &'a str,
    response_format: StructuredFormat,
    system_prompt: &'a str,
    user_text: String,
    image: Option<&'a MaskedViewportCapture>,
}

fn timeout_error(
    spec: &BuiltinModelSpec,
    method: &str,
    timeout_ms: u64,
    secrets: &Secrets,
) -> HookError {
    HookError::Timeout(secrets.redact(&format!(
        "model `{}` (`{method}`) did not finish within {timeout_ms} ms",
        spec.model
    )))
}

fn exec_structured_op(
    spec: &BuiltinModelSpec,
    timeout_ms: u64,
    op: StructuredOp<'_>,
    secrets: &mut Secrets,
) -> Result<(Map<String, Value>, ModelAudit), HookError> {
    let StructuredOp {
        method,
        response_format,
        system_prompt,
        user_text,
        image,
    } = op;
    if timeout_ms == 0 {
        return Err(HookError::Usage(
            "`--timeout-ms` must be at least 1".to_string(),
        ));
    }
    validate_spec(spec).map_err(HookError::Usage)?;
    let reasoning_effort = spec
        .reasoning_effort
        .as_deref()
        .map(parse_reasoning_effort)
        .transpose()
        .map_err(HookError::Usage)?;

    let resolved = resolve_target(spec, secrets)?;
    let redacted_system = secrets.redact(system_prompt);
    let redacted_user = secrets.redact(&user_text);

    let user_msg = if let Some(capture) = image {
        ChatMessage::user(vec![
            ContentPart::from_text(redacted_user),
            ContentPart::from_binary_base64(
                "image/png",
                base64_encode(&capture.png),
                Some("masked-viewport.png".to_string()),
            ),
        ])
    } else {
        ChatMessage::user(redacted_user)
    };
    let chat_req = ChatRequest::new(vec![ChatMessage::system(redacted_system), user_msg]);

    let _ = rustls::crypto::ring::default_provider().install_default();
    let total_budget = Duration::from_millis(timeout_ms);
    let reqwest_client = reqwest::Client::builder()
        .timeout(total_budget)
        .build()
        .map_err(|err| {
            HookError::Environment(secrets.redact(&format!(
                "could not initialize HTTP client for `{method}`: {err}"
            )))
        })?;

    let endpoint_override = resolved.endpoint.clone().map(Endpoint::from_owned);
    let auth_override = resolved.auth;
    let target_adapter = resolved.adapter;
    let resolver = ServiceTargetResolver::from_resolver_fn(move |mut target: ServiceTarget| {
        if let Some(ep) = &endpoint_override {
            target.endpoint = ep.clone();
        }
        target.auth = auth_override.clone();
        target.model = ModelIden::new(target_adapter, target.model.model_name);
        Ok(target)
    });

    let client = Client::builder()
        .with_reqwest(reqwest_client)
        .with_service_target_resolver(resolver)
        .build()
        .map_err(|err| {
            HookError::Environment(secrets.redact(&format!(
                "could not build `genai` client for `{method}`: {err}"
            )))
        })?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| {
            HookError::Environment(format!(
                "could not initialize async runtime for `{method}`: {err}"
            ))
        })?;

    let model_iden = ModelIden::new(resolved.adapter, resolved.model_name.as_str());
    let started = Instant::now();

    let strict_format = match response_format {
        StructuredFormat::JsonSpec { name, schema } => {
            ChatResponseFormat::JsonSpec(JsonSpec::new(name, schema))
        }
        StructuredFormat::JsonMode => ChatResponseFormat::JsonMode,
    };
    let strict_opts = build_chat_options(reasoning_effort.clone(), Some(strict_format));

    let first_attempt = run_with_deadline(
        &rt,
        total_budget,
        client.exec_chat(model_iden.clone(), chat_req.clone(), Some(&strict_opts)),
    );

    let chat_res = match first_attempt {
        Ok(res) => res,
        Err(AttemptError::Timeout) => {
            return Err(timeout_error(spec, method, timeout_ms, secrets));
        }
        Err(AttemptError::Genai(err)) if should_retry_without_json_spec(&err) => {
            let elapsed = started.elapsed();
            let Some(remaining) = total_budget.checked_sub(elapsed) else {
                return Err(timeout_error(spec, method, timeout_ms, secrets));
            };
            if remaining <= Duration::from_millis(50) {
                return Err(timeout_error(spec, method, timeout_ms, secrets));
            }
            let plain_opts = build_chat_options(reasoning_effort, None);
            match run_with_deadline(
                &rt,
                remaining,
                client.exec_chat(model_iden, chat_req, Some(&plain_opts)),
            ) {
                Ok(res) => res,
                Err(AttemptError::Timeout) => {
                    return Err(timeout_error(spec, method, timeout_ms, secrets));
                }
                Err(AttemptError::Genai(err2)) => {
                    return Err(map_genai_error(err2, spec, method, timeout_ms, secrets));
                }
            }
        }
        Err(AttemptError::Genai(err)) => {
            return Err(map_genai_error(err, spec, method, timeout_ms, secrets));
        }
    };

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let reported_model = chat_res.provider_model_iden.model_name.as_str().trim();
    let model = if reported_model.is_empty() {
        secrets.redact(spec.model.trim())
    } else {
        secrets.redact(reported_model)
    };

    let mut usage = chat_res.usage.clone();
    usage.compact_details();
    let usage_json = serde_json::to_value(&usage)
        .ok()
        .filter(|val| val.as_object().is_some_and(|m| !m.is_empty()))
        .map(|val| secrets.redact_json(&val));

    let trace_id = chat_res
        .response_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| secrets.redact(s));

    let base_audit = ModelAudit {
        model,
        confidence: None,
        latency_ms: elapsed_ms,
        usage: usage_json,
        trace_id,
    };

    let raw_text = chat_res.first_text().ok_or_else(|| {
        HookError::invalid_output_with_audit(
            secrets.redact(&format!(
                "model `{}` (`{method}`) returned no text content",
                spec.model
            )),
            Some(base_audit.clone()),
        )
    })?;

    let obj = parse_json_object_text(raw_text).map_err(|reason| {
        HookError::invalid_output_with_audit(
            secrets.redact(&format!(
                "model `{}` (`{method}`) did not return valid JSON object output: {reason}",
                spec.model
            )),
            Some(base_audit.clone()),
        )
    })?;

    let confidence = match extract_confidence(&obj, method) {
        Ok(conf) => conf,
        Err(HookError::InvalidOutput { message, .. }) => {
            return Err(HookError::invalid_output_with_audit(
                message,
                Some(base_audit),
            ));
        }
        Err(err) => return Err(err),
    };

    Ok((
        obj,
        ModelAudit {
            confidence,
            ..base_audit
        },
    ))
}

enum AttemptError {
    Timeout,
    Genai(genai::Error),
}

fn run_with_deadline<F>(
    rt: &tokio::runtime::Runtime,
    deadline: Duration,
    fut: F,
) -> Result<genai::chat::ChatResponse, AttemptError>
where
    F: std::future::Future<Output = genai::Result<genai::chat::ChatResponse>>,
{
    match rt.block_on(async move { tokio::time::timeout(deadline, fut).await }) {
        Ok(Ok(res)) => Ok(res),
        Ok(Err(err)) => {
            if is_timeout_error(&err) {
                Err(AttemptError::Timeout)
            } else {
                Err(AttemptError::Genai(err))
            }
        }
        Err(_) => Err(AttemptError::Timeout),
    }
}

fn is_timeout_error(err: &genai::Error) -> bool {
    matches!(
        err,
        genai::Error::WebModelCall {
            webc_error: webc::Error::Reqwest(req_err),
            ..
        } | genai::Error::WebAdapterCall {
            webc_error: webc::Error::Reqwest(req_err),
            ..
        } if req_err.is_timeout()
    )
}

fn build_chat_options(
    effort: Option<ReasoningEffort>,
    format: Option<ChatResponseFormat>,
) -> ChatOptions {
    let mut opts = ChatOptions::default().with_normalize_reasoning_content(true);
    if let Some(effort) = effort {
        opts = opts.with_reasoning_effort(effort);
    }
    if let Some(format) = format {
        opts = opts.with_response_format(format);
    }
    opts
}

fn should_retry_without_json_spec(err: &genai::Error) -> bool {
    let (status, body) = match err {
        genai::Error::WebModelCall {
            webc_error: webc::Error::ResponseFailedStatus { status, body, .. },
            ..
        }
        | genai::Error::WebAdapterCall {
            webc_error: webc::Error::ResponseFailedStatus { status, body, .. },
            ..
        } => (*status, body.as_str()),
        genai::Error::HttpError { status, body, .. } => (*status, body.as_str()),
        _ => return false,
    };
    if status != StatusCode::BAD_REQUEST && status != StatusCode::UNPROCESSABLE_ENTITY {
        return false;
    }
    let lowered = body.to_ascii_lowercase();
    lowered.contains("response_format")
        || lowered.contains("json_schema")
        || lowered.contains("json_object")
        || lowered.contains("structured")
        || lowered.contains("additionalproperties")
        || lowered.contains("response_schema")
}

fn map_genai_error(
    err: genai::Error,
    spec: &BuiltinModelSpec,
    method: &str,
    timeout_ms: u64,
    secrets: &Secrets,
) -> HookError {
    if is_timeout_error(&err) {
        return HookError::Timeout(secrets.redact(&format!(
            "model `{}` (`{method}`) did not finish within {timeout_ms} ms",
            spec.model
        )));
    }
    let detail = format_genai_error(&err);
    HookError::Environment(secrets.redact(&format!(
        "model `{}` (`{method}`) call failed: {detail}",
        spec.model
    )))
}

fn format_genai_error(err: &genai::Error) -> String {
    match err {
        genai::Error::WebModelCall {
            webc_error: webc::Error::Reqwest(req_err),
            ..
        }
        | genai::Error::WebAdapterCall {
            webc_error: webc::Error::Reqwest(req_err),
            ..
        } => {
            let mut msg = err.to_string();
            let mut cur = std::error::Error::source(req_err);
            while let Some(src) = cur {
                msg.push_str(&format!("\nCause: {src}"));
                cur = src.source();
            }
            msg
        }
        _ => err.to_string(),
    }
}

fn resolve_target(
    spec: &BuiltinModelSpec,
    secrets: &mut Secrets,
) -> Result<ResolvedTarget, HookError> {
    let mut expanded_endpoint = match &spec.endpoint {
        Some(raw) => {
            let expanded = case::expand_env(raw, secrets).map_err(|msg| {
                HookError::Environment(secrets.redact(&format!("`--endpoint`: {msg}")))
            })?;
            let parsed = validate_http_url(&expanded).map_err(HookError::Usage)?;
            Some(parsed)
        }
        None => None,
    };

    let mut adapter =
        select_adapter_kind(spec, expanded_endpoint.as_ref()).map_err(HookError::Usage)?;

    let auth = if let Some(env_name) = &spec.api_key_env {
        let env_name = env_name.trim();
        let val = read_non_empty_env(env_name).ok_or_else(|| {
            HookError::Environment(format!(
                "model API key environment variable `{env_name}` is not set or empty"
            ))
        })?;
        secrets.record(&val);
        AuthData::from_single(val)
    } else if let AdapterKind::Custom(n) = adapter {
        let key_env = format!("GENAI_{n}_API_KEY");
        if let Some(val) = read_non_empty_env(&key_env) {
            secrets.record(&val);
            AuthData::from_single(val)
        } else {
            AuthData::None
        }
    } else if let Some(default_env) = adapter.default_key_env_name() {
        if let Some(val) = read_non_empty_env(default_env) {
            secrets.record(&val);
            AuthData::from_single(val)
        } else if expanded_endpoint.is_some() || matches!(adapter, AdapterKind::Omlx) {
            AuthData::None
        } else {
            return Err(HookError::Environment(format!(
                "model adapter `{}` requires API key environment variable `{default_env}` (or pass `--api-key-env <VAR>`)",
                adapter.as_lower_str()
            )));
        }
    } else {
        AuthData::None
    };

    if let AdapterKind::Custom(n) = adapter
        && expanded_endpoint.is_none()
    {
        if let Some(env_ep) = read_non_empty_env(&format!("GENAI_{n}_ENDPOINT")) {
            expanded_endpoint = Some(validate_http_url(&env_ep).map_err(HookError::Usage)?);
        } else {
            return Err(HookError::Usage(format!(
                "custom adapter `{adapter}` requires `GENAI_{n}_ENDPOINT` or `--endpoint <URL>`"
            )));
        }
    }

    // OpenAIAdapter and CustomAdapter both reject `AuthData::None`, whereas
    // OmlxAdapter shares the identical OpenAI Chat Completions payload while
    // permitting anonymous local/custom OpenAI-compatible endpoints.
    if matches!(auth, AuthData::None)
        && matches!(adapter, AdapterKind::OpenAI | AdapterKind::Custom(_))
        && expanded_endpoint.is_some()
    {
        adapter = AdapterKind::Omlx;
    }

    let endpoint = expanded_endpoint
        .as_ref()
        .map(|url| normalize_endpoint(url, adapter));

    let raw_model = spec.model.trim();
    let (_, bare_model) = split_model_namespace(raw_model);
    let model_name = if spec.adapter.is_some() || expanded_endpoint.is_some() {
        bare_model.to_string()
    } else {
        raw_model.to_string()
    };

    Ok(ResolvedTarget {
        adapter,
        model_name,
        endpoint,
        auth,
    })
}

fn split_model_namespace(model: &str) -> (Option<&str>, &str) {
    match model.split_once("::") {
        Some((ns, name)) => (Some(ns), name),
        None => (None, model),
    }
}

fn select_adapter_kind(
    spec: &BuiltinModelSpec,
    endpoint: Option<&Url>,
) -> Result<AdapterKind, String> {
    if let Some(raw_adapter) = &spec.adapter {
        return parse_adapter_kind(raw_adapter);
    }
    let raw_model = spec.model.trim();
    let (ns, _) = split_model_namespace(raw_model);
    let inferred = AdapterKind::from_model(raw_model)
        .map_err(|err| format!("could not resolve adapter for model `{raw_model}`: {err}"))?;
    if ns.is_none()
        && inferred == AdapterKind::Ollama
        && let Some(url) = endpoint
        && is_openai_v1_path(url.path())
    {
        return Ok(AdapterKind::Omlx);
    }
    Ok(inferred)
}

fn is_openai_v1_path(path: &str) -> bool {
    let trimmed = path.trim_end_matches('/');
    trimmed.ends_with("/v1") || trimmed.ends_with("/v1/chat/completions")
}

fn parse_adapter_kind(raw: &str) -> Result<AdapterKind, String> {
    let lowered = raw.trim().to_ascii_lowercase();
    if lowered.is_empty() {
        return Err("`--model-adapter` / `--adapter` must not be empty".to_string());
    }
    AdapterKind::from_lower_str(&lowered)
        .ok_or_else(|| format!("unknown model adapter `{raw}`; {VALID_ADAPTER_HINT}"))
}

fn validate_http_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw.trim())
        .map_err(|err| format!("invalid model endpoint URL `{raw}`: {err}"))?;
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Ok(url),
        _ => Err(format!(
            "model endpoint URL `{raw}` must use `http://` or `https://` with a host"
        )),
    }
}

fn normalize_endpoint(url: &Url, adapter: AdapterKind) -> String {
    let mut normalized = url.clone();
    let path = normalized.path().to_string();
    let stripped = match adapter {
        AdapterKind::OpenAIResp => path.strip_suffix("/responses"),
        AdapterKind::Anthropic => path.strip_suffix("/messages"),
        AdapterKind::Ollama | AdapterKind::OllamaCloud => path.strip_suffix("/api/chat"),
        AdapterKind::Gemini | AdapterKind::GeminiIx => None,
        _ => path.strip_suffix("/chat/completions"),
    };
    if let Some(prefix) = stripped {
        let next = if prefix.is_empty() {
            "/".to_string()
        } else {
            format!("{prefix}/")
        };
        normalized.set_path(&next);
    } else if !path.ends_with('/') {
        let next = if path.is_empty() {
            "/".to_string()
        } else {
            format!("{path}/")
        };
        normalized.set_path(&next);
    }
    normalized.to_string()
}

fn read_non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_json_object_text(raw: &str) -> Result<Map<String, Value>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("model output was empty".to_string());
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        return Ok(map);
    }

    let unfenced = strip_markdown_fence(trimmed);
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(unfenced) {
        return Ok(map);
    }

    if let Some(slice) = extract_first_json_object(unfenced)
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(slice)
    {
        return Ok(map);
    }

    Err(format!("expected a JSON object, got `{trimmed}`"))
}

fn strip_markdown_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let after_lang = match rest.find('\n') {
        Some(idx) => &rest[idx + 1..],
        None => rest,
    };
    after_lang
        .trim_end()
        .strip_suffix("```")
        .map_or(trimmed, str::trim)
}

fn extract_first_json_object(text: &str) -> Option<&str> {
    let mut start: Option<usize> = None;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' if start.is_some() => in_string = true,
            '{' => {
                if start.is_none() {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' if start.is_some() => {
                depth -= 1;
                if depth == 0 {
                    return start.map(|s| &text[s..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_endpoint_preserves_v1_prefix_and_strips_leaf_paths() {
        let cases = [
            (
                "http://127.0.0.1:8000/v1",
                AdapterKind::Omlx,
                "http://127.0.0.1:8000/v1/",
            ),
            (
                "http://127.0.0.1:8000/v1/",
                AdapterKind::OpenAI,
                "http://127.0.0.1:8000/v1/",
            ),
            (
                "http://127.0.0.1:8000/v1/chat/completions",
                AdapterKind::Omlx,
                "http://127.0.0.1:8000/v1/",
            ),
            (
                "http://127.0.0.1:8000/v1/responses",
                AdapterKind::OpenAIResp,
                "http://127.0.0.1:8000/v1/",
            ),
            (
                "http://127.0.0.1:8000/v1/messages",
                AdapterKind::Anthropic,
                "http://127.0.0.1:8000/v1/",
            ),
            (
                "http://127.0.0.1:11434/api/chat",
                AdapterKind::Ollama,
                "http://127.0.0.1:11434/",
            ),
            (
                "https://proxy.example/openai/deployments/d1?api-version=2025-01-01",
                AdapterKind::OpenAI,
                "https://proxy.example/openai/deployments/d1/?api-version=2025-01-01",
            ),
        ];
        for (raw, adapter, expected) in cases {
            let parsed = validate_http_url(raw).expect("valid url");
            assert_eq!(normalize_endpoint(&parsed, adapter), expected, "for {raw}");
        }
    }

    #[test]
    fn select_adapter_kind_defaults_v1_endpoints_for_custom_models_to_omlx() {
        let ep = validate_http_url("http://127.0.0.1:8000/v1").expect("url");
        let spec = BuiltinModelSpec {
            model: "jev-0.2b".to_string(),
            adapter: None,
            endpoint: Some("http://127.0.0.1:8000/v1".to_string()),
            api_key_env: None,
            reasoning_effort: None,
            coord_mode: None,
        };
        assert_eq!(
            select_adapter_kind(&spec, Some(&ep)).expect("adapter"),
            AdapterKind::Omlx
        );

        let ollama_ep = validate_http_url("http://127.0.0.1:11434").expect("url");
        assert_eq!(
            select_adapter_kind(&spec, Some(&ollama_ep)).expect("adapter"),
            AdapterKind::Ollama
        );

        let explicit = BuiltinModelSpec {
            model: "custom-model".to_string(),
            adapter: Some("anthropic".to_string()),
            endpoint: Some("http://127.0.0.1:8000/v1".to_string()),
            api_key_env: None,
            reasoning_effort: None,
            coord_mode: None,
        };
        assert_eq!(
            select_adapter_kind(&explicit, Some(&ep)).expect("adapter"),
            AdapterKind::Anthropic
        );
    }

    #[test]
    fn parse_json_object_text_handles_plain_fenced_and_prose_wrapped_json() {
        let plain = parse_json_object_text(r#"{"passed":true,"rationale":"ok"}"#).expect("plain");
        assert_eq!(plain["passed"], Value::Bool(true));

        let fenced = parse_json_object_text("```json\n{\"ref\":\"e5\",\"confidence\":0.9}\n```")
            .expect("fenced");
        assert_eq!(fenced["ref"], "e5");

        let wrapped = parse_json_object_text(
            "Verdict below:\n{\"passed\":false,\"rationale\":\"saw {braces} in text\"}\nDone.",
        )
        .expect("wrapped");
        assert_eq!(wrapped["passed"], Value::Bool(false));
        assert_eq!(wrapped["rationale"], "saw {braces} in text");
    }

    #[test]
    fn validate_spec_accepts_genai_custom_adapter_and_rejects_bad_inputs() {
        let ok_spec = BuiltinModelSpec {
            model: "genai_1::jev-0.2b".to_string(),
            adapter: Some("genai_1".to_string()),
            endpoint: Some("${env:MY_ENDPOINT}".to_string()),
            api_key_env: Some("MY_KEY".to_string()),
            reasoning_effort: Some("low".to_string()),
            coord_mode: Some(CoordMode::Bbox1000),
        };
        assert!(validate_spec(&ok_spec).is_ok());

        let bad_effort = BuiltinModelSpec {
            model: "m".to_string(),
            adapter: None,
            endpoint: None,
            api_key_env: None,
            reasoning_effort: Some("turbo".to_string()),
            coord_mode: None,
        };
        assert!(validate_spec(&bad_effort).is_err());

        let bad_adapter = BuiltinModelSpec {
            model: "m".to_string(),
            adapter: Some("nonexistent_protocol".to_string()),
            endpoint: None,
            api_key_env: None,
            reasoning_effort: None,
            coord_mode: None,
        };
        assert!(validate_spec(&bad_adapter).is_err());

        let bad_url = BuiltinModelSpec {
            model: "m".to_string(),
            adapter: None,
            endpoint: Some("ftp://127.0.0.1/v1".to_string()),
            api_key_env: None,
            reasoning_effort: None,
            coord_mode: None,
        };
        assert!(validate_spec(&bad_url).is_err());

        let bad_env = BuiltinModelSpec {
            model: "m".to_string(),
            adapter: None,
            endpoint: None,
            api_key_env: Some("KEY=literal".to_string()),
            reasoning_effort: None,
            coord_mode: None,
        };
        assert!(validate_spec(&bad_env).is_err());
    }

    #[test]
    fn act_step_system_prompt_documents_browser_wait_and_async_modal_conventions() {
        let default_extras = ActStepExtras::default();
        let prompt =
            build_act_step_system_prompt("browser", true, "visual hint", "", &default_extras);
        assert!(prompt.contains("browser.wait"));
        assert!(prompt.contains("\"timeout_ms\":5000"));
        assert!(prompt.contains("never `\"timeout\"`"));
        assert!(prompt.contains("{\"role\":\"option\",\"nth\":0}"));
        assert!(prompt.contains("focused"));
        assert!(prompt.contains("footer"));
        assert!(prompt.contains("always prefer `kind:\"step\"`"));
        assert!(prompt.contains("controls missing from `snapshot`"));
        assert!(prompt.contains("solid black"));
        assert!(prompt.contains("appends text"));
        assert!(prompt.contains("Never re-type"));
        assert!(prompt.contains("native `<select>` / `combobox`"));
        assert!(prompt.contains(
            "{\"kind\":\"step\",\"use\":\"browser.select\",\"with\":{\"ref\":\"eN\",\"label\":\"...\"}}"
        ));
        assert!(prompt.contains("never `\"browser.select\"`"));
        assert!(prompt.contains("static DOM `hint`"));
        assert!(prompt.contains("<input type=\"date\">"));
        assert!(prompt.contains("history[].result"));
        assert!(prompt.contains("browser.hover"));
        assert!(prompt.contains("canvas/SVG/grid"));
        assert!(prompt.contains("Escape"));
        assert!(!prompt.contains("\"clear\""));

        let android_prompt =
            build_act_step_system_prompt("android", true, "visual hint", "", &default_extras);
        assert!(android_prompt.contains("android.tap_on"));
        assert!(android_prompt.contains("android.swipe"));
        assert!(android_prompt.contains("android.input_text"));
        assert!(android_prompt.contains("locate_type"));

        let desktop_prompt =
            build_act_step_system_prompt("desktop", true, "visual hint", "", &default_extras);
        assert!(desktop_prompt.contains("desktop.click"));
        assert!(desktop_prompt.contains("desktop.type"));
        assert!(desktop_prompt.contains("desktop.press"));
        assert!(desktop_prompt.contains("desktop.wait"));
        assert!(desktop_prompt.contains("desktop.read"));
        assert!(desktop_prompt.contains("automation_id"));
        assert!(!desktop_prompt.contains("browser.click"));
        assert!(!desktop_prompt.contains("url_contains"));

        let constraints = vec!["Save file as /tmp/out.csv".to_string()];
        let hybrid_extras = ActStepExtras {
            hybrid: true,
            constraints: &constraints,
            compacted_summary: Some("Compacted 10 earlier turn(s)"),
            compacted_steps_count: 10,
            verify_before_done: true,
            mask_inputs: false,
            allow_unmasked: true,
            roi_zoom: true,
        };
        let hybrid_prompt =
            build_act_step_system_prompt("hybrid", true, "visual hint", "", &hybrid_extras);
        assert!(hybrid_prompt.contains("shell.exec"));
        assert!(hybrid_prompt.contains("cli.run"));
        assert!(hybrid_prompt.contains("browser.*"));
        assert!(hybrid_prompt.contains("desktop.*"));
        assert!(hybrid_prompt.contains("\"actions\""));
        assert!(hybrid_prompt.contains("Pinned constraints"));
        assert!(hybrid_prompt.contains("Compacted history"));
        assert!(hybrid_prompt.contains("Verification gate"));
        assert!(hybrid_prompt.contains("ROI zoom"));
        assert!(hybrid_prompt.contains("allow_unmasked"));

        let stage1_refusal = build_locate_refusal_clause(false);
        assert!(stage1_refusal.contains("genuinely absent from the screenshot"));
        assert!(!stage1_refusal.contains("Stage 1"));
        let stage2_refusal = build_locate_refusal_clause(true);
        assert!(stage2_refusal.contains("already verified in Stage 1"));
        assert!(stage2_refusal.contains("do NOT refuse merely because outer page context"));

        let modes = [
            CoordMode::Bbox1000,
            CoordMode::Norm1000,
            CoordMode::Norm1,
            CoordMode::BboxPixels,
            CoordMode::Pixels,
            CoordMode::Auto,
        ];
        for mode in modes {
            for has_som in [false, true] {
                let (stage1_prompt, _) =
                    build_locate_prompt_and_format(mode, 900, 480, has_som, false, None);
                assert!(
                    stage1_prompt.contains("genuinely absent from the screenshot"),
                    "stage1 missing full-frame refusal clause for {mode:?} (som={has_som}): {stage1_prompt}"
                );
                assert!(
                    !stage1_prompt.contains("already verified in Stage 1"),
                    "stage1 must not emit stage-2 refusal clause for {mode:?} (som={has_som}): {stage1_prompt}"
                );

                let (stage2_prompt, _) =
                    build_locate_prompt_and_format(mode, 900, 480, has_som, true, None);
                assert!(
                    stage2_prompt.contains("already verified in Stage 1"),
                    "stage2 missing crop refusal clause for {mode:?} (som={has_som}): {stage2_prompt}"
                );
                assert!(
                    stage2_prompt.contains("do NOT refuse merely because outer page context"),
                    "stage2 missing outer-context guidance for {mode:?} (som={has_som}): {stage2_prompt}"
                );
            }
        }
    }
}
