//! Utility functions for binary reading and color conversion.

use byteorder::{BigEndian, ReadBytesExt};
use std::io::{Cursor, Read};

/// Binary reader wrapper for big-endian data (used in PGS).
pub struct BigEndianReader<'a> {
    cursor: Cursor<&'a [u8]>,
}

impl<'a> BigEndianReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            cursor: Cursor::new(data),
        }
    }

    #[inline]
    pub fn position(&self) -> usize {
        self.cursor.position() as usize
    }

    #[inline]
    pub fn set_position(&mut self, pos: usize) {
        self.cursor.set_position(pos as u64);
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.cursor.get_ref().len().saturating_sub(self.position())
    }

    #[inline]
    pub fn read_u8(&mut self) -> Option<u8> {
        self.cursor.read_u8().ok()
    }

    #[inline]
    pub fn read_u16(&mut self) -> Option<u16> {
        self.cursor.read_u16::<BigEndian>().ok()
    }

    #[inline]
    pub fn read_u24(&mut self) -> Option<u32> {
        let mut buf = [0u8; 3];
        self.cursor.read_exact(&mut buf).ok()?;
        Some(((buf[0] as u32) << 16) | ((buf[1] as u32) << 8) | (buf[2] as u32))
    }

    #[inline]
    pub fn read_u32(&mut self) -> Option<u32> {
        self.cursor.read_u32::<BigEndian>().ok()
    }

    #[inline]
    pub fn read_bytes(&mut self, len: usize) -> Option<Vec<u8>> {
        let pos = self.position();
        let end = pos.checked_add(len)?;
        let slice = self.cursor.get_ref().get(pos..end)?;
        self.cursor.set_position(end as u64);
        Some(slice.to_vec())
    }

    #[inline]
    pub fn skip(&mut self, len: usize) -> bool {
        let Some(new_pos) = self.position().checked_add(len) else {
            return false;
        };
        if new_pos <= self.cursor.get_ref().len() {
            self.cursor.set_position(new_pos as u64);
            true
        } else {
            false
        }
    }
}

/// Convert YCbCr to RGBA (packed as u32 in little-endian: ABGR layout for canvas).
/// This matches the JavaScript implementation bit-for-bit across all 256^3 inputs
/// while using pure integer arithmetic (avoiding libm `roundf` and float-to-int lowering).
#[inline]
pub fn ycbcr_to_rgba(y: u8, cb: u8, cr: u8, a: u8) -> u32 {
    let y = (y as i32) * 100_000 + 50_000;
    let cb = (cb as i32) - 128;
    let cr = (cr as i32) - 128;

    let r = ((y + 140_200 * cr).clamp(0, 25_500_000) / 100_000) as u8;
    let g = ((y - 34_414 * cb - 71_414 * cr).clamp(0, 25_500_000) / 100_000) as u8;
    let b = ((y + 177_200 * cb).clamp(0, 25_500_000) / 100_000) as u8;

    u32::from_le_bytes([r, g, b, a])
}

/// Convert RGB to packed RGBA u32.
#[inline]
pub fn rgb_to_rgba(r: u8, g: u8, b: u8, a: u8) -> u32 {
    u32::from_le_bytes([r, g, b, a])
}

