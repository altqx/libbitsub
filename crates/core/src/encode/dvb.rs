//! ETSI EN 300 743 DVB-SUB graphical subtitle encoder.
//!
//! Produces spec-compliant DVB subtitling Display Sets in MPEG-2 PES (`0x000001BD`),
//! `libbitsub` `"DV"` PTS-framed dumps, or raw PES data fields (`0x20 0x00 ... 0xFF`,
//! with a helper to extract raw segments for Matroska `S_DVBSUB`).

use crate::dvb::{
    CLUT_DEFINITION, DISPLAY_DEFINITION, END_OF_DISPLAY_SET, OBJECT_DATA, PAGE_COMPOSITION,
    PAGE_STATE_MODE_CHANGE, REGION_COMPOSITION, STUFFING, SYNC_BYTE,
};

use super::{
    ColorMatrix, DitherMode, EncodeCue, EncodeError, EncodeRegion, PixelBuffer, TimelineMode,
    composite_regions_to_rgba, flatten_timeline_cow, flatten_timeline_owned, quantize_rgba,
    rgba_to_dvb_ycrcbt,
};

/// Maximum DVB canvas dimension (ETSI EN 300 743 0-indexed `display_width`/`height` <= 4095,
/// and 12-bit RCS object coordinates `0..=4095`).
const MAX_DVB_DIMENSION: u16 = 4096;

/// Maximum aggregate region pixels per page (matches `libbitsub` decoder budget `16_777_216`).
const MAX_DVB_TOTAL_PIXELS: usize = 16_777_216;

/// Maximum PES data-field length inside a single MPEG-2 PES packet:
/// `u16::MAX (65535) - 3 (optional header) - 5 (PTS) = 65527`.
const MAX_PES_PAYLOAD_LEN: usize = 65_527;

/// Maximum concatenated segment bytes inside a single MPEG-2 PES packet:
/// `MAX_PES_PAYLOAD_LEN (65527) - 2 (0x20 0x00) - 1 (0xFF) = 65524`.
const MAX_PES_SEGMENTS_LEN: usize = MAX_PES_PAYLOAD_LEN - 3;

/// Maximum even ODS `segment_length` that fits cleanly inside a single MPEG-2 PES packet:
/// `MAX_PES_SEGMENTS_LEN (65524) - 6 (segment header) = 65518`.
const MAX_ODS_PAYLOAD_LEN_PES: usize = MAX_PES_SEGMENTS_LEN - 6;

/// Maximum even ODS `segment_length` allowed by the 16-bit ETSI segment header (`<= 65535`).
const MAX_ODS_PAYLOAD_LEN_RAW: usize = 65_534;

/// Maximum number of regions addressable by 8-bit `region_id` (`0..=255`).
const MAX_DVB_REGIONS: usize = 256;

/// Maximum number of objects per region in `libbitsub`'s decoder (`MAX_REGION_OBJECTS`).
const MAX_OBJECTS_PER_REGION: usize = 256;

/// Pixel bit depth for DVB-SUB regions, CLUTs, and object data segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DvbBitDepth {
    /// 2-bit/pixel (`depth = 1`, up to 4 CLUT entries).
    Bits2,
    /// 4-bit/pixel (`depth = 2`, up to 16 CLUT entries).
    Bits4,
    /// 8-bit/pixel (`depth = 3`, up to 256 CLUT entries, default).
    #[default]
    Bits8,
}

impl DvbBitDepth {
    /// ETSI EN 300 743 Table 13 `region_depth` / `region_level_of_compatibility` code.
    #[inline]
    pub const fn depth_code(self) -> u8 {
        match self {
            Self::Bits2 => 1,
            Self::Bits4 => 2,
            Self::Bits8 => 3,
        }
    }

    /// Maximum palette entries supported at this depth (`4`, `16`, or `256`).
    #[inline]
    pub const fn max_colors(self) -> usize {
        match self {
            Self::Bits2 => 4,
            Self::Bits4 => 16,
            Self::Bits8 => 256,
        }
    }

    /// Single ETSI Clause 7.2.4 CLUT entry depth flag bit (`0x80`, `0x40`, or `0x20`).
    #[inline]
    pub const fn clut_depth_flag(self) -> u8 {
        match self {
            Self::Bits2 => 0x80,
            Self::Bits4 => 0x40,
            Self::Bits8 => 0x20,
        }
    }

    /// ETSI Table 21 pixel-data sub-block `data_type` code (`0x10`, `0x11`, or `0x12`).
    #[inline]
    pub const fn rle_data_type(self) -> u8 {
        match self {
            Self::Bits2 => 0x10,
            Self::Bits4 => 0x11,
            Self::Bits8 => 0x12,
        }
    }
}

/// Output framing format for encoded DVB-SUB Display Sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DvbFraming {
    /// MPEG-2 PES Private Stream 1 (`0x000001BD`) with 33-bit 90 kHz PTS (default).
    #[default]
    Pes,
    /// `libbitsub` `"DV"` PTS-framed dump (`"DV"` + `u32 BE pts_90k` + `u32 BE len` + payload).
    Dv,
    /// Raw ETSI PES data field (`0x20 0x00 <segments...> 0xFF`) per Display Set.
    Raw,
}

/// Configuration options for the ETSI EN 300 743 DVB-SUB encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvbEncodeOptions {
    /// Display canvas width in pixels (default: `1920`).
    pub screen_width: u16,
    /// Display canvas height in pixels (default: `1080`).
    pub screen_height: u16,
    /// Pixel bit depth for regions, CLUTs, and objects (default: `DvbBitDepth::Bits8`).
    pub bit_depth: DvbBitDepth,
    /// Output framing format (default: `DvbFraming::Pes`).
    pub framing: DvbFraming,
    /// Composition `page_id` written in every segment header (default: `1`).
    pub page_id: u16,
    /// Whether to emit Display Definition Segments (`0x14`).
    /// `None` (default) auto-emits DDS whenever `(screen_width, screen_height) != (720, 576)`.
    pub emit_dds: Option<bool>,
    /// Color matrix used for RGB -> YCrCbT CLUT conversion (`Auto` => BT.601 limited).
    pub color_matrix: ColorMatrix,
    /// Dithering mode applied during RGBA color quantization (default: `DitherMode::None`).
    pub dither: DitherMode,
    /// Overlap resolution strategy for batch encoding (default: `TimelineMode::FlattenOverlaps`).
    pub timeline_mode: TimelineMode,
    /// Pad odd region heights to even `>= 2` for FFmpeg/IRD interlaced compatibility (default: `true`).
    pub even_height: bool,
}

impl Default for DvbEncodeOptions {
    fn default() -> Self {
        Self {
            screen_width: 1920,
            screen_height: 1080,
            bit_depth: DvbBitDepth::Bits8,
            framing: DvbFraming::Pes,
            page_id: 1,
            emit_dds: None,
            color_matrix: ColorMatrix::Auto,
            dither: DitherMode::None,
            timeline_mode: TimelineMode::FlattenOverlaps,
            even_height: true,
        }
    }
}

impl DvbEncodeOptions {
    /// Whether a Display Definition Segment (`0x14`) should be emitted for these options.
    #[inline]
    pub fn should_emit_dds(&self) -> bool {
        self.emit_dds
            .unwrap_or(self.screen_width != 720 || self.screen_height != 576)
    }

    fn validate(&self) -> Result<(), EncodeError> {
        if self.screen_width == 0
            || self.screen_height == 0
            || self.screen_width > MAX_DVB_DIMENSION
            || self.screen_height > MAX_DVB_DIMENSION
        {
            return Err(EncodeError::InvalidDimensions {
                width: self.screen_width,
                height: self.screen_height,
                reason: format!("DVB-SUB canvas dimensions must be in 1..={MAX_DVB_DIMENSION}"),
            });
        }
        Ok(())
    }
}

/// One timed DVB-SUB Display Set payload wrapped as a PES data field (`0x20 0x00 ... 0xFF`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvbRawCuePacket {
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u32,
    /// PES data field (`0x20 0x00 <segments...> 0xFF`).
    pub payload: Vec<u8>,
}

impl DvbRawCuePacket {
    /// Return raw ETSI subtitling segments starting at `0x0F`, stripping the leading
    /// `0x20 0x00` PES data-field prefix and trailing `0xFF` end marker (e.g. for Matroska `S_DVBSUB`).
    pub fn segments_only(&self) -> &[u8] {
        let mut slice = self.payload.as_slice();
        if slice.len() >= 2 && slice[0] == 0x20 && slice[1] == 0x00 {
            slice = &slice[2..];
        }
        while let Some((&last, rest)) = slice.split_last() {
            if last == STUFFING {
                slice = rest;
            } else {
                break;
            }
        }
        slice
    }
}

/// Prepared region ready for DVB RCS/CDS/ODS emission.
struct PreparedRegion {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    indices: Vec<u8>,
    palette: Vec<[u8; 4]>,
    bg_index: u8,
}

/// Stateful and incremental ETSI EN 300 743 DVB-SUB encoder.
pub struct DvbEncoder {
    options: DvbEncodeOptions,
    cues: Vec<EncodeCue>,
    page_version: u8,
}

impl DvbEncoder {
    /// Create a new DVB-SUB encoder after validating `options`.
    pub fn new(options: DvbEncodeOptions) -> Result<Self, EncodeError> {
        options.validate()?;
        Ok(Self {
            options,
            cues: Vec::new(),
            page_version: 0,
        })
    }

    /// Queue a cue for batch encoding via [`Self::finish`] or [`Self::finish_raw_packets`].
    pub fn add_cue(&mut self, cue: EncodeCue) -> Result<(), EncodeError> {
        cue.validate(self.options.screen_width, self.options.screen_height)?;
        self.cues.push(cue);
        Ok(())
    }

    /// Incrementally encode a single cue into framed bytes (timed Display Set at `cue.start_ms`
    /// plus an explicit clear Display Set at `cue.end_ms` in the configured framing).
    pub fn encode_cue_bytes(&mut self, cue: &EncodeCue) -> Result<Vec<u8>, EncodeError> {
        cue.validate(self.options.screen_width, self.options.screen_height)?;
        let prepared = self.prepare_cue_regions(cue)?;
        if prepared.is_empty() {
            return Ok(Vec::new());
        }

        let duration_ms = cue.end_ms - cue.start_ms;
        let show_segments = self.build_visible_display_set(&prepared, duration_ms)?;
        let clear_segments = self.build_clear_display_set();

        let mut out = Vec::new();
        self.write_framed_display_set(&mut out, cue.start_ms, &show_segments)?;
        self.write_framed_display_set(&mut out, cue.end_ms, &clear_segments)?;
        Ok(out)
    }

    /// Finalize all queued cues and return the framed byte stream (`Pes`, `Dv`, or concatenated `Raw`).
    pub fn finish(mut self) -> Result<Vec<u8>, EncodeError> {
        let cues = std::mem::take(&mut self.cues);
        let flat = flatten_timeline_owned(
            cues,
            self.options.screen_width,
            self.options.screen_height,
            self.options.timeline_mode,
        )?;
        self.finish_flattened(flat.iter())
    }

