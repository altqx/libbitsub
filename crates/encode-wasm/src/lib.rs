//! Modern-only WASM bindings for `libbitsub/encode` (PGS, VobSub, Matroska `.mks`,
//! DVB-SUB graphical subtitle encoding, text/SRT/WebVTT/ASS rasterization, and
//! cross-format subtitle transcoding).

use js_sys::Uint8Array;
use libbitsub_core as core;
use wasm_bindgen::prelude::*;

#[global_allocator]
static ALLOC: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

/// Initialize the WASM module panic hook once on load.
#[wasm_bindgen(start)]
pub fn init() {
    #[cfg(feature = "console_error_panic_hook")]
    console_error_panic_hook::set_once();
}

fn err_js(msg: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&msg.to_string())
}

fn decode_pgs_fps(code: u8) -> Result<core::PgsFrameRate, JsValue> {
    match code {
        0 | 0x10 => Ok(core::PgsFrameRate::Fps23_976),
        1 | 0x20 => Ok(core::PgsFrameRate::Fps24),
        2 | 0x30 => Ok(core::PgsFrameRate::Fps25),
        3 | 0x40 => Ok(core::PgsFrameRate::Fps29_97),
        4 | 0x60 => Ok(core::PgsFrameRate::Fps50),
        5 | 0x70 => Ok(core::PgsFrameRate::Fps59_94),
        6 | 0x80 => Ok(core::PgsFrameRate::Fps60),
        _ => Err(err_js(format!("invalid PGS frame rate code: {code}"))),
    }
}

fn decode_color_matrix(code: u8) -> Result<core::ColorMatrix, JsValue> {
    match code {
        0 => Ok(core::ColorMatrix::Auto),
        1 => Ok(core::ColorMatrix::Bt709Limited),
        2 => Ok(core::ColorMatrix::Bt601Limited),
        3 => Ok(core::ColorMatrix::Bt601Full),
        _ => Err(err_js(format!("invalid color matrix code: {code}"))),
    }
}

fn decode_dither_mode(code: u8) -> Result<core::DitherMode, JsValue> {
    match code {
        0 => Ok(core::DitherMode::None),
        1 => Ok(core::DitherMode::FloydSteinberg),
        _ => Err(err_js(format!("invalid dither mode code: {code}"))),
    }
}

fn decode_timeline_mode(code: u8) -> Result<core::TimelineMode, JsValue> {
    match code {
        0 => Ok(core::TimelineMode::FlattenOverlaps),
        1 => Ok(core::TimelineMode::RejectOverlaps),
        _ => Err(err_js(format!("invalid timeline mode code: {code}"))),
    }
}

fn decode_dvb_bit_depth(bits: u8) -> Result<core::DvbBitDepth, JsValue> {
    match bits {
        2 => Ok(core::DvbBitDepth::Bits2),
        4 => Ok(core::DvbBitDepth::Bits4),
        8 => Ok(core::DvbBitDepth::Bits8),
        _ => Err(err_js(format!(
            "invalid DVB bit depth: {bits} (expected 2, 4, or 8)"
        ))),
    }
}

fn decode_dvb_framing(code: u8) -> Result<core::DvbFraming, JsValue> {
    match code {
        0 => Ok(core::DvbFraming::Pes),
        1 => Ok(core::DvbFraming::Dv),
        2 => Ok(core::DvbFraming::Raw),
        _ => Err(err_js(format!("invalid DVB framing code: {code}"))),
    }
}

fn decode_emit_dds(mode: i8) -> Option<bool> {
    if mode < 0 { None } else { Some(mode != 0) }
}

fn decode_text_format(code: u8) -> Result<Option<core::TextFormat>, JsValue> {
    match code {
        0 => Ok(None),
        1 => Ok(Some(core::TextFormat::Srt)),
        2 => Ok(Some(core::TextFormat::Vtt)),
        3 => Ok(Some(core::TextFormat::Ass)),
        4 => Ok(Some(core::TextFormat::Plain)),
        _ => Err(err_js(format!("invalid text format code: {code}"))),
    }
}

fn decode_border_style_str(code: u8) -> Result<core::BorderStyle, String> {
    match code {
        1 => Ok(core::BorderStyle::OutlineAndShadow),
        3 => Ok(core::BorderStyle::OpaqueBox),
        4 => Ok(core::BorderStyle::OpaqueBoxNoShadow),
        _ => Err(format!(
            "invalid border style code: {code} (expected 1, 3, or 4)"
        )),
    }
}

fn decode_border_style(code: u8) -> Result<core::BorderStyle, JsValue> {
    decode_border_style_str(code).map_err(err_js)
}

#[allow(clippy::too_many_arguments)]
fn apply_style_layout(
    st: &mut core::TextStyle,
    alignment: u8,
    margin_l: f32,
    margin_r: f32,
    margin_v: f32,
    border_style_code: u8,
    outline_x: f32,
    outline_y: f32,
    shadow_x: f32,
    shadow_y: f32,
) -> Result<(), String> {
    let border_style = decode_border_style_str(border_style_code)?;
    st.alignment = alignment.clamp(1, 9);
    st.margin_l = margin_l;
    st.margin_r = margin_r;
    st.margin_v = margin_v;
    st.border_style = border_style;
    st.outline_x = outline_x;
    st.outline_y = outline_y;
    st.shadow_x = shadow_x;
    st.shadow_y = shadow_y;
    Ok(())
}

fn decode_rgba_u32(packed: u32) -> core::AssColor {
    core::AssColor::rgba(
        ((packed >> 24) & 0xFF) as u8,
        ((packed >> 16) & 0xFF) as u8,
        ((packed >> 8) & 0xFF) as u8,
        (packed & 0xFF) as u8,
    )
}

