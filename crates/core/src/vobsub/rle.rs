use super::{MAX_VOBSUB_IMAGE_PIXELS, SubtitlePacket, VobSubPalette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RleRun {
    Pixels(usize),
    EndOfLine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RleToken {
    run: RleRun,
    color_idx: usize,
    next_byte: usize,
    next_nibble: usize,
}

#[inline]
pub(crate) fn fill_nonzero_rgba_span_in_zeroed_row(
    row: &mut [u8],
    x_start: usize,
    x_end: usize,
    color: [u8; 4],
) {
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

#[inline]
pub(crate) fn build_vobsub_lut4(
    color_indices: [u8; 4],
    alpha_values: [u8; 4],
    palette: &VobSubPalette,
) -> [[u8; 4]; 4] {
    let mut colors = [[0u8; 4]; 4];
    for i in 0..4 {
        let palette_color = palette.rgba[(color_indices[i] & 0x0F) as usize];
        let alpha = ((alpha_values[i] as u32 * 255) / 15) as u8;
        let bytes = palette_color.to_le_bytes();
        colors[i] = [bytes[0], bytes[1], bytes[2], alpha];
    }
    colors
}

#[inline]
fn checked_vobsub_dimensions(packet: &SubtitlePacket) -> Option<(usize, usize, usize)> {
    let width = packet.width as usize;
    let height = packet.height as usize;
    if width == 0 || height == 0 {
        return None;
    }
    let pixel_count = width.checked_mul(height)?;
    if pixel_count > MAX_VOBSUB_IMAGE_PIXELS {
        return None;
    }
    Some((width, height, pixel_count))
}

#[inline]
pub(crate) fn alloc_vobsub_rgba_buffer(packet: &SubtitlePacket) -> Option<(usize, usize, Vec<u8>)> {
    let (width, height, pixel_count) = checked_vobsub_dimensions(packet)?;
    let rgba_len = pixel_count.checked_mul(4)?;
    Some((width, height, vec![0u8; rgba_len]))
}

#[inline]
fn walk_rle_field<R>(
    field_data: &[u8],
    width: usize,
    y_end: usize,
    start_line: usize,
    mut begin_row: impl FnMut(usize) -> R,
    mut on_span: impl FnMut(&mut R, usize, usize, usize, usize),
) {
    let mut byte_pos = 0usize;
    let mut nibble_pos = 0usize;
    let mut y = start_line;

    while y < y_end {
        // DVD SPU lines must start on a byte boundary.
        if nibble_pos != 0 {
            byte_pos += 1;
            nibble_pos = 0;
        }

        let mut row_state = begin_row(y);

        if byte_pos >= field_data.len() {
            on_span(&mut row_state, y, 0, width, 0);
            y += 2;
            continue;
        }

        let mut x = 0usize;
        while x < width && byte_pos < field_data.len() {
            let prev_byte_pos = byte_pos;
            let prev_nibble_pos = nibble_pos;

            let token = read_rle_code(field_data, byte_pos, nibble_pos);
            byte_pos = token.next_byte;
            nibble_pos = token.next_nibble;

            if byte_pos == prev_byte_pos && nibble_pos == prev_nibble_pos {
                byte_pos += 1;
                nibble_pos = 0;
                on_span(&mut row_state, y, x, width, 0);
                x = width;
                break;
            }

            match token.run {
                RleRun::EndOfLine => {
                    on_span(&mut row_state, y, x, width, token.color_idx);
                    x = width;
                    break;
                }
                RleRun::Pixels(run_length) => {
                    let end_x = (x + run_length).min(width);
                    on_span(&mut row_state, y, x, end_x, token.color_idx);
                    x = end_x;
                }
            }
        }

        if x < width {
            on_span(&mut row_state, y, x, width, 0);
        }

        y += 2;
    }
}

#[inline]
pub(crate) fn decode_rgba_fields_with<S>(
    packet: &SubtitlePacket,
    sub_data: &[u8],
    rgba: &mut [u8],
    mut init_row: impl FnMut(usize) -> S,
    mut fill_span: impl FnMut(&mut S, &mut [u8], usize, usize, usize),
) {
    let width = packet.width as usize;
    let height = packet.height as usize;
    if width == 0 || height == 0 {
        return;
    }
    let row_bytes = width * 4;
    let y_end = height.min(rgba.len() / row_bytes);

    for (field_data, start_line) in [
        (packet.even_field_data(sub_data), 0),
        (packet.odd_field_data(sub_data), 1),
    ] {
        walk_rle_field(
            field_data,
            width,
            y_end,
            start_line,
            |y| (y * row_bytes, init_row(y)),
            |(row_start, state), _y, x0, x1, color_idx| {
                let row = &mut rgba[*row_start..*row_start + row_bytes];
                fill_span(state, row, x0, x1, color_idx);
            },
        );
    }
}

/// Decode VobSub RLE-encoded bitmap and render to RGBA.
pub fn decode_vobsub_rle(
    packet: &SubtitlePacket,
    sub_data: &[u8],
    palette: &VobSubPalette,
) -> Vec<u8> {
    let Some((_, _, mut rgba)) = alloc_vobsub_rgba_buffer(packet) else {
        return Vec::new();
    };
    let colors = build_vobsub_lut4(packet.color_indices, packet.alpha_values, palette);

    decode_rgba_fields_with(
        packet,
        sub_data,
        &mut rgba,
        |_| (),
        |_, row, x0, x1, color_idx| {
            fill_nonzero_rgba_span_in_zeroed_row(row, x0, x1, colors[color_idx]);
        },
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

struct FieldBounds {
    min_x: usize,
    min_y: usize,
    max_x: usize,
    max_y: usize,
    transparent_used_mask: u8,
}

impl FieldBounds {
    fn new() -> Self {
        Self {
            min_x: usize::MAX,
            min_y: usize::MAX,
            max_x: 0,
            max_y: 0,
            transparent_used_mask: 0,
        }
    }

    #[inline(always)]
    fn record_span(
        &mut self,
        y: usize,
        x0: usize,
        x1_excl: usize,
        color_idx: usize,
        opaque: &[bool; 4],
    ) {
        if x0 >= x1_excl {
            return;
        }
        if opaque[color_idx] {
            let x1 = x1_excl - 1;
            if x0 < self.min_x {
                self.min_x = x0;
            }
            if x1 > self.max_x {
                self.max_x = x1;
            }
            if y < self.min_y {
                self.min_y = y;
            }
            if y > self.max_y {
                self.max_y = y;
            }
        } else {
            self.transparent_used_mask |= 1u8 << color_idx;
        }
    }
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
    let (width, height, _) = checked_vobsub_dimensions(packet)?;
    let colors = build_vobsub_lut4(packet.color_indices, packet.alpha_values, palette);
    let opaque = colors.map(|c| c[3] != 0);

    if !opaque.iter().any(|&v| v) {
        return None;
    }

    let fields = [
        (packet.even_field_data(sub_data), 0),
        (packet.odd_field_data(sub_data), 1),
    ];

    let mut bounds = FieldBounds::new();
    for (field_data, start_line) in fields {
        walk_rle_field(
            field_data,
            width,
            height,
            start_line,
            |_| (),
            |_, y, x0, x1, color_idx| bounds.record_span(y, x0, x1, color_idx, &opaque),
        );
    }

    if bounds.min_x == usize::MAX || bounds.max_x < bounds.min_x || bounds.max_y < bounds.min_y {
        return None;
    }

    let mut uniform_transparent: Option<[u8; 4]> = None;
    let mut multiple_transparent_colors = false;
    for (i, &color) in colors.iter().enumerate() {
        if (bounds.transparent_used_mask & (1u8 << i)) != 0 {
            match uniform_transparent {
                None => uniform_transparent = Some(color),
                Some(prev) if prev != color => multiple_transparent_colors = true,
                _ => {}
            }
        }
    }

    let crop_x = bounds.min_x;
    let crop_y = bounds.min_y;
    let crop_w = bounds.max_x - crop_x + 1;
    let crop_h = bounds.max_y - crop_y + 1;
    let crop_x_end = crop_x + crop_w;
    let crop_y_end = (crop_y + crop_h).min(height);
    let crop_row_bytes = crop_w * 4;
    let rgba_len = crop_w.checked_mul(crop_h)?.checked_mul(4)?;
    let mut rgba = vec![0u8; rgba_len];

    for (field_data, start_line) in fields {
        walk_rle_field(
            field_data,
            width,
            crop_y_end,
            start_line,
            |y| y.checked_sub(crop_y).map(|dy| dy * crop_row_bytes),
            |row_start, _y, x0, x1, color_idx| {
                let Some(row_start) = *row_start else {
                    return;
                };
                let ix0 = x0.max(crop_x);
                let ix1 = x1.min(crop_x_end);
                if ix0 < ix1 {
                    let row = &mut rgba[row_start..row_start + crop_row_bytes];
                    fill_nonzero_rgba_span_in_zeroed_row(
                        row,
                        ix0 - crop_x,
                        ix1 - crop_x,
                        colors[color_idx],
                    );
                }
            },
        );
    }

    let uniform_transparent_color = if multiple_transparent_colors {
        None
    } else {
        Some(uniform_transparent.unwrap_or([0, 0, 0, 0]))
    };

    Some(CroppedVobSubBitmap {
        x_offset: crop_x as u16,
        y_offset: crop_y as u16,
        width: crop_w as u16,
        height: crop_h as u16,
        rgba,
        uniform_transparent_color,
    })
}

#[cfg(feature = "encode")]
pub(crate) fn decode_vobsub_rle_indexed(packet: &SubtitlePacket, sub_data: &[u8]) -> Vec<u8> {
    let Some((width, height, pixel_count)) = checked_vobsub_dimensions(packet) else {
        return Vec::new();
    };

    let mut indices = vec![0u8; pixel_count];
    for (field_data, start_line) in [
        (packet.even_field_data(sub_data), 0),
        (packet.odd_field_data(sub_data), 1),
    ] {
        walk_rle_field(
            field_data,
            width,
            height,
            start_line,
            |y| y * width,
            |row_start, _y, x0, x1, color_idx| {
                indices[*row_start + x0..*row_start + x1].fill(color_idx as u8);
            },
        );
    }
    indices
}

#[inline]
fn rle_token(code: usize, next_byte: usize, next_nibble: usize) -> RleToken {
    let run_length = code >> 2;
    let run = if run_length == 0 {
        RleRun::EndOfLine
    } else {
        RleRun::Pixels(run_length)
    };
    RleToken {
        run,
        color_idx: code & 0x03,
        next_byte,
        next_nibble,
    }
}

#[inline]
fn read_rle_code(data: &[u8], mut byte_pos: usize, mut nibble_pos: usize) -> RleToken {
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

        if *np == 0 {
            *np = 1;
        } else {
            *np = 0;
            *bp += 1;
        }

        nibble
    };

    let n0 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;

    if n0 >= 0x04 {
        return rle_token(n0, byte_pos, nibble_pos);
    }

    let n1 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;
    let val8 = (n0 << 4) | n1;

    if val8 >= 0x10 {
        return rle_token(val8, byte_pos, nibble_pos);
    }

    let n2 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;
    let val12 = (val8 << 4) | n2;

    if val12 >= 0x040 {
        return rle_token(val12, byte_pos, nibble_pos);
    }

    let n3 = read_nibble(data, &mut byte_pos, &mut nibble_pos) as usize;
    let val16 = (val12 << 4) | n3;

    rle_token(val16, byte_pos, nibble_pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vobsub::{SubtitlePacketData, VobSubPalette};

    #[test]
    fn test_rle_code_4bit() {
        let data = [0x45];
        let token = read_rle_code(&data, 0, 0);
        assert_eq!(token.run, RleRun::Pixels(1));
        assert_eq!(token.color_idx, 0);
        assert_eq!(token.next_byte, 0);
        assert_eq!(token.next_nibble, 1);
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
    fn fill_nonzero_rgba_span_in_zeroed_row_handles_zero_monochrome_and_colored_runs_of_all_lengths()
     {
        for color in [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [128, 128, 128, 128],
            [12, 34, 56, 255],
            [90, 80, 70, 0],
        ] {
            for len in 0..=21usize {
                let mut row = vec![0u8; (len + 4) * 4];
                fill_nonzero_rgba_span_in_zeroed_row(&mut row, 2, 2 + len, color);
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
