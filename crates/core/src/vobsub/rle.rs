//! VobSub RLE decoder.
//!
//! DVD subtitles use 2-bit RLE encoding with interlaced fields.

use super::{MAX_VOBSUB_IMAGE_PIXELS, SubtitlePacket, VobSubPalette};

/// Fill a horizontal RGBA span `[x_start..x_end]` inside a pre-zeroed scanline.
///
/// Skips `[0, 0, 0, 0]` spans (already zero-initialized), uses `slice::fill` for
/// monochrome RGBA bytes (e.g. opaque white), and fills 16-byte chunks otherwise.
#[inline]
pub(crate) fn fill_rgba_span(row: &mut [u8], x_start: usize, x_end: usize, color: [u8; 4]) {
    if color == [0, 0, 0, 0] || x_start >= x_end {
        return;
    }
    let Some(span) = row.get_mut(x_start * 4..x_end * 4) else {
        return;
    };
    if color[0] == color[1] && color[1] == color[2] && color[2] == color[3] {
        span.fill(color[0]);
        return;
    }
    let [r, g, b, a] = color;
    let quad = [r, g, b, a, r, g, b, a, r, g, b, a, r, g, b, a];
    let mut chunks16 = span.chunks_exact_mut(16);
    for chunk in &mut chunks16 {
        chunk.copy_from_slice(&quad);
    }
    for px in chunks16.into_remainder().chunks_exact_mut(4) {
        px.copy_from_slice(&color);
    }
}

/// Decode VobSub RLE-encoded bitmap and render to RGBA.
pub fn decode_vobsub_rle(
    packet: &SubtitlePacket,
    sub_data: &[u8],
    palette: &VobSubPalette,
) -> Vec<u8> {
    let width = packet.width as usize;
    let height = packet.height as usize;

    if width == 0 || height == 0 {
        return Vec::new();
    }

    let Some(pixel_count) = width.checked_mul(height) else {
        return Vec::new();
    };
    if pixel_count > MAX_VOBSUB_IMAGE_PIXELS {
        return Vec::new();
    }

    let Some(rgba_len) = pixel_count.checked_mul(4) else {
        return Vec::new();
    };

    // Allocate zero-initialized RGBA buffer
    let mut rgba = vec![0u8; rgba_len];

    // Build 4-color lookup table with alpha
    let mut colors = [[0u8; 4]; 4];
    for (i, color) in colors.iter_mut().enumerate() {
        let palette_color = palette.rgba[(packet.color_indices[i] & 0x0F) as usize];
        let alpha = ((packet.alpha_values[i] as u32 * 255) / 15) as u8;

        // Extract RGBA from packed u32 (little-endian: R, G, B, A)
        let bytes = palette_color.to_le_bytes();
        *color = [bytes[0], bytes[1], bytes[2], alpha];
    }

    // Decode even field (lines 0, 2, 4, ...)
    decode_field(
        packet.even_field_data(sub_data),
        &mut rgba,
        width,
        height,
        0,
        &colors,
    );

    // Decode odd field (lines 1, 3, 5, ...)
    decode_field(
        packet.odd_field_data(sub_data),
        &mut rgba,
        width,
        height,
        1,
        &colors,
    );

    rgba
}

/// Tightly cropped VobSub bitmap decoded directly from 2-bit RLE.
pub struct CroppedVobSubBitmap {
    /// Horizontal offset inside the packet's display rectangle.
    pub x_offset: u16,
    /// Vertical offset inside the packet's display rectangle.
    pub y_offset: u16,
    /// Tight cropped width (always > 0).
    pub width: u16,
    /// Tight cropped height (always > 0).
    pub height: u16,
    /// RGBA pixels of exact length `width * height * 4`.
    pub rgba: Vec<u8>,
    /// If all transparent palette entries share one RGBA value, holds that value
    /// so cropped debanding can sample outside the tight box bit-exactly.
    pub uniform_transparent_color: Option<[u8; 4]>,
}

