//! PGS file parser and subtitle data management.

use memchr::memchr;
use std::collections::HashMap;

use super::{
    AssembledObject, DisplaySet, DisplaySetParseAttempt, MAX_PGS_BITMAP_PIXELS,
    ObjectDefinitionSegment, PaletteDefinitionSegment, WindowDefinition,
    apply_palette_cropped_rgba_bytes, apply_palette_rgba_bytes, decode_rle_cropped_to_rgba,
    decode_rle_to_indexed, scan_rle_opaque_bounds,
};
use crate::utils::{
    binary_search_timestamp, palette_alpha_nonzero_table, scan_indexed_opaque_bounds,
};

const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;
const MAX_FRAME_COMPOSITIONS: usize = 256;
/// Byte budget for decoded indexed bitmaps retained across renders.
const MAX_INDEXED_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum ODS fragments accepted for one object.
const MAX_OBJECT_FRAGMENTS: usize = 4096;

/// PGS subtitle parser and renderer.
pub struct PgsParser {
    /// All parsed display sets
    display_sets: Vec<DisplaySet>,
    /// Timestamps in milliseconds for quick lookup
    timestamps_ms: Vec<u32>,
    /// Cache for decoded indexed pixels (before palette application)
    indexed_cache: HashMap<(u16, u8), DecodedBitmap>,
    /// Total bytes held by `indexed_cache`
    indexed_cache_bytes: usize,
    /// Last rendered boundary index (for cache invalidation)
    last_boundary_index: Option<usize>,
    /// Incrementally maintained rendering context for the active epoch.
    cached_context: Option<RenderContext>,
    /// Highest display-set index applied to the cached context.
    cached_context_index: Option<usize>,
    /// Last non-fatal render issue for diagnostics.
    last_render_issue: Option<String>,
    pending: Vec<u8>,
}

/// Cached decoded bitmap (indexed pixels, before palette)
struct DecodedBitmap {
    pub indexed: Vec<u8>,
    pub width: u16,
    pub height: u16,
}

