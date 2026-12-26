//! High-level DVB subtitle parser API (PGS-like surface) with lazy cue indexing
//! and epoch-based on-demand replay.

use std::collections::HashMap;

use super::context::{
    DvbComposition, DvbContext, DvbFrame, MAX_FRAME_COMPOSITIONS, MAX_FRAME_PIXELS,
};
use super::pes::{normalize_es_payload, scan_timed_stream_spans};
use super::segment::{
    DISPLAY_DEFINITION, DisplayDefinition, END_OF_DISPLAY_SET, PAGE_COMPOSITION,
    PAGE_STATE_ACQUISITION, PAGE_STATE_MODE_CHANGE, REGION_COMPOSITION, STUFFING, Segment,
};
use super::{DEFAULT_SCREEN_HEIGHT, DEFAULT_SCREEN_WIDTH, MAX_DVB_BITMAP_PIXELS};
use crate::utils::binary_search_timestamp;

const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct PayloadSpan {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy)]
struct CueIndex {
    pts_ms: u32,
    timeout_ms: u32,
    page_state: u8,
    composition_count: u32,
    payload_start: u32,
    payload_end: u32,
    resets_epoch: bool,
    /// 0 = None, otherwise `1 + idx` into `DvbParser::display_definitions`
    /// representing the active DDS immediately BEFORE this cue begins.
    initial_dds_idx: u32,
}

struct IndexPage {
    timeout_seconds: u8,
    state: u8,
    region_ids: Vec<u8>,
}

/// Lightweight header-only state tracked during `parse()` / `feed()` so we can
/// index cue timing, display dimensions, composition counts, and epoch reset
/// boundaries without decoding any RLE bitmaps or allocating region planes.
struct IndexState {
    region_pixels: HashMap<u8, usize>,
    total_region_pixels: usize,
    page: Option<IndexPage>,
    display_definition: Option<DisplayDefinition>,
    /// 0 = None, otherwise `1 + idx` into `DvbParser::display_definitions`.
    display_definition_idx: u32,
    pending_payload_start: usize,
    pending_resets_epoch: bool,
    pending_initial_dds_idx: u32,
}

impl IndexState {
    fn new() -> Self {
        Self {
            region_pixels: HashMap::new(),
            total_region_pixels: 0,
            page: None,
            display_definition: None,
            display_definition_idx: 0,
            pending_payload_start: 0,
            pending_resets_epoch: false,
            pending_initial_dds_idx: 0,
        }
    }

    fn reset(&mut self) {
        self.region_pixels = HashMap::new();
        self.total_region_pixels = 0;
        self.page = None;
        self.display_definition = None;
        self.display_definition_idx = 0;
        self.pending_payload_start = 0;
        self.pending_resets_epoch = false;
        self.pending_initial_dds_idx = 0;
    }

    fn screen_size(&self) -> (u16, u16) {
        self.display_definition
            .as_ref()
            .map(|dds| (dds.width, dds.height))
            .unwrap_or((DEFAULT_SCREEN_WIDTH, DEFAULT_SCREEN_HEIGHT))
    }

    fn scan_payload_headers(
        &mut self,
        payload: &[u8],
        display_definitions: &mut Vec<DisplayDefinition>,
    ) -> bool {
        let data = normalize_es_payload(payload);
        let mut offset = 0usize;
        let mut saw_eds = false;

        while offset < data.len() {
            if data[offset] == STUFFING {
                break;
            }

            let Some((segment, consumed)) = Segment::parse(&data[offset..]) else {
                break;
            };
            offset += consumed;

            match segment.segment_type {
                PAGE_COMPOSITION => {
                    if segment.data.len() >= 2 {
                        let timeout_seconds = segment.data[0];
                        let state = (segment.data[1] >> 2) & 0x03;
                        if matches!(state, PAGE_STATE_ACQUISITION | PAGE_STATE_MODE_CHANGE) {
                            self.region_pixels.clear();
                            self.total_region_pixels = 0;
                            self.pending_resets_epoch = true;
                        }
                        let mut region_ids = self
                            .page
                            .take()
                            .map(|mut p| {
                                p.region_ids.clear();
                                p.region_ids
                            })
                            .unwrap_or_default();
                        let mut pos = 2usize;
                        while pos + 6 <= segment.data.len() {
                            region_ids.push(segment.data[pos]);
                            pos += 6;
                        }
                        self.page = Some(IndexPage {
                            timeout_seconds,
                            state,
                            region_ids,
                        });
                    }
                }
                REGION_COMPOSITION => {
                    if segment.data.len() >= 10 {
                        let region_id = segment.data[0];
                        let width = u16::from_be_bytes([segment.data[2], segment.data[3]]);
                        let height = u16::from_be_bytes([segment.data[4], segment.data[5]]);
                        let pixels_needed = (width as usize).saturating_mul(height as usize);
                        if pixels_needed > 0 && pixels_needed <= MAX_DVB_BITMAP_PIXELS {
                            let old_pixels =
                                self.region_pixels.get(&region_id).copied().unwrap_or(0);
                            let other_pixels = self.total_region_pixels - old_pixels;
                            if other_pixels + pixels_needed <= MAX_DVB_BITMAP_PIXELS {
                                self.region_pixels.insert(region_id, pixels_needed);
                                self.total_region_pixels = other_pixels + pixels_needed;
                            }
                        }
                    }
                }
                DISPLAY_DEFINITION => {
                    if let Some(dds) = DisplayDefinition::parse(segment.data) {
                        if self.display_definition.as_ref() != Some(&dds) {
                            display_definitions.push(dds.clone());
                            self.display_definition_idx = display_definitions.len() as u32;
                            self.display_definition = Some(dds);
                        }
                    }
                }
                END_OF_DISPLAY_SET => {
                    saw_eds = true;
                    break;
                }
                _ => {}
            }
        }

        saw_eds
    }

    fn compute_composition_count(&self) -> u32 {
        let Some(page) = self.page.as_ref() else {
            return 0;
        };
        if page.region_ids.is_empty() {
            return 0;
        }
        let mut count = 0u32;
        let mut total_pixels = 0usize;
        for &region_id in &page.region_ids {
            if count as usize >= MAX_FRAME_COMPOSITIONS {
                break;
            }
            let Some(&pixel_count) = self.region_pixels.get(&region_id) else {
                continue;
            };
            if pixel_count == 0 {
                continue;
            }
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_FRAME_PIXELS => total,
                _ => break,
            };
            count += 1;
        }
        count
    }
}

/// DVB subtitle parser and renderer.
pub struct DvbParser {
    /// Raw DVB payload bytes backing all indexed cues.
    storage: Vec<u8>,
    /// Byte slices into `storage`, one per ingested timed payload.
    payloads: Vec<PayloadSpan>,
    /// Deduplicated Display Definition Segments seen during indexing.
    display_definitions: Vec<DisplayDefinition>,
    /// Compact per-cue metadata indexed without decoding RLE bitmaps.
    cues: Vec<CueIndex>,
    timestamps_ms: Vec<u32>,
    pending: Vec<u8>,
    index_state: IndexState,
    /// On-demand rendering context cached for the active epoch.
    cached_context: Option<DvbContext>,
    cached_context_index: Option<usize>,
    last_boundary_index: Option<usize>,
    last_render_issue: Option<String>,
    screen_width: u16,
    screen_height: u16,
}

impl DvbParser {
    pub fn new() -> Self {
        Self {
            storage: Vec::new(),
            payloads: Vec::new(),
            display_definitions: Vec::new(),
            cues: Vec::new(),
            timestamps_ms: Vec::new(),
            pending: Vec::new(),
            index_state: IndexState::new(),
            cached_context: None,
            cached_context_index: None,
            last_boundary_index: None,
            last_render_issue: None,
            screen_width: DEFAULT_SCREEN_WIDTH,
            screen_height: DEFAULT_SCREEN_HEIGHT,
        }
    }

    pub fn reset(&mut self) {
        self.storage = Vec::new();
        self.payloads = Vec::new();
        self.display_definitions = Vec::new();
        self.cues = Vec::new();
        self.timestamps_ms = Vec::new();
        self.pending = Vec::new();
        self.index_state.reset();
        self.cached_context = None;
        self.cached_context_index = None;
        self.last_boundary_index = None;
        self.last_render_issue = None;
        self.screen_width = DEFAULT_SCREEN_WIDTH;
        self.screen_height = DEFAULT_SCREEN_HEIGHT;
    }

    /// Parse a complete DVB dump (`"DV"` framed and/or MPEG PES).
    pub fn parse(&mut self, data: &[u8]) -> usize {
        self.reset();
        let (spans, _) = scan_timed_stream_spans(data, false);
        let total_payload_bytes: usize = spans.iter().map(|s| s.end - s.start).sum();
        self.storage.reserve(total_payload_bytes);
        self.payloads.reserve(spans.len());
        self.cues.reserve(spans.len());
        self.timestamps_ms.reserve(spans.len());

        for span in spans {
            let start = self.storage.len();
            self.storage.extend_from_slice(&data[span.start..span.end]);
            let end = self.storage.len();
            self.index_payload_span(span.pts_ms, start, end);
        }

        self.cues.len()
    }