    /// Finalize all queued cues and return per-Display-Set timed [`DvbRawCuePacket`]s
    /// (including explicit clear Display Sets).
    pub fn finish_raw_packets(mut self) -> Result<Vec<DvbRawCuePacket>, EncodeError> {
        let cues = std::mem::take(&mut self.cues);
        let flat = flatten_timeline_owned(
            cues,
            self.options.screen_width,
            self.options.screen_height,
            self.options.timeline_mode,
        )?;
        self.finish_raw_packets_flattened(flat.iter())
    }

    fn finish_flattened<'a>(
        &mut self,
        cues: impl Iterator<Item = &'a EncodeCue>,
    ) -> Result<Vec<u8>, EncodeError> {
        let scheduled = self.prepare_timeline_iter(cues)?;
        let mut out = Vec::new();

        for i in 0..scheduled.len() {
            let (start_ms, end_ms, ref regions) = scheduled[i];
            let duration_ms = end_ms - start_ms;
            let show_segments = self.build_visible_display_set(regions, duration_ms)?;
            self.write_framed_display_set(&mut out, start_ms, &show_segments)?;

            let next_starts_at_end = scheduled
                .get(i + 1)
                .is_some_and(|(next_start, _, _)| *next_start == end_ms);
            if !next_starts_at_end {
                let clear_segments = self.build_clear_display_set();
                self.write_framed_display_set(&mut out, end_ms, &clear_segments)?;
            }
        }

        Ok(out)
    }

    fn finish_raw_packets_flattened<'a>(
        &mut self,
        cues: impl Iterator<Item = &'a EncodeCue>,
    ) -> Result<Vec<DvbRawCuePacket>, EncodeError> {
        let scheduled = self.prepare_timeline_iter(cues)?;
        let mut packets = Vec::with_capacity(scheduled.len() * 2);

        for i in 0..scheduled.len() {
            let (start_ms, end_ms, ref regions) = scheduled[i];
            let duration_ms = end_ms - start_ms;
            let show_segments = self.build_visible_display_set(regions, duration_ms)?;
            packets.push(DvbRawCuePacket {
                pts_ms: start_ms,
                payload: wrap_pes_data_field(&show_segments),
            });

            let next_starts_at_end = scheduled
                .get(i + 1)
                .is_some_and(|(next_start, _, _)| *next_start == end_ms);
            if !next_starts_at_end {
                let clear_segments = self.build_clear_display_set();
                packets.push(DvbRawCuePacket {
                    pts_ms: end_ms,
                    payload: wrap_pes_data_field(&clear_segments),
                });
            }
        }

        Ok(packets)
    }

    #[inline]
    fn next_version(&mut self) -> u8 {
        let v = self.page_version;
        self.page_version = (self.page_version + 1) & 0x0F;
        v
    }

    fn max_ods_payload_len(&self) -> usize {
        match self.options.framing {
            DvbFraming::Pes => MAX_ODS_PAYLOAD_LEN_PES,
            DvbFraming::Dv | DvbFraming::Raw => MAX_ODS_PAYLOAD_LEN_RAW,
        }
    }

    fn prepare_timeline_iter<'a>(
        &self,
        cues: impl Iterator<Item = &'a EncodeCue>,
    ) -> Result<Vec<(u32, u32, Vec<PreparedRegion>)>, EncodeError> {
        let mut scheduled = Vec::new();
        for cue in cues {
            let prepared = self.prepare_cue_regions(cue)?;
            if !prepared.is_empty() {
                scheduled.push((cue.start_ms, cue.end_ms, prepared));
            }
        }
        Ok(scheduled)
    }

    fn prepare_cue_regions(&self, cue: &EncodeCue) -> Result<Vec<PreparedRegion>, EncodeError> {
        // Filter out empty or fully transparent regions without cloning pixel buffers.
        let mut active: Vec<&EncodeRegion> = cue
            .regions
            .iter()
            .filter(|r| r.width > 0 && r.height > 0 && !r.pixels.is_fully_transparent())
            .collect();

        if active.is_empty() {
            return Ok(Vec::new());
        }

        // ETSI EN 300 743 requires page regions not to overlap; if a single cue contains
        // overlapping regions, composite them into a clean single RGBA region.
        let merged_storage: Option<EncodeRegion>;
        let any_overlap = active
            .iter()
            .enumerate()
            .any(|(i, a)| active[i + 1..].iter().any(|b| a.overlaps(b)));
        if any_overlap {
            let owned: Vec<EncodeRegion> = active.iter().map(|r| (*r).clone()).collect();
            match composite_regions_to_rgba(
                &owned,
                self.options.screen_width,
                self.options.screen_height,
            ) {
                Some(merged) => {
                    merged_storage = Some(merged);
                    active = vec![merged_storage.as_ref().unwrap()];
                }
                None => return Ok(Vec::new()),
            }
        }

        if active.len() > MAX_DVB_REGIONS {
            return Err(EncodeError::PayloadTooLarge {
                format: "DVB-SUB",
                size: active.len(),
                limit: MAX_DVB_REGIONS,
            });
        }

        // Sort regions by ascending y (ETSI EN 300 743 Clause 7.2.2), then ascending x.
        active.sort_by_key(|r| (r.y, r.x));

        let mut prepared = Vec::with_capacity(active.len());
        let mut total_pixels = 0usize;

        for (idx, region) in active.iter().enumerate() {
            let mut pad_bottom = false;
            let mut pad_top = false;

            if self.options.even_height && (region.height & 1) == 1 {
                let can_pad_bottom = (region.y as u32 + region.height as u32)
                    < self.options.screen_height as u32
                    && !active.iter().enumerate().any(|(j, other)| {
                        j != idx
                            && rect_overlaps(
                                region.x,
                                region.y,
                                region.width,
                                region.height + 1,
                                other.x,
                                other.y,
                                other.width,
                                other.height,
                            )
                    });
                if can_pad_bottom {
                    pad_bottom = true;
                } else if region.y > 0 {
                    let can_pad_top = !active.iter().enumerate().any(|(j, other)| {
                        j != idx
                            && rect_overlaps(
                                region.x,
                                region.y - 1,
                                region.width,
                                region.height + 1,
                                other.x,
                                other.y,
                                other.width,
                                other.height,
                            )
                    });
                    if can_pad_top {
                        pad_top = true;
                    }
                }
            }

            let prep = self.prepare_single_region(region, pad_top, pad_bottom)?;
            let region_pixels = (prep.width as usize).saturating_mul(prep.height as usize);
            total_pixels = total_pixels.saturating_add(region_pixels);
            if total_pixels > MAX_DVB_TOTAL_PIXELS {
                return Err(EncodeError::PayloadTooLarge {
                    format: "DVB-SUB",
                    size: total_pixels,
                    limit: MAX_DVB_TOTAL_PIXELS,
                });
            }
            prepared.push(prep);
        }

        // Re-sort in case top-padding shifted a region's `y` by -1.
        prepared.sort_by_key(|r| (r.y, r.x));
        Ok(prepared)
    }

    fn prepare_single_region(
        &self,
        region: &EncodeRegion,
        pad_top: bool,
        pad_bottom: bool,
    ) -> Result<PreparedRegion, EncodeError> {
        let w = region.width;
        let orig_h = region.height;
        let needs_pad = pad_top || pad_bottom;
        let new_h = if needs_pad { orig_h + 1 } else { orig_h };
        let new_y = if pad_top { region.y - 1 } else { region.y };
        let max_colors = self.options.bit_depth.max_colors();

        let (mut indices, palette, bg_index) = match &region.pixels {
            PixelBuffer::Rgba(rgba) => {
                let q = quantize_rgba(rgba, w, orig_h, max_colors, self.options.dither);
                (q.indices, q.palette, 0u8)
            }
            PixelBuffer::Indexed { indices, palette } => {
                let norm = prepare_indexed_buffer(
                    indices,
                    palette,
                    w,
                    orig_h,
                    max_colors,
                    needs_pad,
                    self.options.dither,
                )?;
                (norm.indices, norm.palette, norm.bg_index)
            }
        };

        if needs_pad {
            let row_len = w as usize;
            let mut padded = Vec::with_capacity(row_len * new_h as usize);
            if pad_top {
                padded.resize(row_len, bg_index);
                padded.extend_from_slice(&indices);
            } else {
                padded.extend_from_slice(&indices);
                padded.resize(row_len * new_h as usize, bg_index);
            }
            indices = padded;
        }

        Ok(PreparedRegion {
            x: region.x,
            y: new_y,
            width: w,
            height: new_h,
            indices,
            palette,
            bg_index,
        })
    }

    /// Build canonical ETSI EN 300 743 Display Set segments for a visible cue:
    /// `DDS (if enabled) -> PCS -> RCS(s) -> CDS(s) -> ODS(s) -> EDS`.
    fn build_visible_display_set(
        &mut self,
        regions: &[PreparedRegion],
        duration_ms: u32,
    ) -> Result<Vec<Vec<u8>>, EncodeError> {
        let version = self.next_version();
        let page_id = self.options.page_id;
        let bit_depth = self.options.bit_depth;
        let max_ods_payload = self.max_ods_payload_len();

        let mut segments = Vec::new();

        // 1. DDS (0x14) if enabled.
        if self.options.should_emit_dds() {
            segments.push(encode_dds_segment(
                page_id,
                self.options.screen_width,
                self.options.screen_height,
            ));
        }

        // Deduplicate CLUTs across regions in this Display Set.
        let mut unique_cluts: Vec<Vec<[u8; 4]>> = Vec::new();
        let mut region_clut_ids: Vec<u8> = Vec::with_capacity(regions.len());
        for region in regions {
            if let Some(pos) = unique_cluts.iter().position(|p| p == &region.palette) {
                region_clut_ids.push(pos as u8);
            } else {
                let id = unique_cluts.len() as u8;
                unique_cluts.push(region.palette.clone());
                region_clut_ids.push(id);
            }
        }

        // Encode ODS segments for each region (splitting vertically into non-overlapping
        // horizontal strip objects inside the region if a single ODS exceeds max_ods_payload).
        let mut next_object_id: u16 = 0;
        let mut rcs_segments = Vec::with_capacity(regions.len());
        let mut ods_segments = Vec::with_capacity(regions.len());
        let mut pcs_refs = Vec::with_capacity(regions.len());

        for (i, region) in regions.iter().enumerate() {
            let region_id = i as u8;
            let clut_id = region_clut_ids[i];
            pcs_refs.push((region_id, region.x, region.y));

            let strips = encode_region_ods_strips(
                &region.indices,
                region.width,
                region.height,
                bit_depth,
                max_ods_payload,
            )?;

            if strips.len() > MAX_OBJECTS_PER_REGION {
                return Err(EncodeError::PayloadTooLarge {
                    format: "DVB-SUB",
                    size: strips.len(),
                    limit: MAX_OBJECTS_PER_REGION,
                });
            }

            let mut object_refs = Vec::with_capacity(strips.len());
            for strip in strips {
                let obj_id = next_object_id;
                next_object_id = next_object_id.checked_add(1).ok_or_else(|| {
                    EncodeError::PayloadTooLarge {
                        format: "DVB-SUB",
                        size: u16::MAX as usize + 1,
                        limit: u16::MAX as usize,
                    }
                })?;

                object_refs.push((obj_id, 0u16, strip.y_offset));
                ods_segments.push(encode_ods_segment(
                    page_id,
                    obj_id,
                    version,
                    &strip.top_field,
                    &strip.bottom_field,
                )?);
            }

            rcs_segments.push(encode_rcs_segment(
                page_id,
                region_id,
                version,
                region.width,
                region.height,
                bit_depth,
                clut_id,
                region.bg_index,
                &object_refs,
            )?);
        }

        // 2. PCS (0x10)
        let page_time_out = duration_ms.div_ceil(1000).clamp(1, 255) as u8;
        segments.push(encode_pcs_segment(
            page_id,
            page_time_out,
            version,
            &pcs_refs,
        )?);

        // 3. RCS (0x11) — MUST precede ODS for ETSI and `libbitsub`!
        segments.extend(rcs_segments);

        // 4. CDS (0x12)
        for (clut_id, palette) in unique_cluts.iter().enumerate() {
            segments.push(encode_cds_segment(
                page_id,
                clut_id as u8,
                version,
                bit_depth,
                palette,
                self.options.color_matrix,
            )?);
        }

        // 5. ODS (0x13)
        segments.extend(ods_segments);

        // 6. EDS (0x80, length 0) — ALWAYS last!
        segments.push(encode_eds_segment(page_id));

        Ok(segments)
    }

    /// Build explicit clear Display Set: `DDS (if enabled) -> PCS (0 regions, state=2, timeout=1) -> EDS`.
    fn build_clear_display_set(&mut self) -> Vec<Vec<u8>> {
        let version = self.next_version();
        let page_id = self.options.page_id;
        let mut segments = Vec::with_capacity(3);

        if self.options.should_emit_dds() {
            segments.push(encode_dds_segment(
                page_id,
                self.options.screen_width,
                self.options.screen_height,
            ));
        }

        // Empty PCS: 0 regions, page_state = 2 (Mode Change), page_time_out = 1.
        segments.push(
            encode_pcs_segment(page_id, 1, version, &[])
                .expect("empty PCS always fits inside u16 segment length"),
        );
        segments.push(encode_eds_segment(page_id));
        segments
    }

    fn write_framed_display_set(
        &self,
        out: &mut Vec<u8>,
        pts_ms: u32,
        segments: &[Vec<u8>],
    ) -> Result<(), EncodeError> {
        let pts_90k = u64::from(pts_ms).saturating_mul(90);
        match self.options.framing {
            DvbFraming::Pes => write_pes_display_set(out, pts_90k, segments),
            DvbFraming::Dv => {
                let pts_u32 = u32::try_from(pts_90k).map_err(|_| {
                    EncodeError::InvalidTiming(format!(
                        "timestamp {pts_ms}ms ({pts_90k} ticks) exceeds 32-bit DV PTS limit"
                    ))
                })?;
                let payload = wrap_pes_data_field(segments);
                let payload_len = u32::try_from(payload.len()).map_err(|_| {
                    EncodeError::PayloadTooLarge {
                        format: "DVB-SUB DV",
                        size: payload.len(),
                        limit: u32::MAX as usize,
                    }
                })?;
                out.extend_from_slice(&crate::dvb::DV_MAGIC);
                out.extend_from_slice(&pts_u32.to_be_bytes());
                out.extend_from_slice(&payload_len.to_be_bytes());
                out.extend_from_slice(&payload);
                Ok(())
            }
            DvbFraming::Raw => {
                out.extend_from_slice(&wrap_pes_data_field(segments));
                Ok(())
            }
        }
    }
}