#[inline]
pub fn clamp<T: Ord>(value: T, min: T, max: T) -> T {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

/// Fast binary search for finding timestamp index.
pub fn binary_search_timestamp(timestamps: &[u32], target: u32) -> usize {
    if timestamps.is_empty() {
        return 0;
    }

    let mut low = 0;
    let mut high = timestamps.len();

    while low < high {
        let mid = low + (high - low) / 2;
        if timestamps[mid] <= target {
            low = mid + 1;
        } else {
            high = mid;
        }
    }

    if low > 0 { low - 1 } else { 0 }
}

/// Build a 256-entry lookup table marking palette indices with non-zero alpha.
#[inline]
pub fn palette_alpha_nonzero_table(palette: &[u32]) -> [bool; 256] {
    let mut table = [false; 256];
    let limit = palette.len().min(256);
    for i in 0..limit {
        table[i] = (palette[i] >> 24) != 0;
    }
    table
}

/// Scan an indexed 8-bit bitmap inward from top/bottom/left/right to find the
/// tight bounding box of pixels whose palette entry has non-zero alpha.
///
/// Optional `clip` restricts the scan to `(clip_x, clip_y, clip_w, clip_h)`.
/// Returns `Some((min_x, min_y, crop_w, crop_h))` or `None` if fully transparent.
pub fn scan_indexed_opaque_bounds(
    indexed: &[u8],
    width: usize,
    height: usize,
    clip: Option<(usize, usize, usize, usize)>,
    opaque: &[bool; 256],
) -> Option<(u16, u16, u16, u16)> {
    if width == 0 || height == 0 || indexed.len() < width.checked_mul(height)? {
        return None;
    }

    let (x0, y0, x1_excl, y1_excl) = match clip {
        Some((cx, cy, cw, ch)) => {
            if cx >= width || cy >= height || cw == 0 || ch == 0 {
                return None;
            }
            (
                cx,
                cy,
                cx.saturating_add(cw).min(width),
                cy.saturating_add(ch).min(height),
            )
        }
        None => (0, 0, width, height),
    };

    if x0 >= x1_excl || y0 >= y1_excl {
        return None;
    }

    let mut any_opaque = false;
    let mut first_transparent: Option<u8> = None;
    for (idx, &is_opaque) in opaque.iter().enumerate() {
        if is_opaque {
            any_opaque = true;
        } else if first_transparent.is_none() {
            first_transparent = Some(idx as u8);
        }
    }
    if !any_opaque {
        return None;
    }
    let Some(default_bg) = first_transparent else {
        return Some((
            x0 as u16,
            y0 as u16,
            (x1_excl - x0) as u16,
            (y1_excl - y0) as u16,
        ));
    };

    let sample = indexed[y0 * width + x0];
    let bg = if !opaque[sample as usize] {
        sample
    } else {
        default_bg
    };
    let bg_word = u64::from_ne_bytes([bg; 8]);

    #[inline(always)]
    fn row_has_opaque(row: &[u8], bg_word: u64, opaque: &[bool; 256]) -> bool {
        let mut chunks = row.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_ne_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            if word == bg_word {
                continue;
            }
            if chunk.iter().any(|&b| opaque[b as usize]) {
                return true;
            }
        }
        chunks.remainder().iter().any(|&b| opaque[b as usize])
    }

    let mut min_y = y1_excl;
    for y in y0..y1_excl {
        let row = &indexed[y * width + x0..y * width + x1_excl];
        if row_has_opaque(row, bg_word, opaque) {
            min_y = y;
            break;
        }
    }
    if min_y >= y1_excl {
        return None;
    }

    let mut max_y = min_y;
    for y in (min_y..y1_excl).rev() {
        let row = &indexed[y * width + x0..y * width + x1_excl];
        if row_has_opaque(row, bg_word, opaque) {
            max_y = y;
            break;
        }
    }

    let mut min_x = x1_excl;
    let mut max_x = x0;
    for y in min_y..=max_y {
        let row_base = y * width;

        if min_x > x0 {
            let left_slice = &indexed[row_base + x0..row_base + min_x];
            let mut offset = 0usize;
            let mut found = false;
            while offset + 8 <= left_slice.len() {
                let word = u64::from_ne_bytes([
                    left_slice[offset],
                    left_slice[offset + 1],
                    left_slice[offset + 2],
                    left_slice[offset + 3],
                    left_slice[offset + 4],
                    left_slice[offset + 5],
                    left_slice[offset + 6],
                    left_slice[offset + 7],
                ]);
                if word != bg_word {
                    for i in 0..8 {
                        if opaque[left_slice[offset + i] as usize] {
                            let x = x0 + offset + i;
                            min_x = x;
                            if x > max_x {
                                max_x = x;
                            }
                            found = true;
                            break;
                        }
                    }
                    if found {
                        break;
                    }
                }
                offset += 8;
            }
            if !found {
                for i in offset..left_slice.len() {
                    if opaque[left_slice[i] as usize] {
                        let x = x0 + i;
                        min_x = x;
                        if x > max_x {
                            max_x = x;
                        }
                        break;
                    }
                }
            }
        }

        let right_start = (max_x + 1).max(min_x);
        if right_start < x1_excl {
            let right_slice = &indexed[row_base + right_start..row_base + x1_excl];
            let mut end = right_slice.len();
            let mut found = false;
            while end >= 8 {
                let base = end - 8;
                let word = u64::from_ne_bytes([
                    right_slice[base],
                    right_slice[base + 1],
                    right_slice[base + 2],
                    right_slice[base + 3],
                    right_slice[base + 4],
                    right_slice[base + 5],
                    right_slice[base + 6],
                    right_slice[base + 7],
                ]);
                if word != bg_word {
                    for i in (0..8).rev() {
                        if opaque[right_slice[base + i] as usize] {
                            max_x = right_start + base + i;
                            found = true;
                            break;
                        }
                    }
                    if found {
                        break;
                    }
                }
                end = base;
            }
            if !found {
                for i in (0..end).rev() {
                    if opaque[right_slice[i] as usize] {
                        max_x = right_start + i;
                        break;
                    }
                }
            }
        }

        if min_x == x0 && max_x + 1 == x1_excl {
            break;
        }
    }

    if min_x >= x1_excl || max_x < min_x {
        return None;
    }

    Some((
        min_x as u16,
        min_y as u16,
        (max_x - min_x + 1) as u16,
        (max_y - min_y + 1) as u16,
    ))
}