    /// Parse a complete DVB dump taking ownership of `data` so zero payload
    /// copies are allocated (used by the WASM binding).
    pub fn parse_owned(&mut self, data: Vec<u8>) -> usize {
        self.reset();
        let (spans, _) = scan_timed_stream_spans(&data, false);
        if spans.is_empty() {
            return 0;
        }
        self.storage = data;
        self.payloads.reserve(spans.len());
        self.cues.reserve(spans.len());
        self.timestamps_ms.reserve(spans.len());

        for span in spans {
            self.index_payload_span(span.pts_ms, span.start, span.end);
        }

        self.cues.len()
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
        let before = self.cues.len();
        let (spans, consumed) = scan_timed_stream_spans(&self.pending, true);
        if !spans.is_empty() {
            let added_bytes: usize = spans.iter().map(|s| s.end - s.start).sum();
            self.storage.reserve(added_bytes);
            for span in spans {
                let start = self.storage.len();
                self.storage
                    .extend_from_slice(&self.pending[span.start..span.end]);
                let end = self.storage.len();
                self.index_payload_span(span.pts_ms, start, end);
            }
        }
        if consumed > 0 {
            self.pending.drain(..consumed);
        }
        self.cues.len() - before
    }

    pub fn finish_feed(&mut self) -> usize {
        if !self.pending.is_empty() {
            let (spans, consumed) = scan_timed_stream_spans(&self.pending, false);
            if !spans.is_empty() {
                let added_bytes: usize = spans.iter().map(|s| s.end - s.start).sum();
                self.storage.reserve(added_bytes);
                for span in spans {
                    let start = self.storage.len();
                    self.storage
                        .extend_from_slice(&self.pending[span.start..span.end]);
                    let end = self.storage.len();
                    self.index_payload_span(span.pts_ms, start, end);
                }
            }
            if consumed > 0 {
                self.pending.drain(..consumed);
            }
            // Leftover incomplete bytes are dropped.
            self.pending.clear();
        }
        self.cues.len()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    fn index_payload_span(&mut self, pts_ms: u32, start: usize, end: usize) {
        self.payloads.push(PayloadSpan { start, end });
        let saw_eds = self
            .index_state
            .scan_payload_headers(&self.storage[start..end], &mut self.display_definitions);
        if !saw_eds {
            return;
        }

        let (screen_width, screen_height) = self.index_state.screen_size();
        let (timeout_ms, page_state) = match self.index_state.page.as_ref() {
            Some(page) => (
                (page.timeout_seconds as u32).saturating_mul(1000),
                page.state,
            ),
            None => (5000, 0),
        };
        let composition_count = self.index_state.compute_composition_count();

        let payload_start = self.index_state.pending_payload_start as u32;
        let payload_end = self.payloads.len() as u32;
        let resets_epoch = self.index_state.pending_resets_epoch;
        let initial_dds_idx = self.index_state.pending_initial_dds_idx;

        self.index_state.pending_payload_start = self.payloads.len();
        self.index_state.pending_resets_epoch = false;
        self.index_state.pending_initial_dds_idx = self.index_state.display_definition_idx;

        self.screen_width = screen_width;
        self.screen_height = screen_height;
        self.timestamps_ms.push(pts_ms);
        self.cues.push(CueIndex {
            pts_ms,
            timeout_ms,
            page_state,
            composition_count,
            payload_start,
            payload_end,
            resets_epoch,
            initial_dds_idx,
        });
    }

    pub fn count(&self) -> usize {
        self.cues.len()
    }

    pub fn screen_width(&self) -> u16 {
        self.screen_width
    }

    pub fn screen_height(&self) -> u16 {
        self.screen_height
    }

    pub fn get_timestamps(&self) -> Vec<f64> {
        self.get_timestamps_from(0)
    }

    /// Get cue start times in milliseconds starting at cue `start`.
    pub fn get_timestamps_from(&self, start: usize) -> Vec<f64> {
        self.timestamps_ms
            .get(start..)
            .unwrap_or_default()
            .iter()
            .map(|&ts| ts as f64)
            .collect()
    }

    pub fn get_end_timestamps(&self) -> Vec<f64> {
        self.get_end_timestamps_from(0)
    }

    /// Get cue end times in milliseconds starting at cue `start`.
    pub fn get_end_timestamps_from(&self, start: usize) -> Vec<f64> {
        (start.min(self.cues.len())..self.cues.len())
            .map(|index| self.get_cue_end_time_ms(index) as f64)
            .collect()
    }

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

        let end_time = self.get_cue_end_time_ms(index);
        if time_ms_u32 >= end_time {
            return -1;
        }

        index as i32
    }

    pub fn get_cue_start_time(&self, index: usize) -> f64 {
        self.timestamps_ms
            .get(index)
            .copied()
            .map_or(-1.0, |ts| ts as f64)
    }

    fn get_cue_end_time_ms(&self, index: usize) -> u32 {
        let Some(cue) = self.cues.get(index) else {
            return 0;
        };

        let timeout_end = cue.pts_ms.saturating_add(cue.timeout_ms);
        if let Some(&next) = self.timestamps_ms.get(index + 1) {
            next.min(timeout_end)
        } else {
            timeout_end
        }
    }

    pub fn get_cue_end_time(&self, index: usize) -> f64 {
        if index >= self.cues.len() {
            return -1.0;
        }
        self.get_cue_end_time_ms(index) as f64
    }

    pub fn get_cue_composition_count(&self, index: usize) -> u32 {
        self.cues.get(index).map_or(0, |cue| cue.composition_count)
    }

    pub fn get_cue_page_state(&self, index: usize) -> i32 {
        self.cues.get(index).map_or(-1, |cue| cue.page_state as i32)
    }

    pub fn last_render_issue(&self) -> String {
        self.last_render_issue.clone().unwrap_or_default()
    }

    pub fn clear_cache(&mut self) {
        self.cached_context = None;
        self.cached_context_index = None;
        self.last_boundary_index = None;
        self.last_render_issue = None;
    }

    pub fn render_at_index(&mut self, index: usize) -> Option<DvbFrame> {
        self.last_render_issue = None;

        let Some(&cue) = self.cues.get(index) else {
            self.last_render_issue = Some("INDEX_OUT_OF_RANGE".to_string());
            return None;
        };

        // Fast path for clear-screen cues (no active regions). Leave
        // cached_context_index unchanged so any subsequent Normal update in
        // this epoch still replays this cue's side effects if needed.
        if cue.composition_count == 0 {
            return None;
        }

        let boundary_index = self.find_boundary_index(index);
        self.ensure_context_for_index(boundary_index, index);

        self.cached_context.as_ref()?.compose_frame()
    }

    /// Return pre-indexed regions for the cue at `index` without expanding to 32-bit RGBA.
    #[cfg(feature = "encode")]
    pub(crate) fn render_indexed_at_index(
        &mut self,
        index: usize,
    ) -> Option<Vec<crate::encode::EncodeRegion>> {
        self.last_render_issue = None;
        let &cue = self.cues.get(index)?;
        if cue.composition_count == 0 {
            return None;
        }
        let boundary_index = self.find_boundary_index(index);
        self.ensure_context_for_index(boundary_index, index);
        self.cached_context.as_ref()?.compose_indexed()
    }

    /// Render subtitle at the given index with tight transparent-margin cropping
    /// performed directly on the indexed region planes before RGBA expansion.
    pub fn render_cropped_at_index(&mut self, index: usize) -> Option<DvbFrame> {
        self.last_render_issue = None;

        let Some(&cue) = self.cues.get(index) else {
            self.last_render_issue = Some("INDEX_OUT_OF_RANGE".to_string());
            return None;
        };

        if cue.composition_count == 0 {
            return None;
        }

        let boundary_index = self.find_boundary_index(index);
        self.ensure_context_for_index(boundary_index, index);

        self.cached_context.as_ref()?.compose_frame_cropped()
    }

    pub fn render_at_timestamp(&mut self, time_seconds: f64) -> Option<DvbFrame> {
        let index = self.find_index_at_timestamp(time_seconds * 1000.0);
        if index < 0 {
            return None;
        }

        self.render_at_index(index as usize)
    }

    fn find_boundary_index(&self, index: usize) -> usize {
        for i in (0..=index).rev() {
            if self.cues[i].resets_epoch {
                return i;
            }
        }
        0
    }

    fn get_display_definition(&self, dds_idx: u32) -> Option<DisplayDefinition> {
        if dds_idx == 0 {
            None
        } else {
            self.display_definitions
                .get((dds_idx - 1) as usize)
                .cloned()
        }
    }