impl PgsParser {
    /// Create a new PGS parser.
    pub fn new() -> Self {
        Self {
            display_sets: Vec::new(),
            timestamps_ms: Vec::new(),
            indexed_cache: HashMap::new(),
            indexed_cache_bytes: 0,
            last_boundary_index: None,
            cached_context: None,
            cached_context_index: None,
            last_render_issue: None,
            pending: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.display_sets.clear();
        self.timestamps_ms.clear();
        self.clear_indexed_cache();
        self.last_boundary_index = None;
        self.cached_context = None;
        self.cached_context_index = None;
        self.last_render_issue = None;
        self.pending.clear();
    }

    /// Parse a PGS file from binary data.
    /// Returns the number of display sets parsed.
    pub fn parse(&mut self, data: &[u8]) -> usize {
        self.reset();

        let len = data.len();

        // Pre-allocate based on typical PGS file structure
        // Roughly 1 display set per 2-5KB, use conservative estimate
        let estimated_count = (len / 3000).max(16);
        self.display_sets.reserve(estimated_count);
        self.timestamps_ms.reserve(estimated_count);

        let mut offset = 0;

        while offset < len {
            if let Some((display_set, consumed)) = DisplaySet::parse(&data[offset..], true) {
                self.timestamps_ms.push(display_set.pts_ms());
                self.display_sets.push(display_set);
                offset += consumed;
            } else {
                // Try to recover by scanning for next magic number using SIMD-accelerated search
                // "PG" (0x50 0x47)
                offset += 1;
                if let Some(pos) = memchr(0x50, &data[offset..]) {
                    let candidate = offset + pos;
                    if candidate + 1 < len && data[candidate + 1] == 0x47 {
                        offset = candidate;
                    } else {
                        // Found 0x50 but not followed by 0x47, continue searching
                        offset = candidate + 1;
                    }
                } else {
                    // No more 0x50 bytes found, done
                    break;
                }
            }
        }

        self.display_sets.len()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> usize {
        if chunk.is_empty() && self.pending.is_empty() {
            return 0;
        }

        if chunk.len() > MAX_PENDING_BYTES.saturating_sub(self.pending.len()) {
            self.pending.clear();
            self.last_render_issue = Some("PENDING_LIMIT_EXCEEDED".to_string());
            return 0;
        }
        self.pending.extend_from_slice(chunk);

        let before = self.display_sets.len();
        let mut offset = 0usize;
        let len = self.pending.len();

        while offset < len {
            match DisplaySet::try_parse(&self.pending[offset..], true) {
                DisplaySetParseAttempt::Complete(display_set, consumed) => {
                    self.timestamps_ms.push(display_set.pts_ms());
                    self.display_sets.push(display_set);
                    offset += consumed;
                }
                DisplaySetParseAttempt::Incomplete => {
                    break;
                }
                DisplaySetParseAttempt::Invalid => {
                    offset += 1;
                    if let Some(pos) = memchr(0x50, &self.pending[offset..]) {
                        let candidate = offset + pos;
                        if candidate + 1 < len && self.pending[candidate + 1] == 0x47 {
                            offset = candidate;
                        } else {
                            offset = candidate + 1;
                        }
                    } else {
                        offset = len;
                        break;
                    }
                }
            }
        }

        if offset > 0 {
            self.pending.drain(..offset);
        }

        self.display_sets.len() - before
    }

    pub fn finish_feed(&mut self) -> usize {
        self.pending.clear();
        self.display_sets.len()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Get the number of display sets.
    pub fn count(&self) -> usize {
        self.display_sets.len()
    }

    /// Get the presentation width for this subtitle track.
    pub fn screen_width(&self) -> u16 {
        self.display_sets
            .iter()
            .find_map(|ds| ds.composition.as_ref().map(|composition| composition.width))
            .unwrap_or(0)
    }

    /// Get the presentation height for this subtitle track.
    pub fn screen_height(&self) -> u16 {
        self.display_sets
            .iter()
            .find_map(|ds| {
                ds.composition
                    .as_ref()
                    .map(|composition| composition.height)
            })
            .unwrap_or(0)
    }

    /// Get all timestamps in milliseconds.
    pub fn get_timestamps(&self) -> Vec<f64> {
        self.get_timestamps_from(0)
    }

    /// Get timestamps in milliseconds starting at cue `start`.
    pub fn get_timestamps_from(&self, start: usize) -> Vec<f64> {
        self.timestamps_ms
            .get(start..)
            .unwrap_or_default()
            .iter()
            .map(|&ts| ts as f64)
            .collect()
    }

    /// Find the display set index for a given timestamp in milliseconds.
    pub fn find_index_at_timestamp(&self, time_ms: f64) -> i32 {
        if self.timestamps_ms.is_empty() {
            return -1;
        }

        let time_ms_u32 = time_ms as u32;
        let index = binary_search_timestamp(&self.timestamps_ms, time_ms_u32);
        let start_time = self.timestamps_ms[index];

        if time_ms_u32 < start_time {
            return -1;
        }

        index as i32
    }

    /// Get the cue start time in milliseconds.
    pub fn get_cue_start_time(&self, index: usize) -> f64 {
        self.timestamps_ms
            .get(index)
            .copied()
            .map_or(-1.0, |ts| ts as f64)
    }

    /// Get the cue end time in milliseconds.
    pub fn get_cue_end_time(&self, index: usize) -> f64 {
        let Some(&start_time) = self.timestamps_ms.get(index) else {
            return -1.0;
        };

        let end_time = self
            .timestamps_ms
            .get(index + 1)
            .copied()
            .unwrap_or_else(|| start_time.saturating_add(5000));

        end_time as f64
    }

    /// Get the number of composition objects in a cue.
    pub fn get_cue_composition_count(&self, index: usize) -> u32 {
        self.display_sets
            .get(index)
            .and_then(|ds| ds.composition.as_ref())
            .map_or(0, |composition| {
                composition.composition_objects.len() as u32
            })
    }

    /// Get the cue palette ID.
    pub fn get_cue_palette_id(&self, index: usize) -> i32 {
        self.display_sets
            .get(index)
            .and_then(|ds| ds.composition.as_ref())
            .map_or(-1, |composition| composition.palette_id as i32)
    }

    /// Get the cue composition state.
    pub fn get_cue_composition_state(&self, index: usize) -> i32 {
        self.display_sets
            .get(index)
            .and_then(|ds| ds.composition.as_ref())
            .map_or(-1, |composition| composition.composition_state as i32)
    }

    /// Render subtitle at the given index and return RGBA data.
    /// Returns null if index is invalid or no subtitle data.
    pub fn render_at_index(&mut self, index: usize) -> Option<SubtitleFrame> {
        self.last_render_issue = None;

        if index >= self.display_sets.len() {
            self.last_render_issue = Some("INDEX_OUT_OF_RANGE".to_string());
            return None;
        }

        // Find boundary (epoch start or acquisition point) for context building
        let boundary_index = self.find_boundary_index(index);
        self.ensure_context_for_index(boundary_index, index);

        // Get current display set
        let ds = &self.display_sets[index];
        let Some(composition) = ds.composition.as_ref() else {
            self.last_render_issue = Some("MISSING_COMPOSITION".to_string());
            return None;
        };

        // Empty composition_objects means clear the screen
        if composition.composition_objects.is_empty() {
            self.last_render_issue = Some("EMPTY_CUE".to_string());
            return None;
        }

        let width = composition.width;
        let height = composition.height;

        let Some(context) = self.cached_context.as_ref() else {
            self.last_render_issue = Some("RENDER_CONTEXT_UNAVAILABLE".to_string());
            return None;
        };

        // Find the palette to use
        let Some(palette) = context.palettes.get(&composition.palette_id) else {
            self.last_render_issue = Some("MISSING_PALETTE".to_string());
            return None;
        };

        // Render all composition objects
        let mut compositions = Vec::new();
        let mut total_pixels = 0usize;

        for comp_obj in &composition.composition_objects {
            if compositions.len() >= MAX_FRAME_COMPOSITIONS {
                self.last_render_issue = Some("FRAME_COMPOSITION_LIMIT_EXCEEDED".to_string());
                break;
            }
            // Get assembled object
            let obj = match context.objects.get(&comp_obj.object_id) {
                Some(obj) => obj,
                None => continue,
            };

            // Window lookup is optional - don't fail if not found
            let _window = context.windows.get(&comp_obj.window_id);

            let pixel_count = match Self::bitmap_pixel_count(obj.width, obj.height) {
                Some(pixel_count) => pixel_count,
                None => continue,
            };
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_PGS_BITMAP_PIXELS => total,
                _ => {
                    self.last_render_issue = Some("FRAME_PIXEL_LIMIT_EXCEEDED".to_string());
                    break;
                }
            };

            // Decode or get cached indexed pixels
            let cache_key = (obj.id, obj.version);
            if !self.indexed_cache.contains_key(&cache_key) {
                let mut indexed = vec![0u8; pixel_count];
                decode_rle_to_indexed(&obj.data, &mut indexed);

                if self.indexed_cache_bytes + pixel_count > MAX_INDEXED_CACHE_BYTES {
                    self.indexed_cache.clear();
                    self.indexed_cache_bytes = 0;
                }
                self.indexed_cache_bytes += pixel_count;
                self.indexed_cache.insert(
                    cache_key,
                    DecodedBitmap {
                        indexed,
                        width: obj.width,
                        height: obj.height,
                    },
                );
            }
            let decoded = &self.indexed_cache[&cache_key];

            let rgba_len = match pixel_count.checked_mul(4) {
                Some(rgba_len) => rgba_len,
                None => continue,
            };

            let mut rgba = vec![0u8; rgba_len];
            apply_palette_rgba_bytes(&decoded.indexed, &palette.rgba, &mut rgba);

            compositions.push(SubtitleComposition {
                x: comp_obj.x,
                y: comp_obj.y,
                width: decoded.width,
                height: decoded.height,
                rgba,
            });
        }

        if compositions.is_empty() {
            self.last_render_issue = Some("EMPTY_RENDER".to_string());
        }

        Some(SubtitleFrame {
            width,
            height,
            compositions,
        })
    }

    /// Render subtitle at the given index with tight transparent-margin cropping
    /// directly from PGS RLE (or cached indexed planes).
    ///
    /// Allocates only the opaque bounding box per composition, respects PCS
    /// `CompositionObject` cropping (`crop_x/y/width/height`), and omits fully
    /// transparent compositions cleanly.
    pub fn render_cropped_at_index(&mut self, index: usize) -> Option<SubtitleFrame> {
        self.last_render_issue = None;

        if index >= self.display_sets.len() {
            self.last_render_issue = Some("INDEX_OUT_OF_RANGE".to_string());
            return None;
        }

        let boundary_index = self.find_boundary_index(index);
        self.ensure_context_for_index(boundary_index, index);

        let ds = &self.display_sets[index];
        let Some(composition) = ds.composition.as_ref() else {
            self.last_render_issue = Some("MISSING_COMPOSITION".to_string());
            return None;
        };

        if composition.composition_objects.is_empty() {
            self.last_render_issue = Some("EMPTY_CUE".to_string());
            return None;
        }

        let width = composition.width;
        let height = composition.height;

        let Some(context) = self.cached_context.as_ref() else {
            self.last_render_issue = Some("RENDER_CONTEXT_UNAVAILABLE".to_string());
            return None;
        };

        let Some(palette) = context.palettes.get(&composition.palette_id) else {
            self.last_render_issue = Some("MISSING_PALETTE".to_string());
            return None;
        };

        let opaque_table = palette_alpha_nonzero_table(&palette.rgba);
        let any_opaque = opaque_table.iter().any(|&v| v);

        let mut compositions = Vec::new();
        let mut total_pixels = 0usize;
        let mut had_valid_object = false;

        for comp_obj in &composition.composition_objects {
            if compositions.len() >= MAX_FRAME_COMPOSITIONS {
                self.last_render_issue = Some("FRAME_COMPOSITION_LIMIT_EXCEEDED".to_string());
                break;
            }
            let Some(obj) = context.objects.get(&comp_obj.object_id) else {
                continue;
            };
            let _window = context.windows.get(&comp_obj.window_id);

            let Some(pixel_count) = Self::bitmap_pixel_count(obj.width, obj.height) else {
                continue;
            };
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_PGS_BITMAP_PIXELS => total,
                _ => {
                    self.last_render_issue = Some("FRAME_PIXEL_LIMIT_EXCEEDED".to_string());
                    break;
                }
            };
            had_valid_object = true;

            if !any_opaque {
                continue;
            }

            let clip = if comp_obj.has_cropping() {
                Some((
                    comp_obj.crop_x,
                    comp_obj.crop_y,
                    comp_obj.crop_width,
                    comp_obj.crop_height,
                ))
            } else {
                None
            };
            let src_origin_x = if comp_obj.has_cropping() {
                comp_obj.crop_x
            } else {
                0
            };
            let src_origin_y = if comp_obj.has_cropping() {
                comp_obj.crop_y
            } else {
                0
            };

            let cache_key = (obj.id, obj.version);
            let cropped = if let Some(decoded) = self.indexed_cache.get(&cache_key) {
                let clip_usize =
                    clip.map(|(x, y, w, h)| (x as usize, y as usize, w as usize, h as usize));
                scan_indexed_opaque_bounds(
                    &decoded.indexed,
                    decoded.width as usize,
                    decoded.height as usize,
                    clip_usize,
                    &opaque_table,
                )
                .map(|(cx, cy, cw, ch)| {
                    let rgba = apply_palette_cropped_rgba_bytes(
                        &decoded.indexed,
                        decoded.width as usize,
                        &palette.rgba,
                        cx as usize,
                        cy as usize,
                        cw as usize,
                        ch as usize,
                    );
                    (cx, cy, cw, ch, rgba)
                })
            } else {
                scan_rle_opaque_bounds(&obj.data, obj.width, obj.height, &opaque_table, clip).map(
                    |(cx, cy, cw, ch)| {
                        let rgba = decode_rle_cropped_to_rgba(
                            &obj.data,
                            obj.width,
                            obj.height,
                            &palette.rgba,
                            cx,
                            cy,
                            cw,
                            ch,
                        );
                        (cx, cy, cw, ch, rgba)
                    },
                )
            };

            if let Some((cx, cy, cw, ch, rgba)) = cropped {
                compositions.push(SubtitleComposition {
                    x: comp_obj.x.saturating_add(cx.saturating_sub(src_origin_x)),
                    y: comp_obj.y.saturating_add(cy.saturating_sub(src_origin_y)),
                    width: cw,
                    height: ch,
                    rgba,
                });
            }
        }

        if compositions.is_empty() && !had_valid_object && self.last_render_issue.is_none() {
            self.last_render_issue = Some("EMPTY_RENDER".to_string());
        }

        Some(SubtitleFrame {
            width,
            height,
            compositions,
        })
    }

    /// Get the last non-fatal render issue for diagnostics.
    pub fn last_render_issue(&self) -> String {
        self.last_render_issue.clone().unwrap_or_default()
    }

    /// Clear the internal cache.
    pub fn clear_cache(&mut self) {
        self.clear_indexed_cache();
        self.last_boundary_index = None;
        self.cached_context = None;
        self.cached_context_index = None;
        self.last_render_issue = None;
    }

    fn clear_indexed_cache(&mut self) {
        self.indexed_cache.clear();
        self.indexed_cache_bytes = 0;
    }

    fn ensure_context_for_index(&mut self, boundary_index: usize, target_index: usize) {
        let needs_rebuild = self.last_boundary_index != Some(boundary_index)
            || self.cached_context.is_none()
            || self
                .cached_context_index
                .is_none_or(|cached_index| target_index < cached_index);

        if needs_rebuild {
            self.clear_indexed_cache();
            self.last_boundary_index = Some(boundary_index);

            let mut context = RenderContext::new();
            self.apply_display_sets(&mut context, boundary_index, target_index);
            self.cached_context = Some(context);
            self.cached_context_index = Some(target_index);
            return;
        }

        let Some(cached_index) = self.cached_context_index else {
            return;
        };

        if cached_index >= target_index {
            return;
        }

        let mut context = self
            .cached_context
            .take()
            .unwrap_or_else(RenderContext::new);
        self.apply_display_sets(&mut context, cached_index + 1, target_index);
        self.cached_context = Some(context);
        self.cached_context_index = Some(target_index);
    }

    /// Find the boundary index (epoch start or acquisition point) before the given index.
    fn find_boundary_index(&self, index: usize) -> usize {
        for i in (0..=index).rev() {
            if let Some(comp) = &self.display_sets[i].composition
                && (comp.is_epoch_start() || comp.is_acquisition_point())
            {
                return i;
            }
        }
        0
    }

    fn apply_display_sets(
        &self,
        context: &mut RenderContext,
        start_index: usize,
        end_index: usize,
    ) {
        for i in start_index..=end_index {
            context.apply_display_set(&self.display_sets[i]);
        }
    }

    fn bitmap_pixel_count(width: u16, height: u16) -> Option<usize> {
        let width = width as usize;
        let height = height as usize;

        if width == 0 || height == 0 {
            return None;
        }

        let pixel_count = width.checked_mul(height)?;
        if pixel_count > MAX_PGS_BITMAP_PIXELS {
            return None;
        }

        Some(pixel_count)
    }
}

impl Default for PgsParser {
    fn default() -> Self {
        Self::new()
    }
}

/// Rendering context built from display sets.
struct RenderContext {
    /// Object parts by ID (before assembly)
    object_parts: HashMap<u16, PendingObject>,
    /// Assembled objects by ID
    objects: HashMap<u16, AssembledObject>,
    /// Palettes by ID
    palettes: HashMap<u8, PaletteDefinitionSegment>,
    /// Windows by ID
    windows: HashMap<u8, WindowDefinition>,
}

impl RenderContext {
    fn new() -> Self {
        Self {
            object_parts: HashMap::new(),
            objects: HashMap::new(),
            palettes: HashMap::new(),
            windows: HashMap::new(),
        }
    }

