//! WASM bindings for libbitsub.

use js_sys::{Float64Array, Uint8Array};
use libbitsub_core as core;
use wasm_bindgen::prelude::*;

#[global_allocator]
static ALLOC: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

/// Initialize the WASM module. Call this once before using other functions.
#[wasm_bindgen(start)]
pub fn init() {
    #[cfg(feature = "console_error_panic_hook")]
    console_error_panic_hook::set_once();
}

fn timestamps_to_array(timestamps: Vec<f64>) -> Float64Array {
    Float64Array::from(timestamps.as_slice())
}

fn dvb_frame_to_subtitle_frame(frame: core::DvbFrame) -> core::SubtitleFrame {
    core::SubtitleFrame {
        width: frame.width,
        height: frame.height,
        compositions: frame
            .compositions
            .into_iter()
            .map(|comp| core::SubtitleComposition {
                x: comp.x,
                y: comp.y,
                width: comp.width,
                height: comp.height,
                rgba: comp.rgba,
            })
            .collect(),
    }
}

/// PGS subtitle parser and renderer exposed to JavaScript.
#[wasm_bindgen]
pub struct PgsParser {
    inner: core::PgsParser,
}

#[wasm_bindgen]
impl PgsParser {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            inner: core::PgsParser::new(),
        }
    }

    pub fn parse(&mut self, data: Vec<u8>) -> usize {
        self.inner.parse_owned(data)
    }

    pub fn reset(&mut self) {
        self.inner.reset()
    }

    pub fn feed(&mut self, data: &[u8]) -> usize {
        self.inner.feed(data)
    }

    #[wasm_bindgen(js_name = finishFeed)]
    pub fn finish_feed(&mut self) -> usize {
        self.inner.finish_feed()
    }

    #[wasm_bindgen(getter, js_name = pendingLen)]
    pub fn pending_len(&self) -> usize {
        self.inner.pending_len()
    }

    #[wasm_bindgen(getter)]
    pub fn count(&self) -> usize {
        self.inner.count()
    }

    #[wasm_bindgen(getter, js_name = screenWidth)]
    pub fn screen_width(&self) -> u16 {
        self.inner.screen_width()
    }

    #[wasm_bindgen(getter, js_name = screenHeight)]
    pub fn screen_height(&self) -> u16 {
        self.inner.screen_height()
    }

    #[wasm_bindgen(js_name = getTimestamps)]
    pub fn get_timestamps(&self) -> Float64Array {
        timestamps_to_array(self.inner.get_timestamps())
    }

    /// Get timestamps starting at cue `start`, for incremental updates.
    #[wasm_bindgen(js_name = getTimestampsFrom)]
    pub fn get_timestamps_from(&self, start: usize) -> Float64Array {
        timestamps_to_array(self.inner.get_timestamps_from(start))
    }

    #[wasm_bindgen(js_name = findIndexAtTimestamp)]
    pub fn find_index_at_timestamp(&self, time_ms: f64) -> i32 {
        self.inner.find_index_at_timestamp(time_ms)
    }

    #[wasm_bindgen(js_name = getCueStartTime)]
    pub fn get_cue_start_time(&self, index: usize) -> f64 {
        self.inner.get_cue_start_time(index)
    }

    #[wasm_bindgen(js_name = getCueEndTime)]
    pub fn get_cue_end_time(&self, index: usize) -> f64 {
        self.inner.get_cue_end_time(index)
    }

    #[wasm_bindgen(js_name = getCueCompositionCount)]
    pub fn get_cue_composition_count(&self, index: usize) -> u32 {
        self.inner.get_cue_composition_count(index)
    }

    #[wasm_bindgen(js_name = getCuePaletteId)]
    pub fn get_cue_palette_id(&self, index: usize) -> i32 {
        self.inner.get_cue_palette_id(index)
    }

    #[wasm_bindgen(js_name = getCueCompositionState)]
    pub fn get_cue_composition_state(&self, index: usize) -> i32 {
        self.inner.get_cue_composition_state(index)
    }

    #[wasm_bindgen(js_name = renderAtIndex)]
    pub fn render_at_index(&mut self, index: usize) -> Option<SubtitleFrame> {
        self.inner
            .render_cropped_at_index(index)
            .map(|inner| SubtitleFrame { inner })
    }

    #[wasm_bindgen(getter, js_name = lastRenderIssue)]
    pub fn last_render_issue(&self) -> String {
        self.inner.last_render_issue()
    }

    #[wasm_bindgen(js_name = clearCache)]
    pub fn clear_cache(&mut self) {
        self.inner.clear_cache();
    }
}