fn decode_global_palette_rgb(opt: Option<Vec<u8>>) -> Result<Option<[[u8; 3]; 16]>, JsValue> {
    let Some(bytes) = opt else {
        return Ok(None);
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() != 48 {
        return Err(err_js(format!(
            "VobSub global palette must be 48 RGB bytes (16 * 3), got {}",
            bytes.len()
        )));
    }
    let mut palette = [[0u8; 3]; 16];
    for (i, chunk) in bytes.chunks_exact(3).enumerate() {
        palette[i] = [chunk[0], chunk[1], chunk[2]];
    }
    Ok(Some(palette))
}

fn encode_palette_rgb(palette: &[[u8; 3]; 16]) -> Uint8Array {
    let mut flat = Vec::with_capacity(48);
    for entry in palette {
        flat.extend_from_slice(entry);
    }
    Uint8Array::from(flat.as_slice())
}

fn decode_indexed_palette(palette_rgba: &[u8]) -> Result<Vec<[u8; 4]>, JsValue> {
    if palette_rgba.is_empty() || palette_rgba.len() % 4 != 0 || palette_rgba.len() > 256 * 4 {
        return Err(err_js(format!(
            "indexed palette must be a non-empty multiple of 4 bytes up to 1024 bytes, got {}",
            palette_rgba.len()
        )));
    }
    Ok(palette_rgba
        .chunks_exact(4)
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect())
}

fn build_pgs_options(
    width: u16,
    height: u16,
    fps_code: u8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    strict_bluray: bool,
    palette_fade_fps: f32,
) -> Result<core::PgsEncodeOptions, JsValue> {
    let fade_fps = if palette_fade_fps.is_finite() && palette_fade_fps > 0.0 {
        Some(palette_fade_fps)
    } else {
        None
    };
    Ok(core::PgsEncodeOptions {
        screen_width: width,
        screen_height: height,
        frame_rate: decode_pgs_fps(fps_code)?,
        color_matrix: decode_color_matrix(matrix_code)?,
        dither: decode_dither_mode(dither_code)?,
        timeline_mode: decode_timeline_mode(timeline_code)?,
        strict_bluray,
        palette_fade_fps: fade_fps,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_vobsub_options(
    width: u16,
    height: u16,
    language: &str,
    track_index: u8,
    global_palette_rgb_opt: Option<Vec<u8>>,
    dither_code: u8,
    timeline_code: u8,
    allow_chg_colcon: bool,
    even_height: bool,
    max_spu_bytes: usize,
) -> Result<core::VobSubEncodeOptions, JsValue> {
    let max_spu = if max_spu_bytes == 0 {
        core::DEFAULT_MAX_SPU_BYTES
    } else {
        max_spu_bytes
    };
    Ok(core::VobSubEncodeOptions {
        screen_width: width,
        screen_height: height,
        language: if language.trim().is_empty() {
            "en".to_string()
        } else {
            language.to_string()
        },
        track_index,
        palette: decode_global_palette_rgb(global_palette_rgb_opt)?,
        dither: decode_dither_mode(dither_code)?,
        timeline_mode: decode_timeline_mode(timeline_code)?,
        allow_chg_colcon,
        even_height,
        max_spu_bytes: max_spu,
    })
}

fn build_mks_options(
    muxing_app: &str,
    writing_app: &str,
    zlib_default: bool,
) -> core::MksEncodeOptions {
    let mut opts = core::MksEncodeOptions::default();
    if !muxing_app.is_empty() {
        opts.muxing_app = muxing_app.to_string();
    }
    if !writing_app.is_empty() {
        opts.writing_app = writing_app.to_string();
    }
    opts.default_compression = if zlib_default {
        core::MksCompression::Zlib
    } else {
        core::MksCompression::None
    };
    opts
}

#[allow(clippy::too_many_arguments)]
fn build_dvb_options(
    width: u16,
    height: u16,
    bit_depth: u8,
    framing: u8,
    page_id: u16,
    emit_dds_mode: i8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    even_height: bool,
) -> Result<core::DvbEncodeOptions, JsValue> {
    Ok(core::DvbEncodeOptions {
        screen_width: width,
        screen_height: height,
        bit_depth: decode_dvb_bit_depth(bit_depth)?,
        framing: decode_dvb_framing(framing)?,
        page_id,
        emit_dds: decode_emit_dds(emit_dds_mode),
        color_matrix: decode_color_matrix(matrix_code)?,
        dither: decode_dither_mode(dither_code)?,
        timeline_mode: decode_timeline_mode(timeline_code)?,
        even_height,
    })
}

struct PendingCue {
    start_ms: u32,
    end_ms: u32,
    forced: bool,
    fade: Option<core::FadeSpec>,
    regions: Vec<core::EncodeRegion>,
}

impl PendingCue {
    fn new(start_ms: u32, end_ms: u32, forced: bool, fade_in_ms: u32, fade_out_ms: u32) -> Self {
        let fade = if fade_in_ms > 0 || fade_out_ms > 0 {
            Some(core::FadeSpec {
                fade_in_ms,
                fade_out_ms,
            })
        } else {
            None
        };
        Self {
            start_ms,
            end_ms,
            forced,
            fade,
            regions: Vec::new(),
        }
    }

    fn into_encode_cue(self) -> core::EncodeCue {
        core::EncodeCue {
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            regions: self.regions,
            forced: self.forced,
            fade: self.fade,
        }
    }
}

/// Stateful and incremental Blu-ray PGS (`.sup`) encoder.
#[wasm_bindgen]
pub struct WasmPgsEncoder {
    encoder: Option<core::PgsEncoder>,
    pending_cue: Option<PendingCue>,
}

#[wasm_bindgen]
impl WasmPgsEncoder {
    #[wasm_bindgen(constructor)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        width: u16,
        height: u16,
        fps_code: u8,
        matrix_code: u8,
        dither_code: u8,
        timeline_code: u8,
        strict_bluray: bool,
        palette_fade_fps: f32,
    ) -> Result<WasmPgsEncoder, JsValue> {
        let options = build_pgs_options(
            width,
            height,
            fps_code,
            matrix_code,
            dither_code,
            timeline_code,
            strict_bluray,
            palette_fade_fps,
        )?;
        let encoder = core::PgsEncoder::new(options).map_err(err_js)?;
        Ok(Self {
            encoder: Some(encoder),
            pending_cue: None,
        })
    }

    #[wasm_bindgen(js_name = beginCue)]
    pub fn begin_cue(
        &mut self,
        start_ms: u32,
        end_ms: u32,
        forced: bool,
        fade_in_ms: u32,
        fade_out_ms: u32,
    ) -> Result<(), JsValue> {
        if self.encoder.is_none() {
            return Err(err_js("WasmPgsEncoder already finished"));
        }
        self.pending_cue = Some(PendingCue::new(
            start_ms,
            end_ms,
            forced,
            fade_in_ms,
            fade_out_ms,
        ));
        Ok(())
    }

    #[wasm_bindgen(js_name = addRgbaRegion)]
    pub fn add_rgba_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addRgbaRegion()"))?;
        cue.regions
            .push(core::EncodeRegion::from_rgba(x, y, w, h, rgba.to_vec()));
        Ok(())
    }

    #[wasm_bindgen(js_name = addIndexedRegion)]
    pub fn add_indexed_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        indices: &[u8],
        palette_rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addIndexedRegion()"))?;
        let palette = decode_indexed_palette(palette_rgba)?;
        cue.regions.push(core::EncodeRegion::from_indexed(
            x,
            y,
            w,
            h,
            indices.to_vec(),
            palette,
        ));
        Ok(())
    }

    #[wasm_bindgen(js_name = commitCue)]
    pub fn commit_cue(&mut self) -> Result<(), JsValue> {
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| err_js("WasmPgsEncoder already finished"))?;
        let cue = self
            .pending_cue
            .take()
            .ok_or_else(|| err_js("call beginCue() before commitCue()"))?;
        encoder.add_cue(cue.into_encode_cue()).map_err(err_js)
    }

    /// Incrementally encode the pending cue into complete PGS `.sup` bytes right now.
    #[wasm_bindgen(js_name = encodeCueNow)]
    pub fn encode_cue_now(&mut self) -> Result<Uint8Array, JsValue> {
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| err_js("WasmPgsEncoder already finished"))?;
        let cue = self
            .pending_cue
            .take()
            .ok_or_else(|| err_js("call beginCue() before encodeCueNow()"))?;
        let bytes = encoder
            .encode_cue_bytes(&cue.into_encode_cue())
            .map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    pub fn finish(&mut self) -> Result<Uint8Array, JsValue> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| err_js("WasmPgsEncoder already finished"))?;
        self.pending_cue = None;
        let bytes = encoder.finish().map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }
}

/// Complete encoded VobSub `.idx` + `.sub` + 16-entry RGB palette result.
#[wasm_bindgen]
pub struct WasmEncodedVobSub {
    inner: core::EncodedVobSub,
}

#[wasm_bindgen]
impl WasmEncodedVobSub {
    #[wasm_bindgen(getter)]
    pub fn idx(&self) -> String {
        self.inner.idx.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn sub(&self) -> Uint8Array {
        Uint8Array::from(self.inner.sub.as_slice())
    }

    #[wasm_bindgen(getter)]
    pub fn palette(&self) -> Uint8Array {
        encode_palette_rgb(&self.inner.palette)
    }
}

/// Container-ready raw `S_VOBSUB` track (`CodecPrivate` + raw SPU packets).
#[wasm_bindgen]
pub struct WasmRawVobSubTrack {
    inner: core::RawVobSubTrack,
}

#[wasm_bindgen]
impl WasmRawVobSubTrack {
    #[wasm_bindgen(getter, js_name = codecPrivate)]
    pub fn codec_private(&self) -> String {
        self.inner.codec_private.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn palette(&self) -> Uint8Array {
        encode_palette_rgb(&self.inner.palette)
    }

    #[wasm_bindgen(getter)]
    pub fn language(&self) -> String {
        self.inner.language.clone()
    }

    #[wasm_bindgen(getter, js_name = packetCount)]
    pub fn packet_count(&self) -> usize {
        self.inner.packets.len()
    }

    #[wasm_bindgen(js_name = getPacketStartMs)]
    pub fn get_packet_start_ms(&self, index: usize) -> u32 {
        self.inner.packets.get(index).map_or(0, |p| p.start_ms)
    }

    #[wasm_bindgen(js_name = getPacketDurationMs)]
    pub fn get_packet_duration_ms(&self, index: usize) -> u32 {
        self.inner.packets.get(index).map_or(0, |p| p.duration_ms)
    }

    #[wasm_bindgen(js_name = getPacketForced)]
    pub fn get_packet_forced(&self, index: usize) -> bool {
        self.inner.packets.get(index).is_some_and(|p| p.forced)
    }

    #[wasm_bindgen(js_name = getPacketSpu)]
    pub fn get_packet_spu(&self, index: usize) -> Uint8Array {
        self.inner.packets.get(index).map_or_else(
            || Uint8Array::new_with_length(0),
            |p| Uint8Array::from(p.spu.as_slice()),
        )
    }
}

/// Stateful VobSub (`.idx` + `.sub`) and raw `S_VOBSUB` track encoder.
#[wasm_bindgen]
pub struct WasmVobSubEncoder {
    encoder: Option<core::VobSubEncoder>,
    pending_cue: Option<PendingCue>,
}

#[wasm_bindgen]
impl WasmVobSubEncoder {
    #[wasm_bindgen(constructor)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        width: u16,
        height: u16,
        language: &str,
        track_index: u8,
        global_palette_rgb_opt: Option<Vec<u8>>,
        dither_code: u8,
        timeline_code: u8,
        allow_chg_colcon: bool,
        even_height: bool,
        max_spu_bytes: usize,
    ) -> Result<WasmVobSubEncoder, JsValue> {
        let options = build_vobsub_options(
            width,
            height,
            language,
            track_index,
            global_palette_rgb_opt,
            dither_code,
            timeline_code,
            allow_chg_colcon,
            even_height,
            max_spu_bytes,
        )?;
        Ok(Self {
            encoder: Some(core::VobSubEncoder::new(options)),
            pending_cue: None,
        })
    }