    fn apply_display_set(&mut self, ds: &DisplaySet) {
        let mut updated_object_ids = Vec::new();

        for obj in &ds.objects {
            if obj.is_first_in_sequence() {
                self.object_parts.insert(obj.id, PendingObject::new(obj));
            } else if let Some(pending) = self.object_parts.get_mut(&obj.id) {
                if !pending.push(obj) {
                    self.object_parts.remove(&obj.id);
                }
            } else {
                continue;
            }
            if !updated_object_ids.contains(&obj.id) {
                updated_object_ids.push(obj.id);
            }
        }

        // Assemble only once the declared payload has fully arrived, so a long run
        // of continuation fragments costs linear rather than quadratic work.
        for object_id in updated_object_ids {
            let assembled = self
                .object_parts
                .get(&object_id)
                .filter(|pending| pending.is_complete())
                .and_then(|pending| AssembledObject::from_segments(&pending.parts));
            match assembled {
                Some(assembled) => {
                    self.objects.insert(object_id, assembled);
                }
                None => {
                    self.objects.remove(&object_id);
                }
            }
        }

        for palette in &ds.palettes {
            self.palettes.insert(palette.id, palette.clone());
        }

        for wds in &ds.windows {
            for window in &wds.windows {
                self.windows.insert(window.id, *window);
            }
        }
    }
}

/// Object fragments received so far, with a running byte count.
struct PendingObject {
    parts: Vec<ObjectDefinitionSegment>,
    received: usize,
    payload_size: usize,
}

impl PendingObject {
    fn new(first: &ObjectDefinitionSegment) -> Self {
        Self {
            parts: vec![first.clone()],
            received: first.data.len(),
            // data_length includes the 4 width/height bytes already parsed
            payload_size: (first.data_length as usize).saturating_sub(4),
        }
    }

