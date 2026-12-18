//! Pure-Rust local image decoding and zero-token template matching for `desktop.*`.
//!
//! Uses only the `png` crate already required by the `desktop` feature and
//! strictly safe Rust (`unsafe_code = "forbid"`). Implements Zero-Mean
//! Normalized Cross-Correlation (ZNCC) with integral-image variance pruning,
//! coarse-to-fine pyramid search, optional alpha masks, multi-scale search,
//! ROI cropping, and Non-Maximum Suppression (NMS).

use std::io::{BufWriter, Cursor};

use serde::Serialize;

use super::VisionRegion;

const MAX_IMAGE_PIXELS: u64 = 64_000_000;
const MAX_MATCHES: usize = 64;
const COARSE_CANDIDATE_CAP: usize = 128;
const NMS_IOU_THRESHOLD: f64 = 0.30;

/// Decoded 8-bit RGBA image buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Row-major `RGBA8` pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Grayscale luminance image with an optional binary alpha mask.
#[derive(Debug, Clone)]
pub(crate) struct LumaImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) luma: Vec<u8>,
    pub(crate) mask: Option<Vec<bool>>,
}

/// Single matched template instance in window-relative pixel coordinates.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImageMatch {
    /// Left edge in window-relative pixels.
    pub x: u32,
    /// Top edge in window-relative pixels.
    pub y: u32,
    /// Matched bounding width in pixels.
    pub width: u32,
    /// Matched bounding height in pixels.
    pub height: u32,
    /// Similarity score in `[0.0, 1.0]`.
    pub score: f64,
    /// Scale factor at which this match occurred (`1.0` = unscaled template).
    pub scale: f64,
}

/// Aggregated result of a template matching pass.
#[derive(Debug, Clone)]
pub struct TemplateMatchResult {
    /// Non-overlapping matches whose score met `threshold`, sorted by score descending.
    pub matches: Vec<ImageMatch>,
    /// Highest score observed across searched candidates (`0.0` if no scale fit inside the scene).
    pub best_score: f64,
    /// True if at least one requested scale fit inside the searched scene/region.
    pub any_scale_fit: bool,
}