    #[wasm_bindgen(js_name = beginCue)]
    pub fn begin_cue(&mut self, start_ms: u32, end_ms: u32, forced: bool) -> Result<(), JsValue> {
        if self.encoder.is_none() {
            return Err(err_js("WasmVobSubEncoder already finished"));
        }
        self.pending_cue = Some(PendingCue::new(start_ms, end_ms, forced, 0, 0));
        Ok(())
    }

    #[wasm_bindgen(js_name = addRgbaRegion)]
    pub fn add_rgba_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addRgbaRegion()"))?;
        cue.regions
            .push(core::EncodeRegion::from_rgba(x, y, w, h, rgba.to_vec()));
        Ok(())
    }

    #[wasm_bindgen(js_name = addIndexedRegion)]
    pub fn add_indexed_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        indices: &[u8],
        palette_rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addIndexedRegion()"))?;
        let palette = decode_indexed_palette(palette_rgba)?;
        cue.regions.push(core::EncodeRegion::from_indexed(
            x,
            y,
            w,
            h,
            indices.to_vec(),
            palette,
        ));
        Ok(())
    }

    #[wasm_bindgen(js_name = commitCue)]
    pub fn commit_cue(&mut self) -> Result<(), JsValue> {
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| err_js("WasmVobSubEncoder already finished"))?;
        let cue = self
            .pending_cue
            .take()
            .ok_or_else(|| err_js("call beginCue() before commitCue()"))?;
        encoder.add_cue(cue.into_encode_cue());
        Ok(())
    }

    pub fn finish(&mut self) -> Result<WasmEncodedVobSub, JsValue> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| err_js("WasmVobSubEncoder already finished"))?;
        self.pending_cue = None;
        let inner = encoder.finish().map_err(err_js)?;
        Ok(WasmEncodedVobSub { inner })
    }

    #[wasm_bindgen(js_name = finishRawTrack)]
    pub fn finish_raw_track(&mut self) -> Result<WasmRawVobSubTrack, JsValue> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| err_js("WasmVobSubEncoder already finished"))?;
        self.pending_cue = None;
        let inner = encoder.finish_raw_track().map_err(err_js)?;
        Ok(WasmRawVobSubTrack { inner })
    }
}

struct PendingMksTrack {
    options: core::VobSubEncodeOptions,
    track_name: Option<String>,
    language_bcp47: Option<String>,
    is_default: bool,
    is_forced: bool,
    compression: core::MksCompression,
    cues: Vec<core::EncodeCue>,
}

/// Stateful Matroska `.mks` (`S_VOBSUB`) multi-track container encoder.
#[wasm_bindgen]
pub struct WasmMksEncoder {
    encoder: Option<core::MksEncoder>,
    pending_track: Option<PendingMksTrack>,
    pending_cue: Option<PendingCue>,
}

#[wasm_bindgen]
impl WasmMksEncoder {
    #[wasm_bindgen(constructor)]
    pub fn new(muxing_app: &str, writing_app: &str, zlib_default: bool) -> WasmMksEncoder {
        let opts = build_mks_options(muxing_app, writing_app, zlib_default);
        Self {
            encoder: Some(core::MksEncoder::new(opts)),
            pending_track: None,
            pending_cue: None,
        }
    }

    #[wasm_bindgen(js_name = beginTrack)]
    #[allow(clippy::too_many_arguments)]
    pub fn begin_track(
        &mut self,
        width: u16,
        height: u16,
        language: &str,
        track_name: Option<String>,
        language_bcp47: Option<String>,
        is_default: bool,
        is_forced: bool,
        use_zlib: bool,
        global_palette_rgb_opt: Option<Vec<u8>>,
        dither_code: u8,
        timeline_code: u8,
        allow_chg_colcon: bool,
        even_height: bool,
        max_spu_bytes: Option<usize>,
    ) -> Result<(), JsValue> {
        if self.encoder.is_none() {
            return Err(err_js("WasmMksEncoder already finished"));
        }
        let options = build_vobsub_options(
            width,
            height,
            language,
            0,
            global_palette_rgb_opt,
            dither_code,
            timeline_code,
            allow_chg_colcon,
            even_height,
            max_spu_bytes.unwrap_or(core::DEFAULT_MAX_SPU_BYTES),
        )?;
        self.pending_cue = None;
        self.pending_track = Some(PendingMksTrack {
            options,
            track_name,
            language_bcp47,
            is_default,
            is_forced,
            compression: if use_zlib {
                core::MksCompression::Zlib
            } else {
                core::MksCompression::None
            },
            cues: Vec::new(),
        });
        Ok(())
    }

    #[wasm_bindgen(js_name = beginCue)]
    pub fn begin_cue(&mut self, start_ms: u32, end_ms: u32, forced: bool) -> Result<(), JsValue> {
        if self.pending_track.is_none() {
            return Err(err_js("call beginTrack() before beginCue()"));
        }
        self.pending_cue = Some(PendingCue::new(start_ms, end_ms, forced, 0, 0));
        Ok(())
    }

    #[wasm_bindgen(js_name = addRgbaRegion)]
    pub fn add_rgba_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addRgbaRegion()"))?;
        cue.regions
            .push(core::EncodeRegion::from_rgba(x, y, w, h, rgba.to_vec()));
        Ok(())
    }

    #[wasm_bindgen(js_name = addIndexedRegion)]
    pub fn add_indexed_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        indices: &[u8],
        palette_rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addIndexedRegion()"))?;
        let palette = decode_indexed_palette(palette_rgba)?;
        cue.regions.push(core::EncodeRegion::from_indexed(
            x,
            y,
            w,
            h,
            indices.to_vec(),
            palette,
        ));
        Ok(())
    }

    #[wasm_bindgen(js_name = commitCue)]
    pub fn commit_cue(&mut self) -> Result<(), JsValue> {
        let track = self
            .pending_track
            .as_mut()
            .ok_or_else(|| err_js("call beginTrack() before commitCue()"))?;
        let cue = self
            .pending_cue
            .take()
            .ok_or_else(|| err_js("call beginCue() before commitCue()"))?;
        track.cues.push(cue.into_encode_cue());
        Ok(())
    }

    #[wasm_bindgen(js_name = commitTrack)]
    pub fn commit_track(&mut self) -> Result<(), JsValue> {
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| err_js("WasmMksEncoder already finished"))?;
        let track = self
            .pending_track
            .take()
            .ok_or_else(|| err_js("call beginTrack() before commitTrack()"))?;
        self.pending_cue = None;
        encoder
            .add_track(core::MksTrackInput {
                cues: track.cues,
                options: track.options,
                track_name: track.track_name,
                language_bcp47: track.language_bcp47,
                is_default: track.is_default,
                is_forced: track.is_forced,
                compression: track.compression,
            })
            .map_err(err_js)
    }

    pub fn finish(&mut self) -> Result<Uint8Array, JsValue> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| err_js("WasmMksEncoder already finished"))?;
        self.pending_track = None;
        self.pending_cue = None;
        let bytes = encoder.finish().map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }
}

/// Collection of timed raw DVB-SUB PES data-field packets.
#[wasm_bindgen]
pub struct WasmDvbRawPackets {
    packets: Vec<core::DvbRawCuePacket>,
}

#[wasm_bindgen]
impl WasmDvbRawPackets {
    #[wasm_bindgen(getter)]
    pub fn count(&self) -> usize {
        self.packets.len()
    }

    #[wasm_bindgen(js_name = getPtsMs)]
    pub fn get_pts_ms(&self, index: usize) -> u32 {
        self.packets.get(index).map_or(0, |p| p.pts_ms)
    }

    #[wasm_bindgen(js_name = getPayload)]
    pub fn get_payload(&self, index: usize) -> Uint8Array {
        self.packets.get(index).map_or_else(
            || Uint8Array::new_with_length(0),
            |p| Uint8Array::from(p.payload.as_slice()),
        )
    }

    #[wasm_bindgen(js_name = getSegmentsOnly)]
    pub fn get_segments_only(&self, index: usize) -> Uint8Array {
        self.packets.get(index).map_or_else(
            || Uint8Array::new_with_length(0),
            |p| Uint8Array::from(p.segments_only()),
        )
    }
}

