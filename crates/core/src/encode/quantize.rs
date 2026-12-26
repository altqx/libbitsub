//! Alpha-aware color quantization for graphical subtitles (PGS, DVB-SUB, VobSub/MKS).
//!
//! Pure Rust, zero extra dependencies:
//! - Exact-palette fast path when unique visible colors fit inside the target budget.
//! - Premultiplied-alpha 4D Median-Cut for 16/256-color palettes (index `0` always transparent).
//! - Optional Floyd-Steinberg error diffusion (`DitherMode::FloydSteinberg`).
//! - Two-pass VobSub solver: global 16-color RGB palette + per-cue 4-color + 4-bit alpha,
//!   plus horizontal band planning for DVD `CHG_COLCON` (`0x07`) when a cue needs >4 colors.

use std::collections::HashMap;

use super::{DitherMode, EncodeCue};

/// Result of quantizing an RGBA image to an indexed palette.
/// Index `0` is always fully transparent `[0, 0, 0, 0]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuantizedImage {
    pub indices: Vec<u8>,
    pub palette: Vec<[u8; 4]>,
}

/// Result of quantizing a single VobSub cue against a 16-color global `.idx` RGB palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VobSubQuantizedCue {
    /// 2-bit pixel values (`0..=3`) of length `width * height`.
    pub indices: Vec<u8>,
    /// Mapping from 2-bit pixel values `[0, 1, 2, 3]` to 4-bit `.idx` palette indices (`0..=15`).
    pub color_indices: [u8; 4],
    /// Mapping from 2-bit pixel values `[0, 1, 2, 3]` to 4-bit alpha values (`0..=15`, `0` transparent, `15` opaque).
    pub alpha_values: [u8; 4],
    /// Optional per-band `CHG_COLCON` overrides when a cue needs >4 colors across vertical bands.
    pub colcon_bands: Vec<ColconBand>,
}

/// One vertical band override for DVD `CHG_COLCON` (`0x07`) PXCTLI entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColconBand {
    /// Inclusive starting row relative to the SPU's top (`0..height`).
    pub start_row: u16,
    /// Inclusive ending row relative to the SPU's top (`start_row..height`).
    pub end_row: u16,
    /// Horizontal segments within `[start_row..=end_row]` (max 8 per DVD spec, usually 1..=4).
    pub segments: Vec<ColconSegment>,
}

/// A horizontal color/alpha override segment inside a `ColconBand`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColconSegment {
    /// Starting column relative to the SPU's left (`0..width`, sorted ascending).
    pub start_col: u16,
    /// Mapping from 2-bit pixel values `[0, 1, 2, 3]` to 4-bit `.idx` palette indices (`0..=15`).
    pub color_indices: [u8; 4],
    /// Mapping from 2-bit pixel values `[0, 1, 2, 3]` to 4-bit alpha values (`0..=15`).
    pub alpha_values: [u8; 4],
}

/// Premultiplied 4D weighted distance between two RGBA colors.
#[inline]
fn rgba_distance_sq(a: [u8; 4], b: [u8; 4]) -> u64 {
    let aa = a[3] as i64;
    let ba = b[3] as i64;
    let da = aa - ba;
    let dr = (a[0] as i64 * aa - b[0] as i64 * ba) / 255;
    let dg = (a[1] as i64 * aa - b[1] as i64 * ba) / 255;
    let db = (a[2] as i64 * aa - b[2] as i64 * ba) / 255;
    (dr * dr + dg * dg + db * db + (da * da * 3) / 2) as u64
}

#[inline]
fn rgb_distance_sq(a: [u8; 3], b: [u8; 3]) -> u64 {
    let dr = a[0] as i64 - b[0] as i64;
    let dg = a[1] as i64 - b[1] as i64;
    let db = a[2] as i64 - b[2] as i64;
    (dr * dr + dg * dg + db * db) as u64
}

#[derive(Clone, Copy)]
struct WeightedRgba {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    weight: u64,
}

#[derive(Clone, Copy)]
struct WeightedRgb {
    r: u8,
    g: u8,
    b: u8,
    weight: u64,
}

