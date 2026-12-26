//! PGS file parser and subtitle data management.

use memchr::memchr;
use std::collections::HashMap;

use super::{
    IndexedDisplaySet, IndexedObjectSegment, MAX_PGS_BITMAP_PIXELS, MAX_PGS_OBJECT_DATA_LEN,
    SegmentFeedAttempt, apply_palette_cropped_rgba_bytes, apply_palette_rgba_bytes,
    decode_rle_cropped_to_rgba, decode_rle_to_indexed, decode_rle_to_rgba_bytes_inner,
    scan_rle_opaque_bounds,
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
/// Maximum cues to look ahead in the current epoch to decide whether an object
/// bitmap will be reused by a subsequent cue (e.g. fade / palette update).
const EPOCH_REUSE_LOOKAHEAD: usize = 16;

/// PGS subtitle parser and renderer.
pub struct PgsParser {
    /// Owned input buffer backing zero-copy ODS byte ranges from `parse`/`parse_owned`.
    owned_buffer: Vec<u8>,
    /// All parsed display sets
    display_sets: Vec<IndexedDisplaySet>,
    /// Timestamps in milliseconds for quick lookup
    timestamps_ms: Vec<u32>,
    /// Cached epoch/acquisition boundary index for each display set (O(1) lookup).
    boundary_indices: Vec<usize>,
    /// Cached presentation screen size from the first PCS (O(1) lookup).
    screen_size: Option<(u16, u16)>,
    /// Cache for decoded indexed pixels (before palette application), keyed by
    /// `(source_ds_index, object_id, object_version)` to guarantee version safety.
    indexed_cache: HashMap<(usize, u16, u8), DecodedBitmap>,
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
    /// Unparsed trailing bytes awaiting the next complete segment in `feed()`.
    pending: Vec<u8>,
    /// In-progress display set accumulating segments incrementally in `feed()`.
    partial_display_set: IndexedDisplaySet,
    /// Total bytes already absorbed into `partial_display_set` for pending-budget accounting.
    partial_display_set_bytes: usize,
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
            owned_buffer: Vec::new(),
            display_sets: Vec::new(),
            timestamps_ms: Vec::new(),
            boundary_indices: Vec::new(),
            screen_size: None,
            indexed_cache: HashMap::new(),
            indexed_cache_bytes: 0,
            last_boundary_index: None,
            cached_context: None,
            cached_context_index: None,
            last_render_issue: None,
            pending: Vec::new(),
            partial_display_set: IndexedDisplaySet::new(),
            partial_display_set_bytes: 0,
        }
    }

    pub fn reset(&mut self) {
        self.owned_buffer.clear();
        self.owned_buffer.shrink_to_fit();
        self.display_sets.clear();
        self.timestamps_ms.clear();
        self.boundary_indices.clear();
        self.screen_size = None;
        self.clear_indexed_cache();
        self.last_boundary_index = None;
        self.cached_context = None;
        self.cached_context_index = None;
        self.last_render_issue = None;
        self.pending.clear();
        self.partial_display_set = IndexedDisplaySet::new();
        self.partial_display_set_bytes = 0;
    }

    /// Push a completed display set and maintain O(1) metadata caches.
    #[inline]
    fn push_display_set(&mut self, display_set: IndexedDisplaySet) {
        let index = self.display_sets.len();
        let boundary = if let Some(comp) = &display_set.composition {
            if self.screen_size.is_none() {
                self.screen_size = Some((comp.width, comp.height));
            }
            if comp.is_epoch_start() || comp.is_acquisition_point() {
                index
            } else {
                self.boundary_indices.last().copied().unwrap_or(0)
            }
        } else {
            self.boundary_indices.last().copied().unwrap_or(0)
        };

        self.timestamps_ms.push(display_set.pts_ms());
        self.boundary_indices.push(boundary);
        self.display_sets.push(display_set);
    }

    /// Parse a PGS file from an owned byte buffer with zero ODS payload copies.
    /// Returns the number of display sets parsed.
    pub fn parse_owned(&mut self, data: Vec<u8>) -> usize {
        self.reset();

        let len = data.len();
        let estimated_count = (len / 3000).max(16);
        self.display_sets.reserve(estimated_count);
        self.timestamps_ms.reserve(estimated_count);
        self.boundary_indices.reserve(estimated_count);

        let mut offset = 0usize;
        let mut current = IndexedDisplaySet::new();
        let mut has_segments = false;

        while offset < len {
            match current.feed_segment(&data, offset, true, true) {
                SegmentFeedAttempt::Segment(consumed) => {
                    offset += consumed;
                    has_segments = true;
                }
                SegmentFeedAttempt::End(consumed) => {
                    offset += consumed;
                    let completed = std::mem::replace(&mut current, IndexedDisplaySet::new());
                    has_segments = false;
                    self.push_display_set(completed);
                }
                SegmentFeedAttempt::Incomplete => {
                    break;
                }
                SegmentFeedAttempt::Invalid => {
                    if has_segments {
                        current = IndexedDisplaySet::new();
                        has_segments = false;
                    }
                    // Recover by scanning for next magic number "PG" (0x50 0x47)
                    offset += 1;
                    if let Some(pos) = memchr(0x50, &data[offset..]) {
                        let candidate = offset + pos;
                        if candidate + 1 < len && data[candidate + 1] == 0x47 {
                            offset = candidate;
                        } else {
                            offset = candidate + 1;
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        if !self.display_sets.is_empty() {
            self.owned_buffer = data;
        }

        self.display_sets.len()
    }

    /// Parse a PGS file from binary data.
    /// Returns the number of display sets parsed.
    pub fn parse(&mut self, data: &[u8]) -> usize {
        self.parse_owned(data.to_vec())
    }

    /// Incrementally feed a chunk of PGS stream bytes.
    /// Parses each complete segment exactly once (strictly O(N) across arbitrary chunk sizes).
    pub fn feed(&mut self, chunk: &[u8]) -> usize {
        if chunk.is_empty() && self.pending.is_empty() {
            return 0;
        }

        if chunk.len() > MAX_PENDING_BYTES.saturating_sub(self.pending_len()) {
            self.pending.clear();
            self.partial_display_set = IndexedDisplaySet::new();
            self.partial_display_set_bytes = 0;
            self.last_render_issue = Some("PENDING_LIMIT_EXCEEDED".to_string());
            return 0;
        }
        self.pending.extend_from_slice(chunk);

        let before = self.display_sets.len();
        let mut offset = 0usize;
        let len = self.pending.len();

        while offset < len {
            match self
                .partial_display_set
                .feed_segment(&self.pending, offset, true, false)
            {
                SegmentFeedAttempt::Segment(consumed) => {
                    offset += consumed;
                    self.partial_display_set_bytes += consumed;
                }
                SegmentFeedAttempt::End(consumed) => {
                    offset += consumed;
                    let completed =
                        std::mem::replace(&mut self.partial_display_set, IndexedDisplaySet::new());
                    self.partial_display_set_bytes = 0;
                    self.push_display_set(completed);
                }
                SegmentFeedAttempt::Incomplete => {
                    break;
                }
                SegmentFeedAttempt::Invalid => {
                    if self.partial_display_set_bytes > 0 {
                        self.partial_display_set = IndexedDisplaySet::new();
                        self.partial_display_set_bytes = 0;
                    }
                    offset += 1;
                    if let Some(pos) = memchr(0x50, &self.pending[offset..]) {
                        let candidate = offset + pos;
                        if candidate + 1 >= len {
                            // Keep trailing 0x50 in case next chunk starts with 0x47 ('G').
                            offset = candidate;
                            break;
                        } else if self.pending[candidate + 1] == 0x47 {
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

        if offset == len {
            self.pending.clear();
        } else if offset > 0 {
            self.pending.drain(..offset);
        }

        self.display_sets.len() - before
    }

    pub fn finish_feed(&mut self) -> usize {
        self.pending.clear();
        self.partial_display_set = IndexedDisplaySet::new();
        self.partial_display_set_bytes = 0;
        self.display_sets.len()
    }

    pub fn pending_len(&self) -> usize {
        self.partial_display_set_bytes + self.pending.len()
    }

    /// Get the number of display sets.
    pub fn count(&self) -> usize {
        self.display_sets.len()
    }

    /// Get the presentation width for this subtitle track (O(1)).
    pub fn screen_width(&self) -> u16 {
        self.screen_size.map_or(0, |(width, _)| width)
    }

    /// Get the presentation height for this subtitle track (O(1)).
    pub fn screen_height(&self) -> u16 {
        self.screen_size.map_or(0, |(_, height)| height)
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

        // Find boundary (epoch start or acquisition point) in O(1)
        let boundary_index = self.find_boundary_index(index);
        self.ensure_context_for_index(boundary_index, index);

        let display_sets = &self.display_sets;
        let owned_buffer = &self.owned_buffer;

        // Get current display set
        let ds = &display_sets[index];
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

        // Find the palette to use via O(1) slot lookup
        let Some((pal_ds_index, pal_index)) = context.palettes[composition.palette_id as usize]
        else {
            self.last_render_issue = Some("MISSING_PALETTE".to_string());
            return None;
        };
        let palette = &display_sets[pal_ds_index].palettes[pal_index];

        let indexed_cache = &mut self.indexed_cache;
        let indexed_cache_bytes = &mut self.indexed_cache_bytes;
        let last_render_issue = &mut self.last_render_issue;

        // Render all composition objects
        let mut compositions = Vec::with_capacity(composition.composition_objects.len().min(4));
        let mut total_pixels = 0usize;

        for comp_obj in &composition.composition_objects {
            if compositions.len() >= MAX_FRAME_COMPOSITIONS {
                *last_render_issue = Some("FRAME_COMPOSITION_LIMIT_EXCEEDED".to_string());
                break;
            }
            // Get resolved object
            let obj = match context.objects.get(&comp_obj.object_id) {
                Some(obj) => obj,
                None => continue,
            };

            let pixel_count = match Self::bitmap_pixel_count(obj.width, obj.height) {
                Some(pixel_count) => pixel_count,
                None => continue,
            };
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_PGS_BITMAP_PIXELS => total,
                _ => {
                    *last_render_issue = Some("FRAME_PIXEL_LIMIT_EXCEEDED".to_string());
                    break;
                }
            };

            let rgba_len = match pixel_count.checked_mul(4) {
                Some(rgba_len) => rgba_len,
                None => continue,
            };

            let cache_key = (obj.source_ds_index, obj.id, obj.version);
            let mut rgba = vec![0u8; rgba_len];
            let obj_width: u16;
            let obj_height: u16;

            if let Some(decoded) = indexed_cache
                .get(&cache_key)
                .filter(|d| d.width == obj.width && d.height == obj.height)
            {
                apply_palette_rgba_bytes(&decoded.indexed, &palette.rgba, &mut rgba);
                obj_width = decoded.width;
                obj_height = decoded.height;
            } else {
                let rle_data = obj.data_slice(display_sets, owned_buffer);
                let should_cache = composition.is_palette_update_only()
                    || Self::is_object_reused_in_epoch(display_sets, index, comp_obj.object_id);

                if should_cache {
                    let mut indexed = vec![0u8; pixel_count];
                    decode_rle_to_indexed(rle_data, &mut indexed);
                    apply_palette_rgba_bytes(&indexed, &palette.rgba, &mut rgba);

                    if *indexed_cache_bytes + pixel_count > MAX_INDEXED_CACHE_BYTES {
                        indexed_cache.clear();
                        *indexed_cache_bytes = 0;
                    }
                    if pixel_count <= MAX_INDEXED_CACHE_BYTES {
                        *indexed_cache_bytes += pixel_count;
                        indexed_cache.insert(
                            cache_key,
                            DecodedBitmap {
                                indexed,
                                width: obj.width,
                                height: obj.height,
                            },
                        );
                    }
                    obj_width = obj.width;
                    obj_height = obj.height;
                } else {
                    // Single-use cue: 1-pass direct RLE -> RGBA bytes (no indexed alloc/pass).
                    decode_rle_to_rgba_bytes_inner(rle_data, &palette.rgba, &mut rgba, true);
                    obj_width = obj.width;
                    obj_height = obj.height;
                }
            }

            compositions.push(SubtitleComposition {
                x: comp_obj.x,
                y: comp_obj.y,
                width: obj_width,
                height: obj_height,
                rgba,
            });
        }

        if compositions.is_empty() {
            *last_render_issue = Some("EMPTY_RENDER".to_string());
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

        let display_sets = &self.display_sets;
        let owned_buffer = &self.owned_buffer;

        let ds = &display_sets[index];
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

        let Some((pal_ds_index, pal_index)) = context.palettes[composition.palette_id as usize]
        else {
            self.last_render_issue = Some("MISSING_PALETTE".to_string());
            return None;
        };
        let palette = &display_sets[pal_ds_index].palettes[pal_index];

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

            let cache_key = (obj.source_ds_index, obj.id, obj.version);
            let cropped = if let Some(decoded) = self
                .indexed_cache
                .get(&cache_key)
                .filter(|d| d.width == obj.width && d.height == obj.height)
            {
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
                let rle_data = obj.data_slice(display_sets, owned_buffer);
                scan_rle_opaque_bounds(rle_data, obj.width, obj.height, &opaque_table, clip).map(
                    |(cx, cy, cw, ch)| {
                        let rgba = decode_rle_cropped_to_rgba(
                            rle_data,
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

    /// Render subtitle at the given index returning pre-indexed bitmaps and their 256-entry
    /// RGBA palettes without expanding pixels to 32-bit RGBA. Used by `cues_from_pgs` so
    /// PGS→DVB and PGS→VobSub transcoding can bypass redundant RGBA expansion & re-quantization.
    #[cfg(feature = "encode")]
    pub(crate) fn render_indexed_at_index(
        &mut self,
        index: usize,
    ) -> Option<Vec<crate::encode::EncodeRegion>> {
        self.last_render_issue = None;

        if index >= self.display_sets.len() {
            self.last_render_issue = Some("INDEX_OUT_OF_RANGE".to_string());
            return None;
        }

        let boundary_index = self.find_boundary_index(index);
        self.ensure_context_for_index(boundary_index, index);

        let display_sets = &self.display_sets;
        let owned_buffer = &self.owned_buffer;

        let ds = &display_sets[index];
        let composition = ds.composition.as_ref()?;
        if composition.composition_objects.is_empty() {
            return None;
        }

        let context = self.cached_context.as_ref()?;
        let (pal_ds_index, pal_index) = context.palettes[composition.palette_id as usize]?;
        let palette = &display_sets[pal_ds_index].palettes[pal_index];

        // Convert the 256-entry packed u32 palette to `[u8; 4]` once for all objects in this cue.
        let palette_rgba: Vec<[u8; 4]> = palette.rgba.iter().map(|&c| c.to_le_bytes()).collect();

        let indexed_cache = &mut self.indexed_cache;
        let indexed_cache_bytes = &mut self.indexed_cache_bytes;

        let mut out = Vec::with_capacity(composition.composition_objects.len());
        let mut total_pixels = 0usize;

        for comp_obj in &composition.composition_objects {
            if out.len() >= MAX_FRAME_COMPOSITIONS {
                break;
            }
            let Some(obj) = context.objects.get(&comp_obj.object_id) else {
                continue;
            };
            let Some(pixel_count) = Self::bitmap_pixel_count(obj.width, obj.height) else {
                continue;
            };
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_PGS_BITMAP_PIXELS => total,
                _ => break,
            };

            let cache_key = (obj.source_ds_index, obj.id, obj.version);
            let (width, height, indices) = if let Some(decoded) = indexed_cache
                .get(&cache_key)
                .filter(|d| d.width == obj.width && d.height == obj.height)
            {
                (decoded.width, decoded.height, decoded.indexed.clone())
            } else {
                let rle_data = obj.data_slice(display_sets, owned_buffer);
                let mut indexed = vec![0u8; pixel_count];
                decode_rle_to_indexed(rle_data, &mut indexed);

                let should_cache = composition.is_palette_update_only()
                    || Self::is_object_reused_in_epoch(display_sets, index, comp_obj.object_id);
                if should_cache && pixel_count <= MAX_INDEXED_CACHE_BYTES {
                    if *indexed_cache_bytes + pixel_count > MAX_INDEXED_CACHE_BYTES {
                        indexed_cache.clear();
                        *indexed_cache_bytes = 0;
                    }
                    *indexed_cache_bytes += pixel_count;
                    indexed_cache.insert(
                        cache_key,
                        DecodedBitmap {
                            indexed: indexed.clone(),
                            width: obj.width,
                            height: obj.height,
                        },
                    );
                }
                (obj.width, obj.height, indexed)
            };

            if width == 0 || height == 0 || indices.is_empty() {
                continue;
            }
            out.push(crate::encode::EncodeRegion::from_indexed(
                comp_obj.x,
                comp_obj.y,
                width,
                height,
                indices,
                palette_rgba.clone(),
            ));
        }

        if out.is_empty() {
            None
        } else {
            Some(out)
        }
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

    /// Check whether `object_id` is referenced again by a subsequent cue in the same epoch
    /// before being redefined or reset, so fade / palette-update epochs reuse `indexed_cache`.
    fn is_object_reused_in_epoch(
        display_sets: &[IndexedDisplaySet],
        index: usize,
        object_id: u16,
    ) -> bool {
        let end = display_sets
            .len()
            .min(index.saturating_add(1 + EPOCH_REUSE_LOOKAHEAD));
        for ds in &display_sets[(index + 1)..end] {
            if let Some(comp) = &ds.composition {
                if comp.is_epoch_start() || comp.is_acquisition_point() {
                    return false;
                }
            }
            if ds
                .objects
                .iter()
                .any(|o| o.id == object_id && o.is_first_in_sequence())
            {
                return false;
            }
            if let Some(comp) = &ds.composition {
                if comp
                    .composition_objects
                    .iter()
                    .any(|c| c.object_id == object_id)
                {
                    return true;
                }
            }
        }
        false
    }

    fn ensure_context_for_index(&mut self, boundary_index: usize, target_index: usize) {
        let boundary_changed = self.last_boundary_index != Some(boundary_index);
        let needs_rebuild = boundary_changed
            || self.cached_context.is_none()
            || self
                .cached_context_index
                .is_none_or(|cached_index| target_index < cached_index);

        if needs_rebuild {
            // Only wipe indexed_cache when entering a different epoch; preserve it
            // on backward seeks within the same epoch to avoid re-decoding RLE.
            if boundary_changed {
                self.clear_indexed_cache();
                self.last_boundary_index = Some(boundary_index);
            }

            let mut context = self
                .cached_context
                .take()
                .unwrap_or_else(RenderContext::new);
            context.clear();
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

    /// Find the boundary index (epoch start or acquisition point) before the given index in O(1).
    #[inline]
    fn find_boundary_index(&self, index: usize) -> usize {
        self.boundary_indices.get(index).copied().unwrap_or(0)
    }

    fn apply_display_sets(
        &self,
        context: &mut RenderContext,
        start_index: usize,
        end_index: usize,
    ) {
        for i in start_index..=end_index {
            context.apply_display_set(i, &self.display_sets[i], &self.owned_buffer);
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

enum ResolvedObjectData {
    /// Zero-copy reference into `display_sets[ds_index].objects[obj_index].data`.
    SingleSegment { ds_index: usize, obj_index: usize },
    /// Concatenated RLE payload for a multi-segment ODS sequence.
    Assembled(Vec<u8>),
}

struct ResolvedObject {
    id: u16,
    version: u8,
    width: u16,
    height: u16,
    /// Display-set index that defined/completed this object.
    source_ds_index: usize,
    data: ResolvedObjectData,
}

impl ResolvedObject {
    #[inline]
    fn data_slice<'a>(
        &'a self,
        display_sets: &'a [IndexedDisplaySet],
        owned_buffer: &'a [u8],
    ) -> &'a [u8] {
        match &self.data {
            ResolvedObjectData::SingleSegment {
                ds_index,
                obj_index,
            } => display_sets[*ds_index].objects[*obj_index]
                .data
                .as_slice(owned_buffer),
            ResolvedObjectData::Assembled(vec) => vec.as_slice(),
        }
    }
}

/// Rendering context built from display sets.
struct RenderContext {
    /// Object parts by ID (only for in-progress multi-segment objects)
    object_parts: HashMap<u16, PendingObject>,
    /// Assembled/resolved objects by ID
    objects: HashMap<u16, ResolvedObject>,
    /// Compact O(1) palette slot table referencing `(ds_index, palette_index)`
    palettes: [Option<(usize, usize)>; 256],
}

impl RenderContext {
    fn new() -> Self {
        Self {
            object_parts: HashMap::new(),
            objects: HashMap::new(),
            palettes: [None; 256],
        }
    }

    fn clear(&mut self) {
        self.object_parts.clear();
        self.objects.clear();
        self.palettes.fill(None);
    }

    fn apply_display_set(&mut self, ds_index: usize, ds: &IndexedDisplaySet, backing: &[u8]) {
        let mut updated_multi_ids: Vec<u16> = Vec::new();

        for (obj_index, obj) in ds.objects.iter().enumerate() {
            // Fast path: complete single-segment ODS (0xC0) — zero copies, zero allocations!
            if obj.is_first_in_sequence() && obj.is_last_in_sequence() {
                self.object_parts.remove(&obj.id);
                updated_multi_ids.retain(|&id| id != obj.id);
                let declared_size = obj.data_length as usize;
                let payload_size = declared_size.saturating_sub(4);
                if obj.width > 0
                    && obj.height > 0
                    && declared_size > 0
                    && declared_size <= MAX_PGS_OBJECT_DATA_LEN
                    && payload_size > 0
                    && obj.data.len() == payload_size
                {
                    self.objects.insert(
                        obj.id,
                        ResolvedObject {
                            id: obj.id,
                            version: obj.version,
                            width: obj.width,
                            height: obj.height,
                            source_ds_index: ds_index,
                            data: ResolvedObjectData::SingleSegment {
                                ds_index,
                                obj_index,
                            },
                        },
                    );
                } else {
                    self.objects.remove(&obj.id);
                }
                continue;
            }

            if obj.is_first_in_sequence() {
                if let Some(pending) = PendingObject::new(obj, backing) {
                    self.object_parts.insert(obj.id, pending);
                } else {
                    self.object_parts.remove(&obj.id);
                    self.objects.remove(&obj.id);
                }
            } else if let Some(pending) = self.object_parts.get_mut(&obj.id) {
                if !pending.push(obj, backing) {
                    self.object_parts.remove(&obj.id);
                }
            } else {
                continue;
            }
            if !updated_multi_ids.contains(&obj.id) {
                updated_multi_ids.push(obj.id);
            }
        }

        // Assemble only once the declared payload has fully arrived, and drain
        // completed PendingObjects out of `object_parts` without cloning again.
        for object_id in updated_multi_ids {
            let is_complete = self
                .object_parts
                .get(&object_id)
                .is_some_and(PendingObject::is_complete);
            if is_complete {
                if let Some(pending) = self.object_parts.remove(&object_id) {
                    self.objects.insert(
                        object_id,
                        ResolvedObject {
                            id: pending.id,
                            version: pending.version,
                            width: pending.width,
                            height: pending.height,
                            source_ds_index: ds_index,
                            data: ResolvedObjectData::Assembled(pending.data),
                        },
                    );
                }
            } else {
                self.objects.remove(&object_id);
            }
        }

        for (pal_index, palette) in ds.palettes.iter().enumerate() {
            self.palettes[palette.id as usize] = Some((ds_index, pal_index));
        }
    }
}

/// Multi-segment ODS accumulator that appends payload bytes directly into one buffer.
struct PendingObject {
    id: u16,
    version: u8,
    width: u16,
    height: u16,
    payload_size: usize,
    fragment_count: usize,
    data: Vec<u8>,
}

impl PendingObject {
    fn new(first: &IndexedObjectSegment, backing: &[u8]) -> Option<Self> {
        let declared_size = first.data_length as usize;
        if first.width == 0
            || first.height == 0
            || declared_size == 0
            || declared_size > MAX_PGS_OBJECT_DATA_LEN
        {
            return None;
        }
        // data_length includes the 4 width/height bytes already parsed
        let payload_size = declared_size.saturating_sub(4);
        let slice = first.data.as_slice(backing);
        if payload_size == 0 || slice.len() > payload_size {
            return None;
        }
        let mut data = Vec::with_capacity(slice.len());
        data.extend_from_slice(slice);
        Some(Self {
            id: first.id,
            version: first.version,
            width: first.width,
            height: first.height,
            payload_size,
            fragment_count: 1,
            data,
        })
    }

    /// Append a continuation fragment. Returns false once the object can no
    /// longer assemble (too many fragments or more data than declared).
    fn push(&mut self, fragment: &IndexedObjectSegment, backing: &[u8]) -> bool {
        if self.fragment_count >= MAX_OBJECT_FRAGMENTS {
            return false;
        }
        let slice = fragment.data.as_slice(backing);
        let next_len = self.data.len().saturating_add(slice.len());
        if next_len > self.payload_size {
            return false;
        }
        self.data.extend_from_slice(slice);
        self.fragment_count += 1;
        true
    }

    #[inline]
    fn is_complete(&self) -> bool {
        self.data.len() == self.payload_size
    }

    #[cfg(test)]
    fn received(&self) -> usize {
        self.data.len()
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
    use crate::pgs::{
        CompositionObject, DisplaySet, ObjectDefinitionSegment, PaletteDefinitionSegment,
        PresentationCompositionSegment, decode_rle_to_rgba_bytes,
    };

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
        let mut parser = PgsParser::new();
        parser.push_display_set(IndexedDisplaySet {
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
            objects: vec![IndexedObjectSegment::from_owned(ObjectDefinitionSegment {
                id: 1,
                version: 0,
                sequence_flag: 0xC0,
                data_length: 1,
                width: 5000,
                height: 5000,
                data: vec![1],
            })],
            windows: Vec::new(),
        });

        let frame = parser.render_at_index(0).expect("frame should exist");

        assert_eq!(frame.composition_count(), 0);
    }

    fn object_segment(
        id: u16,
        sequence_flag: u8,
        data_length: u32,
        data: Vec<u8>,
    ) -> IndexedObjectSegment {
        IndexedObjectSegment::from_owned(ObjectDefinitionSegment {
            id,
            version: 0,
            sequence_flag,
            data_length,
            width: 4096,
            height: 4096,
            data,
        })
    }

    fn display_set_showing(
        object_id: u16,
        objects: Vec<IndexedObjectSegment>,
    ) -> IndexedDisplaySet {
        IndexedDisplaySet {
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

    fn parser_with(display_sets: Vec<IndexedDisplaySet>) -> PgsParser {
        let mut parser = PgsParser::new();
        for ds in display_sets {
            parser.push_display_set(ds);
        }
        parser
    }

    #[test]
    fn object_assembles_only_after_declared_payload_arrives() {
        let mut context = RenderContext::new();
        let first = object_segment(1, 0x80, 4 + 3, vec![1]);
        let ds0 = display_set_showing(1, vec![first]);
        context.apply_display_set(0, &ds0, &[]);
        assert!(!context.objects.contains_key(&1));

        // Empty continuations are tracked without reassembling.
        let empty = object_segment(1, 0x00, 0, Vec::new());
        let ds1 = display_set_showing(1, vec![empty.clone(), empty]);
        context.apply_display_set(1, &ds1, &[]);
        assert!(!context.objects.contains_key(&1));
        assert_eq!(context.object_parts[&1].received(), 1);

        let last = object_segment(1, 0x40, 0, vec![2, 3]);
        let ds2 = display_set_showing(1, vec![last]);
        context.apply_display_set(2, &ds2, &[]);
        assert!(!context.object_parts.contains_key(&1));
        assert_eq!(context.objects[&1].data_slice(&[], &[]), &[1, 2, 3]);
    }

    #[test]
    fn object_fragments_are_capped() {
        let mut context = RenderContext::new();
        let first = object_segment(1, 0x80, 4 + 3, vec![1]);
        let empty = object_segment(1, 0x00, 0, Vec::new());
        let mut objects = vec![first];
        objects.extend(std::iter::repeat_n(empty, MAX_OBJECT_FRAGMENTS));
        let ds = display_set_showing(1, objects);
        context.apply_display_set(0, &ds, &[]);

        assert!(!context.object_parts.contains_key(&1));
        assert!(!context.objects.contains_key(&1));
    }

    #[test]
    fn object_with_excess_data_is_dropped() {
        let mut context = RenderContext::new();
        let first = object_segment(1, 0x80, 4 + 2, vec![1]);
        let extra = object_segment(1, 0x40, 0, vec![2, 3]);
        let ds = display_set_showing(1, vec![first, extra]);
        context.apply_display_set(0, &ds, &[]);

        assert!(!context.object_parts.contains_key(&1));
        assert!(!context.objects.contains_key(&1));
    }

    #[test]
    fn indexed_cache_stays_within_byte_budget() {
        // Five 16 MiB objects in one epoch, each reused by a palette-only cue so
        // every object actually enters `indexed_cache` and exercises budget eviction.
        let mut display_sets = Vec::new();
        for id in 1..=5u16 {
            display_sets.push(display_set_showing(
                id,
                vec![object_segment(id, 0xC0, 4 + 1, vec![0])],
            ));
            let mut palette_only = display_set_showing(id, Vec::new());
            if let Some(comp) = palette_only.composition.as_mut() {
                comp.palette_update_flag = 0x80;
            }
            display_sets.push(palette_only);
        }
        let mut parser = parser_with(display_sets);

        for index in 0..10 {
            let frame = parser.render_at_index(index).expect("frame");
            assert_eq!(frame.composition_count(), 1);
            assert!(parser.indexed_cache_bytes <= MAX_INDEXED_CACHE_BYTES);
            let actual: usize = parser.indexed_cache.values().map(|b| b.indexed.len()).sum();
            assert_eq!(actual, parser.indexed_cache_bytes);
        }
        assert!(parser.indexed_cache_bytes > 0);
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

    fn write_pgs_seg(out: &mut Vec<u8>, pts: u32, seg_type: u8, payload: &[u8]) {
        out.extend_from_slice(&0x5047u16.to_be_bytes());
        out.extend_from_slice(&pts.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.push(seg_type);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
    }

    fn build_end_only_display_set(pts: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_pgs_seg(&mut bytes, pts, 0x80, &[]);
        bytes
    }

    fn build_pcs_payload(w: u16, h: u16, state: u8, palette_update: u8, obj_id: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&w.to_be_bytes());
        p.extend_from_slice(&h.to_be_bytes());
        p.push(0x10);
        p.extend_from_slice(&0u16.to_be_bytes());
        p.push(state);
        p.push(palette_update);
        p.push(0); // palette_id
        p.push(1); // object count
        p.extend_from_slice(&obj_id.to_be_bytes());
        p.push(0);
        p.push(0);
        p.extend_from_slice(&10u16.to_be_bytes());
        p.extend_from_slice(&20u16.to_be_bytes());
        p
    }

    fn build_pds_payload(alpha: u8) -> Vec<u8> {
        vec![
            0, 0, // palette id 0, version 0
            0, 16, 128, 128, 0, // entry 0: non-zero RGB, alpha 0
            1, 235, 128, 128, alpha, // entry 1: white with variable alpha
            2, 81, 90, 240, alpha, // entry 2: color
        ]
    }

    fn build_multi_segment_cue(pts: u32, w: u16, h: u16, rle: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_pgs_seg(
            &mut out,
            pts,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0, 1),
        );
        write_pgs_seg(&mut out, pts, 0x14, &build_pds_payload(255));
        let total_len = (4 + rle.len()) as u32;
        let split = rle.len() / 2;
        let mut first = Vec::new();
        first.extend_from_slice(&1u16.to_be_bytes());
        first.push(0);
        first.push(0x80); // first
        first.push(((total_len >> 16) & 0xff) as u8);
        first.push(((total_len >> 8) & 0xff) as u8);
        first.push((total_len & 0xff) as u8);
        first.extend_from_slice(&w.to_be_bytes());
        first.extend_from_slice(&h.to_be_bytes());
        first.extend_from_slice(&rle[..split]);
        write_pgs_seg(&mut out, pts, 0x15, &first);

        let mut last = Vec::new();
        last.extend_from_slice(&1u16.to_be_bytes());
        last.push(0);
        last.push(0x40); // last
        last.extend_from_slice(&rle[split..]);
        write_pgs_seg(&mut out, pts, 0x15, &last);

        write_pgs_seg(&mut out, pts, 0x80, &[]);
        out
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
            let make_ds = || IndexedDisplaySet {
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
                objects: vec![IndexedObjectSegment::from_owned(ObjectDefinitionSegment {
                    id: 1,
                    version: 0,
                    sequence_flag: 0xC0,
                    data_length: (4 + rle.len()) as u32,
                    width: w as u16,
                    height: h as u16,
                    data: rle.clone(),
                })],
                windows: Vec::new(),
            };

            let mut parser_direct = parser_with(vec![make_ds()]);
            let cropped_direct = parser_direct
                .render_cropped_at_index(0)
                .expect("direct cropped frame");
            assert_eq!(parser_direct.last_render_issue(), "", "{label}");

            // Include a palette-update cue reusing object 1 so render_at_index(0)
            // populates `indexed_cache`, ensuring render_cropped_at_index(0) tests the cache path.
            let mut palette_followup = make_ds();
            palette_followup.pts = 180_000;
            palette_followup.objects.clear();
            if let Some(comp) = palette_followup.composition.as_mut() {
                comp.composition_state = 0x00;
                comp.palette_update_flag = 0x80;
            }
            let mut parser_full = parser_with(vec![make_ds(), palette_followup]);
            let full = parser_full.render_at_index(0).expect("full frame");
            assert!(parser_full.indexed_cache_bytes > 0, "{label}: cache populated");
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

        let ds = IndexedDisplaySet {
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
            objects: vec![IndexedObjectSegment::from_owned(ObjectDefinitionSegment {
                id: 1,
                version: 0,
                sequence_flag: 0xC0,
                data_length: (4 + rle.len()) as u32,
                width: w as u16,
                height: h as u16,
                data: rle,
            })],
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

    #[test]
    fn feed_incremental_matches_parse_across_1byte_1kb_and_random_chunks() {
        // Build a stream with leading junk + 3 multi-segment cues
        let mut rle = Vec::new();
        for row in 0..8u8 {
            rle.push(1);
            rle.extend_from_slice(&[0x00, 0x84, 2]); // 4 pixels of color 2
            rle.extend_from_slice(&[0x00, 0x03]); // 3 transparent pixels
            if row % 2 == 0 {
                rle.extend_from_slice(&[0x00, 0x00]); // EOL
            }
        }
        let mut stream = Vec::new();
        stream.extend_from_slice(b"JUNK_PREFIX_P"); // ends with 'P' right before 'PG'
        stream.extend_from_slice(&build_multi_segment_cue(90_000, 8, 8, &rle));
        stream.extend_from_slice(&build_multi_segment_cue(180_000, 8, 8, &rle));
        stream.extend_from_slice(&build_multi_segment_cue(270_000, 8, 8, &rle));

        let mut ref_parser = PgsParser::new();
        assert_eq!(ref_parser.parse(&stream), 3);
        assert_eq!(ref_parser.screen_width(), 1920);
        assert_eq!(ref_parser.screen_height(), 1080);
        let ref_rgba: Vec<Vec<u8>> = (0..3)
            .map(|i| {
                ref_parser.render_at_index(i).unwrap().compositions[0]
                    .rgba
                    .clone()
            })
            .collect();

        // 1-byte chunks, 7-byte chunks, 1024-byte chunks, and pseudo-random chunks
        for mode in [1usize, 7, 1024, 0] {
            let mut p = PgsParser::new();
            let mut off = 0usize;
            let mut state = 0x1234_5678u32;
            while off < stream.len() {
                let step = if mode == 0 {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    1 + (state as usize % 37)
                } else {
                    mode
                };
                let end = (off + step).min(stream.len());
                p.feed(&stream[off..end]);
                off = end;
            }
            assert_eq!(p.finish_feed(), 3, "mode={mode}");
            assert_eq!(p.screen_width(), 1920);
            assert_eq!(p.screen_height(), 1080);
            assert_eq!(p.get_timestamps(), ref_parser.get_timestamps());
            for i in 0..3 {
                let got = &p.render_at_index(i).unwrap().compositions[0].rgba;
                assert_eq!(got, &ref_rgba[i], "pixel mismatch mode={mode} cue={i}");
            }
        }
    }

    #[test]
    fn screen_size_cache_resets_cleanly() {
        let mut p = PgsParser::new();
        assert_eq!(p.screen_width(), 0);
        assert_eq!(p.screen_height(), 0);

        let stream = build_multi_segment_cue(90_000, 4, 2, &[1, 1, 1, 1, 1, 1, 1, 1]);
        assert_eq!(p.parse(&stream), 1);
        assert_eq!(p.screen_width(), 1920);
        assert_eq!(p.screen_height(), 1080);

        p.reset();
        assert_eq!(p.screen_width(), 0);
        assert_eq!(p.screen_height(), 0);
    }

    #[test]
    fn fade_epoch_and_backward_scrub_preserve_pixels_and_cache() {
        let rle = vec![1, 2, 0x00, 0x02, 1, 2, 0x00, 0x02]; // 4x2 = 8 pixels
        let mut stream = Vec::new();

        // Cue 0: EpochStart with single-segment ODS
        write_pgs_seg(
            &mut stream,
            90_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0, 1),
        );
        write_pgs_seg(&mut stream, 90_000, 0x14, &build_pds_payload(50));
        let mut ods = Vec::new();
        ods.extend_from_slice(&1u16.to_be_bytes());
        ods.push(0);
        ods.push(0xC0);
        let dl = (4 + rle.len()) as u32;
        ods.push(((dl >> 16) & 0xff) as u8);
        ods.push(((dl >> 8) & 0xff) as u8);
        ods.push((dl & 0xff) as u8);
        ods.extend_from_slice(&4u16.to_be_bytes());
        ods.extend_from_slice(&2u16.to_be_bytes());
        ods.extend_from_slice(&rle);
        write_pgs_seg(&mut stream, 90_000, 0x15, &ods);
        write_pgs_seg(&mut stream, 90_000, 0x80, &[]);

        // Cues 1..=5: Normal palette-only fade updates
        for i in 1..=5u8 {
            let pts = 90_000 + (i as u32) * 3750;
            write_pgs_seg(
                &mut stream,
                pts,
                0x16,
                &build_pcs_payload(1920, 1080, 0x00, 0x80, 1),
            );
            write_pgs_seg(&mut stream, pts, 0x14, &build_pds_payload(50 + i * 40));
            write_pgs_seg(&mut stream, pts, 0x80, &[]);
        }

        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&stream), 6);

        let mut forward_frames = Vec::new();
        for i in 0..6 {
            let frame = parser.render_at_index(i).expect("forward frame");
            let rgba = frame.compositions[0].rgba.clone();
            assert_eq!(rgba[3], 50 + (i as u8) * 40);
            forward_frames.push(rgba);
        }
        assert!(
            parser.indexed_cache_bytes > 0,
            "fade epoch should populate indexed_cache"
        );

        // Backward scrub within same epoch must preserve indexed_cache and match pixels exactly!
        let cached_bytes_before = parser.indexed_cache_bytes;
        for i in (0..6).rev() {
            let frame = parser.render_at_index(i).expect("backward frame");
            assert_eq!(frame.compositions[0].rgba, forward_frames[i]);
            assert_eq!(parser.indexed_cache_bytes, cached_bytes_before);
        }
    }

    #[test]
    fn decode_rle_to_rgba_bytes_matches_two_pass_including_truncated_tail() {
        let mut palette = vec![0u32; 256];
        palette[0] = u32::from_le_bytes([16, 16, 16, 0]); // non-zero transparent RGB
        palette[1] = u32::from_le_bytes([235, 235, 235, 255]);
        palette[2] = u32::from_le_bytes([40, 120, 200, 180]);

        // Only encodes 7 pixels for a 12-pixel buffer so trailing 5 pixels test tail fill
        let rle = [1u8, 0x00, 0x02, 0x00, 0x83, 2, 0x00, 0x00, 1];
        let mut indexed = vec![0u8; 12];
        decode_rle_to_indexed(&rle, &mut indexed);
        let mut expected = vec![0u8; 12 * 4];
        apply_palette_rgba_bytes(&indexed, &palette, &mut expected);

        let mut direct_zeroed = vec![0u8; 12 * 4];
        decode_rle_to_rgba_bytes_inner(&rle, &palette, &mut direct_zeroed, true);
        assert_eq!(direct_zeroed, expected);

        // Also check public decode_rle_to_rgba_bytes on exact-length RLE
        let rle_full = [1u8, 0x00, 0x02, 0x00, 0x83, 2, 0x00, 0x40, 0x06];
        let mut indexed_full = vec![0u8; 12];
        decode_rle_to_indexed(&rle_full, &mut indexed_full);
        let mut expected_full = vec![0u8; 12 * 4];
        apply_palette_rgba_bytes(&indexed_full, &palette, &mut expected_full);

        let mut direct_full = vec![0xAAu8; 12 * 4];
        decode_rle_to_rgba_bytes(&rle_full, &palette, &mut direct_full);
        assert_eq!(direct_full, expected_full);
    }

    fn build_single_seg_ods_payload(
        obj_id: u16,
        version: u8,
        w: u16,
        h: u16,
        rle: &[u8],
    ) -> Vec<u8> {
        let mut ods = Vec::new();
        ods.extend_from_slice(&obj_id.to_be_bytes());
        ods.push(version);
        ods.push(0xC0);
        let dl = (4 + rle.len()) as u32;
        ods.push(((dl >> 16) & 0xff) as u8);
        ods.push(((dl >> 8) & 0xff) as u8);
        ods.push((dl & 0xff) as u8);
        ods.extend_from_slice(&w.to_be_bytes());
        ods.extend_from_slice(&h.to_be_bytes());
        ods.extend_from_slice(rle);
        ods
    }

    #[test]
    fn streaming_feed_render_before_palette_update_arrives_is_bit_exact() {
        let rle = vec![1, 2, 0x00, 0x02, 2, 1, 0x00, 0x02]; // 4x2

        // Cue 0: EpochStart defining object 1 with alpha=60
        let mut cue0 = Vec::new();
        write_pgs_seg(
            &mut cue0,
            90_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0x00, 1),
        );
        write_pgs_seg(&mut cue0, 90_000, 0x14, &build_pds_payload(60));
        write_pgs_seg(
            &mut cue0,
            90_000,
            0x15,
            &build_single_seg_ods_payload(1, 0, 4, 2, &rle),
        );
        write_pgs_seg(&mut cue0, 90_000, 0x80, &[]);

        // Cue 1: Normal palette-only update (alpha=220) arriving LATER via feed()
        let mut cue1 = Vec::new();
        write_pgs_seg(
            &mut cue1,
            180_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x00, 0x80, 1),
        );
        write_pgs_seg(&mut cue1, 180_000, 0x14, &build_pds_payload(220));
        write_pgs_seg(&mut cue1, 180_000, 0x80, &[]);

        // Cue 2: Normal update without palette_update_flag (0x00) still reusing obj 1 with alpha=140
        let mut cue2 = Vec::new();
        write_pgs_seg(
            &mut cue2,
            270_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x00, 0x00, 1),
        );
        write_pgs_seg(&mut cue2, 270_000, 0x14, &build_pds_payload(140));
        write_pgs_seg(&mut cue2, 270_000, 0x80, &[]);

        // Reference batch parse
        let combined = [cue0.as_slice(), cue1.as_slice(), cue2.as_slice()].concat();
        let mut batch = PgsParser::new();
        assert_eq!(batch.parse(&combined), 3);
        let ref0 = batch.render_at_index(0).unwrap().compositions[0]
            .rgba
            .clone();
        let ref1 = batch.render_at_index(1).unwrap().compositions[0]
            .rgba
            .clone();
        let ref2 = batch.render_at_index(2).unwrap().compositions[0]
            .rgba
            .clone();

        // Progressive streaming: feed(cue 0) -> render(0) BEFORE cue 1 arrives!
        let mut stream = PgsParser::new();
        assert_eq!(stream.feed(&cue0), 1);
        let s0_early = stream.render_at_index(0).unwrap().compositions[0]
            .rgba
            .clone();
        assert_eq!(s0_early, ref0);
        // Cue 0 went 1-pass since cue 1 had not arrived yet
        assert_eq!(stream.indexed_cache_bytes, 0);

        // Now cue 1 (palette-only) arrives and is rendered
        assert_eq!(stream.feed(&cue1), 1);
        let s1 = stream.render_at_index(1).unwrap().compositions[0]
            .rgba
            .clone();
        assert_eq!(s1, ref1);
        assert!(stream.indexed_cache_bytes > 0);

        // Seeking back to cue 0 after cue 1 populated indexed_cache must still match ref0 bit-for-bit
        let s0_back = stream.render_at_index(0).unwrap().compositions[0]
            .rgba
            .clone();
        assert_eq!(s0_back, ref0);

        // Now cue 2 (Normal, palette_update_flag=0x00) arrives and reuses cue 0's object
        assert_eq!(stream.feed(&cue2), 1);
        let s2 = stream.render_at_index(2).unwrap().compositions[0]
            .rgba
            .clone();
        assert_eq!(s2, ref2);
    }

    #[test]
    fn ods_range_lifecycle_parse_feed_clear_cache_reset_and_three_part_ods() {
        let rle = vec![1, 2, 1, 2, 2, 1, 2, 1]; // 4x2

        // Build a 3-fragment ODS (0x80 first, 0x00 middle, 0x40 last)
        let mut cue_3part = Vec::new();
        write_pgs_seg(
            &mut cue_3part,
            90_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0, 1),
        );
        write_pgs_seg(&mut cue_3part, 90_000, 0x14, &build_pds_payload(255));
        let total_len = (4 + rle.len()) as u32;
        let mut frag1 = Vec::new();
        frag1.extend_from_slice(&1u16.to_be_bytes());
        frag1.push(0);
        frag1.push(0x80);
        frag1.push(((total_len >> 16) & 0xff) as u8);
        frag1.push(((total_len >> 8) & 0xff) as u8);
        frag1.push((total_len & 0xff) as u8);
        frag1.extend_from_slice(&4u16.to_be_bytes());
        frag1.extend_from_slice(&2u16.to_be_bytes());
        frag1.extend_from_slice(&rle[0..3]);
        write_pgs_seg(&mut cue_3part, 90_000, 0x15, &frag1);

        let mut frag2 = Vec::new();
        frag2.extend_from_slice(&1u16.to_be_bytes());
        frag2.push(0);
        frag2.push(0x00);
        frag2.extend_from_slice(&rle[3..6]);
        write_pgs_seg(&mut cue_3part, 90_000, 0x15, &frag2);

        let mut frag3 = Vec::new();
        frag3.extend_from_slice(&1u16.to_be_bytes());
        frag3.push(0);
        frag3.push(0x40);
        frag3.extend_from_slice(&rle[6..8]);
        write_pgs_seg(&mut cue_3part, 90_000, 0x15, &frag3);
        write_pgs_seg(&mut cue_3part, 90_000, 0x80, &[]);

        // Single-segment cue appended later via feed() after parse_owned()
        let mut cue_single = Vec::new();
        write_pgs_seg(
            &mut cue_single,
            180_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0, 1),
        );
        write_pgs_seg(&mut cue_single, 180_000, 0x14, &build_pds_payload(180));
        write_pgs_seg(
            &mut cue_single,
            180_000,
            0x15,
            &build_single_seg_ods_payload(1, 0, 4, 2, &rle),
        );
        write_pgs_seg(&mut cue_single, 180_000, 0x80, &[]);

        // Append truncated trailing garbage to verify no OOB panic on parse_owned
        let mut with_trunc = cue_3part.clone();
        with_trunc.extend_from_slice(&cue_single[..20]);

        let mut parser = PgsParser::new();
        assert_eq!(parser.parse_owned(with_trunc), 1);
        let f0 = parser.render_at_index(0).unwrap().compositions[0]
            .rgba
            .clone();
        assert_eq!(f0.len(), 4 * 2 * 4);

        // Mix feed() after parse_owned() — existing OdsData::Range entries must remain valid!
        assert_eq!(parser.feed(&cue_single), 1);
        assert_eq!(parser.count(), 2);
        let f1 = parser.render_at_index(1).unwrap().compositions[0]
            .rgba
            .clone();
        assert_eq!(f1[3], 180);

        // clear_cache() must preserve owned_buffer so re-rendering cue 0 succeeds identically
        parser.clear_cache();
        assert_eq!(parser.render_at_index(0).unwrap().compositions[0].rgba, f0);
        assert_eq!(parser.render_at_index(1).unwrap().compositions[0].rgba, f1);

        // reset() clears everything cleanly and subsequent out-of-range renders fail safely
        parser.reset();
        assert_eq!(parser.count(), 0);
        assert!(parser.owned_buffer.is_empty());
        assert!(parser.render_at_index(0).is_none());
    }

    #[test]
    fn backward_seek_across_epochs_and_redefined_object_never_serves_stale_pixels() {
        let rle_a = vec![1; 4 * 2]; // 4x2 color 1
        let rle_b = vec![2; 6 * 3]; // 6x3 color 2 (SAME id=1, SAME version=0, NEW dimensions!)
        let rle_c = vec![1, 2, 1, 2, 1, 2, 1, 2]; // 4x2 alternating (id=1, version=1)

        let mut stream = Vec::new();
        // Epoch 0, Cue 0: id=1, v=0, 4x2 (color 1)
        write_pgs_seg(
            &mut stream,
            90_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0x00, 1),
        );
        write_pgs_seg(&mut stream, 90_000, 0x14, &build_pds_payload(255));
        write_pgs_seg(
            &mut stream,
            90_000,
            0x15,
            &build_single_seg_ods_payload(1, 0, 4, 2, &rle_a),
        );
        write_pgs_seg(&mut stream, 90_000, 0x80, &[]);

        // Epoch 0, Cue 1: palette-only fade on Cue 0's object (caches (0, 1, 0))
        write_pgs_seg(
            &mut stream,
            120_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x00, 0x80, 1),
        );
        write_pgs_seg(&mut stream, 120_000, 0x14, &build_pds_payload(200));
        write_pgs_seg(&mut stream, 120_000, 0x80, &[]);

        // Epoch 0, Cue 2: SAME epoch, redefines id=1 with SAME version=0 but 6x3 & color 2!
        write_pgs_seg(
            &mut stream,
            150_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x00, 0x00, 1),
        );
        write_pgs_seg(&mut stream, 150_000, 0x14, &build_pds_payload(255));
        write_pgs_seg(
            &mut stream,
            150_000,
            0x15,
            &build_single_seg_ods_payload(1, 0, 6, 3, &rle_b),
        );
        write_pgs_seg(&mut stream, 150_000, 0x80, &[]);

        // Epoch 0, Cue 3: palette-only fade on Cue 2's 6x3 object (caches (2, 1, 0))
        write_pgs_seg(
            &mut stream,
            180_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x00, 0x80, 1),
        );
        write_pgs_seg(&mut stream, 180_000, 0x14, &build_pds_payload(150));
        write_pgs_seg(&mut stream, 180_000, 0x80, &[]);

        // Epoch 1, Cue 4: new EpochStart with id=1, v=1, 4x2 alternating
        write_pgs_seg(
            &mut stream,
            270_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0x00, 1),
        );
        write_pgs_seg(&mut stream, 270_000, 0x14, &build_pds_payload(255));
        write_pgs_seg(
            &mut stream,
            270_000,
            0x15,
            &build_single_seg_ods_payload(1, 1, 4, 2, &rle_c),
        );
        write_pgs_seg(&mut stream, 270_000, 0x80, &[]);

        // Reference: fresh parser per cue
        let mut refs = Vec::new();
        for i in 0..5 {
            let mut fresh = PgsParser::new();
            assert_eq!(fresh.parse(&stream), 5);
            let f = fresh.render_at_index(i).unwrap();
            let c = &f.compositions[0];
            refs.push((c.width, c.height, c.rgba.clone()));
        }

        // Now scrub forward, backward across epochs, and ping-pong inside Epoch 0
        let mut p = PgsParser::new();
        assert_eq!(p.parse(&stream), 5);
        for &idx in &[0, 1, 2, 3, 4, 3, 2, 1, 0, 2, 0, 4, 1, 3, 0] {
            let f = p.render_at_index(idx).unwrap();
            let c = &f.compositions[0];
            assert_eq!(
                (c.width, c.height, c.rgba.as_slice()),
                (refs[idx].0, refs[idx].1, refs[idx].2.as_slice()),
                "mismatch at seek index {idx}"
            );
        }
    }

    #[test]
    fn single_display_set_incomplete_first_then_valid_complete_ods_renders_complete() {
        let mut stream = Vec::new();
        write_pgs_seg(
            &mut stream,
            90_000,
            0x16,
            &build_pcs_payload(1920, 1080, 0x80, 0x00, 1),
        );
        write_pgs_seg(&mut stream, 90_000, 0x14, &build_pds_payload(255));
        // Incomplete 0x80 fragment for obj 1
        let mut incomplete = Vec::new();
        incomplete.extend_from_slice(&1u16.to_be_bytes());
        incomplete.push(0);
        incomplete.push(0x80);
        incomplete.extend_from_slice(&[0x00, 0x00, 0x20]); // expects 28 payload bytes
        incomplete.extend_from_slice(&4u16.to_be_bytes());
        incomplete.extend_from_slice(&2u16.to_be_bytes());
        incomplete.extend_from_slice(&[1, 1]);
        write_pgs_seg(&mut stream, 90_000, 0x15, &incomplete);
        // Followed in the SAME DisplaySet by a valid complete 0xC0 segment for obj 1
        write_pgs_seg(
            &mut stream,
            90_000,
            0x15,
            &build_single_seg_ods_payload(1, 1, 4, 2, &[1; 8]),
        );
        write_pgs_seg(&mut stream, 90_000, 0x80, &[]);

        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&stream), 1);
        let frame = parser.render_at_index(0).expect("frame");
        assert_eq!(frame.composition_count(), 1);
        assert_eq!(frame.compositions[0].rgba.len(), 4 * 2 * 4);
    }
}