/// Stateful and incremental ETSI EN 300 743 DVB-SUB encoder.
#[wasm_bindgen]
pub struct WasmDvbEncoder {
    encoder: Option<core::DvbEncoder>,
    pending_cue: Option<PendingCue>,
}

#[wasm_bindgen]
impl WasmDvbEncoder {
    #[wasm_bindgen(constructor)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        width: u16,
        height: u16,
        bit_depth: u8,
        framing: u8,
        page_id: u16,
        emit_dds_mode: i8,
        matrix_code: u8,
        dither_code: u8,
        timeline_code: u8,
        even_height: bool,
    ) -> Result<WasmDvbEncoder, JsValue> {
        let options = build_dvb_options(
            width,
            height,
            bit_depth,
            framing,
            page_id,
            emit_dds_mode,
            matrix_code,
            dither_code,
            timeline_code,
            even_height,
        )?;
        let encoder = core::DvbEncoder::new(options).map_err(err_js)?;
        Ok(Self {
            encoder: Some(encoder),
            pending_cue: None,
        })
    }

    #[wasm_bindgen(js_name = beginCue)]
    pub fn begin_cue(&mut self, start_ms: u32, end_ms: u32, forced: bool) -> Result<(), JsValue> {
        if self.encoder.is_none() {
            return Err(err_js("WasmDvbEncoder already finished"));
        }
        self.pending_cue = Some(PendingCue::new(start_ms, end_ms, forced, 0, 0));
        Ok(())
    }

    #[wasm_bindgen(js_name = addRgbaRegion)]
    pub fn add_rgba_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addRgbaRegion()"))?;
        cue.regions
            .push(core::EncodeRegion::from_rgba(x, y, w, h, rgba.to_vec()));
        Ok(())
    }

    #[wasm_bindgen(js_name = addIndexedRegion)]
    pub fn add_indexed_region(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        indices: &[u8],
        palette_rgba: &[u8],
    ) -> Result<(), JsValue> {
        let cue = self
            .pending_cue
            .as_mut()
            .ok_or_else(|| err_js("call beginCue() before addIndexedRegion()"))?;
        let palette = decode_indexed_palette(palette_rgba)?;
        cue.regions.push(core::EncodeRegion::from_indexed(
            x,
            y,
            w,
            h,
            indices.to_vec(),
            palette,
        ));
        Ok(())
    }

    #[wasm_bindgen(js_name = commitCue)]
    pub fn commit_cue(&mut self) -> Result<(), JsValue> {
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| err_js("WasmDvbEncoder already finished"))?;
        let cue = self
            .pending_cue
            .take()
            .ok_or_else(|| err_js("call beginCue() before commitCue()"))?;
        encoder.add_cue(cue.into_encode_cue()).map_err(err_js)
    }

    /// Incrementally encode the pending cue into framed DVB-SUB bytes right now.
    #[wasm_bindgen(js_name = encodeCueNow)]
    pub fn encode_cue_now(&mut self) -> Result<Uint8Array, JsValue> {
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| err_js("WasmDvbEncoder already finished"))?;
        let cue = self
            .pending_cue
            .take()
            .ok_or_else(|| err_js("call beginCue() before encodeCueNow()"))?;
        let bytes = encoder
            .encode_cue_bytes(&cue.into_encode_cue())
            .map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    pub fn finish(&mut self) -> Result<Uint8Array, JsValue> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| err_js("WasmDvbEncoder already finished"))?;
        self.pending_cue = None;
        let bytes = encoder.finish().map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    #[wasm_bindgen(js_name = finishRawPackets)]
    pub fn finish_raw_packets(&mut self) -> Result<WasmDvbRawPackets, JsValue> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| err_js("WasmDvbEncoder already finished"))?;
        self.pending_cue = None;
        let packets = encoder.finish_raw_packets().map_err(err_js)?;
        Ok(WasmDvbRawPackets { packets })
    }
}

/// Rasterized RGBA cues returned by `WasmTextSubtitleEngine::renderTextToCues`.
#[wasm_bindgen]
pub struct WasmRenderedCues {
    cues: Vec<core::EncodeCue>,
}

#[wasm_bindgen]
impl WasmRenderedCues {
    #[wasm_bindgen(getter, js_name = cueCount)]
    pub fn cue_count(&self) -> usize {
        self.cues.len()
    }

    #[wasm_bindgen(js_name = getCueStartMs)]
    pub fn get_cue_start_ms(&self, index: usize) -> u32 {
        self.cues.get(index).map_or(0, |c| c.start_ms)
    }

    #[wasm_bindgen(js_name = getCueEndMs)]
    pub fn get_cue_end_ms(&self, index: usize) -> u32 {
        self.cues.get(index).map_or(0, |c| c.end_ms)
    }

    #[wasm_bindgen(js_name = getCueForced)]
    pub fn get_cue_forced(&self, index: usize) -> bool {
        self.cues.get(index).is_some_and(|c| c.forced)
    }

    #[wasm_bindgen(js_name = getCueFadeInMs)]
    pub fn get_cue_fade_in_ms(&self, index: usize) -> u32 {
        self.cues
            .get(index)
            .and_then(|c| c.fade)
            .map_or(0, |f| f.fade_in_ms)
    }

    #[wasm_bindgen(js_name = getCueFadeOutMs)]
    pub fn get_cue_fade_out_ms(&self, index: usize) -> u32 {
        self.cues
            .get(index)
            .and_then(|c| c.fade)
            .map_or(0, |f| f.fade_out_ms)
    }

    #[wasm_bindgen(js_name = getCueRegionCount)]
    pub fn get_cue_region_count(&self, index: usize) -> usize {
        self.cues.get(index).map_or(0, |c| c.regions.len())
    }

    #[wasm_bindgen(js_name = getRegionX)]
    pub fn get_region_x(&self, cue_index: usize, region_index: usize) -> u16 {
        self.cues
            .get(cue_index)
            .and_then(|c| c.regions.get(region_index))
            .map_or(0, |r| r.x)
    }

    #[wasm_bindgen(js_name = getRegionY)]
    pub fn get_region_y(&self, cue_index: usize, region_index: usize) -> u16 {
        self.cues
            .get(cue_index)
            .and_then(|c| c.regions.get(region_index))
            .map_or(0, |r| r.y)
    }

    #[wasm_bindgen(js_name = getRegionWidth)]
    pub fn get_region_width(&self, cue_index: usize, region_index: usize) -> u16 {
        self.cues
            .get(cue_index)
            .and_then(|c| c.regions.get(region_index))
            .map_or(0, |r| r.width)
    }

    #[wasm_bindgen(js_name = getRegionHeight)]
    pub fn get_region_height(&self, cue_index: usize, region_index: usize) -> u16 {
        self.cues
            .get(cue_index)
            .and_then(|c| c.regions.get(region_index))
            .map_or(0, |r| r.height)
    }

    #[wasm_bindgen(js_name = getRegionRgba)]
    pub fn get_region_rgba(&self, cue_index: usize, region_index: usize) -> Uint8Array {
        self.cues
            .get(cue_index)
            .and_then(|c| c.regions.get(region_index))
            .map_or_else(
                || Uint8Array::new_with_length(0),
                |r| {
                    let rgba = r.pixels.to_rgba();
                    Uint8Array::from(rgba.as_slice())
                },
            )
    }
}

/// Pure-Rust WASM text subtitle parser (SRT, WebVTT, full ASS/SSA) and rasterizer.
#[wasm_bindgen]
pub struct WasmTextSubtitleEngine {
    engine: core::TextSubtitleEngine,
    render_options: core::TextRenderOptions,
    plain_cues: Vec<core::PlainTextCue>,
    staged_cue_style: Option<core::TextStyle>,
}