fn median_cut_rgba(mut items: Vec<WeightedRgba>, target: usize) -> Vec<[u8; 4]> {
    if items.is_empty() || target == 0 {
        return Vec::new();
    }
    if items.len() <= target {
        return items.into_iter().map(|c| [c.r, c.g, c.b, c.a]).collect();
    }

    let mut boxes: Vec<Vec<WeightedRgba>> = vec![items.drain(..).collect()];

    while boxes.len() < target {
        let mut best_idx = None;
        let mut best_score = 0u64;
        let mut best_axis = 0usize;

        for (i, bx) in boxes.iter().enumerate() {
            if bx.len() <= 1 {
                continue;
            }
            let (mut min_v, mut max_v) = ([255u8; 4], [0u8; 4]);
            let mut total_w = 0u64;
            for c in bx {
                let vals = [c.r, c.g, c.b, c.a];
                for ch in 0..4 {
                    min_v[ch] = min_v[ch].min(vals[ch]);
                    max_v[ch] = max_v[ch].max(vals[ch]);
                }
                total_w = total_w.saturating_add(c.weight);
            }
            let ranges = [
                (max_v[0] - min_v[0]) as u64,
                (max_v[1] - min_v[1]) as u64,
                (max_v[2] - min_v[2]) as u64,
                ((max_v[3] - min_v[3]) as u64 * 3) / 2,
            ];
            let (axis, &max_range) = ranges
                .iter()
                .enumerate()
                .max_by_key(|&(_, r)| r)
                .unwrap();
            if max_range == 0 {
                continue;
            }
            let score = max_range.saturating_mul(total_w.max(1));
            if score > best_score {
                best_score = score;
                best_idx = Some(i);
                best_axis = axis;
            }
        }

        let Some(split_idx) = best_idx else {
            break;
        };

        let mut bx = boxes.swap_remove(split_idx);
        bx.sort_unstable_by_key(|c| match best_axis {
            0 => c.r,
            1 => c.g,
            2 => c.b,
            _ => c.a,
        });

        let total_w: u64 = bx.iter().map(|c| c.weight).sum();
        let half = total_w / 2;
        let mut acc = 0u64;
        let mut mid = 1usize;
        for (i, c) in bx.iter().enumerate() {
            acc += c.weight;
            if acc >= half && i > 0 {
                mid = i;
                break;
            }
        }
        let right = bx.split_off(mid.min(bx.len() - 1));
        boxes.push(bx);
        boxes.push(right);
    }

    let mut centroids: Vec<[u8; 4]> = boxes
        .into_iter()
        .filter(|bx| !bx.is_empty())
        .map(|bx| {
            let (mut sr, mut sg, mut sb, mut sa, mut sw, mut swa) = (0u128, 0u128, 0u128, 0u128, 0u128, 0u128);
            for c in &bx {
                let w = c.weight as u128;
                let wa = w * (c.a as u128).max(1);
                sr += c.r as u128 * wa;
                sg += c.g as u128 * wa;
                sb += c.b as u128 * wa;
                sa += c.a as u128 * w;
                swa += wa;
                sw += w;
            }
            let r = if swa > 0 { ((sr + swa / 2) / swa).min(255) as u8 } else { 0 };
            let g = if swa > 0 { ((sg + swa / 2) / swa).min(255) as u8 } else { 0 };
            let b = if swa > 0 { ((sb + swa / 2) / swa).min(255) as u8 } else { 0 };
            let a = if sw > 0 { ((sa + sw / 2) / sw).clamp(1, 255) as u8 } else { 255 };
            [r, g, b, a]
        })
        .collect();

    centroids.sort_unstable();
    centroids.dedup();
    centroids
}

