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

        // Most common case: literal palette index
        if byte1 != 0 {
            target[idx] = byte1;
            idx += 1;
            continue;
        }

        // Zero byte - start of control sequence
        if pos >= len {
            break;
        }

        let byte2 = data[pos];
        pos += 1;

        // End of line marker
        if byte2 == 0 {
            continue;
        }

        // Parse run-length encoding
        let (count, value) = if byte2 & 0xC0 == 0xC0 {
            // Extended length with color: 0x00 0xCN 0xNN 0xCC
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color = data.get(pos).copied().unwrap_or(0);
            pos += 1;
            ((high << 8) | low, color)
        } else if byte2 & 0x80 != 0 {
            // Short length with color: 0x00 0x8N 0xCC
            let count = (byte2 & 0x3F) as usize;
            let color = data.get(pos).copied().unwrap_or(0);
            pos += 1;
            (count, color)
        } else if byte2 & 0x40 != 0 {
            // Extended length, transparent: 0x00 0x4N 0xNN
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            ((high << 8) | low, 0)
        } else {
            // Short length, transparent: 0x00 0xNN
            ((byte2 & 0x3F) as usize, 0)
        };

        // Fill with the value
        let end = (idx + count).min(target_len);
        if count > 8 {
            target[idx..end].fill(value);
        } else {
            // Unrolled loop for small runs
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

    // Cache transparent color
    let transparent = if palette_len > 0 { palette[0] } else { 0 };

    while pos < len && idx < target_len {
        let byte1 = data[pos];
        pos += 1;

        // Most common case: literal palette index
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

        // Zero byte - start of control sequence
        if pos >= len {
            break;
        }

        let byte2 = data[pos];
        pos += 1;

        // End of line marker
        if byte2 == 0 {
            continue;
        }

        // Parse run-length encoding
        let (count, color) = if byte2 & 0xC0 == 0xC0 {
            // Extended length with color: 0x00 0xCN 0xNN 0xCC
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color = if color_idx < palette_len {
                palette[color_idx]
            } else {
                0
            };
            ((high << 8) | low, color)
        } else if byte2 & 0x80 != 0 {
            // Short length with color: 0x00 0x8N 0xCC
            let count = (byte2 & 0x3F) as usize;
            let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color = if color_idx < palette_len {
                palette[color_idx]
            } else {
                0
            };
            (count, color)
        } else if byte2 & 0x40 != 0 {
            // Extended length, transparent: 0x00 0x4N 0xNN
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            ((high << 8) | low, transparent)
        } else {
            // Short length, transparent: 0x00 0xNN
            ((byte2 & 0x3F) as usize, transparent)
        };

        // Fill with the color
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

    // PGS palettes are always 256 entries
    if palette.len() >= 256 {
        // Fast path: no bounds checking needed for palette lookup
        // Process in chunks of 8 for better cache utilization and SIMD potential
        let chunks = len / 8;
        let remainder = len % 8;

        for chunk in 0..chunks {
            let base = chunk * 8;
            // Unroll 8 iterations
            target[base] = palette[indexed[base] as usize];
            target[base + 1] = palette[indexed[base + 1] as usize];
            target[base + 2] = palette[indexed[base + 2] as usize];
            target[base + 3] = palette[indexed[base + 3] as usize];
            target[base + 4] = palette[indexed[base + 4] as usize];
            target[base + 5] = palette[indexed[base + 5] as usize];
            target[base + 6] = palette[indexed[base + 6] as usize];
            target[base + 7] = palette[indexed[base + 7] as usize];
        }

        // Handle remainder
        let base = chunks * 8;
        for i in 0..remainder {
            target[base + i] = palette[indexed[base + i] as usize];
        }
    } else {
        // Fallback with bounds checking
        let palette_len = palette.len();
        for i in 0..len {
            let idx = indexed[i] as usize;
            target[i] = if idx < palette_len { palette[idx] } else { 0 };
        }
    }
}

/// Fill an RGBA byte slice (length must be a multiple of 4) with a packed RGBA u32 color.
/// Uses 16-byte splats so LLVM emits WASM SIMD128 `v128.store` (or fast unrolled stores in MVP).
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

/// Decode RLE-encoded data directly to RGBA bytes using a palette lookup.
///
/// When `target_is_zeroed` is `true`, the caller guarantees `target` is already
/// filled with `0` bytes; runs of packed color `0` can therefore skip memory writes,
/// and any undecoded trailing pixels are filled with `palette[0]` when non-zero.
#[inline]
pub(crate) fn decode_rle_to_rgba_bytes_inner(
    data: &[u8],
    palette: &[u32],
    target: &mut [u8],
    target_is_zeroed: bool,
) -> usize {
    let target_pixels = target.len() / 4;
    let target = &mut target[..target_pixels * 4];
    let len = data.len();
    let palette_len = palette.len();
    let transparent = palette.first().copied().unwrap_or(0);

    let mut idx = 0usize;
    let mut pos = 0usize;

    if let Ok(pal) = <&[u32; 256]>::try_from(&palette[..palette_len.min(256)]) {
        while pos < len && idx < target_pixels {
            let byte1 = data[pos];
            pos += 1;

            if byte1 != 0 {
                let color = pal[byte1 as usize];
                if !target_is_zeroed || color != 0 {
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

            let (count, color) = if byte2 & 0xC0 == 0xC0 {
                let high = (byte2 & 0x3F) as usize;
                let low = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                ((high << 8) | low, pal[color_idx])
            } else if byte2 & 0x80 != 0 {
                let count = (byte2 & 0x3F) as usize;
                let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                (count, pal[color_idx])
            } else if byte2 & 0x40 != 0 {
                let high = (byte2 & 0x3F) as usize;
                let low = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                ((high << 8) | low, transparent)
            } else {
                ((byte2 & 0x3F) as usize, transparent)
            };

            let end = idx.saturating_add(count).min(target_pixels);
            if end > idx && (!target_is_zeroed || color != 0) {
                fill_rgba_bytes(&mut target[idx * 4..end * 4], color);
            }
            idx = end;
        }
    } else {
        while pos < len && idx < target_pixels {
            let byte1 = data[pos];
            pos += 1;

            if byte1 != 0 {
                let color = palette.get(byte1 as usize).copied().unwrap_or(0);
                if !target_is_zeroed || color != 0 {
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

            let (count, color) = if byte2 & 0xC0 == 0xC0 {
                let high = (byte2 & 0x3F) as usize;
                let low = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                (
                    (high << 8) | low,
                    palette.get(color_idx).copied().unwrap_or(0),
                )
            } else if byte2 & 0x80 != 0 {
                let count = (byte2 & 0x3F) as usize;
                let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                (count, palette.get(color_idx).copied().unwrap_or(0))
            } else if byte2 & 0x40 != 0 {
                let high = (byte2 & 0x3F) as usize;
                let low = data.get(pos).copied().unwrap_or(0) as usize;
                pos += 1;
                ((high << 8) | low, transparent)
            } else {
                ((byte2 & 0x3F) as usize, transparent)
            };

            let end = idx.saturating_add(count).min(target_pixels);
            if end > idx && (!target_is_zeroed || color != 0) {
                fill_rgba_bytes(&mut target[idx * 4..end * 4], color);
            }
            idx = end;
        }
    }

    if target_is_zeroed && idx < target_pixels && transparent != 0 {
        fill_rgba_bytes(&mut target[idx * 4..], transparent);
    }

    idx
}

/// Decode RLE-encoded data directly to RGBA byte pixels using a palette lookup.
/// Returns the number of decoded pixels.
#[inline]
pub fn decode_rle_to_rgba_bytes(data: &[u8], palette: &[u32], target: &mut [u8]) -> usize {
    decode_rle_to_rgba_bytes_inner(data, palette, target, false)
}

/// Apply a palette to indexed pixel data, producing RGBA bytes.
#[inline]
pub fn apply_palette_rgba_bytes(indexed: &[u8], palette: &[u32], target: &mut [u8]) {
    let len = indexed.len().min(target.len() / 4);
    let indexed = &indexed[..len];
    let target = &mut target[..len * 4];

    if let Ok(pal) = <&[u32; 256]>::try_from(&palette[..palette.len().min(256)]) {
        for (dst, &palette_index) in target.chunks_exact_mut(4).zip(indexed.iter()) {
            let bytes = pal[palette_index as usize].to_le_bytes();
            dst[0] = bytes[0];
            dst[1] = bytes[1];
            dst[2] = bytes[2];
            dst[3] = bytes[3];
        }
    } else {
        let palette_len = palette.len();
        for (dst, &palette_index) in target.chunks_exact_mut(4).zip(indexed.iter()) {
            let rgba = if (palette_index as usize) < palette_len {
                palette[palette_index as usize]
            } else {
                0
            };
            let bytes = rgba.to_le_bytes();
            dst[0] = bytes[0];
            dst[1] = bytes[1];
            dst[2] = bytes[2];
            dst[3] = bytes[3];
        }
    }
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
    let Some(pixel_count) = crop_w.checked_mul(crop_h) else {
        return Vec::new();
    };
    let Some(rgba_len) = pixel_count.checked_mul(4) else {
        return Vec::new();
    };

    let mut rgba = vec![0u8; rgba_len];
    let dst_row_bytes = crop_w * 4;

    if palette.len() >= 256 {
        for row in 0..crop_h {
            let src_start = (crop_y + row) * stride + crop_x;
            let src_row = &indexed[src_start..src_start + crop_w];
            let dst_row = &mut rgba[row * dst_row_bytes..(row + 1) * dst_row_bytes];
            for (dst_px, &palette_index) in dst_row.chunks_exact_mut(4).zip(src_row.iter()) {
                dst_px.copy_from_slice(&palette[palette_index as usize].to_le_bytes());
            }
        }
    } else {
        let palette_len = palette.len();
        for row in 0..crop_h {
            let src_start = (crop_y + row) * stride + crop_x;
            let src_row = &indexed[src_start..src_start + crop_w];
            let dst_row = &mut rgba[row * dst_row_bytes..(row + 1) * dst_row_bytes];
            for (dst_px, &palette_index) in dst_row.chunks_exact_mut(4).zip(src_row.iter()) {
                let color = if (palette_index as usize) < palette_len {
                    palette[palette_index as usize]
                } else {
                    0
                };
                dst_px.copy_from_slice(&color.to_le_bytes());
            }
        }
    }

    rgba
}

/// Update tight opaque bounding box `(min_x, min_y, max_x, max_y)` for a linear pixel
/// span `[run_start, run_end)` inside a `width`-wide image, intersected with the clip rect
/// `[clip_x0..clip_x1_excl, clip_y0..clip_y1_excl)`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn record_opaque_span(
    run_start: usize,
    run_end: usize,
    width: usize,
    clip_x0: usize,
    clip_y0: usize,
    clip_x1_excl: usize,
    clip_y1_excl: usize,
    min_x: &mut usize,
    min_y: &mut usize,
    max_x: &mut usize,
    max_y: &mut usize,
) {
    if run_start >= run_end {
        return;
    }
    let last = run_end - 1;
    let y0 = run_start / width;
    let y1 = last / width;
    if y1 < clip_y0 || y0 >= clip_y1_excl {
        return;
    }

    if y0 == y1 {
        let x0 = (run_start - y0 * width).max(clip_x0);
        let x1 = (last - y0 * width).min(clip_x1_excl - 1);
        if x0 <= x1 {
            if x0 < *min_x {
                *min_x = x0;
            }
            if x1 > *max_x {
                *max_x = x1;
            }
            if y0 < *min_y {
                *min_y = y0;
            }
            if y0 > *max_y {
                *max_y = y0;
            }
        }
        return;
    }

    // First partial row y0
    if y0 >= clip_y0 && y0 < clip_y1_excl {
        let x0 = (run_start - y0 * width).max(clip_x0);
        let x1 = clip_x1_excl - 1;
        if x0 <= x1 {
            if x0 < *min_x {
                *min_x = x0;
            }
            if x1 > *max_x {
                *max_x = x1;
            }
            if y0 < *min_y {
                *min_y = y0;
            }
            if y0 > *max_y {
                *max_y = y0;
            }
        }
    }

    // Full middle rows (y0 + 1 ..= y1 - 1)
    if y1 > y0 + 1 {
        let mid_start = (y0 + 1).max(clip_y0);
        let mid_end = (y1 - 1).min(clip_y1_excl - 1);
        if mid_start <= mid_end {
            if clip_x0 < *min_x {
                *min_x = clip_x0;
            }
            if clip_x1_excl - 1 > *max_x {
                *max_x = clip_x1_excl - 1;
            }
            if mid_start < *min_y {
                *min_y = mid_start;
            }
            if mid_end > *max_y {
                *max_y = mid_end;
            }
        }
    }

    // Last partial row y1
    if y1 >= clip_y0 && y1 < clip_y1_excl {
        let x0 = clip_x0;
        let x1 = (last - y1 * width).min(clip_x1_excl - 1);
        if x0 <= x1 {
            if x0 < *min_x {
                *min_x = x0;
            }
            if x1 > *max_x {
                *max_x = x1;
            }
            if y1 < *min_y {
                *min_y = y1;
            }
            if y1 > *max_y {
                *max_y = y1;
            }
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

    let (clip_x0, clip_y0, clip_x1_excl, clip_y1_excl) = match clip {
        Some((cx, cy, cw, ch)) => {
            let cx = cx as usize;
            let cy = cy as usize;
            let cw = cw as usize;
            let ch = ch as usize;
            if cx >= w || cy >= h || cw == 0 || ch == 0 {
                return None;
            }
            (
                cx,
                cy,
                cx.saturating_add(cw).min(w),
                cy.saturating_add(ch).min(h),
            )
        }
        None => (0, 0, w, h),
    };
    if clip_x0 >= clip_x1_excl || clip_y0 >= clip_y1_excl {
        return None;
    }

    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;

    let mut idx = 0usize;
    let mut pos = 0usize;
    let len = data.len();

    while pos < len && idx < total_pixels {
        let byte1 = data[pos];
        pos += 1;

        if byte1 != 0 {
            if palette_alpha_nonzero[byte1 as usize] {
                let y = idx / w;
                if y >= clip_y0 && y < clip_y1_excl {
                    let x = idx - y * w;
                    if x >= clip_x0 && x < clip_x1_excl {
                        if x < min_x {
                            min_x = x;
                        }
                        if x > max_x {
                            max_x = x;
                        }
                        if y < min_y {
                            min_y = y;
                        }
                        if y > max_y {
                            max_y = y;
                        }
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

        let (count, color) = if byte2 & 0xC0 == 0xC0 {
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color = data.get(pos).copied().unwrap_or(0);
            pos += 1;
            ((high << 8) | low, color)
        } else if byte2 & 0x80 != 0 {
            let count = (byte2 & 0x3F) as usize;
            let color = data.get(pos).copied().unwrap_or(0);
            pos += 1;
            (count, color)
        } else if byte2 & 0x40 != 0 {
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            ((high << 8) | low, 0u8)
        } else {
            ((byte2 & 0x3F) as usize, 0u8)
        };

        if count == 0 {
            continue;
        }

        let end = idx.saturating_add(count).min(total_pixels);
        if palette_alpha_nonzero[color as usize] {
            record_opaque_span(
                idx,
                end,
                w,
                clip_x0,
                clip_y0,
                clip_x1_excl,
                clip_y1_excl,
                &mut min_x,
                &mut min_y,
                &mut max_x,
                &mut max_y,
            );
        }
        idx = end;
    }

    // Unwritten trailing pixels default to index 0 (matching zero-initialized indexed buffer).
    if idx < total_pixels && palette_alpha_nonzero[0] {
        record_opaque_span(
            idx,
            total_pixels,
            w,
            clip_x0,
            clip_y0,
            clip_x1_excl,
            clip_y1_excl,
            &mut min_x,
            &mut min_y,
            &mut max_x,
            &mut max_y,
        );
    }

    if min_x == usize::MAX {
        return None;
    }

    Some((
        min_x as u16,
        min_y as u16,
        (max_x - min_x + 1) as u16,
        (max_y - min_y + 1) as u16,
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

    // Initialize buffer to palette[0] so any unwritten trailing pixels match full decode.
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

        let (count, color) = if byte2 & 0xC0 == 0xC0 {
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color = if color_idx < palette_len {
                palette[color_idx]
            } else {
                0
            };
            ((high << 8) | low, color)
        } else if byte2 & 0x80 != 0 {
            let count = (byte2 & 0x3F) as usize;
            let color_idx = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            let color = if color_idx < palette_len {
                palette[color_idx]
            } else {
                0
            };
            (count, color)
        } else if byte2 & 0x40 != 0 {
            let high = (byte2 & 0x3F) as usize;
            let low = data.get(pos).copied().unwrap_or(0) as usize;
            pos += 1;
            ((high << 8) | low, transparent_rgba)
        } else {
            ((byte2 & 0x3F) as usize, transparent_rgba)
        };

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
        // Simple literal values
        let data = [1, 2, 3, 4, 5];
        let mut target = vec![0u8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 5);
        assert_eq!(&target[..5], &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn test_decode_short_run_transparent() {
        // 0x00 0x05 = 5 transparent pixels
        let data = [0x00, 0x05];
        let mut target = vec![0xFFu8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 5);
        assert_eq!(&target[..5], &[0, 0, 0, 0, 0]);
    }

    #[test]
    fn test_decode_short_run_color() {
        // 0x00 0x85 0x07 = 5 pixels of color 7
        let data = [0x00, 0x85, 0x07];
        let mut target = vec![0u8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 5);
        assert_eq!(&target[..5], &[7, 7, 7, 7, 7]);
    }

    #[test]
    fn test_decode_end_of_line() {
        // 1, EOL, 2
        let data = [0x01, 0x00, 0x00, 0x02];
        let mut target = vec![0u8; 10];
        let count = decode_rle_to_indexed(&data, &mut target);
        assert_eq!(count, 2);
        assert_eq!(&target[..2], &[1, 2]);
    }
}