impl Default for WasmTextSubtitleEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl WasmTextSubtitleEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> WasmTextSubtitleEngine {
        Self {
            engine: core::TextSubtitleEngine::new(),
            render_options: core::TextRenderOptions::default(),
            plain_cues: Vec::new(),
            staged_cue_style: None,
        }
    }

    /// Register raw `.ttf`, `.otf`, or `.ttc` font bytes into the in-memory font database.
    #[wasm_bindgen(js_name = addFontData)]
    pub fn add_font_data(&mut self, bytes: &[u8]) -> usize {
        self.engine.add_font_data(bytes.to_vec())
    }

    /// Number of font faces currently loaded in the engine.
    #[wasm_bindgen(js_name = fontCount)]
    pub fn font_count(&self) -> usize {
        self.engine.font_count()
    }

    /// Reset default style, fallback families, and render options to defaults.
    #[wasm_bindgen(js_name = resetRenderOptions)]
    pub fn reset_render_options(&mut self) {
        self.render_options = core::TextRenderOptions::default();
    }

    /// Configure animation sampling FPS (`< 0` or `NaN` = auto, `0` = static midpoint snapshot,
    /// `> 0` = explicit FPS) and simple `\fad` PGS palette optimization.
    #[wasm_bindgen(js_name = setRenderConfig)]
    pub fn set_render_config(&mut self, animation_fps: f32, optimize_simple_fade: bool) {
        self.render_options.animation_fps = if animation_fps.is_finite() && animation_fps >= 0.0 {
            Some(animation_fps)
        } else {
            None
        };
        self.render_options.optimize_simple_fade = optimize_simple_fade;
    }

    #[wasm_bindgen(js_name = clearFallbackFontFamilies)]
    pub fn clear_fallback_font_families(&mut self) {
        self.render_options.fallback_font_families.clear();
    }

    #[wasm_bindgen(js_name = addFallbackFontFamily)]
    pub fn add_fallback_font_family(&mut self, family: &str) {
        let trimmed = family.trim();
        if !trimmed.is_empty() {
            self.render_options
                .fallback_font_families
                .push(trimmed.to_string());
        }
    }

    #[wasm_bindgen(js_name = setDefaultStyleFont)]
    pub fn set_default_style_font(
        &mut self,
        font_name: &str,
        font_size: f32,
        bold: u16,
        italic: bool,
        underline: bool,
        strikeout: bool,
    ) {
        let st = &mut self.render_options.default_style;
        if !font_name.is_empty() {
            st.font_name = font_name.to_string();
        }
        if font_size.is_finite() && font_size > 0.0 {
            st.font_size = font_size;
        }
        st.bold = bold;
        st.italic = italic;
        st.underline = underline;
        st.strikeout = strikeout;
    }

    #[wasm_bindgen(js_name = setDefaultStyleColors)]
    pub fn set_default_style_colors(
        &mut self,
        primary_rgba: u32,
        secondary_rgba: u32,
        outline_rgba: u32,
        back_rgba: u32,
    ) {
        let st = &mut self.render_options.default_style;
        st.primary_color = decode_rgba_u32(primary_rgba);
        st.secondary_color = decode_rgba_u32(secondary_rgba);
        st.outline_color = decode_rgba_u32(outline_rgba);
        st.back_color = decode_rgba_u32(back_rgba);
    }

    #[wasm_bindgen(js_name = setDefaultStyleLayout)]
    #[allow(clippy::too_many_arguments)]
    pub fn set_default_style_layout(
        &mut self,
        alignment: u8,
        margin_l: f32,
        margin_r: f32,
        margin_v: f32,
        border_style_code: u8,
        outline_x: f32,
        outline_y: f32,
        shadow_x: f32,
        shadow_y: f32,
    ) -> Result<(), JsValue> {
        apply_style_layout(
            &mut self.render_options.default_style,
            alignment,
            margin_l,
            margin_r,
            margin_v,
            border_style_code,
            outline_x,
            outline_y,
            shadow_x,
            shadow_y,
        )
        .map_err(err_js)
    }

    #[wasm_bindgen(js_name = setDefaultStyleTransform)]
    pub fn set_default_style_transform(
        &mut self,
        scale_x: f32,
        scale_y: f32,
        spacing: f32,
        angle_z: f32,
    ) {
        let st = &mut self.render_options.default_style;
        st.scale_x = scale_x;
        st.scale_y = scale_y;
        st.spacing = spacing;
        st.angle_z = angle_z;
    }

    #[wasm_bindgen(js_name = clearPlainCues)]
    pub fn clear_plain_cues(&mut self) {
        self.plain_cues.clear();
        self.staged_cue_style = None;
    }

    #[wasm_bindgen(js_name = beginPlainCueStyle)]
    pub fn begin_plain_cue_style(&mut self) {
        self.staged_cue_style = Some(self.render_options.default_style.clone());
    }

    #[wasm_bindgen(js_name = setPlainCueStyleFont)]
    pub fn set_plain_cue_style_font(
        &mut self,
        font_name: &str,
        font_size: f32,
        bold: u16,
        italic: bool,
        underline: bool,
        strikeout: bool,
    ) {
        let st = self
            .staged_cue_style
            .get_or_insert_with(|| self.render_options.default_style.clone());
        if !font_name.is_empty() {
            st.font_name = font_name.to_string();
        }
        if font_size.is_finite() && font_size > 0.0 {
            st.font_size = font_size;
        }
        st.bold = bold;
        st.italic = italic;
        st.underline = underline;
        st.strikeout = strikeout;
    }

    #[wasm_bindgen(js_name = setPlainCueStyleColors)]
    pub fn set_plain_cue_style_colors(
        &mut self,
        primary_rgba: u32,
        secondary_rgba: u32,
        outline_rgba: u32,
        back_rgba: u32,
    ) {
        let st = self
            .staged_cue_style
            .get_or_insert_with(|| self.render_options.default_style.clone());
        st.primary_color = decode_rgba_u32(primary_rgba);
        st.secondary_color = decode_rgba_u32(secondary_rgba);
        st.outline_color = decode_rgba_u32(outline_rgba);
        st.back_color = decode_rgba_u32(back_rgba);
    }

    #[wasm_bindgen(js_name = setPlainCueStyleLayout)]
    #[allow(clippy::too_many_arguments)]
    pub fn set_plain_cue_style_layout(
        &mut self,
        alignment: u8,
        margin_l: f32,
        margin_r: f32,
        margin_v: f32,
        border_style_code: u8,
        outline_x: f32,
        outline_y: f32,
        shadow_x: f32,
        shadow_y: f32,
    ) -> Result<(), JsValue> {
        let border_style = decode_border_style(border_style_code)?;
        let st = self
            .staged_cue_style
            .get_or_insert_with(|| self.render_options.default_style.clone());
        st.alignment = alignment.clamp(1, 9);
        st.margin_l = margin_l;
        st.margin_r = margin_r;
        st.margin_v = margin_v;
        st.border_style = border_style;
        st.outline_x = outline_x;
        st.outline_y = outline_y;
        st.shadow_x = shadow_x;
        st.shadow_y = shadow_y;
        Ok(())
    }

    #[wasm_bindgen(js_name = setPlainCueStyleTransform)]
    pub fn set_plain_cue_style_transform(
        &mut self,
        scale_x: f32,
        scale_y: f32,
        spacing: f32,
        angle_z: f32,
    ) {
        let st = self
            .staged_cue_style
            .get_or_insert_with(|| self.render_options.default_style.clone());
        st.scale_x = scale_x;
        st.scale_y = scale_y;
        st.spacing = spacing;
        st.angle_z = angle_z;
    }

    #[wasm_bindgen(js_name = addPlainCue)]
    pub fn add_plain_cue(&mut self, start_ms: u32, end_ms: u32, text: &str, forced: bool) {
        let style = self.staged_cue_style.take();
        self.plain_cues.push(core::PlainTextCue {
            start_ms,
            end_ms,
            text: text.to_string(),
            style,
            forced,
        });
    }

    #[wasm_bindgen(js_name = encodeTextToPgs)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_text_to_pgs(
        &mut self,
        input: &str,
        format_code: u8,
        width: u16,
        height: u16,
        fps_code: u8,
        matrix_code: u8,
        dither_code: u8,
        timeline_code: u8,
        strict_bluray: bool,
        palette_fade_fps: f32,
    ) -> Result<Uint8Array, JsValue> {
        let format = decode_text_format(format_code)?;
        let pgs_options = build_pgs_options(
            width,
            height,
            fps_code,
            matrix_code,
            dither_code,
            timeline_code,
            strict_bluray,
            palette_fade_fps,
        )?;
        let bytes = core::encode_text_to_pgs(
            &mut self.engine,
            input,
            format,
            &self.render_options,
            pgs_options,
        )
        .map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    #[wasm_bindgen(js_name = encodeTextToVobSub)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_text_to_vobsub(
        &mut self,
        input: &str,
        format_code: u8,
        width: u16,
        height: u16,
        language: &str,
        track_index: u8,
        global_palette_rgb_opt: Option<Vec<u8>>,
        dither_code: u8,
        timeline_code: u8,
        allow_chg_colcon: bool,
        even_height: bool,
        max_spu_bytes: usize,
    ) -> Result<WasmEncodedVobSub, JsValue> {
        let format = decode_text_format(format_code)?;
        let vobsub_options = build_vobsub_options(
            width,
            height,
            language,
            track_index,
            global_palette_rgb_opt,
            dither_code,
            timeline_code,
            allow_chg_colcon,
            even_height,
            max_spu_bytes,
        )?;
        let inner = core::encode_text_to_vobsub(
            &mut self.engine,
            input,
            format,
            &self.render_options,
            vobsub_options,
        )
        .map_err(err_js)?;
        Ok(WasmEncodedVobSub { inner })
    }

    #[wasm_bindgen(js_name = encodeTextToMks)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_text_to_mks(
        &mut self,
        input: &str,
        format_code: u8,
        width: u16,
        height: u16,
        language: &str,
        track_name: Option<String>,
        language_bcp47: Option<String>,
        is_default: bool,
        is_forced: bool,
        use_zlib: bool,
        global_palette_rgb_opt: Option<Vec<u8>>,
        dither_code: u8,
        timeline_code: u8,
        allow_chg_colcon: bool,
        even_height: bool,
        max_spu_bytes: usize,
        muxing_app: &str,
        writing_app: &str,
    ) -> Result<Uint8Array, JsValue> {
        let format = decode_text_format(format_code)?;
        let vobsub_options = build_vobsub_options(
            width,
            height,
            language,
            0,
            global_palette_rgb_opt,
            dither_code,
            timeline_code,
            allow_chg_colcon,
            even_height,
            max_spu_bytes,
        )?;
        let doc = parse_text_for_wasm(input, format)?;
        let mut opts = self.render_options.clone();
        opts.screen_width = vobsub_options.screen_width;
        opts.screen_height = vobsub_options.screen_height;
        opts.optimize_simple_fade = false;
        if opts.animation_fps.is_none() {
            opts.animation_fps = Some(12.0);
        }
        let cues = self.engine.render_document(&doc, &opts).map_err(err_js)?;
        let mks_opts = build_mks_options(muxing_app, writing_app, use_zlib);
        let track = core::MksTrackInput {
            cues,
            options: vobsub_options,
            track_name,
            language_bcp47,
            is_default,
            is_forced,
            compression: if use_zlib {
                core::MksCompression::Zlib
            } else {
                core::MksCompression::None
            },
        };
        let bytes = core::encode_vobsub_mks_multi(&[track], mks_opts).map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    #[wasm_bindgen(js_name = encodeTextToDvb)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_text_to_dvb(
        &mut self,
        input: &str,
        format_code: u8,
        width: u16,
        height: u16,
        bit_depth: u8,
        framing: u8,
        page_id: u16,
        emit_dds_mode: i8,
        matrix_code: u8,
        dither_code: u8,
        timeline_code: u8,
        even_height: bool,
    ) -> Result<Uint8Array, JsValue> {
        let format = decode_text_format(format_code)?;
        let dvb_options = build_dvb_options(
            width,
            height,
            bit_depth,
            framing,
            page_id,
            emit_dds_mode,
            matrix_code,
            dither_code,
            timeline_code,
            even_height,
        )?;
        let bytes = core::encode_text_to_dvb(
            &mut self.engine,
            input,
            format,
            &self.render_options,
            dvb_options,
        )
        .map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    #[wasm_bindgen(js_name = encodePlainCuesToPgs)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_plain_cues_to_pgs(
        &mut self,
        width: u16,
        height: u16,
        fps_code: u8,
        matrix_code: u8,
        dither_code: u8,
        timeline_code: u8,
        strict_bluray: bool,
        palette_fade_fps: f32,
    ) -> Result<Uint8Array, JsValue> {
        let pgs_options = build_pgs_options(
            width,
            height,
            fps_code,
            matrix_code,
            dither_code,
            timeline_code,
            strict_bluray,
            palette_fade_fps,
        )?;
        let mut opts = self.render_options.clone();
        opts.screen_width = pgs_options.screen_width;
        opts.screen_height = pgs_options.screen_height;
        if opts.animation_fps.is_none() {
            opts.animation_fps = Some(pgs_options.frame_rate.fps());
        }
        let cues = self
            .engine
            .render_plain_cues(&self.plain_cues, &opts)
            .map_err(err_js)?;
        let bytes = core::encode_pgs(&cues, pgs_options).map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    #[wasm_bindgen(js_name = encodePlainCuesToVobSub)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_plain_cues_to_vobsub(
        &mut self,
        width: u16,
        height: u16,
        language: &str,
        track_index: u8,
        global_palette_rgb_opt: Option<Vec<u8>>,
        dither_code: u8,
        timeline_code: u8,
        allow_chg_colcon: bool,
        even_height: bool,
        max_spu_bytes: usize,
    ) -> Result<WasmEncodedVobSub, JsValue> {
        let vobsub_options = build_vobsub_options(
            width,
            height,
            language,
            track_index,
            global_palette_rgb_opt,
            dither_code,
            timeline_code,
            allow_chg_colcon,
            even_height,
            max_spu_bytes,
        )?;
        let mut opts = self.render_options.clone();
        opts.screen_width = vobsub_options.screen_width;
        opts.screen_height = vobsub_options.screen_height;
        opts.optimize_simple_fade = false;
        let cues = self
            .engine
            .render_plain_cues(&self.plain_cues, &opts)
            .map_err(err_js)?;
        let inner = core::encode_vobsub(&cues, vobsub_options).map_err(err_js)?;
        Ok(WasmEncodedVobSub { inner })
    }

    #[wasm_bindgen(js_name = encodePlainCuesToMks)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_plain_cues_to_mks(
        &mut self,
        width: u16,
        height: u16,
        language: &str,
        track_name: Option<String>,
        language_bcp47: Option<String>,
        is_default: bool,
        is_forced: bool,
        use_zlib: bool,
        global_palette_rgb_opt: Option<Vec<u8>>,
        dither_code: u8,
        timeline_code: u8,
        allow_chg_colcon: bool,
        even_height: bool,
        max_spu_bytes: usize,
        muxing_app: &str,
        writing_app: &str,
    ) -> Result<Uint8Array, JsValue> {
        let vobsub_options = build_vobsub_options(
            width,
            height,
            language,
            0,
            global_palette_rgb_opt,
            dither_code,
            timeline_code,
            allow_chg_colcon,
            even_height,
            max_spu_bytes,
        )?;
        let mut opts = self.render_options.clone();
        opts.screen_width = vobsub_options.screen_width;
        opts.screen_height = vobsub_options.screen_height;
        opts.optimize_simple_fade = false;
        let cues = self
            .engine
            .render_plain_cues(&self.plain_cues, &opts)
            .map_err(err_js)?;
        let mks_opts = build_mks_options(muxing_app, writing_app, use_zlib);
        let track = core::MksTrackInput {
            cues,
            options: vobsub_options,
            track_name,
            language_bcp47,
            is_default,
            is_forced,
            compression: if use_zlib {
                core::MksCompression::Zlib
            } else {
                core::MksCompression::None
            },
        };
        let bytes = core::encode_vobsub_mks_multi(&[track], mks_opts).map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    #[wasm_bindgen(js_name = encodePlainCuesToDvb)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_plain_cues_to_dvb(
        &mut self,
        width: u16,
        height: u16,
        bit_depth: u8,
        framing: u8,
        page_id: u16,
        emit_dds_mode: i8,
        matrix_code: u8,
        dither_code: u8,
        timeline_code: u8,
        even_height: bool,
    ) -> Result<Uint8Array, JsValue> {
        let dvb_options = build_dvb_options(
            width,
            height,
            bit_depth,
            framing,
            page_id,
            emit_dds_mode,
            matrix_code,
            dither_code,
            timeline_code,
            even_height,
        )?;
        let mut opts = self.render_options.clone();
        opts.screen_width = dvb_options.screen_width;
        opts.screen_height = dvb_options.screen_height;
        opts.optimize_simple_fade = false;
        let cues = self
            .engine
            .render_plain_cues(&self.plain_cues, &opts)
            .map_err(err_js)?;
        let bytes = core::encode_dvb(&cues, dvb_options).map_err(err_js)?;
        Ok(Uint8Array::from(bytes.as_slice()))
    }

    #[wasm_bindgen(js_name = renderTextToCues)]
    pub fn render_text_to_cues(
        &mut self,
        input: &str,
        format_code: u8,
        width: u16,
        height: u16,
    ) -> Result<WasmRenderedCues, JsValue> {
        let format = decode_text_format(format_code)?;
        let doc = parse_text_for_wasm(input, format)?;
        let mut opts = self.render_options.clone();
        opts.screen_width = width;
        opts.screen_height = height;
        let cues = self.engine.render_document(&doc, &opts).map_err(err_js)?;
        Ok(WasmRenderedCues { cues })
    }

    #[wasm_bindgen(js_name = renderPlainCues)]
    pub fn render_plain_cues(
        &mut self,
        width: u16,
        height: u16,
    ) -> Result<WasmRenderedCues, JsValue> {
        let mut opts = self.render_options.clone();
        opts.screen_width = width;
        opts.screen_height = height;
        let cues = self
            .engine
            .render_plain_cues(&self.plain_cues, &opts)
            .map_err(err_js)?;
        Ok(WasmRenderedCues { cues })
    }
}