/// 2-pass direct RLE tight-cropping decoder for VobSub packets without CHG_COLCON.
///
/// Pass 1 scans the interlaced even/odd fields without allocating any pixel buffer
/// to find the exact tight opaque bounding box.
/// Pass 2 allocates and decodes ONLY `(crop_w * crop_h * 4)` bytes.
///
/// Returns `None` if the packet is empty, oversized, or 100% transparent.
pub fn decode_vobsub_rle_cropped(
    packet: &SubtitlePacket,
    sub_data: &[u8],
    palette: &VobSubPalette,
) -> Option<CroppedVobSubBitmap> {
    let width = packet.width as usize;
    let height = packet.height as usize;

    if width == 0 || height == 0 {
        return None;
    }

    let pixel_count = width.checked_mul(height)?;
    if pixel_count > MAX_VOBSUB_IMAGE_PIXELS {
        return None;
    }

    // Build 4-color lookup table with alpha
    let mut colors = [[0u8; 4]; 4];
    let mut opaque = [false; 4];

    for i in 0..4 {
        let palette_color = palette.rgba[(packet.color_indices[i] & 0x0F) as usize];
        let alpha = ((packet.alpha_values[i] as u32 * 255) / 15) as u8;
        let bytes = palette_color.to_le_bytes();
        let color = [bytes[0], bytes[1], bytes[2], alpha];
        colors[i] = color;
        if alpha != 0 {
            opaque[i] = true;
        }
    }

    if !opaque.iter().any(|&v| v) {
        return None;
    }

    let even_field = packet.even_field_data(sub_data);
    let odd_field = packet.odd_field_data(sub_data);

    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut transparent_used_mask = 0u8;

    scan_field_bounds(
        even_field,
        width,
        height,
        0,
        &opaque,
        &mut min_x,
        &mut min_y,
        &mut max_x,
        &mut max_y,
        &mut transparent_used_mask,
    );
    scan_field_bounds(
        odd_field,
        width,
        height,
        1,
        &opaque,
        &mut min_x,
        &mut min_y,
        &mut max_x,
        &mut max_y,
        &mut transparent_used_mask,
    );

    if min_x == usize::MAX || max_x < min_x || max_y < min_y {
        return None;
    }

    let mut uniform_transparent: Option<[u8; 4]> = None;
    let mut multiple_transparent_colors = false;
    for i in 0..4 {
        if (transparent_used_mask & (1u8 << i)) != 0 {
            let color = colors[i];
            match uniform_transparent {
                None => uniform_transparent = Some(color),
                Some(prev) if prev != color => multiple_transparent_colors = true,
                _ => {}
            }
        }
    }

    let crop_w = max_x - min_x + 1;
    let crop_h = max_y - min_y + 1;
    let rgba_len = crop_w.checked_mul(crop_h)?.checked_mul(4)?;
    let mut rgba = vec![0u8; rgba_len];

    decode_field_cropped(
        even_field, &mut rgba, width, height, 0, min_x, min_y, crop_w, crop_h, &colors,
    );
    decode_field_cropped(
        odd_field, &mut rgba, width, height, 1, min_x, min_y, crop_w, crop_h, &colors,
    );

    let uniform_transparent_color = if multiple_transparent_colors {
        None
    } else {
        Some(uniform_transparent.unwrap_or([0, 0, 0, 0]))
    };

    Some(CroppedVobSubBitmap {
        x_offset: min_x as u16,
        y_offset: min_y as u16,
        width: crop_w as u16,
        height: crop_h as u16,
        rgba,
        uniform_transparent_color,
    })
}