fn median_cut_rgb(mut items: Vec<WeightedRgb>, target: usize) -> Vec<[u8; 3]> {
    if items.is_empty() || target == 0 {
        return Vec::new();
    }
    if items.len() <= target {
        return items.into_iter().map(|c| [c.r, c.g, c.b]).collect();
    }

    let mut boxes: Vec<Vec<WeightedRgb>> = vec![items.drain(..).collect()];

    while boxes.len() < target {
        let mut best_idx = None;
        let mut best_score = 0u64;
        let mut best_axis = 0usize;

        for (i, bx) in boxes.iter().enumerate() {
            if bx.len() <= 1 {
                continue;
            }
            let (mut min_v, mut max_v) = ([255u8; 3], [0u8; 3]);
            let mut total_w = 0u64;
            for c in bx {
                let vals = [c.r, c.g, c.b];
                for ch in 0..3 {
                    min_v[ch] = min_v[ch].min(vals[ch]);
                    max_v[ch] = max_v[ch].max(vals[ch]);
                }
                total_w = total_w.saturating_add(c.weight);
            }
            let ranges = [
                (max_v[0] - min_v[0]) as u64,
                (max_v[1] - min_v[1]) as u64,
                (max_v[2] - min_v[2]) as u64,
            ];
            let (axis, &max_range) = ranges
                .iter()
                .enumerate()
                .max_by_key(|&(_, r)| r)
                .unwrap();
            if max_range == 0 {
                continue;
            }
            let score = max_range.saturating_mul(total_w.max(1));
            if score > best_score {
                best_score = score;
                best_idx = Some(i);
                best_axis = axis;
            }
        }

        let Some(split_idx) = best_idx else {
            break;
        };

        let mut bx = boxes.swap_remove(split_idx);
        bx.sort_unstable_by_key(|c| match best_axis {
            0 => c.r,
            1 => c.g,
            _ => c.b,
        });

        let total_w: u64 = bx.iter().map(|c| c.weight).sum();
        let half = total_w / 2;
        let mut acc = 0u64;
        let mut mid = 1usize;
        for (i, c) in bx.iter().enumerate() {
            acc += c.weight;
            if acc >= half && i > 0 {
                mid = i;
                break;
            }
        }
        let right = bx.split_off(mid.min(bx.len() - 1));
        boxes.push(bx);
        boxes.push(right);
    }

    let mut centroids: Vec<[u8; 3]> = boxes
        .into_iter()
        .filter(|bx| !bx.is_empty())
        .map(|bx| {
            let (mut sr, mut sg, mut sb, mut sw) = (0u128, 0u128, 0u128, 0u128);
            for c in &bx {
                let w = c.weight as u128;
                sr += c.r as u128 * w;
                sg += c.g as u128 * w;
                sb += c.b as u128 * w;
                sw += w;
            }
            if sw == 0 {
                [0, 0, 0]
            } else {
                [
                    ((sr + sw / 2) / sw).min(255) as u8,
                    ((sg + sw / 2) / sw).min(255) as u8,
                    ((sb + sw / 2) / sw).min(255) as u8,
                ]
            }
        })
        .collect();

    centroids.sort_unstable();
    centroids.dedup();
    centroids
}

#[inline]
fn nearest_palette_index(px: [u8; 4], palette: &[[u8; 4]]) -> u8 {
    if px[3] == 0 {
        return 0;
    }
    let mut best_idx = 0usize;
    let mut best_dist = u64::MAX;
    for (i, &cand) in palette.iter().enumerate() {
        let d = rgba_distance_sq(px, cand);
        if d < best_dist {
            best_dist = d;
            best_idx = i;
            if d == 0 {
                break;
            }
        }
    }
    best_idx as u8
}

/// Quantize an unpremultiplied RGBA image (`width * height * 4` bytes) to at most `max_colors`
/// palette entries (`2..=256`). Index `0` is ALWAYS `[0, 0, 0, 0]` (fully transparent).
pub fn quantize_rgba(
    rgba: &[u8],
    width: u16,
    height: u16,
    max_colors: usize,
    dither: DitherMode,
) -> QuantizedImage {
    let w = width as usize;
    let h = height as usize;
    let pixel_count = w * h;
    let max_colors = max_colors.clamp(2, 256);
    let max_visible = max_colors - 1;

    // Build exact color histogram (skipping alpha == 0 pixels).
    let mut hist: HashMap<[u8; 4], u64> = HashMap::new();
    for chunk in rgba.chunks_exact(4).take(pixel_count) {
        if chunk[3] != 0 {
            let key = [chunk[0], chunk[1], chunk[2], chunk[3]];
            *hist.entry(key).or_insert(0) += 1;
        }
    }

    let mut palette = Vec::with_capacity(max_colors.min(hist.len() + 1));
    palette.push([0, 0, 0, 0]);

    if hist.len() <= max_visible {
        // Exact lossless fast path!
        let mut exact_lookup: HashMap<[u8; 4], u8> = HashMap::with_capacity(hist.len());
        let mut keys: Vec<[u8; 4]> = hist.into_keys().collect();
        keys.sort_unstable();
        for color in keys {
            let idx = palette.len() as u8;
            palette.push(color);
            exact_lookup.insert(color, idx);
        }

        let mut indices = Vec::with_capacity(pixel_count);
        for chunk in rgba.chunks_exact(4).take(pixel_count) {
            if chunk[3] == 0 {
                indices.push(0);
            } else {
                let key = [chunk[0], chunk[1], chunk[2], chunk[3]];
                indices.push(*exact_lookup.get(&key).unwrap_or(&0));
            }
        }
        return QuantizedImage { indices, palette };
    }

    // 4D Median-Cut in RGBA space for visible pixels.
    let mut items: Vec<WeightedRgba> = hist
        .into_iter()
        .map(|([r, g, b, a], weight)| WeightedRgba { r, g, b, a, weight })
        .collect();
    items.sort_unstable_by_key(|c| (c.r, c.g, c.b, c.a));
    let visible_colors = median_cut_rgba(items, max_visible);
    palette.extend_from_slice(&visible_colors);

    let indices = map_rgba_to_palette(rgba, w, h, &palette, dither);
    QuantizedImage { indices, palette }
}

