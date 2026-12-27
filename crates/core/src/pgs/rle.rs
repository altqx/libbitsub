//! Run-length encoding decoder for PGS subtitle bitmaps.
//!
//! PGS uses a variant of RLE encoding where:
//! - Non-zero bytes are literal palette indices
//! - Zero byte starts a control sequence:
//!   - 0x00 0x00 = end of line
//!   - 0x00 0xNN = repeat color 0, NN times (NN in 1-63)
//!   - 0x00 0x4N 0xNN = repeat color 0, N*256+NN times
//!   - 0x00 0x8N 0xCC = repeat color CC, N times (N in 1-63)
//!   - 0x00 0xCN 0xNN 0xCC = repeat color CC, N*256+NN times

#[inline(always)]
fn decode_rle_run(data: &[u8], pos: &mut usize, byte2: u8) -> (usize, u8) {
    if byte2 & 0xC0 == 0xC0 {
        let high = (byte2 & 0x3F) as usize;
        let low = data.get(*pos).copied().unwrap_or(0) as usize;
        *pos += 1;
        let color = data.get(*pos).copied().unwrap_or(0);
        *pos += 1;
        ((high << 8) | low, color)
    } else if byte2 & 0x80 != 0 {
        let count = (byte2 & 0x3F) as usize;
        let color = data.get(*pos).copied().unwrap_or(0);
        *pos += 1;
        (count, color)
    } else if byte2 & 0x40 != 0 {
        let high = (byte2 & 0x3F) as usize;
        let low = data.get(*pos).copied().unwrap_or(0) as usize;
        *pos += 1;
        ((high << 8) | low, 0)
    } else {
        ((byte2 & 0x3F) as usize, 0)
    }
}

/// Decode RLE-encoded data to indexed pixel values (palette indices).
/// This is optimized for high-frequency subtitle animations where we want to
/// decode once and apply different palettes quickly.
///
/// Returns the number of decoded pixels.
#[inline]
pub fn decode_rle_to_indexed(data: &[u8], target: &mut [u8]) -> usize {
    let mut idx = 0;
    let mut pos = 0;
    let len = data.len();
    let target_len = target.len();

    while pos < len && idx < target_len {
        let byte1 = data[pos];
        pos += 1;

        if byte1 != 0 {
            target[idx] = byte1;
            idx += 1;
            continue;
        }

        if pos >= len {
            break;
        }

        let byte2 = data[pos];
        pos += 1;

        if byte2 == 0 {
            continue;
        }

        let (count, value) = decode_rle_run(data, &mut pos, byte2);

        let end = (idx + count).min(target_len);
        if count > 8 {
            target[idx..end].fill(value);
        } else {
            while idx < end {
                target[idx] = value;
                idx += 1;
            }
        }
        idx = end;
    }

    idx
}

/// Decode RLE-encoded data directly to RGBA pixels using a palette lookup.
/// This is the fast path when palette doesn't change between frames.
///
/// Returns the number of decoded pixels.
#[inline]
pub fn decode_rle_to_rgba(data: &[u8], palette: &[u32], target: &mut [u32]) -> usize {
    let mut idx = 0;
    let mut pos = 0;
    let len = data.len();
    let target_len = target.len();
    let palette_len = palette.len();

    while pos < len && idx < target_len {
        let byte1 = data[pos];
        pos += 1;

        if byte1 != 0 {
            let color = if (byte1 as usize) < palette_len {
                palette[byte1 as usize]
            } else {
                0
            };
            target[idx] = color;
            idx += 1;
            continue;
        }

        if pos >= len {
            break;
        }

        let byte2 = data[pos];
        pos += 1;

        if byte2 == 0 {
            continue;
        }

        let (count, color_idx) = decode_rle_run(data, &mut pos, byte2);
        let color = palette.get(color_idx as usize).copied().unwrap_or(0);

        let end = (idx + count).min(target_len);
        if count > 8 {
            target[idx..end].fill(color);
        } else {
            while idx < end {
                target[idx] = color;
                idx += 1;
            }
        }
        idx = end;
    }

    idx
}