/// Pass 1: Scan a single VobSub field to update tight opaque bounds and track
/// which transparent color indices actually appear in the field.
#[allow(clippy::too_many_arguments)]
fn scan_field_bounds(
    field_data: &[u8],
    width: usize,
    height: usize,
    start_line: usize,
    opaque: &[bool; 4],
    min_x: &mut usize,
    min_y: &mut usize,
    max_x: &mut usize,
    max_y: &mut usize,
    transparent_used_mask: &mut u8,
) {
    let mut byte_pos = 0usize;
    let mut nibble_pos = 0usize;
    let mut y = start_line;

    #[inline(always)]
    fn record_row_span(
        y: usize,
        x0: usize,
        x1_excl: usize,
        min_x: &mut usize,
        min_y: &mut usize,
        max_x: &mut usize,
        max_y: &mut usize,
    ) {
        if x0 < x1_excl {
            let x1 = x1_excl - 1;
            if x0 < *min_x {
                *min_x = x0;
            }
            if x1 > *max_x {
                *max_x = x1;
            }
            if y < *min_y {
                *min_y = y;
            }
            if y > *max_y {
                *max_y = y;
            }
        }
    }

    while y < height {
        if nibble_pos != 0 {
            byte_pos += 1;
            nibble_pos = 0;
        }

        if byte_pos >= field_data.len() {
            if opaque[0] {
                // Remaining lines of this field are filled with color 0.
                let last_y = y + ((height - 1 - y) / 2) * 2;
                record_row_span(y, 0, width, min_x, min_y, max_x, max_y);
                record_row_span(last_y, 0, width, min_x, min_y, max_x, max_y);
            } else {
                *transparent_used_mask |= 1u8;
            }
            break;
        }

        let mut x = 0usize;
        while x < width && byte_pos < field_data.len() {
            let prev_byte_pos = byte_pos;
            let prev_nibble_pos = nibble_pos;

            let (color_idx, run_length, new_byte_pos, new_nibble_pos) =
                read_rle_code(field_data, byte_pos, nibble_pos);

            byte_pos = new_byte_pos;
            nibble_pos = new_nibble_pos;

            if byte_pos == prev_byte_pos && nibble_pos == prev_nibble_pos {
                byte_pos += 1;
                nibble_pos = 0;
                if opaque[0] {
                    record_row_span(y, x, width, min_x, min_y, max_x, max_y);
                } else {
                    *transparent_used_mask |= 1u8;
                }
                x = width;
                break;
            }

            if run_length == 0 {
                if opaque[color_idx] {
                    record_row_span(y, x, width, min_x, min_y, max_x, max_y);
                } else if x < width {
                    *transparent_used_mask |= 1u8 << color_idx;
                }
                x = width;
                break;
            }

            let end_x = (x + run_length).min(width);
            if opaque[color_idx] {
                record_row_span(y, x, end_x, min_x, min_y, max_x, max_y);
            } else if x < end_x {
                *transparent_used_mask |= 1u8 << color_idx;
            }
            x = end_x;
        }

        if x < width {
            if opaque[0] {
                record_row_span(y, x, width, min_x, min_y, max_x, max_y);
            } else {
                *transparent_used_mask |= 1u8;
            }
        }

        y += 2;
    }
}