    fn ensure_context_for_index(&mut self, boundary_index: usize, target_index: usize) {
        let needs_rebuild = self.last_boundary_index != Some(boundary_index)
            || self.cached_context.is_none()
            || self
                .cached_context_index
                .is_none_or(|cached_index| target_index < cached_index);

        if needs_rebuild {
            let mut context = self.cached_context.take().unwrap_or_default();
            context.reset_keeping_scratch();
            let initial_dds =
                self.get_display_definition(self.cues[boundary_index].initial_dds_idx);
            context.set_display_definition(initial_dds);
            self.apply_cues(&mut context, boundary_index, target_index);
            self.last_boundary_index = Some(boundary_index);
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

        let mut context = self.cached_context.take().unwrap_or_default();
        self.apply_cues(&mut context, cached_index + 1, target_index);
        self.cached_context = Some(context);
        self.cached_context_index = Some(target_index);
    }

    fn apply_cues(&self, context: &mut DvbContext, start_index: usize, end_index: usize) {
        for cue in &self.cues[start_index..=end_index] {
            let p_start = cue.payload_start as usize;
            let p_end = cue.payload_end as usize;
            for span in &self.payloads[p_start..p_end] {
                context.apply_payload_segments(&self.storage[span.start..span.end]);
            }
        }
    }
}

impl Default for DvbParser {
    fn default() -> Self {
        Self::new()
    }
}

impl DvbFrame {
    pub fn composition_count(&self) -> usize {
        self.compositions.len()
    }