/// Apply a palette to indexed pixel data, producing RGBA output.
/// This is used when we've cached the indexed pixels and need to apply a new palette.
#[inline]
pub fn apply_palette(indexed: &[u8], palette: &[u32], target: &mut [u32]) {
    let len = indexed.len().min(target.len());

    if palette.len() >= 256 {
        let chunks = len / 8;
        let remainder = len % 8;

        for chunk in 0..chunks {
            let base = chunk * 8;
            target[base] = palette[indexed[base] as usize];
            target[base + 1] = palette[indexed[base + 1] as usize];
            target[base + 2] = palette[indexed[base + 2] as usize];
            target[base + 3] = palette[indexed[base + 3] as usize];
            target[base + 4] = palette[indexed[base + 4] as usize];
            target[base + 5] = palette[indexed[base + 5] as usize];
            target[base + 6] = palette[indexed[base + 6] as usize];
            target[base + 7] = palette[indexed[base + 7] as usize];
        }

        let base = chunks * 8;
        for i in 0..remainder {
            target[base + i] = palette[indexed[base + i] as usize];
        }
    } else {
        let palette_len = palette.len();
        for i in 0..len {
            let idx = indexed[i] as usize;
            target[i] = if idx < palette_len { palette[idx] } else { 0 };
        }
    }
}

