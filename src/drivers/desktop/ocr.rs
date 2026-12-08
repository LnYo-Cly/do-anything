//! Local zero-token OCR engine abstraction and text-box matching for `desktop.*`.
//!
//! Engine selection by platform (zero model tokens, no external network calls):
//! - Windows: native WinRT `Windows.Media.Ocr` (`windows` crate, safe Rust, zero
//!   external binaries) with automatic fallback to `tesseract` CLI if no Windows
//!   OCR language pack is installed.
//! - macOS: native Apple Vision (`VNRecognizeTextRequest` via built-in
//!   `/usr/bin/osascript -l JavaScript`) with fallback to `tesseract` CLI.
//! - Linux and other targets: `tesseract` CLI (`tesseract stdin stdout --psm 6 tsv`).

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};

use serde::Serialize;

use crate::core::registry::StepError;

use super::DesktopRegion;
use super::vision::{RgbaImage, crop_rgba, encode_png};

/// Axis-aligned bounding rectangle in window-relative pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OcrBox {
    /// Left edge in pixels.
    pub x: u32,
    /// Top edge in pixels.
    pub y: u32,
    /// Box width in pixels.
    pub width: u32,
    /// Box height in pixels.
    pub height: u32,
}

/// Single recognized OCR word/token with bounding box.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OcrWord {
    /// Recognized token text.
    pub text: String,
    /// Token bounding box in pixels.
    pub bounds: OcrBox,
    /// Optional confidence score in `[0.0, 1.0]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

/// Single recognized OCR line composed of one or more words.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OcrLine {
    /// Normalized line text (CJK inter-character spaces removed, Latin spaces preserved).
    pub text: String,
    /// Union bounding box covering the line in pixels.
    pub bounds: OcrBox,
    /// Constituent words in left-to-right order.
    pub words: Vec<OcrWord>,
}

/// Probes local zero-token OCR engine availability without executing a full OCR pass.
pub(crate) fn probe_local_ocr() -> (bool, String) {
    #[cfg(windows)]
    {
        use windows::Media::Ocr::OcrEngine;
        if OcrEngine::TryCreateFromUserProfileLanguages().is_ok() {
            let langs = available_windows_ocr_languages();
            return (
                true,
                format!("Windows native WinRT OCR available (languages: [{langs}])"),
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/usr/bin/osascript").is_file() {
            return (
                true,
                "macOS Apple Vision OCR available via /usr/bin/osascript".to_string(),
            );
        }
    }
    match Command::new("tesseract").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let first = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("tesseract")
                .trim()
                .to_string();
            (true, format!("tesseract CLI available ({first})"))
        }
        _ => (
            false,
            "no local OCR engine detected (install Windows OCR language pack, macOS Vision, or `tesseract` on PATH)".to_string(),
        ),
    }
}

/// Full OCR extraction result for a captured window or cropped ROI.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OcrDocument {
    /// Name of the local OCR engine used (for example `windows.media.ocr`, `apple.vision`, `tesseract`).
    pub engine: String,
    /// Joined multi-line recognized text.
    pub text: String,
    /// Recognized lines sorted in reading order (top-to-bottom, left-to-right).
    pub lines: Vec<OcrLine>,
}

/// Matched OCR text span with its tight window-relative bounding box.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OcrMatch {
    /// Matched text span (normalized).
    pub text: String,
    /// Tight window-relative bounding box of the matched span.
    pub bounds: OcrBox,
    /// Optional confidence score in `[0.0, 1.0]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

/// Runs local OCR on `scene` (optionally cropped to `region`) and returns window-relative boxes.
pub fn recognize_rgba(
    scene: &RgbaImage,
    region: Option<DesktopRegion>,
    lang: Option<&str>,
) -> Result<OcrDocument, StepError> {
    let (cropped, origin_x, origin_y) = match region {
        Some(roi) => crop_rgba(scene, roi).map_err(StepError::Execution)?,
        None => (scene.clone(), 0, 0),
    };

    let mut doc = recognize_cropped(&cropped, lang)?;
    offset_document(&mut doc, origin_x, origin_y);
    Ok(doc)
}

fn offset_document(doc: &mut OcrDocument, dx: u32, dy: u32) {
    if dx == 0 && dy == 0 {
        return;
    }
    for line in &mut doc.lines {
        line.bounds.x = line.bounds.x.saturating_add(dx);
        line.bounds.y = line.bounds.y.saturating_add(dy);
        for word in &mut line.words {
            word.bounds.x = word.bounds.x.saturating_add(dx);
            word.bounds.y = word.bounds.y.saturating_add(dy);
        }
    }
}