    /// Append a continuation fragment. Returns false once the object can no
    /// longer assemble (too many fragments or more data than declared).
    fn push(&mut self, fragment: &ObjectDefinitionSegment) -> bool {
        if self.parts.len() >= MAX_OBJECT_FRAGMENTS {
            return false;
        }
        self.received = self.received.saturating_add(fragment.data.len());
        if self.received > self.payload_size {
            return false;
        }
        self.parts.push(fragment.clone());
        true
    }

    fn is_complete(&self) -> bool {
        self.received == self.payload_size
    }
}

/// A single subtitle composition element.
#[derive(Clone)]
pub struct SubtitleComposition {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

impl SubtitleComposition {
    pub fn x(&self) -> u16 {
        self.x
    }
    pub fn y(&self) -> u16 {
        self.y
    }
    pub fn width(&self) -> u16 {
        self.width
    }
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Get RGBA pixel data.
    pub fn get_rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// A complete subtitle frame with all compositions.
pub struct SubtitleFrame {
    pub width: u16,
    pub height: u16,
    pub compositions: Vec<SubtitleComposition>,
}

impl SubtitleFrame {
    pub fn width(&self) -> u16 {
        self.width
    }
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Get the number of compositions.
    pub fn composition_count(&self) -> usize {
        self.compositions.len()
    }