#[inline]
fn fill_rgba_bytes(slice: &mut [u8], color: u32) {
    if slice.is_empty() {
        return;
    }
    if color == 0 {
        slice.fill(0);
        return;
    }
    let bytes = color.to_le_bytes();
    for px in slice.chunks_exact_mut(4) {
        px[0] = bytes[0];
        px[1] = bytes[1];
        px[2] = bytes[2];
        px[3] = bytes[3];
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetBufferState {
    PreZeroed,
    Dirty,
}

#[inline]
fn pad_palette(palette: &[u32]) -> [u32; 256] {
    let mut buf = [0u32; 256];
    buf[..palette.len()].copy_from_slice(palette);
    buf
}

#[inline]
fn apply_palette_lut_rgba_bytes(indexed: &[u8], pal: &[u32; 256], target: &mut [u8]) {
    let mut dst_chunks = target.chunks_exact_mut(16);
    let mut src_chunks = indexed.chunks_exact(4);

    for (dst, src) in dst_chunks.by_ref().zip(src_chunks.by_ref()) {
        dst[0..4].copy_from_slice(&pal[src[0] as usize].to_le_bytes());
        dst[4..8].copy_from_slice(&pal[src[1] as usize].to_le_bytes());
        dst[8..12].copy_from_slice(&pal[src[2] as usize].to_le_bytes());
        dst[12..16].copy_from_slice(&pal[src[3] as usize].to_le_bytes());
    }

    for (dst, &code) in dst_chunks
        .into_remainder()
        .chunks_exact_mut(4)
        .zip(src_chunks.remainder())
    {
        dst.copy_from_slice(&pal[code as usize].to_le_bytes());
    }
}

#[inline]
pub(crate) fn decode_rle_to_rgba_bytes_inner(
    data: &[u8],
    palette: &[u32],
    target: &mut [u8],
    target_state: TargetBufferState,
) -> usize {
    let target_pixels = target.len() / 4;
    let target = &mut target[..target_pixels * 4];
    let len = data.len();

    let padded_pal;
    let pal = match <&[u32; 256]>::try_from(&palette[..palette.len().min(256)]) {
        Ok(pal) => pal,
        Err(_) => {
            padded_pal = pad_palette(palette);
            &padded_pal
        }
    };
    let transparent = pal[0];

    let mut idx = 0usize;
    let mut pos = 0usize;

    while pos < len && idx < target_pixels {
        let byte1 = data[pos];
        pos += 1;

        if byte1 != 0 {
            let color = pal[byte1 as usize];
            if target_state == TargetBufferState::Dirty || color != 0 {
                let bytes = color.to_le_bytes();
                let dst = &mut target[idx * 4..idx * 4 + 4];
                dst[0] = bytes[0];
                dst[1] = bytes[1];
                dst[2] = bytes[2];
                dst[3] = bytes[3];
            }
            idx += 1;
            continue;
        }

        if pos >= len {
            break;
        }

        let byte2 = data[pos];
        pos += 1;

        if byte2 == 0 {
            continue;
        }

        let (count, color_idx) = decode_rle_run(data, &mut pos, byte2);
        let color = pal[color_idx as usize];

        let end = idx.saturating_add(count).min(target_pixels);
        if end > idx && (target_state == TargetBufferState::Dirty || color != 0) {
            fill_rgba_bytes(&mut target[idx * 4..end * 4], color);
        }
        idx = end;
    }

    if target_state == TargetBufferState::PreZeroed && idx < target_pixels && transparent != 0 {
        fill_rgba_bytes(&mut target[idx * 4..], transparent);
    }

    idx
}

/// Decode RLE-encoded data directly to RGBA byte pixels using a palette lookup.
/// Returns the number of decoded pixels.
#[inline]
pub fn decode_rle_to_rgba_bytes(data: &[u8], palette: &[u32], target: &mut [u8]) -> usize {
    decode_rle_to_rgba_bytes_inner(data, palette, target, TargetBufferState::Dirty)
}

/// Apply a palette to indexed pixel data, producing RGBA bytes.
#[inline]
pub fn apply_palette_rgba_bytes(indexed: &[u8], palette: &[u32], target: &mut [u8]) {
    let len = indexed.len().min(target.len() / 4);
    let indexed = &indexed[..len];
    let target = &mut target[..len * 4];

    let padded_pal;
    let pal = match <&[u32; 256]>::try_from(&palette[..palette.len().min(256)]) {
        Ok(pal) => pal,
        Err(_) => {
            padded_pal = pad_palette(palette);
            &padded_pal
        }
    };
    apply_palette_lut_rgba_bytes(indexed, pal, target);
}

/// Apply a palette to a cropped sub-rectangle of an indexed bitmap, producing RGBA bytes.
pub fn apply_palette_cropped_rgba_bytes(
    indexed: &[u8],
    stride: usize,
    palette: &[u32],
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
) -> Vec<u8> {
    if crop_w == 0 || crop_h == 0 || stride == 0 {
        return Vec::new();
    }
    let Some(crop_x_end) = crop_x.checked_add(crop_w) else {
        return Vec::new();
    };
    if crop_x_end > stride {
        return Vec::new();
    }
    let Some(crop_y_end) = crop_y.checked_add(crop_h) else {
        return Vec::new();
    };
    let Some(required_len) = crop_y_end.checked_mul(stride) else {
        return Vec::new();
    };
    if required_len > indexed.len() {
        return Vec::new();
    }
    let Some(pixel_count) = crop_w.checked_mul(crop_h) else {
        return Vec::new();
    };
    let Some(rgba_len) = pixel_count.checked_mul(4) else {
        return Vec::new();
    };

    let padded_pal;
    let pal = match <&[u32; 256]>::try_from(&palette[..palette.len().min(256)]) {
        Ok(pal) => pal,
        Err(_) => {
            padded_pal = pad_palette(palette);
            &padded_pal
        }
    };

    let mut rgba = vec![0u8; rgba_len];
    let dst_row_bytes = crop_w * 4;

    for row in 0..crop_h {
        let src_start = (crop_y + row) * stride + crop_x;
        let src_row = &indexed[src_start..src_start + crop_w];
        let dst_row = &mut rgba[row * dst_row_bytes..(row + 1) * dst_row_bytes];
        apply_palette_lut_rgba_bytes(src_row, pal, dst_row);
    }

    rgba
}

#[derive(Clone, Copy)]
struct ClipRect {
    x0: usize,
    y0: usize,
    x1_excl: usize,
    y1_excl: usize,
}

#[derive(Clone, Copy)]
struct OpaqueBounds {
    min_x: usize,
    min_y: usize,
    max_x: usize,
    max_y: usize,
}

impl OpaqueBounds {
    #[inline(always)]
    fn empty() -> Self {
        Self {
            min_x: usize::MAX,
            min_y: usize::MAX,
            max_x: 0,
            max_y: 0,
        }
    }

    #[inline(always)]
    fn include(&mut self, x0: usize, x1: usize, y0: usize, y1: usize) {
        if x0 < self.min_x {
            self.min_x = x0;
        }
        if x1 > self.max_x {
            self.max_x = x1;
        }
        if y0 < self.min_y {
            self.min_y = y0;
        }
        if y1 > self.max_y {
            self.max_y = y1;
        }
    }
}

#[inline]
fn record_opaque_span(
    run_start: usize,
    run_end: usize,
    width: usize,
    clip: ClipRect,
    bounds: &mut OpaqueBounds,
) {
    if run_start >= run_end {
        return;
    }
    let last = run_end - 1;
    let y0 = run_start / width;
    let y1 = last / width;
    if y1 < clip.y0 || y0 >= clip.y1_excl {
        return;
    }

    if y0 == y1 {
        let x0 = (run_start - y0 * width).max(clip.x0);
        let x1 = (last - y0 * width).min(clip.x1_excl - 1);
        if x0 <= x1 {
            bounds.include(x0, x1, y0, y0);
        }
        return;
    }

    if y0 >= clip.y0 && y0 < clip.y1_excl {
        let x0 = (run_start - y0 * width).max(clip.x0);
        let x1 = clip.x1_excl - 1;
        if x0 <= x1 {
            bounds.include(x0, x1, y0, y0);
        }
    }

    if y1 > y0 + 1 {
        let mid_start = (y0 + 1).max(clip.y0);
        let mid_end = (y1 - 1).min(clip.y1_excl - 1);
        if mid_start <= mid_end {
            bounds.include(clip.x0, clip.x1_excl - 1, mid_start, mid_end);
        }
    }

    if y1 >= clip.y0 && y1 < clip.y1_excl {
        let x0 = clip.x0;
        let x1 = (last - y1 * width).min(clip.x1_excl - 1);
        if x0 <= x1 {
            bounds.include(x0, x1, y1, y1);
        }
    }
}

/// Pass 1 of 2-pass direct RLE tight-cropping:
/// Scan PGS RLE bytes without allocating any pixel buffer to find the exact tight
/// bounding box `(crop_x, crop_y, crop_w, crop_h)` of opaque pixels.
///
/// Matches `decode_rle_to_indexed` pixel placement bit-for-bit (including zero-length
/// runs, EOL markers, and trailing unwritten pixels defaulting to palette index 0).
/// Optional `clip` restricts scanning to a `CompositionObject` cropping rect
/// `(clip_x, clip_y, clip_w, clip_h)`.
pub fn scan_rle_opaque_bounds(
    data: &[u8],
    width: u16,
    height: u16,
    palette_alpha_nonzero: &[bool; 256],
    clip: Option<(u16, u16, u16, u16)>,
) -> Option<(u16, u16, u16, u16)> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let total_pixels = w.checked_mul(h)?;

    let clip = match clip {
        Some((cx, cy, cw, ch)) => {
            let cx = cx as usize;
            let cy = cy as usize;
            let cw = cw as usize;
            let ch = ch as usize;
            if cx >= w || cy >= h || cw == 0 || ch == 0 {
                return None;
            }
            ClipRect {
                x0: cx,
                y0: cy,
                x1_excl: cx.saturating_add(cw).min(w),
                y1_excl: cy.saturating_add(ch).min(h),
            }
        }
        None => ClipRect {
            x0: 0,
            y0: 0,
            x1_excl: w,
            y1_excl: h,
        },
    };

    let mut bounds = OpaqueBounds::empty();

    let mut idx = 0usize;
    let mut pos = 0usize;
    let len = data.len();

    while pos < len && idx < total_pixels {
        let byte1 = data[pos];
        pos += 1;

        if byte1 != 0 {
            if palette_alpha_nonzero[byte1 as usize] {
                let y = idx / w;
                if y >= clip.y0 && y < clip.y1_excl {
                    let x = idx - y * w;
                    if x >= clip.x0 && x < clip.x1_excl {
                        bounds.include(x, x, y, y);
                    }
                }
            }
            idx += 1;
            continue;
        }

        if pos >= len {
            break;
        }

        let byte2 = data[pos];
        pos += 1;

        if byte2 == 0 {
            continue;
        }

        let (count, color) = decode_rle_run(data, &mut pos, byte2);

        if count == 0 {
            continue;
        }

        let end = idx.saturating_add(count).min(total_pixels);
        if palette_alpha_nonzero[color as usize] {
            record_opaque_span(idx, end, w, clip, &mut bounds);
        }
        idx = end;
    }

    if idx < total_pixels && palette_alpha_nonzero[0] {
        record_opaque_span(idx, total_pixels, w, clip, &mut bounds);
    }

    if bounds.min_x == usize::MAX {
        return None;
    }

    Some((
        bounds.min_x as u16,
        bounds.min_y as u16,
        (bounds.max_x - bounds.min_x + 1) as u16,
        (bounds.max_y - bounds.min_y + 1) as u16,
    ))
}

/// Pass 2 of 2-pass direct RLE tight-cropping:
/// Decode ONLY the tight sub-rectangle `(crop_x, crop_y, crop_w, crop_h)` directly
/// from PGS RLE bytes into an RGBA byte buffer of exact size `crop_w * crop_h * 4`.
///
/// Stops parsing as soon as the decoder passes the last pixel in the crop rectangle.
#[allow(clippy::too_many_arguments)]
pub fn decode_rle_cropped_to_rgba(
    data: &[u8],
    width: u16,
    height: u16,
    palette: &[u32],
    crop_x: u16,
    crop_y: u16,
    crop_w: u16,
    crop_h: u16,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let cx = crop_x as usize;
    let cy = crop_y as usize;
    let cw = crop_w as usize;
    let ch = crop_h as usize;

    if w == 0 || h == 0 || cw == 0 || ch == 0 || cx + cw > w || cy + ch > h {
        return Vec::new();
    }
    let Some(total_pixels) = w.checked_mul(h) else {
        return Vec::new();
    };
    let Some(crop_pixels) = cw.checked_mul(ch) else {
        return Vec::new();
    };
    let Some(rgba_len) = crop_pixels.checked_mul(4) else {
        return Vec::new();
    };

    let palette_len = palette.len();
    let transparent_rgba = if palette_len > 0 { palette[0] } else { 0u32 };

    let mut rgba = vec![0u8; rgba_len];
    if transparent_rgba != 0 {
        let init_px = transparent_rgba.to_le_bytes();
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&init_px);
        }
    }

    let cx_end = cx + cw;
    let start_pixel = cy * w + cx;
    let stop_pixel = (cy + ch - 1) * w + cx_end;

    let mut idx = 0usize;
    let mut pos = 0usize;
    let len = data.len();

    while pos < len && idx < stop_pixel {
        let byte1 = data[pos];
        pos += 1;

        if byte1 != 0 {
            if idx >= start_pixel {
                let color = if (byte1 as usize) < palette_len {
                    palette[byte1 as usize]
                } else {
                    0
                };
                if color != transparent_rgba {
                    let y = idx / w;
                    let x = idx - y * w;
                    if x >= cx && x < cx_end {
                        let dst = ((y - cy) * cw + (x - cx)) * 4;
                        rgba[dst..dst + 4].copy_from_slice(&color.to_le_bytes());
                    }
                }
            }
            idx += 1;
            continue;
        }

        if pos >= len {
            break;
        }

        let byte2 = data[pos];
        pos += 1;

        if byte2 == 0 {
            continue;
        }

        let (count, color_idx) = decode_rle_run(data, &mut pos, byte2);
        let color = palette.get(color_idx as usize).copied().unwrap_or(0);

        if count == 0 {
            continue;
        }

        let end = idx.saturating_add(count).min(total_pixels);
        if end > start_pixel && color != transparent_rgba {
            let clamped_start = idx.max(start_pixel);
            let clamped_end = end.min(stop_pixel);
            let px_bytes = color.to_le_bytes();
            let y0 = clamped_start / w;
            let y1 = (clamped_end - 1) / w;

            for y in y0..=y1 {
                let row_pixel_start = y * w;
                let rx0 = if y == y0 {
                    clamped_start - row_pixel_start
                } else {
                    0
                };
                let rx1_excl = if y == y1 {
                    clamped_end - row_pixel_start
                } else {
                    w
                };
                let ix0 = rx0.max(cx);
                let ix1_excl = rx1_excl.min(cx_end);
                if ix0 < ix1_excl {
                    let dst_start = ((y - cy) * cw + (ix0 - cx)) * 4;
                    let dst_end = dst_start + (ix1_excl - ix0) * 4;
                    for px in rgba[dst_start..dst_end].chunks_exact_mut(4) {
                        px.copy_from_slice(&px_bytes);
                    }
                }
            }
        }
        idx = end;
    }

    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_literal() {
        let data = [1, 2, 3, 4, 5];
        let mut target = vec![0u8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 5);
        assert_eq!(&target[..5], &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn test_decode_short_run_transparent() {
        let data = [0x00, 0x05];
        let mut target = vec![0xFFu8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 5);
        assert_eq!(&target[..5], &[0, 0, 0, 0, 0]);
    }

    #[test]
    fn test_decode_short_run_color() {
        let data = [0x00, 0x85, 0x07];
        let mut target = vec![0u8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 5);
        assert_eq!(&target[..5], &[7, 7, 7, 7, 7]);
    }

    #[test]
    fn test_decode_end_of_line() {
        let data = [0x01, 0x00, 0x00, 0x02];
        let mut target = vec![0u8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 2);
        assert_eq!(&target[..2], &[1, 2]);
    }

    #[test]
    fn apply_palette_cropped_rgba_bytes_rejects_out_of_bounds_crop() {
        let indexed = [1u8; 12];
        let palette = [0u32, 0xFFFF_FFFF];

        assert!(apply_palette_cropped_rgba_bytes(&indexed, 4, &palette, 3, 0, 2, 1).is_empty());
        assert!(apply_palette_cropped_rgba_bytes(&indexed, 4, &palette, 0, 2, 2, 2).is_empty());
        assert!(
            apply_palette_cropped_rgba_bytes(&indexed, 4, &palette, usize::MAX, 0, 1, 1).is_empty()
        );
        assert!(
            apply_palette_cropped_rgba_bytes(&indexed, 4, &palette, 0, usize::MAX, 1, 1).is_empty()
        );
        assert_eq!(
            apply_palette_cropped_rgba_bytes(&indexed, 4, &palette, 1, 1, 2, 2).len(),
            16
        );
    }

    #[test]
    fn apply_palette_rgba_bytes_handles_short_and_full_palettes_across_lengths() {
        let short_pal = [0x0102_0304u32, 0x1112_1314, 0x2122_2324, 0x3132_3334];
        let full_pal: Vec<u32> = (0u32..256).map(|i| 0xFF00_0000 | (i * 0x0101)).collect();
        let indexed: [u8; 9] = [0, 1, 2, 3, 4, 255, 1, 0, 2];

        for len in 0..=indexed.len() {
            let mut out_short = vec![0xAAu8; len * 4];
            apply_palette_rgba_bytes(&indexed[..len], &short_pal, &mut out_short);
            let expected_short: Vec<u8> = indexed[..len]
                .iter()
                .flat_map(|&idx| {
                    short_pal
                        .get(idx as usize)
                        .copied()
                        .unwrap_or(0)
                        .to_le_bytes()
                })
                .collect();
            assert_eq!(out_short, expected_short);

            let mut out_full = vec![0xAAu8; len * 4];
            apply_palette_rgba_bytes(&indexed[..len], &full_pal, &mut out_full);
            let expected_full: Vec<u8> = indexed[..len]
                .iter()
                .flat_map(|&idx| full_pal[idx as usize].to_le_bytes())
                .collect();
            assert_eq!(out_full, expected_full);
        }
    }
}
