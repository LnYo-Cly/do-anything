//! In-memory desktop frame capture, zero-dependency Baseline JPEG encoding,
//! and lightweight frame-change detection (`--features desktop`).
//!
//! Designed for high-frequency real-time observation and embedded Rust callers
//! without disk I/O round-trips or heavy image-processing dependencies.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::registry::StepError;
use crate::drivers::vision;

use super::DesktopSession;

/// Default per-channel delta ignored during frame diffing (filters subpixel/clock jitter).
pub const DEFAULT_DIFF_CHANNEL_TOLERANCE: u8 = 12;
/// Default pixel sampling stride during frame diffing (`2` checks every 2nd pixel in X and Y).
pub const DEFAULT_DIFF_SAMPLE_STRIDE: u32 = 2;
/// Default minimum fraction of changed samples (`0.0..=1.0`) required to mark a frame changed.
pub const DEFAULT_DIFF_CHANGE_THRESHOLD: f64 = 0.005;

/// Output wire format for [`CapturedFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureFormat {
    /// Raw 8-bit-per-channel RGBA (`width * height * 4` bytes).
    Rgba,
    /// Baseline JFIF JPEG encoded at `quality` (`1..=100`).
    Jpeg { quality: u8 },
}

/// Raw RGBA desktop frame held in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameBuffer {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Row-major RGBA8 pixel bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
    /// Capture timestamp in Unix epoch milliseconds.
    pub captured_at_ms: u64,
    /// Whether sensitive inputs (`Edit` / `IsPassword`) were masked in this frame.
    pub masked: bool,
}

/// Encoded or raw desktop frame returned by [`DesktopSession::capture_frame_jpeg`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Capture timestamp in Unix epoch milliseconds.
    pub captured_at_ms: u64,
    /// Whether sensitive inputs (`Edit` / `IsPassword`) were masked in this frame.
    pub masked: bool,
    /// Encoding format of `bytes`.
    pub format: CaptureFormat,
    /// Raw RGBA or encoded JPEG bytes.
    pub bytes: Vec<u8>,
}

/// Bounding box of changed pixels detected between two [`FrameBuffer`] snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRegion {
    /// Leftmost changed pixel X coordinate.
    pub x: u32,
    /// Topmost changed pixel Y coordinate.
    pub y: u32,
    /// Width of the dirty bounding box in pixels.
    pub width: u32,
    /// Height of the dirty bounding box in pixels.
    pub height: u32,
}

/// Tuning parameters for [`FrameBuffer::diff`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDiffOptions {
    /// Maximum per-channel RGB delta still treated as unchanged.
    pub channel_tolerance: u8,
    /// Sampling stride in pixels (`>= 1`). Higher values trade precision for speed.
    pub sample_stride: u32,
    /// Minimum `changed_ratio` (`0.0..=1.0`) required to set `changed == true`.
    pub change_threshold: f64,
}

impl Default for FrameDiffOptions {
    fn default() -> Self {
        Self {
            channel_tolerance: DEFAULT_DIFF_CHANNEL_TOLERANCE,
            sample_stride: DEFAULT_DIFF_SAMPLE_STRIDE,
            change_threshold: DEFAULT_DIFF_CHANGE_THRESHOLD,
        }
    }
}

/// Result of comparing two [`FrameBuffer`] frames with [`FrameBuffer::diff`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDiff {
    /// Whether `changed_ratio >= options.change_threshold` (or dimensions differed).
    pub changed: bool,
    /// Fraction of sampled pixels that exceeded `channel_tolerance` (`0.0..=1.0`).
    pub changed_ratio: f64,
    /// Number of sampled pixels that changed.
    pub changed_samples: usize,
    /// Total number of sampled pixels compared.
    pub total_samples: usize,
    /// Mean absolute per-channel RGB difference across all sampled pixels (`0.0..=255.0`).
    pub mean_abs_diff: f64,
    /// Bounding box covering all changed samples, or `None` when no sample changed.
    pub dirty_bounds: Option<DirtyRegion>,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

