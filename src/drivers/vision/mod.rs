//! Shared local zero-token vision (ZNCC template matching) and cross-platform
//! local OCR primitives reused by `desktop.*`, `browser.*`, and `android.*`.
//!
//! Uses only the pure-Rust `png` crate and platform-native OCR engines (Windows
//! WinRT `Windows.Media.Ocr`, macOS Apple Vision via `osascript`, or `tesseract`
//! CLI) with zero model tokens, zero external network calls, and `#![forbid(unsafe_code)]`.

pub mod ocr;
pub mod som;
pub mod template;

use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::paths;
use crate::core::registry::StepError;

pub use self::ocr::{
    OcrBox, OcrDocument, OcrLine, OcrMatch, OcrWord, match_ocr_document, probe_local_ocr,
    recognize_rgba,
};
pub use self::som::{MAX_SOM_MARKS, extract_desktop_som_marks, render_som_overlays};
pub use self::template::{
    ImageMatch, RgbaImage, TemplateMatchResult, crop_rgba, decode_png, encode_png, encode_png_fast,
    match_template_rgba, png_dimensions, prepare_vlm_overview_png, resize_rgba_bilinear,
};

/// Default minimum ZNCC similarity score for `image:` template matching.
pub const DEFAULT_IMAGE_THRESHOLD: f64 = 0.85;
/// Maximum number of explicit scales accepted by `image.scales`.
pub const MAX_IMAGE_SCALES: usize = 16;

/// Rectangular search region (ROI) in surface-relative coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct VisionRegion {
    /// Left edge of the search region.
    #[schemars(extend("minimum" = 0))]
    pub x: u32,
    /// Top edge of the search region.
    #[schemars(extend("minimum" = 0))]
    pub y: u32,
    /// Width of the search region (at least 1).
    #[schemars(extend("minimum" = 1))]
    pub width: u32,
    /// Height of the search region (at least 1).
    #[schemars(extend("minimum" = 1))]
    pub height: u32,
}

/// Offset relative to the center of a matched image template or OCR text box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct VisionOffset {
    /// Horizontal offset (positive moves right, negative moves left).
    #[serde(default)]
    pub x: i32,
    /// Vertical offset (positive moves down, negative moves up).
    #[serde(default)]
    pub y: i32,
}

fn default_image_threshold() -> f64 {
    DEFAULT_IMAGE_THRESHOLD
}

/// Local zero-token PNG template anchor locator for custom-drawn or `<canvas>` surfaces.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct ImageLocator {
    /// Path to a PNG template image; relative paths resolve against the case directory.
    #[schemars(extend("minLength" = 1))]
    pub path: String,
    /// Minimum ZNCC similarity score in `(0.0, 1.0]`. Defaults to `0.85`.
    #[schemars(extend("exclusiveMinimum" = 0.0, "maximum" = 1.0))]
    #[serde(default = "default_image_threshold")]
    pub threshold: f64,
    /// Optional search region (ROI) to narrow template search.
    #[serde(default)]
    pub region: Option<VisionRegion>,
    /// Optional offset from the matched template center.
    #[serde(default)]
    pub offset: Option<VisionOffset>,
    /// Optional template scales to search (for example `[0.8, 1.0, 1.25]`). Defaults to `[1.0]`.
    #[serde(default)]
    pub scales: Option<Vec<f64>>,
    /// Zero-based match index ordered by similarity score descending (ties broken top-to-bottom, left-to-right).
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    pub nth: Option<usize>,
}

/// Local zero-token OCR text locator for surfaces lacking DOM or accessibility text nodes.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct OcrLocator {
    /// Text to locate (case-insensitive substring match by default; optional in `*.read` to extract all text).
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    pub text: Option<String>,
    /// Require an exact normalized text match instead of substring match. Defaults to false.
    #[serde(default)]
    pub exact: bool,
    /// Optional language tag (BCP-47 such as `zh-Hans-CN`/`en-US`, or Tesseract code such as `chi_sim+eng`).
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    pub lang: Option<String>,
    /// Optional search region (ROI) to crop before running OCR.
    #[serde(default)]
    pub region: Option<VisionRegion>,
    /// Optional offset from the matched text box center.
    #[serde(default)]
    pub offset: Option<VisionOffset>,
    /// Zero-based match index in reading order (top-to-bottom, left-to-right). Defaults to `0`.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    pub nth: Option<usize>,
}