    pub fn get_composition(&self, index: usize) -> Option<DvbComposition> {
        self.compositions.get(index).cloned()
    }
}

impl DvbComposition {
    pub fn get_rgba(&self) -> &[u8] {
        &self.rgba
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvb::pes::encode_dv_frame;
    use crate::dvb::segment::{
        END_OF_DISPLAY_SET, OBJECT_DATA, PAGE_COMPOSITION, REGION_COMPOSITION, SYNC_BYTE,
    };

    fn segment(segment_type: u8, page_id: u16, data: &[u8]) -> Vec<u8> {
        let mut out = vec![SYNC_BYTE, segment_type];
        out.extend_from_slice(&page_id.to_be_bytes());
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    fn build_simple_display_set() -> Vec<u8> {
        // Page: timeout 5s, version 0, mode-change, region 1 at (10, 20)
        let mut page = vec![0x05, 0x08]; // state = mode-change (bits 3:2 = 10)
        page.extend_from_slice(&[0x01, 0x00, 0x00, 0x0A, 0x00, 0x14]);

        // Region 1: 4x2, depth 8 (encoded as 3 << 2), clut 0, fill, no objects initially then object
        // depth field: bits 5-3 = region_depth; FFmpeg uses (buf[6] >> 2) & 7
        // EN 300 743: region_depth is 3 bits. Value 0x08 => depth code 2 = 4-bit; 0x0C => 3 = 8-bit
        let region = vec![
            0x01, // region id
            0x08, // version 0, fill=1
            0x00, 0x04, // width 4
            0x00, 0x02, // height 2
            0x0C, // depth code 3 (8-bit)
            0x00, // clut id
            0x00, // 8-bit bgcolor
            0x00, // 4/2 bgcolor packed
            0x00, 0x01, // object id 1
            0x00, // type 0, provider 0, x high
            0x00, // x
            0x00, // y high
            0x00, // y
        ];

        // Object 1: coding method 0, top field with two 8-bit pixels then EOL
        // top field: 0x12 (8-bit string) + pixels 1,2 + 0x00 0x00 end + 0xF0 eol
        let top_field = [0x12, 0x01, 0x02, 0x00, 0x00, 0xF0];
        let mut object = vec![
            0x00, 0x01, // object id
            0x00, // coding method 0, non_mod 0
        ];
        object.extend_from_slice(&(top_field.len() as u16).to_be_bytes());
        object.extend_from_slice(&0u16.to_be_bytes()); // bottom field len 0 => duplicate
        object.extend_from_slice(&top_field);

        let mut payload = vec![0x20, 0x00];
        payload.extend(segment(PAGE_COMPOSITION, 1, &page));
        payload.extend(segment(REGION_COMPOSITION, 1, &region));
        payload.extend(segment(OBJECT_DATA, 1, &object));
        payload.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
        payload.push(0xFF);
        payload
    }

    fn build_page_only(state: u8, with_region: bool) -> Vec<u8> {
        let mut page = vec![0x05, (1 << 4) | (state << 2)];
        if with_region {
            page.extend_from_slice(&[0x01, 0x00, 0x00, 0x0A, 0x00, 0x14]);
        }

        let mut payload = vec![0x20, 0x00];
        payload.extend(segment(PAGE_COMPOSITION, 1, &page));
        payload.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
        payload.push(0xFF);
        payload
    }

    #[test]
    fn parse_and_render_framed_dump() {
        let payload = build_simple_display_set();
        let framed = encode_dv_frame(180_000, &payload); // 2s

        let mut parser = DvbParser::new();
        let count = parser.parse(&framed);
        assert_eq!(count, 1);
        assert_eq!(parser.get_cue_start_time(0), 2000.0);

        let frame = parser.render_at_index(0).expect("frame");
        assert_eq!(frame.width, 720);
        assert_eq!(frame.height, 576);
        assert_eq!(frame.compositions.len(), 1);
        assert_eq!(frame.compositions[0].x, 10);
        assert_eq!(frame.compositions[0].y, 20);
        assert_eq!(frame.compositions[0].width, 4);
        assert_eq!(frame.compositions[0].height, 2);
    }

    #[test]
    fn feed_progressive() {
        let payload = build_simple_display_set();
        let framed = encode_dv_frame(90_000, &payload);
        let mut parser = DvbParser::new();

        let mid = framed.len() / 2;
        assert_eq!(parser.feed(&framed[..mid]), 0);
        assert!(parser.pending_len() > 0);
        assert_eq!(parser.feed(&framed[mid..]), 1);
        assert_eq!(parser.count(), 1);
    }

    #[test]
    fn cue_timeout_creates_a_gap_before_the_next_cue() {
        let payload = build_simple_display_set();
        let framed = encode_dv_frame(180_000, &payload); // starts at 2s, times out at 7s
        let mut parser = DvbParser::new();

        parser.parse(&framed);

        assert_eq!(parser.get_end_timestamps(), vec![7000.0]);
        assert_eq!(parser.find_index_at_timestamp(6999.0), 0);
        assert_eq!(parser.find_index_at_timestamp(7000.0), -1);
        assert!(parser.render_at_timestamp(7.0).is_none());
    }

    #[test]
    fn clear_screen_is_not_reported_as_a_render_failure() {
        let framed = encode_dv_frame(90_000, &build_page_only(0, false));
        let mut parser = DvbParser::new();

        parser.parse(&framed);

        assert!(parser.render_at_index(0).is_none());
        assert_eq!(parser.last_render_issue(), "");
    }

    #[test]
    fn zero_page_timeout_expires_immediately() {
        let mut payload = build_page_only(0, false);
        payload[8] = 0;
        let framed = encode_dv_frame(90_000, &payload);
        let mut parser = DvbParser::new();

        parser.parse(&framed);

        assert_eq!(parser.get_cue_end_time(0), 1000.0);
        assert_eq!(parser.find_index_at_timestamp(1000.0), -1);
    }

    #[test]
    fn acquisition_state_discards_inherited_region_state() {
        let mut framed = encode_dv_frame(90_000, &build_simple_display_set());
        framed.extend(encode_dv_frame(
            180_000,
            &build_page_only(super::super::segment::PAGE_STATE_ACQUISITION, true),
        ));
        let mut parser = DvbParser::new();

        parser.parse(&framed);

        assert_eq!(parser.count(), 2);
        assert!(parser.render_at_index(0).is_some());
        assert!(parser.render_at_index(1).is_none());
    }

    #[test]
    fn region_version_update_without_fill_preserves_pixels() {
        let mut framed = encode_dv_frame(90_000, &build_simple_display_set());
        let mut payload = build_page_only(0, true);
        payload.truncate(payload.len() - 7); // remove EDS and stuffing
        let region = vec![
            0x01, 0x10, // region 1, version 1, fill disabled
            0x00, 0x04, 0x00, 0x02, // 4x2
            0x0C, 0x00, 0x00, 0x00, // 8-bit, CLUT 0, background 0
            0x00, 0x01, 0x00, 0x00, 0x00, 0x00, // object 1 at (0, 0)
        ];
        payload.extend(segment(REGION_COMPOSITION, 1, &region));
        payload.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
        payload.push(0xFF);
        framed.extend(encode_dv_frame(180_000, &payload));
        let mut parser = DvbParser::new();

        parser.parse(&framed);
        let first = parser.render_at_index(0).expect("first frame");
        let second = parser.render_at_index(1).expect("second frame");

        assert_eq!(first.compositions[0].rgba, second.compositions[0].rgba);
    }

    #[test]
    fn incomplete_display_set_is_not_published_before_eds() {
        let mut payload = build_simple_display_set();
        payload.truncate(payload.len() - 7); // remove EDS and stuffing
        let first = encode_dv_frame(90_000, &payload);
        let mut ending = vec![0x20, 0x00];
        ending.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
        ending.push(0xFF);
        let second = encode_dv_frame(90_000, &ending);
        let mut parser = DvbParser::new();

        assert_eq!(parser.feed(&first), 0);
        assert_eq!(parser.count(), 0);
        assert_eq!(parser.feed(&second), 1);
        assert!(parser.render_at_index(0).is_some());
    }

    fn build_pes_packet(pts: u64, payload: &[u8]) -> Vec<u8> {
        let pts_bytes = [
            0x20 | (((pts >> 30) as u8 & 0x07) << 1) | 1,
            (pts >> 22) as u8,
            (((pts >> 15) as u8 & 0x7F) << 1) | 1,
            (pts >> 7) as u8,
            ((pts as u8 & 0x7F) << 1) | 1,
        ];
        let packet_length = 8usize + payload.len();
        let mut packet = vec![0x00, 0x00, 0x01, 0xBD];
        packet.extend_from_slice(&(packet_length as u16).to_be_bytes());
        packet.extend_from_slice(&[0x80, 0x80, 0x05]);
        packet.extend_from_slice(&pts_bytes);
        packet.extend_from_slice(payload);
        packet
    }

    fn assert_frame_eq(actual: &Option<DvbFrame>, expected: &Option<DvbFrame>, label: &str) {
        match (actual, expected) {
            (None, None) => {}
            (Some(a), Some(e)) => {
                assert_eq!(a.width, e.width, "{label}: width mismatch");
                assert_eq!(a.height, e.height, "{label}: height mismatch");
                assert_eq!(
                    a.compositions.len(),
                    e.compositions.len(),
                    "{label}: composition count mismatch"
                );
                for (i, (ac, ec)) in a.compositions.iter().zip(e.compositions.iter()).enumerate() {
                    assert_eq!(ac.x, ec.x, "{label} comp {i}: x");
                    assert_eq!(ac.y, ec.y, "{label} comp {i}: y");
                    assert_eq!(ac.width, ec.width, "{label} comp {i}: width");
                    assert_eq!(ac.height, ec.height, "{label} comp {i}: height");
                    assert_eq!(ac.rgba, ec.rgba, "{label} comp {i}: rgba");
                }
            }
            (a, e) => panic!(
                "{label}: frame presence mismatch (actual={}, expected={})",
                a.is_some(),
                e.is_some()
            ),
        }
    }

    #[test]
    fn lazy_render_matches_eager_context_across_normal_acquisition_mode_change_and_seeks() {
        use crate::dvb::pes::parse_timed_stream;
        use crate::dvb::segment::{
            CLUT_DEFINITION, DISPLAY_DEFINITION, PAGE_STATE_ACQUISITION, PAGE_STATE_MODE_CHANGE,
            PAGE_STATE_NORMAL,
        };

        let mut stream = Vec::new();

        // Cue 0: ModeChange + DDS (1280x720 with window offset 16, 24) + 4-bit region + CLUT + object
        {
            let mut dds = vec![0x08]; // version 0, window_flag = 1
            dds.extend_from_slice(&1279u16.to_be_bytes());
            dds.extend_from_slice(&719u16.to_be_bytes());
            dds.extend_from_slice(&16u16.to_be_bytes()); // window_x
            dds.extend_from_slice(&1279u16.to_be_bytes());
            dds.extend_from_slice(&24u16.to_be_bytes()); // window_y
            dds.extend_from_slice(&719u16.to_be_bytes());

            let mut pcs = vec![0x05, PAGE_STATE_MODE_CHANGE << 2];
            pcs.extend_from_slice(&[0x01, 0x00, 0x00, 0x0A, 0x00, 0x14]);

            // 4-bit region 8x4, fill=1, bg=0, object 1 at (0, 0)
            let rcs = vec![
                0x01, 0x08, 0x00, 0x08, 0x00, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
                0x00, 0x00,
            ];
            let mut clut = vec![0x00, 0x00];
            clut.extend_from_slice(&[0x01, 0x41, 200, 128, 128, 0]); // entry 1 opaque bright
            clut.extend_from_slice(&[0x02, 0x41, 140, 200, 90, 64]); // entry 2 semi-opaque

            // 4-bit top field: pixels 1,2,1,2 + end(00 00) + EOL
            let top = [0x11, 0x12, 0x12, 0x00, 0xF0];
            let mut obj = vec![0x00, 0x01, 0x00];
            obj.extend_from_slice(&(top.len() as u16).to_be_bytes());
            obj.extend_from_slice(&0u16.to_be_bytes());
            obj.extend_from_slice(&top);

            let mut p = vec![0x20, 0x00];
            p.extend(segment(DISPLAY_DEFINITION, 1, &dds));
            p.extend(segment(PAGE_COMPOSITION, 1, &pcs));
            p.extend(segment(REGION_COMPOSITION, 1, &rcs));
            p.extend(segment(CLUT_DEFINITION, 1, &clut));
            p.extend(segment(OBJECT_DATA, 1, &obj));
            p.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
            p.push(0xFF);
            stream.extend(encode_dv_frame(90_000, &p));
        }

        // Cue 1: Normal update without fill — paints object 2 at (4, 0), preserving Cue 0's left half!
        {
            let mut pcs = vec![0x05, (1 << 4) | (PAGE_STATE_NORMAL << 2)];
            pcs.extend_from_slice(&[0x01, 0x00, 0x00, 0x0A, 0x00, 0x14]);
            let rcs = vec![
                0x01, 0x10, // version 1, fill=0
                0x00, 0x08, 0x00, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x04, 0x00, 0x00,
            ];
            let top = [0x11, 0x22, 0x00, 0xF0];
            let mut obj = vec![0x00, 0x02, 0x10];
            obj.extend_from_slice(&(top.len() as u16).to_be_bytes());
            obj.extend_from_slice(&0u16.to_be_bytes());
            obj.extend_from_slice(&top);

            let mut p = vec![0x20, 0x00];
            p.extend(segment(PAGE_COMPOSITION, 1, &pcs));
            p.extend(segment(REGION_COMPOSITION, 1, &rcs));
            p.extend(segment(OBJECT_DATA, 1, &obj));
            p.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
            p.push(0xFF);
            stream.extend(encode_dv_frame(180_000, &p));
        }

        // Cue 2: Normal clear screen (0 regions), while keeping region 1 in context
        stream.extend(encode_dv_frame(
            270_000,
            &build_page_only(PAGE_STATE_NORMAL, false),
        ));

        // Cue 3: Normal re-display of region 1 (no RCS/ODS — must reuse Cue 1's pixels!)
        stream.extend(encode_dv_frame(
            360_000,
            &build_page_only(PAGE_STATE_NORMAL, true),
        ));

        // Cue 4: AcquisitionPoint without DDS (must still inherit 1280x720 + window offset!), 2-bit depth
        {
            let mut pcs = vec![0x04, (2 << 4) | (PAGE_STATE_ACQUISITION << 2)];
            pcs.extend_from_slice(&[0x02, 0x00, 0x00, 0x20, 0x00, 0x30]);
            let rcs = vec![
                0x02, 0x08, // region 2, fill=1
                0x00, 0x08, 0x00, 0x02, 0x04, // depth code 1 => 2-bit
                0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00,
            ];
            // 2-bit top field: pixels 1,2,3,1 (0b01_10_11_01 = 0x6D), end (000000 00) + EOL
            let top = [0x10, 0x6D, 0x00, 0xF0];
            let mut obj = vec![0x00, 0x03, 0x00];
            obj.extend_from_slice(&(top.len() as u16).to_be_bytes());
            obj.extend_from_slice(&0u16.to_be_bytes());
            obj.extend_from_slice(&top);

            let mut p = vec![0x20, 0x00];
            p.extend(segment(PAGE_COMPOSITION, 1, &pcs));
            p.extend(segment(REGION_COMPOSITION, 1, &rcs));
            p.extend(segment(OBJECT_DATA, 1, &obj));
            p.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
            p.push(0xFF);
            stream.extend(encode_dv_frame(450_000, &p));
        }

        // Cue 5: NO PCS segment (only ODS updating object 3 with non_modifying=1 + EDS).
        // Even though previous page state was ACQUISITION, this cue does NOT reset epoch!
        {
            // non_modifying = 1 (bit 1 of byte 2), pixels 1,3,2,1 (0b01_11_10_01 = 0x79)
            let top = [0x10, 0x79, 0x00, 0xF0];
            let mut obj = vec![0x00, 0x03, 0x12];
            obj.extend_from_slice(&(top.len() as u16).to_be_bytes());
            obj.extend_from_slice(&0u16.to_be_bytes());
            obj.extend_from_slice(&top);

            let mut p = vec![0x20, 0x00];
            p.extend(segment(OBJECT_DATA, 1, &obj));
            p.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
            p.push(0xFF);
            stream.extend(encode_dv_frame(540_000, &p));
        }

        // Cue 6: ModeChange with new DDS (1920x1080) and 8-bit region
        {
            let mut dds = vec![0x10]; // version 1, window_flag = 0
            dds.extend_from_slice(&1919u16.to_be_bytes());
            dds.extend_from_slice(&1079u16.to_be_bytes());
            let mut p = vec![0x20, 0x00];
            p.extend(segment(DISPLAY_DEFINITION, 1, &dds));
            let base = build_simple_display_set();
            p.extend_from_slice(&base[2..]);
            stream.extend(encode_dv_frame(630_000, &p));
        }

        // Build eager golden expectations using DvbContext::apply_payload directly.
        let (units, _) = parse_timed_stream(&stream);
        let mut eager_ctx = DvbContext::new();
        let mut expected_cues = Vec::new();
        for unit in units {
            if let Some(cue) = eager_ctx.apply_payload(unit.pts_ms, &unit.payload) {
                expected_cues.push(cue);
            }
        }
        let expected_frames: Vec<Option<DvbFrame>> = expected_cues
            .iter()
            .map(|c| c.frame.as_ref().map(|s| s.compose()))
            .collect();
        assert_eq!(expected_cues.len(), 7);

        // Verify parse(), parse_owned(), and chunked feed() all produce bit-exact parity.
        let mut p_slice = DvbParser::new();
        assert_eq!(p_slice.parse(&stream), expected_cues.len());

        let mut p_owned = DvbParser::new();
        assert_eq!(p_owned.parse_owned(stream.clone()), expected_cues.len());

        let mut p_feed = DvbParser::new();
        for chunk in stream.chunks(7) {
            p_feed.feed(chunk);
        }
        p_feed.finish_feed();
        assert_eq!(p_feed.count(), expected_cues.len());

        for (mode, parser) in [
            ("parse", &mut p_slice),
            ("parse_owned", &mut p_owned),
            ("feed", &mut p_feed),
        ] {
            assert_eq!(parser.screen_width(), 1920, "{mode}: screen_width");
            assert_eq!(parser.screen_height(), 1080, "{mode}: screen_height");

            for (i, exp) in expected_cues.iter().enumerate() {
                assert_eq!(
                    parser.get_cue_page_state(i),
                    exp.page_state as i32,
                    "{mode} cue {i}: page_state"
                );
                let exp_cc = exp
                    .frame
                    .as_ref()
                    .map_or(0, |f| f.composition_count() as u32);
                assert_eq!(
                    parser.get_cue_composition_count(i),
                    exp_cc,
                    "{mode} cue {i}: composition_count"
                );
            }

            // 1. Forward sequential pass
            for i in 0..expected_frames.len() {
                let got = parser.render_at_index(i);
                assert_frame_eq(&got, &expected_frames[i], &format!("{mode} seq {i}"));
            }

            // 2. Reverse / backward seek pass
            for i in (0..expected_frames.len()).rev() {
                let got = parser.render_at_index(i);
                assert_frame_eq(&got, &expected_frames[i], &format!("{mode} rev {i}"));
            }

            // 3. Random jumps + clear_cache + repeat index
            for &idx in &[5usize, 1, 6, 0, 3, 2, 5, 5, 4, 1, 6] {
                if idx == 3 {
                    parser.clear_cache();
                }
                let got = parser.render_at_index(idx);
                assert_frame_eq(&got, &expected_frames[idx], &format!("{mode} jump {idx}"));
            }
        }
    }

    #[test]
    fn five_thousand_cues_retained_without_memory_limit_drop() {
        let mut pcs = vec![0x02, PAGE_STATE_MODE_CHANGE << 2];
        pcs.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // 1280x200 4-bit region (256,000 pixels per cue => 1.28 GB uncompressed across 5,000 cues!)
        let rcs = vec![
            0x01, 0x08, 0x05, 0x00, // width 1280
            0x00, 0xC8, // height 200
            0x08, // 4-bit
            0x00, 0x00, 0x10, // bg4 = 1
        ];
        let mut payload = vec![0x20, 0x00];
        payload.extend(segment(PAGE_COMPOSITION, 1, &pcs));
        payload.extend(segment(REGION_COMPOSITION, 1, &rcs));
        payload.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
        payload.push(0xFF);

        let mut stream = Vec::with_capacity(5000 * (payload.len() + 10));
        for i in 0..5000u32 {
            stream.extend(encode_dv_frame((i + 1) * 90_000, &payload));
        }

        let mut parser = DvbParser::new();
        let count = parser.parse_owned(stream);
        assert_eq!(count, 5000);
        assert_eq!(parser.last_render_issue(), "");

        // Render across distant cues + backward seek without issue
        for idx in [0usize, 2500, 4999, 10] {
            let frame = parser.render_at_index(idx).expect("frame");
            assert_eq!(frame.compositions.len(), 1);
            assert_eq!(frame.compositions[0].width, 1280);
            assert_eq!(frame.compositions[0].height, 200);
            assert_eq!(frame.compositions[0].rgba.len(), 1280 * 200 * 4);
        }
    }

    #[test]
    fn feed_drains_non_pes_noise_and_recovers_split_sync_code() {
        let valid_payload = build_simple_display_set();
        let mut parser = DvbParser::new();

        // Feed 128 KiB of non-PES junk including false 00 00 01 E0 headers in 4 KiB chunks.
        let mut junk = vec![0x47u8; 4096];
        junk[100] = 0x00;
        junk[101] = 0x00;
        junk[102] = 0x01;
        junk[103] = 0xE0;
        for _ in 0..32 {
            assert_eq!(parser.feed(&junk), 0);
            assert!(
                parser.pending_len() <= 3,
                "pending should stay bounded to <= 3 bytes during noise, got {}",
                parser.pending_len()
            );
        }

        // Now feed 3 valid PES packets with 00 00 01 BD split at every boundary offset (1, 2, 3),
        // separated by trailing junk.
        for (idx, split) in [1usize, 2, 3].into_iter().enumerate() {
            let packet = build_pes_packet((idx as u64 + 1) * 90_000, &valid_payload);
            let mut prefix = vec![0xAAu8; 20];
            prefix.extend_from_slice(&packet[..split]);
            let mut suffix = packet[split..].to_vec();
            suffix.extend_from_slice(&[0x55u8; 50]);

            parser.feed(&prefix);
            let added = parser.feed(&suffix);
            assert_eq!(added, 1, "split at byte {split} should recover cleanly");
            assert!(
                parser.pending_len() <= 3,
                "trailing junk after split {split} should drain, got {}",
                parser.pending_len()
            );
        }

        parser.finish_feed();
        assert_eq!(parser.count(), 3);
        assert_eq!(parser.pending_len(), 0);
        for i in 0..3 {
            let frame = parser.render_at_index(i).expect("recovered frame");
            assert_eq!(frame.compositions.len(), 1);
            assert_eq!(frame.compositions[0].width, 4);
            assert_eq!(frame.compositions[0].height, 2);
        }
    }

    struct FuzzRng(u64);
    impl FuzzRng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn range(&mut self, bound: usize) -> usize {
            (self.next() as usize) % bound
        }
        fn chance(&mut self, num: usize, den: usize) -> bool {
            self.range(den) < num
        }
    }

    fn fuzz_build_object_field(
        rng: &mut FuzzRng,
        depth: u8,
        width: usize,
        height: usize,
    ) -> Vec<u8> {
        let mut field = Vec::new();
        // Occasionally emit custom map tables before pixel strings
        if depth == 4 && rng.chance(1, 3) {
            field.push(0x20);
            field.push(((rng.next() as u8) & 0x33) | 0x10);
            field.push((rng.next() as u8) & 0xFF);
        } else if depth == 8 && rng.chance(1, 3) {
            field.push(0x21);
            for _ in 0..4 {
                field.push((rng.next() as u8) & 0xFF);
            }
        } else if depth == 8 && rng.chance(1, 3) {
            field.push(0x22);
            for _ in 0..16 {
                field.push((rng.next() as u8) & 0xFF);
            }
        }

        let rows = height.div_ceil(2).max(1);
        for _ in 0..rows {
            // Choose a compatible pixel-string opcode (2-bit fits all depths, 4-bit fits >=4, 8-bit fits 8)
            let opcode = match depth {
                2 => 0x10u8,
                4 => {
                    if rng.chance(1, 4) {
                        0x10
                    } else {
                        0x11
                    }
                }
                _ => match rng.range(3) {
                    0 => 0x10,
                    1 => 0x11,
                    _ => 0x12,
                },
            };
            field.push(opcode);
            let bytes = (width / 2).clamp(2, 10);
            match opcode {
                0x10 => {
                    for _ in 0..bytes {
                        field.push((rng.next() as u8) | 0x01);
                    }
                    field.push(0x00); // end of 2-bit string (00 0 0 00)
                }
                0x11 => {
                    for _ in 0..bytes {
                        field.push((rng.next() as u8) | 0x11);
                    }
                    field.push(0x00); // end of 4-bit string (0000 0000)
                }
                _ => {
                    for _ in 0..bytes {
                        let b = (rng.next() as u8).max(1);
                        field.push(b);
                    }
                    // Include an 8-bit run and terminator
                    field.push(0x00);
                    field.push(0x83);
                    field.push((rng.next() as u8).max(1));
                    field.push(0x00);
                    field.push(0x00);
                }
            }
            field.push(0xF0); // EOL
        }
        field
    }

    fn fuzz_generate_stream(seed: u64) -> Vec<u8> {
        use crate::dvb::segment::{
            CLUT_DEFINITION, DISPLAY_DEFINITION, PAGE_STATE_ACQUISITION, PAGE_STATE_MODE_CHANGE,
            PAGE_STATE_NORMAL,
        };

        let mut rng = FuzzRng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A_1234_5678);
        let use_pes = seed % 2 == 1;
        let mut stream = Vec::new();
        let mut pts_90k: u64 = 90_000;
        let mut version = 0u8;

        // Track current region depths so generated objects match active regions (with occasional mismatch)
        let mut reg_depths = [4u8; 4];

        let num_cues = 14 + rng.range(18);
        for cue_idx in 0..num_cues {
            // Optionally inject leading/interleaved non-PES noise bytes on PES streams
            if use_pes && rng.chance(1, 3) {
                let noise_len = 1 + rng.range(24);
                for _ in 0..noise_len {
                    let b = rng.next() as u8;
                    stream.push(if b == 0xBD { 0x47 } else { b });
                }
            }

            // Decide whether to split this display set across 1, 2, or 3 timed payloads before EDS
            let parts = if rng.chance(1, 5) {
                2 + rng.range(2)
            } else {
                1
            };

            let mut segs: Vec<Vec<u8>> = Vec::new();

            // DisplayDefinition: absent, newly appearing, repeating identical, changing, or reverting A->B->A
            if rng.chance(2, 5) {
                let dds_variant = rng.range(4);
                let (w, h, win_flag, wx, wy) = match dds_variant {
                    0 => (1280u16, 720u16, false, 0u16, 0u16),
                    1 => (1280u16, 720u16, true, 16u16, 24u16),
                    2 => (1920u16, 1080u16, true, 32u16, 12u16),
                    _ => (720u16, 480u16, false, 0u16, 0u16),
                };
                let mut dds = vec![((version & 0x0F) << 4) | if win_flag { 0x08 } else { 0x00 }];
                dds.extend_from_slice(&(w - 1).to_be_bytes());
                dds.extend_from_slice(&(h - 1).to_be_bytes());
                if win_flag {
                    dds.extend_from_slice(&wx.to_be_bytes());
                    dds.extend_from_slice(&(w - 1).to_be_bytes());
                    dds.extend_from_slice(&wy.to_be_bytes());
                    dds.extend_from_slice(&(h - 1).to_be_bytes());
                }
                segs.push(segment(DISPLAY_DEFINITION, 1, &dds));
            }

            // PageComposition: include ModeChange, Acquisition, Normal, reserved(3), clear-screen,
            // duplicate region refs, non-existent region refs, no-PCS updates, and occasional double-PCS
            let pcs_count = if cue_idx == 0 {
                1
            } else if rng.chance(1, 6) {
                0 // no PCS segment at all!
            } else if rng.chance(1, 8) {
                2 // double PCS in one display set!
            } else {
                1
            };

            for p_i in 0..pcs_count {
                let state = match rng.range(6) {
                    0 => PAGE_STATE_MODE_CHANGE,
                    1 => PAGE_STATE_ACQUISITION,
                    2..=4 => PAGE_STATE_NORMAL,
                    _ => 3, // reserved
                };
                let timeout = [0u8, 1, 2, 5, 30, 255][rng.range(6)];
                let mut pcs = vec![timeout, ((version & 0x0F) << 4) | ((state & 0x03) << 2)];
                let clear_screen = p_i + 1 == pcs_count && rng.chance(1, 5);
                if !clear_screen {
                    let ref_count = 1 + rng.range(3);
                    for _ in 0..ref_count {
                        let rid = rng.range(5) as u8; // 0..=4 (id 4 may not exist)
                        let rx = (rng.range(400)) as u16;
                        let ry = (rng.range(300)) as u16;
                        pcs.push(rid);
                        pcs.push(0);
                        pcs.extend_from_slice(&rx.to_be_bytes());
                        pcs.extend_from_slice(&ry.to_be_bytes());
                    }
                }
                segs.push(segment(PAGE_COMPOSITION, 1, &pcs));
            }

            // RegionComposition: 0..=3 regions with fill=0/1, resizes, zero-size malformed, 2/4/8-bit
            let num_rcs = rng.range(4);
            let mut active_objects: Vec<(u16, u8, usize, usize)> = Vec::new();
            for _ in 0..num_rcs {
                let rid = rng.range(4) as u8;
                let fill = rng.chance(1, 2);
                let zero_dim = rng.chance(1, 16);
                let rw = if zero_dim {
                    0u16
                } else {
                    (4 + rng.range(13)) as u16
                };
                let rh = if zero_dim && rng.chance(1, 2) {
                    0u16
                } else {
                    (2 + rng.range(9)) as u16
                };
                let depth_code = (1 + rng.range(3)) as u8; // 1=>2-bit, 2=>4-bit, 3=>8-bit
                let depth = match depth_code {
                    1 => 2,
                    2 => 4,
                    _ => 8,
                };
                reg_depths[rid as usize] = depth;
                let clut_id = rng.range(3) as u8;
                let bg8 = (rng.next() as u8) & 0x0F;
                let bg42 = ((rng.range(16) as u8) << 4) | ((rng.range(4) as u8) << 2);

                let mut rcs = vec![
                    rid,
                    ((version & 0x0F) << 4) | if fill { 0x08 } else { 0x00 },
                ];
                rcs.extend_from_slice(&rw.to_be_bytes());
                rcs.extend_from_slice(&rh.to_be_bytes());
                rcs.push(depth_code << 2);
                rcs.push(clut_id);
                rcs.push(bg8);
                rcs.push(bg42);

                let obj_refs = rng.range(3);
                for _ in 0..obj_refs {
                    let oid = (1 + rng.range(4)) as u16;
                    let ox = rng.range(6) as u16;
                    let oy = rng.range(4) as u16;
                    rcs.extend_from_slice(&oid.to_be_bytes());
                    rcs.push(((ox >> 8) as u8) & 0x0F);
                    rcs.push((ox & 0xFF) as u8);
                    rcs.push(((oy >> 8) as u8) & 0x0F);
                    rcs.push((oy & 0xFF) as u8);
                    active_objects.push((oid, depth, rw.max(4) as usize, rh.max(2) as usize));
                }
                segs.push(segment(REGION_COMPOSITION, 1, &rcs));
            }

            // CLUT definitions (same version vs new version, compact 2-byte vs full-range 4-byte)
            if rng.chance(1, 2) {
                let clut_id = rng.range(3) as u8;
                let clut_ver = if rng.chance(1, 3) {
                    version
                } else {
                    version.wrapping_add(1)
                };
                let mut clut = vec![clut_id, (clut_ver & 0x0F) << 4];
                let entries = 2 + rng.range(6);
                for e in 0..entries {
                    let entry_id = (e + rng.range(4)) as u8;
                    let full_range = rng.chance(1, 2);
                    let flags = 0xE0 | if full_range { 0x01 } else { 0x00 };
                    clut.push(entry_id);
                    clut.push(flags);
                    if full_range {
                        clut.push(if e == 0 {
                            0
                        } else {
                            32 + (rng.next() as u8 % 200)
                        });
                        clut.push(80 + (rng.next() as u8 % 120));
                        clut.push(80 + (rng.next() as u8 % 120));
                        clut.push(rng.next() as u8 & 0xC0);
                    } else {
                        clut.push(rng.next() as u8);
                        clut.push(rng.next() as u8);
                    }
                }
                segs.push(segment(CLUT_DEFINITION, 1, &clut));
            }

            // ObjectData segments (including updates to objects placed in earlier cues!)
            let extra_obj = if active_objects.is_empty() && rng.chance(1, 2) {
                Some((
                    (1 + rng.range(4)) as u16,
                    reg_depths[rng.range(4)],
                    8usize,
                    4usize,
                ))
            } else {
                None
            };
            for (oid, depth, w, h) in active_objects.into_iter().chain(extra_obj) {
                let non_mod = rng.chance(1, 3);
                let top = fuzz_build_object_field(&mut rng, depth, w, h);
                let distinct_bottom = rng.chance(1, 3);
                let bottom = if distinct_bottom {
                    fuzz_build_object_field(&mut rng, depth, w, h)
                } else {
                    Vec::new()
                };
                let mut obj = Vec::with_capacity(7 + top.len() + bottom.len());
                obj.extend_from_slice(&oid.to_be_bytes());
                obj.push(((version & 0x0F) << 4) | if non_mod { 0x02 } else { 0x00 });
                obj.extend_from_slice(&(top.len() as u16).to_be_bytes());
                obj.extend_from_slice(&(bottom.len() as u16).to_be_bytes());
                obj.extend_from_slice(&top);
                obj.extend_from_slice(&bottom);
                segs.push(segment(OBJECT_DATA, 1, &obj));
            }

            // Occasionally shuffle segment order within the display set before EDS
            // to stress out-of-order DDS / PCS / RCS / CLUT / ODS transitions.
            if segs.len() > 1 && rng.chance(1, 4) {
                for i in (1..segs.len()).rev() {
                    let j = rng.range(i + 1);
                    segs.swap(i, j);
                }
            }

            // Emit segments across `parts` timed payloads, ending with END_OF_DISPLAY_SET
            let chunk_size = (segs.len() / parts).max(1);
            let mut seg_iter = segs.into_iter().peekable();
            for part_idx in 0..parts {
                let is_last = part_idx + 1 == parts;
                let mut payload = vec![0x20, 0x00];
                if is_last {
                    for s in seg_iter.by_ref() {
                        payload.extend_from_slice(&s);
                    }
                    payload.extend_from_slice(&segment(END_OF_DISPLAY_SET, 1, &[]));
                } else {
                    for _ in 0..chunk_size {
                        if let Some(s) = seg_iter.next() {
                            payload.extend_from_slice(&s);
                        }
                    }
                    // Ensure at least one valid segment so PES `looks_like_dvb_payload` accepts it
                    if payload.len() == 2 {
                        let mut dummy_dds = vec![(version & 0x0F) << 4];
                        dummy_dds.extend_from_slice(&719u16.to_be_bytes());
                        dummy_dds.extend_from_slice(&575u16.to_be_bytes());
                        payload.extend_from_slice(&segment(DISPLAY_DEFINITION, 1, &dummy_dds));
                    }
                }
                payload.push(0xFF);

                if use_pes {
                    stream.extend(build_pes_packet(pts_90k, &payload));
                } else {
                    stream.extend(encode_dv_frame(pts_90k as u32, &payload));
                }
                if !is_last {
                    pts_90k += 4500; // 50ms between multi-payload parts
                }
            }

            pts_90k += (1 + rng.range(8)) as u64 * 45_000;
            version = (version + 1) & 0x0F;
        }

        stream
    }

