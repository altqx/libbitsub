//! Alpha-aware color quantization for graphical subtitles (PGS, DVB-SUB, VobSub/MKS).
//!
//! Pure Rust, zero extra dependencies:
//! - Open-addressed packed-u32 hash tables for exact histograms & lossless palette mapping.
//! - Premultiplied-alpha 4D Median-Cut (`BinaryHeap` + 256-bucket stable counting sort) for
//!   16/256-color palettes (index `0` always transparent).
//! - Exact premultiplied-alpha 4D KD-tree nearest-palette search (zero runtime divisions).
//! - Optional 2-row Floyd-Steinberg error diffusion (`DitherMode::FloydSteinberg`) with a
//!   direct-mapped color cache.
//! - Two-pass VobSub solver: global 16-color RGB palette + per-cue 4-color + 4-bit alpha,
//!   plus O(H × W) row-histogram horizontal/vertical band planning for DVD `CHG_COLCON` (`0x07`).

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use super::{DitherMode, EncodeCue, PixelBuffer};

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
    /// Mapping from 2-bit pixel values `[0, 1, 2, 3]` to 4-bit alpha values (`0..=15`, `0` transparent, `15` opaque).
    pub alpha_values: [u8; 4],
}

const GOLDEN_RATIO_32: u32 = 0x9E37_79B1;

struct RgbaColorMap {
    keys: Vec<u32>,
    vals: Vec<u32>,
    len: usize,
    mask: usize,
    shift: u32,
}

struct RgbaPaletteLut(RgbaColorMap);

impl RgbaColorMap {
    const EMPTY_SLOT_KEY: u32 = 0;

    #[inline]
    fn pack_visible_key(rgba: [u8; 4]) -> u32 {
        debug_assert!(rgba[3] != 0);
        let key = u32::from_be_bytes(rgba);
        debug_assert!(key != Self::EMPTY_SLOT_KEY);
        key
    }