impl Default for PgsParser {
    fn default() -> Self {
        Self::new()
    }
}

/// A single PGS subtitle composition element.
#[wasm_bindgen]
#[derive(Clone)]
pub struct SubtitleComposition {
    inner: core::SubtitleComposition,
}

#[wasm_bindgen]
impl SubtitleComposition {
    #[wasm_bindgen(getter)]
    pub fn x(&self) -> u16 {
        self.inner.x
    }

    #[wasm_bindgen(getter)]
    pub fn y(&self) -> u16 {
        self.inner.y
    }

    #[wasm_bindgen(getter)]
    pub fn width(&self) -> u16 {
        self.inner.width
    }

    #[wasm_bindgen(getter)]
    pub fn height(&self) -> u16 {
        self.inner.height
    }

    #[wasm_bindgen(js_name = getRgba)]
    pub fn get_rgba(&self) -> Uint8Array {
        Uint8Array::from(self.inner.get_rgba())
    }

    /// Pointer into WASM linear memory for zero-copy views.
    /// Valid only while this `SubtitleComposition` is alive and before any WASM memory growth.
    #[wasm_bindgen(js_name = getRgbaPtr)]
    pub fn get_rgba_ptr(&self) -> u32 {
        self.inner.rgba.as_ptr() as usize as u32
    }

    /// Byte length of the RGBA buffer in WASM linear memory.
    #[wasm_bindgen(js_name = getRgbaLen)]
    pub fn get_rgba_len(&self) -> u32 {
        self.inner.rgba.len() as u32
    }
}

/// A complete PGS subtitle frame with all compositions.
#[wasm_bindgen]
pub struct SubtitleFrame {
    inner: core::SubtitleFrame,
}

#[wasm_bindgen]
impl SubtitleFrame {
    #[wasm_bindgen(getter)]
    pub fn width(&self) -> u16 {
        self.inner.width
    }

    #[wasm_bindgen(getter)]
    pub fn height(&self) -> u16 {
        self.inner.height
    }

    #[wasm_bindgen(getter, js_name = compositionCount)]
    pub fn composition_count(&self) -> usize {
        self.inner.composition_count()
    }

    #[wasm_bindgen(js_name = getCompositionCount)]
    pub fn get_composition_count(&self) -> usize {
        self.inner.compositions.len()
    }

    #[wasm_bindgen(js_name = getCompositionX)]
    pub fn get_composition_x(&self, index: usize) -> u16 {
        self.inner.compositions.get(index).map_or(0, |c| c.x)
    }

    #[wasm_bindgen(js_name = getCompositionY)]
    pub fn get_composition_y(&self, index: usize) -> u16 {
        self.inner.compositions.get(index).map_or(0, |c| c.y)
    }

    #[wasm_bindgen(js_name = getCompositionWidth)]
    pub fn get_composition_width(&self, index: usize) -> u16 {
        self.inner.compositions.get(index).map_or(0, |c| c.width)
    }

    #[wasm_bindgen(js_name = getCompositionHeight)]
    pub fn get_composition_height(&self, index: usize) -> u16 {
        self.inner.compositions.get(index).map_or(0, |c| c.height)
    }

    /// Copy composition RGBA bytes directly to JS without cloning `SubtitleComposition`.
    #[wasm_bindgen(js_name = getCompositionRgba)]
    pub fn get_composition_rgba(&self, index: usize) -> Uint8Array {
        self.inner.compositions.get(index).map_or_else(
            || Uint8Array::new_with_length(0),
            |c| Uint8Array::from(c.get_rgba()),
        )
    }

    /// Pointer into WASM linear memory for zero-copy views.
    /// Valid only while this `SubtitleFrame` is alive and before any WASM memory growth.
    #[wasm_bindgen(js_name = getCompositionRgbaPtr)]
    pub fn get_composition_rgba_ptr(&self, index: usize) -> u32 {
        self.inner
            .compositions
            .get(index)
            .map_or(0, |c| c.rgba.as_ptr() as usize as u32)
    }