/// Map RGBA pixels onto a fixed palette (with index 0 reserved for transparent), optionally dithering.
pub fn map_rgba_to_palette(
    rgba: &[u8],
    width: usize,
    height: usize,
    palette: &[[u8; 4]],
    dither: DitherMode,
) -> Vec<u8> {
    let pixel_count = width * height;
    let mut indices = vec![0u8; pixel_count];

    match dither {
        DitherMode::None => {
            let mut cache: HashMap<[u8; 4], u8> = HashMap::new();
            for (i, chunk) in rgba.chunks_exact(4).take(pixel_count).enumerate() {
                if chunk[3] == 0 {
                    indices[i] = 0;
                    continue;
                }
                let px = [chunk[0], chunk[1], chunk[2], chunk[3]];
                let idx = *cache
                    .entry(px)
                    .or_insert_with(|| nearest_palette_index(px, palette));
                indices[i] = idx;
            }
        }
        DitherMode::FloydSteinberg => {
            let mut buf: Vec<[f32; 4]> = rgba
                .chunks_exact(4)
                .take(pixel_count)
                .map(|c| [c[0] as f32, c[1] as f32, c[2] as f32, c[3] as f32])
                .collect();

            for y in 0..height {
                for x in 0..width {
                    let i = y * width + x;
                    let orig_a = rgba[i * 4 + 3];
                    if orig_a == 0 {
                        indices[i] = 0;
                        continue;
                    }
                    let px = [
                        buf[i][0].round().clamp(0.0, 255.0) as u8,
                        buf[i][1].round().clamp(0.0, 255.0) as u8,
                        buf[i][2].round().clamp(0.0, 255.0) as u8,
                        buf[i][3].round().clamp(0.0, 255.0) as u8,
                    ];
                    let idx = nearest_palette_index(px, palette);
                    indices[i] = idx;
                    let chosen = palette[idx as usize];
                    let err = [
                        buf[i][0] - chosen[0] as f32,
                        buf[i][1] - chosen[1] as f32,
                        buf[i][2] - chosen[2] as f32,
                        buf[i][3] - chosen[3] as f32,
                    ];

                    let spread = |buf: &mut [[f32; 4]], nx: isize, ny: isize, factor: f32| {
                        if nx >= 0 && (nx as usize) < width && ny >= 0 && (ny as usize) < height {
                            let ni = ny as usize * width + nx as usize;
                            if rgba[ni * 4 + 3] != 0 {
                                for c in 0..4 {
                                    buf[ni][c] = (buf[ni][c] + err[c] * factor).clamp(0.0, 255.0);
                                }
                            }
                        }
                    };
                    spread(&mut buf, x as isize + 1, y as isize, 7.0 / 16.0);
                    spread(&mut buf, x as isize - 1, y as isize + 1, 3.0 / 16.0);
                    spread(&mut buf, x as isize, y as isize + 1, 5.0 / 16.0);
                    spread(&mut buf, x as isize + 1, y as isize + 1, 1.0 / 16.0);
                }
            }
        }
    }

    indices
}

/// Derive an optimal 16-entry RGB global `.idx` palette across all cues in a VobSub/MKS track.
/// Slot `0` is kept `[0, 0, 0]` (black, used for transparent background); slots `1..16` capture
/// up to 15 dominant visible RGB colors (or all unique visible colors if `<= 15`).
pub fn build_global_vobsub_palette(cues: &[EncodeCue]) -> [[u8; 3]; 16] {
    let mut hist: HashMap<[u8; 3], u64> = HashMap::new();

    for cue in cues {
        for region in &cue.regions {
            let rgba = region.pixels.to_rgba();
            for px in rgba.chunks_exact(4) {
                if px[3] != 0 {
                    let key = [px[0], px[1], px[2]];
                    *hist.entry(key).or_insert(0) += px[3] as u64;
                }
            }
        }
    }

    let mut out = [[0u8; 3]; 16];
    if hist.is_empty() {
        out[1] = [255, 255, 255];
        out[2] = [128, 128, 128];
        out[3] = [64, 64, 64];
        return out;
    }

    // Reserve slot 0 for black `[0, 0, 0]` if present or background, fill slots 1..16 (up to 15 colors,
    // or all 16 if `[0,0,0]` is not needed separately).
    let has_black = hist.contains_key(&[0, 0, 0]);
    let target = if has_black { 16 } else { 15 };
    let mut items: Vec<WeightedRgb> = hist
        .into_iter()
        .map(|([r, g, b], weight)| WeightedRgb { r, g, b, weight })
        .collect();
    items.sort_unstable_by_key(|c| (c.r, c.g, c.b));
    let colors = median_cut_rgb(items, target);

    if has_black {
        // Put black at slot 0, rest at 1..
        let mut slot = 1usize;
        for c in colors {
            if c == [0, 0, 0] {
                continue;
            }
            if slot < 16 {
                out[slot] = c;
                slot += 1;
            }
        }
    } else {
        for (i, c) in colors.into_iter().take(15).enumerate() {
            out[i + 1] = c;
        }
    }

    out
}