/// Encode a slice of cues into a framed DVB-SUB byte stream (`Pes`, `Dv`, or concatenated `Raw`).
pub fn encode_dvb(cues: &[EncodeCue], options: DvbEncodeOptions) -> Result<Vec<u8>, EncodeError> {
    let mut encoder = DvbEncoder::new(options)?;
    let flat = flatten_timeline_cow(
        cues,
        encoder.options.screen_width,
        encoder.options.screen_height,
        encoder.options.timeline_mode,
    )?;
    encoder.finish_flattened(flat.iter().map(|c| c.as_ref()))
}

/// Encode a slice of cues into timed raw PES data-field packets (`0x20 0x00 ... 0xFF`).
pub fn encode_dvb_raw_packets(
    cues: &[EncodeCue],
    options: DvbEncodeOptions,
) -> Result<Vec<DvbRawCuePacket>, EncodeError> {
    let mut encoder = DvbEncoder::new(options)?;
    let flat = flatten_timeline_cow(
        cues,
        encoder.options.screen_width,
        encoder.options.screen_height,
        encoder.options.timeline_mode,
    )?;
    encoder.finish_raw_packets_flattened(flat.iter().map(|c| c.as_ref()))
}

// ---------------------------------------------------------------------------
// Geometry & Indexed Buffer Helpers
// ---------------------------------------------------------------------------

#[inline]
#[allow(clippy::too_many_arguments)]
fn rect_overlaps(ax: u16, ay: u16, aw: u16, ah: u16, bx: u16, by: u16, bw: u16, bh: u16) -> bool {
    let ax1 = ax as u32;
    let ay1 = ay as u32;
    let ax2 = ax1 + aw as u32;
    let ay2 = ay1 + ah as u32;
    let bx1 = bx as u32;
    let by1 = by as u32;
    let bx2 = bx1 + bw as u32;
    let by2 = by1 + bh as u32;
    ax1 < bx2 && bx1 < ax2 && ay1 < by2 && by1 < ay2
}

struct NormalizedIndexed {
    indices: Vec<u8>,
    palette: Vec<[u8; 4]>,
    bg_index: u8,
}

/// Normalize a caller-provided `PixelBuffer::Indexed` to fit `max_colors` and guarantee a
/// transparent background slot when `needs_transparent_bg` is true.
fn prepare_indexed_buffer(
    indices: &[u8],
    palette: &[[u8; 4]],
    width: u16,
    height: u16,
    max_colors: usize,
    needs_transparent_bg: bool,
    dither: DitherMode,
) -> Result<NormalizedIndexed, EncodeError> {
    let all_in_bounds = indices.iter().all(|&i| (i as usize) < palette.len());
    if !all_in_bounds {
        return Err(EncodeError::InvalidRegion(format!(
            "indexed pixel references entry >= palette length {}",
            palette.len()
        )));
    }

    if palette.len() <= max_colors {
        if palette[0][3] == 0 {
            return Ok(NormalizedIndexed {
                indices: indices.to_vec(),
                palette: palette.to_vec(),
                bg_index: 0,
            });
        }

        // If any existing entry is transparent, swap it with index 0 so index 0 is transparent.
        if let Some(t_idx) = palette.iter().position(|c| c[3] == 0) {
            let mut new_pal = palette.to_vec();
            new_pal.swap(0, t_idx);
            let t_u8 = t_idx as u8;
            let new_idx: Vec<u8> = indices
                .iter()
                .map(|&v| {
                    if v == 0 {
                        t_u8
                    } else if v == t_u8 {
                        0
                    } else {
                        v
                    }
                })
                .collect();
            return Ok(NormalizedIndexed {
                indices: new_idx,
                palette: new_pal,
                bg_index: 0,
            });
        }

        // No transparent entry exists; if there's spare room, prepend `[0,0,0,0]` at slot 0.
        if palette.len() < max_colors {
            let mut new_pal = Vec::with_capacity(palette.len() + 1);
            new_pal.push([0, 0, 0, 0]);
            new_pal.extend_from_slice(palette);
            let new_idx: Vec<u8> = indices.iter().map(|&v| v + 1).collect();
            return Ok(NormalizedIndexed {
                indices: new_idx,
                palette: new_pal,
                bg_index: 0,
            });
        }

        // All `max_colors` slots are opaque. If we don't need a transparent padding row, keep as-is!
        if !needs_transparent_bg {
            return Ok(NormalizedIndexed {
                indices: indices.to_vec(),
                palette: palette.to_vec(),
                bg_index: 0,
            });
        }
    }

    // Fall back to RGBA expansion + quantization to `max_colors` (with index 0 transparent).
    let mut rgba = Vec::with_capacity(indices.len() * 4);
    for &idx in indices {
        rgba.extend_from_slice(&palette[idx as usize]);
    }
    let q = quantize_rgba(&rgba, width, height, max_colors, dither);
    Ok(NormalizedIndexed {
        indices: q.indices,
        palette: q.palette,
        bg_index: 0,
    })
}

// ---------------------------------------------------------------------------
// Segment Encoding (ETSI EN 300 743 Clause 7.2)
// ---------------------------------------------------------------------------