impl FrameBuffer {
    /// Validates dimensions and RGBA buffer length and constructs a [`FrameBuffer`].
    pub fn new(width: u32, height: u32, rgba: Vec<u8>, masked: bool) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("frame dimensions `width` and `height` must be >= 1".to_string());
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "frame dimensions overflowed buffer size".to_string())?;
        if rgba.len() != expected {
            return Err(format!(
                "RGBA buffer length mismatch: expected {expected} bytes for {width}x{height}, got {}",
                rgba.len()
            ));
        }
        Ok(Self {
            width,
            height,
            rgba,
            captured_at_ms: now_epoch_ms(),
            masked,
        })
    }

    /// Encodes this RGBA frame as a standard Baseline JFIF JPEG (`quality` in `1..=100`).
    pub fn encode_jpeg(&self, quality: u8) -> Result<Vec<u8>, String> {
        encode_rgba_jpeg(&self.rgba, self.width, self.height, quality)
    }

    /// Computes a fast sampled visual diff against `other`.
    ///
    /// Returns an error if `options.sample_stride == 0` or `options.change_threshold` is
    /// non-finite or outside `0.0..=1.0`. If the two frames have different dimensions,
    /// returns `changed: true` with `changed_ratio: 1.0` covering the full current frame.
    pub fn diff(&self, other: &Self, options: FrameDiffOptions) -> Result<FrameDiff, String> {
        if options.sample_stride == 0 {
            return Err("`sample_stride` must be >= 1".to_string());
        }
        if !options.change_threshold.is_finite() || !(0.0..=1.0).contains(&options.change_threshold)
        {
            return Err("`change_threshold` must be finite and within 0.0..=1.0".to_string());
        }
        if self.width != other.width || self.height != other.height {
            return Ok(FrameDiff {
                changed: true,
                changed_ratio: 1.0,
                changed_samples: 1,
                total_samples: 1,
                mean_abs_diff: 255.0,
                dirty_bounds: Some(DirtyRegion {
                    x: 0,
                    y: 0,
                    width: self.width,
                    height: self.height,
                }),
            });
        }

        let stride = options.sample_stride;
        let tol = i32::from(options.channel_tolerance);
        let row_bytes = self.width as usize * 4;
        let mut total_samples = 0usize;
        let mut changed_samples = 0usize;
        let mut total_abs_diff = 0u64;
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;

        let mut y = 0u32;
        while y < self.height {
            let row_off = y as usize * row_bytes;
            let mut x = 0u32;
            while x < self.width {
                let idx = row_off + x as usize * 4;
                let dr = (i32::from(self.rgba[idx]) - i32::from(other.rgba[idx])).abs();
                let dg = (i32::from(self.rgba[idx + 1]) - i32::from(other.rgba[idx + 1])).abs();
                let db = (i32::from(self.rgba[idx + 2]) - i32::from(other.rgba[idx + 2])).abs();
                total_samples += 1;
                total_abs_diff += (dr + dg + db) as u64;
                if dr > tol || dg > tol || db > tol {
                    changed_samples += 1;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
                x = x.saturating_add(stride);
            }
            y = y.saturating_add(stride);
        }

        let ratio = if total_samples == 0 {
            0.0
        } else {
            changed_samples as f64 / total_samples as f64
        };
        let mean_abs_diff = if total_samples == 0 {
            0.0
        } else {
            total_abs_diff as f64 / (total_samples as f64 * 3.0)
        };
        let dirty_bounds = (changed_samples > 0).then(|| DirtyRegion {
            x: min_x,
            y: min_y,
            width: (max_x - min_x + 1).min(self.width - min_x),
            height: (max_y - min_y + 1).min(self.height - min_y),
        });

        Ok(FrameDiff {
            changed: changed_samples > 0 && ratio >= options.change_threshold,
            changed_ratio: ratio,
            changed_samples,
            total_samples,
            mean_abs_diff,
            dirty_bounds,
        })
    }
}