#[inline]
fn nearest_global_rgb(rgb: [u8; 3], global_palette: &[[u8; 3]; 16]) -> u8 {
    let mut best_idx = 0usize;
    let mut best_dist = u64::MAX;
    for (i, &cand) in global_palette.iter().enumerate() {
        let d = rgb_distance_sq(rgb, cand);
        if d < best_dist {
            best_dist = d;
            best_idx = i;
            if d == 0 {
                break;
            }
        }
    }
    best_idx as u8
}

#[inline]
fn alpha_to_4bit(a: u8) -> u8 {
    ((a as u16 * 15 + 127) / 255).min(15) as u8
}

/// Select the best 3 visible `(global_palette_idx, alpha4)` pairs for a slice of RGBA pixels.
fn solve_3_visible_vobsub_entries(
    rgba_slice: &[u8],
    global_palette: &[[u8; 3]; 16],
) -> ([(u8, u8); 4], usize) {
    // Histogram of (global_idx, alpha4) pairs.
    let mut pairs: HashMap<(u8, u8), u64> = HashMap::new();
    for px in rgba_slice.chunks_exact(4) {
        let a4 = alpha_to_4bit(px[3]);
        if a4 == 0 {
            continue;
        }
        let gi = nearest_global_rgb([px[0], px[1], px[2]], global_palette);
        *pairs.entry((gi, a4)).or_insert(0) += 1;
    }

    let distinct_pairs = pairs.len();
    let mut color_indices = [0u8; 4];
    let mut alpha_values = [0u8; 4];

    if distinct_pairs == 0 {
        return ([(0, 0); 4], 0);
    }

    if distinct_pairs <= 3 {
        let mut list: Vec<((u8, u8), u64)> = pairs.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (slot, ((gi, a4), _)) in list.into_iter().enumerate() {
            color_indices[slot + 1] = gi;
            alpha_values[slot + 1] = a4;
        }
        return (
            [
                (color_indices[0], alpha_values[0]),
                (color_indices[1], alpha_values[1]),
                (color_indices[2], alpha_values[2]),
                (color_indices[3], alpha_values[3]),
            ],
            distinct_pairs,
        );
    }

    // Run 4D Median-Cut on the quantized (RGB, alpha4*17) pairs to get 3 clusters, then snap
    // each centroid to the nearest (global_palette_idx, alpha4).
    let mut items: Vec<WeightedRgba> = pairs
        .iter()
        .map(|(&(gi, a4), &w)| {
            let rgb = global_palette[gi as usize];
            WeightedRgba {
                r: rgb[0],
                g: rgb[1],
                b: rgb[2],
                a: a4 * 17,
                weight: w,
            }
        })
        .collect();
    items.sort_unstable_by_key(|c| (c.r, c.g, c.b, c.a));

    let centroids = median_cut_rgba(items, 3);
    let mut chosen: Vec<(u8, u8)> = Vec::with_capacity(3);
    for c in centroids {
        let gi = nearest_global_rgb([c[0], c[1], c[2]], global_palette);
        let a4 = alpha_to_4bit(c[3]).max(1);
        if !chosen.contains(&(gi, a4)) {
            chosen.push((gi, a4));
        }
    }

    // Fill any remaining slots with highest-weight unselected pairs.
    if chosen.len() < 3 {
        let mut by_weight: Vec<((u8, u8), u64)> = pairs.into_iter().collect();
        by_weight.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (pair, _) in by_weight {
            if chosen.len() == 3 {
                break;
            }
            if !chosen.contains(&pair) {
                chosen.push(pair);
            }
        }
    }

    for (slot, (gi, a4)) in chosen.into_iter().take(3).enumerate() {
        color_indices[slot + 1] = gi;
        alpha_values[slot + 1] = a4;
    }

    (
        [
            (color_indices[0], alpha_values[0]),
            (color_indices[1], alpha_values[1]),
            (color_indices[2], alpha_values[2]),
            (color_indices[3], alpha_values[3]),
        ],
        distinct_pairs,
    )
}