    /// Byte length of the composition RGBA buffer in WASM linear memory.
    #[wasm_bindgen(js_name = getCompositionRgbaLen)]
    pub fn get_composition_rgba_len(&self, index: usize) -> u32 {
        self.inner
            .compositions
            .get(index)
            .map_or(0, |c| c.rgba.len() as u32)
    }
    #[wasm_bindgen(js_name = getComposition)]
    pub fn get_composition(&self, index: usize) -> Option<SubtitleComposition> {
        self.inner
            .get_composition(index)
            .map(|inner| SubtitleComposition { inner })
    }
}

/// VobSub subtitle parser and renderer exposed to JavaScript.
#[wasm_bindgen]
pub struct VobSubParser {
    inner: core::VobSubParser,
}

#[wasm_bindgen]
impl VobSubParser {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            inner: core::VobSubParser::new(),
        }
    }

    #[wasm_bindgen(js_name = loadFromData)]
    pub fn load_from_data(&mut self, idx_content: &str, sub_data: Vec<u8>) {
        self.inner.load_from_data(idx_content, sub_data);
    }

    #[wasm_bindgen(js_name = loadFromIdx)]
    pub fn load_from_idx(&mut self, idx_content: &str) {
        self.inner.load_from_idx(idx_content);
    }

    #[wasm_bindgen(js_name = attachSubData)]
    pub fn attach_sub_data(&mut self, sub_data: Vec<u8>) {
        self.inner.attach_sub_data(sub_data);
    }

    #[wasm_bindgen(getter, js_name = hasSubData)]
    pub fn has_sub_data(&self) -> bool {
        self.inner.has_sub_data()
    }

    #[wasm_bindgen(js_name = loadFromMks)]
    pub fn load_from_mks(&mut self, mks_data: Vec<u8>) -> Result<(), JsValue> {
        self.inner
            .load_from_mks_owned(mks_data)
            .map_err(|error| JsValue::from_str(&error))
    }

    #[wasm_bindgen(js_name = loadFromSubOnly)]
    pub fn load_from_sub_only(&mut self, sub_data: Vec<u8>) {
        self.inner.load_from_sub_only(sub_data);
    }

    pub fn dispose(&mut self) {
        self.inner.dispose();
    }

    #[wasm_bindgen(getter, js_name = lastRenderIssue)]
    pub fn last_render_issue(&self) -> String {
        self.inner.last_render_issue()
    }

    #[wasm_bindgen(getter)]
    pub fn count(&self) -> usize {
        self.inner.count()
    }

    #[wasm_bindgen(getter, js_name = screenWidth)]
    pub fn screen_width(&self) -> u16 {
        self.inner.screen_width()
    }

    #[wasm_bindgen(getter, js_name = screenHeight)]
    pub fn screen_height(&self) -> u16 {
        self.inner.screen_height()
    }

    #[wasm_bindgen(getter)]
    pub fn language(&self) -> String {
        self.inner.language()
    }

    #[wasm_bindgen(getter, js_name = trackId)]
    pub fn track_id(&self) -> String {
        self.inner.track_id()
    }

    #[wasm_bindgen(getter, js_name = hasIdxMetadata)]
    pub fn has_idx_metadata(&self) -> bool {
        self.inner.has_idx_metadata()
    }

    #[wasm_bindgen(js_name = getTimestamps)]
    pub fn get_timestamps(&self) -> Float64Array {
        timestamps_to_array(self.inner.get_timestamps())
    }

    #[wasm_bindgen(js_name = findIndexAtTimestamp)]
    pub fn find_index_at_timestamp(&mut self, time_ms: f64) -> i32 {
        self.inner.find_index_at_timestamp(time_ms)
    }

    #[wasm_bindgen(js_name = getCueStartTime)]
    pub fn get_cue_start_time(&self, index: usize) -> f64 {
        self.inner.get_cue_start_time(index)
    }

    #[wasm_bindgen(js_name = getCueEndTime)]
    pub fn get_cue_end_time(&mut self, index: usize) -> f64 {
        self.inner.get_cue_end_time(index)
    }

    #[wasm_bindgen(js_name = getCueEndTimes)]
    pub fn get_cue_end_times(&mut self) -> Float64Array {
        timestamps_to_array(self.inner.get_cue_end_times())
    }

    #[wasm_bindgen(js_name = getCueDuration)]
    pub fn get_cue_duration(&mut self, index: usize) -> f64 {
        self.inner.get_cue_duration(index)
    }

    #[wasm_bindgen(js_name = getCueFilePosition)]
    pub fn get_cue_file_position(&self, index: usize) -> f64 {
        self.inner.get_cue_file_position(index)
    }

    #[wasm_bindgen(js_name = getCueFilePositions)]
    pub fn get_cue_file_positions(&self) -> Float64Array {
        timestamps_to_array(self.inner.get_cue_file_positions())
    }

    #[wasm_bindgen(js_name = setSubTotalSize)]
    pub fn set_sub_total_size(&mut self, total_bytes: f64) {
        if total_bytes.is_finite() && total_bytes >= 0.0 {
            self.inner.set_sub_total_size(total_bytes as u64);
        }
    }

    #[wasm_bindgen(getter, js_name = subTotalSize)]
    pub fn sub_total_size(&self) -> f64 {
        self.inner.sub_total_size() as f64
    }

    #[wasm_bindgen(js_name = addSubRange)]
    pub fn add_sub_range(&mut self, start_offset: f64, data: Vec<u8>) {
        if start_offset.is_finite() && start_offset >= 0.0 {
            self.inner.add_sub_range(start_offset as u64, data);
        }
    }

    #[wasm_bindgen(js_name = hasSubRangeForCue)]
    pub fn has_sub_range_for_cue(&self, index: usize) -> bool {
        self.inner.has_sub_range_for_cue(index)
    }

    #[wasm_bindgen(getter, js_name = sparseBytesLoaded)]
    pub fn sparse_bytes_loaded(&self) -> usize {
        self.inner.sparse_bytes_loaded()
    }

    #[wasm_bindgen(js_name = renderAtIndex)]
    pub fn render_at_index(&mut self, index: usize) -> Option<VobSubFrame> {
        self.inner
            .render_cropped_at_index(index)
            .map(|inner| VobSubFrame { inner })
    }

    #[wasm_bindgen(js_name = clearCache)]
    pub fn clear_cache(&mut self) {
        self.inner.clear_cache();
    }

    #[wasm_bindgen(js_name = setDebandEnabled)]
    pub fn set_deband_enabled(&mut self, enabled: bool) {
        self.inner.set_deband_enabled(enabled);
    }

    #[wasm_bindgen(js_name = setDebandThreshold)]
    pub fn set_deband_threshold(&mut self, threshold: f32) {
        self.inner.set_deband_threshold(threshold);
    }

    #[wasm_bindgen(js_name = setDebandRange)]
    pub fn set_deband_range(&mut self, range: u32) {
        self.inner.set_deband_range(range);
    }

    #[wasm_bindgen(getter, js_name = debandEnabled)]
    pub fn deband_enabled(&self) -> bool {
        self.inner.deband_enabled()
    }
}