pub(super) fn capture_session_rgba(
    session: &mut DesktopSession,
    mask_inputs: bool,
) -> Result<vision::RgbaImage, StepError> {
    let cap = session
        .active_mut()?
        .viewport_capture(mask_inputs)
        .map_err(|msg| {
            if msg.contains("unsupported") || msg.contains("no active desktop") {
                StepError::Environment(msg)
            } else {
                StepError::Execution(msg)
            }
        })?
        .ok_or_else(|| {
            StepError::Environment(
                "desktop backend returned no window capture for visual locator".to_string(),
            )
        })?;
    vision::decode_png(&cap.png).map_err(|err| {
        StepError::Execution(format!(
            "failed to decode captured desktop window PNG: {err}"
        ))
    })
}

impl DesktopSession {
    /// Captures the active desktop window or screen directly into an in-memory RGBA [`FrameBuffer`].
    pub fn capture_frame_rgba(&mut self, mask_inputs: bool) -> Result<FrameBuffer, StepError> {
        let img = capture_session_rgba(self, mask_inputs)?;
        FrameBuffer::new(img.width, img.height, img.rgba, mask_inputs).map_err(StepError::Execution)
    }

    /// Captures the active desktop surface and encodes it in memory as Baseline JPEG (`1..=100`).
    pub fn capture_frame_jpeg(
        &mut self,
        mask_inputs: bool,
        quality: u8,
    ) -> Result<CapturedFrame, StepError> {
        let frame = self.capture_frame_rgba(mask_inputs)?;
        let bytes = frame.encode_jpeg(quality).map_err(StepError::Execution)?;
        Ok(CapturedFrame {
            width: frame.width,
            height: frame.height,
            captured_at_ms: frame.captured_at_ms,
            masked: frame.masked,
            format: CaptureFormat::Jpeg { quality },
            bytes,
        })
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency Baseline JFIF JPEG encoder (YCbCr 4:4:4, 8x8 DCT, Annex K)
// ---------------------------------------------------------------------------

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const STD_LUMA_QUANT: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const STD_CHROMA_QUANT: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_LUMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_CHROMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

fn scale_quant_table(base: &[u8; 64], quality: u8) -> [u8; 64] {
    let q = u32::from(quality);
    let scale = if q < 50 { 5000 / q } else { 200 - q * 2 };
    let mut out = [1u8; 64];
    for (idx, &v) in base.iter().enumerate() {
        let scaled = ((u32::from(v) * scale) + 50) / 100;
        out[idx] = scaled.clamp(1, 255) as u8;
    }
    out
}

fn build_huffman_table(bits: &[u8; 16], vals: &[u8]) -> [(u16, u8); 256] {
    let mut table = [(0u16, 0u8); 256];
    let mut code = 0u16;
    let mut val_idx = 0usize;
    for (len_minus_1, &count) in bits.iter().enumerate() {
        let len = (len_minus_1 + 1) as u8;
        for _ in 0..count {
            if let Some(&sym) = vals.get(val_idx) {
                table[sym as usize] = (code, len);
                val_idx += 1;
            }
            code = code.wrapping_add(1);
        }
        code <<= 1;
    }
    table
}

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    bit_buf: u32,
    bit_count: u8,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn write_bits(&mut self, value: u16, nbits: u8) {
        if nbits == 0 {
            return;
        }
        let mask = (1u32 << nbits) - 1;
        self.bit_buf = (self.bit_buf << nbits) | (u32::from(value) & mask);
        self.bit_count += nbits;
        while self.bit_count >= 8 {
            self.bit_count -= 8;
            let byte = ((self.bit_buf >> self.bit_count) & 0xff) as u8;
            self.out.push(byte);
            if byte == 0xff {
                self.out.push(0x00);
            }
        }
    }

    fn flush(&mut self) {
        if self.bit_count > 0 {
            let pad = 8 - self.bit_count;
            self.write_bits((1u16 << pad) - 1, pad);
        }
    }
}

fn bit_category(value: i32) -> (u8, u16) {
    if value == 0 {
        return (0, 0);
    }
    let abs = value.unsigned_abs();
    let cat = (32 - abs.leading_zeros()) as u8;
    let bits = if value > 0 {
        value as u16
    } else {
        ((1i32 << cat) - 1 + value) as u16
    };
    (cat, bits)
}

fn dct_8x8(block: &[f32; 64], cos_table: &[[f32; 8]; 8]) -> [f32; 64] {
    let mut tmp = [0.0f32; 64];
    let mut out = [0.0f32; 64];
    for r in 0..8 {
        for u in 0..8 {
            let mut sum = 0.0f32;
            for c in 0..8 {
                sum += block[r * 8 + c] * cos_table[c][u];
            }
            let alpha = if u == 0 {
                std::f32::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            tmp[r * 8 + u] = 0.5 * alpha * sum;
        }
    }
    for u in 0..8 {
        for v in 0..8 {
            let mut sum = 0.0f32;
            for r in 0..8 {
                sum += tmp[r * 8 + u] * cos_table[r][v];
            }
            let alpha = if v == 0 {
                std::f32::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            out[v * 8 + u] = 0.5 * alpha * sum;
        }
    }
    out
}

fn encode_block(
    block: &[f32; 64],
    cos_table: &[[f32; 8]; 8],
    quant: &[u8; 64],
    dc_huff: &[(u16, u8); 256],
    ac_huff: &[(u16, u8); 256],
    prev_dc: &mut i32,
    bw: &mut BitWriter<'_>,
) {
    let coeffs = dct_8x8(block, cos_table);
    let mut zz = [0i32; 64];
    for i in 0..64 {
        let q = f32::from(quant[ZIGZAG[i]]);
        zz[i] = (coeffs[ZIGZAG[i]] / q).round() as i32;
    }

    let dc_diff = zz[0] - *prev_dc;
    *prev_dc = zz[0];
    let (cat, bits) = bit_category(dc_diff);
    let (h_code, h_len) = dc_huff[cat as usize];
    bw.write_bits(h_code, h_len);
    bw.write_bits(bits, cat);

    let mut zero_run = 0u8;
    for &ac in &zz[1..] {
        if ac == 0 {
            zero_run += 1;
        } else {
            while zero_run >= 16 {
                let (z_code, z_len) = ac_huff[0xf0];
                bw.write_bits(z_code, z_len);
                zero_run -= 16;
            }
            let (cat, bits) = bit_category(ac);
            let sym = (zero_run << 4) | cat;
            let (h_code, h_len) = ac_huff[sym as usize];
            bw.write_bits(h_code, h_len);
            bw.write_bits(bits, cat);
            zero_run = 0;
        }
    }
    if zero_run > 0 {
        let (eob_code, eob_len) = ac_huff[0x00];
        bw.write_bits(eob_code, eob_len);
    }
}

fn write_dqt(out: &mut Vec<u8>, id: u8, quant: &[u8; 64]) {
    out.extend_from_slice(&[0xff, 0xdb, 0x00, 67, id]);
    for &idx in &ZIGZAG {
        out.push(quant[idx]);
    }
}

fn write_dht(out: &mut Vec<u8>, class_id: u8, bits: &[u8; 16], vals: &[u8]) {
    let len = (19 + vals.len()) as u16;
    out.extend_from_slice(&[0xff, 0xc4]);
    out.extend_from_slice(&len.to_be_bytes());
    out.push(class_id);
    out.extend_from_slice(bits);
    out.extend_from_slice(vals);
}

/// Encodes an RGBA8 image into a Baseline JFIF JPEG byte vector (`quality` in `1..=100`).
pub fn encode_rgba_jpeg(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("JPEG dimensions `width` and `height` must be >= 1".to_string());
    }
    if width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return Err("JPEG dimensions exceed 65535px JFIF limit".to_string());
    }
    if quality == 0 || quality > 100 {
        return Err(format!("invalid JPEG quality {quality}; expected 1..=100"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "JPEG dimensions overflowed buffer size".to_string())?;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA buffer length mismatch: expected {expected} bytes for {width}x{height}, got {}",
            rgba.len()
        ));
    }