fn recognize_cropped(image: &RgbaImage, lang: Option<&str>) -> Result<OcrDocument, StepError> {
    #[cfg(windows)]
    {
        match recognize_windows_ocr(image, lang) {
            Ok(doc) => Ok(doc),
            Err(win_err) => {
                // Fall back to `tesseract` CLI if available (for example on stripped Windows Server images).
                if let Ok(doc) = recognize_tesseract(image, lang) {
                    return Ok(doc);
                }
                Err(win_err)
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        match recognize_macos_vision(image, lang) {
            Ok(doc) => Ok(doc),
            Err(mac_err) => {
                if let Ok(doc) = recognize_tesseract(image, lang) {
                    return Ok(doc);
                }
                Err(mac_err)
            }
        }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        recognize_tesseract(image, lang)
    }
}

/// Finds all matches of `query` in `doc` ordered top-to-bottom, left-to-right.
pub fn match_ocr_document(doc: &OcrDocument, query: &str, exact: bool) -> Vec<OcrMatch> {
    let needle = normalize_cjk_spaces(query).to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    for line in &doc.lines {
        match_in_line(line, &needle, exact, &mut matches);
    }
    matches
}

fn span_matches_needle(span: &[OcrWord], needle: &str, exact: bool) -> Option<String> {
    let joined = join_word_texts(span);
    let lower = joined.to_lowercase();
    let direct_hit = if exact {
        lower == needle
    } else {
        lower.contains(needle)
    };
    if direct_hit {
        return Some(joined);
    }
    // In non-exact mode, Windows OCR occasionally splits a single tight Latin word
    // across a tiny sub-character gap (for example `Submi` + `t` with a 3px gap).
    // Bridge only fragments whose inter-word gap is at most 1/3 of glyph height.
    if !exact && span.len() > 1 && !needle.chars().any(char::is_whitespace) {
        let tightly_adjacent = span.windows(2).all(|pair| {
            let prev_right = pair[0].bounds.x.saturating_add(pair[0].bounds.width);
            let gap = pair[1].bounds.x.saturating_sub(prev_right);
            let max_gap = (pair[0].bounds.height.max(pair[1].bounds.height) / 3).max(2);
            gap <= max_gap
        });
        if tightly_adjacent {
            let compact: String = span.iter().map(|w| w.text.trim()).collect();
            if compact.to_lowercase().contains(needle) {
                return Some(compact);
            }
        }
    }
    None
}

fn match_in_line(line: &OcrLine, needle: &str, exact: bool, out: &mut Vec<OcrMatch>) {
    if line.words.is_empty() {
        let norm = normalize_cjk_spaces(&line.text);
        let lower = norm.to_lowercase();
        let matched = if exact {
            lower == needle
        } else {
            lower.contains(needle)
        };
        if matched {
            let bounds = if exact {
                line.bounds
            } else {
                proportional_sub_box(line.bounds, &lower, needle)
            };
            out.push(OcrMatch {
                text: norm,
                bounds,
                confidence: None,
            });
        }
        return;
    }

    let mut cursor = 0usize;
    let total_words = line.words.len();
    while cursor < total_words {
        // Try shortest contiguous span starting at `cursor` that satisfies the match.
        let mut matched_end: Option<(usize, String)> = None;
        for end in cursor..total_words {
            if let Some(hit_text) = span_matches_needle(&line.words[cursor..=end], needle, exact) {
                matched_end = Some((end, hit_text));
                break;
            }
            if exact {
                let joined_len = join_word_texts(&line.words[cursor..=end]).len();
                if joined_len > needle.len() {
                    break;
                }
            }
        }

        if let Some((end, mut tight_text)) = matched_end {
            // Shrink from the left so the span is tight (no leading unrelated words).
            let mut start = cursor;
            while start < end {
                if let Some(shorter) =
                    span_matches_needle(&line.words[start + 1..=end], needle, exact)
                {
                    start += 1;
                    tight_text = shorter;
                } else {
                    break;
                }
            }
            let span = &line.words[start..=end];
            let mut bounds = union_word_boxes(span);
            if !exact && span.len() == 1 {
                let lower = tight_text.to_lowercase();
                if lower != needle {
                    bounds = proportional_sub_box(bounds, &lower, needle);
                }
            }
            let conf = average_confidence(span);
            out.push(OcrMatch {
                text: tight_text,
                bounds,
                confidence: conf,
            });
            cursor = end + 1;
        } else {
            cursor += 1;
        }
    }
}

fn proportional_sub_box(outer: OcrBox, haystack_lower: &str, needle_lower: &str) -> OcrBox {
    let Some(byte_idx) = haystack_lower.find(needle_lower) else {
        return outer;
    };
    let total_chars = haystack_lower.chars().count();
    let start_chars = haystack_lower[..byte_idx].chars().count();
    let match_chars = needle_lower.chars().count();
    if total_chars == 0 || match_chars == 0 || match_chars >= total_chars {
        return outer;
    }
    let dx =
        ((f64::from(outer.width) * (start_chars as f64)) / (total_chars as f64)).floor() as u32;
    let w = ((f64::from(outer.width) * (match_chars as f64)) / (total_chars as f64))
        .ceil()
        .max(1.0) as u32;
    let clamped_w = w.min(outer.width.saturating_sub(dx)).max(1);
    OcrBox {
        x: outer.x.saturating_add(dx),
        y: outer.y,
        width: clamped_w,
        height: outer.height,
    }
}

fn average_confidence(words: &[OcrWord]) -> Option<f64> {
    let mut sum = 0.0_f64;
    let mut count = 0usize;
    for w in words {
        if let Some(c) = w.confidence {
            sum += c;
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(sum / (count as f64))
    }
}

fn union_word_boxes(words: &[OcrWord]) -> OcrBox {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for w in words {
        min_x = min_x.min(w.bounds.x);
        min_y = min_y.min(w.bounds.y);
        max_x = max_x.max(w.bounds.x.saturating_add(w.bounds.width));
        max_y = max_y.max(w.bounds.y.saturating_add(w.bounds.height));
    }
    if min_x == u32::MAX {
        return OcrBox {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    }
    OcrBox {
        x: min_x,
        y: min_y,
        width: max_x.saturating_sub(min_x),
        height: max_y.saturating_sub(min_y),
    }
}

fn join_word_texts(words: &[OcrWord]) -> String {
    let mut joined = String::new();
    for w in words {
        let part = w.text.trim();
        if part.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            let prev_cjk = joined.chars().next_back().is_some_and(is_cjk_char);
            let next_cjk = part.chars().next().is_some_and(is_cjk_char);
            if !(prev_cjk && next_cjk) {
                joined.push(' ');
            }
        }
        joined.push_str(part);
    }
    normalize_cjk_spaces(&joined)
}

/// Normalizes whitespace and strips spurious spaces between CJK characters (as emitted by Windows OCR).
pub(crate) fn normalize_cjk_spaces(input: &str) -> String {
    let chars: Vec<char> = input.trim().chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if !out.is_empty() && i < chars.len() {
                let prev_cjk = out.chars().next_back().is_some_and(is_cjk_char);
                let next_cjk = is_cjk_char(chars[i]);
                if !(prev_cjk && next_cjk) {
                    out.push(' ');
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x303F // CJK Symbols and Punctuation
        | 0x3040..=0x30FF // Hiragana & Katakana
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF // Fullwidth Forms
    )
}

fn finalize_lines(mut lines: Vec<OcrLine>, engine: &str) -> OcrDocument {
    for line in &mut lines {
        line.words.sort_by(|a, b| {
            a.bounds
                .x
                .cmp(&b.bounds.x)
                .then(a.bounds.y.cmp(&b.bounds.y))
        });
    }
    lines.sort_by(|a, b| {
        a.bounds
            .y
            .cmp(&b.bounds.y)
            .then(a.bounds.x.cmp(&b.bounds.x))
    });
    let text = lines
        .iter()
        .map(|l| l.text.as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    OcrDocument {
        engine: engine.to_string(),
        text,
        lines,
    }
}

/// Parses `tesseract stdin stdout tsv` output into structured [`OcrDocument`] lines and words.
pub(crate) fn parse_tesseract_tsv(tsv: &str) -> OcrDocument {
    let mut grouped: BTreeMap<(u32, u32, u32, u32), Vec<OcrWord>> = BTreeMap::new();
    for (idx, raw_line) in tsv.lines().enumerate() {
        if idx == 0 && raw_line.starts_with("level\t") {
            continue;
        }
        let cols: Vec<&str> = raw_line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let Ok(level) = cols[0].trim().parse::<u32>() else {
            continue;
        };
        // Level 5 is word level in Tesseract TSV.
        if level != 5 {
            continue;
        }
        let text = cols[11..].join("\t");
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(page) = cols[1].trim().parse::<u32>() else {
            continue;
        };
        let Ok(block) = cols[2].trim().parse::<u32>() else {
            continue;
        };
        let Ok(par) = cols[3].trim().parse::<u32>() else {
            continue;
        };
        let Ok(line) = cols[4].trim().parse::<u32>() else {
            continue;
        };
        let Ok(left) = cols[6].trim().parse::<i32>() else {
            continue;
        };
        let Ok(top) = cols[7].trim().parse::<i32>() else {
            continue;
        };
        let Ok(width) = cols[8].trim().parse::<i32>() else {
            continue;
        };
        let Ok(height) = cols[9].trim().parse::<i32>() else {
            continue;
        };
        let conf = cols[10]
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|c| *c >= 0.0)
            .map(|c| (c / 100.0).clamp(0.0, 1.0));
        if width <= 0 || height <= 0 {
            continue;
        }
        grouped
            .entry((page, block, par, line))
            .or_default()
            .push(OcrWord {
                text: trimmed.to_string(),
                bounds: OcrBox {
                    x: left.max(0) as u32,
                    y: top.max(0) as u32,
                    width: width as u32,
                    height: height as u32,
                },
                confidence: conf,
            });
    }

    let mut lines = Vec::new();
    for (_, mut words) in grouped {
        words.sort_by(|a, b| {
            a.bounds
                .x
                .cmp(&b.bounds.x)
                .then(a.bounds.y.cmp(&b.bounds.y))
        });
        let text = join_word_texts(&words);
        if text.is_empty() {
            continue;
        }
        let bounds = union_word_boxes(&words);
        lines.push(OcrLine {
            text,
            bounds,
            words,
        });
    }

    finalize_lines(lines, "tesseract")
}

fn recognize_tesseract(image: &RgbaImage, lang: Option<&str>) -> Result<OcrDocument, StepError> {
    let png_bytes = encode_png(image).map_err(StepError::Execution)?;
    let mut cmd = Command::new("tesseract");
    cmd.arg("stdin")
        .arg("stdout")
        .arg("--psm")
        .arg("6")
        .arg("tsv")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(l) = lang {
        let mapped = map_lang_for_tesseract(l);
        cmd.arg("-l").arg(mapped);
    }

    let mut child = cmd.spawn().map_err(|err| {
        StepError::Environment(format!(
            "local OCR requires `tesseract` on PATH (for example `sudo apt install tesseract-ocr` or `brew install tesseract`): {err}"
        ))
    })?;

    let stdin = child.stdin.take();
    let output = std::thread::scope(|s| {
        let writer = s.spawn(move || {
            if let Some(mut pipe) = stdin {
                let _ = pipe.write_all(&png_bytes);
            }
        });
        let out = child.wait_with_output();
        let _ = writer.join();
        out
    })
    .map_err(|err| StepError::Execution(format!("failed waiting for tesseract OCR: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(StepError::Execution(format!(
            "tesseract OCR exited with status {}: {stderr}",
            output.status
        )));
    }
    let tsv = String::from_utf8_lossy(&output.stdout);
    Ok(parse_tesseract_tsv(&tsv))
}

fn map_lang_for_tesseract(lang: &str) -> String {
    let trimmed = lang.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "zh-cn" | "zh-hans" | "zh-hans-cn" | "zh" => "chi_sim+eng".to_string(),
        "zh-tw" | "zh-hant" | "zh-hant-tw" | "zh-hk" => "chi_tra+eng".to_string(),
        "en-us" | "en-gb" | "en" => "eng".to_string(),
        "ja" | "ja-jp" => "jpn+eng".to_string(),
        "ko" | "ko-kr" => "kor+eng".to_string(),
        _ => trimmed.to_string(),
    }
}

#[cfg(windows)]
fn recognize_windows_ocr(image: &RgbaImage, lang: Option<&str>) -> Result<OcrDocument, StepError> {
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;
    use windows::core::HSTRING;

    let engine = if let Some(tag) = lang {
        let bcp47 = normalize_bcp47_for_windows(tag);
        let language = Language::CreateLanguage(&HSTRING::from(bcp47.as_str())).map_err(|err| {
            StepError::InvalidArguments(format!("invalid OCR `lang` `{tag}`: {err}"))
        })?;
        OcrEngine::TryCreateFromLanguage(&language).map_err(|err| {
            let avail = available_windows_ocr_languages();
            StepError::Environment(format!(
                "Windows OCR language `{bcp47}` is unavailable ({err}); installed languages: [{avail}]"
            ))
        })?
    } else {
        OcrEngine::TryCreateFromUserProfileLanguages().map_err(|err| {
            let avail = available_windows_ocr_languages();
            StepError::Environment(format!(
                "Windows native OCR could not initialize from user profile languages ({err}); installed languages: [{avail}]. Install a Windows language OCR pack or `tesseract`."
            ))
        })?
    };

    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).max(256);
    // Windows.Media.Ocr works best when character heights are ~20-35px.
    // Crisp bicubic upscaling (3x for compact windows, 2x for medium windows,
    // bounded by MaxImageDimension) lifts small 8-10pt Win32/WinForms UI fonts
    // into that sweet spot without blurry bilinear halos.
    let (work_img, coord_scale) = if image.width > max_dim || image.height > max_dim {
        let ratio = (f64::from(max_dim) / f64::from(image.width.max(image.height))).min(1.0);
        let scaled = scale_rgba_bicubic(image, ratio);
        (scaled, 1.0 / ratio)
    } else if image.width.saturating_mul(3) <= max_dim && image.height.saturating_mul(3) <= max_dim
    {
        let scaled = scale_rgba_bicubic(image, 3.0);
        (scaled, 1.0 / 3.0)
    } else if image.width.saturating_mul(2) <= max_dim && image.height.saturating_mul(2) <= max_dim
    {
        let scaled = scale_rgba_bicubic(image, 2.0);
        (scaled, 0.5)
    } else {
        (image.clone(), 1.0)
    };

    // Convert RGBA8 to premultiplied BGRA8 in memory without touching disk.
    let pixel_count = (work_img.width as usize) * (work_img.height as usize);
    let mut bgra = Vec::with_capacity(pixel_count * 4);
    for px in work_img.rgba.as_chunks::<4>().0.iter().take(pixel_count) {
        bgra.push(px[2]);
        bgra.push(px[1]);
        bgra.push(px[0]);
        bgra.push(px[3]);
    }

    let writer = DataWriter::new()
        .map_err(|err| StepError::Execution(format!("failed to create WinRT DataWriter: {err}")))?;
    writer
        .WriteBytes(&bgra)
        .map_err(|err| StepError::Execution(format!("failed to stage OCR pixels: {err}")))?;
    let buffer = writer
        .DetachBuffer()
        .map_err(|err| StepError::Execution(format!("failed to detach OCR pixel buffer: {err}")))?;

    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        work_img.width as i32,
        work_img.height as i32,
        BitmapAlphaMode::Premultiplied,
    )
    .map_err(|err| StepError::Execution(format!("failed to create WinRT SoftwareBitmap: {err}")))?;

    let ocr_result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|err| StepError::Execution(format!("failed to start Windows OCR: {err}")))?
        .join()
        .map_err(|err| StepError::Execution(format!("Windows OCR recognition failed: {err}")))?;

    let win_lines = ocr_result
        .Lines()
        .map_err(|err| StepError::Execution(format!("failed to read Windows OCR lines: {err}")))?;

    let mut lines = Vec::new();
    for win_line in win_lines {
        let win_words = match win_line.Words() {
            Ok(w) => w,
            Err(_) => continue,
        };
        let mut words = Vec::new();
        for win_word in win_words {
            let Ok(text_h) = win_word.Text() else {
                continue;
            };
            let text = text_h.to_string_lossy();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(rect) = win_word.BoundingRect() else {
                continue;
            };
            let x = (f64::from(rect.X.max(0.0)) * coord_scale).round() as u32;
            let y = (f64::from(rect.Y.max(0.0)) * coord_scale).round() as u32;
            let width = (f64::from(rect.Width.max(1.0)) * coord_scale).round() as u32;
            let height = (f64::from(rect.Height.max(1.0)) * coord_scale).round() as u32;
            words.push(OcrWord {
                text: trimmed.to_string(),
                bounds: OcrBox {
                    x,
                    y,
                    width,
                    height,
                },
                confidence: None,
            });
        }
        if words.is_empty() {
            continue;
        }
        words.sort_by(|a, b| {
            a.bounds
                .x
                .cmp(&b.bounds.x)
                .then(a.bounds.y.cmp(&b.bounds.y))
        });
        let text = join_word_texts(&words);
        if text.is_empty() {
            continue;
        }
        let bounds = union_word_boxes(&words);
        lines.push(OcrLine {
            text,
            bounds,
            words,
        });
    }

    Ok(finalize_lines(lines, "windows.media.ocr"))
}