impl Default for VobSubParser {
    fn default() -> Self {
        Self::new()
    }
}

/// DVB subtitle parser and renderer exposed to JavaScript.
#[wasm_bindgen]
pub struct DvbParser {
    inner: core::DvbParser,
}

#[wasm_bindgen]
impl DvbParser {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            inner: core::DvbParser::new(),
        }
    }

    pub fn parse(&mut self, data: Vec<u8>) -> usize {
        self.inner.parse_owned(data)
    }

    pub fn reset(&mut self) {
        self.inner.reset()
    }

    pub fn feed(&mut self, data: &[u8]) -> usize {
        self.inner.feed(data)
    }

    #[wasm_bindgen(js_name = finishFeed)]
    pub fn finish_feed(&mut self) -> usize {
        self.inner.finish_feed()
    }

    #[wasm_bindgen(getter, js_name = pendingLen)]
    pub fn pending_len(&self) -> usize {
        self.inner.pending_len()
    }

    #[wasm_bindgen(getter)]
    pub fn count(&self) -> usize {
        self.inner.count()
    }

    #[wasm_bindgen(getter, js_name = screenWidth)]
    pub fn screen_width(&self) -> u16 {
        self.inner.screen_width()
    }

    #[wasm_bindgen(getter, js_name = screenHeight)]
    pub fn screen_height(&self) -> u16 {
        self.inner.screen_height()
    }

    #[wasm_bindgen(js_name = getTimestamps)]
    pub fn get_timestamps(&self) -> Float64Array {
        timestamps_to_array(self.inner.get_timestamps())
    }

    #[wasm_bindgen(js_name = getEndTimestamps)]
    pub fn get_end_timestamps(&self) -> Float64Array {
        timestamps_to_array(self.inner.get_end_timestamps())
    }

    /// Get cue start times starting at cue `start`, for incremental updates.
    #[wasm_bindgen(js_name = getTimestampsFrom)]
    pub fn get_timestamps_from(&self, start: usize) -> Float64Array {
        timestamps_to_array(self.inner.get_timestamps_from(start))
    }

    /// Get cue end times starting at cue `start`, for incremental updates.
    #[wasm_bindgen(js_name = getEndTimestampsFrom)]
    pub fn get_end_timestamps_from(&self, start: usize) -> Float64Array {
        timestamps_to_array(self.inner.get_end_timestamps_from(start))
    }

    #[wasm_bindgen(js_name = findIndexAtTimestamp)]
    pub fn find_index_at_timestamp(&self, time_ms: f64) -> i32 {
        self.inner.find_index_at_timestamp(time_ms)
    }

    #[wasm_bindgen(js_name = getCueStartTime)]
    pub fn get_cue_start_time(&self, index: usize) -> f64 {
        self.inner.get_cue_start_time(index)
    }

    #[wasm_bindgen(js_name = getCueEndTime)]
    pub fn get_cue_end_time(&self, index: usize) -> f64 {
        self.inner.get_cue_end_time(index)
    }

    #[wasm_bindgen(js_name = getCueCompositionCount)]
    pub fn get_cue_composition_count(&self, index: usize) -> u32 {
        self.inner.get_cue_composition_count(index)
    }

    #[wasm_bindgen(js_name = getCuePageState)]
    pub fn get_cue_page_state(&self, index: usize) -> i32 {
        self.inner.get_cue_page_state(index)
    }

    #[wasm_bindgen(js_name = renderAtIndex)]
    pub fn render_at_index(&mut self, index: usize) -> Option<SubtitleFrame> {
        self.inner
            .render_cropped_at_index(index)
            .map(|frame| SubtitleFrame {
                inner: dvb_frame_to_subtitle_frame(frame),
            })
    }

    #[wasm_bindgen(getter, js_name = lastRenderIssue)]
    pub fn last_render_issue(&self) -> String {
        self.inner.last_render_issue()
    }

    #[wasm_bindgen(js_name = clearCache)]
    pub fn clear_cache(&mut self) {
        self.inner.clear_cache();
    }
}