    let luma_q = scale_quant_table(&STD_LUMA_QUANT, quality);
    let chroma_q = scale_quant_table(&STD_CHROMA_QUANT, quality);
    let dc_luma = build_huffman_table(&DC_LUMA_BITS, &DC_LUMA_VALS);
    let dc_chroma = build_huffman_table(&DC_CHROMA_BITS, &DC_CHROMA_VALS);
    let ac_luma = build_huffman_table(&AC_LUMA_BITS, &AC_LUMA_VALS);
    let ac_chroma = build_huffman_table(&AC_CHROMA_BITS, &AC_CHROMA_VALS);

    let mut cos_table = [[0.0f32; 8]; 8];
    for (x, row) in cos_table.iter_mut().enumerate() {
        for (u, slot) in row.iter_mut().enumerate() {
            *slot = (((2 * x + 1) * u) as f32 * std::f32::consts::PI / 16.0).cos();
        }
    }

    let mut out = Vec::with_capacity((expected / 8).max(1024));
    // SOI + APP0 (JFIF 1.01)
    out.extend_from_slice(&[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00,
    ]);
    write_dqt(&mut out, 0, &luma_q);
    write_dqt(&mut out, 1, &chroma_q);
    // SOF0 (Baseline DCT, 8-bit, 3 components, 4:4:4)
    let w16 = (width as u16).to_be_bytes();
    let h16 = (height as u16).to_be_bytes();
    out.extend_from_slice(&[
        0xff, 0xc0, 0x00, 17, 8, h16[0], h16[1], w16[0], w16[1], 3, 1, 0x11, 0, 2, 0x11, 1, 3,
        0x11, 1,
    ]);
    write_dht(&mut out, 0x00, &DC_LUMA_BITS, &DC_LUMA_VALS);
    write_dht(&mut out, 0x10, &AC_LUMA_BITS, &AC_LUMA_VALS);
    write_dht(&mut out, 0x01, &DC_CHROMA_BITS, &DC_CHROMA_VALS);
    write_dht(&mut out, 0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALS);
    // SOS
    out.extend_from_slice(&[
        0xff, 0xda, 0x00, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0x00, 0x3f, 0x00,
    ]);