fn parse_text_for_wasm(
    input: &str,
    format: Option<core::TextFormat>,
) -> Result<core::ParsedTextDocument, JsValue> {
    let res = match format {
        Some(core::TextFormat::Srt) => core::parse_srt(input),
        Some(core::TextFormat::Vtt) => core::parse_vtt(input),
        Some(core::TextFormat::Ass) => core::parse_ass(input),
        Some(core::TextFormat::Plain) | None => core::parse_text_auto(input),
    };
    res.map_err(err_js)
}

fn resolve_dim(override_val: u16, parsed_val: u16, fallback: u16) -> u16 {
    if override_val > 0 {
        override_val
    } else if parsed_val > 0 {
        parsed_val
    } else {
        fallback
    }
}

fn parse_pgs_cues(pgs_data: &[u8]) -> (u16, u16, Vec<core::EncodeCue>) {
    let mut parser = core::PgsParser::new();
    parser.parse(pgs_data);
    core::cues_from_pgs(&mut parser)
}

fn parse_vobsub_without_deband<E>(
    load: impl FnOnce(&mut core::VobSubParser) -> Result<(), E>,
) -> Result<(u16, u16, String, Vec<core::EncodeCue>), E> {
    let mut parser = core::VobSubParser::new();
    load(&mut parser)?;
    parser.set_deband_enabled(false);
    let lang = parser.language();
    let (w, h, cues) = core::cues_from_vobsub(&mut parser);
    Ok((w, h, lang, cues))
}