/// Decodes PNG bytes (RGB, RGBA, Grayscale, GrayscaleAlpha, Indexed, or 16-bit) into `RGBA8`.
pub fn decode_png(bytes: &[u8]) -> Result<RgbaImage, String> {
    if bytes.is_empty() {
        return Err("PNG data is empty".to_string());
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("failed to decode PNG header: {err}"))?;

    let info = reader.info();
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 {
        return Err("PNG image has zero dimensions".to_string());
    }
    let pixel_count = u64::from(width).saturating_mul(u64::from(height));
    if pixel_count > MAX_IMAGE_PIXELS {
        return Err(format!(
            "PNG image ({width}x{height}) exceeds the {MAX_IMAGE_PIXELS}-pixel safety limit"
        ));
    }

    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflowed".to_string())?;
    let mut raw = vec![0u8; buf_size];
    let frame = reader
        .next_frame(&mut raw)
        .map_err(|err| format!("failed to decode PNG pixel data: {err}"))?;
    let data = &raw[..frame.buffer_size()];
    let out_len = (pixel_count as usize)
        .checked_mul(4)
        .ok_or_else(|| "PNG RGBA buffer size overflowed".to_string())?;

    let rgba = match frame.color_type {
        png::ColorType::Rgba => {
            if data.len() < out_len {
                return Err("truncated RGBA PNG frame".to_string());
            }
            data[..out_len].to_vec()
        }
        png::ColorType::Rgb => {
            let expected = (pixel_count as usize)
                .checked_mul(3)
                .ok_or_else(|| "PNG RGB buffer size overflowed".to_string())?;
            if data.len() < expected {
                return Err("truncated RGB PNG frame".to_string());
            }
            let mut out = Vec::with_capacity(out_len);
            for px in data[..expected].as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let expected = pixel_count as usize;
            if data.len() < expected {
                return Err("truncated grayscale PNG frame".to_string());
            }
            let mut out = Vec::with_capacity(out_len);
            for &g in &data[..expected] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let expected = (pixel_count as usize)
                .checked_mul(2)
                .ok_or_else(|| "PNG grayscale-alpha buffer size overflowed".to_string())?;
            if data.len() < expected {
                return Err("truncated grayscale-alpha PNG frame".to_string());
            }
            let mut out = Vec::with_capacity(out_len);
            for px in data[..expected].as_chunks::<2>().0 {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        other => {
            return Err(format!("unsupported PNG color type `{other:?}`"));
        }
    };

    Ok(RgbaImage {
        width,
        height,
        rgba,
    })
}

/// Reads `(width, height)` directly from a PNG's 24-byte `IHDR` header without
/// decompressing any pixel data.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[0..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// Encodes an [`RgbaImage`] to PNG bytes using default balanced compression.
pub fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, String> {
    encode_png_with_compression(image, png::Compression::Balanced)
}

/// Encodes an [`RgbaImage`] to PNG bytes using fast zlib compression suitable
/// for real-time interactive frames and Set-of-Mark overlays.
pub fn encode_png_fast(image: &RgbaImage) -> Result<Vec<u8>, String> {
    encode_png_with_compression(image, png::Compression::Fast)
}

fn encode_png_with_compression(
    image: &RgbaImage,
    compression: png::Compression,
) -> Result<Vec<u8>, String> {
    let expected = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "RGBA image dimensions overflowed".to_string())?;
    if image.width == 0 || image.height == 0 || image.rgba.len() < expected {
        return Err("invalid RGBA image buffer for PNG encoding".to_string());
    }
    let mut out = Vec::new();
    {
        let writer = BufWriter::new(&mut out);
        let mut encoder = png::Encoder::new(writer, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        let mut png_writer = encoder
            .write_header()
            .map_err(|err| format!("failed to write PNG header: {err}"))?;
        png_writer
            .write_image_data(&image.rgba[..expected])
            .map_err(|err| format!("failed to encode PNG pixels: {err}"))?;
    }
    Ok(out)
}

/// Resizes an [`RgbaImage`] to `(dst_width, dst_height)` using pure-Rust
/// bilinear interpolation.
pub fn resize_rgba_bilinear(
    image: &RgbaImage,
    dst_width: u32,
    dst_height: u32,
) -> Result<RgbaImage, String> {
    if image.width == 0 || image.height == 0 || dst_width == 0 || dst_height == 0 {
        return Err("cannot resize zero-sized RGBA image".to_string());
    }
    let src_expected = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "source RGBA image dimensions overflowed".to_string())?;
    if image.rgba.len() < src_expected {
        return Err("truncated source RGBA buffer".to_string());
    }
    if image.width == dst_width && image.height == dst_height {
        return Ok(image.clone());
    }
    let dst_pixels = u64::from(dst_width).saturating_mul(u64::from(dst_height));
    if dst_pixels > MAX_IMAGE_PIXELS {
        return Err(format!(
            "resized RGBA image ({dst_width}x{dst_height}) exceeds pixel safety limit"
        ));
    }
    let mut out = vec![0u8; (dst_pixels as usize) * 4];
    let scale_x = f64::from(image.width) / f64::from(dst_width);
    let scale_y = f64::from(image.height) / f64::from(dst_height);
    let max_sx = image.width.saturating_sub(1);
    let max_sy = image.height.saturating_sub(1);
    let src_w = image.width as usize;
    let dst_w = dst_width as usize;

    for dy in 0..dst_height {
        let sy_f = ((f64::from(dy) + 0.5) * scale_y - 0.5).clamp(0.0, f64::from(max_sy));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let y0 = sy_f.floor() as u32;
        let y1 = (y0 + 1).min(max_sy);
        let wy = sy_f - f64::from(y0);
        let wy0 = 1.0 - wy;
        let row0 = (y0 as usize) * src_w * 4;
        let row1 = (y1 as usize) * src_w * 4;
        let dst_row = (dy as usize) * dst_w * 4;

        for dx in 0..dst_width {
            let sx_f = ((f64::from(dx) + 0.5) * scale_x - 0.5).clamp(0.0, f64::from(max_sx));
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let x0 = sx_f.floor() as u32;
            let x1 = (x0 + 1).min(max_sx);
            let wx = sx_f - f64::from(x0);
            let wx0 = 1.0 - wx;

            let i00 = row0 + (x0 as usize) * 4;
            let i10 = row0 + (x1 as usize) * 4;
            let i01 = row1 + (x0 as usize) * 4;
            let i11 = row1 + (x1 as usize) * 4;
            let out_i = dst_row + (dx as usize) * 4;

            for c in 0..4 {
                let top =
                    f64::from(image.rgba[i00 + c]) * wx0 + f64::from(image.rgba[i10 + c]) * wx;
                let bot =
                    f64::from(image.rgba[i01 + c]) * wx0 + f64::from(image.rgba[i11 + c]) * wx;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let px = (top * wy0 + bot * wy).round().clamp(0.0, 255.0) as u8;
                out[out_i + c] = px;
            }
        }
    }

    Ok(RgbaImage {
        width: dst_width,
        height: dst_height,
        rgba: out,
    })
}

/// Downscales an oversized or HiDPI screenshot PNG into a compact Stage-1 VLM
/// overview frame while leaving the full-resolution source PNG intact for
/// Stage-2 `--roi-zoom` crops.
///
/// Inspects only the 24-byte PNG `IHDR` header first and returns `Ok(None)`
/// immediately (zero pixel decode) whenever the frame is already within target
/// bounds. When `max_long_edge` is `Some(cap)`, scales proportionally so
/// `max(w, h) <= cap`; otherwise caps HiDPI rasters to `(logical_width, logical_height)`.
pub fn prepare_vlm_overview_png(
    png_bytes: &[u8],
    logical_width: u32,
    logical_height: u32,
    max_long_edge: Option<u32>,
) -> Result<Option<(Vec<u8>, u32, u32)>, String> {
    let Some((raster_w, raster_h)) = png_dimensions(png_bytes) else {
        return Ok(None);
    };
    let (target_w, target_h) = match max_long_edge {
        Some(cap) if cap > 0 => {
            let base_w = raster_w.min(logical_width.max(1));
            let base_h = raster_h.min(logical_height.max(1));
            let long_edge = base_w.max(base_h);
            if long_edge > cap {
                let ratio = f64::from(cap) / f64::from(long_edge);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let tw = (f64::from(base_w) * ratio).round().max(1.0) as u32;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let th = (f64::from(base_h) * ratio).round().max(1.0) as u32;
                (tw, th)
            } else {
                (base_w, base_h)
            }
        }
        _ => (
            raster_w.min(logical_width.max(1)),
            raster_h.min(logical_height.max(1)),
        ),
    };
    if raster_w <= target_w && raster_h <= target_h {
        return Ok(None);
    }
    let decoded = decode_png(png_bytes)?;
    let resized = resize_rgba_bilinear(&decoded, target_w, target_h)?;
    let encoded = encode_png_fast(&resized)?;
    Ok(Some((encoded, target_w, target_h)))
}

/// Crops `image` to `region`, returning the cropped image and its `(origin_x, origin_y)`.
///
/// The right and bottom edges are clamped to the image bounds if the region
/// partially overhangs; a region whose top-left lies outside the image fails.
pub fn crop_rgba(image: &RgbaImage, region: VisionRegion) -> Result<(RgbaImage, u32, u32), String> {
    if region.x >= image.width || region.y >= image.height {
        return Err(format!(
            "search region ({}, {}, {}x{}) lies outside the captured window ({}x{})",
            region.x, region.y, region.width, region.height, image.width, image.height
        ));
    }
    let x1 = region.x.saturating_add(region.width).min(image.width);
    let y1 = region.y.saturating_add(region.height).min(image.height);
    let cw = x1.saturating_sub(region.x);
    let ch = y1.saturating_sub(region.y);
    if cw == 0 || ch == 0 {
        return Err("search region collapsed to zero area".to_string());
    }
    let mut rgba = Vec::with_capacity((cw as usize) * (ch as usize) * 4);
    let src_stride = (image.width as usize) * 4;
    let row_bytes = (cw as usize) * 4;
    let x_off = (region.x as usize) * 4;
    for y in region.y..y1 {
        let start = (y as usize) * src_stride + x_off;
        rgba.extend_from_slice(&image.rgba[start..start + row_bytes]);
    }
    Ok((
        RgbaImage {
            width: cw,
            height: ch,
            rgba,
        },
        region.x,
        region.y,
    ))
}

/// Converts an `RgbaImage` to grayscale luminance; sets `mask` if any pixel has `alpha < 128`.
pub(crate) fn rgba_to_luma(image: &RgbaImage, use_alpha_mask: bool) -> Result<LumaImage, String> {
    let n = (image.width as usize) * (image.height as usize);
    let mut luma = Vec::with_capacity(n);
    let mut has_transparency = false;
    if use_alpha_mask {
        for px in image.rgba.as_chunks::<4>().0.iter().take(n) {
            if px[3] < 128 {
                has_transparency = true;
            }
            let y = ((77 * u32::from(px[0]) + 150 * u32::from(px[1]) + 29 * u32::from(px[2]) + 128)
                >> 8) as u8;
            luma.push(y);
        }
    } else {
        for px in image.rgba.as_chunks::<4>().0.iter().take(n) {
            let y = ((77 * u32::from(px[0]) + 150 * u32::from(px[1]) + 29 * u32::from(px[2]) + 128)
                >> 8) as u8;
            luma.push(y);
        }
    }

    let mask = if use_alpha_mask && has_transparency {
        let mut opaque_count = 0usize;
        let m: Vec<bool> = image
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .take(n)
            .map(|px| {
                let opaque = px[3] >= 128;
                if opaque {
                    opaque_count += 1;
                }
                opaque
            })
            .collect();
        if opaque_count == 0 {
            return Err("template image contains no opaque pixels".to_string());
        }
        Some(m)
    } else {
        None
    };

    Ok(LumaImage {
        width: image.width,
        height: image.height,
        luma,
        mask,
    })
}

/// Searches `scene` (optionally cropped to `region`) for `template` across `scales`.
pub fn match_template_rgba(
    scene: &RgbaImage,
    template: &RgbaImage,
    threshold: f64,
    region: Option<VisionRegion>,
    scales: &[f64],
) -> Result<TemplateMatchResult, String> {
    let (cropped, origin_x, origin_y) = match region {
        Some(roi) => crop_rgba(scene, roi)?,
        None => (scene.clone(), 0, 0),
    };

    let scene_luma = rgba_to_luma(&cropped, false)?;
    let base_tpl = rgba_to_luma(template, true)?;

    let effective_scales: &[f64] = if scales.is_empty() { &[1.0] } else { scales };
    let scene_sat = IntegralStats::build(&scene_luma);

    let mut raw_candidates: Vec<ImageMatch> = Vec::new();
    let mut overall_best = 0.0_f64;
    let mut any_scale_fit = false;

    for &scale in effective_scales {
        let scaled = if (scale - 1.0).abs() <= 1e-6 {
            base_tpl.clone()
        } else {
            let Some(resized) = resize_luma(&base_tpl, scale) else {
                continue;
            };
            resized
        };

        if scaled.width == 0
            || scaled.height == 0
            || scaled.width > scene_luma.width
            || scaled.height > scene_luma.height
        {
            continue;
        }
        any_scale_fit = true;

        let (scale_matches, scale_best) =
            match_single_scale(&scene_luma, &scene_sat, &scaled, threshold, scale);
        if scale_best > overall_best {
            overall_best = scale_best;
        }
        for mut m in scale_matches {
            m.x = m.x.saturating_add(origin_x);
            m.y = m.y.saturating_add(origin_y);
            raw_candidates.push(m);
        }
    }

    let matches = non_max_suppression(raw_candidates);
    Ok(TemplateMatchResult {
        matches,
        best_score: overall_best,
        any_scale_fit,
    })
}

/// Precomputed 2D summed-area tables for O(1) patch mean and variance lookups.
struct IntegralStats {
    stride: usize,
    sum: Vec<u64>,
    sum_sq: Vec<u64>,
}

impl IntegralStats {
    fn build(img: &LumaImage) -> Self {
        let w = img.width as usize;
        let h = img.height as usize;
        let stride = w + 1;
        let mut sum = vec![0u64; stride * (h + 1)];
        let mut sum_sq = vec![0u64; stride * (h + 1)];

        for y in 0..h {
            let mut row_s = 0u64;
            let mut row_s2 = 0u64;
            let src_off = y * w;
            let prev_off = y * stride;
            let cur_off = (y + 1) * stride;
            for x in 0..w {
                let v = u64::from(img.luma[src_off + x]);
                row_s += v;
                row_s2 += v * v;
                sum[cur_off + x + 1] = sum[prev_off + x + 1] + row_s;
                sum_sq[cur_off + x + 1] = sum_sq[prev_off + x + 1] + row_s2;
            }
        }
        Self {
            stride,
            sum,
            sum_sq,
        }
    }

    #[inline]
    fn rect_sums(&self, x: usize, y: usize, w: usize, h: usize) -> (u64, u64) {
        let x2 = x + w;
        let y2 = y + h;
        let r0 = y * self.stride;
        let r1 = y2 * self.stride;
        let s = self.sum[r1 + x2] + self.sum[r0 + x] - self.sum[r0 + x2] - self.sum[r1 + x];
        let s2 =
            self.sum_sq[r1 + x2] + self.sum_sq[r0 + x] - self.sum_sq[r0 + x2] - self.sum_sq[r1 + x];
        (s, s2)
    }
}

/// Precomputed centered template statistics for fast ZNCC (or normalized SAD if flat).
struct PreparedTemplate {
    width: usize,
    height: usize,
    count: usize,
    centered: Vec<f64>,
    raw: Vec<u8>,
    mask: Option<Vec<bool>>,
    norm: f64,
    is_flat: bool,
}

impl PreparedTemplate {
    fn from_luma(tpl: &LumaImage) -> Self {
        let w = tpl.width as usize;
        let h = tpl.height as usize;
        let n_total = w * h;
        let mut sum = 0.0_f64;
        let mut count = 0usize;

        match &tpl.mask {
            Some(mask) => {
                for (&v, &opaque) in tpl.luma[..n_total].iter().zip(mask[..n_total].iter()) {
                    if opaque {
                        sum += f64::from(v);
                        count += 1;
                    }
                }
            }
            None => {
                for &v in &tpl.luma[..n_total] {
                    sum += f64::from(v);
                }
                count = n_total;
            }
        }

        let mean = if count > 0 { sum / (count as f64) } else { 0.0 };
        let mut centered = vec![0.0_f64; n_total];
        let mut energy = 0.0_f64;

        match &tpl.mask {
            Some(mask) => {
                for ((&v, &opaque), slot) in tpl.luma[..n_total]
                    .iter()
                    .zip(mask[..n_total].iter())
                    .zip(centered.iter_mut())
                {
                    if opaque {
                        let d = f64::from(v) - mean;
                        *slot = d;
                        energy += d * d;
                    }
                }
            }
            None => {
                for (&v, slot) in tpl.luma[..n_total].iter().zip(centered.iter_mut()) {
                    let d = f64::from(v) - mean;
                    *slot = d;
                    energy += d * d;
                }
            }
        }

        let is_flat = energy <= 1e-6;
        Self {
            width: w,
            height: h,
            count: count.max(1),
            centered,
            raw: tpl.luma[..n_total].to_vec(),
            mask: tpl.mask.clone(),
            norm: energy.sqrt(),
            is_flat,
        }
    }

    #[inline]
    fn score_at(&self, scene: &LumaImage, sat: Option<&IntegralStats>, x: usize, y: usize) -> f64 {
        let sw = scene.width as usize;
        if self.is_flat {
            let mut sad = 0u64;
            match &self.mask {
                Some(mask) => {
                    for ty in 0..self.height {
                        let s_row = (y + ty) * sw + x;
                        let t_row = ty * self.width;
                        for tx in 0..self.width {
                            let ti = t_row + tx;
                            if mask[ti] {
                                sad += u64::from(scene.luma[s_row + tx].abs_diff(self.raw[ti]));
                            }
                        }
                    }
                }
                None => {
                    for ty in 0..self.height {
                        let s_row = (y + ty) * sw + x;
                        let t_row = ty * self.width;
                        for tx in 0..self.width {
                            sad += u64::from(scene.luma[s_row + tx].abs_diff(self.raw[t_row + tx]));
                        }
                    }
                }
            }
            let max_diff = (self.count as f64) * 255.0;
            return (1.0 - (sad as f64) / max_diff).clamp(0.0, 1.0);
        }

        if let (None, Some(integral)) = (&self.mask, sat) {
            let (s1, s2) = integral.rect_sums(x, y, self.width, self.height);
            let n = self.count as f64;
            let var_s = (s2 as f64) - ((s1 as f64) * (s1 as f64) / n);
            if var_s <= 1e-6 {
                return 0.0;
            }
            let mut dot = 0.0_f64;
            for ty in 0..self.height {
                let s_slice = &scene.luma[(y + ty) * sw + x..(y + ty) * sw + x + self.width];
                let t_slice = &self.centered[ty * self.width..(ty + 1) * self.width];
                for (&sv, &tv) in s_slice.iter().zip(t_slice.iter()) {
                    dot += f64::from(sv) * tv;
                }
            }
            let denom = var_s.sqrt() * self.norm;
            if denom <= 1e-9 {
                return 0.0;
            }
            return (dot / denom).clamp(0.0, 1.0);
        }

        // Masked ZNCC path (used when template contains transparent pixels).
        let mut s1 = 0.0_f64;
        let mut s2 = 0.0_f64;
        let mut dot = 0.0_f64;
        if let Some(mask) = &self.mask {
            for ty in 0..self.height {
                let s_row = (y + ty) * sw + x;
                let t_row = ty * self.width;
                for tx in 0..self.width {
                    let ti = t_row + tx;
                    if mask[ti] {
                        let sv = f64::from(scene.luma[s_row + tx]);
                        s1 += sv;
                        s2 += sv * sv;
                        dot += sv * self.centered[ti];
                    }
                }
            }
        }
        let n = self.count as f64;
        let var_s = s2 - (s1 * s1 / n);
        if var_s <= 1e-6 {
            return 0.0;
        }
        let denom = var_s.sqrt() * self.norm;
        if denom <= 1e-9 {
            return 0.0;
        }
        (dot / denom).clamp(0.0, 1.0)
    }
}

fn match_single_scale(
    scene: &LumaImage,
    scene_sat: &IntegralStats,
    tpl: &LumaImage,
    threshold: f64,
    scale: f64,
) -> (Vec<ImageMatch>, f64) {
    let max_x = (scene.width - tpl.width) as usize;
    let max_y = (scene.height - tpl.height) as usize;
    let prepared = PreparedTemplate::from_luma(tpl);

    let pyramid_levels: u32 =
        if tpl.width >= 32 && tpl.height >= 32 && scene.width >= 256 && scene.height >= 256 {
            2
        } else if tpl.width >= 12 && tpl.height >= 12 && scene.width >= 64 && scene.height >= 64 {
            1
        } else {
            0
        };

    if pyramid_levels == 0 {
        return scan_full_grid(scene, scene_sat, &prepared, threshold, scale, max_x, max_y);
    }

    let mut c_scene = scene.clone();
    let mut c_tpl = tpl.clone();
    for _ in 0..pyramid_levels {
        c_scene = downsample_2x(&c_scene);
        c_tpl = downsample_2x(&c_tpl);
    }
    if c_tpl.width == 0
        || c_tpl.height == 0
        || c_tpl.width > c_scene.width
        || c_tpl.height > c_scene.height
    {
        return scan_full_grid(scene, scene_sat, &prepared, threshold, scale, max_x, max_y);
    }

    let factor = 1usize << pyramid_levels;
    let c_sat = IntegralStats::build(&c_scene);
    let c_prepared = PreparedTemplate::from_luma(&c_tpl);
    let c_max_x = (c_scene.width - c_tpl.width) as usize;
    let c_max_y = (c_scene.height - c_tpl.height) as usize;
    let coarse_threshold = (threshold - 0.25).clamp(0.30, 0.80);

    let mut coarse_peaks: Vec<(f64, usize, usize)> = Vec::new();
    let mut best_coarse: (f64, usize, usize) = (-1.0, 0, 0);

    for cy in 0..=c_max_y {
        for cx in 0..=c_max_x {
            let s = c_prepared.score_at(&c_scene, Some(&c_sat), cx, cy);
            if s > best_coarse.0 {
                best_coarse = (s, cx, cy);
            }
            if s >= coarse_threshold {
                coarse_peaks.push((s, cx, cy));
            }
        }
    }

    coarse_peaks.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.1.cmp(&b.1))
    });

    // Keep spatially separated coarse peaks so repeated identical buttons are all refined.
    let min_dx = (c_tpl.width as usize / 2).max(2);
    let min_dy = (c_tpl.height as usize / 2).max(2);
    let mut selected_coarse: Vec<(usize, usize)> = Vec::new();
    for &(_, cx, cy) in &coarse_peaks {
        if selected_coarse.len() >= COARSE_CANDIDATE_CAP {
            break;
        }
        let too_close = selected_coarse
            .iter()
            .any(|&(ox, oy)| cx.abs_diff(ox) < min_dx && cy.abs_diff(oy) < min_dy);
        if !too_close {
            selected_coarse.push((cx, cy));
        }
    }
    if selected_coarse.is_empty() && best_coarse.0 >= 0.0 {
        selected_coarse.push((best_coarse.1, best_coarse.2));
    }

    let radius = factor + 1;
    let mut matches = Vec::new();
    let mut best_score = 0.0_f64;

    for (cx, cy) in selected_coarse {
        let base_x = cx * factor;
        let base_y = cy * factor;
        let x0 = base_x.saturating_sub(radius);
        let y0 = base_y.saturating_sub(radius);
        let x1 = base_x.saturating_add(radius).min(max_x);
        let y1 = base_y.saturating_add(radius).min(max_y);

        let mut local_best = 0.0_f64;
        let mut local_pos = (x0, y0);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let s = prepared.score_at(scene, Some(scene_sat), x, y);
                if s > local_best {
                    local_best = s;
                    local_pos = (x, y);
                }
            }
        }
        if local_best > best_score {
            best_score = local_best;
        }
        if local_best >= threshold {
            matches.push(ImageMatch {
                x: local_pos.0 as u32,
                y: local_pos.1 as u32,
                width: tpl.width,
                height: tpl.height,
                score: local_best,
                scale,
            });
        }
    }

    (matches, best_score)
}