    /// Get a composition by index.
    pub fn get_composition(&self, index: usize) -> Option<SubtitleComposition> {
        self.compositions.get(index).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pgs::{CompositionObject, PresentationCompositionSegment};

    #[test]
    fn find_index_at_timestamp_returns_none_before_first_pts() {
        let mut parser = PgsParser::new();
        parser.timestamps_ms = vec![1200, 2400, 3600];

        assert_eq!(parser.find_index_at_timestamp(0.0), -1);
        assert_eq!(parser.find_index_at_timestamp(1199.0), -1);
        assert_eq!(parser.find_index_at_timestamp(1200.0), 0);
        assert_eq!(parser.find_index_at_timestamp(2500.0), 1);
    }

    #[test]
    fn test_render_at_index_skips_oversized_objects() {
        let mut parser = PgsParser {
            display_sets: vec![DisplaySet {
                pts: 0,
                dts: 0,
                composition: Some(PresentationCompositionSegment {
                    width: 1920,
                    height: 1080,
                    frame_rate: 0,
                    composition_number: 0,
                    composition_state: 0,
                    palette_update_flag: 0,
                    palette_id: 0,
                    composition_objects: vec![CompositionObject {
                        object_id: 1,
                        window_id: 0,
                        cropped_flag: 0,
                        x: 0,
                        y: 0,
                        crop_x: 0,
                        crop_y: 0,
                        crop_width: 0,
                        crop_height: 0,
                    }],
                }),
                palettes: vec![PaletteDefinitionSegment {
                    id: 0,
                    version: 0,
                    rgba: vec![0u32; 256],
                }],
                objects: vec![ObjectDefinitionSegment {
                    id: 1,
                    version: 0,
                    sequence_flag: 0xC0,
                    data_length: 1,
                    width: 5000,
                    height: 5000,
                    data: vec![1],
                }],
                windows: Vec::new(),
            }],
            timestamps_ms: vec![0],
            indexed_cache: HashMap::new(),
            indexed_cache_bytes: 0,
            last_boundary_index: None,
            cached_context: None,
            cached_context_index: None,
            last_render_issue: None,
            pending: Vec::new(),
        };

        let frame = parser.render_at_index(0).expect("frame should exist");

        assert_eq!(frame.composition_count(), 0);
    }

    fn object_segment(
        id: u16,
        sequence_flag: u8,
        data_length: u32,
        data: Vec<u8>,
    ) -> ObjectDefinitionSegment {
        ObjectDefinitionSegment {
            id,
            version: 0,
            sequence_flag,
            data_length,
            width: 4096,
            height: 4096,
            data,
        }
    }

    fn display_set_showing(object_id: u16, objects: Vec<ObjectDefinitionSegment>) -> DisplaySet {
        DisplaySet {
            pts: 0,
            dts: 0,
            composition: Some(PresentationCompositionSegment {
                width: 4096,
                height: 4096,
                frame_rate: 0,
                composition_number: 0,
                composition_state: 0,
                palette_update_flag: 0,
                palette_id: 0,
                composition_objects: vec![CompositionObject {
                    object_id,
                    ..CompositionObject::default()
                }],
            }),
            palettes: vec![PaletteDefinitionSegment::empty()],
            objects,
            windows: Vec::new(),
        }
    }

    fn parser_with(display_sets: Vec<DisplaySet>) -> PgsParser {
        let mut parser = PgsParser::new();
        parser.timestamps_ms = vec![0; display_sets.len()];
        parser.display_sets = display_sets;
        parser
    }

    #[test]
    fn object_assembles_only_after_declared_payload_arrives() {
        let mut context = RenderContext::new();
        let first = object_segment(1, 0x80, 4 + 3, vec![1]);
        context.apply_display_set(&display_set_showing(1, vec![first]));
        assert!(!context.objects.contains_key(&1));

        // Empty continuations are tracked without reassembling.
        let empty = object_segment(1, 0x00, 0, Vec::new());
        context.apply_display_set(&display_set_showing(1, vec![empty.clone(), empty]));
        assert!(!context.objects.contains_key(&1));
        assert_eq!(context.object_parts[&1].received, 1);

        let last = object_segment(1, 0x40, 0, vec![2, 3]);
        context.apply_display_set(&display_set_showing(1, vec![last]));
        assert_eq!(context.objects[&1].data, vec![1, 2, 3]);
    }

    #[test]
    fn object_fragments_are_capped() {
        let mut context = RenderContext::new();
        let first = object_segment(1, 0x80, 4 + 3, vec![1]);
        let empty = object_segment(1, 0x00, 0, Vec::new());
        let mut objects = vec![first];
        objects.extend(std::iter::repeat_n(empty, MAX_OBJECT_FRAGMENTS));
        context.apply_display_set(&display_set_showing(1, objects));

        assert!(!context.object_parts.contains_key(&1));
        assert!(!context.objects.contains_key(&1));
    }

    #[test]
    fn object_with_excess_data_is_dropped() {
        let mut context = RenderContext::new();
        let first = object_segment(1, 0x80, 4 + 2, vec![1]);
        let extra = object_segment(1, 0x40, 0, vec![2, 3]);
        context.apply_display_set(&display_set_showing(1, vec![first, extra]));

        assert!(!context.object_parts.contains_key(&1));
        assert!(!context.objects.contains_key(&1));
    }

    #[test]
    fn indexed_cache_stays_within_byte_budget() {
        // Five 16 MiB objects in one epoch, rendered in order.
        let display_sets = (1..=5u16)
            .map(|id| display_set_showing(id, vec![object_segment(id, 0xC0, 4 + 1, vec![0])]))
            .collect();
        let mut parser = parser_with(display_sets);

        for index in 0..5 {
            let frame = parser.render_at_index(index).expect("frame");
            assert_eq!(frame.composition_count(), 1);
            assert!(parser.indexed_cache_bytes <= MAX_INDEXED_CACHE_BYTES);
            let actual: usize = parser.indexed_cache.values().map(|b| b.indexed.len()).sum();
            assert_eq!(actual, parser.indexed_cache_bytes);
        }
    }

    #[test]
    fn short_palette_segment_does_not_consume_following_segment() {
        for palette_len in [0u16, 1] {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&0x5047u16.to_be_bytes());
            bytes.extend_from_slice(&0u32.to_be_bytes());
            bytes.extend_from_slice(&0u32.to_be_bytes());
            bytes.push(0x14); // PDS
            bytes.extend_from_slice(&palette_len.to_be_bytes());
            bytes.extend(std::iter::repeat_n(0u8, palette_len as usize));
            bytes.extend_from_slice(&0x5047u16.to_be_bytes());
            bytes.extend_from_slice(&0u32.to_be_bytes());
            bytes.extend_from_slice(&0u32.to_be_bytes());
            bytes.push(0x80); // END
            bytes.extend_from_slice(&0u16.to_be_bytes());

            let (display_set, consumed) = DisplaySet::parse(&bytes, true).expect("display set");
            assert!(display_set.palettes.is_empty());
            assert_eq!(consumed, bytes.len());
        }
    }