    let mut bw = BitWriter::new(&mut out);
    let mut prev_y = 0i32;
    let mut prev_cb = 0i32;
    let mut prev_cr = 0i32;
    let mut y_blk = [0.0f32; 64];
    let mut cb_blk = [0.0f32; 64];
    let mut cr_blk = [0.0f32; 64];

    let row_bytes = width as usize * 4;
    let mut by = 0u32;
    while by < height {
        let mut bx = 0u32;
        while bx < width {
            for dy in 0..8u32 {
                let sy = (by + dy).min(height - 1) as usize;
                let row_off = sy * row_bytes;
                for dx in 0..8u32 {
                    let sx = (bx + dx).min(width - 1) as usize;
                    let idx = row_off + sx * 4;
                    let r = f32::from(rgba[idx]);
                    let g = f32::from(rgba[idx + 1]);
                    let b = f32::from(rgba[idx + 2]);
                    let slot = (dy * 8 + dx) as usize;
                    y_blk[slot] = 0.299 * r + 0.587 * g + 0.114 * b - 128.0;
                    cb_blk[slot] = -0.168736 * r - 0.331264 * g + 0.5 * b;
                    cr_blk[slot] = 0.5 * r - 0.418688 * g - 0.081312 * b;
                }
            }
            encode_block(
                &y_blk,
                &cos_table,
                &luma_q,
                &dc_luma,
                &ac_luma,
                &mut prev_y,
                &mut bw,
            );
            encode_block(
                &cb_blk,
                &cos_table,
                &chroma_q,
                &dc_chroma,
                &ac_chroma,
                &mut prev_cb,
                &mut bw,
            );
            encode_block(
                &cr_blk,
                &cos_table,
                &chroma_q,
                &dc_chroma,
                &ac_chroma,
                &mut prev_cr,
                &mut bw,
            );
            bx += 8;
        }
        by += 8;
    }
    bw.flush();
    // EOI
    out.extend_from_slice(&[0xff, 0xd9]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(width: u32, height: u32, rgba_pixel: [u8; 4]) -> FrameBuffer {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            rgba.extend_from_slice(&rgba_pixel);
        }
        FrameBuffer::new(width, height, rgba, true).expect("valid frame")
    }