fn scan_full_grid(
    scene: &LumaImage,
    scene_sat: &IntegralStats,
    prepared: &PreparedTemplate,
    threshold: f64,
    scale: f64,
    max_x: usize,
    max_y: usize,
) -> (Vec<ImageMatch>, f64) {
    let mut matches = Vec::new();
    let mut best_score = 0.0_f64;
    for y in 0..=max_y {
        for x in 0..=max_x {
            let s = prepared.score_at(scene, Some(scene_sat), x, y);
            if s > best_score {
                best_score = s;
            }
            if s >= threshold {
                matches.push(ImageMatch {
                    x: x as u32,
                    y: y as u32,
                    width: prepared.width as u32,
                    height: prepared.height as u32,
                    score: s,
                    scale,
                });
            }
        }
    }
    (matches, best_score)
}

fn downsample_2x(img: &LumaImage) -> LumaImage {
    let nw = (img.width / 2).max(1);
    let nh = (img.height / 2).max(1);
    let sw = img.width as usize;
    let sh = img.height as usize;
    let mut luma = Vec::with_capacity((nw as usize) * (nh as usize));
    let mut mask_out = img
        .mask
        .as_ref()
        .map(|_| Vec::with_capacity((nw as usize) * (nh as usize)));

    for ny in 0..nh as usize {
        let y0 = (ny * 2).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        for nx in 0..nw as usize {
            let x0 = (nx * 2).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);
            let idx = [y0 * sw + x0, y0 * sw + x1, y1 * sw + x0, y1 * sw + x1];
            match (&img.mask, &mut mask_out) {
                (Some(mask), Some(out_m)) => {
                    let mut sum = 0u32;
                    let mut cnt = 0u32;
                    for &i in &idx {
                        if mask[i] {
                            sum += u32::from(img.luma[i]);
                            cnt += 1;
                        }
                    }
                    if cnt >= 2 {
                        luma.push((sum / cnt) as u8);
                        out_m.push(true);
                    } else {
                        luma.push(0);
                        out_m.push(false);
                    }
                }
                _ => {
                    let sum = u32::from(img.luma[idx[0]])
                        + u32::from(img.luma[idx[1]])
                        + u32::from(img.luma[idx[2]])
                        + u32::from(img.luma[idx[3]]);
                    luma.push(((sum + 2) / 4) as u8);
                }
            }
        }
    }

    LumaImage {
        width: nw,
        height: nh,
        luma,
        mask: mask_out,
    }
}