    fn build_end_only_display_set(pts: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x5047u16.to_be_bytes()); // magic
        bytes.extend_from_slice(&pts.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes()); // dts
        bytes.push(0x80); // END segment
        bytes.extend_from_slice(&0u16.to_be_bytes()); // size
        bytes
    }

    #[test]
    fn feed_indexes_complete_display_sets_across_chunk_boundaries() {
        let first = build_end_only_display_set(90_000);
        let second = build_end_only_display_set(180_000);
        let combined = [first.as_slice(), second.as_slice()].concat();

        let mut parser = PgsParser::new();
        let split = 7;
        assert_eq!(parser.feed(&combined[..split]), 0);
        assert!(parser.pending_len() > 0);
        assert_eq!(parser.feed(&combined[split..split + 10]), 1);
        assert_eq!(parser.count(), 1);
        assert_eq!(parser.feed(&combined[split + 10..]), 1);
        assert_eq!(parser.finish_feed(), 2);
        assert_eq!(parser.get_timestamps(), vec![1000.0, 2000.0]);
        assert_eq!(parser.pending_len(), 0);
    }

    fn composite_to_screen(frame: &SubtitleFrame) -> Vec<u8> {
        let sw = frame.width as usize;
        let sh = frame.height as usize;
        let mut screen = vec![0u8; sw * sh * 4];
        for comp in &frame.compositions {
            let cw = comp.width as usize;
            let ch = comp.height as usize;
            for py in 0..ch {
                let sy = comp.y as usize + py;
                if sy >= sh {
                    continue;
                }
                for px in 0..cw {
                    let sx = comp.x as usize + px;
                    if sx >= sw {
                        continue;
                    }
                    let src = (py * cw + px) * 4;
                    if comp.rgba[src + 3] == 0 {
                        continue;
                    }
                    let dst = (sy * sw + sx) * 4;
                    screen[dst..dst + 4].copy_from_slice(&comp.rgba[src..src + 4]);
                }
            }
        }
        screen
    }