fn wrap_segment(segment_type: u8, page_id: u16, body: &[u8]) -> Result<Vec<u8>, EncodeError> {
    let body_len = u16::try_from(body.len()).map_err(|_| EncodeError::PayloadTooLarge {
        format: "DVB-SUB segment",
        size: body.len(),
        limit: u16::MAX as usize,
    })?;
    let mut out = Vec::with_capacity(6 + body.len());
    out.push(SYNC_BYTE);
    out.push(segment_type);
    out.extend_from_slice(&page_id.to_be_bytes());
    out.extend_from_slice(&body_len.to_be_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

/// Display Definition Segment (`0x14`), ETSI EN 300 743 Table 8.
fn encode_dds_segment(page_id: u16, width: u16, height: u16) -> Vec<u8> {
    let w_minus_1 = width - 1;
    let h_minus_1 = height - 1;
    let mut body = [0u8; 5];
    body[0] = 0x00; // dds_version = 0, display_window_flag = 0, reserved = 000
    body[1..3].copy_from_slice(&w_minus_1.to_be_bytes());
    body[3..5].copy_from_slice(&h_minus_1.to_be_bytes());
    wrap_segment(DISPLAY_DEFINITION, page_id, &body).expect("DDS body is 5 bytes")
}

/// Page Composition Segment (`0x10`), ETSI EN 300 743 Table 9.
fn encode_pcs_segment(
    page_id: u16,
    page_time_out: u8,
    page_version: u8,
    regions: &[(u8, u16, u16)],
) -> Result<Vec<u8>, EncodeError> {
    let mut body = Vec::with_capacity(2 + regions.len() * 6);
    body.push(page_time_out);
    body.push(((page_version & 0x0F) << 4) | ((PAGE_STATE_MODE_CHANGE & 0x03) << 2) | 0x03);
    for &(region_id, x, y) in regions {
        body.push(region_id);
        body.push(0xFF); // reserved
        body.extend_from_slice(&x.to_be_bytes());
        body.extend_from_slice(&y.to_be_bytes());
    }
    wrap_segment(PAGE_COMPOSITION, page_id, &body)
}

/// Region Composition Segment (`0x11`), ETSI EN 300 743 Table 11.
#[allow(clippy::too_many_arguments)]
fn encode_rcs_segment(
    page_id: u16,
    region_id: u8,
    region_version: u8,
    width: u16,
    height: u16,
    bit_depth: DvbBitDepth,
    clut_id: u8,
    bg_index: u8,
    objects: &[(u16, u16, u16)],
) -> Result<Vec<u8>, EncodeError> {
    let depth_code = bit_depth.depth_code();
    let mut body = Vec::with_capacity(10 + objects.len() * 6);
    body.push(region_id);
    // region_version (4) | region_fill_flag = 1 (1) | reserved = 111 (3)
    body.push(((region_version & 0x0F) << 4) | 0x08 | 0x07);
    body.extend_from_slice(&width.to_be_bytes());
    body.extend_from_slice(&height.to_be_bytes());
    // region_level_of_compatibility (3) | region_depth (3) | reserved = 11 (2)
    body.push((depth_code << 5) | (depth_code << 2) | 0x03);
    body.push(clut_id);
    body.push(bg_index); // region_8-bit_pixel_code
    body.push(((bg_index & 0x0F) << 4) | ((bg_index & 0x03) << 2) | 0x03);

    for &(object_id, obj_x, obj_y) in objects {
        body.extend_from_slice(&object_id.to_be_bytes());
        // object_type = 0 (2) | object_provider_flag = 0 (2) | obj_x[11:8] (4)
        body.push(((obj_x >> 8) & 0x0F) as u8);
        body.push((obj_x & 0xFF) as u8);
        // reserved = 0000 (4) | obj_y[11:8] (4)
        body.push(((obj_y >> 8) & 0x0F) as u8);
        body.push((obj_y & 0xFF) as u8);
    }

    wrap_segment(REGION_COMPOSITION, page_id, &body)
}

/// CLUT Definition Segment (`0x12`), ETSI EN 300 743 Table 16.
fn encode_cds_segment(
    page_id: u16,
    clut_id: u8,
    clut_version: u8,
    bit_depth: DvbBitDepth,
    palette: &[[u8; 4]],
    color_matrix: ColorMatrix,
) -> Result<Vec<u8>, EncodeError> {
    let flags = bit_depth.clut_depth_flag() | 0x01; // exactly one depth flag + full_range_flag=1
    let count = palette.len().min(bit_depth.max_colors());
    let mut body = Vec::with_capacity(2 + count * 6);
    body.push(clut_id);
    body.push(((clut_version & 0x0F) << 4) | 0x0F);

    for (entry_id, &[r, g, b, a]) in palette.iter().take(count).enumerate() {
        let (y, cr, cb, t) = rgba_to_dvb_ycrcbt(r, g, b, a, color_matrix);
        body.push(entry_id as u8);
        body.push(flags);
        body.push(y);
        body.push(cr);
        body.push(cb);
        body.push(t);
    }

    wrap_segment(CLUT_DEFINITION, page_id, &body)
}

/// Object Data Segment (`0x13`), ETSI EN 300 743 Table 19.
fn encode_ods_segment(
    page_id: u16,
    object_id: u16,
    object_version: u8,
    top_field: &[u8],
    bottom_field: &[u8],
) -> Result<Vec<u8>, EncodeError> {
    let top_len = u16::try_from(top_field.len()).map_err(|_| EncodeError::PayloadTooLarge {
        format: "DVB-SUB ODS top field",
        size: top_field.len(),
        limit: u16::MAX as usize,
    })?;
    let bot_len = u16::try_from(bottom_field.len()).map_err(|_| EncodeError::PayloadTooLarge {
        format: "DVB-SUB ODS bottom field",
        size: bottom_field.len(),
        limit: u16::MAX as usize,
    })?;

    let field_sum = top_field.len() + bottom_field.len();
    // ETSI Table 19: append 1 `0x00` stuff byte when (top_len + bot_len) is even so
    // `segment_length = 7 + top_len + bot_len + stuff` is ALWAYS even.
    let needs_stuff = (field_sum & 1) == 0;
    let body_len = 7 + field_sum + usize::from(needs_stuff);
    if body_len > u16::MAX as usize {
        return Err(EncodeError::PayloadTooLarge {
            format: "DVB-SUB ODS",
            size: body_len,
            limit: u16::MAX as usize,
        });
    }

    let mut body = Vec::with_capacity(body_len);
    body.extend_from_slice(&object_id.to_be_bytes());
    // object_version (4) | object_coding_method = 00 (2) | non_modifying_colour_flag = 0 (1) | reserved = 0 (1)
    body.push((object_version & 0x0F) << 4);
    body.extend_from_slice(&top_len.to_be_bytes());
    body.extend_from_slice(&bot_len.to_be_bytes());
    body.extend_from_slice(top_field);
    body.extend_from_slice(bottom_field);
    if needs_stuff {
        body.push(0x00);
    }

    debug_assert_eq!(body.len() % 2, 0, "ETSI Table 19 ODS segment_length must be even");
    wrap_segment(OBJECT_DATA, page_id, &body)
}

/// End of Display Set Segment (`0x80`, length 0), ETSI EN 300 743 Table 27.
fn encode_eds_segment(page_id: u16) -> Vec<u8> {
    wrap_segment(END_OF_DISPLAY_SET, page_id, &[]).expect("EDS body is 0 bytes")
}

// ---------------------------------------------------------------------------
// Interlaced ODS Strip Splitting & Bit-Level RLE (2-bit, 4-bit, 8-bit)
// ---------------------------------------------------------------------------

struct OdsStrip {
    y_offset: u16,
    top_field: Vec<u8>,
    bottom_field: Vec<u8>,
}

/// Encode a region's indexed pixels into one or more non-overlapping horizontal ODS strips
/// such that each ODS segment payload fits within `max_ods_payload`.
fn encode_region_ods_strips(
    indices: &[u8],
    width: u16,
    height: u16,
    bit_depth: DvbBitDepth,
    max_ods_payload: usize,
) -> Result<Vec<OdsStrip>, EncodeError> {
    let w = width as usize;
    let h = height as usize;

    // Pre-encode every scanline once so strip partitioning is O(h) with zero redundant RLE work.
    let mut encoded_rows: Vec<Vec<u8>> = Vec::with_capacity(h);
    for y in 0..h {
        let row = &indices[y * w..(y + 1) * w];
        encoded_rows.push(encode_scanline(row, bit_depth));
    }

    let mut strips = Vec::new();
    let mut strip_start = 0usize;

    while strip_start < h {
        let mut top_bytes = 0usize;
        let mut bot_bytes = 0usize;
        let mut strip_end = strip_start;

        // Pack rows in pairs (even+odd) when possible so every strip starts on an even y_offset
        // and maintains matched interlaced fields.
        while strip_end < h {
            let pair_end = (strip_end + 2).min(h);
            let add_top = encoded_rows[strip_end].len();
            let add_bot = if strip_end + 1 < pair_end {
                encoded_rows[strip_end + 1].len()
            } else {
                0
            };

            let next_top = top_bytes + add_top;
            let next_bot = bot_bytes + add_bot;
            let next_sum = next_top + next_bot;
            let next_ods_len = 7 + next_sum + usize::from((next_sum & 1) == 0);

            if next_ods_len > max_ods_payload {
                if strip_end == strip_start {
                    // Even a single 2-row pair did not fit; try 1 row if possible, else error.
                    let single_sum = add_top;
                    let single_ods_len = 7 + single_sum + usize::from((single_sum & 1) == 0);
                    if single_ods_len > max_ods_payload {
                        return Err(EncodeError::PayloadTooLarge {
                            format: "DVB-SUB ODS",
                            size: single_ods_len,
                            limit: max_ods_payload,
                        });
                    }
                    top_bytes = add_top;
                    strip_end = strip_start + 1;
                }
                break;
            }

            top_bytes = next_top;
            bot_bytes = next_bot;
            strip_end = pair_end;
        }

        let mut top_field = Vec::with_capacity(top_bytes);
        let mut bot_field = Vec::with_capacity(bot_bytes);
        for (rel_y, row_bytes) in encoded_rows[strip_start..strip_end].iter().enumerate() {
            if (rel_y & 1) == 0 {
                top_field.extend_from_slice(row_bytes);
            } else {
                bot_field.extend_from_slice(row_bytes);
            }
        }

        strips.push(OdsStrip {
            y_offset: strip_start as u16,
            top_field,
            bottom_field: bot_field,
        });
        strip_start = strip_end;
    }

    Ok(strips)
}

/// Encode one scanline as a DVB pixel-data sub-block (`0x10`/`0x11`/`0x12`, RLE string +
/// end-of-string terminator + byte-boundary zero-padding) followed by `0xF0` (end of object line).
fn encode_scanline(row: &[u8], bit_depth: DvbBitDepth) -> Vec<u8> {
    let mut out = Vec::with_capacity(row.len() / 2 + 6);
    out.push(bit_depth.rle_data_type());
    match bit_depth {
        DvbBitDepth::Bits2 => encode_2bit_string(row, &mut out),
        DvbBitDepth::Bits4 => encode_4bit_string(row, &mut out),
        DvbBitDepth::Bits8 => encode_8bit_string(row, &mut out),
    }
    out.push(0xF0); // End of object line code
    out
}

/// MSB-first bit writer using a 64-bit accumulator for 2-bit and 4-bit DVB pixel code strings.
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    bits_used: u32,
}

impl<'a> BitWriter<'a> {
    #[inline]
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            acc: 0,
            bits_used: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u32, count: u8) {
        debug_assert!(count <= 32);
        if count == 0 {
            return;
        }
        let c = count as u32;
        let masked = if c == 32 {
            value as u64
        } else {
            (value as u64) & ((1u64 << c) - 1)
        };
        if self.bits_used + c > 64 {
            while self.bits_used >= 8 {
                self.bits_used -= 8;
                self.out.push((self.acc >> self.bits_used) as u8);
            }
            self.acc &= (1u64 << self.bits_used) - 1;
        }
        self.acc = (self.acc << c) | masked;
        self.bits_used += c;
        if self.bits_used >= 32 {
            let shift = self.bits_used - 32;
            let word = (self.acc >> shift) as u32;
            self.out.extend_from_slice(&word.to_be_bytes());
            self.bits_used = shift;
            self.acc &= (1u64 << shift) - 1;
        }
    }

    #[inline]
    fn flush_zero_pad(mut self) {
        while self.bits_used >= 8 {
            self.bits_used -= 8;
            self.out.push((self.acc >> self.bits_used) as u8);
        }
        if self.bits_used > 0 {
            let rem = self.acc & ((1u64 << self.bits_used) - 1);
            self.out.push((rem << (8 - self.bits_used)) as u8);
        }
    }
}

