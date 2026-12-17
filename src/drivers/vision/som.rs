//! Pure-Rust Set-of-Mark (SoM) overlay renderer and desktop mark extractor.
//!
//! Draws high-contrast numbered badges and element bounding boxes directly into
//! an [`RgbaImage`] with zero external font/drawing dependencies and
//! `#![forbid(unsafe_code)]`.

use std::collections::HashSet;

use serde_json::Value;

use crate::core::session::MaskedSomMark;

use super::RgbaImage;

/// Maximum number of Set-of-Mark badges rendered onto one desktop frame so
/// dense toolbars stay readable without overwhelming the VLM.
pub const MAX_SOM_MARKS: usize = 64;

/// High-contrast color-blind-safe RGBA palette cycling across numbered badges.
const SOM_PALETTE: &[[u8; 4]] = &[
    [217, 48, 37, 255],  // crimson
    [26, 115, 232, 255], // cobalt
    [24, 128, 56, 255],  // emerald
    [227, 116, 0, 255],  // amber
    [132, 48, 206, 255], // purple
    [0, 123, 131, 255],  // teal
];

/// Compact 5x7 monochrome bitmap glyphs for ASCII digits `'0'..='9'`.
/// Each row packs 5 columns in the low 5 bits (MSB = left column).
const DIGIT_GLYPHS_5X7: [[u8; 7]; 10] = [
    // 0
    [
        0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
    ],
    // 1
    [
        0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ],
    // 2
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
    ],
    // 3
    [
        0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
    ],
    // 4
    [
        0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
    ],
    // 5
    [
        0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
    ],
    // 6
    [
        0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
    ],
    // 7
    [
        0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
    ],
    // 8
    [
        0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
    ],
    // 9
    [
        0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
    ],
];

fn is_som_interactive_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "button"
            | "edit"
            | "textbox"
            | "checkbox"
            | "radiobutton"
            | "radio"
            | "combobox"
            | "menuitem"
            | "menu"
            | "tabitem"
            | "tab"
            | "listitem"
            | "treeitem"
            | "hyperlink"
            | "link"
            | "slider"
            | "spinbutton"
            | "togglebutton"
            | "switch"
            | "scrollbar"
            | "splitbutton"
            | "dataitem"
    )
}