impl Default for DvbParser {
    fn default() -> Self {
        Self::new()
    }
}

/// A VobSub subtitle frame.
#[wasm_bindgen]
pub struct VobSubFrame {
    inner: core::VobSubFrame,
}

#[wasm_bindgen]
impl VobSubFrame {
    #[wasm_bindgen(getter, js_name = screenWidth)]
    pub fn screen_width(&self) -> u16 {
        self.inner.screen_width
    }

    #[wasm_bindgen(getter, js_name = screenHeight)]
    pub fn screen_height(&self) -> u16 {
        self.inner.screen_height
    }

    #[wasm_bindgen(getter)]
    pub fn x(&self) -> u16 {
        self.inner.x
    }

    #[wasm_bindgen(getter)]
    pub fn y(&self) -> u16 {
        self.inner.y
    }

    #[wasm_bindgen(getter)]
    pub fn width(&self) -> u16 {
        self.inner.width
    }

    #[wasm_bindgen(getter)]
    pub fn height(&self) -> u16 {
        self.inner.height
    }

    #[wasm_bindgen(js_name = getRgba)]
    pub fn get_rgba(&self) -> Uint8Array {
        Uint8Array::from(self.inner.get_rgba())
    }

    /// Pointer into WASM linear memory for zero-copy views.
    /// Valid only while this `VobSubFrame` is alive and before any WASM memory growth.
    #[wasm_bindgen(js_name = getRgbaPtr)]
    pub fn get_rgba_ptr(&self) -> u32 {
        self.inner.rgba.as_ptr() as usize as u32
    }