    fn with_capacity_hint(expected_unique: usize) -> Self {
        let cap = (expected_unique.saturating_mul(2))
            .next_power_of_two()
            .clamp(16, 1 << 22);
        Self {
            keys: vec![Self::EMPTY_SLOT_KEY; cap],
            vals: vec![0u32; cap],
            len: 0,
            mask: cap - 1,
            shift: 32 - cap.trailing_zeros(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn hash_slot(&self, key: u32) -> usize {
        (key.wrapping_mul(GOLDEN_RATIO_32) >> self.shift) as usize
    }

    #[cold]
    fn grow(&mut self) {
        let new_cap = (self.keys.len() * 2).max(16);
        let new_mask = new_cap - 1;
        let new_shift = 32 - new_cap.trailing_zeros();
        let mut new_keys = vec![Self::EMPTY_SLOT_KEY; new_cap];
        let mut new_vals = vec![0u32; new_cap];

        for (&k, &v) in self.keys.iter().zip(self.vals.iter()) {
            if k == Self::EMPTY_SLOT_KEY {
                continue;
            }
            let mut slot = (k.wrapping_mul(GOLDEN_RATIO_32) >> new_shift) as usize;
            while new_keys[slot] != Self::EMPTY_SLOT_KEY {
                slot = (slot + 1) & new_mask;
            }
            new_keys[slot] = k;
            new_vals[slot] = v;
        }

        self.keys = new_keys;
        self.vals = new_vals;
        self.mask = new_mask;
        self.shift = new_shift;
    }

    #[inline]
    fn increment_visible_color(&mut self, key: u32, delta: u32) {
        debug_assert!(key != Self::EMPTY_SLOT_KEY);
        if (self.len + 1) * 2 > self.keys.len() {
            self.grow();
        }
        let mut slot = self.hash_slot(key);
        loop {
            let k = self.keys[slot];
            if k == key {
                self.vals[slot] = self.vals[slot].saturating_add(delta);
                return;
            }
            if k == Self::EMPTY_SLOT_KEY {
                self.keys[slot] = key;
                self.vals[slot] = delta;
                self.len += 1;
                return;
            }
            slot = (slot + 1) & self.mask;
        }
    }

    fn iter_counts(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.keys
            .iter()
            .copied()
            .zip(self.vals.iter().copied())
            .filter(|&(k, _)| k != Self::EMPTY_SLOT_KEY)
    }

    #[inline]
    fn assign_palette_index(&mut self, key: u32, palette_index: u8) {
        debug_assert!(key != Self::EMPTY_SLOT_KEY);
        let mut slot = self.hash_slot(key);
        loop {
            let k = self.keys[slot];
            if k == key {
                self.vals[slot] = palette_index as u32;
                return;
            }
            debug_assert!(k != Self::EMPTY_SLOT_KEY, "key must exist in RgbaColorMap");
            slot = (slot + 1) & self.mask;
        }
    }

    fn into_sorted_palette_lut(mut self, palette: &mut Vec<[u8; 4]>) -> RgbaPaletteLut {
        let mut keys = Vec::with_capacity(self.len);
        for &k in &self.keys {
            if k != Self::EMPTY_SLOT_KEY {
                keys.push(k);
            }
        }
        keys.sort_unstable();
        for key in keys {
            let idx = palette.len() as u8;
            palette.push(key.to_be_bytes());
            self.assign_palette_index(key, idx);
        }
        RgbaPaletteLut(self)
    }

    fn into_mapped_palette_lut(mut self, mut map_key: impl FnMut(u32) -> u8) -> RgbaPaletteLut {
        for (&k, v) in self.keys.iter().zip(self.vals.iter_mut()) {
            if k != Self::EMPTY_SLOT_KEY {
                *v = map_key(k) as u32;
            }
        }
        RgbaPaletteLut(self)
    }

    #[inline]
    fn palette_index_of(&self, key: u32) -> u8 {
        debug_assert!(key != Self::EMPTY_SLOT_KEY);
        let mut slot = self.hash_slot(key);
        loop {
            let k = self.keys[slot];
            if k == key {
                return self.vals[slot] as u8;
            }
            if k == Self::EMPTY_SLOT_KEY {
                return 0;
            }
            slot = (slot + 1) & self.mask;
        }
    }

    #[inline]
    fn get_or_insert_palette_index(&mut self, key: u32, f: impl FnOnce() -> u8) -> u8 {
        debug_assert!(key != Self::EMPTY_SLOT_KEY);
        if (self.len + 1) * 2 > self.keys.len() {
            self.grow();
        }
        let mut slot = self.hash_slot(key);
        loop {
            let k = self.keys[slot];
            if k == key {
                return self.vals[slot] as u8;
            }
            if k == Self::EMPTY_SLOT_KEY {
                let v = f();
                self.keys[slot] = key;
                self.vals[slot] = v as u32;
                self.len += 1;
                return v;
            }
            slot = (slot + 1) & self.mask;
        }
    }
}

impl RgbaPaletteLut {
    fn with_capacity_hint(expected_unique: usize) -> Self {
        Self(RgbaColorMap::with_capacity_hint(expected_unique))
    }

    #[inline]
    fn palette_index_of(&self, key: u32) -> u8 {
        self.0.palette_index_of(key)
    }

    #[inline]
    fn get_or_insert_palette_index(&mut self, key: u32, f: impl FnOnce() -> u8) -> u8 {
        self.0.get_or_insert_palette_index(key, f)
    }
}

struct RgbWeightMap {
    keys: Vec<u32>,
    vals: Vec<u64>,
    len: usize,
    mask: usize,
    shift: u32,
}

impl RgbWeightMap {
    const EMPTY: u32 = u32::MAX;

    fn with_capacity_hint(expected_unique: usize) -> Self {
        let cap = (expected_unique.saturating_mul(2))
            .next_power_of_two()
            .clamp(32, 1 << 20);
        Self {
            keys: vec![Self::EMPTY; cap],
            vals: vec![0u64; cap],
            len: 0,
            mask: cap - 1,
            shift: 32 - cap.trailing_zeros(),
        }
    }

    #[cold]
    fn grow(&mut self) {
        let new_cap = (self.keys.len() * 2).max(32);
        let new_mask = new_cap - 1;
        let new_shift = 32 - new_cap.trailing_zeros();
        let mut new_keys = vec![Self::EMPTY; new_cap];
        let mut new_vals = vec![0u64; new_cap];

        for (&k, &v) in self.keys.iter().zip(self.vals.iter()) {
            if k == Self::EMPTY {
                continue;
            }
            let mut slot = (k.wrapping_mul(GOLDEN_RATIO_32) >> new_shift) as usize;
            while new_keys[slot] != Self::EMPTY {
                slot = (slot + 1) & new_mask;
            }
            new_keys[slot] = k;
            new_vals[slot] = v;
        }

        self.keys = new_keys;
        self.vals = new_vals;
        self.mask = new_mask;
        self.shift = new_shift;
    }

    #[inline]
    fn add_weight(&mut self, key: u32, weight: u64) {
        debug_assert!(key != Self::EMPTY);
        if (self.len + 1) * 2 > self.keys.len() {
            self.grow();
        }
        let mut slot = (key.wrapping_mul(GOLDEN_RATIO_32) >> self.shift) as usize;
        loop {
            let k = self.keys[slot];
            if k == key {
                self.vals[slot] = self.vals[slot].saturating_add(weight);
                return;
            }
            if k == Self::EMPTY {
                self.keys[slot] = key;
                self.vals[slot] = weight;
                self.len += 1;
                return;
            }
            slot = (slot + 1) & self.mask;
        }
    }

    #[inline]
    fn contains_key(&self, key: u32) -> bool {
        let mut slot = (key.wrapping_mul(GOLDEN_RATIO_32) >> self.shift) as usize;
        loop {
            let k = self.keys[slot];
            if k == key {
                return true;
            }
            if k == Self::EMPTY {
                return false;
            }
            slot = (slot + 1) & self.mask;
        }
    }
}

#[inline]
fn premul_channel(c: u8, a: u8) -> i16 {
    let prod = c as u32 * a as u32 + 128;
    ((prod + (prod >> 8)) >> 8) as i16
}

#[inline]
fn premul_rgba(px: [u8; 4]) -> [i16; 4] {
    let a = px[3];
    [
        premul_channel(px[0], a),
        premul_channel(px[1], a),
        premul_channel(px[2], a),
        a as i16,
    ]
}

#[inline]
fn premul_dist_sq(p: [i16; 4], q: [i16; 4]) -> u32 {
    let dr = (p[0] - q[0]) as i32;
    let dg = (p[1] - q[1]) as i32;
    let db = (p[2] - q[2]) as i32;
    let da = (p[3] - q[3]) as i32;
    (2 * (dr * dr + dg * dg + db * db) + 3 * da * da) as u32
}

#[inline]
fn rgb_distance_sq_u32(a: [u8; 3], b: [u8; 3]) -> u32 {
    let dr = a[0] as i32 - b[0] as i32;
    let dg = a[1] as i32 - b[1] as i32;
    let db = a[2] as i32 - b[2] as i32;
    (dr * dr + dg * dg + db * db) as u32
}

#[derive(Clone, Copy)]
struct PremulEntry {
    coords: [i16; 4],
    idx: u8,
}

#[derive(Clone, Copy)]
struct KdNode {
    min: [i16; 4],
    max: [i16; 4],
    entry_count: u16,
    right_child_or_start: u16,
}

impl KdNode {
    const INTERNAL_NODE_MARKER: u16 = 0;

    #[inline]
    fn leaf(min: [i16; 4], max: [i16; 4], start: usize, count: usize) -> Self {
        debug_assert!(count > 0 && count <= u16::MAX as usize);
        Self {
            min,
            max,
            entry_count: count as u16,
            right_child_or_start: start as u16,
        }
    }

    #[inline]
    fn internal(min: [i16; 4], max: [i16; 4], right_child: u16) -> Self {
        Self {
            min,
            max,
            entry_count: Self::INTERNAL_NODE_MARKER,
            right_child_or_start: right_child,
        }
    }

    #[inline]
    fn set_right_child(&mut self, right_child: u16) {
        debug_assert!(!self.is_leaf());
        self.right_child_or_start = right_child;
    }

    #[inline]
    fn is_leaf(&self) -> bool {
        self.entry_count != Self::INTERNAL_NODE_MARKER
    }

    #[inline]
    fn palette_range(&self) -> std::ops::Range<usize> {
        debug_assert!(self.is_leaf());
        let start = self.right_child_or_start as usize;
        start..start + self.entry_count as usize
    }

    #[inline]
    fn left_child_index(node_index: u16) -> u16 {
        node_index + 1
    }

    #[inline]
    fn right_child_index(&self) -> u16 {
        debug_assert!(!self.is_leaf());
        self.right_child_or_start
    }
}

const KD_LEAF_MAX: usize = 8;
const KD_LINEAR_THRESHOLD: usize = 16;

#[inline]
fn box_dist_sq(q: [i16; 4], min: [i16; 4], max: [i16; 4]) -> u32 {
    let dr = (min[0] - q[0]).max(0).max(q[0] - max[0]) as i32;
    let dg = (min[1] - q[1]).max(0).max(q[1] - max[1]) as i32;
    let db = (min[2] - q[2]).max(0).max(q[2] - max[2]) as i32;
    let da = (min[3] - q[3]).max(0).max(q[3] - max[3]) as i32;
    (2 * (dr * dr + dg * dg + db * db) + 3 * da * da) as u32
}

struct PaletteMatcher {
    entries: Vec<PremulEntry>,
    coords_by_idx: Vec<[i16; 4]>,
    nodes: Vec<KdNode>,
    use_tree: bool,
}

impl PaletteMatcher {
    fn new(palette: &[[u8; 4]]) -> Self {
        let mut entries: Vec<PremulEntry> = palette
            .iter()
            .enumerate()
            .map(|(i, &c)| PremulEntry {
                coords: premul_rgba(c),
                idx: i as u8,
            })
            .collect();
        let coords_by_idx: Vec<[i16; 4]> = entries.iter().map(|e| e.coords).collect();

        if entries.len() <= KD_LINEAR_THRESHOLD {
            return Self {
                entries,
                coords_by_idx,
                nodes: Vec::new(),
                use_tree: false,
            };
        }

        let mut nodes = Vec::with_capacity(entries.len() / 2 + 8);
        let len = entries.len();
        Self::build_node(&mut entries, &mut nodes, 0, len);
        Self {
            entries,
            coords_by_idx,
            nodes,
            use_tree: true,
        }
    }

    fn build_node(
        entries: &mut [PremulEntry],
        nodes: &mut Vec<KdNode>,
        start: usize,
        end: usize,
    ) -> u16 {
        let node_idx = nodes.len() as u16;
        let count = end - start;

        let (mut min_v, mut max_v) = ([255i16; 4], [0i16; 4]);
        for e in &entries[start..end] {
            for ch in 0..4 {
                if e.coords[ch] < min_v[ch] {
                    min_v[ch] = e.coords[ch];
                }
                if e.coords[ch] > max_v[ch] {
                    max_v[ch] = e.coords[ch];
                }
            }
        }

        if count <= KD_LEAF_MAX {
            nodes.push(KdNode::leaf(min_v, max_v, start, count));
            return node_idx;
        }

        let ranges = [
            (max_v[0] - min_v[0]) as i32 * 2,
            (max_v[1] - min_v[1]) as i32 * 2,
            (max_v[2] - min_v[2]) as i32 * 2,
            (max_v[3] - min_v[3]) as i32 * 3,
        ];
        let mut best_axis = 0usize;
        let mut best_range = ranges[0];
        for ch in 1..4 {
            if ranges[ch] >= best_range {
                best_range = ranges[ch];
                best_axis = ch;
            }
        }

        if best_range == 0 {
            let min_pos = entries[start..end]
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.idx)
                .map(|(offset, _)| start + offset)
                .unwrap();
            entries.swap(start, min_pos);
            nodes.push(KdNode::leaf(min_v, max_v, start, 1));
            return node_idx;
        }

        entries[start..end].sort_unstable_by_key(|e| (e.coords[best_axis], e.idx));
        let mid = start + count / 2;

        nodes.push(KdNode::internal(min_v, max_v, 0));
        let _left_idx = Self::build_node(entries, nodes, start, mid);
        debug_assert_eq!(_left_idx, KdNode::left_child_index(node_idx));
        let right_idx = Self::build_node(entries, nodes, mid, end);
        nodes[node_idx as usize].set_right_child(right_idx);
        node_idx
    }

    #[inline]
    fn nearest(&self, px: [u8; 4]) -> u8 {
        self.nearest_with_hint(px, 0)
    }

    #[inline]
    fn nearest_with_hint(&self, px: [u8; 4], hint: u8) -> u8 {
        if px[3] == 0 || self.entries.is_empty() {
            return 0;
        }
        let q = premul_rgba(px);
        if !self.use_tree {
            return self.nearest_linear(q);
        }
        self.nearest_kdtree(q, hint)
    }

    #[inline]
    fn nearest_linear(&self, q: [i16; 4]) -> u8 {
        let mut best_idx = 0u8;
        let mut best_dist = u32::MAX;
        for e in &self.entries {
            let d = premul_dist_sq(q, e.coords);
            if d < best_dist {
                best_dist = d;
                best_idx = e.idx;
                if d == 0 {
                    break;
                }
            }
        }
        best_idx
    }

    #[inline]
    fn nearest_kdtree(&self, q: [i16; 4], hint: u8) -> u8 {
        let h_idx = if (hint as usize) < self.coords_by_idx.len() {
            hint
        } else {
            0
        };
        let mut best_idx = h_idx;
        let mut best_dist = premul_dist_sq(q, self.coords_by_idx[h_idx as usize]);

        let mut stack = [(0u16, 0u32); 32];
        let mut sp = 1usize;
        stack[0] = (0, 0);

        while sp > 0 {
            sp -= 1;
            let (mut node_idx, min_dist) = stack[sp];
            if min_dist > best_dist {
                continue;
            }

            loop {
                let node = self.nodes[node_idx as usize];
                if node.is_leaf() {
                    for e in &self.entries[node.palette_range()] {
                        let d = premul_dist_sq(q, e.coords);
                        if d < best_dist || (d == best_dist && e.idx < best_idx) {
                            best_dist = d;
                            best_idx = e.idx;
                        }
                    }
                    break;
                }

                let left = KdNode::left_child_index(node_idx);
                let right = node.right_child_index();
                let nl = &self.nodes[left as usize];
                let nr = &self.nodes[right as usize];
                let dl = box_dist_sq(q, nl.min, nl.max);
                let dr = box_dist_sq(q, nr.min, nr.max);

                let (near, d_near, far, d_far) = if dl <= dr {
                    (left, dl, right, dr)
                } else {
                    (right, dr, left, dl)
                };

                if d_near > best_dist {
                    break;
                }
                if d_far <= best_dist {
                    stack[sp] = (far, d_far);
                    sp += 1;
                }
                node_idx = near;
            }
        }

        best_idx
    }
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

#[derive(Clone, Copy, Eq, PartialEq)]
struct CutBox {
    score: u64,
    id: u32,
    start: usize,
    end: usize,
    total_w: u64,
    axis: u8,
}

impl Ord for CutBox {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl PartialOrd for CutBox {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn make_rgba_box(items: &[WeightedRgba], start: usize, end: usize, id: u32) -> (CutBox, bool) {
    let slice = &items[start..end];
    let (mut min_r, mut max_r) = (255u8, 0u8);
    let (mut min_g, mut max_g) = (255u8, 0u8);
    let (mut min_b, mut max_b) = (255u8, 0u8);
    let (mut min_a, mut max_a) = (255u8, 0u8);
    let mut total_w = 0u64;

    for c in slice {
        if c.r < min_r {
            min_r = c.r;
        }
        if c.r > max_r {
            max_r = c.r;
        }
        if c.g < min_g {
            min_g = c.g;
        }
        if c.g > max_g {
            max_g = c.g;
        }
        if c.b < min_b {
            min_b = c.b;
        }
        if c.b > max_b {
            max_b = c.b;
        }
        if c.a < min_a {
            min_a = c.a;
        }
        if c.a > max_a {
            max_a = c.a;
        }
        total_w = total_w.saturating_add(c.weight);
    }

    let ranges = [
        (max_r - min_r) as u64,
        (max_g - min_g) as u64,
        (max_b - min_b) as u64,
        ((max_a - min_a) as u64 * 3) / 2,
    ];
    let mut axis = 0u8;
    let mut max_range = ranges[0];
    for ch in 1..4 {
        if ranges[ch] >= max_range {
            max_range = ranges[ch];
            axis = ch as u8;
        }
    }

    let splittable = slice.len() > 1 && max_range > 0;
    let score = max_range.saturating_mul(total_w.max(1));
    (
        CutBox {
            score,
            id,
            start,
            end,
            total_w,
            axis,
        },
        splittable,
    )
}

#[inline]
fn rgba_channel(c: WeightedRgba, axis: u8) -> usize {
    match axis {
        0 => c.r as usize,
        1 => c.g as usize,
        2 => c.b as usize,
        _ => c.a as usize,
    }
}

fn counting_sort_rgba(slice: &mut [WeightedRgba], axis: u8, scratch: &mut [WeightedRgba]) {
    let mut counts = [0usize; 256];
    for &c in slice.iter() {
        counts[rgba_channel(c, axis)] += 1;
    }
    let mut offsets = [0usize; 256];
    let mut sum = 0usize;
    for i in 0..256 {
        offsets[i] = sum;
        sum += counts[i];
    }
    for &c in slice.iter() {
        let ch = rgba_channel(c, axis);
        let dst = offsets[ch];
        offsets[ch] = dst + 1;
        scratch[dst] = c;
    }
    slice.copy_from_slice(&scratch[..slice.len()]);
}

fn median_cut_rgba(mut items: Vec<WeightedRgba>, target: usize) -> Vec<[u8; 4]> {
    if items.is_empty() || target == 0 {
        return Vec::new();
    }
    if items.len() <= target {
        return items.into_iter().map(|c| [c.r, c.g, c.b, c.a]).collect();
    }

    let mut heap: BinaryHeap<CutBox> = BinaryHeap::with_capacity(target);
    let mut done: Vec<(usize, usize)> = Vec::with_capacity(target);
    let mut next_id = 0u32;

    let (root, splittable) = make_rgba_box(&items, 0, items.len(), next_id);
    next_id += 1;
    if splittable {
        heap.push(root);
    } else {
        done.push((root.start, root.end));
    }

    let mut scratch = vec![
        WeightedRgba {
            r: 0,
            g: 0,
            b: 0,
            a: 0,
            weight: 0,
        };
        items.len()
    ];

    while heap.len() + done.len() < target {
        let Some(bx) = heap.pop() else {
            break;
        };

        let slice = &mut items[bx.start..bx.end];
        counting_sort_rgba(slice, bx.axis, &mut scratch);

        let half = bx.total_w / 2;
        let mut acc = 0u64;
        let mut mid = 1usize;
        for (i, c) in slice.iter().enumerate() {
            acc += c.weight;
            if acc >= half && i > 0 {
                mid = i;
                break;
            }
        }
        let split_pos = bx.start + mid.min(slice.len() - 1);

        let (left, left_split) = make_rgba_box(&items, bx.start, split_pos, next_id);
        next_id += 1;
        if left_split {
            heap.push(left);
        } else {
            done.push((left.start, left.end));
        }

        let (right, right_split) = make_rgba_box(&items, split_pos, bx.end, next_id);
        next_id += 1;
        if right_split {
            heap.push(right);
        } else {
            done.push((right.start, right.end));
        }
    }

    for bx in heap.into_vec() {
        done.push((bx.start, bx.end));
    }

    let mut centroids: Vec<[u8; 4]> = done
        .into_iter()
        .filter(|&(s, e)| s < e)
        .map(|(s, e)| {
            let (mut sr, mut sg, mut sb, mut sa, mut sw, mut swa) =
                (0u128, 0u128, 0u128, 0u128, 0u128, 0u128);
            for c in &items[s..e] {
                let w = c.weight as u128;
                let wa = w * (c.a as u128).max(1);
                sr += c.r as u128 * wa;
                sg += c.g as u128 * wa;
                sb += c.b as u128 * wa;
                sa += c.a as u128 * w;
                swa += wa;
                sw += w;
            }
            let r = if swa > 0 {
                ((sr + swa / 2) / swa).min(255) as u8
            } else {
                0
            };
            let g = if swa > 0 {
                ((sg + swa / 2) / swa).min(255) as u8
            } else {
                0
            };
            let b = if swa > 0 {
                ((sb + swa / 2) / swa).min(255) as u8
            } else {
                0
            };
            let a = if sw > 0 {
                ((sa + sw / 2) / sw).clamp(1, 255) as u8
            } else {
                255
            };
            [r, g, b, a]
        })
        .collect();

    centroids.sort_unstable();
    centroids.dedup();
    centroids
}

#[inline]
fn make_rgb_box(items: &[WeightedRgb], start: usize, end: usize, id: u32) -> (CutBox, bool) {
    let slice = &items[start..end];
    let (mut min_r, mut max_r) = (255u8, 0u8);
    let (mut min_g, mut max_g) = (255u8, 0u8);
    let (mut min_b, mut max_b) = (255u8, 0u8);
    let mut total_w = 0u64;

    for c in slice {
        if c.r < min_r {
            min_r = c.r;
        }
        if c.r > max_r {
            max_r = c.r;
        }
        if c.g < min_g {
            min_g = c.g;
        }
        if c.g > max_g {
            max_g = c.g;
        }
        if c.b < min_b {
            min_b = c.b;
        }
        if c.b > max_b {
            max_b = c.b;
        }
        total_w = total_w.saturating_add(c.weight);
    }

    let ranges = [
        (max_r - min_r) as u64,
        (max_g - min_g) as u64,
        (max_b - min_b) as u64,
    ];
    let mut axis = 0u8;
    let mut max_range = ranges[0];
    for ch in 1..3 {
        if ranges[ch] >= max_range {
            max_range = ranges[ch];
            axis = ch as u8;
        }
    }

    let splittable = slice.len() > 1 && max_range > 0;
    let score = max_range.saturating_mul(total_w.max(1));
    (
        CutBox {
            score,
            id,
            start,
            end,
            total_w,
            axis,
        },
        splittable,
    )
}

#[inline]
fn rgb_channel(c: WeightedRgb, axis: u8) -> usize {
    match axis {
        0 => c.r as usize,
        1 => c.g as usize,
        _ => c.b as usize,
    }
}

fn counting_sort_rgb(slice: &mut [WeightedRgb], axis: u8, scratch: &mut [WeightedRgb]) {
    let mut counts = [0usize; 256];
    for &c in slice.iter() {
        counts[rgb_channel(c, axis)] += 1;
    }
    let mut offsets = [0usize; 256];
    let mut sum = 0usize;
    for i in 0..256 {
        offsets[i] = sum;
        sum += counts[i];
    }
    for &c in slice.iter() {
        let ch = rgb_channel(c, axis);
        let dst = offsets[ch];
        offsets[ch] = dst + 1;
        scratch[dst] = c;
    }
    slice.copy_from_slice(&scratch[..slice.len()]);
}

fn median_cut_rgb(mut items: Vec<WeightedRgb>, target: usize) -> Vec<[u8; 3]> {
    if items.is_empty() || target == 0 {
        return Vec::new();
    }
    if items.len() <= target {
        return items.into_iter().map(|c| [c.r, c.g, c.b]).collect();
    }

    let mut heap: BinaryHeap<CutBox> = BinaryHeap::with_capacity(target);
    let mut done: Vec<(usize, usize)> = Vec::with_capacity(target);
    let mut next_id = 0u32;

    let (root, splittable) = make_rgb_box(&items, 0, items.len(), next_id);
    next_id += 1;
    if splittable {
        heap.push(root);
    } else {
        done.push((root.start, root.end));
    }

    let mut scratch = vec![
        WeightedRgb {
            r: 0,
            g: 0,
            b: 0,
            weight: 0,
        };
        items.len()
    ];

    while heap.len() + done.len() < target {
        let Some(bx) = heap.pop() else {
            break;
        };

        let slice = &mut items[bx.start..bx.end];
        counting_sort_rgb(slice, bx.axis, &mut scratch);

        let half = bx.total_w / 2;
        let mut acc = 0u64;
        let mut mid = 1usize;
        for (i, c) in slice.iter().enumerate() {
            acc += c.weight;
            if acc >= half && i > 0 {
                mid = i;
                break;
            }
        }
        let split_pos = bx.start + mid.min(slice.len() - 1);

        let (left, left_split) = make_rgb_box(&items, bx.start, split_pos, next_id);
        next_id += 1;
        if left_split {
            heap.push(left);
        } else {
            done.push((left.start, left.end));
        }

        let (right, right_split) = make_rgb_box(&items, split_pos, bx.end, next_id);
        next_id += 1;
        if right_split {
            heap.push(right);
        } else {
            done.push((right.start, right.end));
        }
    }

    for bx in heap.into_vec() {
        done.push((bx.start, bx.end));
    }

    let mut centroids: Vec<[u8; 3]> = done
        .into_iter()
        .filter(|&(s, e)| s < e)
        .map(|(s, e)| {
            let (mut sr, mut sg, mut sb, mut sw) = (0u128, 0u128, 0u128, 0u128);
            for c in &items[s..e] {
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

    if pixel_count == 0 {
        return QuantizedImage {
            indices: Vec::new(),
            palette: vec![[0, 0, 0, 0]],
        };
    }

    let mut hist = RgbaColorMap::with_capacity_hint(pixel_count.min(4096));
    let mut last_key = RgbaColorMap::EMPTY_SLOT_KEY;
    let mut last_run = 0u32;

    for chunk in rgba.chunks_exact(4).take(pixel_count) {
        if chunk[3] == 0 {
            continue;
        }
        let key = RgbaColorMap::pack_visible_key([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if key == last_key {
            last_run += 1;
        } else {
            if last_run > 0 {
                hist.increment_visible_color(last_key, last_run);
            }
            last_key = key;
            last_run = 1;
        }
    }
    if last_run > 0 {
        hist.increment_visible_color(last_key, last_run);
    }

    let mut palette = Vec::with_capacity(max_colors.min(hist.len() + 1));
    palette.push([0, 0, 0, 0]);

    if hist.is_empty() {
        return QuantizedImage {
            indices: vec![0u8; pixel_count],
            palette,
        };
    }

    if hist.len() <= max_visible {
        let lut = hist.into_sorted_palette_lut(&mut palette);
        let indices = map_rgba_with_lookup_table(rgba, pixel_count, &lut);
        return QuantizedImage { indices, palette };
    }

    let mut items = Vec::with_capacity(hist.len());
    for (k, w) in hist.iter_counts() {
        let [r, g, b, a] = k.to_be_bytes();
        items.push(WeightedRgba {
            r,
            g,
            b,
            a,
            weight: w as u64,
        });
    }
    let visible_colors = median_cut_rgba(items, max_visible);
    palette.extend_from_slice(&visible_colors);

    let indices = match dither {
        DitherMode::None => {
            let matcher = PaletteMatcher::new(&palette);
            if hist.len().saturating_mul(3) <= pixel_count {
                let mut hint = 0u8;
                let lut = hist.into_mapped_palette_lut(|key| {
                    hint = matcher.nearest_with_hint(key.to_be_bytes(), hint);
                    hint
                });
                map_rgba_with_lookup_table(rgba, pixel_count, &lut)
            } else {
                drop(hist);
                map_rgba_direct_cached(rgba, pixel_count, &matcher)
            }
        }
        DitherMode::FloydSteinberg => {
            drop(hist);
            map_rgba_floyd_steinberg(rgba, w, h, &palette)
        }
    };

    QuantizedImage { indices, palette }
}

fn map_rgba_direct_cached(rgba: &[u8], pixel_count: usize, matcher: &PaletteMatcher) -> Vec<u8> {
    let mut indices = vec![0u8; pixel_count];
    let mut dm_cache = vec![(RgbaColorMap::EMPTY_SLOT_KEY, 0u8); 16384];
    let mut last_key = RgbaColorMap::EMPTY_SLOT_KEY;
    let mut last_idx = 0u8;

    for (dst, chunk) in indices
        .iter_mut()
        .zip(rgba.chunks_exact(4).take(pixel_count))
    {
        if chunk[3] == 0 {
            *dst = 0;
            continue;
        }
        let px = [chunk[0], chunk[1], chunk[2], chunk[3]];
        let key = RgbaColorMap::pack_visible_key(px);
        if key == last_key {
            *dst = last_idx;
            continue;
        }
        let slot = (key.wrapping_mul(GOLDEN_RATIO_32) >> 18) as usize;
        let entry = dm_cache[slot];
        let idx = if entry.0 == key {
            entry.1
        } else {
            let found = matcher.nearest_with_hint(px, last_idx);
            dm_cache[slot] = (key, found);
            found
        };
        last_key = key;
        last_idx = idx;
        *dst = idx;
    }

    indices
}

fn map_rgba_with_lookup_table(rgba: &[u8], pixel_count: usize, lut: &RgbaPaletteLut) -> Vec<u8> {
    let mut indices = vec![0u8; pixel_count];
    let mut last_key = RgbaColorMap::EMPTY_SLOT_KEY;
    let mut last_idx = 0u8;

    for (dst, chunk) in indices
        .iter_mut()
        .zip(rgba.chunks_exact(4).take(pixel_count))
    {
        if chunk[3] == 0 {
            *dst = 0;
            continue;
        }
        let key = RgbaColorMap::pack_visible_key([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if key == last_key {
            *dst = last_idx;
        } else {
            let idx = lut.palette_index_of(key);
            last_key = key;
            last_idx = idx;
            *dst = idx;
        }
    }

    indices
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
    if pixel_count == 0 {
        return Vec::new();
    }

    match dither {
        DitherMode::None => {
            let matcher = PaletteMatcher::new(palette);
            let mut indices = vec![0u8; pixel_count];

            if palette.len() <= 4 {
                let mut last_key = RgbaColorMap::EMPTY_SLOT_KEY;
                let mut last_idx = 0u8;
                for (dst, chunk) in indices
                    .iter_mut()
                    .zip(rgba.chunks_exact(4).take(pixel_count))
                {
                    if chunk[3] == 0 {
                        *dst = 0;
                        continue;
                    }
                    let px = [chunk[0], chunk[1], chunk[2], chunk[3]];
                    let key = RgbaColorMap::pack_visible_key(px);
                    if key == last_key {
                        *dst = last_idx;
                    } else {
                        let idx = matcher.nearest(px);
                        last_key = key;
                        last_idx = idx;
                        *dst = idx;
                    }
                }
            } else {
                let mut cache = RgbaPaletteLut::with_capacity_hint(pixel_count.min(2048));
                let mut last_key = RgbaColorMap::EMPTY_SLOT_KEY;
                let mut last_idx = 0u8;
                for (dst, chunk) in indices
                    .iter_mut()
                    .zip(rgba.chunks_exact(4).take(pixel_count))
                {
                    if chunk[3] == 0 {
                        *dst = 0;
                        continue;
                    }
                    let px = [chunk[0], chunk[1], chunk[2], chunk[3]];
                    let key = RgbaColorMap::pack_visible_key(px);
                    if key == last_key {
                        *dst = last_idx;
                    } else {
                        let idx = cache.get_or_insert_palette_index(key, || {
                            matcher.nearest_with_hint(px, last_idx)
                        });
                        last_key = key;
                        last_idx = idx;
                        *dst = idx;
                    }
                }
            }
            indices
        }
        DitherMode::FloydSteinberg => map_rgba_floyd_steinberg(rgba, width, height, palette),
    }
}

fn map_rgba_floyd_steinberg(
    rgba: &[u8],
    width: usize,
    height: usize,
    palette: &[[u8; 4]],
) -> Vec<u8> {
    const MAX_FIXED: i32 = 255 * 16;

    let pixel_count = width * height;
    let mut indices = vec![0u8; pixel_count];
    if width == 0 || height == 0 || palette.is_empty() {
        return indices;
    }

    let matcher = PaletteMatcher::new(palette);

    let mut dm_cache = vec![(RgbaColorMap::EMPTY_SLOT_KEY, 0u8); 16384];
    let mut last_idx = 0u8;

    let mut cur_row: Vec<[i32; 4]> = vec![[0; 4]; width];
    let mut next_row: Vec<[i32; 4]> = vec![[0; 4]; width];

    for x in 0..width {
        let off = x * 4;
        cur_row[x] = [
            (rgba[off] as i32) << 4,
            (rgba[off + 1] as i32) << 4,
            (rgba[off + 2] as i32) << 4,
            (rgba[off + 3] as i32) << 4,
        ];
    }

    for y in 0..height {
        let row_base = y * width;
        let has_next = y + 1 < height;
        if has_next {
            let next_base = (y + 1) * width;
            for x in 0..width {
                let off = (next_base + x) * 4;
                next_row[x] = [
                    (rgba[off] as i32) << 4,
                    (rgba[off + 1] as i32) << 4,
                    (rgba[off + 2] as i32) << 4,
                    (rgba[off + 3] as i32) << 4,
                ];
            }
        }

        let next_row_off = (y + 1) * width * 4;

        for x in 0..width {
            let i = row_base + x;
            if rgba[i * 4 + 3] == 0 {
                indices[i] = 0;
                continue;
            }

            let c = cur_row[x];
            let px = [
                ((c[0] + 8) >> 4).clamp(0, 255) as u8,
                ((c[1] + 8) >> 4).clamp(0, 255) as u8,
                ((c[2] + 8) >> 4).clamp(0, 255) as u8,
                ((c[3] + 8) >> 4).clamp(0, 255) as u8,
            ];

            let idx = if px[3] == 0 {
                0u8
            } else {
                let key = RgbaColorMap::pack_visible_key(px);
                let slot = (key.wrapping_mul(GOLDEN_RATIO_32) >> 18) as usize;
                let entry = dm_cache[slot];
                if entry.0 == key {
                    last_idx = entry.1;
                    entry.1
                } else {
                    let found = matcher.nearest_with_hint(px, last_idx);
                    dm_cache[slot] = (key, found);
                    last_idx = found;
                    found
                }
            };

            indices[i] = idx;
            let chosen = palette[idx as usize];
            let er = c[0] - ((chosen[0] as i32) << 4);
            let eg = c[1] - ((chosen[1] as i32) << 4);
            let eb = c[2] - ((chosen[2] as i32) << 4);
            let ea = c[3] - ((chosen[3] as i32) << 4);

            if (er | eg | eb | ea) == 0 {
                continue;
            }

            if x + 1 < width && rgba[(i + 1) * 4 + 3] != 0 {
                let n = &mut cur_row[x + 1];
                n[0] = (n[0] + ((er * 7) >> 4)).clamp(0, MAX_FIXED);
                n[1] = (n[1] + ((eg * 7) >> 4)).clamp(0, MAX_FIXED);
                n[2] = (n[2] + ((eb * 7) >> 4)).clamp(0, MAX_FIXED);
                n[3] = (n[3] + ((ea * 7) >> 4)).clamp(0, MAX_FIXED);
            }

            if has_next {
                if x > 0 && rgba[next_row_off + (x - 1) * 4 + 3] != 0 {
                    let n = &mut next_row[x - 1];
                    n[0] = (n[0] + ((er * 3) >> 4)).clamp(0, MAX_FIXED);
                    n[1] = (n[1] + ((eg * 3) >> 4)).clamp(0, MAX_FIXED);
                    n[2] = (n[2] + ((eb * 3) >> 4)).clamp(0, MAX_FIXED);
                    n[3] = (n[3] + ((ea * 3) >> 4)).clamp(0, MAX_FIXED);
                }
                if rgba[next_row_off + x * 4 + 3] != 0 {
                    let n = &mut next_row[x];
                    n[0] = (n[0] + ((er * 5) >> 4)).clamp(0, MAX_FIXED);
                    n[1] = (n[1] + ((eg * 5) >> 4)).clamp(0, MAX_FIXED);
                    n[2] = (n[2] + ((eb * 5) >> 4)).clamp(0, MAX_FIXED);
                    n[3] = (n[3] + ((ea * 5) >> 4)).clamp(0, MAX_FIXED);
                }
                if x + 1 < width && rgba[next_row_off + (x + 1) * 4 + 3] != 0 {
                    let n = &mut next_row[x + 1];
                    n[0] = (n[0] + (er >> 4)).clamp(0, MAX_FIXED);
                    n[1] = (n[1] + (eg >> 4)).clamp(0, MAX_FIXED);
                    n[2] = (n[2] + (eb >> 4)).clamp(0, MAX_FIXED);
                    n[3] = (n[3] + (ea >> 4)).clamp(0, MAX_FIXED);
                }
            }
        }

        std::mem::swap(&mut cur_row, &mut next_row);
    }

    indices
}

/// Derive an optimal 16-entry RGB global `.idx` palette across all cues in a VobSub/MKS track.
/// Slot `0` is kept `[0, 0, 0]` (black, used for transparent background); slots `1..16` capture
/// up to 15 dominant visible RGB colors (or all unique visible colors if `<= 15`).
pub fn build_global_vobsub_palette(cues: &[EncodeCue]) -> [[u8; 3]; 16] {
    build_global_vobsub_palette_iter(cues.iter())
}

pub(crate) fn build_global_vobsub_palette_iter<'a>(
    cues: impl Iterator<Item = &'a EncodeCue>,
) -> [[u8; 3]; 16] {
    let mut hist = RgbWeightMap::with_capacity_hint(1024);

    for cue in cues {
        for region in &cue.regions {
            match &region.pixels {
                PixelBuffer::Rgba(rgba) => {
                    let mut last_key = RgbWeightMap::EMPTY;
                    let mut last_w = 0u64;
                    for px in rgba.chunks_exact(4) {
                        let a = px[3];
                        if a == 0 {
                            continue;
                        }
                        let key = (px[0] as u32) | ((px[1] as u32) << 8) | ((px[2] as u32) << 16);
                        if key == last_key {
                            last_w += a as u64;
                        } else {
                            if last_w > 0 {
                                hist.add_weight(last_key, last_w);
                            }
                            last_key = key;
                            last_w = a as u64;
                        }
                    }
                    if last_w > 0 {
                        hist.add_weight(last_key, last_w);
                    }
                }
                PixelBuffer::Indexed { indices, palette } => {
                    let mut counts = [0u64; 256];
                    for &idx in indices {
                        counts[idx as usize] += 1;
                    }
                    for (idx, &cnt) in counts.iter().enumerate() {
                        if cnt == 0 {
                            continue;
                        }
                        if let Some(&[r, g, b, a]) = palette.get(idx) {
                            if a != 0 {
                                let key = (r as u32) | ((g as u32) << 8) | ((b as u32) << 16);
                                hist.add_weight(key, cnt.saturating_mul(a as u64));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut out = [[0u8; 3]; 16];
    if hist.len == 0 {
        out[1] = [255, 255, 255];
        out[2] = [128, 128, 128];
        out[3] = [64, 64, 64];
        return out;
    }

    let has_black = hist.contains_key(0);
    let target = if has_black { 16 } else { 15 };
    let mut items = Vec::with_capacity(hist.len);
    for (&k, &w) in hist.keys.iter().zip(hist.vals.iter()) {
        if k != RgbWeightMap::EMPTY {
            items.push(WeightedRgb {
                r: (k & 0xFF) as u8,
                g: ((k >> 8) & 0xFF) as u8,
                b: ((k >> 16) & 0xFF) as u8,
                weight: w,
            });
        }
    }
    let colors = median_cut_rgb(items, target);

    if has_black {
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
    let mut best_dist = u32::MAX;
    for (i, &cand) in global_palette.iter().enumerate() {
        let d = rgb_distance_sq_u32(rgb, cand);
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

struct RgbToGlobalCache<'a> {
    global_palette: &'a [[u8; 3]; 16],
    table: [(u32, u8); 256],
    last_key: u32,
    last_gi: u8,
}

impl<'a> RgbToGlobalCache<'a> {
    #[inline]
    fn new(global_palette: &'a [[u8; 3]; 16]) -> Self {
        Self {
            global_palette,
            table: [(u32::MAX, 0); 256],
            last_key: u32::MAX,
            last_gi: 0,
        }
    }

    #[inline]
    fn lookup(&mut self, r: u8, g: u8, b: u8) -> u8 {
        let key = (r as u32) | ((g as u32) << 8) | ((b as u32) << 16);
        if key == self.last_key {
            return self.last_gi;
        }
        let slot = (key.wrapping_mul(GOLDEN_RATIO_32) >> 24) as usize;
        let entry = self.table[slot];
        if entry.0 == key {
            self.last_key = key;
            self.last_gi = entry.1;
            return entry.1;
        }
        let gi = nearest_global_rgb([r, g, b], self.global_palette);
        self.table[slot] = (key, gi);
        self.last_key = key;
        self.last_gi = gi;
        gi
    }
}

#[inline]
fn alpha_to_4bit(a: u8) -> u8 {
    ((a as u16 * 15 + 127) / 255).min(15) as u8
}

#[inline]
fn build_vobsub_pal4(
    global_palette: &[[u8; 3]; 16],
    colors: [u8; 4],
    alphas: [u8; 4],
) -> [[u8; 4]; 4] {
    let mut p = [[0u8; 4]; 4];
    for i in 0..4 {
        let rgb = global_palette[colors[i] as usize];
        p[i] = [rgb[0], rgb[1], rgb[2], alphas[i] * 17];
    }
    p
}

fn solve_3_visible_from_hist(
    hist: &[u64; 256],
    global_palette: &[[u8; 3]; 16],
) -> ([(u8, u8); 4], usize) {
    let mut pairs: Vec<((u8, u8), u64)> = Vec::new();
    for (bin, &w) in hist.iter().enumerate() {
        if w > 0 {
            let gi = (bin >> 4) as u8;
            let a4 = (bin & 0x0F) as u8;
            pairs.push(((gi, a4), w));
        }
    }

    let distinct_pairs = pairs.len();
    let mut color_indices = [0u8; 4];
    let mut alpha_values = [0u8; 4];

    if distinct_pairs == 0 {
        return ([(0, 0); 4], 0);
    }

    if distinct_pairs <= 3 {
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (slot, ((gi, a4), _)) in pairs.into_iter().enumerate() {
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

    let mut items: Vec<WeightedRgba> = pairs
        .iter()
        .map(|&((gi, a4), w)| {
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

    if chosen.len() < 3 {
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (pair, _) in pairs {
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

fn hist_error_for_pal4(
    hist: &[u64; 256],
    pal4: &[[u8; 4]; 4],
    global_palette: &[[u8; 3]; 16],
) -> u128 {
    let p_premul = [
        premul_rgba(pal4[0]),
        premul_rgba(pal4[1]),
        premul_rgba(pal4[2]),
        premul_rgba(pal4[3]),
    ];
    let mut err = 0u128;
    for (bin, &w) in hist.iter().enumerate() {
        if w == 0 {
            continue;
        }
        let rgb = global_palette[bin >> 4];
        let a = ((bin & 0x0F) as u8) * 17;
        let q = premul_rgba([rgb[0], rgb[1], rgb[2], a]);
        let mut best = premul_dist_sq(q, p_premul[0]);
        for &cand in &p_premul[1..] {
            let d = premul_dist_sq(q, cand);
            if d < best {
                best = d;
            }
        }
        err += (best as u128) * (w as u128);
    }
    err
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
    let mut rgb_cache = RgbToGlobalCache::new(global_palette);

    if !allow_chg_colcon || h < 2 {
        let mut total_hist = [0u64; 256];
        for px in rgba.chunks_exact(4).take(w * h) {
            let a = px[3];
            if a == 0 {
                continue;
            }
            let a4 = alpha_to_4bit(a);
            if a4 == 0 {
                continue;
            }
            let gi = rgb_cache.lookup(px[0], px[1], px[2]);
            total_hist[((gi << 4) | a4) as usize] += 1;
        }
        let (base_entries, _) = solve_3_visible_from_hist(&total_hist, global_palette);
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
        let pal4 = build_vobsub_pal4(global_palette, base_colors, base_alphas);
        let indices = map_rgba_to_palette(rgba, w, h, &pal4, dither);
        return VobSubQuantizedCue {
            indices,
            color_indices: base_colors,
            alpha_values: base_alphas,
            colcon_bands: Vec::new(),
        };
    }

    let mut row_hists: Vec<[u32; 256]> = vec![[0u32; 256]; h];
    let mut row_has_ink = vec![false; h];
    let mut total_hist = [0u64; 256];

    for y in 0..h {
        let row_rgba = &rgba[y * w * 4..(y + 1) * w * 4];
        let rh = &mut row_hists[y];
        let mut any_ink = false;
        for px in row_rgba.chunks_exact(4) {
            let a = px[3];
            if a == 0 {
                continue;
            }
            let a4 = alpha_to_4bit(a);
            if a4 == 0 {
                continue;
            }
            let gi = rgb_cache.lookup(px[0], px[1], px[2]);
            rh[((gi << 4) | a4) as usize] += 1;
            any_ink = true;
        }
        if any_ink {
            row_has_ink[y] = true;
            for b in 0..256 {
                total_hist[b] += rh[b] as u64;
            }
        }
    }

    let (base_entries, distinct_pairs) = solve_3_visible_from_hist(&total_hist, global_palette);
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

    if distinct_pairs <= 3 {
        let pal4 = build_vobsub_pal4(global_palette, base_colors, base_alphas);
        let indices = map_rgba_to_palette(rgba, w, h, &pal4, dither);
        return VobSubQuantizedCue {
            indices,
            color_indices: base_colors,
            alpha_values: base_alphas,
            colcon_bands: Vec::new(),
        };
    }

    let mut row_palettes: Vec<([u8; 4], [u8; 4])> = vec![([0u8; 4], [0u8; 4]); h];
    let mut tmp_hist = [0u64; 256];
    for y in 0..h {
        if !row_has_ink[y] {
            continue;
        }
        let rh = &row_hists[y];
        for b in 0..256 {
            tmp_hist[b] = rh[b] as u64;
        }
        let (entries, _) = solve_3_visible_from_hist(&tmp_hist, global_palette);
        row_palettes[y] = (
            [entries[0].0, entries[1].0, entries[2].0, entries[3].0],
            [entries[0].1, entries[1].1, entries[2].1, entries[3].1],
        );
    }

    struct RawBand {
        start_row: usize,
        end_row: usize,
        colors: [u8; 4],
        alphas: [u8; 4],
        hist: [u64; 256],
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

        let mut band_hist = [0u64; 256];
        let mut band_distinct = 0usize;
        for b in 0..256 {
            let c = row_hists[y][b] as u64;
            if c > 0 {
                band_hist[b] = c;
                band_distinct += 1;
            }
        }

        while end + 1 < h {
            if !row_has_ink[end + 1] {
                break;
            }
            let next_rh = &row_hists[end + 1];
            let mut merged_distinct = band_distinct;
            for b in 0..256 {
                if next_rh[b] > 0 && band_hist[b] == 0 {
                    merged_distinct += 1;
                }
            }
            let same_as_cur = row_palettes[end + 1] == (cur_colors, cur_alphas);
            if merged_distinct <= 3 || same_as_cur {
                end += 1;
                for b in 0..256 {
                    band_hist[b] += next_rh[b] as u64;
                }
                band_distinct = merged_distinct;
                let (merged_entries, _) = solve_3_visible_from_hist(&band_hist, global_palette);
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
            hist: band_hist,
        });
        y = end + 1;
    }

    let differs = bands
        .iter()
        .any(|b| b.colors != base_colors || b.alphas != base_alphas);
    if !differs || bands.len() <= 1 || bands.len() > 16 {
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
                &total_hist,
                &mut rgb_cache,
            ) {
                return hsplit;
            }
        }
        let pal4 = build_vobsub_pal4(global_palette, base_colors, base_alphas);
        let indices = map_rgba_to_palette(rgba, w, h, &pal4, dither);
        return VobSubQuantizedCue {
            indices,
            color_indices: base_colors,
            alpha_values: base_alphas,
            colcon_bands: Vec::new(),
        };
    }

    let base_pal4 = build_vobsub_pal4(global_palette, base_colors, base_alphas);
    let base_err = hist_error_for_pal4(&total_hist, &base_pal4, global_palette);

    let mut band_err = 0u128;
    let mut colcon_bands = Vec::new();
    for b in &bands {
        let pal4 = build_vobsub_pal4(global_palette, b.colors, b.alphas);
        band_err += hist_error_for_pal4(&b.hist, &pal4, global_palette);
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

    if colcon_bands.is_empty() || band_err >= base_err {
        let indices = map_rgba_to_palette(rgba, w, h, &base_pal4, dither);
        return VobSubQuantizedCue {
            indices,
            color_indices: base_colors,
            alpha_values: base_alphas,
            colcon_bands: Vec::new(),
        };
    }

    let mut band_indices = vec![0u8; w * h];
    for b in &bands {
        let pal4 = build_vobsub_pal4(global_palette, b.colors, b.alphas);
        let band_h = b.end_row - b.start_row + 1;
        let band_rgba = &rgba[b.start_row * w * 4..(b.end_row + 1) * w * 4];
        let mapped = map_rgba_to_palette(band_rgba, w, band_h, &pal4, dither);
        band_indices[b.start_row * w..(b.end_row + 1) * w].copy_from_slice(&mapped);
    }

    VobSubQuantizedCue {
        indices: band_indices,
        color_indices: base_colors,
        alpha_values: base_alphas,
        colcon_bands,
    }
}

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
    total_hist: &[u64; 256],
    rgb_cache: &mut RgbToGlobalCache<'_>,
) -> Option<VobSubQuantizedCue> {
    let mid = w / 2;
    let mut left_hist = [0u64; 256];
    let mut right_hist = [0u64; 256];

    for row in start_row..=end_row {
        let row_off = row * w * 4;
        for px in rgba[row_off..row_off + mid * 4].chunks_exact(4) {
            let a = px[3];
            if a == 0 {
                continue;
            }
            let a4 = alpha_to_4bit(a);
            if a4 == 0 {
                continue;
            }
            let gi = rgb_cache.lookup(px[0], px[1], px[2]);
            left_hist[((gi << 4) | a4) as usize] += 1;
        }
        for px in rgba[row_off + mid * 4..row_off + w * 4].chunks_exact(4) {
            let a = px[3];
            if a == 0 {
                continue;
            }
            let a4 = alpha_to_4bit(a);
            if a4 == 0 {
                continue;
            }
            let gi = rgb_cache.lookup(px[0], px[1], px[2]);
            right_hist[((gi << 4) | a4) as usize] += 1;
        }
    }

    let (le, lc) = solve_3_visible_from_hist(&left_hist, global_palette);
    let (re, rc) = solve_3_visible_from_hist(&right_hist, global_palette);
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

    let base_pal = build_vobsub_pal4(global_palette, base_colors, base_alphas);
    let l_pal = build_vobsub_pal4(global_palette, l_colors, l_alphas);
    let r_pal = build_vobsub_pal4(global_palette, r_colors, r_alphas);

    let base_err = hist_error_for_pal4(total_hist, &base_pal, global_palette);
    let split_err = hist_error_for_pal4(&left_hist, &l_pal, global_palette)
        + hist_error_for_pal4(&right_hist, &r_pal, global_palette);

    if split_err >= base_err {
        return None;
    }

    let mut split_indices = vec![0u8; w * h];

    match dither {
        DitherMode::None => {
            let l_matcher = PaletteMatcher::new(&l_pal);
            let r_matcher = PaletteMatcher::new(&r_pal);
            for row in start_row..=end_row {
                let mut last_key = RgbaColorMap::EMPTY_SLOT_KEY;
                let mut last_idx = 0u8;
                let row_dst = &mut split_indices[row * w..(row + 1) * w];
                let row_src = &rgba[row * w * 4..(row + 1) * w * 4];

                for (dst, px) in row_dst[..mid]
                    .iter_mut()
                    .zip(row_src[..mid * 4].chunks_exact(4))
                {
                    if px[3] == 0 {
                        *dst = 0;
                        continue;
                    }
                    let rgba_px = [px[0], px[1], px[2], px[3]];
                    let key = RgbaColorMap::pack_visible_key(rgba_px);
                    if key == last_key {
                        *dst = last_idx;
                    } else {
                        let idx = l_matcher.nearest(rgba_px);
                        last_key = key;
                        last_idx = idx;
                        *dst = idx;
                    }
                }
                last_key = RgbaColorMap::EMPTY_SLOT_KEY;
                for (dst, px) in row_dst[mid..]
                    .iter_mut()
                    .zip(row_src[mid * 4..].chunks_exact(4))
                {
                    if px[3] == 0 {
                        *dst = 0;
                        continue;
                    }
                    let rgba_px = [px[0], px[1], px[2], px[3]];
                    let key = RgbaColorMap::pack_visible_key(rgba_px);
                    if key == last_key {
                        *dst = last_idx;
                    } else {
                        let idx = r_matcher.nearest(rgba_px);
                        last_key = key;
                        last_idx = idx;
                        *dst = idx;
                    }
                }
            }
        }
        DitherMode::FloydSteinberg => {
            let band_h = end_row - start_row + 1;
            let right_w = w - mid;
            let mut left_rgba = Vec::with_capacity(mid * band_h * 4);
            let mut right_rgba = Vec::with_capacity(right_w * band_h * 4);
            for row in start_row..=end_row {
                let row_src = &rgba[row * w * 4..(row + 1) * w * 4];
                left_rgba.extend_from_slice(&row_src[..mid * 4]);
                right_rgba.extend_from_slice(&row_src[mid * 4..]);
            }
            let left_idx = map_rgba_floyd_steinberg(&left_rgba, mid, band_h, &l_pal);
            let right_idx = map_rgba_floyd_steinberg(&right_rgba, right_w, band_h, &r_pal);
            for (rel_row, row) in (start_row..=end_row).enumerate() {
                let row_dst = &mut split_indices[row * w..(row + 1) * w];
                row_dst[..mid].copy_from_slice(&left_idx[rel_row * mid..(rel_row + 1) * mid]);
                row_dst[mid..]
                    .copy_from_slice(&right_idx[rel_row * right_w..(rel_row + 1) * right_w]);
            }
        }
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
        let rgba = vec![0, 0, 0, 0, 255, 0, 0, 255, 0, 255, 0, 128, 255, 0, 0, 255];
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
        let mut rgba = Vec::new();
        let top_colors = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 0, 0, 255],
        ];
        let bot_colors = [
            [255, 255, 0, 255],
            [0, 255, 255, 255],
            [255, 0, 255, 255],
            [255, 255, 0, 255],
        ];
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
        let cue = EncodeCue::new(
            1000,
            3000,
            vec![EncodeRegion::from_rgba(0, 0, 4, 4, rgba.clone())],
        );
        let global = build_global_vobsub_palette(&[cue]);
        let q = quantize_vobsub_cue(&rgba, 4, 4, &global, DitherMode::None, true);
        assert!(
            !q.colcon_bands.is_empty(),
            "expected CHG_COLCON bands for 6-color vertical cue"
        );
    }

    #[test]
    fn kdtree_matcher_matches_exact_linear_scan() {
        let mut palette = vec![[0, 0, 0, 0]];
        for i in 1..=254u32 {
            let r = ((i * 73) & 0xFF) as u8;
            let g = ((i * 151) & 0xFF) as u8;
            let b = ((i * 211) & 0xFF) as u8;
            let a = (((i * 37) % 255) + 1) as u8;
            palette.push([r, g, b, a]);
        }
        let matcher = PaletteMatcher::new(&palette);
        assert!(matcher.use_tree);

        for t in 0..10_000u32 {
            let px = if t < palette.len() as u32 {
                palette[t as usize]
            } else {
                [
                    ((t * 17 + 3) & 0xFF) as u8,
                    ((t * 31 + 11) & 0xFF) as u8,
                    ((t * 61 + 29) & 0xFF) as u8,
                    ((t * 13) & 0xFF) as u8,
                ]
            };
            let got = matcher.nearest(px);
            let expected = if px[3] == 0 {
                0
            } else {
                let q = premul_rgba(px);
                let mut best_idx = 0u8;
                let mut best_dist = u32::MAX;
                for (i, &c) in palette.iter().enumerate() {
                    let d = premul_dist_sq(q, premul_rgba(c));
                    if d < best_dist {
                        best_dist = d;
                        best_idx = i as u8;
                    }
                }
                best_idx
            };
            assert_eq!(got, expected, "KD-tree mismatch for px={px:?}");
        }
    }

    #[test]
    fn quantize_rgba_is_deterministic_across_runs() {
        let mut rgba = Vec::with_capacity(64 * 32 * 4);
        for y in 0..32u8 {
            for x in 0..64u8 {
                let a = if !(4..60).contains(&x) {
                    0
                } else {
                    32 + ((x + y * 3) % 224)
                };
                rgba.extend_from_slice(&[x * 4, y * 8, (x ^ y) * 3, a]);
            }
        }
        let a_none = quantize_rgba(&rgba, 64, 32, 64, DitherMode::None);
        let b_none = quantize_rgba(&rgba, 64, 32, 64, DitherMode::None);
        assert_eq!(a_none, b_none);

        let a_fs = quantize_rgba(&rgba, 64, 32, 64, DitherMode::FloydSteinberg);
        let b_fs = quantize_rgba(&rgba, 64, 32, 64, DitherMode::FloydSteinberg);
        assert_eq!(a_fs, b_fs);
        for y in 0..32usize {
            for x in 0..4usize {
                assert_eq!(a_fs.indices[y * 64 + x], 0);
                assert_eq!(a_fs.indices[y * 64 + 60 + x], 0);
            }
        }
    }

    #[test]
    fn vobsub_colcon_incremental_row_histogram_vertical_horizontal_and_plain() {
        let (w, h) = (24u16, 16u16);
        let top = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let bot = [[255, 255, 0, 255], [0, 255, 255, 255], [255, 0, 255, 255]];
        let mut v_rgba = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h as usize {
            let pal = if y < 8 { &top } else { &bot };
            for x in 0..w as usize {
                let off = (y * w as usize + x) * 4;
                v_rgba[off..off + 4].copy_from_slice(&pal[(x / 8) % 3]);
            }
        }
        let v_cue = EncodeCue::new(
            1000,
            3000,
            vec![EncodeRegion::from_rgba(0, 0, w, h, v_rgba.clone())],
        );
        let v_global = build_global_vobsub_palette(&[v_cue]);
        let v1 = quantize_vobsub_cue(&v_rgba, w, h, &v_global, DitherMode::None, true);
        let v2 = quantize_vobsub_cue(&v_rgba, w, h, &v_global, DitherMode::None, true);
        assert_eq!(
            v1, v2,
            "CHG_COLCON vertical quantization must be deterministic"
        );
        assert!(!v1.colcon_bands.is_empty());
        let v_off = quantize_vobsub_cue(&v_rgba, w, h, &v_global, DitherMode::None, false);
        assert!(v_off.colcon_bands.is_empty());

        let mut h_rgba = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let c = if x < (w as usize) / 2 {
                    top[(x / 4) % 3]
                } else {
                    bot[((x - (w as usize) / 2) / 4) % 3]
                };
                let off = (y * w as usize + x) * 4;
                h_rgba[off..off + 4].copy_from_slice(&c);
            }
        }
        let h_cue = EncodeCue::new(
            1000,
            3000,
            vec![EncodeRegion::from_rgba(0, 0, w, h, h_rgba.clone())],
        );
        let h_global = build_global_vobsub_palette(&[h_cue]);
        let h1 = quantize_vobsub_cue(&h_rgba, w, h, &h_global, DitherMode::None, true);
        let h2 = quantize_vobsub_cue(&h_rgba, w, h, &h_global, DitherMode::None, true);
        assert_eq!(h1, h2, "CHG_COLCON horizontal split must be deterministic");
        assert_eq!(h1.colcon_bands.len(), 1);
        assert_eq!(h1.colcon_bands[0].segments.len(), 2);

        let mut p_rgba = vec![0u8; w as usize * h as usize * 4];
        for y in 2..14usize {
            for x in 2..22usize {
                let is_border = y == 2 || y == 13 || x == 2 || x == 21;
                let off = (y * w as usize + x) * 4;
                p_rgba[off..off + 4].copy_from_slice(if is_border {
                    &[0, 0, 0, 255]
                } else {
                    &[255, 255, 255, 255]
                });
            }
        }
        let p_cue = EncodeCue::new(
            1000,
            3000,
            vec![EncodeRegion::from_rgba(0, 0, w, h, p_rgba.clone())],
        );
        let p_global = build_global_vobsub_palette(&[p_cue]);
        let p_res = quantize_vobsub_cue(&p_rgba, w, h, &p_global, DitherMode::None, true);
        assert!(p_res.colcon_bands.is_empty());
    }

    #[test]
    fn map_rgba_to_palette_handles_degenerate_256_entry_palettes() {
        let rgba = [
            200u8, 100, 50, 255, 0, 0, 0, 0, 10, 20, 30, 128, 255, 255, 255, 255,
        ];

        let all_zero = [[0u8, 0, 0, 0]; 256];
        let all_same = [[120u8, 180, 240, 255]; 256];

        for pal in [&all_zero[..], &all_same[..]] {
            for mode in [DitherMode::None, DitherMode::FloydSteinberg] {
                let out = map_rgba_to_palette(&rgba, 2, 2, pal, mode);
                assert_eq!(out, vec![0, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn horizontal_colcon_split_honors_floyd_steinberg_dither() {
        let (w, h) = (32u16, 12u16);
        let global: [[u8; 3]; 16] = [
            [0, 0, 0],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [255, 255, 0],
            [0, 255, 255],
            [255, 0, 255],
            [255, 255, 255],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
            [0, 0, 0],
        ];
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for _y in 0..h as usize {
            for x in 0..w as usize {
                let px = match x {
                    0..=3 => [255, 0, 0, 255],
                    4..=7 => [140, 115, 0, 255],
                    8..=11 => [0, 255, 0, 255],
                    12..=15 => [0, 0, 255, 255],
                    16..=19 => [255, 255, 0, 255],
                    20..=23 => [140, 255, 115, 255],
                    24..=27 => [0, 255, 255, 255],
                    _ => [255, 0, 255, 255],
                };
                rgba.extend_from_slice(&px);
            }
        }

        let none = quantize_vobsub_cue(&rgba, w, h, &global, DitherMode::None, true);
        let fs = quantize_vobsub_cue(&rgba, w, h, &global, DitherMode::FloydSteinberg, true);

        assert_eq!(none.colcon_bands.len(), 1);
        assert_eq!(none.colcon_bands[0].segments.len(), 2);
        assert_eq!(fs.colcon_bands, none.colcon_bands);
        assert_ne!(
            fs.indices, none.indices,
            "Floyd-Steinberg dithering must affect horizontal CHG_COLCON split output"
        );
    }
}