/// Quantize a single VobSub cue against `global_palette`.
///
/// When `allow_chg_colcon` is `true` and the cue contains >3 distinct visible `(global_color, alpha4)`
/// pairs (e.g. a multi-color subtitle with distinct top/bottom lines or left/right speaker colors),
/// this automatically plans DVD `CHG_COLCON` (`0x07`) horizontal/vertical band overrides while
/// keeping ≤3-visible-color cues strictly standard 4-color (empty `colcon_bands`).
pub fn quantize_vobsub_cue(
    rgba: &[u8],
    width: u16,
    height: u16,
    global_palette: &[[u8; 3]; 16],
    dither: DitherMode,
    allow_chg_colcon: bool,
) -> VobSubQuantizedCue {
    let w = width as usize;
    let h = height as usize;

    let (base_entries, distinct_pairs) = solve_3_visible_vobsub_entries(rgba, global_palette);
    let base_colors = [
        base_entries[0].0,
        base_entries[1].0,
        base_entries[2].0,
        base_entries[3].0,
    ];
    let base_alphas = [
        base_entries[0].1,
        base_entries[1].1,
        base_entries[2].1,
        base_entries[3].1,
    ];

    let build_rgba_pal = |colors: [u8; 4], alphas: [u8; 4]| -> [[u8; 4]; 4] {
        let mut p = [[0u8; 4]; 4];
        for i in 0..4 {
            let rgb = global_palette[colors[i] as usize];
            p[i] = [rgb[0], rgb[1], rgb[2], alphas[i] * 17];
        }
        p
    };

    // Fast path: <=3 visible colors or CHG_COLCON disabled -> standard 4-color SPU.
    if !allow_chg_colcon || distinct_pairs <= 3 || h < 2 {
        let pal4 = build_rgba_pal(base_colors, base_alphas);
        let indices = map_rgba_to_palette(rgba, w, h, &pal4, dither);
        return VobSubQuantizedCue {
            indices,
            color_indices: base_colors,
            alpha_values: base_alphas,
            colcon_bands: Vec::new(),
        };
    }

    // CHG_COLCON planning: partition rows into contiguous vertical bands where each band
    // has its own optimal 3 visible colors (and check whether CHG_COLCON materially reduces error).
    // Step 1: solve each row's preferred 3 visible colors, then merge adjacent rows sharing
    // the same (or compatible) 3-color set into bands (capped at 16 bands to stay compact).
    let mut row_palettes: Vec<([u8; 4], [u8; 4])> = Vec::with_capacity(h);
    let mut row_has_ink: Vec<bool> = Vec::with_capacity(h);

    for y in 0..h {
        let row_slice = &rgba[y * w * 4..(y + 1) * w * 4];
        let (entries, count) = solve_3_visible_vobsub_entries(row_slice, global_palette);
        row_has_ink.push(count > 0);
        row_palettes.push((
            [entries[0].0, entries[1].0, entries[2].0, entries[3].0],
            [entries[0].1, entries[1].1, entries[2].1, entries[3].1],
        ));
    }

    // Group contiguous non-empty rows with compatible palettes into bands.
    // Two rows are merged if their union of visible (gi, a4) pairs fits in <= 3 entries,
    // or if they already have identical solved palettes.
    struct RawBand {
        start_row: usize,
        end_row: usize,
        colors: [u8; 4],
        alphas: [u8; 4],
    }

    let mut bands: Vec<RawBand> = Vec::new();
    let mut y = 0usize;
    while y < h {
        if !row_has_ink[y] {
            y += 1;
            continue;
        }
        let start = y;
        let mut end = y;
        let mut cur_colors = row_palettes[y].0;
        let mut cur_alphas = row_palettes[y].1;

        while end + 1 < h {
            if !row_has_ink[end + 1] {
                break;
            }
            let next_slice = &rgba[start * w * 4..(end + 2) * w * 4];
            let (merged_entries, merged_distinct) =
                solve_3_visible_vobsub_entries(next_slice, global_palette);
            let same_as_cur = row_palettes[end + 1] == (cur_colors, cur_alphas);
            if merged_distinct <= 3 || same_as_cur {
                end += 1;
                cur_colors = [
                    merged_entries[0].0,
                    merged_entries[1].0,
                    merged_entries[2].0,
                    merged_entries[3].0,
                ];
                cur_alphas = [
                    merged_entries[0].1,
                    merged_entries[1].1,
                    merged_entries[2].1,
                    merged_entries[3].1,
                ];
            } else {
                break;
            }
        }

        bands.push(RawBand {
            start_row: start,
            end_row: end,
            colors: cur_colors,
            alphas: cur_alphas,
        });
        y = end + 1;
    }

    // Check if bands actually differ from base palette and stay within a sensible count (<= 16).
    let differs = bands
        .iter()
        .any(|b| b.colors != base_colors || b.alphas != base_alphas);
    if !differs || bands.len() <= 1 || bands.len() > 16 {
        // Also check horizontal split (left vs right) on a single band when distinct_pairs > 3!
        if bands.len() == 1 && w >= 4 {
            if let Some(hsplit) = try_horizontal_colcon_split(
                rgba,
                w,
                h,
                bands[0].start_row,
                bands[0].end_row,
                global_palette,
                dither,
                base_colors,
                base_alphas,
            ) {
                return hsplit;
            }
        }
        let pal4 = build_rgba_pal(base_colors, base_alphas);
        let indices = map_rgba_to_palette(rgba, w, h, &pal4, dither);
        return VobSubQuantizedCue {
            indices,
            color_indices: base_colors,
            alpha_values: base_alphas,
            colcon_bands: Vec::new(),
        };
    }

    // Compare total squared error with vs without CHG_COLCON; emit only if it genuinely improves quality.
    let base_pal4 = build_rgba_pal(base_colors, base_alphas);
    let base_indices = map_rgba_to_palette(rgba, w, h, &base_pal4, dither);
    let mut base_err = 0u128;
    for (i, px) in rgba.chunks_exact(4).take(w * h).enumerate() {
        if px[3] != 0 {
            base_err += rgba_distance_sq([px[0], px[1], px[2], px[3]], base_pal4[base_indices[i] as usize]) as u128;
        }
    }

    let mut band_indices = base_indices.clone();
    let mut colcon_bands = Vec::new();
    for b in &bands {
        let pal4 = build_rgba_pal(b.colors, b.alphas);
        let band_h = b.end_row - b.start_row + 1;
        let band_rgba = &rgba[b.start_row * w * 4..(b.end_row + 1) * w * 4];
        let mapped = map_rgba_to_palette(band_rgba, w, band_h, &pal4, dither);
        band_indices[b.start_row * w..(b.end_row + 1) * w].copy_from_slice(&mapped);

        if b.colors != base_colors || b.alphas != base_alphas {
            colcon_bands.push(ColconBand {
                start_row: b.start_row as u16,
                end_row: b.end_row as u16,
                segments: vec![ColconSegment {
                    start_col: 0,
                    color_indices: b.colors,
                    alpha_values: b.alphas,
                }],
            });
        }
    }

    let mut band_err = 0u128;
    for b in &bands {
        let pal4 = build_rgba_pal(b.colors, b.alphas);
        for row in b.start_row..=b.end_row {
            for col in 0..w {
                let idx = row * w + col;
                let off = idx * 4;
                if rgba[off + 3] != 0 {
                    let px = [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]];
                    band_err += rgba_distance_sq(px, pal4[band_indices[idx] as usize]) as u128;
                }
            }
        }
    }

    if colcon_bands.is_empty() || band_err >= base_err {
        return VobSubQuantizedCue {
            indices: base_indices,
            color_indices: base_colors,
            alpha_values: base_alphas,
            colcon_bands: Vec::new(),
        };
    }

    VobSubQuantizedCue {
        indices: band_indices,
        color_indices: base_colors,
        alpha_values: base_alphas,
        colcon_bands,
    }
}