fn sanitize_static_label(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Extracts bounded, non-sensitive Set-of-Mark entries for interactive visible
/// desktop elements from a desktop snapshot JSON payload.
///
/// Never copies live editable `value` fields into `label`, and blanks `label`
/// when `is_password` is true.
pub fn extract_desktop_som_marks(
    snapshot: &Value,
    viewport_w: u32,
    viewport_h: u32,
    max_marks: usize,
) -> Vec<MaskedSomMark> {
    if viewport_w == 0 || viewport_h == 0 || max_marks == 0 {
        return Vec::new();
    }
    let Some(elements) = snapshot.get("elements").and_then(Value::as_array) else {
        return Vec::new();
    };
    let vp_w = f64::from(viewport_w);
    let vp_h = f64::from(viewport_h);
    let max_area = vp_w * vp_h * 0.85;

    let mut marks = Vec::with_capacity(elements.len().min(max_marks));
    let mut seen_boxes: HashSet<(i32, i32, i32, i32)> = HashSet::new();

    for el in elements {
        if marks.len() >= max_marks {
            break;
        }
        let Some(obj) = el.as_object() else {
            continue;
        };
        if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if role.is_empty() || !is_som_interactive_role(role) {
            continue;
        }
        let Some(bounds) = obj.get("bounds").and_then(Value::as_object) else {
            continue;
        };
        let (Some(bx), Some(by), Some(bw), Some(bh)) = (
            bounds.get("x").and_then(Value::as_f64),
            bounds.get("y").and_then(Value::as_f64),
            bounds.get("width").and_then(Value::as_f64),
            bounds.get("height").and_then(Value::as_f64),
        ) else {
            continue;
        };
        if !bx.is_finite() || !by.is_finite() || !bw.is_finite() || !bh.is_finite() {
            continue;
        }
        if bw < 4.0 || bh < 4.0 {
            continue;
        }

        // Clip bounding box to the visible viewport rectangle.
        let x1 = bx.clamp(0.0, vp_w);
        let y1 = by.clamp(0.0, vp_h);
        let x2 = (bx + bw).clamp(0.0, vp_w);
        let y2 = (by + bh).clamp(0.0, vp_h);
        let cw = x2 - x1;
        let ch = y2 - y1;
        if cw < 4.0 || ch < 4.0 || (cw * ch) > max_area {
            continue;
        }

        #[allow(clippy::cast_possible_truncation)]
        // Clamped within viewport dimensions before integer dedup key.
        let dedup_key = (
            x1.round() as i32,
            y1.round() as i32,
            cw.round() as i32,
            ch.round() as i32,
        );
        if !seen_boxes.insert(dedup_key) {
            continue;
        }

        let is_password = obj.get("is_password").and_then(Value::as_bool) == Some(true);
        let label = if is_password {
            String::new()
        } else {
            obj.get("name")
                .and_then(Value::as_str)
                .map(|s| sanitize_static_label(s, 48))
                .unwrap_or_default()
        };
        let ref_id = obj
            .get("ref")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        marks.push(MaskedSomMark {
            id: marks.len() + 1,
            ref_id,
            role: role.to_string(),
            label,
            x: x1,
            y: y1,
            width: cw,
            height: ch,
        });
    }

    marks
}

#[derive(Clone, Copy)]
struct PixelRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl PixelRect {
    fn intersects(self, other: Self) -> bool {
        self.x < other.x.saturating_add(other.w)
            && other.x < self.x.saturating_add(self.w)
            && self.y < other.y.saturating_add(other.h)
            && other.y < self.y.saturating_add(self.h)
    }
}

fn set_pixel(img: &mut RgbaImage, x: u32, y: u32, color: [u8; 4]) {
    if x >= img.width || y >= img.height {
        return;
    }
    let idx = ((y as usize) * (img.width as usize) + (x as usize)) * 4;
    if idx + 4 <= img.rgba.len() {
        img.rgba[idx..idx + 4].copy_from_slice(&color);
    }
}

fn fill_rect(img: &mut RgbaImage, rect: PixelRect, color: [u8; 4]) {
    let x_end = rect.x.saturating_add(rect.w).min(img.width);
    let y_end = rect.y.saturating_add(rect.h).min(img.height);
    for y in rect.y.min(img.height)..y_end {
        for x in rect.x.min(img.width)..x_end {
            set_pixel(img, x, y, color);
        }
    }
}

fn stroke_rect(img: &mut RgbaImage, rect: PixelRect, thickness: u32, color: [u8; 4]) {
    if rect.w == 0 || rect.h == 0 || thickness == 0 {
        return;
    }
    let t = thickness.min(rect.w).min(rect.h);
    fill_rect(
        img,
        PixelRect {
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: t,
        },
        color,
    );
    fill_rect(
        img,
        PixelRect {
            x: rect.x,
            y: rect.y.saturating_add(rect.h).saturating_sub(t),
            w: rect.w,
            h: t,
        },
        color,
    );
    fill_rect(
        img,
        PixelRect {
            x: rect.x,
            y: rect.y,
            w: t,
            h: rect.h,
        },
        color,
    );
    fill_rect(
        img,
        PixelRect {
            x: rect.x.saturating_add(rect.w).saturating_sub(t),
            y: rect.y,
            w: t,
            h: rect.h,
        },
        color,
    );
}

fn draw_digit(img: &mut RgbaImage, x: u32, y: u32, digit: u8, scale: u32, color: [u8; 4]) {
    let Some(glyph) = DIGIT_GLYPHS_5X7.get(digit as usize) else {
        return;
    };
    for (row_idx, &row_bits) in glyph.iter().enumerate() {
        for col_idx in 0..5u32 {
            if (row_bits >> (4 - col_idx)) & 1 != 0 {
                fill_rect(
                    img,
                    PixelRect {
                        x: x.saturating_add(col_idx * scale),
                        y: y.saturating_add((row_idx as u32) * scale),
                        w: scale,
                        h: scale,
                    },
                    color,
                );
            }
        }
    }
}

fn place_badge_rect(
    box_rect: PixelRect,
    badge_size: (u32, u32),
    canvas: (u32, u32),
    occupied: &[PixelRect],
) -> PixelRect {
    let (badge_w, badge_h) = badge_size;
    let (img_w, img_h) = canvas;
    let preferred_x = box_rect.x;
    let preferred_y = box_rect.y;
    let max_x = img_w.saturating_sub(badge_w);
    let max_y = img_h.saturating_sub(badge_h);
    let candidates = [
        (preferred_x.min(max_x), preferred_y.min(max_y)),
        (
            box_rect
                .x
                .saturating_add(box_rect.w)
                .saturating_sub(badge_w)
                .min(max_x),
            preferred_y.min(max_y),
        ),
        (
            preferred_x.min(max_x),
            box_rect
                .y
                .saturating_add(box_rect.h)
                .saturating_sub(badge_h)
                .min(max_y),
        ),
        (
            preferred_x.min(max_x),
            preferred_y.saturating_sub(badge_h).min(max_y),
        ),
        (
            preferred_x.saturating_add(badge_w + 2).min(max_x),
            preferred_y.min(max_y),
        ),
    ];
    for (cx, cy) in candidates {
        let rect = PixelRect {
            x: cx,
            y: cy,
            w: badge_w,
            h: badge_h,
        };
        if !occupied.iter().any(|existing| existing.intersects(rect)) {
            return rect;
        }
    }
    PixelRect {
        x: preferred_x.min(max_x),
        y: preferred_y.min(max_y),
        w: badge_w,
        h: badge_h,
    }
}

/// Renders Set-of-Mark bounding boxes and numbered pill badges directly onto `image`.
///
/// Automatically scales logical `marks` coordinates to `image` raster pixels
/// (supporting both 1x and HiDPI captures) and avoids badge collisions.
pub fn render_som_overlays(
    image: &mut RgbaImage,
    logical_width: u32,
    logical_height: u32,
    marks: &[MaskedSomMark],
) {
    if image.width == 0 || image.height == 0 || marks.is_empty() {
        return;
    }
    let scale_x = f64::from(image.width) / f64::from(logical_width.max(1));
    let scale_y = f64::from(image.height) / f64::from(logical_height.max(1));
    let font_scale = if scale_x >= 1.75 || scale_y >= 1.75 {
        2u32
    } else {
        1u32
    };
    let border_px = (2 * font_scale).min(4);
    let pad_x = 3 * font_scale;
    let pad_y = 2 * font_scale;
    let glyph_w = 5 * font_scale;
    let glyph_h = 7 * font_scale;
    let glyph_gap = font_scale;

    let mut occupied_badges: Vec<PixelRect> = Vec::with_capacity(marks.len());

    // Pass 1: draw element bounding box outlines first so badges always render cleanly on top.
    let mut scaled_boxes: Vec<(PixelRect, [u8; 4])> = Vec::with_capacity(marks.len());
    for (idx, mark) in marks.iter().enumerate() {
        let color = SOM_PALETTE[idx % SOM_PALETTE.len()];
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped strictly to [0, image.width - 1].
        let rx = (mark.x * scale_x)
            .round()
            .clamp(0.0, f64::from(image.width.saturating_sub(1))) as u32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped strictly to [0, image.height - 1].
        let ry = (mark.y * scale_y)
            .round()
            .clamp(0.0, f64::from(image.height.saturating_sub(1))) as u32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to remaining image bounds.
        let rw = (mark.width * scale_x)
            .round()
            .clamp(1.0, f64::from(image.width.saturating_sub(rx).max(1))) as u32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to remaining image bounds.
        let rh = (mark.height * scale_y)
            .round()
            .clamp(1.0, f64::from(image.height.saturating_sub(ry).max(1))) as u32;
        let rect = PixelRect {
            x: rx,
            y: ry,
            w: rw,
            h: rh,
        };
        stroke_rect(image, rect, border_px, color);
        scaled_boxes.push((rect, color));
    }

    // Pass 2: draw high-contrast numbered pill badges on top.
    for (mark, (box_rect, color)) in marks.iter().zip(scaled_boxes.iter()) {
        let id_str = mark.id.to_string();
        let digits: Vec<u8> = id_str
            .bytes()
            .filter_map(|b| b.checked_sub(b'0').filter(|&d| d <= 9))
            .collect();
        if digits.is_empty() {
            continue;
        }
        let text_w =
            (digits.len() as u32) * glyph_w + (digits.len().saturating_sub(1) as u32) * glyph_gap;
        let badge_w = text_w + pad_x * 2 + 2;
        let badge_h = glyph_h + pad_y * 2 + 2;
        let badge = place_badge_rect(
            *box_rect,
            (badge_w, badge_h),
            (image.width, image.height),
            &occupied_badges,
        );
        occupied_badges.push(badge);

        // White outer outline + colored pill fill + crisp white digits.
        fill_rect(image, badge, [255, 255, 255, 255]);
        let inner = PixelRect {
            x: badge.x.saturating_add(1),
            y: badge.y.saturating_add(1),
            w: badge.w.saturating_sub(2),
            h: badge.h.saturating_sub(2),
        };
        fill_rect(image, inner, *color);

        let mut cursor_x = inner.x.saturating_add(pad_x);
        let cursor_y = inner.y.saturating_add(pad_y);
        for d in digits {
            draw_digit(
                image,
                cursor_x,
                cursor_y,
                d,
                font_scale,
                [255, 255, 255, 255],
            );
            cursor_x = cursor_x.saturating_add(glyph_w + glyph_gap);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_desktop_som_marks_filters_non_interactive_oversized_and_protects_secrets() {
        let snap = json!({
            "elements": [
                {
                    "ref": "e1",
                    "role": "Window",
                    "name": "Full App",
                    "bounds": { "x": 0, "y": 0, "width": 1280, "height": 800 },
                    "enabled": true,
                    "is_password": false
                },
                {
                    "ref": "e2",
                    "role": "Button",
                    "name": "  Save   Document  ",
                    "value": "never-copied",
                    "bounds": { "x": 100, "y": 40, "width": 80, "height": 30 },
                    "enabled": true,
                    "is_password": false
                },
                {
                    "ref": "e3",
                    "role": "Button",
                    "name": "Duplicate Save",
                    "bounds": { "x": 100, "y": 40, "width": 80, "height": 30 },
                    "enabled": true,
                    "is_password": false
                },
                {
                    "ref": "e4",
                    "role": "Edit",
                    "name": "Password Field",
                    "value": "super-secret-pw",
                    "bounds": { "x": 100, "y": 100, "width": 200, "height": 28 },
                    "enabled": true,
                    "is_password": true
                },
                {
                    "ref": "e5",
                    "role": "Edit",
                    "name": "Search Box",
                    "value": "live-user-input-must-not-leak",
                    "bounds": { "x": 100, "y": 150, "width": 220, "height": 28 },
                    "enabled": true,
                    "is_password": false
                },
                {
                    "ref": "e6",
                    "role": "Button",
                    "name": "Disabled Action",
                    "bounds": { "x": 300, "y": 40, "width": 60, "height": 24 },
                    "enabled": false,
                    "is_password": false
                }
            ]
        });

        let marks = extract_desktop_som_marks(&snap, 1280, 800, MAX_SOM_MARKS);
        assert_eq!(marks.len(), 3);
        assert_eq!(marks[0].id, 1);
        assert_eq!(marks[0].ref_id.as_deref(), Some("e2"));
        assert_eq!(marks[0].label, "Save Document");
        assert_eq!(marks[1].id, 2);
        assert_eq!(marks[1].ref_id.as_deref(), Some("e4"));
        assert_eq!(marks[1].label, "");
        assert_eq!(marks[2].id, 3);
        assert_eq!(marks[2].ref_id.as_deref(), Some("e5"));
        assert_eq!(marks[2].label, "Search Box");
        assert!(!marks[2].label.contains("live-user-input"));
    }

    #[test]
    fn render_som_overlays_draws_visible_borders_and_badges_without_panic() {
        let mut img = RgbaImage {
            width: 320,
            height: 200,
            rgba: vec![20, 20, 20, 255].repeat(320 * 200),
        };
        let marks = vec![
            MaskedSomMark {
                id: 1,
                ref_id: Some("e1".to_string()),
                role: "Button".to_string(),
                label: "OK".to_string(),
                x: 20.0,
                y: 30.0,
                width: 60.0,
                height: 24.0,
            },
            MaskedSomMark {
                id: 12,
                ref_id: Some("e2".to_string()),
                role: "Edit".to_string(),
                label: "Query".to_string(),
                x: 24.0,
                y: 34.0,
                width: 90.0,
                height: 28.0,
            },
        ];
        render_som_overlays(&mut img, 320, 200, &marks);

        // Verify badge 1 drew white outer pixel + crimson interior pixel inside its pill.
        let p_outline: usize = (30 * 320 + 20) * 4;
        assert_eq!(&img.rgba[p_outline..p_outline + 4], &[255, 255, 255, 255]);
        let p_fill: usize = (31 * 320 + 21) * 4;
        assert_eq!(&img.rgba[p_fill..p_fill + 4], &SOM_PALETTE[0]);
    }
}