#[cfg(windows)]
fn available_windows_ocr_languages() -> String {
    use windows::Media::Ocr::OcrEngine;
    let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() else {
        return String::new();
    };
    let mut tags = Vec::new();
    for l in langs {
        if let Ok(tag) = l.LanguageTag() {
            tags.push(tag.to_string_lossy());
        }
    }
    tags.join(", ")
}

#[cfg(windows)]
fn normalize_bcp47_for_windows(lang: &str) -> String {
    let trimmed = lang.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "chi_sim" | "zh" | "zh-cn" | "zh-hans" => "zh-Hans-CN".to_string(),
        "chi_tra" | "zh-tw" | "zh-hant" => "zh-Hant-TW".to_string(),
        "eng" | "en" => "en-US".to_string(),
        "jpn" | "ja" => "ja-JP".to_string(),
        "kor" | "ko" => "ko-KR".to_string(),
        _ => trimmed.to_string(),
    }
}

#[cfg(windows)]
fn catmull_rom_weight(t: f64) -> f64 {
    let x = t.abs();
    if x < 1.0 {
        (1.5 * x - 2.5) * x * x + 1.0
    } else if x < 2.0 {
        ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0
    } else {
        0.0
    }
}

#[cfg(windows)]
fn scale_rgba_bicubic(img: &RgbaImage, ratio: f64) -> RgbaImage {
    let nw = ((f64::from(img.width) * ratio).round() as u32).max(1);
    let nh = ((f64::from(img.height) * ratio).round() as u32).max(1);
    let sw = img.width as usize;
    let sh = img.height as usize;
    let sw_i = sw as isize;
    let sh_i = sh as isize;

    // Separable Catmull-Rom pass (horizontal then vertical) for speed and crisp text edges.
    let mut horiz = vec![0.0_f64; (nw as usize) * sh * 4];
    for dx in 0..nw as usize {
        let sx = ((dx as f64 + 0.5) / ratio) - 0.5;
        let ix = sx.floor() as isize;
        let fx = sx - (ix as f64);
        let wx = [
            catmull_rom_weight(fx + 1.0),
            catmull_rom_weight(fx),
            catmull_rom_weight(fx - 1.0),
            catmull_rom_weight(fx - 2.0),
        ];
        let xs = [
            (ix - 1).clamp(0, sw_i - 1) as usize,
            ix.clamp(0, sw_i - 1) as usize,
            (ix + 1).clamp(0, sw_i - 1) as usize,
            (ix + 2).clamp(0, sw_i - 1) as usize,
        ];
        for y in 0..sh {
            let row_src = y * sw;
            let dst = (y * (nw as usize) + dx) * 4;
            for c in 0..4 {
                let mut acc = 0.0;
                for k in 0..4 {
                    acc += f64::from(img.rgba[(row_src + xs[k]) * 4 + c]) * wx[k];
                }
                horiz[dst + c] = acc;
            }
        }
    }

    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    for dy in 0..nh as usize {
        let sy = ((dy as f64 + 0.5) / ratio) - 0.5;
        let iy = sy.floor() as isize;
        let fy = sy - (iy as f64);
        let wy = [
            catmull_rom_weight(fy + 1.0),
            catmull_rom_weight(fy),
            catmull_rom_weight(fy - 1.0),
            catmull_rom_weight(fy - 2.0),
        ];
        let ys = [
            (iy - 1).clamp(0, sh_i - 1) as usize,
            iy.clamp(0, sh_i - 1) as usize,
            (iy + 1).clamp(0, sh_i - 1) as usize,
            (iy + 2).clamp(0, sh_i - 1) as usize,
        ];
        for dx in 0..nw as usize {
            let dst = (dy * (nw as usize) + dx) * 4;
            for c in 0..4 {
                let mut acc = 0.0;
                for k in 0..4 {
                    acc += horiz[(ys[k] * (nw as usize) + dx) * 4 + c] * wy[k];
                }
                out[dst + c] = acc.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    RgbaImage {
        width: nw,
        height: nh,
        rgba: out,
    }
}

#[cfg(target_os = "macos")]
fn recognize_macos_vision(image: &RgbaImage, lang: Option<&str>) -> Result<OcrDocument, StepError> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    struct TempFileGuard(std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let png_bytes = encode_png(image).map_err(StepError::Execution)?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path =
        std::env::temp_dir().join(format!("do-anything-ocr-{}-{seq}.png", std::process::id()));
    std::fs::write(&tmp_path, &png_bytes)
        .map_err(|err| StepError::Execution(format!("failed to stage macOS OCR image: {err}")))?;
    let _guard = TempFileGuard(tmp_path.clone());

    let script = r#"
ObjC.import('Foundation');
ObjC.import('Vision');
function run(argv) {
  var path = argv[0];
  var lang = argv.length > 1 ? argv[1] : '';
  var url = $.NSURL.fileURLWithPath(path);
  var handler = $.VNImageRequestHandler.alloc.initWithURLOptions(url, $());
  var request = $.VNRecognizeTextRequest.alloc.init;
  request.recognitionLevel = 0; // VNRequestTextRecognitionLevelAccurate
  request.usesLanguageCorrection = true;
  if (lang && lang.length > 0) {
    request.recognitionLanguages = $([$(lang)]);
  }
  var err = Ref();
  var ok = handler.performRequestsError($([request]), err);
  if (!ok) {
    throw new Error('Apple Vision performRequests failed');
  }
  var results = request.results;
  var out = [];
  var count = results ? results.count : 0;
  for (var i = 0; i < count; i++) {
    var obs = results.objectAtIndex(i);
    var cands = obs.topCandidates(1);
    if (!cands || cands.count === 0) continue;
    var cand = cands.objectAtIndex(0);
    var text = ObjC.unwrap(cand.string);
    var box = obs.boundingBox;
    out.push({
      text: text,
      confidence: Number(cand.confidence),
      x: Number(box.origin.x),
      y: Number(box.origin.y),
      w: Number(box.size.width),
      h: Number(box.size.height)
    });
  }
  return JSON.stringify(out);
}
"#;

    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.arg("-l")
        .arg("JavaScript")
        .arg("-e")
        .arg(script)
        .arg(&tmp_path);
    if let Some(l) = lang {
        cmd.arg(l.trim());
    }
    let output = cmd.output().map_err(|err| {
        StepError::Environment(format!("failed to launch macOS Vision OCR helper: {err}"))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(StepError::Execution(format!(
            "macOS Vision OCR failed: {stderr}"
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_macos_vision_json(stdout.trim(), image.width, image.height)
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_vision_json(
    raw: &str,
    img_width: u32,
    img_height: u32,
) -> Result<OcrDocument, StepError> {
    let items: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|err| StepError::Execution(format!("invalid Apple Vision OCR JSON: {err}")))?;
    let fw = f64::from(img_width);
    let fh = f64::from(img_height);
    let mut lines = Vec::new();
    for item in items {
        let Some(text_raw) = item.get("text").and_then(|v| v.as_str()) else {
            continue;
        };
        let text = normalize_cjk_spaces(text_raw);
        if text.is_empty() {
            continue;
        }
        let nx = item.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let ny = item.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let nw = item.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let nh = item.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let conf = item.get("confidence").and_then(|v| v.as_f64());

        // Vision coordinates have origin at bottom-left; flip vertically to top-left.
        let x = (nx * fw).round().clamp(0.0, fw) as u32;
        let top = ((1.0 - ny - nh) * fh).round().clamp(0.0, fh) as u32;
        let width = (nw * fw).round().max(1.0) as u32;
        let height = (nh * fh).round().max(1.0) as u32;
        let bounds = OcrBox {
            x,
            y: top,
            width,
            height,
        };
        lines.push(OcrLine {
            text: text.clone(),
            bounds,
            words: vec![OcrWord {
                text,
                bounds,
                confidence: conf,
            }],
        });
    }
    Ok(finalize_lines(lines, "apple.vision"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_cjk_spaces_while_preserving_latin_spaces() {
        assert_eq!(normalize_cjk_spaces("提 交 审 批"), "提交审批");
        assert_eq!(normalize_cjk_spaces("Order  提 交  OK"), "Order 提交 OK");
        assert_eq!(normalize_cjk_spaces("  Save   Changes "), "Save Changes");
    }

    #[test]
    fn parses_tesseract_tsv_and_matches_tight_word_spans() {
        let tsv = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
1\t1\t0\t0\t0\t0\t0\t0\t400\t200\t-1\t
5\t1\t1\t1\t1\t1\t10\t20\t40\t16\t96.0\tNew
5\t1\t1\t1\t1\t2\t80\t20\t45\t16\t95.0\tSave
5\t1\t1\t1\t1\t3\t160\t20\t55\t16\t94.0\tDelete
5\t1\t2\t1\t1\t1\t20\t90\t18\t18\t92.0\t提
5\t1\t2\t1\t1\t2\t40\t90\t18\t18\t91.0\t交
5\t1\t2\t1\t1\t3\t60\t90\t18\t18\t90.0\t审
5\t1\t2\t1\t1\t4\t80\t90\t18\t18\t93.0\t批
";
        let doc = parse_tesseract_tsv(tsv);
        assert_eq!(doc.engine, "tesseract");
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.lines[0].text, "New Save Delete");
        assert_eq!(doc.lines[1].text, "提交审批");

        // Tight match on middle toolbar button `Save` hits x=80..125, NOT the whole line.
        let save_hits = match_ocr_document(&doc, "save", false);
        assert_eq!(save_hits.len(), 1);
        assert_eq!(
            save_hits[0].bounds,
            OcrBox {
                x: 80,
                y: 20,
                width: 45,
                height: 16,
            }
        );

        // CJK spaced tokens join cleanly and return the tight union box for `提交`.
        let cjk_hits = match_ocr_document(&doc, "提交", false);
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(cjk_hits[0].text, "提交");
        assert_eq!(
            cjk_hits[0].bounds,
            OcrBox {
                x: 20,
                y: 90,
                width: 38,
                height: 18,
            }
        );

        // Exact mode rejects partial match against full line and accepts exact word match.
        assert!(match_ocr_document(&doc, "Sav", true).is_empty());
        assert_eq!(match_ocr_document(&doc, "Delete", true).len(), 1);
    }

    #[test]
    fn vision_json_flips_y_and_proportional_substring_locates_subword() {
        let raw =
            r#"[{"text":"File Edit View","confidence":0.98,"x":0.1,"y":0.7,"w":0.6,"h":0.1}]"#;
        let doc = parse_macos_vision_json(raw, 500, 200).expect("parse vision");
        assert_eq!(doc.lines.len(), 1);
        assert_eq!(
            doc.lines[0].bounds,
            OcrBox {
                x: 50,
                y: 40,
                width: 300,
                height: 20,
            }
        );
        let hits = match_ocr_document(&doc, "Edit", false);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].bounds.x > 100 && hits[0].bounds.x < 200);
        assert!(hits[0].bounds.width < 120);
    }

    #[test]
    fn micro_gap_bridges_split_word_without_merging_distinct_buttons() {
        let doc = OcrDocument {
            engine: "windows.media.ocr".to_string(),
            text: "Submi t\nNew Save".to_string(),
            lines: vec![
                OcrLine {
                    text: "Submi t".to_string(),
                    bounds: OcrBox {
                        x: 80,
                        y: 176,
                        width: 44,
                        height: 13,
                    },
                    words: vec![
                        OcrWord {
                            text: "Submi".to_string(),
                            bounds: OcrBox {
                                x: 80,
                                y: 176,
                                width: 36,
                                height: 13,
                            },
                            confidence: None,
                        },
                        OcrWord {
                            text: "t".to_string(),
                            bounds: OcrBox {
                                x: 119,
                                y: 179,
                                width: 5,
                                height: 10,
                            },
                            confidence: None,
                        },
                    ],
                },
                OcrLine {
                    text: "New Save".to_string(),
                    bounds: OcrBox {
                        x: 10,
                        y: 20,
                        width: 115,
                        height: 16,
                    },
                    words: vec![
                        OcrWord {
                            text: "New".to_string(),
                            bounds: OcrBox {
                                x: 10,
                                y: 20,
                                width: 40,
                                height: 16,
                            },
                            confidence: None,
                        },
                        OcrWord {
                            text: "Save".to_string(),
                            bounds: OcrBox {
                                x: 80,
                                y: 20,
                                width: 45,
                                height: 16,
                            },
                            confidence: None,
                        },
                    ],
                },
            ],
        };

        let submit_hits = match_ocr_document(&doc, "Submit", false);
        assert_eq!(submit_hits.len(), 1);
        assert_eq!(submit_hits[0].bounds.x, 80);
        assert_eq!(submit_hits[0].bounds.width, 44);
        assert!(match_ocr_document(&doc, "Submit", true).is_empty());
        assert!(match_ocr_document(&doc, "NewSave", false).is_empty());
    }
}