/// Pass 2: Decode only pixels inside `[crop_x..crop_x+crop_w, crop_y..crop_y+crop_h)`
/// for a single interlaced VobSub field.
#[allow(clippy::too_many_arguments)]
fn decode_field_cropped(
    field_data: &[u8],
    rgba: &mut [u8],
    width: usize,
    height: usize,
    start_line: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    colors: &[[u8; 4]; 4],
) {
    let crop_x_end = crop_x + crop_w;
    let crop_y_end = crop_y + crop_h;
    let crop_row_bytes = crop_w * 4;

    let mut byte_pos = 0usize;
    let mut nibble_pos = 0usize;
    let mut y = start_line;

    #[inline(always)]
    fn write_cropped_span(
        row: &mut [u8],
        x0: usize,
        x1_excl: usize,
        crop_x: usize,
        crop_x_end: usize,
        color: [u8; 4],
    ) {
        let ix0 = x0.max(crop_x);
        let ix1 = x1_excl.min(crop_x_end);
        if ix0 < ix1 {
            fill_rgba_span(row, ix0 - crop_x, ix1 - crop_x, color);
        }
    }

    while y < height && y < crop_y_end {
        if nibble_pos != 0 {
            byte_pos += 1;
            nibble_pos = 0;
        }

        let in_y_range = y >= crop_y;
        let row_start = y.saturating_sub(crop_y) * crop_row_bytes;

        if byte_pos >= field_data.len() {
            if in_y_range {
                let row = &mut rgba[row_start..row_start + crop_row_bytes];
                write_cropped_span(row, 0, width, crop_x, crop_x_end, colors[0]);
            }
            y += 2;
            continue;
        }

        let mut x = 0usize;
        while x < width && byte_pos < field_data.len() {
            let prev_byte_pos = byte_pos;
            let prev_nibble_pos = nibble_pos;

            let (color_idx, run_length, new_byte_pos, new_nibble_pos) =
                read_rle_code(field_data, byte_pos, nibble_pos);

            byte_pos = new_byte_pos;
            nibble_pos = new_nibble_pos;

            if byte_pos == prev_byte_pos && nibble_pos == prev_nibble_pos {
                byte_pos += 1;
                nibble_pos = 0;
                if in_y_range {
                    let row = &mut rgba[row_start..row_start + crop_row_bytes];
                    write_cropped_span(row, x, width, crop_x, crop_x_end, colors[0]);
                }
                x = width;
                break;
            }

            if run_length == 0 {
                if in_y_range {
                    let row = &mut rgba[row_start..row_start + crop_row_bytes];
                    write_cropped_span(row, x, width, crop_x, crop_x_end, colors[color_idx]);
                }
                x = width;
                break;
            }

            let end_x = (x + run_length).min(width);
            if in_y_range {
                let row = &mut rgba[row_start..row_start + crop_row_bytes];
                write_cropped_span(row, x, end_x, crop_x, crop_x_end, colors[color_idx]);
            }
            x = end_x;
        }

        if x < width && in_y_range {
            let row = &mut rgba[row_start..row_start + crop_row_bytes];
            write_cropped_span(row, x, width, crop_x, crop_x_end, colors[0]);
        }

        y += 2;
    }
}

/// Decode VobSub 2-bit interlaced RLE directly into 1-byte-per-pixel palette indices (`0..=3`).
/// Used by indexed transcoding when debanding is disabled and no `CHG_COLCON` overrides exist.
#[cfg(feature = "encode")]
pub(crate) fn decode_vobsub_rle_indexed(packet: &SubtitlePacket, sub_data: &[u8]) -> Vec<u8> {
    let width = packet.width as usize;
    let height = packet.height as usize;

    if width == 0 || height == 0 {
        return Vec::new();
    }

    let Some(pixel_count) = width.checked_mul(height) else {
        return Vec::new();
    };
    if pixel_count > MAX_VOBSUB_IMAGE_PIXELS {
        return Vec::new();
    }

    let mut indices = vec![0u8; pixel_count];
    decode_field_indexed(
        packet.even_field_data(sub_data),
        &mut indices,
        width,
        height,
        0,
    );
    decode_field_indexed(
        packet.odd_field_data(sub_data),
        &mut indices,
        width,
        height,
        1,
    );
    indices
}