fn parse_vobsub_cues(
    idx_content: &str,
    sub_data: &[u8],
) -> (u16, u16, String, Vec<core::EncodeCue>) {
    let Ok(parsed) = parse_vobsub_without_deband::<std::convert::Infallible>(|parser| {
        parser.load_from_data(idx_content, sub_data.to_vec());
        Ok(())
    });
    parsed
}

fn parse_vobsub_mks_cues(
    mks_data: &[u8],
) -> Result<(u16, u16, String, Vec<core::EncodeCue>), JsValue> {
    parse_vobsub_without_deband(|parser| parser.load_from_mks(mks_data).map_err(err_js))
}

fn parse_dvb_cues(dvb_data: &[u8]) -> (u16, u16, Vec<core::EncodeCue>) {
    let mut parser = core::DvbParser::new();
    parser.parse(dvb_data);
    core::cues_from_dvb(&mut parser)
}

#[wasm_bindgen(js_name = transcodePgsToVobSub)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_pgs_to_vobsub(
    pgs_data: &[u8],
    language: &str,
    track_index: u8,
    global_palette_rgb_opt: Option<Vec<u8>>,
    dither_code: u8,
    timeline_code: u8,
    allow_chg_colcon: bool,
    even_height: bool,
    max_spu_bytes: usize,
    override_width: u16,
    override_height: u16,
) -> Result<WasmEncodedVobSub, JsValue> {
    let (src_w, src_h, cues) = parse_pgs_cues(pgs_data);
    let width = resolve_dim(override_width, src_w, 1920);
    let height = resolve_dim(override_height, src_h, 1080);
    let options = build_vobsub_options(
        width,
        height,
        language,
        track_index,
        global_palette_rgb_opt,
        dither_code,
        timeline_code,
        allow_chg_colcon,
        even_height,
        max_spu_bytes,
    )?;
    let inner = core::encode_vobsub(&cues, options).map_err(err_js)?;
    Ok(WasmEncodedVobSub { inner })
}

#[wasm_bindgen(js_name = transcodePgsToMks)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_pgs_to_mks(
    pgs_data: &[u8],
    language: &str,
    track_name: Option<String>,
    language_bcp47: Option<String>,
    is_default: bool,
    is_forced: bool,
    use_zlib: bool,
    global_palette_rgb_opt: Option<Vec<u8>>,
    dither_code: u8,
    timeline_code: u8,
    allow_chg_colcon: bool,
    even_height: bool,
    max_spu_bytes: usize,
    muxing_app: &str,
    writing_app: &str,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, cues) = parse_pgs_cues(pgs_data);
    let width = resolve_dim(override_width, src_w, 1920);
    let height = resolve_dim(override_height, src_h, 1080);
    let options = build_vobsub_options(
        width,
        height,
        language,
        0,
        global_palette_rgb_opt,
        dither_code,
        timeline_code,
        allow_chg_colcon,
        even_height,
        max_spu_bytes,
    )?;
    let mks_opts = build_mks_options(muxing_app, writing_app, use_zlib);
    let track = core::MksTrackInput {
        cues,
        options,
        track_name,
        language_bcp47,
        is_default,
        is_forced,
        compression: if use_zlib {
            core::MksCompression::Zlib
        } else {
            core::MksCompression::None
        },
    };
    let bytes = core::encode_vobsub_mks_multi(&[track], mks_opts).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodePgsToDvb)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_pgs_to_dvb(
    pgs_data: &[u8],
    bit_depth: u8,
    framing: u8,
    page_id: u16,
    emit_dds_mode: i8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    even_height: bool,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, cues) = parse_pgs_cues(pgs_data);
    let width = resolve_dim(override_width, src_w, 1920);
    let height = resolve_dim(override_height, src_h, 1080);
    let options = build_dvb_options(
        width,
        height,
        bit_depth,
        framing,
        page_id,
        emit_dds_mode,
        matrix_code,
        dither_code,
        timeline_code,
        even_height,
    )?;
    let bytes = core::encode_dvb(&cues, options).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodeVobSubToPgs)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_vobsub_to_pgs(
    idx_content: &str,
    sub_data: &[u8],
    fps_code: u8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    strict_bluray: bool,
    palette_fade_fps: f32,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, _lang, cues) = parse_vobsub_cues(idx_content, sub_data);
    let width = resolve_dim(override_width, src_w, 720);
    let height = resolve_dim(override_height, src_h, 480);
    let options = build_pgs_options(
        width,
        height,
        fps_code,
        matrix_code,
        dither_code,
        timeline_code,
        strict_bluray,
        palette_fade_fps,
    )?;
    let bytes = core::encode_pgs(&cues, options).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodeVobSubToDvb)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_vobsub_to_dvb(
    idx_content: &str,
    sub_data: &[u8],
    bit_depth: u8,
    framing: u8,
    page_id: u16,
    emit_dds_mode: i8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    even_height: bool,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, _lang, cues) = parse_vobsub_cues(idx_content, sub_data);
    let width = resolve_dim(override_width, src_w, 720);
    let height = resolve_dim(override_height, src_h, 480);
    let options = build_dvb_options(
        width,
        height,
        bit_depth,
        framing,
        page_id,
        emit_dds_mode,
        matrix_code,
        dither_code,
        timeline_code,
        even_height,
    )?;
    let bytes = core::encode_dvb(&cues, options).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodeVobSubToMks)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_vobsub_to_mks(
    idx_content: &str,
    sub_data: &[u8],
    language: &str,
    track_name: Option<String>,
    language_bcp47: Option<String>,
    is_default: bool,
    is_forced: bool,
    use_zlib: bool,
    global_palette_rgb_opt: Option<Vec<u8>>,
    dither_code: u8,
    timeline_code: u8,
    allow_chg_colcon: bool,
    even_height: bool,
    max_spu_bytes: usize,
    muxing_app: &str,
    writing_app: &str,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, parsed_lang, cues) = parse_vobsub_cues(idx_content, sub_data);
    let width = resolve_dim(override_width, src_w, 720);
    let height = resolve_dim(override_height, src_h, 480);
    let effective_lang = if language.trim().is_empty() {
        parsed_lang.as_str()
    } else {
        language
    };
    let options = build_vobsub_options(
        width,
        height,
        effective_lang,
        0,
        global_palette_rgb_opt,
        dither_code,
        timeline_code,
        allow_chg_colcon,
        even_height,
        max_spu_bytes,
    )?;
    let mks_opts = build_mks_options(muxing_app, writing_app, use_zlib);
    let track = core::MksTrackInput {
        cues,
        options,
        track_name,
        language_bcp47,
        is_default,
        is_forced,
        compression: if use_zlib {
            core::MksCompression::Zlib
        } else {
            core::MksCompression::None
        },
    };
    let bytes = core::encode_vobsub_mks_multi(&[track], mks_opts).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodeVobSubMksToPgs)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_vobsub_mks_to_pgs(
    mks_data: &[u8],
    fps_code: u8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    strict_bluray: bool,
    palette_fade_fps: f32,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, _lang, cues) = parse_vobsub_mks_cues(mks_data)?;
    let width = resolve_dim(override_width, src_w, 720);
    let height = resolve_dim(override_height, src_h, 480);
    let options = build_pgs_options(
        width,
        height,
        fps_code,
        matrix_code,
        dither_code,
        timeline_code,
        strict_bluray,
        palette_fade_fps,
    )?;
    let bytes = core::encode_pgs(&cues, options).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodeVobSubMksToVobSub)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_vobsub_mks_to_vobsub(
    mks_data: &[u8],
    language: &str,
    track_index: u8,
    global_palette_rgb_opt: Option<Vec<u8>>,
    dither_code: u8,
    timeline_code: u8,
    allow_chg_colcon: bool,
    even_height: bool,
    max_spu_bytes: usize,
    override_width: u16,
    override_height: u16,
) -> Result<WasmEncodedVobSub, JsValue> {
    let (src_w, src_h, parsed_lang, cues) = parse_vobsub_mks_cues(mks_data)?;
    let width = resolve_dim(override_width, src_w, 720);
    let height = resolve_dim(override_height, src_h, 480);
    let effective_lang = if language.trim().is_empty() {
        parsed_lang.as_str()
    } else {
        language
    };
    let options = build_vobsub_options(
        width,
        height,
        effective_lang,
        track_index,
        global_palette_rgb_opt,
        dither_code,
        timeline_code,
        allow_chg_colcon,
        even_height,
        max_spu_bytes,
    )?;
    let inner = core::encode_vobsub(&cues, options).map_err(err_js)?;
    Ok(WasmEncodedVobSub { inner })
}

