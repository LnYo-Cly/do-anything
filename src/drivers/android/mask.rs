//! Screenshot and UI-tree password masking for Android evidence and captures.
//!
//! Follows the masking contract from #36 and #45: any node whose `uiautomator`
//! attributes mark `password="true"` has its bounding rectangle painted solid
//! `#000000` in PNG captures and its `text` attribute cleared in persisted UI
//! XML failure dumps.

use std::io::{BufWriter, Cursor};

use super::dump::{Bounds, Node};

/// Paints solid `#000000` over every `password="true"` node rectangle present
/// in `nodes`.
///
/// Returns the original PNG bytes untouched with `masked_regions = 0` when no
/// password nodes exist, avoiding decode/re-encode overhead on normal screens.
pub(crate) fn mask_password_rects(
    png_bytes: &[u8],
    nodes: &[Node],
) -> Result<(Vec<u8>, usize), String> {
    let rects: Vec<Bounds> = nodes
        .iter()
        .filter(|node| node.password)
        .filter_map(|node| node.bounds)
        .filter(|bounds| bounds.width() > 0 && bounds.height() > 0)
        .collect();
    if rects.is_empty() {
        return Ok((png_bytes.to_vec(), 0));
    }

    let (width, height, mut rgba) = decode_png_to_rgba8(png_bytes)?;
    let mut masked = 0usize;
    for rect in rects {
        if paint_black_rect(&mut rgba, width, height, rect) {
            masked += 1;
        }
    }
    if masked == 0 {
        return Ok((png_bytes.to_vec(), 0));
    }
    let encoded = encode_rgba_png(&rgba, width, height)?;
    Ok((encoded, masked))
}

/// Clears non-empty `text="..."` attributes inside `<node ... password="true" ...>`
/// tags so persisted failure UI trees never expose typed passwords.
pub(crate) fn redact_password_xml(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut cursor = 0usize;
    while let Some(rel_start) = xml[cursor..].find("<node ") {
        let start = cursor + rel_start;
        out.push_str(&xml[cursor..start]);
        let Some(rel_end) = find_tag_end(&xml[start..]) else {
            out.push_str(&xml[start..]);
            return out;
        };
        let end = start + rel_end + 1;
        let tag = &xml[start..end];
        if tag.contains("password=\"true\"") {
            out.push_str(&strip_text_attr(tag));
        } else {
            out.push_str(tag);
        }
        cursor = end;
    }
    out.push_str(&xml[cursor..]);
    out
}

fn find_tag_end(slice: &str) -> Option<usize> {
    let mut in_quotes = false;
    for (idx, byte) in slice.bytes().enumerate() {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b'>' if !in_quotes => return Some(idx),
            _ => {}
        }
    }
    None
}

fn strip_text_attr(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let bytes = tag.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 6 <= bytes.len()
            && &bytes[i..i + 6] == b"text=\""
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
        {
            out.push_str("text=\"\"");
            i += 6;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let ch = tag[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn paint_black_rect(rgba: &mut [u8], width: u32, height: u32, rect: Bounds) -> bool {
    let max_x = i64::from(width);
    let max_y = i64::from(height);
    let x0 = rect.left.clamp(0, max_x) as u32;
    let y0 = rect.top.clamp(0, max_y) as u32;
    let x1 = rect.right.clamp(0, max_x) as u32;
    let y1 = rect.bottom.clamp(0, max_y) as u32;
    if x1 <= x0 || y1 <= y0 {
        return false;
    }
    let stride = (width as usize).saturating_mul(4);
    for y in y0..y1 {
        let row_start = (y as usize).saturating_mul(stride);
        for x in x0..x1 {
            let px = row_start.saturating_add((x as usize).saturating_mul(4));
            if let Some(slot) = rgba.get_mut(px..px + 4) {
                slot.copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    true
}

fn decode_png_to_rgba8(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("PNG decode header failed: {err}"))?;
    let buf_len = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflowed".to_string())?;
    let mut buf = vec![0u8; buf_len];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|err| format!("PNG decode frame failed: {err}"))?;
    buf.truncate(info.buffer_size());

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((buf.len() / 3) * 4);
            for rgb in buf.as_chunks::<3>().0 {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((buf.len() / 2) * 4);
            for ga in buf.as_chunks::<2>().0 {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(buf.len() * 4);
            for &g in &buf {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => {
            return Err(format!(
                "unsupported PNG color type `{other:?}` after RGBA expansion"
            ));
        }
    };
    Ok((info.width, info.height, rgba))
}

fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let expected_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if rgba.len() < expected_len {
        return Err("incomplete RGBA buffer for PNG encoding".to_string());
    }
    let mut png_bytes = Vec::new();
    {
        let writer = BufWriter::new(&mut png_bytes);
        let mut encoder = png::Encoder::new(writer, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png_writer = encoder
            .write_header()
            .map_err(|err| format!("PNG header error: {err}"))?;
        png_writer
            .write_image_data(&rgba[..expected_len])
            .map_err(|err| format!("PNG encode error: {err}"))?;
    }
    Ok(png_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_white_png(width: u32, height: u32) -> Vec<u8> {
        let rgba = vec![255u8; (width * height * 4) as usize];
        encode_rgba_png(&rgba, width, height).expect("test PNG must encode")
    }

    #[test]
    fn masks_password_bounds_solid_black_and_preserves_other_pixels() {
        let raw = sample_white_png(20, 20);
        let nodes = vec![
            Node {
                text: Some("Visible".to_string()),
                bounds: Some(Bounds {
                    left: 0,
                    top: 0,
                    right: 8,
                    bottom: 8,
                }),
                password: false,
                ..Node::default()
            },
            Node {
                text: Some("secret".to_string()),
                bounds: Some(Bounds {
                    left: 10,
                    top: 10,
                    right: 16,
                    bottom: 16,
                }),
                password: true,
                ..Node::default()
            },
        ];

        let (masked_png, count) = mask_password_rects(&raw, &nodes).expect("masking must succeed");
        assert_eq!(count, 1);

        let (w, h, rgba) = decode_png_to_rgba8(&masked_png).expect("masked PNG must decode");
        assert_eq!((w, h), (20, 20));
        // Inside password box (12, 12) -> solid black #000000
        let inside = ((12 * 20 + 12) * 4) as usize;
        assert_eq!(&rgba[inside..inside + 4], &[0, 0, 0, 255]);
        // Outside password box (2, 2) -> untouched white
        let outside = ((2 * 20 + 2) * 4) as usize;
        assert_eq!(&rgba[outside..outside + 4], &[255, 255, 255, 255]);
    }

    #[test]
    fn no_password_nodes_returns_bytes_untouched() {
        let raw = b"\x89PNG\r\n\x1a\nstub";
        let (out, count) = mask_password_rects(raw, &[]).expect("no-op mask must succeed");
        assert_eq!(count, 0);
        assert_eq!(out, raw);
    }

    #[test]
    fn redacts_password_text_in_failure_xml_only() {
        let xml = r#"<hierarchy><node text="Login" password="false" /><node text="s3cr3t!" resource-id="pw" password="true" content-desc="Password" /></hierarchy>"#;
        let redacted = redact_password_xml(xml);
        assert!(redacted.contains(r#"text="Login""#), "{redacted}");
        assert!(!redacted.contains("s3cr3t!"), "{redacted}");
        assert!(
            redacted.contains(r#"text="" resource-id="pw" password="true""#),
            "{redacted}"
        );
    }
}