/// Scan an RGBA byte buffer inward from top/bottom/left/right for non-zero alpha.
/// Returns `Some((min_x, min_y, crop_w, crop_h))` or `None` if fully transparent.
pub fn scan_rgba_opaque_bounds(
    rgba: &[u8],
    width: usize,
    height: usize,
) -> Option<(u16, u16, u16, u16)> {
    let row_bytes = width.checked_mul(4)?;
    let total_bytes = row_bytes.checked_mul(height)?;
    if width == 0 || height == 0 || rgba.len() < total_bytes {
        return None;
    }

    #[inline(always)]
    fn rgba_row_has_opaque(row: &[u8]) -> bool {
        row.chunks_exact(4).any(|px| px[3] != 0)
    }

    let mut min_y = height;
    for y in 0..height {
        if rgba_row_has_opaque(&rgba[y * row_bytes..(y + 1) * row_bytes]) {
            min_y = y;
            break;
        }
    }
    if min_y >= height {
        return None;
    }

    let mut max_y = min_y;
    for y in (min_y..height).rev() {
        if rgba_row_has_opaque(&rgba[y * row_bytes..(y + 1) * row_bytes]) {
            max_y = y;
            break;
        }
    }

    let mut min_x = width;
    let mut max_x = 0usize;
    for y in min_y..=max_y {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..min_x {
            if row[x * 4 + 3] != 0 {
                min_x = x;
                if x > max_x {
                    max_x = x;
                }
                break;
            }
        }
        let right_start = (max_x + 1).max(min_x);
        for x in (right_start..width).rev() {
            if row[x * 4 + 3] != 0 {
                max_x = x;
                break;
            }
        }
        if min_x == 0 && max_x + 1 == width {
            break;
        }
    }

    if min_x >= width || max_x < min_x {
        return None;
    }

    Some((
        min_x as u16,
        min_y as u16,
        (max_x - min_x + 1) as u16,
        (max_y - min_y + 1) as u16,
    ))
}