    fn encode_pgs_indexed_to_rle(indexed: &[u8], width: usize, height: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for y in 0..height {
            let row = &indexed[y * width..(y + 1) * width];
            let mut x = 0usize;
            while x < width {
                let c = row[x];
                let mut run = 1usize;
                while x + run < width && row[x + run] == c && run < 16383 {
                    run += 1;
                }
                if c == 0 {
                    if run < 64 {
                        out.push(0x00);
                        out.push(run as u8);
                    } else {
                        out.push(0x00);
                        out.push(0x40 | ((run >> 8) as u8));
                        out.push((run & 0xff) as u8);
                    }
                } else if run == 1 {
                    out.push(c);
                } else if run < 64 {
                    out.push(0x00);
                    out.push(0x80 | (run as u8));
                    out.push(c);
                } else {
                    out.push(0x00);
                    out.push(0xC0 | ((run >> 8) as u8));
                    out.push((run & 0xff) as u8);
                    out.push(c);
                }
                x += run;
            }
            out.extend_from_slice(&[0x00, 0x00]);
        }
        out
    }

    #[test]
    fn pgs_render_cropped_matches_full_frame_across_edge_cases() {
        let w = 128usize;
        let h = 64usize;
        let mut palette = vec![0u32; 256];
        // Non-zero RGB on transparent entry 0 to verify RGB preservation inside crop box too
        palette[0] = crate::utils::rgb_to_rgba(16, 16, 16, 0);
        palette[1] = crate::utils::rgb_to_rgba(250, 240, 230, 255);
        palette[2] = crate::utils::rgb_to_rgba(10, 200, 100, 128);

        let test_patterns: Vec<(&str, Vec<u8>, Option<(u16, u16, u16, u16)>)> = vec![
            ("fully_transparent", vec![0u8; w * h], None),
            (
                "single_top_left_corner",
                {
                    let mut p = vec![0u8; w * h];
                    p[0] = 1;
                    p
                },
                Some((0, 0, 1, 1)),
            ),
            (
                "single_bottom_right_corner",
                {
                    let mut p = vec![0u8; w * h];
                    p[w * h - 1] = 2;
                    p
                },
                Some(((w - 1) as u16, (h - 1) as u16, 1, 1)),
            ),
            (
                "padded_interior_box_with_holes",
                {
                    let mut p = vec![0u8; w * h];
                    for y in 20..36 {
                        for x in 30..90 {
                            if (x + y) % 5 != 0 {
                                p[y * w + x] = if (x + y) % 2 == 0 { 1 } else { 2 };
                            }
                        }
                    }
                    p
                },
                Some((30, 20, 60, 16)),
            ),
        ];

        for (label, pixels, expected_box) in test_patterns {
            let rle = encode_pgs_indexed_to_rle(&pixels, w, h);
            let ds = DisplaySet {
                pts: 90_000,
                dts: 0,
                composition: Some(PresentationCompositionSegment {
                    width: 200,
                    height: 120,
                    frame_rate: 0x10,
                    composition_number: 0,
                    composition_state: 0x80,
                    palette_update_flag: 0,
                    palette_id: 0,
                    composition_objects: vec![CompositionObject {
                        object_id: 1,
                        window_id: 0,
                        cropped_flag: 0,
                        x: 15,
                        y: 25,
                        crop_x: 0,
                        crop_y: 0,
                        crop_width: 0,
                        crop_height: 0,
                    }],
                }),
                palettes: vec![PaletteDefinitionSegment {
                    id: 0,
                    version: 0,
                    rgba: palette.clone(),
                }],
                objects: vec![ObjectDefinitionSegment {
                    id: 1,
                    version: 0,
                    sequence_flag: 0xC0,
                    data_length: (4 + rle.len()) as u32,
                    width: w as u16,
                    height: h as u16,
                    data: rle,
                }],
                windows: Vec::new(),
            };

            let mut parser_direct = parser_with(vec![ds.clone()]);
            let cropped_direct = parser_direct
                .render_cropped_at_index(0)
                .expect("direct cropped frame");
            assert_eq!(parser_direct.last_render_issue(), "", "{label}");

            let mut parser_full = parser_with(vec![ds]);
            let full = parser_full.render_at_index(0).expect("full frame");
            // Calling render_cropped_at_index now hits the indexed_cache path!
            let cropped_cached = parser_full
                .render_cropped_at_index(0)
                .expect("cached cropped frame");

            assert_eq!(
                composite_to_screen(&cropped_direct),
                composite_to_screen(&full),
                "{label}: direct RLE cropped screen mismatch"
            );
            assert_eq!(
                composite_to_screen(&cropped_cached),
                composite_to_screen(&full),
                "{label}: indexed_cache cropped screen mismatch"
            );

            match expected_box {
                None => {
                    assert_eq!(cropped_direct.composition_count(), 0, "{label}");
                    assert_eq!(cropped_cached.composition_count(), 0, "{label}");
                }
                Some((bx, by, bw, bh)) => {
                    assert_eq!(cropped_direct.composition_count(), 1, "{label}");
                    let c1 = &cropped_direct.compositions[0];
                    let c2 = &cropped_cached.compositions[0];
                    assert_eq!(
                        (c1.x, c1.y, c1.width, c1.height),
                        (15 + bx, 25 + by, bw, bh),
                        "{label}"
                    );
                    assert_eq!(
                        (c2.x, c2.y, c2.width, c2.height),
                        (c1.x, c1.y, c1.width, c1.height),
                        "{label}"
                    );
                    assert_eq!(c1.rgba, c2.rgba, "{label}: direct vs cached RGBA mismatch");
                }
            }
        }
    }