#[cfg(feature = "encode")]
fn decode_field_indexed(
    field_data: &[u8],
    indices: &mut [u8],
    width: usize,
    height: usize,
    start_line: usize,
) {
    let mut byte_pos = 0;
    let mut nibble_pos = 0;
    let mut y = start_line;

    while y < height {
        let mut x = 0;
        if nibble_pos != 0 {
            byte_pos += 1;
            nibble_pos = 0;
        }
        let row = &mut indices[y * width..(y + 1) * width];

        if byte_pos >= field_data.len() {
            row.fill(0);
            y += 2;
            continue;
        }

        while x < width && byte_pos < field_data.len() {
            let prev_byte_pos = byte_pos;
            let prev_nibble_pos = nibble_pos;

            let (color_idx, run_length, new_byte_pos, new_nibble_pos) =
                read_rle_code(field_data, byte_pos, nibble_pos);

            byte_pos = new_byte_pos;
            nibble_pos = new_nibble_pos;

            if byte_pos == prev_byte_pos && nibble_pos == prev_nibble_pos {
                byte_pos += 1;
                nibble_pos = 0;
                row[x..].fill(0);
                break;
            }

            if run_length == 0 {
                row[x..].fill(color_idx as u8);
                x = width;
                break;
            }

            let end_x = (x + run_length).min(width);
            row[x..end_x].fill(color_idx as u8);
            x = end_x;
        }

        if x < width {
            row[x..].fill(0);
        }

        y += 2;
    }
}

/// Decode a single field (even or odd lines).
fn decode_field(
    field_data: &[u8],
    rgba: &mut [u8],
    width: usize,
    height: usize,
    start_line: usize,
    colors: &[[u8; 4]; 4],
) {
    let mut byte_pos = 0;
    let mut nibble_pos = 0; // 0 = high nibble, 1 = low nibble
    let row_bytes_len = width * 4;

    let mut y = start_line;
    while y < height {
        let mut x = 0;

        // Each line must start on a byte boundary
        if nibble_pos != 0 {
            byte_pos += 1;
            nibble_pos = 0;
        }

        let row_start = y * row_bytes_len;
        let Some(row) = rgba.get_mut(row_start..row_start + row_bytes_len) else {
            break;
        };

        // Safety check
        if byte_pos >= field_data.len() {
            fill_rgba_span(row, 0, width, colors[0]);
            y += 2;
            continue;
        }

        while x < width && byte_pos < field_data.len() {
            let prev_byte_pos = byte_pos;
            let prev_nibble_pos = nibble_pos;

            let (color_idx, run_length, new_byte_pos, new_nibble_pos) =
                read_rle_code(field_data, byte_pos, nibble_pos);

            byte_pos = new_byte_pos;
            nibble_pos = new_nibble_pos;

            // Safety: ensure we're making progress
            if byte_pos == prev_byte_pos && nibble_pos == prev_nibble_pos {
                byte_pos += 1;
                nibble_pos = 0;
                fill_rgba_span(row, x, width, colors[0]);
                x = width;
                break;
            }

            // End of line (run_length == 0)
            if run_length == 0 {
                fill_rgba_span(row, x, width, colors[color_idx]);
                x = width;
                break;
            }

            // Fill pixels
            let end_x = (x + run_length).min(width);
            fill_rgba_span(row, x, end_x, colors[color_idx]);
            x = end_x;
        }

        // Fill any remaining pixels
        if x < width {
            fill_rgba_span(row, x, width, colors[0]);
        }

        y += 2;
    }
}

