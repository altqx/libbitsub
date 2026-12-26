//! Debanding filter for VobSub RGBA output.
//!
//! Implements a simplified neo_f3kdb-style algorithm to reduce banding artifacts
//! in subtitle bitmaps. Uses cross-shaped sampling with factor-based blending.

use super::VobSubPalette;

/// Configuration for the debanding filter.
#[derive(Clone, Debug)]
pub struct DebandConfig {
    /// Enable/disable debanding.
    pub enabled: bool,
    /// Primary difference threshold (0.0-255.0, default: 64.0).
    pub threshold: f32,
    /// Sample range in pixels (default: 15).
    pub range: u32,
    /// Random seed for deterministic offset generation.
    pub seed: u32,
}

impl Default for DebandConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 64.0,
            range: 15,
            seed: 0x1337,
        }
    }
}

/// Tier 1 O(1) exact no-op proof for palette-indexed VobSub bitmaps.
///
/// Every pixel in a decoded VobSub bitmap has RGB channels drawn from the
/// 16-entry `.idx` palette. For `threshold > 0`, `apply_deband` only modifies
/// an opaque pixel (`alpha > 0`) on channel `c` when at least one cross-sampled
/// neighbor differs on channel `c` by `0 < |r - s| < threshold`. If no pair of
/// `(opaque_color, used_color)` has any channel within `(0, threshold)`, then
/// `apply_deband` is mathematically guaranteed to be a bit-exact identity.
pub(crate) fn palette_needs_deband(
    opaque_mask: u16,
    used_mask: u16,
    palette: &VobSubPalette,
    threshold: f32,
) -> bool {
    if threshold.is_nan() || threshold <= 0.0 {
        // Non-positive or NaN threshold can produce NaN -> 0 in the float path.
        return true;
    }
    if opaque_mask == 0 {
        return false;
    }
    let thresh_ceil: i32 = if threshold >= 256.0 {
        256
    } else {
        threshold.ceil() as i32
    };

    let mut om = opaque_mask;
    while om != 0 {
        let i = om.trailing_zeros() as usize;
        om &= om - 1;
        let ci = palette.rgba[i].to_le_bytes();

        let mut um = used_mask;
        while um != 0 {
            let j = um.trailing_zeros() as usize;
            um &= um - 1;
            if i == j {
                continue;
            }
            let cj = palette.rgba[j].to_le_bytes();
            let dr = (ci[0] as i32 - cj[0] as i32).abs();
            if dr > 0 && dr < thresh_ceil {
                return true;
            }
            let dg = (ci[1] as i32 - cj[1] as i32).abs();
            if dg > 0 && dg < thresh_ceil {
                return true;
            }
            let db = (ci[2] as i32 - cj[2] as i32).abs();
            if db > 0 && db < thresh_ceil {
                return true;
            }
        }
    }

    false
}