/// Validates a non-empty rectangular search region.
pub fn validate_region(field: &str, region: &VisionRegion) -> Result<(), String> {
    if region.width == 0 || region.height == 0 {
        return Err(format!(
            "invalid arguments: `{field}.width` and `{field}.height` must be at least 1"
        ));
    }
    Ok(())
}

/// Validates an [`ImageLocator`] argument object.
pub fn validate_image_locator(image: &ImageLocator) -> Result<(), String> {
    if image.path.trim().is_empty() {
        return Err("invalid arguments: `image.path` must not be empty".to_string());
    }
    if !image.threshold.is_finite() || image.threshold <= 0.0 || image.threshold > 1.0 {
        return Err(
            "invalid arguments: `image.threshold` must be a finite number in (0.0, 1.0]"
                .to_string(),
        );
    }
    if let Some(region) = &image.region {
        validate_region("image.region", region)?;
    }
    if let Some(scales) = &image.scales {
        if scales.is_empty() {
            return Err("invalid arguments: `image.scales` must not be empty".to_string());
        }
        if scales.len() > MAX_IMAGE_SCALES {
            return Err(format!(
                "invalid arguments: `image.scales` may specify at most {MAX_IMAGE_SCALES} scales"
            ));
        }
        for &s in scales {
            if !s.is_finite() || !(0.25..=4.0).contains(&s) {
                return Err(format!(
                    "invalid arguments: `image.scales` entry `{s}` must be finite and within [0.25, 4.0]"
                ));
            }
        }
    }
    Ok(())
}

/// Validates an [`OcrLocator`] argument object.
pub fn validate_ocr_locator(ocr: &OcrLocator, require_text: bool) -> Result<(), String> {
    if let Some(text) = &ocr.text
        && text.trim().is_empty()
    {
        return Err("invalid arguments: `ocr.text` must not be empty".to_string());
    }
    if let Some(lang) = &ocr.lang
        && lang.trim().is_empty()
    {
        return Err("invalid arguments: `ocr.lang` must not be empty".to_string());
    }
    if require_text && ocr.text.is_none() {
        return Err("invalid arguments: `ocr.text` is required".to_string());
    }
    if let Some(region) = &ocr.region {
        validate_region("ocr.region", region)?;
    }
    Ok(())
}

/// Self-contained JSON Schema for `VisionRegion` (no external `$defs`).
pub fn region_schema_value() -> Value {
    json!({
        "description": "Optional rectangular search region (ROI) to narrow visual search.",
        "type": "object",
        "additionalProperties": false,
        "required": ["x", "y", "width", "height"],
        "properties": {
            "x": { "type": "integer", "minimum": 0 },
            "y": { "type": "integer", "minimum": 0 },
            "width": { "type": "integer", "minimum": 1 },
            "height": { "type": "integer", "minimum": 1 }
        }
    })
}

/// Self-contained JSON Schema for `VisionOffset` (no external `$defs`).
pub fn offset_schema_value() -> Value {
    json!({
        "description": "Optional offset relative to the center of the matched visual target.",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "x": { "type": "integer", "default": 0 },
            "y": { "type": "integer", "default": 0 }
        }
    })
}

/// Self-contained JSON Schema for [`ImageLocator`] (no external `$defs`).
pub fn image_locator_schema() -> Value {
    json!({
        "description": "Local zero-token PNG template anchor locator for custom-drawn or `<canvas>` surfaces.",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "minLength": 1,
                "description": "Path to a PNG template image; relative paths resolve against the case directory."
            },
            "threshold": {
                "type": "number",
                "exclusiveMinimum": 0.0,
                "maximum": 1.0,
                "default": DEFAULT_IMAGE_THRESHOLD,
                "description": "Minimum ZNCC similarity score in (0.0, 1.0]. Defaults to 0.85."
            },
            "region": region_schema_value(),
            "offset": offset_schema_value(),
            "scales": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_IMAGE_SCALES,
                "items": {
                    "type": "number",
                    "minimum": 0.25,
                    "maximum": 4.0
                },
                "description": "Optional template scales to search (for example [0.8, 1.0, 1.25])."
            },
            "nth": {
                "type": "integer",
                "minimum": 0,
                "description": "Zero-based match index ordered by similarity score descending."
            }
        }
    })
}