    #[test]
    fn pgs_render_cropped_respects_pcs_composition_cropping() {
        let w = 40usize;
        let h = 20usize;
        let mut pixels = vec![0u8; w * h];
        // Put opaque pixels at (2, 2) outside PCS crop and at (15..25, 6..12) inside PCS crop
        pixels[2 * w + 2] = 1;
        for y in 6..12 {
            for x in 15..25 {
                pixels[y * w + x] = 1;
            }
        }
        let rle = encode_pgs_indexed_to_rle(&pixels, w, h);
        let mut palette = vec![0u32; 256];
        palette[1] = crate::utils::rgb_to_rgba(255, 255, 255, 255);

        let ds = DisplaySet {
            pts: 90_000,
            dts: 0,
            composition: Some(PresentationCompositionSegment {
                width: 200,
                height: 100,
                frame_rate: 0x10,
                composition_number: 0,
                composition_state: 0x80,
                palette_update_flag: 0,
                palette_id: 0,
                composition_objects: vec![CompositionObject {
                    object_id: 1,
                    window_id: 0,
                    cropped_flag: 0x80,
                    x: 50,
                    y: 40,
                    crop_x: 10,
                    crop_y: 4,
                    crop_width: 20,
                    crop_height: 12,
                }],
            }),
            palettes: vec![PaletteDefinitionSegment {
                id: 0,
                version: 0,
                rgba: palette,
            }],
            objects: vec![ObjectDefinitionSegment {
                id: 1,
                version: 0,
                sequence_flag: 0xC0,
                data_length: (4 + rle.len()) as u32,
                width: w as u16,
                height: h as u16,
                data: rle,
            }],
            windows: Vec::new(),
        };

        let mut parser = parser_with(vec![ds]);
        let frame = parser.render_cropped_at_index(0).expect("cropped frame");
        assert_eq!(frame.compositions.len(), 1);
        let c = &frame.compositions[0];
        // Opaque inside crop [10..30, 4..16] is [15..25, 6..12] => offset (15-10, 6-4) = (5, 2) from (50, 40)
        assert_eq!((c.x, c.y, c.width, c.height), (55, 42, 10, 6));
        assert!(c.rgba.chunks_exact(4).all(|px| px == [255, 255, 255, 255]));
    }
}