fn resize_luma(img: &LumaImage, scale: f64) -> Option<LumaImage> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let nw = (f64::from(img.width) * scale).round() as u32;
    let nh = (f64::from(img.height) * scale).round() as u32;
    if nw == 0 || nh == 0 {
        return None;
    }
    let sw = img.width as usize;
    let sh = img.height as usize;
    let mut luma = Vec::with_capacity((nw as usize) * (nh as usize));
    let mut mask_out = img
        .mask
        .as_ref()
        .map(|_| Vec::with_capacity((nw as usize) * (nh as usize)));
    let mut opaque_count = 0usize;

    for dy in 0..nh {
        let sy = ((f64::from(dy) + 0.5) / scale - 0.5).clamp(0.0, (sh.saturating_sub(1)) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - (y0 as f64);
        for dx in 0..nw {
            let sx =
                ((f64::from(dx) + 0.5) / scale - 0.5).clamp(0.0, (sw.saturating_sub(1)) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - (x0 as f64);

            let i00 = y0 * sw + x0;
            let i10 = y0 * sw + x1;
            let i01 = y1 * sw + x0;
            let i11 = y1 * sw + x1;

            let v00 = f64::from(img.luma[i00]);
            let v10 = f64::from(img.luma[i10]);
            let v01 = f64::from(img.luma[i01]);
            let v11 = f64::from(img.luma[i11]);
            let top = v00 + (v10 - v00) * fx;
            let bot = v01 + (v11 - v01) * fx;
            let val = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            luma.push(val);

            if let (Some(mask), Some(out_m)) = (&img.mask, &mut mask_out) {
                let m00 = if mask[i00] { 1.0 } else { 0.0 };
                let m10 = if mask[i10] { 1.0 } else { 0.0 };
                let m01 = if mask[i01] { 1.0 } else { 0.0 };
                let m11 = if mask[i11] { 1.0 } else { 0.0 };
                let mtop = m00 + (m10 - m00) * fx;
                let mbot = m01 + (m11 - m01) * fx;
                let opaque = (mtop + (mbot - mtop) * fy) >= 0.5;
                if opaque {
                    opaque_count += 1;
                }
                out_m.push(opaque);
            }
        }
    }

    if mask_out.is_some() && opaque_count == 0 {
        return None;
    }
    Some(LumaImage {
        width: nw,
        height: nh,
        luma,
        mask: mask_out,
    })
}

fn non_max_suppression(mut candidates: Vec<ImageMatch>) -> Vec<ImageMatch> {
    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.y.cmp(&b.y))
            .then_with(|| a.x.cmp(&b.x))
            .then_with(|| (a.scale - 1.0).abs().total_cmp(&(b.scale - 1.0).abs()))
    });

    let mut kept: Vec<ImageMatch> = Vec::new();
    for cand in candidates {
        if kept.len() >= MAX_MATCHES {
            break;
        }
        let cx = cand.x + cand.width / 2;
        let cy = cand.y + cand.height / 2;
        let overlaps = kept.iter().any(|k| {
            box_iou(k, &cand) >= NMS_IOU_THRESHOLD
                || (cx >= k.x && cx < k.x + k.width && cy >= k.y && cy < k.y + k.height)
        });
        if !overlaps {
            kept.push(cand);
        }
    }
    kept
}