/// Crop an RGBA buffer to `(crop_x, crop_y, crop_w, crop_h)`.
pub fn crop_rgba_rect(
    rgba: &[u8],
    width: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
) -> Vec<u8> {
    if crop_w == 0 || crop_h == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; crop_w * crop_h * 4];
    let src_stride = width * 4;
    let dst_stride = crop_w * 4;
    for row in 0..crop_h {
        let src_start = (crop_y + row) * src_stride + crop_x * 4;
        let dst_start = row * dst_stride;
        out[dst_start..dst_start + dst_stride]
            .copy_from_slice(&rgba[src_start..src_start + dst_stride]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_binary_search_timestamp() {
        let timestamps = vec![0, 1000, 2000, 3000, 4000];

        assert_eq!(binary_search_timestamp(&timestamps, 0), 0);
        assert_eq!(binary_search_timestamp(&timestamps, 500), 0);
        assert_eq!(binary_search_timestamp(&timestamps, 1000), 1);
        assert_eq!(binary_search_timestamp(&timestamps, 1500), 1);
        assert_eq!(binary_search_timestamp(&timestamps, 4500), 4);
    }

    #[test]
    fn test_ycbcr_to_rgba() {
        let white = ycbcr_to_rgba(255, 128, 128, 255);
        let bytes = white.to_le_bytes();
        assert_eq!(bytes[0], 255);
        assert_eq!(bytes[1], 255);
        assert_eq!(bytes[2], 255);
        assert_eq!(bytes[3], 255);
    }

    #[test]
    fn test_ycbcr_to_rgba_matches_f32_reference_grid() {
        fn reference_f32(y: u8, cb: u8, cr: u8, a: u8) -> u32 {
            let y = y as f32;
            let cb = (cb as f32) - 128.0;
            let cr = (cr as f32) - 128.0;
            let r = clamp((y + 1.40200 * cr).round() as i32, 0, 255) as u8;
            let g = clamp((y - 0.34414 * cb - 0.71414 * cr).round() as i32, 0, 255) as u8;
            let b = clamp((y + 1.77200 * cb).round() as i32, 0, 255) as u8;
            u32::from_le_bytes([r, g, b, a])
        }

        let samples: Vec<u8> = (0u8..=255)
            .step_by(7)
            .chain([0, 1, 16, 127, 128, 129, 235, 240, 254, 255])
            .collect();
        for &y in &samples {
            for &cb in &samples {
                for &cr in &samples {
                    assert_eq!(
                        ycbcr_to_rgba(y, cb, cr, 173),
                        reference_f32(y, cb, cr, 173),
                        "mismatch for y={y} cb={cb} cr={cr}"
                    );
                }
            }
        }
    }

    #[test]
    fn big_endian_reader_handles_position_past_end_and_skip_overflow() {
        let data = [1u8, 2, 3, 4];
        let mut reader = BigEndianReader::new(&data);

        reader.set_position(10);
        assert_eq!(reader.remaining(), 0);
        assert!(!reader.skip(0));

        reader.set_position(2);
        assert!(!reader.skip(usize::MAX));
        assert!(!reader.skip(usize::MAX - 1));
        assert_eq!(reader.position(), 2);
        assert!(reader.skip(2));
        assert_eq!(reader.position(), 4);
    }

    #[test]
    fn scan_indexed_opaque_bounds_matches_across_all_8byte_alignments() {
        let mut opaque = [false; 256];
        opaque[1] = true;
        let width = 37usize;
        let height = 5usize;

        for lx in 0..20 {
            for rx in lx..width {
                let mut buf = vec![0u8; width * height];
                if lx > 0 {
                    buf[2 * width + lx - 1] = 2;
                }
                if rx + 1 < width {
                    buf[2 * width + rx + 1] = 2;
                }
                buf[2 * width + lx] = 1;
                buf[2 * width + rx] = 1;
                assert_eq!(
                    scan_indexed_opaque_bounds(&buf, width, height, None, &opaque),
                    Some((lx as u16, 2, (rx - lx + 1) as u16, 1))
                );
            }
        }
    }
}