    #[test]
    fn adversarial_differential_fuzz_lazy_vs_eager_across_100_streams() {
        use crate::dvb::pes::parse_timed_stream;

        let mut reusable_parser = DvbParser::new();

        for seed in 0..100u64 {
            let stream = fuzz_generate_stream(seed);
            let mut rng = FuzzRng(seed ^ 0xDEAD_BEEF_CAFE_BABEu64);

            // Build eager golden expectations using the original DvbContext::apply_payload path.
            let (units, _) = parse_timed_stream(&stream);
            let mut eager_ctx = DvbContext::new();
            let mut expected_cues = Vec::new();
            let mut expected_timestamps = Vec::new();
            let mut expected_screen_w = DEFAULT_SCREEN_WIDTH;
            let mut expected_screen_h = DEFAULT_SCREEN_HEIGHT;
            for unit in units {
                if let Some(cue) = eager_ctx.apply_payload(unit.pts_ms, &unit.payload) {
                    expected_screen_w = cue.screen_width;
                    expected_screen_h = cue.screen_height;
                    expected_timestamps.push(cue.pts_ms);
                    expected_cues.push(cue);
                }
            }
            let expected_frames: Vec<Option<DvbFrame>> = expected_cues
                .iter()
                .map(|c| c.frame.as_ref().map(|s| s.compose()))
                .collect();
            let expected_end_timestamps: Vec<f64> = (0..expected_cues.len())
                .map(|i| {
                    let timeout_end = expected_cues[i]
                        .pts_ms
                        .saturating_add(expected_cues[i].timeout_ms);
                    let end = expected_timestamps
                        .get(i + 1)
                        .copied()
                        .map_or(timeout_end, |next| next.min(timeout_end));
                    end as f64
                })
                .collect();

            // 1. parse(&stream) — verify metadata, sequential, reverse, random seeks, clear_cache
            let mut p_parse = DvbParser::new();
            assert_eq!(
                p_parse.parse(&stream),
                expected_cues.len(),
                "seed {seed}: parse cue count"
            );
            assert_eq!(
                p_parse.screen_width(),
                expected_screen_w,
                "seed {seed}: width"
            );
            assert_eq!(
                p_parse.screen_height(),
                expected_screen_h,
                "seed {seed}: height"
            );
            assert_eq!(
                p_parse.get_timestamps(),
                expected_timestamps
                    .iter()
                    .map(|&t| t as f64)
                    .collect::<Vec<_>>(),
                "seed {seed}: timestamps"
            );
            assert_eq!(
                p_parse.get_end_timestamps(),
                expected_end_timestamps,
                "seed {seed}: end_timestamps"
            );
            let mid = expected_cues.len() / 2;
            assert_eq!(
                p_parse.get_timestamps_from(mid),
                expected_timestamps[mid..]
                    .iter()
                    .map(|&t| t as f64)
                    .collect::<Vec<_>>(),
                "seed {seed}: get_timestamps_from"
            );
            assert_eq!(
                p_parse.get_end_timestamps_from(mid),
                expected_end_timestamps[mid..].to_vec(),
                "seed {seed}: get_end_timestamps_from"
            );
            // Verify find_index_at_timestamp across cue boundaries, timeouts, and gaps
            for (i, &start_ms) in expected_timestamps.iter().enumerate() {
                let end_ms = expected_end_timestamps[i] as u32;
                let expected_at_start = if start_ms < end_ms { i as i32 } else { -1 };
                assert_eq!(
                    p_parse.find_index_at_timestamp(start_ms as f64),
                    expected_at_start,
                    "seed {seed} cue {i}: find_index_at_timestamp(start)"
                );
                if end_ms > start_ms {
                    assert_eq!(
                        p_parse.find_index_at_timestamp((end_ms - 1) as f64),
                        i as i32,
                        "seed {seed} cue {i}: find_index_at_timestamp(end-1)"
                    );
                }
                if let Some(&next_start) = expected_timestamps.get(i + 1) {
                    if end_ms < next_start {
                        assert_eq!(
                            p_parse.find_index_at_timestamp(end_ms as f64),
                            -1,
                            "seed {seed} cue {i}: timeout gap"
                        );
                    }
                } else {
                    assert_eq!(
                        p_parse.find_index_at_timestamp(end_ms as f64),
                        -1,
                        "seed {seed} cue {i}: after final end"
                    );
                }
            }
            for (i, exp) in expected_cues.iter().enumerate() {
                assert_eq!(
                    p_parse.get_cue_page_state(i),
                    exp.page_state as i32,
                    "seed {seed} cue {i}: page_state"
                );
                let exp_cc = exp
                    .frame
                    .as_ref()
                    .map_or(0, |f| f.composition_count() as u32);
                assert_eq!(
                    p_parse.get_cue_composition_count(i),
                    exp_cc,
                    "seed {seed} cue {i}: composition_count"
                );
                let got = p_parse.render_at_index(i);
                assert_frame_eq(
                    &got,
                    &expected_frames[i],
                    &format!("seed {seed} parse seq {i}"),
                );
            }
            for i in (0..expected_cues.len()).rev() {
                let got = p_parse.render_at_index(i);
                assert_frame_eq(
                    &got,
                    &expected_frames[i],
                    &format!("seed {seed} parse rev {i}"),
                );
            }
            for step in 0..expected_cues.len().min(20) {
                if step == 7 {
                    p_parse.clear_cache();
                }
                let idx = rng.range(expected_cues.len().max(1));
                if idx < expected_cues.len() {
                    let got = p_parse.render_at_index(idx);
                    assert_frame_eq(
                        &got,
                        &expected_frames[idx],
                        &format!("seed {seed} parse rand {idx}"),
                    );
                }
            }

            // 2. parse_owned(stream) + reset() reuse on shared parser instance
            assert_eq!(
                reusable_parser.parse_owned(stream.clone()),
                expected_cues.len(),
                "seed {seed}: parse_owned count"
            );
            for _ in 0..expected_cues.len().min(12) {
                let idx = rng.range(expected_cues.len().max(1));
                if idx < expected_cues.len() {
                    let got = reusable_parser.render_at_index(idx);
                    assert_frame_eq(
                        &got,
                        &expected_frames[idx],
                        &format!("seed {seed} owned rand {idx}"),
                    );
                }
            }
            reusable_parser.reset();
            assert_eq!(reusable_parser.count(), 0);
            assert_eq!(reusable_parser.screen_width(), DEFAULT_SCREEN_WIDTH);
            assert_eq!(reusable_parser.screen_height(), DEFAULT_SCREEN_HEIGHT);

            // 3. Interleaved chunked feed() + render_at_index() + backward seeks + clear_cache()
            let mut p_feed = DvbParser::new();
            let mut offset = 0usize;
            let mut chunk_num = 0usize;
            while offset < stream.len() {
                let chunk_len = (1 + rng.range(37)).min(stream.len() - offset);
                let added = p_feed.feed(&stream[offset..offset + chunk_len]);
                offset += chunk_len;
                chunk_num += 1;

                let cur_count = p_feed.count();
                if cur_count > 0 && (added > 0 || chunk_num % 11 == 0) {
                    // Render newest cue immediately mid-stream
                    let newest = cur_count - 1;
                    let got_new = p_feed.render_at_index(newest);
                    assert_frame_eq(
                        &got_new,
                        &expected_frames[newest],
                        &format!("seed {seed} feed mid newest {newest}"),
                    );

                    // Seek backward to a random earlier cue while more chunks are still un-fed
                    let earlier = rng.range(cur_count);
                    let got_old = p_feed.render_at_index(earlier);
                    assert_frame_eq(
                        &got_old,
                        &expected_frames[earlier],
                        &format!("seed {seed} feed mid seek {earlier}"),
                    );

                    if chunk_num % 7 == 0 {
                        p_feed.clear_cache();
                        let got_after_clear = p_feed.render_at_index(earlier);
                        assert_frame_eq(
                            &got_after_clear,
                            &expected_frames[earlier],
                            &format!("seed {seed} feed mid clear_cache {earlier}"),
                        );
                    }
                }
            }
            p_feed.finish_feed();
            assert_eq!(
                p_feed.count(),
                expected_cues.len(),
                "seed {seed}: feed final count"
            );
            assert_eq!(
                p_feed.screen_width(),
                expected_screen_w,
                "seed {seed}: feed width"
            );
            assert_eq!(
                p_feed.screen_height(),
                expected_screen_h,
                "seed {seed}: feed height"
            );
            assert_eq!(
                p_feed.get_end_timestamps(),
                expected_end_timestamps,
                "seed {seed}: feed end_timestamps"
            );
            for i in 0..expected_cues.len() {
                let got = p_feed.render_at_index(i);
                assert_frame_eq(
                    &got,
                    &expected_frames[i],
                    &format!("seed {seed} feed final {i}"),
                );
            }
        }
    }