    /// Byte length of the RGBA buffer in WASM linear memory.
    #[wasm_bindgen(js_name = getRgbaLen)]
    pub fn get_rgba_len(&self) -> u32 {
        self.inner.rgba.len() as u32
    }
}

/// Subtitle format type.
#[wasm_bindgen]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    Pgs = 0,
    VobSub = 1,
    Dvb = 2,
}

enum ActiveParser {
    None,
    Pgs(Box<core::PgsParser>),
    VobSub(Box<core::VobSubParser>),
    Dvb(Box<core::DvbParser>),
}

/// Unified subtitle renderer for PGS, VobSub, and DVB formats.
#[wasm_bindgen]
pub struct SubtitleRenderer {
    active: ActiveParser,
}

#[wasm_bindgen]
impl SubtitleRenderer {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            active: ActiveParser::None,
        }
    }

    #[wasm_bindgen(js_name = loadPgs)]
    pub fn load_pgs(&mut self, data: Vec<u8>) -> usize {
        self.dispose();
        let mut parser = core::PgsParser::new();
        let count = parser.parse_owned(data);
        self.active = ActiveParser::Pgs(Box::new(parser));
        count
    }

    #[wasm_bindgen(js_name = loadVobSub)]
    pub fn load_vobsub(&mut self, idx_content: &str, sub_data: Vec<u8>) {
        self.dispose();
        let mut parser = core::VobSubParser::new();
        parser.load_from_data(idx_content, sub_data);
        self.active = ActiveParser::VobSub(Box::new(parser));
    }

    #[wasm_bindgen(js_name = loadVobSubMks)]
    pub fn load_vobsub_mks(&mut self, mks_data: Vec<u8>) -> Result<(), JsValue> {
        self.dispose();
        let mut parser = core::VobSubParser::new();
        parser
            .load_from_mks_owned(mks_data)
            .map_err(|error| JsValue::from_str(&error))?;
        self.active = ActiveParser::VobSub(Box::new(parser));
        Ok(())
    }

    #[wasm_bindgen(js_name = loadVobSubOnly)]
    pub fn load_vobsub_only(&mut self, sub_data: Vec<u8>) {
        self.dispose();
        let mut parser = core::VobSubParser::new();
        parser.load_from_sub_only(sub_data);
        self.active = ActiveParser::VobSub(Box::new(parser));
    }

    #[wasm_bindgen(js_name = loadDvb)]
    pub fn load_dvb(&mut self, data: Vec<u8>) -> usize {
        self.dispose();
        let mut parser = core::DvbParser::new();
        let count = parser.parse_owned(data);
        self.active = ActiveParser::Dvb(Box::new(parser));
        count
    }

    #[wasm_bindgen(getter)]
    pub fn format(&self) -> Option<SubtitleFormat> {
        match &self.active {
            ActiveParser::None => None,
            ActiveParser::Pgs(_) => Some(SubtitleFormat::Pgs),
            ActiveParser::VobSub(_) => Some(SubtitleFormat::VobSub),
            ActiveParser::Dvb(_) => Some(SubtitleFormat::Dvb),
        }
    }

    #[wasm_bindgen(getter)]
    pub fn count(&self) -> usize {
        match &self.active {
            ActiveParser::None => 0,
            ActiveParser::Pgs(p) => p.count(),
            ActiveParser::VobSub(p) => p.count(),
            ActiveParser::Dvb(p) => p.count(),
        }
    }

    #[wasm_bindgen(getter, js_name = screenWidth)]
    pub fn screen_width(&self) -> u16 {
        match &self.active {
            ActiveParser::None => 0,
            ActiveParser::Pgs(p) => p.screen_width(),
            ActiveParser::VobSub(p) => p.screen_width(),
            ActiveParser::Dvb(p) => p.screen_width(),
        }
    }

    #[wasm_bindgen(getter, js_name = screenHeight)]
    pub fn screen_height(&self) -> u16 {
        match &self.active {
            ActiveParser::None => 0,
            ActiveParser::Pgs(p) => p.screen_height(),
            ActiveParser::VobSub(p) => p.screen_height(),
            ActiveParser::Dvb(p) => p.screen_height(),
        }
    }

    #[wasm_bindgen(js_name = getCueStartTime)]
    pub fn get_cue_start_time(&mut self, index: usize) -> f64 {
        match &self.active {
            ActiveParser::None => -1.0,
            ActiveParser::Pgs(p) => p.get_cue_start_time(index),
            ActiveParser::VobSub(p) => p.get_cue_start_time(index),
            ActiveParser::Dvb(p) => p.get_cue_start_time(index),
        }
    }

    #[wasm_bindgen(js_name = getCueEndTime)]
    pub fn get_cue_end_time(&mut self, index: usize) -> f64 {
        match &mut self.active {
            ActiveParser::None => -1.0,
            ActiveParser::Pgs(p) => p.get_cue_end_time(index),
            ActiveParser::VobSub(p) => p.get_cue_end_time(index),
            ActiveParser::Dvb(p) => p.get_cue_end_time(index),
        }
    }

    #[wasm_bindgen(js_name = getCueDuration)]
    pub fn get_cue_duration(&mut self, index: usize) -> f64 {
        let start_time = self.get_cue_start_time(index);
        let end_time = self.get_cue_end_time(index);
        if start_time < 0.0 || end_time < 0.0 {
            return -1.0;
        }
        (end_time - start_time).max(0.0)
    }

    #[wasm_bindgen(js_name = getCueCompositionCount)]
    pub fn get_cue_composition_count(&self, index: usize) -> u32 {
        match &self.active {
            ActiveParser::None => 0,
            ActiveParser::Pgs(p) => p.get_cue_composition_count(index),
            ActiveParser::VobSub(p) => u32::from(index < p.count()),
            ActiveParser::Dvb(p) => p.get_cue_composition_count(index),
        }
    }

    #[wasm_bindgen(getter)]
    pub fn language(&self) -> String {
        match &self.active {
            ActiveParser::VobSub(p) => p.language(),
            _ => String::new(),
        }
    }

    #[wasm_bindgen(getter, js_name = trackId)]
    pub fn track_id(&self) -> String {
        match &self.active {
            ActiveParser::VobSub(p) => p.track_id(),
            _ => String::new(),
        }
    }

    #[wasm_bindgen(getter, js_name = hasIdxMetadata)]
    pub fn has_idx_metadata(&self) -> bool {
        match &self.active {
            ActiveParser::VobSub(p) => p.has_idx_metadata(),
            _ => false,
        }
    }

    #[wasm_bindgen(getter, js_name = lastRenderIssue)]
    pub fn last_render_issue(&self) -> String {
        match &self.active {
            ActiveParser::None => String::new(),
            ActiveParser::Pgs(p) => p.last_render_issue(),
            ActiveParser::VobSub(p) => p.last_render_issue(),
            ActiveParser::Dvb(p) => p.last_render_issue(),
        }
    }

    #[wasm_bindgen(js_name = getTimestamps)]
    pub fn get_timestamps(&self) -> Float64Array {
        match &self.active {
            ActiveParser::None => Float64Array::new_with_length(0),
            ActiveParser::Pgs(p) => timestamps_to_array(p.get_timestamps()),
            ActiveParser::VobSub(p) => timestamps_to_array(p.get_timestamps()),
            ActiveParser::Dvb(p) => timestamps_to_array(p.get_timestamps()),
        }
    }

    #[wasm_bindgen(js_name = findIndexAtTimestamp)]
    pub fn find_index_at_timestamp(&mut self, time_ms: f64) -> i32 {
        match &mut self.active {
            ActiveParser::None => -1,
            ActiveParser::Pgs(p) => p.find_index_at_timestamp(time_ms),
            ActiveParser::VobSub(p) => p.find_index_at_timestamp(time_ms),
            ActiveParser::Dvb(p) => p.find_index_at_timestamp(time_ms),
        }
    }

    #[wasm_bindgen(js_name = renderAtIndex)]
    pub fn render_at_index(&mut self, index: usize) -> Option<RenderResult> {
        match &mut self.active {
            ActiveParser::None => None,
            ActiveParser::Pgs(parser) => {
                let frame = parser.render_cropped_at_index(index)?;
                Some(RenderResult {
                    screen_width: frame.width,
                    screen_height: frame.height,
                    compositions: frame.compositions,
                })
            }
            ActiveParser::VobSub(parser) => {
                let frame = parser.render_cropped_at_index(index)?;
                let compositions = if frame.width > 0 && frame.height > 0 && !frame.rgba.is_empty()
                {
                    vec![core::SubtitleComposition {
                        x: frame.x,
                        y: frame.y,
                        width: frame.width,
                        height: frame.height,
                        rgba: frame.rgba,
                    }]
                } else {
                    Vec::new()
                };
                Some(RenderResult {
                    screen_width: frame.screen_width,
                    screen_height: frame.screen_height,
                    compositions,
                })
            }
            ActiveParser::Dvb(parser) => {
                let frame = dvb_frame_to_subtitle_frame(parser.render_cropped_at_index(index)?);
                Some(RenderResult {
                    screen_width: frame.width,
                    screen_height: frame.height,
                    compositions: frame.compositions,
                })
            }
        }
    }

    #[wasm_bindgen(js_name = renderAtTimestamp)]
    pub fn render_at_timestamp(&mut self, time_seconds: f64) -> Option<RenderResult> {
        let index = self.find_index_at_timestamp(time_seconds * 1000.0);
        if index < 0 {
            return None;
        }
        self.render_at_index(index as usize)
    }

    #[wasm_bindgen(js_name = clearCache)]
    pub fn clear_cache(&mut self) {
        match &mut self.active {
            ActiveParser::None => {}
            ActiveParser::Pgs(p) => p.clear_cache(),
            ActiveParser::VobSub(p) => p.clear_cache(),
            ActiveParser::Dvb(p) => p.clear_cache(),
        }
    }

    pub fn dispose(&mut self) {
        self.active = ActiveParser::None;
    }
}