#[wasm_bindgen(js_name = transcodeVobSubMksToDvb)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_vobsub_mks_to_dvb(
    mks_data: &[u8],
    bit_depth: u8,
    framing: u8,
    page_id: u16,
    emit_dds_mode: i8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    even_height: bool,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, _lang, cues) = parse_vobsub_mks_cues(mks_data)?;
    let width = resolve_dim(override_width, src_w, 720);
    let height = resolve_dim(override_height, src_h, 480);
    let options = build_dvb_options(
        width,
        height,
        bit_depth,
        framing,
        page_id,
        emit_dds_mode,
        matrix_code,
        dither_code,
        timeline_code,
        even_height,
    )?;
    let bytes = core::encode_dvb(&cues, options).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodeDvbToPgs)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_dvb_to_pgs(
    dvb_data: &[u8],
    fps_code: u8,
    matrix_code: u8,
    dither_code: u8,
    timeline_code: u8,
    strict_bluray: bool,
    palette_fade_fps: f32,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, cues) = parse_dvb_cues(dvb_data);
    let width = resolve_dim(override_width, src_w, 1920);
    let height = resolve_dim(override_height, src_h, 1080);
    let options = build_pgs_options(
        width,
        height,
        fps_code,
        matrix_code,
        dither_code,
        timeline_code,
        strict_bluray,
        palette_fade_fps,
    )?;
    let bytes = core::encode_pgs(&cues, options).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[wasm_bindgen(js_name = transcodeDvbToVobSub)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_dvb_to_vobsub(
    dvb_data: &[u8],
    language: &str,
    track_index: u8,
    global_palette_rgb_opt: Option<Vec<u8>>,
    dither_code: u8,
    timeline_code: u8,
    allow_chg_colcon: bool,
    even_height: bool,
    max_spu_bytes: usize,
    override_width: u16,
    override_height: u16,
) -> Result<WasmEncodedVobSub, JsValue> {
    let (src_w, src_h, cues) = parse_dvb_cues(dvb_data);
    let width = resolve_dim(override_width, src_w, 1920);
    let height = resolve_dim(override_height, src_h, 1080);
    let options = build_vobsub_options(
        width,
        height,
        language,
        track_index,
        global_palette_rgb_opt,
        dither_code,
        timeline_code,
        allow_chg_colcon,
        even_height,
        max_spu_bytes,
    )?;
    let inner = core::encode_vobsub(&cues, options).map_err(err_js)?;
    Ok(WasmEncodedVobSub { inner })
}

#[wasm_bindgen(js_name = transcodeDvbToMks)]
#[allow(clippy::too_many_arguments)]
pub fn transcode_dvb_to_mks(
    dvb_data: &[u8],
    language: &str,
    track_name: Option<String>,
    language_bcp47: Option<String>,
    is_default: bool,
    is_forced: bool,
    use_zlib: bool,
    global_palette_rgb_opt: Option<Vec<u8>>,
    dither_code: u8,
    timeline_code: u8,
    allow_chg_colcon: bool,
    even_height: bool,
    max_spu_bytes: usize,
    muxing_app: &str,
    writing_app: &str,
    override_width: u16,
    override_height: u16,
) -> Result<Uint8Array, JsValue> {
    let (src_w, src_h, cues) = parse_dvb_cues(dvb_data);
    let width = resolve_dim(override_width, src_w, 1920);
    let height = resolve_dim(override_height, src_h, 1080);
    let options = build_vobsub_options(
        width,
        height,
        language,
        0,
        global_palette_rgb_opt,
        dither_code,
        timeline_code,
        allow_chg_colcon,
        even_height,
        max_spu_bytes,
    )?;
    let mks_opts = build_mks_options(muxing_app, writing_app, use_zlib);
    let track = core::MksTrackInput {
        cues,
        options,
        track_name,
        language_bcp47,
        is_default,
        is_forced,
        compression: if use_zlib {
            core::MksCompression::Zlib
        } else {
            core::MksCompression::None
        },
    };
    let bytes = core::encode_vobsub_mks_multi(&[track], mks_opts).map_err(err_js)?;
    Ok(Uint8Array::from(bytes.as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_helpers_validate_and_map() {
        assert_eq!(decode_pgs_fps(0).unwrap(), core::PgsFrameRate::Fps23_976);
        assert_eq!(decode_pgs_fps(0x80).unwrap(), core::PgsFrameRate::Fps60);
        assert_eq!(decode_color_matrix(0).unwrap(), core::ColorMatrix::Auto);
        assert_eq!(
            decode_color_matrix(1).unwrap(),
            core::ColorMatrix::Bt709Limited
        );
        assert_eq!(decode_dither_mode(0).unwrap(), core::DitherMode::None);
        assert_eq!(
            decode_dither_mode(1).unwrap(),
            core::DitherMode::FloydSteinberg
        );
        assert_eq!(
            decode_timeline_mode(0).unwrap(),
            core::TimelineMode::FlattenOverlaps
        );
        assert_eq!(
            decode_timeline_mode(1).unwrap(),
            core::TimelineMode::RejectOverlaps
        );
        assert_eq!(decode_dvb_bit_depth(2).unwrap(), core::DvbBitDepth::Bits2);
        assert_eq!(decode_dvb_bit_depth(4).unwrap(), core::DvbBitDepth::Bits4);
        assert_eq!(decode_dvb_bit_depth(8).unwrap(), core::DvbBitDepth::Bits8);
        assert_eq!(decode_dvb_framing(0).unwrap(), core::DvbFraming::Pes);
        assert_eq!(decode_dvb_framing(1).unwrap(), core::DvbFraming::Dv);
        assert_eq!(decode_dvb_framing(2).unwrap(), core::DvbFraming::Raw);
        assert_eq!(decode_emit_dds(-1), None);
        assert_eq!(decode_emit_dds(0), Some(false));
        assert_eq!(decode_emit_dds(1), Some(true));
        assert_eq!(
            decode_rgba_u32(0x1122_3344),
            core::AssColor::rgba(0x11, 0x22, 0x33, 0x44)
        );
    }

    #[test]
    fn apply_style_layout_does_not_mutate_on_invalid_border_style() {
        let mut engine = WasmTextSubtitleEngine::new();
        let before = engine.render_options.default_style.clone();

        let err = apply_style_layout(
            &mut engine.render_options.default_style,
            8,
            40.0,
            50.0,
            60.0,
            2,
            3.0,
            4.0,
            5.0,
            6.0,
        );
        assert!(err.is_err());

        let after = &engine.render_options.default_style;
        assert_eq!(after.alignment, before.alignment);
        assert_eq!(after.margin_l, before.margin_l);
        assert_eq!(after.margin_r, before.margin_r);
        assert_eq!(after.margin_v, before.margin_v);
        assert_eq!(after.border_style, before.border_style);
        assert_eq!(after.outline_x, before.outline_x);
        assert_eq!(after.outline_y, before.outline_y);
        assert_eq!(after.shadow_x, before.shadow_x);
        assert_eq!(after.shadow_y, before.shadow_y);

        assert!(
            apply_style_layout(
                &mut engine.render_options.default_style,
                8,
                40.0,
                50.0,
                60.0,
                3,
                3.0,
                4.0,
                5.0,
                6.0,
            )
            .is_ok()
        );
        assert_eq!(engine.render_options.default_style.alignment, 8);
        assert_eq!(engine.render_options.default_style.margin_l, 40.0);
        assert_eq!(
            engine.render_options.default_style.border_style,
            core::BorderStyle::OpaqueBox
        );
    }
}