    #[test]
    fn frame_buffer_validates_dimensions_and_length() {
        assert!(FrameBuffer::new(0, 10, vec![], true).is_err());
        assert!(FrameBuffer::new(10, 0, vec![], true).is_err());
        assert!(FrameBuffer::new(2, 2, vec![0; 12], true).is_err());
        let ok = FrameBuffer::new(2, 2, vec![255; 16], false).expect("valid 2x2");
        assert_eq!(ok.width, 2);
        assert_eq!(ok.height, 2);
        assert!(!ok.masked);
    }

    #[test]
    fn frame_diff_detects_identical_jitter_and_dirty_region() {
        let base = solid_frame(32, 32, [100, 120, 140, 255]);
        let identical = base.clone();
        let d0 = base
            .diff(&identical, FrameDiffOptions::default())
            .expect("identical diff");
        assert!(!d0.changed);
        assert_eq!(d0.changed_samples, 0);
        assert!(d0.dirty_bounds.is_none());

        // Minor noise within default channel tolerance (12) is ignored.
        let jitter = solid_frame(32, 32, [105, 115, 145, 255]);
        let dj = base
            .diff(&jitter, FrameDiffOptions::default())
            .expect("jitter diff");
        assert!(!dj.changed);
        assert_eq!(dj.changed_samples, 0);

        // Paint a 6x6 red patch at (10, 12).
        let mut mutated = base.clone();
        for y in 12..18 {
            for x in 10..16 {
                let idx = (y * 32 + x) * 4;
                mutated.rgba[idx] = 250;
                mutated.rgba[idx + 1] = 10;
                mutated.rgba[idx + 2] = 10;
            }
        }
        let dm = mutated
            .diff(
                &base,
                FrameDiffOptions {
                    channel_tolerance: 12,
                    sample_stride: 1,
                    change_threshold: 0.01,
                },
            )
            .expect("mutated diff");
        assert!(dm.changed);
        assert_eq!(dm.changed_samples, 36);
        assert_eq!(
            dm.dirty_bounds,
            Some(DirtyRegion {
                x: 10,
                y: 12,
                width: 6,
                height: 6,
            })
        );
    }

    #[test]
    fn frame_diff_handles_dimension_mismatch_and_invalid_options() {
        let a = solid_frame(16, 16, [0, 0, 0, 255]);
        let b = solid_frame(20, 16, [0, 0, 0, 255]);
        let d = a.diff(&b, FrameDiffOptions::default()).expect("mismatch");
        assert!(d.changed);
        assert_eq!(d.changed_ratio, 1.0);
        assert!(
            a.diff(
                &a,
                FrameDiffOptions {
                    sample_stride: 0,
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            a.diff(
                &a,
                FrameDiffOptions {
                    change_threshold: 1.5,
                    ..Default::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn encode_rgba_jpeg_produces_valid_jfif_and_respects_quality() {
        let mut rgba = Vec::with_capacity(29 * 19 * 4);
        for y in 0..19u32 {
            for x in 0..29u32 {
                rgba.extend_from_slice(&[
                    ((x * 9) % 255) as u8,
                    ((y * 13) % 255) as u8,
                    (((x + y) * 7) % 255) as u8,
                    255,
                ]);
            }
        }
        let frame = FrameBuffer::new(29, 19, rgba, true).expect("non-multiple-of-8 frame");
        let low = frame.encode_jpeg(25).expect("q25");
        let high = frame.encode_jpeg(95).expect("q95");
        assert!(low.starts_with(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(low.ends_with(&[0xff, 0xd9]));
        assert!(high.starts_with(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(high.ends_with(&[0xff, 0xd9]));
        assert!(
            high.len() > low.len(),
            "expected q95 ({}) > q25 ({})",
            high.len(),
            low.len()
        );
        assert!(frame.encode_jpeg(0).is_err());
        assert!(frame.encode_jpeg(101).is_err());
    }
}