    #[test]
    fn malformed_truncated_pes_zero_regions_oob_coords_huge_timeout_and_reset_cleanup() {
        use crate::dvb::segment::{DISPLAY_DEFINITION, PAGE_STATE_MODE_CHANGE};

        // 1. Truncated PES packets at every prefix length must not panic and must yield 0 cues.
        let valid_payload = build_simple_display_set();
        let full_pes = build_pes_packet(90_000, &valid_payload);
        for trunc in 0..full_pes.len() {
            let mut p = DvbParser::new();
            assert_eq!(p.parse(&full_pes[..trunc]), 0);
            assert!(p.render_at_index(0).is_none());
            assert_eq!(p.last_render_issue(), "INDEX_OUT_OF_RANGE");

            let mut pf = DvbParser::new();
            pf.feed(&full_pes[..trunc]);
            assert_eq!(pf.finish_feed(), 0);
            assert_eq!(pf.pending_len(), 0);
        }

        // 2. Valid cue followed by truncated trailing PES packet retains valid cue cleanly.
        let mut with_trunc_tail = full_pes.clone();
        with_trunc_tail.extend_from_slice(&full_pes[..full_pes.len() / 2]);
        let mut p_tail = DvbParser::new();
        assert_eq!(p_tail.parse(&with_trunc_tail), 1);
        assert!(p_tail.render_at_index(0).is_some());

        // 3. Zero-length regions (0x4, 4x0, 0x0), out-of-bounds region coordinates + DDS window
        //    overflow, and huge page_time_out (255s) near u32::MAX PTS.
        let mut dds = vec![0x08]; // window_flag = 1
        dds.extend_from_slice(&1919u16.to_be_bytes());
        dds.extend_from_slice(&1079u16.to_be_bytes());
        dds.extend_from_slice(&100u16.to_be_bytes()); // window_x = 100
        dds.extend_from_slice(&1919u16.to_be_bytes());
        dds.extend_from_slice(&100u16.to_be_bytes()); // window_y = 100
        dds.extend_from_slice(&1079u16.to_be_bytes());

        let mut pcs = vec![255u8, PAGE_STATE_MODE_CHANGE << 2]; // huge timeout 255s
        // Reference zero-sized regions 1, 2, 3 plus valid region 4 at OOB coords (65530, 65530)
        for (rid, x, y) in [(1u8, 0u16, 0u16), (2, 0, 0), (3, 0, 0), (4, 65530, 65530)] {
            pcs.push(rid);
            pcs.push(0);
            pcs.extend_from_slice(&x.to_be_bytes());
            pcs.extend_from_slice(&y.to_be_bytes());
        }
        let mk_rcs = |rid: u8, w: u16, h: u16| {
            let mut r = vec![rid, 0x08];
            r.extend_from_slice(&w.to_be_bytes());
            r.extend_from_slice(&h.to_be_bytes());
            r.extend_from_slice(&[0x0C, 0x00, 0x01, 0x00]); // 8-bit, fill=1, bg=1
            r
        };
        let mut edge_payload = vec![0x20, 0x00];
        edge_payload.extend(segment(DISPLAY_DEFINITION, 1, &dds));
        edge_payload.extend(segment(PAGE_COMPOSITION, 1, &pcs));
        edge_payload.extend(segment(REGION_COMPOSITION, 1, &mk_rcs(1, 0, 4)));
        edge_payload.extend(segment(REGION_COMPOSITION, 1, &mk_rcs(2, 4, 0)));
        edge_payload.extend(segment(REGION_COMPOSITION, 1, &mk_rcs(3, 0, 0)));
        edge_payload.extend(segment(REGION_COMPOSITION, 1, &mk_rcs(4, 4, 2)));
        edge_payload.extend(segment(END_OF_DISPLAY_SET, 1, &[]));
        edge_payload.push(0xFF);

        // PTS near u32::MAX ms (via 33-bit PES PTS = (u32::MAX - 10) * 90)
        // Use a valid 33-bit PES PTS where pts_ms + 255_000 saturates cleanly if near u32::MAX,
        // and also test DV max u32 PTS (u32::MAX / 90 = 47_721_858 ms + 255_000 ms).
        let dv_edge = encode_dv_frame(u32::MAX, &edge_payload);
        let mut p_edge = DvbParser::new();
        assert_eq!(p_edge.parse_owned(dv_edge), 1);
        assert_eq!(p_edge.get_cue_composition_count(0), 1); // only region 4 is valid
        let expected_start = (u64::from(u32::MAX) / 90) as u32;
        assert_eq!(p_edge.get_cue_start_time(0), expected_start as f64);
        assert_eq!(
            p_edge.get_cue_end_time(0),
            expected_start.saturating_add(255_000) as f64
        );

        let frame = p_edge.render_at_index(0).expect("valid region 4 frame");
        assert_eq!(frame.compositions.len(), 1);
        assert_eq!(frame.compositions[0].x, u16::MAX); // 65530.saturating_add(100)
        assert_eq!(frame.compositions[0].y, u16::MAX);
        assert_eq!(frame.compositions[0].width, 4);
        assert_eq!(frame.compositions[0].height, 2);

        // 4. clear_cache() followed by re-render produces identical frame
        p_edge.clear_cache();
        assert!(p_edge.cached_context.is_none());
        let frame2 = p_edge.render_at_index(0).expect("frame after clear_cache");
        assert_frame_eq(&Some(frame2), &Some(frame), "clear_cache re-render");

        // 5. reset() actually releases backing storage & metadata capacities
        p_edge.reset();
        assert_eq!(p_edge.count(), 0);
        assert_eq!(p_edge.storage.capacity(), 0);
        assert_eq!(p_edge.payloads.capacity(), 0);
        assert_eq!(p_edge.cues.capacity(), 0);
        assert_eq!(p_edge.timestamps_ms.capacity(), 0);
        assert_eq!(p_edge.pending.capacity(), 0);
        assert!(p_edge.cached_context.is_none());
        assert_eq!(p_edge.screen_width(), DEFAULT_SCREEN_WIDTH);
        assert_eq!(p_edge.screen_height(), DEFAULT_SCREEN_HEIGHT);
    }