/// Read a VobSub RLE code using nibble-based positioning.
///
/// Returns (color_index, run_length, new_byte_pos, new_nibble_pos).
#[inline]
pub(crate) fn read_rle_code(
    data: &[u8],
    mut byte_pos: usize,
    mut nibble_pos: usize,
) -> (usize, usize, usize, usize) {
    // Helper to read a nibble and advance position
    let read_nibble = |data: &[u8], bp: &mut usize, np: &mut usize| -> u8 {
        let nibble = if *bp >= data.len() {
            0
        } else {
            let byte = data[*bp];
            if *np == 0 {
                (byte >> 4) & 0x0F
            } else {
                byte & 0x0F
            }
        };

        // Advance
        if *np == 0 {
            *np = 1;
        } else {
            *np = 0;
            *bp += 1;
        }

        nibble
    };

    // Read first nibble
    let n0 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;

    // 4-bit code: nibble >= 4 means length bits are non-zero
    if n0 >= 0x04 {
        let run_length = n0 >> 2;
        let color_idx = n0 & 0x03;
        return (color_idx, run_length, byte_pos, nibble_pos);
    }

    // Read second nibble for 8-bit value
    let n1 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;
    let val8 = (n0 << 4) | n1;

    // 8-bit code: value >= 0x10 means length >= 4
    if val8 >= 0x10 {
        let run_length = val8 >> 2;
        let color_idx = val8 & 0x03;
        return (color_idx, run_length, byte_pos, nibble_pos);
    }

    // Read third nibble for 12-bit value
    let n2 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;
    let val12 = (val8 << 4) | n2;

    // 12-bit code: value >= 0x040 means length >= 16
    if val12 >= 0x040 {
        let run_length = val12 >> 2;
        let color_idx = val12 & 0x03;
        return (color_idx, run_length, byte_pos, nibble_pos);
    }

    // Read fourth nibble for 16-bit value
    let n3 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;
    let val16 = (val12 << 4) | n3;

    // 16-bit code: run = value >> 2, color = value & 3
    let run_length = val16 >> 2;
    let color_idx = val16 & 0x03;

    (color_idx, run_length, byte_pos, nibble_pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vobsub::{SubtitlePacketData, VobSubPalette};

    #[test]
    fn test_rle_code_4bit() {
        // Nibble 0x04 = run 1, color 0
        // Nibble 0x05 = run 1, color 1
        // etc.
        let data = [0x45]; // Two nibbles: 0x4, 0x5
        let (color, run, bp, np) = read_rle_code(&data, 0, 0);
        assert_eq!(run, 1);
        assert_eq!(color, 0);
        assert_eq!(bp, 0);
        assert_eq!(np, 1);
    }

    #[test]
    fn test_decode_vobsub_rle_rejects_oversized_frame() {
        let packet = SubtitlePacket {
            timestamp_ms: 0,
            duration_ms: 1000,
            x: 0,
            y: 0,
            width: 5000,
            height: 5000,
            color_indices: [0, 1, 2, 3],
            alpha_values: [0, 15, 15, 15],
            packet_data: crate::vobsub::SubtitlePacketData::Owned(Vec::new()),
            even_field_range: 0..0,
            odd_field_range: 0..0,
        };

        assert!(decode_vobsub_rle(&packet, &[], &VobSubPalette::default()).is_empty());
    }

    #[test]
    fn test_decode_vobsub_rle_end_of_line_uses_code_color() {
        let packet = SubtitlePacket {
            timestamp_ms: 0,
            duration_ms: 1000,
            x: 0,
            y: 0,
            width: 4,
            height: 1,
            color_indices: [0, 1, 2, 3],
            alpha_values: [0, 15, 15, 15],
            packet_data: SubtitlePacketData::Owned(vec![0x00, 0x02]),
            even_field_range: 0..2,
            odd_field_range: 0..0,
        };
        let mut palette = VobSubPalette::default();
        palette.rgba[2] = crate::utils::rgb_to_rgba(0, 0, 255, 255);

        let rgba = decode_vobsub_rle(&packet, &[], &palette);

        for pixel in rgba.chunks_exact(4) {
            assert_eq!(pixel, [0, 0, 255, 255]);
        }
    }

    #[test]
    fn fill_rgba_span_handles_zero_monochrome_and_colored_runs_of_all_lengths() {
        for color in [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [128, 128, 128, 128],
            [12, 34, 56, 255],
            [90, 80, 70, 0],
        ] {
            for len in 0..=21usize {
                let mut row = vec![0u8; (len + 4) * 4];
                fill_rgba_span(&mut row, 2, 2 + len, color);
                for x in 0..(len + 4) {
                    let expected = if (2..2 + len).contains(&x) {
                        color
                    } else {
                        [0, 0, 0, 0]
                    };
                    assert_eq!(
                        &row[x * 4..x * 4 + 4],
                        &expected,
                        "color={color:?} len={len} x={x}"
                    );
                }
            }
        }
    }
}