/// Apply debanding filter to RGBA buffer.
///
/// Pure function: takes immutable input, returns new buffer.
/// Bit-exact with the reference neo_f3kdb-style cross-sampling formula.
pub fn apply_deband(rgba: &[u8], width: usize, height: usize, config: &DebandConfig) -> Vec<u8> {
    if !config.enabled || width == 0 || height == 0 {
        return rgba.to_vec();
    }

    let Some(pixel_count) = width.checked_mul(height) else {
        return rgba.to_vec();
    };
    let Some(expected_len) = pixel_count.checked_mul(4) else {
        return rgba.to_vec();
    };
    if rgba.len() < expected_len {
        return rgba.to_vec();
    }

    let threshold = config.threshold;
    if threshold.is_nan() || threshold <= 0.0 {
        return apply_deband_reference(rgba, width, height, config);
    }

    let rgba = &rgba[..expected_len];
    // Start from an exact copy so transparent, flat, and high-contrast pixels
    // require zero writes.
    let mut output = rgba.to_vec();

    let range = config.range as i32;
    let span = range.saturating_mul(2).saturating_add(1).max(1) as u32;
    // Exact Barrett reciprocal for 16-bit dividends (0..=65535) and span <= 65536.
    let barrett_m: u64 = if span <= 65_536 {
        (1u64 << 32).div_ceil(span as u64)
    } else {
        0
    };

    let t2 = threshold * 0.75;
    let thresh_ceil: i32 = if threshold >= 256.0 {
        256
    } else {
        threshold.ceil() as i32
    };
    let mid_thresh_2x_ceil: i32 = if t2 * 2.0 >= 512.0 {
        512
    } else {
        (t2 * 2.0).ceil() as i32
    };
    // When max_dif <= 0.49 * threshold, all four factors clamp strictly to 1.0
    // even accounting for f32 rounding, so factor == 1.0 and output == avg.
    let fast_full_blend_max: i32 = (threshold * 0.49).floor() as i32;

    let seed_term = config.seed.wrapping_mul(0x9E37_79B9);
    let w_minus_1 = width - 1;
    let h_minus_1 = height - 1;
    let row_bytes = width * 4;

    for (y, (src_row, out_row)) in rgba
        .chunks_exact(row_bytes)
        .zip(output.chunks_exact_mut(row_bytes))
        .enumerate()
    {
        let row_hash = seed_term.wrapping_add((y as u32).wrapping_mul(0xC2B2_AE35));
        let mut x_hash = row_hash;

        for (x, (src_px, out_px)) in src_row
            .chunks_exact(4)
            .zip(out_row.chunks_exact_mut(4))
            .enumerate()
        {
            let hash = x_hash;
            x_hash = x_hash.wrapping_add(0x85EB_CA6B);

            // Skip fully transparent pixels before hashing offsets or sampling neighbors.
            if src_px[3] == 0 {
                continue;
            }

            let ox = (mod_u16(hash & 0xFFFF, span, barrett_m) - range).max(1) as usize;
            let oy = (mod_u16(hash >> 16, span, barrett_m) - range).max(1) as usize;

            let up_y = y.saturating_sub(oy);
            let dn_y = (y + oy).min(h_minus_1);
            let lt_x = x.saturating_sub(ox);
            let rt_x = (x + ox).min(w_minus_1);

            let src_u = u32::from_le_bytes([src_px[0], src_px[1], src_px[2], src_px[3]]);
            let r0_u = read_u32_le(rgba, up_y * row_bytes + x * 4);
            let r1_u = read_u32_le(rgba, dn_y * row_bytes + x * 4);
            let r2_u = read_u32_le(src_row, lt_x * 4);
            let r3_u = read_u32_le(src_row, rt_x * 4);

            // Fast RGB equality check: skip all 3 channels when flat.
            if ((r0_u ^ src_u) | (r1_u ^ src_u) | (r2_u ^ src_u) | (r3_u ^ src_u)) & 0x00FF_FFFF
                == 0
            {
                continue;
            }

            let src_b = src_u.to_le_bytes();
            let r0_b = r0_u.to_le_bytes();
            let r1_b = r1_u.to_le_bytes();
            let r2_b = r2_u.to_le_bytes();
            let r3_b = r3_u.to_le_bytes();

            for c in 0..3 {
                let s = src_b[c] as i32;
                let r0 = r0_b[c] as i32;
                let r1 = r1_b[c] as i32;
                let r2 = r2_b[c] as i32;
                let r3 = r3_b[c] as i32;

                let max_dif_i = (r0 - s)
                    .abs()
                    .max((r1 - s).abs())
                    .max((r2 - s).abs())
                    .max((r3 - s).abs());

                // Unchanged channel or exceeds primary threshold -> factor == 0.
                if max_dif_i == 0 || max_dif_i >= thresh_ceil {
                    continue;
                }

                let sum_v = r0 + r1;
                let sum_h = r2 + r3;
                let sum_all = sum_v + sum_h;

                // Zero average delta -> s + 0 * factor == s.
                if sum_all == s * 4 {
                    continue;
                }

                // Pure-integer full blend when all 4 factors are guaranteed 1.0.
                if max_dif_i <= fast_full_blend_max {
                    out_px[c] = (sum_all >> 2) as u8;
                    continue;
                }

                // Midpoint early exits before any floating-point work.
                let mid_v_2x = (sum_v - s * 2).abs();
                if mid_v_2x >= mid_thresh_2x_ceil {
                    continue;
                }
                let mid_h_2x = (sum_h - s * 2).abs();
                if mid_h_2x >= mid_thresh_2x_ceil {
                    continue;
                }

                let s_f = s as f32;
                let avg = (sum_all as f32) * 0.25;
                let avg_dif = (avg - s_f).abs();
                let max_dif = max_dif_i as f32;
                let mid_v = (mid_v_2x as f32) * 0.5;
                let mid_h = (mid_h_2x as f32) * 0.5;

                let f1 = (3.0 * (1.0 - avg_dif / threshold)).clamp(0.0, 1.0);
                let f2 = (3.0 * (1.0 - max_dif / threshold)).clamp(0.0, 1.0);
                let f3 = (3.0 * (1.0 - mid_v / t2)).clamp(0.0, 1.0);
                let f4 = (3.0 * (1.0 - mid_h / t2)).clamp(0.0, 1.0);

                let prod = f1 * f2 * f3 * f4;
                if prod <= 0.0 {
                    continue;
                }
                if prod >= 1.0 {
                    out_px[c] = (sum_all >> 2) as u8;
                } else {
                    let factor = prod.powf(0.1);
                    let blended = s_f + (avg - s_f) * factor;
                    out_px[c] = blended.clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    output
}

#[inline(always)]
fn mod_u16(n: u32, span: u32, barrett_m: u64) -> i32 {
    if barrett_m != 0 {
        let q = ((n as u64 * barrett_m) >> 32) as u32;
        (n - q * span) as i32
    } else {
        n as i32
    }
}

#[inline(always)]
fn read_u32_le(rgba: &[u8], idx: usize) -> u32 {
    let bytes = &rgba[idx..idx + 4];
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Reference implementation kept for non-positive/NaN threshold fallback and parity tests.
pub(crate) fn apply_deband_reference(
    rgba: &[u8],
    width: usize,
    height: usize,
    config: &DebandConfig,
) -> Vec<u8> {
    if !config.enabled || width == 0 || height == 0 {
        return rgba.to_vec();
    }

    let mut output = vec![0u8; rgba.len()];
    let range = config.range as i32;

    for y in 0..height {
        for x in 0..width {
            let idx = (y * width + x) * 4;
            let src = read_pixel(rgba, idx);

            if src[3] == 0 {
                write_pixel(&mut output, idx, src);
                continue;
            }

            let (ox, oy) = sample_offset(config.seed, x as u32, y as u32, range);
            let refs = sample_cross(rgba, width, height, x, y, ox, oy);
            let blended = blend_deband(src, refs, config.threshold);
            write_pixel(&mut output, idx, blended);
        }
    }

    output
}

/// Apply the debanding filter to a tightly cropped RGBA sub-rectangle while
/// producing bit-exact results with full-frame `apply_deband`.
///
/// Uses original full-frame coordinates `(crop_x + cx, crop_y + cy)` for the
/// deterministic offset hash and clamping, and returns `outside_color` for any
/// reference sample that falls outside the tight opaque bounding box (valid
/// whenever all transparent pixels outside the tight box share `outside_color`).
#[allow(clippy::too_many_arguments)]
pub fn apply_deband_cropped(
    rgba: &[u8],
    crop_w: usize,
    crop_h: usize,
    full_w: usize,
    full_h: usize,
    crop_x: usize,
    crop_y: usize,
    outside_color: [u8; 4],
    config: &DebandConfig,
) -> Vec<u8> {
    if !config.enabled || crop_w == 0 || crop_h == 0 || full_w == 0 || full_h == 0 {
        return rgba.to_vec();
    }

    let Some(pixel_count) = crop_w.checked_mul(crop_h) else {
        return rgba.to_vec();
    };
    let Some(expected_len) = pixel_count.checked_mul(4) else {
        return rgba.to_vec();
    };
    if rgba.len() < expected_len {
        return rgba.to_vec();
    }

    let threshold = config.threshold;
    if threshold.is_nan() || threshold <= 0.0 {
        return apply_deband_cropped_reference(
            rgba,
            crop_w,
            crop_h,
            full_w,
            full_h,
            crop_x,
            crop_y,
            outside_color,
            config,
        );
    }

    let rgba = &rgba[..expected_len];
    let mut output = rgba.to_vec();

    let range = config.range as i32;
    let span = range.saturating_mul(2).saturating_add(1).max(1) as u32;
    let barrett_m: u64 = if span <= 65_536 {
        (1u64 << 32).div_ceil(span as u64)
    } else {
        0
    };

    let t2 = threshold * 0.75;
    let thresh_ceil: i32 = if threshold >= 256.0 {
        256
    } else {
        threshold.ceil() as i32
    };
    let mid_thresh_2x_ceil: i32 = if t2 * 2.0 >= 512.0 {
        512
    } else {
        (t2 * 2.0).ceil() as i32
    };
    let fast_full_blend_max: i32 = (threshold * 0.49).floor() as i32;

    let seed_term = config.seed.wrapping_mul(0x9E37_79B9);
    let max_fx = full_w - 1;
    let max_fy = full_h - 1;
    let crop_x_end = crop_x + crop_w;
    let crop_y_end = crop_y + crop_h;
    let row_bytes = crop_w * 4;
    let outside_u = u32::from_le_bytes(outside_color);

    let sample_u32 = |nx: usize, ny: usize| -> u32 {
        if nx >= crop_x && nx < crop_x_end && ny >= crop_y && ny < crop_y_end {
            read_u32_le(rgba, (ny - crop_y) * row_bytes + (nx - crop_x) * 4)
        } else {
            outside_u
        }
    };

    for (cy, (src_row, out_row)) in rgba
        .chunks_exact(row_bytes)
        .zip(output.chunks_exact_mut(row_bytes))
        .enumerate()
    {
        let orig_y = crop_y + cy;
        let row_hash = seed_term
            .wrapping_add((orig_y as u32).wrapping_mul(0xC2B2_AE35))
            .wrapping_add((crop_x as u32).wrapping_mul(0x85EB_CA6B));
        let mut x_hash = row_hash;

        for (cx, (src_px, out_px)) in src_row
            .chunks_exact(4)
            .zip(out_row.chunks_exact_mut(4))
            .enumerate()
        {
            let hash = x_hash;
            x_hash = x_hash.wrapping_add(0x85EB_CA6B);

            if src_px[3] == 0 {
                continue;
            }

            let orig_x = crop_x + cx;
            let ox = (mod_u16(hash & 0xFFFF, span, barrett_m) - range).max(1) as usize;
            let oy = (mod_u16(hash >> 16, span, barrett_m) - range).max(1) as usize;

            let up_y = orig_y.saturating_sub(oy);
            let dn_y = (orig_y + oy).min(max_fy);
            let lt_x = orig_x.saturating_sub(ox);
            let rt_x = (orig_x + ox).min(max_fx);

            let src_u = u32::from_le_bytes([src_px[0], src_px[1], src_px[2], src_px[3]]);
            let r0_u = sample_u32(orig_x, up_y);
            let r1_u = sample_u32(orig_x, dn_y);
            let r2_u = sample_u32(lt_x, orig_y);
            let r3_u = sample_u32(rt_x, orig_y);

            if ((r0_u ^ src_u) | (r1_u ^ src_u) | (r2_u ^ src_u) | (r3_u ^ src_u)) & 0x00FF_FFFF
                == 0
            {
                continue;
            }

            let src_b = src_u.to_le_bytes();
            let r0_b = r0_u.to_le_bytes();
            let r1_b = r1_u.to_le_bytes();
            let r2_b = r2_u.to_le_bytes();
            let r3_b = r3_u.to_le_bytes();

            for c in 0..3 {
                let s = src_b[c] as i32;
                let r0 = r0_b[c] as i32;
                let r1 = r1_b[c] as i32;
                let r2 = r2_b[c] as i32;
                let r3 = r3_b[c] as i32;

                let max_dif_i = (r0 - s)
                    .abs()
                    .max((r1 - s).abs())
                    .max((r2 - s).abs())
                    .max((r3 - s).abs());

                if max_dif_i == 0 || max_dif_i >= thresh_ceil {
                    continue;
                }

                let sum_v = r0 + r1;
                let sum_h = r2 + r3;
                let sum_all = sum_v + sum_h;

                if sum_all == s * 4 {
                    continue;
                }

                if max_dif_i <= fast_full_blend_max {
                    out_px[c] = (sum_all >> 2) as u8;
                    continue;
                }

                let mid_v_2x = (sum_v - s * 2).abs();
                if mid_v_2x >= mid_thresh_2x_ceil {
                    continue;
                }
                let mid_h_2x = (sum_h - s * 2).abs();
                if mid_h_2x >= mid_thresh_2x_ceil {
                    continue;
                }

                let s_f = s as f32;
                let avg = (sum_all as f32) * 0.25;
                let avg_dif = (avg - s_f).abs();
                let max_dif = max_dif_i as f32;
                let mid_v = (mid_v_2x as f32) * 0.5;
                let mid_h = (mid_h_2x as f32) * 0.5;

                let f1 = (3.0 * (1.0 - avg_dif / threshold)).clamp(0.0, 1.0);
                let f2 = (3.0 * (1.0 - max_dif / threshold)).clamp(0.0, 1.0);
                let f3 = (3.0 * (1.0 - mid_v / t2)).clamp(0.0, 1.0);
                let f4 = (3.0 * (1.0 - mid_h / t2)).clamp(0.0, 1.0);

                let prod = f1 * f2 * f3 * f4;
                if prod <= 0.0 {
                    continue;
                }
                if prod >= 1.0 {
                    out_px[c] = (sum_all >> 2) as u8;
                } else {
                    let factor = prod.powf(0.1);
                    let blended = s_f + (avg - s_f) * factor;
                    out_px[c] = blended.clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    output
}

#[allow(clippy::too_many_arguments)]
fn apply_deband_cropped_reference(
    rgba: &[u8],
    crop_w: usize,
    crop_h: usize,
    full_w: usize,
    full_h: usize,
    crop_x: usize,
    crop_y: usize,
    outside_color: [u8; 4],
    config: &DebandConfig,
) -> Vec<u8> {
    let mut output = vec![0u8; rgba.len()];
    let range = config.range as i32;
    let max_fx = full_w as i32 - 1;
    let max_fy = full_h as i32 - 1;
    let crop_x_end = crop_x + crop_w;
    let crop_y_end = crop_y + crop_h;

    let sample_at = |orig_x: usize, orig_y: usize, dx: i32, dy: i32| -> [u8; 4] {
        let nx = (orig_x as i32 + dx).clamp(0, max_fx) as usize;
        let ny = (orig_y as i32 + dy).clamp(0, max_fy) as usize;
        if nx >= crop_x && nx < crop_x_end && ny >= crop_y && ny < crop_y_end {
            let idx = ((ny - crop_y) * crop_w + (nx - crop_x)) * 4;
            read_pixel(rgba, idx)
        } else {
            outside_color
        }
    };

    for cy in 0..crop_h {
        let orig_y = crop_y + cy;
        let row_base = cy * crop_w;
        for cx in 0..crop_w {
            let idx = (row_base + cx) * 4;
            let src = read_pixel(rgba, idx);

            if src[3] == 0 {
                write_pixel(&mut output, idx, src);
                continue;
            }

            let orig_x = crop_x + cx;
            let (ox, oy) = sample_offset(config.seed, orig_x as u32, orig_y as u32, range);

            let refs = [
                sample_at(orig_x, orig_y, 0, -oy), // up
                sample_at(orig_x, orig_y, 0, oy),  // down
                sample_at(orig_x, orig_y, -ox, 0), // left
                sample_at(orig_x, orig_y, ox, 0),  // right
            ];

            let blended = blend_deband(src, refs, config.threshold);
            write_pixel(&mut output, idx, blended);
        }
    }

    output
}
#[inline]
fn read_pixel(rgba: &[u8], idx: usize) -> [u8; 4] {
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

#[inline]
fn write_pixel(output: &mut [u8], idx: usize, pixel: [u8; 4]) {
    output[idx..idx + 4].copy_from_slice(&pixel);
}

fn sample_offset(seed: u32, x: u32, y: u32, range: i32) -> (i32, i32) {
    let hash = seed
        .wrapping_mul(0x9E37_79B9)
        .wrapping_add(x.wrapping_mul(0x85EB_CA6B))
        .wrapping_add(y.wrapping_mul(0xC2B2_AE35));

    let ox = ((hash & 0xFFFF) as i32 % (range * 2 + 1)) - range;
    let oy = (((hash >> 16) & 0xFFFF) as i32 % (range * 2 + 1)) - range;

    (ox.max(1), oy.max(1))
}

fn sample_cross(
    rgba: &[u8],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    ox: i32,
    oy: i32,
) -> [[u8; 4]; 4] {
    let sample_at = |dx: i32, dy: i32| -> [u8; 4] {
        let nx = (x as i32 + dx).clamp(0, width as i32 - 1) as usize;
        let ny = (y as i32 + dy).clamp(0, height as i32 - 1) as usize;
        let idx = (ny * width + nx) * 4;
        read_pixel(rgba, idx)
    };

    [
        sample_at(0, -oy),
        sample_at(0, oy),
        sample_at(-ox, 0),
        sample_at(ox, 0),
    ]
}

fn blend_deband(src: [u8; 4], refs: [[u8; 4]; 4], threshold: f32) -> [u8; 4] {
    let mut result = [0u8; 4];

    for c in 0..3 {
        let s = src[c] as f32;
        let r: [f32; 4] = [
            refs[0][c] as f32,
            refs[1][c] as f32,
            refs[2][c] as f32,
            refs[3][c] as f32,
        ];

        let avg = (r[0] + r[1] + r[2] + r[3]) * 0.25;
        let avg_dif = (avg - s).abs();
        let max_dif = r.iter().map(|&v| (v - s).abs()).fold(0.0f32, f32::max);
        let mid_dif_v = ((r[0] + r[1]) * 0.5 - s).abs();
        let mid_dif_h = ((r[2] + r[3]) * 0.5 - s).abs();

        let factor = compute_factor(avg_dif, max_dif, mid_dif_v, mid_dif_h, threshold);
        let blended = s + (avg - s) * factor;
        result[c] = blended.clamp(0.0, 255.0) as u8;
    }

    result[3] = src[3];
    result
}

#[inline]
fn compute_factor(avg_dif: f32, max_dif: f32, mid_v: f32, mid_h: f32, thresh: f32) -> f32 {
    let saturate = |x: f32| x.clamp(0.0, 1.0);

    let t1 = thresh;
    let t2 = thresh * 0.75;

    let f1 = saturate(3.0 * (1.0 - avg_dif / t1));
    let f2 = saturate(3.0 * (1.0 - max_dif / t1));
    let f3 = saturate(3.0 * (1.0 - mid_v / t2));
    let f4 = saturate(3.0 * (1.0 - mid_h / t2));

    (f1 * f2 * f3 * f4).powf(0.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = DebandConfig::default();
        assert!(config.enabled);
        assert_eq!(config.threshold, 64.0);
        assert_eq!(config.range, 15);
    }

    #[test]
    fn test_disabled_passthrough() {
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 255];
        let config = DebandConfig {
            enabled: false,
            ..Default::default()
        };
        let result = apply_deband(&rgba, 2, 1, &config);
        assert_eq!(result, rgba);
    }

    #[test]
    fn test_transparent_skip() {
        let rgba = vec![255, 0, 0, 0]; // Fully transparent
        let config = DebandConfig {
            enabled: true,
            ..Default::default()
        };
        let result = apply_deband(&rgba, 1, 1, &config);
        assert_eq!(result[3], 0); // Alpha preserved
    }

    #[test]
    fn test_sample_offset_deterministic() {
        let (ox1, oy1) = sample_offset(0x1337, 10, 20, 15);
        let (ox2, oy2) = sample_offset(0x1337, 10, 20, 15);
        assert_eq!((ox1, oy1), (ox2, oy2)); // Same inputs = same outputs
    }

    #[test]
    fn barrett_mod_u16_is_exact_for_all_dividends_and_ranges() {
        for range in 0..=128i32 {
            let span = (range * 2 + 1) as u32;
            let barrett_m = (1u64 << 32).div_ceil(span as u64);
            for n in 0..=65_535u32 {
                assert_eq!(
                    mod_u16(n, span, barrett_m),
                    (n as i32) % (span as i32),
                    "mismatch for n={n}, range={range}, span={span}"
                );
            }
        }
    }

    #[test]
    fn fast_deband_is_bit_exact_with_reference_across_gradients_and_thresholds() {
        let (w, h) = (128usize, 96usize);
        // Construct a rich image spanning flat areas, subtle gradients (diff 1..30),
        // transition-band differences (diff 31..63), high contrast (diff >= 64),
        // and transparent pixels with non-zero RGB.
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                let r = ((x * 2 + y) % 256) as u8;
                let g = ((x / 3) * 17 + (y / 4) * 9) as u8;
                let b = (((x ^ y) * 5) % 256) as u8;
                let a = if (x + y) % 11 == 0 { 0 } else { 200 };
                rgba[idx..idx + 4].copy_from_slice(&[r, g, b, a]);
            }
        }

        for threshold in [0.0f32, 0.5, 1.0, 12.5, 32.0, 64.0, 64.5, 128.0, 255.0] {
            for range in [0u32, 1, 7, 15, 64] {
                let cfg = DebandConfig {
                    enabled: true,
                    threshold,
                    range,
                    seed: 0x1337,
                };
                let fast = apply_deband(&rgba, w, h, &cfg);
                let reference = apply_deband_reference(&rgba, w, h, &cfg);
                assert_eq!(
                    fast, reference,
                    "bit-exact mismatch for threshold={threshold}, range={range}"
                );
            }
        }
    }

    #[test]
    fn tier1_and_tier2_match_reference_on_all_294_real_vobsub_cues() {
        use crate::vobsub::VobSubParser;

        let idx = include_str!("../testfiles/vobsub.idx");
        let sub = include_bytes!("../testfiles/vobsub.sub");
        let mut parser = VobSubParser::new();
        parser.load_from_data(idx, sub.to_vec());
        let cfg = DebandConfig::default();

        assert_eq!(parser.count(), 294);
        for i in 0..parser.count() {
            parser.set_deband_enabled(false);
            let raw = parser.render_at_index(i).expect("raw frame");
            parser.set_deband_enabled(true);
            let opt = parser.render_at_index(i).expect("debanded frame");
            let reference =
                apply_deband_reference(&raw.rgba, raw.width as usize, raw.height as usize, &cfg);
            assert_eq!(opt.rgba, reference, "mismatch on real cue {i}");
        }
    }

    #[test]
    fn palette_needs_deband_correctly_detects_close_and_distant_colors() {
        use crate::utils::rgb_to_rgba;

        let mut pal = VobSubPalette::default();
        pal.rgba[0] = rgb_to_rgba(0, 0, 0, 255);
        pal.rgba[1] = rgb_to_rgba(255, 255, 255, 255);
        pal.rgba[2] = rgb_to_rgba(128, 128, 128, 255);
        pal.rgba[3] = rgb_to_rgba(160, 128, 128, 255); // diff 32 from index 2!

        // Indices 0, 1, 2 are >= 127 apart -> guaranteed no-op at threshold 64.
        assert!(!palette_needs_deband(0b0110, 0b0111, &pal, 64.0));
        // Adding index 3 (diff 32 from index 2) must trigger deband.
        assert!(palette_needs_deband(0b1110, 0b1111, &pal, 64.0));
        // Transparent close color still affects opaque neighbors -> must trigger.
        assert!(palette_needs_deband(0b0100, 0b1100, &pal, 64.0));
        // Zero threshold must not skip (NaN behavior).
        assert!(palette_needs_deband(0b0110, 0b0111, &pal, 0.0));
    }
}