    #[test]
    fn bogus_dv_magic_in_noise_does_not_stall_feed() {
        let valid_pes = build_pes_packet(90_000, &build_simple_display_set());
        let mut parser = DvbParser::new();

        // Feed noise that starts with "DV" followed by an impossible >32 MiB length.
        let mut bogus = vec![b'D', b'V', 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF];
        bogus.resize(4096, 0x47);
        assert_eq!(parser.feed(&bogus), 0);
        assert!(
            parser.pending_len() <= 3,
            "bogus DV magic in noise must drain, got pending={}",
            parser.pending_len()
        );

        assert_eq!(parser.feed(&valid_pes), 1);
        assert!(parser.render_at_index(0).is_some());
    }

    #[test]
    fn lazy_dvb_render_cropped_trims_transparent_margins_and_matches_full() {
        let payload = build_simple_display_set();
        let framed = encode_dv_frame(180_000, &payload);

        let mut parser = DvbParser::new();
        assert_eq!(parser.parse(&framed), 1);

        let full = parser.render_at_index(0).expect("full frame");
        let cropped = parser.render_cropped_at_index(0).expect("cropped frame");
        assert_eq!((cropped.width, cropped.height), (full.width, full.height));
        assert_eq!(cropped.compositions.len(), 1);
        // Region is 4x2 at (10, 20); only the first 2 columns (indices 1, 2) are non-transparent.
        let c = &cropped.compositions[0];
        assert_eq!((c.x, c.y, c.width, c.height), (10, 20, 2, 2));
        for row in 0..2usize {
            let full_row = &full.compositions[0].rgba[row * 4 * 4..row * 4 * 4 + 2 * 4];
            let crop_row = &c.rgba[row * 2 * 4..(row + 1) * 2 * 4];
            assert_eq!(crop_row, full_row);
        }
    }
}