/// ETSI EN 300 743 Tables 22 & 23: 2-bit/pixel code string (`0x10`), terminated with `000000`
/// and zero-padded to a byte boundary.
fn encode_2bit_string(row: &[u8], out: &mut Vec<u8>) {
    let mut bw = BitWriter::new(out);
    let mut i = 0;

    while i < row.len() {
        let color = row[i] & 0x03;
        let mut run = 1usize;
        while i + run < row.len() && (row[i + run] & 0x03) == color {
            run += 1;
        }
        i += run;

        let mut rem = run;
        while rem > 0 {
            let chunk = rem.min(284);
            if chunk >= 29 {
                // 00 0 0 11 LLLLLLLL CC (16 bits): L + 29 pixels (29..=284)
                bw.write_bits(0b00_0011, 6);
                bw.write_bits((chunk - 29) as u32, 8);
                bw.write_bits(u32::from(color), 2);
                rem -= chunk;
            } else if chunk == 28 {
                // Split 28 as 27 + 1 (since 28 has no direct code)
                bw.write_bits(0b00_0010, 6);
                bw.write_bits(15, 4); // 15 + 12 = 27
                bw.write_bits(u32::from(color), 2);
                rem -= 27;
            } else if chunk >= 12 {
                // 00 0 0 10 LLLL CC (12 bits): L + 12 pixels (12..=27)
                bw.write_bits(0b00_0010, 6);
                bw.write_bits((chunk - 12) as u32, 4);
                bw.write_bits(u32::from(color), 2);
                rem -= chunk;
            } else if chunk == 11 {
                // Split 11 as 10 + 1 (since 11 has no direct code)
                bw.write_bits(0b001, 3);
                bw.write_bits(7, 3); // 7 + 3 = 10
                bw.write_bits(u32::from(color), 2);
                rem -= 10;
            } else if chunk >= 4 || (chunk == 3 && color == 0) {
                // 00 1 LLL CC (8 bits): L + 3 pixels (3..=10)
                bw.write_bits(0b001, 3);
                bw.write_bits((chunk - 3) as u32, 3);
                bw.write_bits(u32::from(color), 2);
                rem -= chunk;
            } else if color == 0 {
                if chunk == 2 {
                    // 00 0 0 01 (6 bits): 2 pixels of color 0
                    bw.write_bits(0b00_0001, 6);
                    rem -= 2;
                } else {
                    // 00 0 1 (4 bits): 1 pixel of color 0
                    bw.write_bits(0b0001, 4);
                    rem -= 1;
                }
            } else {
                // 1..=3 literal pixels of non-zero color (2, 4, or 6 bits < 8 bits)
                for _ in 0..chunk {
                    bw.write_bits(u32::from(color), 2);
                }
                rem -= chunk;
            }
        }
    }

    // Mandatory 6-bit end-of-string terminator (`000000`) + byte-boundary zero padding.
    bw.write_bits(0, 6);
    bw.flush_zero_pad();
}

/// ETSI EN 300 743 Tables 24 & 25: 4-bit/pixel code string (`0x11`), terminated with `00000000`
/// and zero-padded to a byte boundary.
fn encode_4bit_string(row: &[u8], out: &mut Vec<u8>) {
    let mut bw = BitWriter::new(out);
    let mut i = 0;

    while i < row.len() {
        let color = row[i] & 0x0F;
        let mut run = 1usize;
        while i + run < row.len() && (row[i + run] & 0x0F) == color {
            run += 1;
        }
        i += run;

        let mut rem = run;
        while rem > 0 {
            let chunk = rem.min(280);
            if chunk >= 25 {
                // 0000 1 1 11 LLLLLLLL CCCC (20 bits): L + 25 pixels (25..=280)
                bw.write_bits(0b0000_1111, 8);
                bw.write_bits((chunk - 25) as u32, 8);
                bw.write_bits(u32::from(color), 4);
                rem -= chunk;
            } else if color == 0 && (3..=9).contains(&chunk) {
                // 0000 0 LLL (8 bits): L + 2 pixels of color 0 (3..=9)
                bw.write_bits(0b0_0000, 5);
                bw.write_bits((chunk - 2) as u32, 3);
                rem -= chunk;
            } else if chunk >= 9 {
                // 0000 1 1 10 LLLL CCCC (16 bits): L + 9 pixels (9..=24)
                bw.write_bits(0b0000_1110, 8);
                bw.write_bits((chunk - 9) as u32, 4);
                bw.write_bits(u32::from(color), 4);
                rem -= chunk;
            } else if color == 0 {
                if chunk == 2 {
                    // 0000 1 1 01 (8 bits): 2 pixels of color 0
                    bw.write_bits(0b0000_1101, 8);
                    rem -= 2;
                } else {
                    // 0000 1 1 00 (8 bits): 1 pixel of color 0
                    bw.write_bits(0b0000_1100, 8);
                    rem -= 1;
                }
            } else if chunk == 8 {
                // Split 8 as 7 + 1 (12 + 4 = 16 bits)
                bw.write_bits(0b00_0010, 6);
                bw.write_bits(3, 2); // 3 + 4 = 7
                bw.write_bits(u32::from(color), 4);
                rem -= 7;
            } else if chunk >= 4 {
                // 0000 1 0 LL CCCC (12 bits): L + 4 pixels (4..=7)
                bw.write_bits(0b00_0010, 6);
                bw.write_bits((chunk - 4) as u32, 2);
                bw.write_bits(u32::from(color), 4);
                rem -= chunk;
            } else {
                // 1..=3 literal pixels of non-zero color (4, 8, or 12 bits)
                for _ in 0..chunk {
                    bw.write_bits(u32::from(color), 4);
                }
                rem -= chunk;
            }
        }
    }

    // Mandatory 8-bit end-of-string terminator (`0000 0000`) + byte-boundary zero padding.
    bw.write_bits(0, 8);
    bw.flush_zero_pad();
}

/// ETSI EN 300 743 Table 26: 8-bit/pixel code string (`0x12`), terminated with `0x00 0x00`.
fn encode_8bit_string(row: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;

    while i < row.len() {
        let color = row[i];
        let mut run = 1usize;
        while i + run < row.len() && row[i + run] == color {
            run += 1;
        }
        i += run;

        let mut rem = run;
        while rem > 0 {
            let chunk = rem.min(127);
            if color == 0 {
                // 00 LL (L in 1..=127): L pixels of color 0
                out.push(0x00);
                out.push(chunk as u8);
            } else if chunk >= 3 {
                // 00 (0x80 | L) CC (L in 3..=127): L pixels of color CC
                out.push(0x00);
                out.push(0x80 | (chunk as u8));
                out.push(color);
            } else {
                // 1 or 2 literal pixels (ETSI forbids 0x80|L with L < 3)
                for _ in 0..chunk {
                    out.push(color);
                }
            }
            rem -= chunk;
        }
    }

    // Mandatory 2-byte end-of-string terminator (`0x00 0x00`).
    out.push(0x00);
    out.push(0x00);
}

// ---------------------------------------------------------------------------
// PES Data Field & MPEG-2 PES Framing (ETSI EN 300 743 Tables 2 & 3)
// ---------------------------------------------------------------------------

/// Wrap a slice of encoded ETSI segments as a PES data field: `0x20 0x00 <segments...> 0xFF`.
fn wrap_pes_data_field(segments: &[Vec<u8>]) -> Vec<u8> {
    let total_seg_bytes: usize = segments.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(3 + total_seg_bytes);
    out.push(0x20); // data_identifier
    out.push(0x00); // subtitle_stream_id
    for seg in segments {
        out.extend_from_slice(seg);
    }
    out.push(STUFFING); // end_of_PES_data_field_marker (0xFF)
    out
}

/// Encode a 33-bit 90 kHz PTS into 5 MPEG-2 PES timestamp bytes (`PTS_DTS_flags = 0b10`).
#[inline]
fn encode_pes_pts(pts_90k: u64) -> [u8; 5] {
    let pts = pts_90k & 0x1_FFFF_FFFF;
    [
        0x20 | ((((pts >> 30) & 0x07) as u8) << 1) | 0x01,
        ((pts >> 22) & 0xFF) as u8,
        ((((pts >> 15) & 0x7F) as u8) << 1) | 0x01,
        ((pts >> 7) & 0xFF) as u8,
        (((pts & 0x7F) as u8) << 1) | 0x01,
    ]
}