/// Self-contained JSON Schema for [`OcrLocator`] (no external `$defs`).
pub fn ocr_locator_schema(require_text: bool) -> Value {
    let mut schema = json!({
        "description": "Local zero-token OCR text locator for custom-drawn or `<canvas>` surfaces lacking semantic text nodes.",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "text": {
                "type": "string",
                "minLength": 1,
                "description": "Text to locate (case-insensitive substring match by default; optional in read steps to extract all visible text)."
            },
            "exact": {
                "type": "boolean",
                "default": false,
                "description": "Require an exact normalized text match instead of substring match."
            },
            "lang": {
                "type": "string",
                "minLength": 1,
                "description": "Optional language tag (BCP-47 such as `zh-Hans-CN`/`en-US`, or Tesseract code such as `chi_sim+eng`)."
            },
            "region": region_schema_value(),
            "offset": offset_schema_value(),
            "nth": {
                "type": "integer",
                "minimum": 0,
                "description": "Zero-based match index in reading order (top-to-bottom, left-to-right)."
            }
        }
    });
    if require_text && let Value::Object(map) = &mut schema {
        map.insert("required".to_string(), json!(["text"]));
    }
    schema
}

/// Loads and decodes a PNG template image from disk.
pub fn load_template_image(path: &Path) -> Result<RgbaImage, StepError> {
    let bytes = std::fs::read(path).map_err(|err| {
        StepError::Execution(format!(
            "failed to read image template `{}`: {err}",
            paths::display(path)
        ))
    })?;
    decode_png(&bytes).map_err(|err| {
        StepError::Execution(format!(
            "invalid PNG image template `{}`: {err}",
            paths::display(path)
        ))
    })
}

/// Scales a logical ROI region into physical screenshot pixel coordinates,
/// clamped to the captured image dimensions.
pub fn scale_region_to_pixels(
    region: VisionRegion,
    scale_x: f64,
    scale_y: f64,
    img_width: u32,
    img_height: u32,
) -> VisionRegion {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let x =
        ((f64::from(region.x) * scale_x).round().max(0.0) as u32).min(img_width.saturating_sub(1));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let y =
        ((f64::from(region.y) * scale_y).round().max(0.0) as u32).min(img_height.saturating_sub(1));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let w = ((f64::from(region.width) * scale_x).round().max(1.0) as u32)
        .min(img_width.saturating_sub(x).max(1));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let h = ((f64::from(region.height) * scale_y).round().max(1.0) as u32)
        .min(img_height.saturating_sub(y).max(1));
    VisionRegion {
        x,
        y,
        width: w,
        height: h,
    }
}

/// Compact diagnostic preview of recognized OCR text.
pub fn summarize_ocr_preview(text: &str) -> String {
    let compact: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    if compact.is_empty() {
        "<empty>".to_string()
    } else {
        format!("\"{compact}\"")
    }
}

/// Formats a matched template result into the standard JSON payload.
pub fn image_match_json(path: &str, m: &ImageMatch, match_count: usize) -> Value {
    json!({
        "path": path,
        "score": m.score,
        "scale": m.scale,
        "bounds": {
            "x": m.x,
            "y": m.y,
            "width": m.width,
            "height": m.height,
        },
        "center": {
            "x": m.x + m.width / 2,
            "y": m.y + m.height / 2,
        },
        "match_count": match_count,
    })
}

/// Formats a matched OCR text span into the standard JSON payload.
pub fn ocr_match_json(engine: &str, m: &OcrMatch, match_count: usize) -> Value {
    let mut obj = json!({
        "engine": engine,
        "text": m.text,
        "bounds": m.bounds,
        "center": {
            "x": m.bounds.x + m.bounds.width / 2,
            "y": m.bounds.y + m.bounds.height / 2,
        },
        "match_count": match_count,
    });
    if let Some(conf) = m.confidence {
        obj["confidence"] = json!(conf);
    }
    obj
}