impl Default for SubtitleRenderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Unified render result for PGS, VobSub, and DVB formats.
#[wasm_bindgen]
pub struct RenderResult {
    screen_width: u16,
    screen_height: u16,
    compositions: Vec<core::SubtitleComposition>,
}

#[wasm_bindgen]
impl RenderResult {
    #[wasm_bindgen(getter, js_name = screenWidth)]
    pub fn screen_width(&self) -> u16 {
        self.screen_width
    }

    #[wasm_bindgen(getter, js_name = screenHeight)]
    pub fn screen_height(&self) -> u16 {
        self.screen_height
    }

    #[wasm_bindgen(getter, js_name = compositionCount)]
    pub fn composition_count(&self) -> usize {
        self.compositions.len()
    }

    #[wasm_bindgen(js_name = getCompositionX)]
    pub fn get_composition_x(&self, index: usize) -> u16 {
        self.compositions.get(index).map_or(0, |c| c.x)
    }

    #[wasm_bindgen(js_name = getCompositionY)]
    pub fn get_composition_y(&self, index: usize) -> u16 {
        self.compositions.get(index).map_or(0, |c| c.y)
    }

    #[wasm_bindgen(js_name = getCompositionWidth)]
    pub fn get_composition_width(&self, index: usize) -> u16 {
        self.compositions.get(index).map_or(0, |c| c.width)
    }

    #[wasm_bindgen(js_name = getCompositionHeight)]
    pub fn get_composition_height(&self, index: usize) -> u16 {
        self.compositions.get(index).map_or(0, |c| c.height)
    }

    #[wasm_bindgen(js_name = getCompositionRgba)]
    pub fn get_composition_rgba(&self, index: usize) -> Uint8Array {
        self.compositions.get(index).map_or_else(
            || Uint8Array::new_with_length(0),
            |c| Uint8Array::from(&c.rgba[..]),
        )
    }

    #[wasm_bindgen(js_name = getCompositionRgbaPtr)]
    pub fn get_composition_rgba_ptr(&self, index: usize) -> u32 {
        self.compositions
            .get(index)
            .map_or(0, |c| c.rgba.as_ptr() as usize as u32)
    }

    #[wasm_bindgen(js_name = getCompositionRgbaLen)]
    pub fn get_composition_rgba_len(&self, index: usize) -> u32 {
        self.compositions
            .get(index)
            .map_or(0, |c| c.rgba.len() as u32)
    }
}