fn box_iou(a: &ImageMatch, b: &ImageMatch) -> f64 {
    let ax1 = a.x.saturating_add(a.width);
    let ay1 = a.y.saturating_add(a.height);
    let bx1 = b.x.saturating_add(b.width);
    let by1 = b.y.saturating_add(b.height);

    let ix0 = a.x.max(b.x);
    let iy0 = a.y.max(b.y);
    let ix1 = ax1.min(bx1);
    let iy1 = ay1.min(by1);
    if ix1 <= ix0 || iy1 <= iy0 {
        return 0.0;
    }
    let inter = f64::from(ix1 - ix0) * f64::from(iy1 - iy0);
    let area_a = f64::from(a.width) * f64::from(a.height);
    let area_b = f64::from(b.width) * f64::from(b.height);
    let union = area_a + area_b - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rgba(width: u32, height: u32, fill: [u8; 4]) -> RgbaImage {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            rgba.extend_from_slice(&fill);
        }
        RgbaImage {
            width,
            height,
            rgba,
        }
    }

    fn draw_icon(img: &mut RgbaImage, ox: u32, oy: u32, w: u32, h: u32, brightness_shift: i16) {
        for dy in 0..h {
            for dx in 0..w {
                let x = ox + dx;
                let y = oy + dy;
                if x >= img.width || y >= img.height {
                    continue;
                }
                let border = dx < 2 || dy < 2 || dx >= w - 2 || dy >= h - 2;
                let diag = dx.abs_diff(dy) <= 2;
                let base: i16 = if border {
                    30
                } else if diag {
                    210
                } else {
                    90 + ((dx * 7 + dy * 11) % 70) as i16
                };
                let v = (base + brightness_shift).clamp(0, 255) as u8;
                let idx = ((y * img.width + x) * 4) as usize;
                img.rgba[idx] = v;
                img.rgba[idx + 1] = v;
                img.rgba[idx + 2] = v;
                img.rgba[idx + 3] = 255;
            }
        }
    }

    #[test]
    fn exact_and_brightness_shifted_zncc_match() {
        let mut scene = make_rgba(320, 240, [245, 245, 245, 255]);
        draw_icon(&mut scene, 137, 83, 36, 28, 25);

        let mut tpl = make_rgba(36, 28, [245, 245, 245, 255]);
        draw_icon(&mut tpl, 0, 0, 36, 28, 0);

        let res = match_template_rgba(&scene, &tpl, 0.90, None, &[1.0]).expect("match");
        assert_eq!(res.matches.len(), 1);
        assert_eq!(res.matches[0].x, 137);
        assert_eq!(res.matches[0].y, 83);
        assert_eq!(res.matches[0].width, 36);
        assert_eq!(res.matches[0].height, 28);
        assert!(res.matches[0].score > 0.99);
    }

    #[test]
    fn alpha_masked_template_ignores_background_differences() {
        let mut scene = make_rgba(200, 160, [20, 40, 60, 255]);
        draw_icon(&mut scene, 90, 55, 24, 24, 0);

        let mut tpl = make_rgba(24, 24, [250, 250, 250, 0]);
        draw_icon(&mut tpl, 0, 0, 24, 24, 0);
        // Make the 4 corners transparent with bright background color that differs from scene.
        for &(cx, cy) in &[(0, 0), (1, 0), (0, 1), (23, 0), (22, 0), (23, 23), (0, 23)] {
            let idx = ((cy * 24 + cx) * 4) as usize;
            tpl.rgba[idx] = 255;
            tpl.rgba[idx + 1] = 255;
            tpl.rgba[idx + 2] = 255;
            tpl.rgba[idx + 3] = 0;
        }
        // Corrupt the same corners on the scene so unmasked matching would drop, masked stays ~1.0.
        for &(cx, cy) in &[(0, 0), (1, 0), (0, 1), (23, 0), (22, 0), (23, 23), (0, 23)] {
            let idx = (((55 + cy) * 200 + (90 + cx)) * 4) as usize;
            scene.rgba[idx] = 10;
            scene.rgba[idx + 1] = 10;
            scene.rgba[idx + 2] = 10;
        }

        let res = match_template_rgba(&scene, &tpl, 0.95, None, &[1.0]).expect("masked match");
        assert_eq!(res.matches.len(), 1);
        assert_eq!(res.matches[0].x, 90);
        assert_eq!(res.matches[0].y, 55);
        assert!(res.matches[0].score > 0.99);
    }

    #[test]
    fn region_roi_and_multiple_matches_with_nms() {
        let mut scene = make_rgba(320, 200, [240, 240, 240, 255]);
        draw_icon(&mut scene, 30, 40, 24, 20, 0);
        draw_icon(&mut scene, 180, 110, 24, 20, 0);

        let mut tpl = make_rgba(24, 20, [240, 240, 240, 255]);
        draw_icon(&mut tpl, 0, 0, 24, 20, 0);

        let all = match_template_rgba(&scene, &tpl, 0.95, None, &[1.0]).expect("all matches");
        assert_eq!(all.matches.len(), 2);

        let roi = VisionRegion {
            x: 150,
            y: 90,
            width: 100,
            height: 80,
        };
        let scoped = match_template_rgba(&scene, &tpl, 0.95, Some(roi), &[1.0]).expect("roi match");
        assert_eq!(scoped.matches.len(), 1);
        assert_eq!(scoped.matches[0].x, 180);
        assert_eq!(scoped.matches[0].y, 110);
    }

    #[test]
    fn multi_scale_finds_resized_template() {
        let mut base = make_rgba(32, 24, [240, 240, 240, 255]);
        draw_icon(&mut base, 0, 0, 32, 24, 0);
        let base_luma = rgba_to_luma(&base, false).expect("luma");
        let scaled = resize_luma(&base_luma, 1.25).expect("scaled");

        let mut scene = make_rgba(300, 220, [235, 235, 235, 255]);
        for sy in 0..scaled.height {
            for sx in 0..scaled.width {
                let v = scaled.luma[(sy * scaled.width + sx) as usize];
                let idx = (((70 + sy) * scene.width + (120 + sx)) * 4) as usize;
                scene.rgba[idx] = v;
                scene.rgba[idx + 1] = v;
                scene.rgba[idx + 2] = v;
                scene.rgba[idx + 3] = 255;
            }
        }

        let res = match_template_rgba(&scene, &base, 0.90, None, &[0.8, 1.0, 1.25])
            .expect("multi-scale match");
        assert_eq!(res.matches.len(), 1);
        assert!((res.matches[0].scale - 1.25).abs() < 1e-6);
        assert!(res.matches[0].x.abs_diff(120) <= 2);
        assert!(res.matches[0].y.abs_diff(70) <= 2);
    }

    #[test]
    fn rejects_unmatched_and_handles_flat_and_oversized_templates() {
        let scene = make_rgba(100, 80, [220, 220, 220, 255]);
        let mut tpl = make_rgba(20, 20, [220, 220, 220, 255]);
        draw_icon(&mut tpl, 0, 0, 20, 20, 0);

        let none = match_template_rgba(&scene, &tpl, 0.85, None, &[1.0]).expect("no match");
        assert!(none.matches.is_empty());
        assert!(none.best_score < 0.1);

        let oversized = make_rgba(120, 90, [100, 100, 100, 255]);
        let big = match_template_rgba(&scene, &oversized, 0.85, None, &[1.0]).expect("oversized");
        assert!(!big.any_scale_fit);
        assert!(big.matches.is_empty());

        // Solid color template uses normalized SAD cleanly without NaN.
        let mut flat_scene = make_rgba(64, 64, [240, 240, 240, 255]);
        for y in 20..32 {
            for x in 15..27 {
                let idx = ((y * 64 + x) * 4) as usize;
                flat_scene.rgba[idx..idx + 4].copy_from_slice(&[40, 40, 40, 255]);
            }
        }
        let flat_tpl = make_rgba(12, 12, [40, 40, 40, 255]);
        let flat = match_template_rgba(&flat_scene, &flat_tpl, 0.98, None, &[1.0]).expect("flat");
        assert_eq!(flat.matches.len(), 1);
        assert_eq!(flat.matches[0].x, 15);
        assert_eq!(flat.matches[0].y, 20);
        assert!(flat.matches[0].score >= 0.99);
    }

    #[test]
    fn decode_and_encode_png_roundtrip_and_color_types() {
        let mut img = make_rgba(16, 12, [10, 20, 30, 255]);
        draw_icon(&mut img, 2, 2, 10, 8, 0);
        let bytes = encode_png(&img).expect("encode");
        let decoded = decode_png(&bytes).expect("decode");
        assert_eq!(decoded, img);

        // RGB PNG (3 channels) expands to RGBA with alpha=255.
        let mut rgb_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(BufWriter::new(&mut rgb_bytes), 2, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().expect("hdr");
            w.write_image_data(&[10, 20, 30, 40, 50, 60]).expect("data");
        }
        let rgb_dec = decode_png(&rgb_bytes).expect("rgb decode");
        assert_eq!(rgb_dec.rgba, vec![10, 20, 30, 255, 40, 50, 60, 255]);

        // Grayscale PNG (1 channel) expands to RGBA.
        let mut gray_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(BufWriter::new(&mut gray_bytes), 2, 1);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().expect("hdr");
            w.write_image_data(&[99, 200]).expect("data");
        }
        let gray_dec = decode_png(&gray_bytes).expect("gray decode");
        assert_eq!(gray_dec.rgba, vec![99, 99, 99, 255, 200, 200, 200, 255]);

        // Fully transparent template fails cleanly.
        let transparent = make_rgba(8, 8, [0, 0, 0, 0]);
        assert!(rgba_to_luma(&transparent, true).is_err());

        // Out-of-bounds ROI fails cleanly.
        let err = crop_rgba(
            &img,
            VisionRegion {
                x: 20,
                y: 0,
                width: 4,
                height: 4,
            },
        )
        .unwrap_err();
        assert!(err.contains("outside"));
    }

    #[test]
    fn png_dimensions_and_overview_downscaler_handle_hidpi_and_stage1_caps() {
        // 1. Small 1x frame returns None immediately without re-encoding.
        let small = make_rgba(640, 400, [40, 80, 120, 255]);
        let small_png = encode_png_fast(&small).expect("encode small");
        assert_eq!(png_dimensions(&small_png), Some((640, 400)));
        assert_eq!(
            prepare_vlm_overview_png(&small_png, 640, 400, Some(1280)).expect("skip small"),
            None
        );

        // 2. High-res 1920x1080 patterned frame downscales proportionally to 1280x720 with smaller payload.
        let mut hires = make_rgba(1920, 1080, [0, 0, 0, 255]);
        for y in 0..1080u32 {
            for x in 0..1920u32 {
                let idx = ((y as usize) * 1920 + (x as usize)) * 4;
                hires.rgba[idx] = ((x * 7 + y * 3) % 256) as u8;
                hires.rgba[idx + 1] = ((x * 13 + y * 5) % 256) as u8;
                hires.rgba[idx + 2] = ((x * 17 + y * 11) % 256) as u8;
                hires.rgba[idx + 3] = 255;
            }
        }
        let hires_png = encode_png(&hires).expect("encode hires");
        assert_eq!(png_dimensions(&hires_png), Some((1920, 1080)));
        let (overview_png, ow, oh) = prepare_vlm_overview_png(&hires_png, 1920, 1080, Some(1280))
            .expect("downscale 1080p")
            .expect("expected overview downscale");
        assert_eq!((ow, oh), (1280, 720));
        assert_eq!(png_dimensions(&overview_png), Some((1280, 720)));
        assert!(u64::from(ow) * u64::from(oh) < 1920 * 1080);

        // 3. 2x HiDPI Retina frame downscales to logical viewport even when max_long_edge is None.
        let (logical_png, lw, lh) = prepare_vlm_overview_png(&hires_png, 960, 540, None)
            .expect("downscale retina")
            .expect("expected retina downscale");
        assert_eq!((lw, lh), (960, 540));
        assert_eq!(png_dimensions(&logical_png), Some((960, 540)));
    }
}