/// Emit one or more MPEG-2 PES packets (`00 00 01 BD`) sharing `pts_90k`, splitting cleanly on
/// segment boundaries whenever the Display Set exceeds `MAX_PES_SEGMENTS_LEN` (`65524` bytes).
fn write_pes_display_set(
    out: &mut Vec<u8>,
    pts_90k: u64,
    segments: &[Vec<u8>],
) -> Result<(), EncodeError> {
    if segments.is_empty() {
        return Ok(());
    }

    let pts_bytes = encode_pes_pts(pts_90k);
    let mut start = 0usize;

    while start < segments.len() {
        let mut chunk_bytes = 0usize;
        let mut end = start;

        while end < segments.len() {
            let seg_len = segments[end].len();
            if seg_len > MAX_PES_SEGMENTS_LEN {
                return Err(EncodeError::PayloadTooLarge {
                    format: "DVB-SUB PES segment",
                    size: seg_len,
                    limit: MAX_PES_SEGMENTS_LEN,
                });
            }
            if chunk_bytes + seg_len > MAX_PES_SEGMENTS_LEN {
                break;
            }
            chunk_bytes += seg_len;
            end += 1;
        }

        let pes_data_field_len = 3 + chunk_bytes;
        let pes_packet_len = (8 + pes_data_field_len) as u16;

        out.extend_from_slice(&[0x00, 0x00, 0x01, 0xBD]);
        out.extend_from_slice(&pes_packet_len.to_be_bytes());
        // 0x84: '10' marker + data_alignment_indicator = 1
        // 0x80: PTS_DTS_flags = 10 (PTS only)
        // 0x05: PES_header_data_length = 5 bytes
        out.extend_from_slice(&[0x84, 0x80, 0x05]);
        out.extend_from_slice(&pts_bytes);
        out.push(0x20);
        out.push(0x00);
        for seg in &segments[start..end] {
            out.extend_from_slice(seg);
        }
        out.push(STUFFING);

        start = end;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Unit & Round-Trip Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvb::{DvbParser, iter_segments, looks_like_dvb};

    fn solid_rgba(w: u16, h: u16, color: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        for _ in 0..(w as usize * h as usize) {
            out.extend_from_slice(&color);
        }
        out
    }

    fn patterned_rgba(w: u16, h: u16, palette: &[[u8; 4]]) -> Vec<u8> {
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let idx = (x / 3 + y * 2) % palette.len();
                out.extend_from_slice(&palette[idx]);
            }
        }
        out
    }

    fn assert_rgba_close(actual: &[u8], expected: &[u8], max_delta: u8) {
        assert_eq!(actual.len(), expected.len());
        for (i, (a, e)) in actual.chunks_exact(4).zip(expected.chunks_exact(4)).enumerate() {
            if e[3] == 0 {
                assert_eq!(a[3], 0, "pixel {i} expected transparent, got {a:?}");
                continue;
            }
            for ch in 0..4 {
                let diff = a[ch].abs_diff(e[ch]);
                assert!(
                    diff <= max_delta,
                    "pixel {i} channel {ch}: actual {a:?} vs expected {e:?} (diff {diff} > {max_delta})"
                );
            }
        }
    }

    #[test]
    fn round_trip_2bit_4bit_8bit_pes_and_dv() {
        let pal_2bit = [[0, 0, 0, 0], [255, 255, 255, 255], [255, 0, 0, 255], [0, 0, 255, 255]];
        let pal_4bit = [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
            [255, 0, 255, 255],
            [128, 128, 128, 180],
        ];
        let mut pal_8bit = vec![[0, 0, 0, 0]];
        for i in 1..=30u16 {
            pal_8bit.push([
                (i * 8) as u8,
                (255 - i * 7) as u8,
                ((i * 13) % 255) as u8,
                255,
            ]);
        }

        let cases: &[(&str, DvbBitDepth, &[[u8; 4]])] = &[
            ("2-bit", DvbBitDepth::Bits2, &pal_2bit),
            ("4-bit", DvbBitDepth::Bits4, &pal_4bit),
            ("8-bit", DvbBitDepth::Bits8, &pal_8bit),
        ];

        for &(label, bit_depth, pal) in cases {
            for framing in [DvbFraming::Pes, DvbFraming::Dv] {
                let w = 64u16;
                let h = 16u16;
                let rgba = patterned_rgba(w, h, pal);
                let cue = EncodeCue::new(
                    1_000,
                    3_500,
                    vec![EncodeRegion::from_rgba(120, 400, w, h, rgba.clone())],
                );

                let opts = DvbEncodeOptions {
                    screen_width: 1920,
                    screen_height: 1080,
                    bit_depth,
                    framing,
                    color_matrix: ColorMatrix::Bt601Full,
                    ..Default::default()
                };

                let bytes = encode_dvb(&[cue], opts).expect("encode_dvb");
                assert!(looks_like_dvb(&bytes), "{label} {framing:?} should be detected as DVB");

                let mut parser = DvbParser::new();
                let count = parser.parse(&bytes);
                assert_eq!(count, 2, "{label} {framing:?}: visible + clear DS");
                assert_eq!(parser.screen_width(), 1920);
                assert_eq!(parser.screen_height(), 1080);
                assert_eq!(parser.get_cue_start_time(0), 1000.0);
                assert_eq!(parser.get_cue_end_time(0), 3500.0);
                assert!(parser.render_at_index(1).is_none(), "second DS must clear screen");

                let frame = parser.render_at_index(0).expect("visible frame");
                assert_eq!(frame.compositions.len(), 1);
                let comp = &frame.compositions[0];
                assert_eq!((comp.x, comp.y, comp.width, comp.height), (120, 400, w, h));
                assert_rgba_close(&comp.rgba, &rgba, 6);
            }
        }
    }

    #[test]
    fn sd_omits_dds_and_hd_auto_emits_dds() {
        let rgba = solid_rgba(20, 8, [255, 255, 255, 255]);
        let cue = EncodeCue::new(500, 2_000, vec![EncodeRegion::from_rgba(40, 80, 20, 8, rgba)]);

        // SD 720x576 -> emit_dds: None omits DDS
        let sd_opts = DvbEncodeOptions {
            screen_width: 720,
            screen_height: 576,
            ..Default::default()
        };
        let sd_pkts = encode_dvb_raw_packets(std::slice::from_ref(&cue), sd_opts.clone()).unwrap();
        assert_eq!(sd_pkts.len(), 2);
        let sd_segs = iter_segments(&sd_pkts[0].payload);
        assert!(
            !sd_segs.iter().any(|s| s.segment_type == DISPLAY_DEFINITION),
            "SD 720x576 must omit DDS by default"
        );
        // Canonical order: PCS -> RCS -> CDS -> ODS -> EDS
        let types: Vec<u8> = sd_segs.iter().map(|s| s.segment_type).collect();
        assert_eq!(
            types,
            vec![
                PAGE_COMPOSITION,
                REGION_COMPOSITION,
                CLUT_DEFINITION,
                OBJECT_DATA,
                END_OF_DISPLAY_SET
            ]
        );

        let sd_bytes = encode_dvb(std::slice::from_ref(&cue), sd_opts).unwrap();
        let mut parser = DvbParser::new();
        parser.parse(&sd_bytes);
        assert_eq!((parser.screen_width(), parser.screen_height()), (720, 576));

        // HD 1920x1080 -> emit_dds: None auto-emits DDS
        let hd_opts = DvbEncodeOptions::default();
        let hd_pkts = encode_dvb_raw_packets(std::slice::from_ref(&cue), hd_opts.clone()).unwrap();
        let hd_segs = iter_segments(&hd_pkts[0].payload);
        let hd_types: Vec<u8> = hd_segs.iter().map(|s| s.segment_type).collect();
        assert_eq!(
            hd_types,
            vec![
                DISPLAY_DEFINITION,
                PAGE_COMPOSITION,
                REGION_COMPOSITION,
                CLUT_DEFINITION,
                OBJECT_DATA,
                END_OF_DISPLAY_SET
            ]
        );
        // Verify 0-indexed DDS dimensions: 1919, 1079
        assert_eq!(hd_segs[0].data, &[0x00, 0x07, 0x7F, 0x04, 0x37]);

        let hd_bytes = encode_dvb(&[cue], hd_opts).unwrap();
        parser.parse(&hd_bytes);
        assert_eq!((parser.screen_width(), parser.screen_height()), (1920, 1080));
    }

    #[test]
    fn default_auto_limited_range_and_opaque_black_stays_opaque() {
        let w = 16u16;
        let h = 4u16;
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                let px = if x < 8 {
                    [0, 0, 0, 255] // opaque black — MUST NOT become Y=0 transparent!
                } else if y < 2 {
                    [255, 255, 255, 255] // opaque white
                } else {
                    [0, 0, 0, 0] // transparent
                };
                rgba.extend_from_slice(&px);
            }
        }

        let cue = EncodeCue::new(1_000, 3_000, vec![EncodeRegion::from_rgba(10, 20, w, h, rgba)]);
        let bytes = encode_dvb(&[cue], DvbEncodeOptions::default()).unwrap();

        let mut parser = DvbParser::new();
        parser.parse(&bytes);
        let frame = parser.render_at_index(0).expect("frame");
        let comp = &frame.compositions[0];

        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = (y * w as usize + x) * 4;
                let px = &comp.rgba[off..off + 4];
                if x < 8 {
                    // Opaque black encoded with BT.601 limited has Y=16, T=0 => alpha=255!
                    assert_eq!(px[3], 255, "opaque black at ({x},{y}) must remain opaque!");
                    assert!(px[0] <= 24 && px[1] <= 24 && px[2] <= 24);
                } else if y < 2 {
                    // Opaque white encoded with BT.601 limited has Y=235, T=0 => ~235 in full-range decoder
                    assert_eq!(px[3], 255);
                    assert!(px[0] >= 230 && px[1] >= 230 && px[2] >= 230);
                } else {
                    assert_eq!(px[3], 0, "transparent pixel at ({x},{y}) must stay transparent");
                }
            }
        }
    }

    #[test]
    fn multi_region_sorted_by_y_and_back_to_back_clear_timing() {
        let top = EncodeRegion::from_rgba(100, 50, 16, 4, solid_rgba(16, 4, [255, 255, 0, 255]));
        let bot = EncodeRegion::from_rgba(100, 900, 16, 4, solid_rgba(16, 4, [0, 255, 255, 255]));

        // Intentionally pass bottom before top to verify PCS ascending-y sorting.
        let cue1 = EncodeCue::new(1_000, 3_000, vec![bot, top]);
        // Cue 2 starts at exact end of cue 1 (3_000) -> no redundant clear DS between cue1 & cue2!
        let cue2 = EncodeCue::new(
            3_000,
            5_500,
            vec![EncodeRegion::from_rgba(
                200,
                500,
                12,
                4,
                solid_rgba(12, 4, [255, 0, 255, 255]),
            )],
        );
        // Cue 3 has a gap after cue 2 -> clear DS MUST be emitted at 5_500 and at 9_000!
        let cue3 = EncodeCue::new(
            7_000,
            9_000,
            vec![EncodeRegion::from_rgba(
                300,
                600,
                12,
                4,
                solid_rgba(12, 4, [0, 255, 0, 255]),
            )],
        );

        let pkts =
            encode_dvb_raw_packets(&[cue1.clone(), cue2.clone(), cue3.clone()], DvbEncodeOptions::default())
                .unwrap();
        // Expect 5 packets: 1000 (cue1), 3000 (cue2), 5500 (clear), 7000 (cue3), 9000 (clear)
        let pts_list: Vec<u32> = pkts.iter().map(|p| p.pts_ms).collect();
        assert_eq!(pts_list, vec![1_000, 3_000, 5_500, 7_000, 9_000]);

        // Verify segments_only strips `20 00` and `FF` cleanly for Matroska S_DVBSUB.
        let raw_segs = pkts[0].segments_only();
        assert_eq!(raw_segs[0], SYNC_BYTE);
        assert_eq!(raw_segs[raw_segs.len() - 6..], [SYNC_BYTE, END_OF_DISPLAY_SET, 0, 1, 0, 0]);

        let bytes = encode_dvb(&[cue1, cue2, cue3], DvbEncodeOptions::default()).unwrap();
        let mut parser = DvbParser::new();
        assert_eq!(parser.parse(&bytes), 5);
        assert_eq!(parser.get_cue_start_time(0), 1000.0);
        assert_eq!(parser.get_cue_end_time(0), 3000.0);
        assert_eq!(parser.get_cue_start_time(1), 3000.0);
        assert_eq!(parser.get_cue_end_time(1), 5500.0);
        assert!(parser.render_at_index(2).is_none()); // clear at 5500
        assert_eq!(parser.get_cue_start_time(3), 7000.0);
        assert_eq!(parser.get_cue_end_time(3), 9000.0);
        assert!(parser.render_at_index(4).is_none()); // clear at 9000

        let frame0 = parser.render_at_index(0).expect("cue1 frame");
        assert_eq!(frame0.compositions.len(), 2);
        assert_eq!(frame0.compositions[0].y, 50);
        assert_eq!(frame0.compositions[1].y, 900);
    }

    #[test]
    fn incremental_encode_cue_bytes_streams_into_parser_feed() {
        let mut enc = DvbEncoder::new(DvbEncodeOptions {
            framing: DvbFraming::Pes,
            color_matrix: ColorMatrix::Bt601Full,
            ..Default::default()
        })
        .unwrap();

        let cue1 = EncodeCue::new(
            1_000,
            2_500,
            vec![EncodeRegion::from_rgba(50, 100, 16, 4, solid_rgba(16, 4, [255, 0, 0, 255]))],
        );
        let cue2 = EncodeCue::new(
            4_000,
            6_000,
            vec![EncodeRegion::from_rgba(80, 200, 16, 4, solid_rgba(16, 4, [0, 255, 0, 255]))],
        );

        let chunk1 = enc.encode_cue_bytes(&cue1).unwrap();
        let chunk2 = enc.encode_cue_bytes(&cue2).unwrap();

        let mut parser = DvbParser::new();
        assert_eq!(parser.feed(&chunk1), 2);
        assert_eq!(parser.feed(&chunk2), 2);
        assert_eq!(parser.count(), 4);
        assert_eq!(parser.get_cue_start_time(0), 1000.0);
        assert_eq!(parser.get_cue_end_time(0), 2500.0);
        assert_eq!(parser.get_cue_start_time(2), 4000.0);
        assert_eq!(parser.get_cue_end_time(2), 6000.0);
    }

    #[test]
    fn indexed_buffer_and_odd_height_padding() {
        let pal = vec![[0, 0, 0, 0], [255, 255, 255, 255], [200, 50, 50, 255]];
        // 10x3 odd height -> padded to 10x4 with transparent bottom row
        let mut idx = vec![0u8; 30];
        for y in 0..3 {
            for x in 0..10 {
                idx[y * 10 + x] = ((x + y) % 3) as u8;
            }
        }
        let cue = EncodeCue::new(
            500,
            2_500,
            vec![EncodeRegion::from_indexed(20, 30, 10, 3, idx, pal)],
        );

        let opts = DvbEncodeOptions {
            bit_depth: DvbBitDepth::Bits4,
            even_height: true,
            color_matrix: ColorMatrix::Bt601Full,
            ..Default::default()
        };
        let bytes = encode_dvb(&[cue], opts).unwrap();
        let mut parser = DvbParser::new();
        parser.parse(&bytes);
        let frame = parser.render_at_index(0).expect("frame");
        assert_eq!(frame.compositions[0].height, 4);
        // Bottom padded row must be completely transparent
        let row3 = &frame.compositions[0].rgba[3 * 10 * 4..4 * 10 * 4];
        assert!(row3.chunks_exact(4).all(|px| px[3] == 0));
    }

    #[test]
    fn all_rle_run_lengths_round_trip_exact() {
        // Test every tricky boundary run length: 1, 2, 3, 4, 7, 8, 9, 10, 11, 12, 24, 25, 27, 28, 29, 127, 128, 280, 284, 300
        let run_lengths = [1, 2, 3, 4, 7, 8, 9, 10, 11, 12, 24, 25, 27, 28, 29, 127, 128, 280, 284, 300];
        let mut row0 = Vec::new();
        let mut row1 = Vec::new();
        for (i, &len) in run_lengths.iter().enumerate() {
            let c0 = if i % 2 == 0 { 0u8 } else { ((i % 3) + 1) as u8 };
            let c1 = if i % 2 == 0 { ((i % 3) + 1) as u8 } else { 0u8 };
            row0.extend(std::iter::repeat_n(c0, len));
            row1.extend(std::iter::repeat_n(c1, len));
        }
        let width = row0.len();

        for bit_depth in [DvbBitDepth::Bits2, DvbBitDepth::Bits4, DvbBitDepth::Bits8] {
            let depth_bits = match bit_depth {
                DvbBitDepth::Bits2 => 2,
                DvbBitDepth::Bits4 => 4,
                DvbBitDepth::Bits8 => 8,
            };

            let mut top = encode_scanline(&row0, bit_depth);
            top.extend_from_slice(&encode_scanline(&row1, bit_depth));
            let mut bot = encode_scanline(&row1, bit_depth);
            bot.extend_from_slice(&encode_scanline(&row0, bit_depth));

            let mut region = vec![0xFFu8; width * 4];
            crate::dvb::decode_object_field(
                &mut region,
                width,
                4,
                crate::dvb::ObjectField {
                    depth: depth_bits,
                    x: 0,
                    y: 0,
                    data: &top,
                    field_index: 0,
                    non_modifying: false,
                },
            );
            crate::dvb::decode_object_field(
                &mut region,
                width,
                4,
                crate::dvb::ObjectField {
                    depth: depth_bits,
                    x: 0,
                    y: 0,
                    data: &bot,
                    field_index: 1,
                    non_modifying: false,
                },
            );

            assert_eq!(&region[0..width], row0.as_slice(), "{bit_depth:?} row 0 mismatch");
            assert_eq!(&region[width..2 * width], row1.as_slice(), "{bit_depth:?} row 1 mismatch");
            assert_eq!(&region[2 * width..3 * width], row1.as_slice(), "{bit_depth:?} row 2 mismatch");
            assert_eq!(&region[3 * width..4 * width], row0.as_slice(), "{bit_depth:?} row 3 mismatch");
        }
    }

    #[test]
    fn large_display_set_splits_across_multiple_pes_packets() {
        // Build a noisy 8-bit 400x200 image (~80 KiB RLE) that exceeds one 65527-byte PES packet.
        let w = 400u16;
        let h = 200u16;
        let mut palette = Vec::with_capacity(200);
        palette.push([0, 0, 0, 0]);
        for i in 1..200u8 {
            palette.push([i, 255 - i, i.wrapping_mul(3), 255]);
        }
        let mut indices = Vec::with_capacity(w as usize * h as usize);
        let mut state = 0x1234_5678u32;
        for _ in 0..(w as usize * h as usize) {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            indices.push(1 + ((state >> 16) as u8 % 199));
        }

        let cue = EncodeCue::new(
            2_000,
            5_000,
            vec![EncodeRegion::from_indexed(10, 20, w, h, indices.clone(), palette)],
        );
        let opts = DvbEncodeOptions {
            screen_width: 1920,
            screen_height: 1080,
            bit_depth: DvbBitDepth::Bits8,
            framing: DvbFraming::Pes,
            color_matrix: ColorMatrix::Bt601Full,
            ..Default::default()
        };

        let bytes = encode_dvb(&[cue], opts).unwrap();
        // Count PES start codes `00 00 01 BD` — must be >= 3 (>= 2 for show DS + 1 for clear DS).
        let pes_count = bytes
            .windows(4)
            .filter(|w| *w == [0x00, 0x00, 0x01, 0xBD])
            .count();
        assert!(pes_count >= 3, "expected multi-PES split, got only {pes_count} PES packets");

        let mut parser = DvbParser::new();
        assert_eq!(parser.parse(&bytes), 2);
        let frame = parser.render_at_index(0).expect("split frame");
        assert_eq!(frame.compositions.len(), 1);
        assert_eq!((frame.compositions[0].width, frame.compositions[0].height), (w, h));
    }

    #[test]
    fn raw_framing_and_error_cases() {
        // Invalid zero dimensions
        assert!(matches!(
            DvbEncoder::new(DvbEncodeOptions {
                screen_width: 0,
                screen_height: 1080,
                ..Default::default()
            }),
            Err(EncodeError::InvalidDimensions { .. })
        ));

        // Raw framing emits PES data field starting with 0x20 0x00 and ending with 0xFF
        let cue = EncodeCue::new(
            1_000,
            2_000,
            vec![EncodeRegion::from_rgba(0, 0, 8, 4, solid_rgba(8, 4, [255, 255, 255, 255]))],
        );
        let raw = encode_dvb(
            &[cue],
            DvbEncodeOptions {
                framing: DvbFraming::Raw,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(&raw[..2], &[0x20, 0x00]);
        assert_eq!(*raw.last().unwrap(), 0xFF);
    }

    #[test]
    fn page_version_wraps_mod_16_and_overlaps_respect_timeline_mode() {
        let mut enc = DvbEncoder::new(DvbEncodeOptions {
            framing: DvbFraming::Raw,
            ..Default::default()
        })
        .unwrap();

        // Emit 10 cues (= 20 Display Sets: show + clear) and check page_version wraps cleanly mod 16.
        let mut versions = Vec::new();
        for i in 0..10u32 {
            let cue = EncodeCue::new(
                i * 3_000,
                i * 3_000 + 1_500,
                vec![EncodeRegion::from_rgba(
                    10,
                    10,
                    8,
                    4,
                    solid_rgba(8, 4, [255, 255, 255, 255]),
                )],
            );
            let bytes = enc.encode_cue_bytes(&cue).unwrap();
            // Two PES data fields concatenated: split on `0x20 0x00` or scan segments.
            // Each Display Set has DDS(11) + PCS + ... + EDS(6) + 0xFF.
            let mut pos = 0usize;
            while pos < bytes.len() {
                assert_eq!(&bytes[pos..pos + 2], &[0x20, 0x00]);
                pos += 2;
                let segs = iter_segments(&bytes[pos..]);
                let pcs = segs
                    .iter()
                    .find(|s| s.segment_type == PAGE_COMPOSITION)
                    .expect("PCS");
                versions.push((pcs.data[1] >> 4) & 0x0F);
                let seg_total: usize = segs.iter().map(|s| 6 + s.data.len()).sum();
                pos += seg_total;
                assert_eq!(bytes[pos], 0xFF);
                pos += 1;
            }
        }
        let expected: Vec<u8> = (0..20u8).map(|v| v & 0x0F).collect();
        assert_eq!(versions, expected);

        // TimelineMode::RejectOverlaps rejects overlapping cues; FlattenOverlaps splits them.
        let c1 = EncodeCue::new(
            1_000,
            4_000,
            vec![EncodeRegion::from_rgba(10, 10, 8, 4, solid_rgba(8, 4, [255, 0, 0, 255]))],
        );
        let c2 = EncodeCue::new(
            2_500,
            5_000,
            vec![EncodeRegion::from_rgba(10, 80, 8, 4, solid_rgba(8, 4, [0, 255, 0, 255]))],
        );
        assert!(matches!(
            encode_dvb(
                &[c1.clone(), c2.clone()],
                DvbEncodeOptions {
                    timeline_mode: TimelineMode::RejectOverlaps,
                    ..Default::default()
                }
            ),
            Err(EncodeError::OverlappingCues { .. })
        ));
        let pkts = encode_dvb_raw_packets(&[c1, c2], DvbEncodeOptions::default()).unwrap();
        let pts: Vec<u32> = pkts.iter().map(|p| p.pts_ms).collect();
        assert_eq!(pts, vec![1_000, 2_500, 4_000, 5_000]);
    }

    #[test]
    fn indexed_downquantization_and_cds_single_depth_flag_invariant() {
        // 8-color indexed buffer encoded as 2-bit (max 4 colors) must down-quantize cleanly
        // and emit CDS entries with ONLY the 0x80 (2-bit) + 0x01 (full_range) flags.
        let pal: Vec<[u8; 4]> = vec![
            [0, 0, 0, 0],
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
            [255, 0, 255, 255],
            [0, 255, 255, 255],
            [255, 255, 255, 255],
        ];
        let indices: Vec<u8> = (0..64).map(|i| (i % 8) as u8).collect();
        let cue = EncodeCue::new(
            1_000,
            2_000,
            vec![EncodeRegion::from_indexed(0, 0, 16, 4, indices, pal)],
        );

        for (bit_depth, expected_flag) in [
            (DvbBitDepth::Bits2, 0x81u8),
            (DvbBitDepth::Bits4, 0x41u8),
            (DvbBitDepth::Bits8, 0x21u8),
        ] {
            let pkts = encode_dvb_raw_packets(
                std::slice::from_ref(&cue),
                DvbEncodeOptions {
                    bit_depth,
                    dither: DitherMode::FloydSteinberg,
                    ..Default::default()
                },
            )
            .unwrap();
            let segs = iter_segments(&pkts[0].payload);
            let cds = segs
                .iter()
                .find(|s| s.segment_type == CLUT_DEFINITION)
                .expect("CDS");
            let mut off = 2usize;
            while off < cds.data.len() {
                let flags = cds.data[off + 1];
                assert_eq!(flags, expected_flag, "CDS entry flags must set exactly one depth bit + full_range=1");
                off += 6;
            }
            // Also verify ODS segment_length is ALWAYS even (ETSI Table 19).
            for ods in segs.iter().filter(|s| s.segment_type == OBJECT_DATA) {
                assert_eq!(ods.data.len() % 2, 0, "ODS segment_length must be even");
            }
        }
    }

    /// Minimal MPEG-2 TS muxer (PAT + PMT with DVB subtitling descriptor + PES PID 0x0101)
    /// used solely to feed our MPEG-2 PES output directly into `ffprobe`/`ffmpeg`.
    fn wrap_pes_in_mpegts(pes_stream: &[u8], page_id: u16, is_hd: bool) -> Vec<u8> {
        fn crc32_mpeg2(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= (b as u32) << 24;
                for _ in 0..8 {
                    if (crc & 0x8000_0000) != 0 {
                        crc = (crc << 1) ^ 0x04C1_1DB7;
                    } else {
                        crc <<= 1;
                    }
                }
            }
            crc
        }

        fn push_psi_packet(out: &mut Vec<u8>, pid: u16, section_without_crc: &[u8]) {
            let crc = crc32_mpeg2(section_without_crc);
            let mut pkt = [0xFFu8; 188];
            pkt[0] = 0x47;
            pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
            pkt[2] = (pid & 0xFF) as u8;
            pkt[3] = 0x10; // payload only, cc=0
            pkt[4] = 0x00; // pointer_field
            let start = 5;
            let len = section_without_crc.len();
            pkt[start..start + len].copy_from_slice(section_without_crc);
            pkt[start + len..start + len + 4].copy_from_slice(&crc.to_be_bytes());
            out.extend_from_slice(&pkt);
        }

        let mut ts = Vec::new();

        // PAT (PID 0x0000): program 1 -> PMT PID 0x0100
        let pat = [
            0x00, // table_id = PAT
            0xB0, 0x0D, // section_syntax_indicator=1, section_length=13
            0x00, 0x01, // transport_stream_id
            0xC1, // version=0, current_next=1
            0x00, 0x00, // section_number, last_section_number
            0x00, 0x01, // program_number = 1
            0xE1, 0x00, // reserved (111) + PMT PID 0x0100
        ];
        push_psi_packet(&mut ts, 0x0000, &pat);

        // PMT (PID 0x0100): stream_type 0x06 (Private Data) on PID 0x0101 + DVB subtitling descriptor (0x59)
        let subtitling_type = if is_hd { 0x14u8 } else { 0x10u8 };
        let mut pmt = vec![
            0x02, // table_id = PMT
            0xB0, 0x1C, // section_length = 28 (9 header + 5 stream + 10 descriptor + 4 CRC)
            0x00, 0x01, // program_number = 1
            0xC1, // version=0, current_next=1
            0x00, 0x00, // section_number, last_section_number
            0xE1, 0x01, // PCR_PID = 0x0101
            0xF0, 0x00, // program_info_length = 0
            0x06, // stream_type = Private Data (DVB subtitles)
            0xE1, 0x01, // elementary_PID = 0x0101
            0xF0, 0x0A, // ES_info_length = 10
            0x59, 0x08, // DVB subtitling descriptor, length = 8
            b'e', b'n', b'g', // ISO 639 language
            subtitling_type,
        ];
        pmt.extend_from_slice(&page_id.to_be_bytes()); // composition_page_id
        pmt.extend_from_slice(&page_id.to_be_bytes()); // ancillary_page_id
        push_psi_packet(&mut ts, 0x0100, &pmt);

        // Packetize each individual PES packet (`00 00 01 BD ...`) onto PID 0x0101 with PUSI=1 on start.
        let mut cc = 0u8;
        let mut off = 0usize;
        while off + 6 <= pes_stream.len() {
            assert_eq!(&pes_stream[off..off + 4], &[0x00, 0x00, 0x01, 0xBD]);
            let pes_len = u16::from_be_bytes([pes_stream[off + 4], pes_stream[off + 5]]) as usize;
            let pes_pkt = &pes_stream[off..off + 6 + pes_len];
            off += 6 + pes_len;

            let mut p_off = 0usize;
            let mut first = true;
            while p_off < pes_pkt.len() {
                let mut pkt = [0xFFu8; 188];
                pkt[0] = 0x47;
                pkt[1] = (if first { 0x40 } else { 0x00 }) | 0x01;
                pkt[2] = 0x01; // PID 0x0101
                let rem = pes_pkt.len() - p_off;
                if rem >= 184 {
                    pkt[3] = 0x10 | (cc & 0x0F); // payload only
                    pkt[4..188].copy_from_slice(&pes_pkt[p_off..p_off + 184]);
                    p_off += 184;
                } else {
                    // Use adaptation field stuffing for exact PES packet framing.
                    pkt[3] = 0x30 | (cc & 0x0F); // adaptation + payload
                    let stuff = 184 - rem;
                    if stuff == 1 {
                        pkt[4] = 0; // adaptation_field_length = 0 (1 byte total)
                        pkt[5..5 + rem].copy_from_slice(&pes_pkt[p_off..]);
                    } else {
                        pkt[4] = (stuff - 1) as u8;
                        pkt[5] = 0x00; // adaptation flags
                        // bytes 6..4+stuff are already 0xFF stuffing
                        pkt[4 + stuff..188].copy_from_slice(&pes_pkt[p_off..]);
                    }
                    p_off = pes_pkt.len();
                }
                ts.extend_from_slice(&pkt);
                cc = (cc + 1) & 0x0F;
                first = false;
            }
        }

        ts
    }

    #[test]
    fn ffmpeg_mpeg_pes_verification_if_available() {
        use std::process::Command;

        if Command::new("ffmpeg").arg("-version").output().is_err()
            || Command::new("ffprobe").arg("-version").output().is_err()
        {
            return; // Skip gracefully when ffmpeg/ffprobe are not installed.
        }

        let w = 64u16;
        let h = 16u16;
        let rgba = patterned_rgba(
            w,
            h,
            &[
                [0, 0, 0, 0],
                [255, 255, 255, 255],
                [255, 0, 0, 255],
                [0, 0, 0, 255],
            ],
        );
        let cue = EncodeCue::new(
            1_000,
            3_000,
            vec![EncodeRegion::from_rgba(100, 400, w, h, rgba)],
        );

        for (name, bit_depth, sw, sh) in [
            ("2bit_sd", DvbBitDepth::Bits2, 720u16, 576u16),
            ("4bit_hd", DvbBitDepth::Bits4, 1920u16, 1080u16),
            ("8bit_hd", DvbBitDepth::Bits8, 1920u16, 1080u16),
        ] {
            let pes = encode_dvb(
                std::slice::from_ref(&cue),
                DvbEncodeOptions {
                    screen_width: sw,
                    screen_height: sh,
                    bit_depth,
                    framing: DvbFraming::Pes,
                    ..Default::default()
                },
            )
            .unwrap();

            let ts = wrap_pes_in_mpegts(&pes, 1, sw != 720 || sh != 576);
            let tmp_path = std::env::temp_dir().join(format!(
                "libbitsub_dvb_test_{name}_{}.ts",
                std::process::id()
            ));
            std::fs::write(&tmp_path, &ts).expect("write temp ts");

            // 1. Verify ffprobe identifies `dvb_subtitle` stream and both timed PES packets (1.0s & 3.0s).
            let probe = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_name:packet=pts_time",
                    "-of",
                    "default=noprint_wrappers=1",
                ])
                .arg(&tmp_path)
                .output()
                .expect("run ffprobe");
            assert!(
                probe.status.success(),
                "ffprobe failed for {name}: {}",
                String::from_utf8_lossy(&probe.stderr)
            );
            let stdout = String::from_utf8_lossy(&probe.stdout);
            assert!(
                stdout.contains("codec_name=dvb_subtitle"),
                "ffprobe did not detect dvb_subtitle for {name}: {stdout}"
            );
            assert!(
                stdout.contains("pts_time=1.000000") && stdout.contains("pts_time=3.000000"),
                "ffprobe missing expected PTS timestamps for {name}: {stdout}"
            );

            // 2. Decode with ffmpeg's real dvbsubdec + overlay onto canvas with `-err_detect explode`.
            let decode = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-err_detect",
                    "explode",
                    "-i",
                ])
                .arg(&tmp_path)
                .args([
                    "-filter_complex",
                    &format!("color=s={sw}x{sh}:d=4[bg];[bg][0:s:0]overlay"),
                    "-frames:v",
                    "25",
                    "-f",
                    "null",
                    "-",
                ])
                .output()
                .expect("run ffmpeg");

            let _ = std::fs::remove_file(&tmp_path);

            let stderr = String::from_utf8_lossy(&decode.stderr);
            assert!(
                decode.status.success() && stderr.trim().is_empty(),
                "ffmpeg dvbsub decode failed for {name}: status={:?}, stderr={stderr}",
                decode.status
            );
        }
    }

    #[test]
    fn bit_writer_64bit_matches_bit_by_bit_reference() {
        fn ref_write(ops: &[(u32, u8)]) -> Vec<u8> {
            let mut out = Vec::new();
            let mut cur = 0u8;
            let mut used = 0u8;
            for &(val, cnt) in ops {
                for shift in (0..cnt).rev() {
                    cur = (cur << 1) | (((val >> shift) & 1) as u8);
                    used += 1;
                    if used == 8 {
                        out.push(cur);
                        cur = 0;
                        used = 0;
                    }
                }
            }
            if used > 0 {
                out.push(cur << (8 - used));
            }
            out
        }

        let mut ops = Vec::new();
        let mut state = 0x1234_5678u32;
        for step in 0..200u32 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let count = ((step % 33) as u8).min(32);
            let value = if count == 32 {
                state
            } else if count == 0 {
                0
            } else {
                state & ((1u32 << count) - 1)
            };
            ops.push((value, count));

            let mut fast = Vec::new();
            let mut bw = BitWriter::new(&mut fast);
            for &(v, c) in &ops {
                bw.write_bits(v, c);
            }
            bw.flush_zero_pad();
            assert_eq!(fast, ref_write(&ops), "BitWriter mismatch at step {step}");
        }
    }
}
