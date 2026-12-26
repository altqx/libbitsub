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