/// Try a horizontal left/right `CHG_COLCON` split for a single band (e.g. side-by-side colored text).
#[allow(clippy::too_many_arguments)]
fn try_horizontal_colcon_split(
    rgba: &[u8],
    w: usize,
    h: usize,
    start_row: usize,
    end_row: usize,
    global_palette: &[[u8; 3]; 16],
    dither: DitherMode,
    base_colors: [u8; 4],
    base_alphas: [u8; 4],
) -> Option<VobSubQuantizedCue> {
    let mid = w / 2;
    let mut left_px = Vec::new();
    let mut right_px = Vec::new();
    for row in start_row..=end_row {
        let row_off = row * w * 4;
        left_px.extend_from_slice(&rgba[row_off..row_off + mid * 4]);
        right_px.extend_from_slice(&rgba[row_off + mid * 4..row_off + w * 4]);
    }
    let (le, lc) = solve_3_visible_vobsub_entries(&left_px, global_palette);
    let (re, rc) = solve_3_visible_vobsub_entries(&right_px, global_palette);
    if lc == 0 || rc == 0 {
        return None;
    }
    let l_colors = [le[0].0, le[1].0, le[2].0, le[3].0];
    let l_alphas = [le[0].1, le[1].1, le[2].1, le[3].1];
    let r_colors = [re[0].0, re[1].0, re[2].0, re[3].0];
    let r_alphas = [re[0].1, re[1].1, re[2].1, re[3].1];
    if l_colors == r_colors && l_alphas == r_alphas {
        return None;
    }

    let build_pal = |c: [u8; 4], a: [u8; 4]| -> [[u8; 4]; 4] {
        let mut p = [[0u8; 4]; 4];
        for i in 0..4 {
            let rgb = global_palette[c[i] as usize];
            p[i] = [rgb[0], rgb[1], rgb[2], a[i] * 17];
        }
        p
    };

    let base_pal = build_pal(base_colors, base_alphas);
    let l_pal = build_pal(l_colors, l_alphas);
    let r_pal = build_pal(r_colors, r_alphas);

    let base_indices = map_rgba_to_palette(rgba, w, h, &base_pal, dither);
    let mut base_err = 0u128;
    let mut split_indices = base_indices.clone();
    let mut split_err = 0u128;

    for row in start_row..=end_row {
        for col in 0..w {
            let idx = row * w + col;
            let off = idx * 4;
            if rgba[off + 3] == 0 {
                split_indices[idx] = 0;
                continue;
            }
            let px = [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]];
            base_err += rgba_distance_sq(px, base_pal[base_indices[idx] as usize]) as u128;
            let pal = if col < mid { &l_pal } else { &r_pal };
            let si = nearest_palette_index(px, pal);
            split_indices[idx] = si;
            split_err += rgba_distance_sq(px, pal[si as usize]) as u128;
        }
    }

    if split_err >= base_err {
        return None;
    }

    Some(VobSubQuantizedCue {
        indices: split_indices,
        color_indices: base_colors,
        alpha_values: base_alphas,
        colcon_bands: vec![ColconBand {
            start_row: start_row as u16,
            end_row: end_row as u16,
            segments: vec![
                ColconSegment {
                    start_col: 0,
                    color_indices: l_colors,
                    alpha_values: l_alphas,
                },
                ColconSegment {
                    start_col: mid as u16,
                    color_indices: r_colors,
                    alpha_values: r_alphas,
                },
            ],
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::EncodeRegion;

    #[test]
    fn exact_fast_path_preserves_colors_and_transparent_zero() {
        let rgba = vec![
            0, 0, 0, 0,       // transparent
            255, 0, 0, 255,   // red
            0, 255, 0, 128,   // semi-green
            255, 0, 0, 255,   // red
        ];
        let q = quantize_rgba(&rgba, 2, 2, 255, DitherMode::None);
        assert_eq!(q.palette[0], [0, 0, 0, 0]);
        assert_eq!(q.indices[0], 0);
        assert_eq!(q.palette[q.indices[1] as usize], [255, 0, 0, 255]);
        assert_eq!(q.palette[q.indices[2] as usize], [0, 255, 0, 128]);
        assert_eq!(q.indices[1], q.indices[3]);
    }

    #[test]
    fn median_cut_reduces_large_palette() {
        let mut rgba = Vec::with_capacity(32 * 32 * 4);
        for y in 0..32u8 {
            for x in 0..32u8 {
                rgba.extend_from_slice(&[x * 8, y * 8, 128, 255]);
            }
        }
        let q = quantize_rgba(&rgba, 32, 32, 16, DitherMode::None);
        assert!(q.palette.len() <= 16);
        assert_eq!(q.palette[0], [0, 0, 0, 0]);
        assert_eq!(q.indices.len(), 32 * 32);
    }

    #[test]
    fn vobsub_colcon_plans_vertical_bands_for_multi_color_cue() {
        // Top 2 rows: red + green + blue; bottom 2 rows: yellow + cyan + magenta (6 colors > 3).
        let mut rgba = Vec::new();
        let top_colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 0, 0, 255]];
        let bot_colors = [[255, 255, 0, 255], [0, 255, 255, 255], [255, 0, 255, 255], [255, 255, 0, 255]];
        for _ in 0..2 {
            for c in top_colors {
                rgba.extend_from_slice(&c);
            }
        }
        for _ in 0..2 {
            for c in bot_colors {
                rgba.extend_from_slice(&c);
            }
        }
        let cue = EncodeCue::new(1000, 3000, vec![EncodeRegion::from_rgba(0, 0, 4, 4, rgba.clone())]);
        let global = build_global_vobsub_palette(&[cue]);
        let q = quantize_vobsub_cue(&rgba, 4, 4, &global, DitherMode::None, true);
        assert!(!q.colcon_bands.is_empty(), "expected CHG_COLCON bands for 6-color vertical cue");
    }
}
