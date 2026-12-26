//! VobSub parser.

use memchr::memchr;
use std::collections::HashMap;

use super::deband::palette_needs_deband;
use super::mks_parser::{MksCue, TrackCompression, decode_mks_cue_packet, index_vobsub_mks};
use super::rle::{fill_rgba_span, read_rle_code};
use super::sub_parser::{scan_subtitle_duration, scan_subtitle_packet};
use super::{
    DebandConfig, IdxParseResult, MAX_VOBSUB_IMAGE_PIXELS, SubtitlePacket, SubtitlePacketData,
    VobSubColconBand, VobSubPalette, VobSubTimestamp, apply_deband, apply_deband_cropped,
    decode_vobsub_rle, decode_vobsub_rle_cropped, parse_idx, parse_subtitle_packet,
};
use crate::utils::{binary_search_timestamp, crop_rgba_rect, scan_rgba_opaque_bounds};

/// Byte budget for parsed packets held in `packet_cache`.
const MAX_PACKET_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Debanding allocates a second full-size buffer; skip it above 1080p area.
const MAX_DEBAND_PIXELS: usize = 1920 * 1080;

/// Lazy Matroska subtitle backing store: keeps raw container bytes plus
/// single-pass indexed cue byte ranges and `BlockDuration`s without eagerly
/// inflating zlib blocks or synthesizing MPEG-2 PS/PES streams.
struct MksSource {
    data: Vec<u8>,
    compression: TrackCompression,
    cues: Vec<MksCue>,
}

/// VobSub subtitle parser and renderer.
pub struct VobSubParser {
    /// Parsed IDX data
    idx_data: Option<IdxParseResult>,
    /// Raw SUB file data
    sub_data: Option<Vec<u8>>,
    /// Lazy MKS backing store (when loaded via `load_from_mks`)
    mks_source: Option<MksSource>,
    /// Timestamps in milliseconds for quick lookup
    timestamps_ms: Vec<u32>,
    /// Cache for decoded subtitle packets, keyed by SUB file position or MKS payload offset
    packet_cache: HashMap<u64, Option<SubtitlePacket>>,
    /// Approximate bytes held by `packet_cache`
    packet_cache_bytes: usize,
    /// Debanding configuration
    deband_config: DebandConfig,
    /// Whether the parser was loaded from IDX metadata.
    loaded_from_idx: bool,
    /// Last non-fatal render issue for diagnostics.
    last_render_issue: Option<String>,
}

impl VobSubParser {
    /// Create a new VobSub parser.
    pub fn new() -> Self {
        Self {
            idx_data: None,
            sub_data: None,
            mks_source: None,
            timestamps_ms: Vec::new(),
            packet_cache: HashMap::new(),
            packet_cache_bytes: 0,
            deband_config: DebandConfig::default(),
            loaded_from_idx: false,
            last_render_issue: None,
        }
    }

    /// Load VobSub from IDX content and SUB data.
    pub fn load_from_data(&mut self, idx_content: &str, sub_data: Vec<u8>) {
        self.dispose();
        self.apply_loaded_data(parse_idx(idx_content), sub_data, true);
    }

    pub fn load_from_idx(&mut self, idx_content: &str) {
        self.dispose();
        let idx = parse_idx(idx_content);
        self.timestamps_ms = idx.timestamps.iter().map(|t| t.timestamp_ms).collect();
        self.idx_data = Some(idx);
        self.sub_data = None;
        self.mks_source = None;
        self.loaded_from_idx = true;
    }

    pub fn attach_sub_data(&mut self, sub_data: Vec<u8>) {
        self.clear_cache();
        self.last_render_issue = None;
        self.mks_source = None;
        self.sub_data = Some(sub_data);
    }

    pub fn has_sub_data(&self) -> bool {
        self.sub_data.is_some() || self.mks_source.is_some()
    }

    /// Load VobSub from a Matroska subtitle container with embedded S_VOBSUB tracks.
    pub fn load_from_mks(&mut self, mks_data: &[u8]) -> Result<(), String> {
        self.load_from_mks_owned(mks_data.to_vec())
    }

    /// Load VobSub from an owned Matroska subtitle container buffer without
    /// copying the container bytes.
    pub fn load_from_mks_owned(&mut self, mks_data: Vec<u8>) -> Result<(), String> {
        self.dispose();

        let indexed = index_vobsub_mks(&mks_data)?;

        let mut idx = parse_idx(&indexed.idx_header);
        idx.timestamps.clear();
        if indexed.language.is_some() {
            idx.metadata.language = indexed.language;
        }
        if indexed.track_id.is_some() {
            idx.metadata.id = indexed.track_id;
        }

        self.timestamps_ms = indexed.cues.iter().map(|cue| cue.timestamp_ms).collect();
        self.idx_data = Some(idx);
        self.sub_data = None;
        self.mks_source = Some(MksSource {
            data: mks_data,
            compression: indexed.compression,
            cues: indexed.cues,
        });
        self.loaded_from_idx = true;
        Ok(())
    }

    /// Load VobSub from SUB file only (scans for timestamps).
    pub fn load_from_sub_only(&mut self, sub_data: Vec<u8>) {
        self.dispose();

        // Default palette
        let palette = VobSubPalette::default();

        // Pre-allocate with estimate (roughly 1 subtitle per 10KB)
        let estimated_count = (sub_data.len() / 10000).max(32);
        let mut timestamps: Vec<VobSubTimestamp> = Vec::with_capacity(estimated_count);
        let mut offset = 0;
        let len = sub_data.len();

        // Look for MPEG-2 PS pack start code
        while offset < len.saturating_sub(4) {
            // Find next potential start code (0x00 0x00 0x01 0xBA)
            if let Some(pos) = memchr(0x00, &sub_data[offset..]) {
                let candidate = offset + pos;

                // Check for full start code: 00 00 01 BA
                if candidate + 3 < len
                    && sub_data[candidate + 1] == 0x00
                    && sub_data[candidate + 2] == 0x01
                    && sub_data[candidate + 3] == 0xBA
                {
                    let (packet, scan_end) = scan_subtitle_packet(&sub_data, candidate);
                    if let Some(packet) = packet
                        && packet.width > 0
                        && packet.height > 0
                    {
                        timestamps.push(VobSubTimestamp {
                            timestamp_ms: packet.timestamp_ms,
                            file_position: candidate as u64,
                        });
                    }
                    // Resume where the packet scan stopped rather than rescanning
                    // the same bytes from every following pack header.
                    offset = scan_end.max(candidate + 1);
                    continue;
                }
                offset = candidate + 1;
            } else {
                // No more 0x00 bytes found
                break;
            }
        }

        // Sort and store
        timestamps.sort_by_key(|t| t.timestamp_ms);
        self.timestamps_ms = timestamps.iter().map(|t| t.timestamp_ms).collect();

        let idx = IdxParseResult {
            palette,
            timestamps,
            metadata: Default::default(),
        };
        self.apply_loaded_data(idx, sub_data, false);
    }

    /// Dispose of all resources.
    pub fn dispose(&mut self) {
        self.idx_data = None;
        self.sub_data = None;
        self.mks_source = None;
        self.timestamps_ms.clear();
        self.clear_cache();
        self.deband_config = DebandConfig::default();
        self.loaded_from_idx = false;
        self.last_render_issue = None;
    }

    /// Get the last non-fatal render issue for diagnostics.
    pub fn last_render_issue(&self) -> String {
        self.last_render_issue.clone().unwrap_or_default()
    }

    /// Get the number of subtitle entries.
    pub fn count(&self) -> usize {
        self.timestamps_ms.len()
    }

    /// Get the presentation width for this subtitle track.
    pub fn screen_width(&self) -> u16 {
        self.idx_data
            .as_ref()
            .map_or(0, |idx_data| idx_data.metadata.width)
    }

    /// Get the presentation height for this subtitle track.
    pub fn screen_height(&self) -> u16 {
        self.idx_data
            .as_ref()
            .map_or(0, |idx_data| idx_data.metadata.height)
    }

    /// Get the declared language code from IDX metadata.
    pub fn language(&self) -> String {
        self.idx_data
            .as_ref()
            .and_then(|idx_data| idx_data.metadata.language.clone())
            .unwrap_or_default()
    }

    /// Get the declared subtitle track ID from IDX metadata.
    pub fn track_id(&self) -> String {
        self.idx_data
            .as_ref()
            .and_then(|idx_data| idx_data.metadata.id.clone())
            .unwrap_or_default()
    }

    /// Check whether IDX metadata was used to load the parser.
    pub fn has_idx_metadata(&self) -> bool {
        self.loaded_from_idx
    }

    /// Get all timestamps in milliseconds.
    pub fn get_timestamps(&self) -> Vec<f64> {
        self.timestamps_ms.iter().map(|&ts| ts as f64).collect()
    }

    /// Find the subtitle index for a given timestamp in milliseconds.
    /// Returns -1 if no subtitle should be displayed at this time.
    pub fn find_index_at_timestamp(&mut self, time_ms: f64) -> i32 {
        if self.timestamps_ms.is_empty() {
            return -1;
        }

        let time_ms_u32 = time_ms as u32;
        let index = binary_search_timestamp(&self.timestamps_ms, time_ms_u32);

        // Get the start time from IDX (what we searched against)
        let start_time = self.timestamps_ms[index];

        // Don't show if we're before this subtitle's start time
        if time_ms_u32 < start_time {
            return -1;
        }

        // Calculate end time
        let end_time = self.calculate_end_time(index, start_time);

        if time_ms_u32 < end_time {
            return index as i32;
        }

        // Current time is past the subtitle's duration
        -1
    }

    /// Get the cue start time in milliseconds.
    pub fn get_cue_start_time(&self, index: usize) -> f64 {
        self.timestamps_ms
            .get(index)
            .copied()
            .map_or(-1.0, |ts| ts as f64)
    }

    /// Get the cue end time in milliseconds.
    pub fn get_cue_end_time(&mut self, index: usize) -> f64 {
        let Some(&start_time) = self.timestamps_ms.get(index) else {
            return -1.0;
        };

        self.calculate_end_time(index, start_time) as f64
    }

    /// Get the cue duration in milliseconds.
    pub fn get_cue_duration(&mut self, index: usize) -> f64 {
        let Some(&start_time) = self.timestamps_ms.get(index) else {
            return -1.0;
        };

        self.calculate_end_time(index, start_time)
            .saturating_sub(start_time) as f64
    }

    /// Get all cue end times in milliseconds in a single pass.
    ///
    /// For MKS containers with `BlockDuration (0x9B)`, runs in O(N) with zero
    /// decompression. For `.sub` files, scans durations with a single reusable
    /// scratch buffer without bloating `packet_cache`.
    pub fn get_cue_end_times(&mut self) -> Vec<f64> {
        const MAX_LAST_DURATION_MS: u32 = 5000;
        let len = self.timestamps_ms.len();
        let mut ends = Vec::with_capacity(len);
        if len == 0 {
            return ends;
        }

        if let Some(mks) = self.mks_source.as_ref() {
            for (index, cue) in mks.cues.iter().enumerate() {
                let start_time = self.timestamps_ms[index];
                let explicit_duration = if let Some(dur) = cue.duration_ms.filter(|&d| d > 0) {
                    Some(dur)
                } else if let Some(cached) = self
                    .packet_cache
                    .get(&(cue.range.start as u64))
                    .and_then(|p| p.as_ref())
                {
                    (cached.duration_ms > 0 && cached.duration_ms != 5000)
                        .then_some(cached.duration_ms)
                } else {
                    decode_mks_cue_packet(&mks.data, &mks.compression, cue)
                        .filter(|p| p.duration_ms > 0 && p.duration_ms != 5000)
                        .map(|p| p.duration_ms)
                };
                let end_time = if index + 1 < len {
                    let next_start = self.timestamps_ms[index + 1];
                    match explicit_duration {
                        Some(dur) => start_time.saturating_add(dur).min(next_start),
                        None => next_start,
                    }
                } else {
                    start_time.saturating_add(explicit_duration.unwrap_or(MAX_LAST_DURATION_MS))
                };
                ends.push(end_time as f64);
            }
            return ends;
        }

        let mut scratch = Vec::new();
        let mut last_scanned: Option<(u64, Option<u32>)> = None;

        for index in 0..len {
            let start_time = self.timestamps_ms[index];
            let explicit_duration = if let (Some(idx_data), Some(sub_data)) =
                (self.idx_data.as_ref(), self.sub_data.as_ref())
            {
                if let Some(ts) = idx_data.timestamps.get(index) {
                    let pos = ts.file_position;
                    if let Some(cached) = self.packet_cache.get(&pos) {
                        cached
                            .as_ref()
                            .filter(|p| p.duration_ms > 0 && p.duration_ms != 5000)
                            .map(|p| p.duration_ms)
                    } else if let Some((prev_pos, prev_dur)) = last_scanned
                        && prev_pos == pos
                    {
                        prev_dur
                    } else {
                        let dur = scan_subtitle_duration(sub_data, pos as usize, &mut scratch)
                            .filter(|&d| d > 0 && d != 5000);
                        last_scanned = Some((pos, dur));
                        dur
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let end_time = if index + 1 < len {
                let next_start = self.timestamps_ms[index + 1];
                match explicit_duration {
                    Some(dur) => start_time.saturating_add(dur).min(next_start),
                    None => next_start,
                }
            } else {
                start_time.saturating_add(explicit_duration.unwrap_or(MAX_LAST_DURATION_MS))
            };
            ends.push(end_time as f64);
        }

        ends
    }

    /// Get the cue file position in the SUB file (or payload offset in MKS).
    pub fn get_cue_file_position(&self, index: usize) -> f64 {
        if let Some(mks) = self.mks_source.as_ref() {
            return mks
                .cues
                .get(index)
                .map_or(-1.0, |cue| cue.range.start as f64);
        }
        self.idx_data
            .as_ref()
            .and_then(|idx_data| idx_data.timestamps.get(index).copied())
            .map_or(-1.0, |timestamp| timestamp.file_position as f64)
    }

    fn apply_loaded_data(
        &mut self,
        idx_data: IdxParseResult,
        sub_data: Vec<u8>,
        loaded_from_idx: bool,
    ) {
        self.timestamps_ms = idx_data.timestamps.iter().map(|t| t.timestamp_ms).collect();
        self.idx_data = Some(idx_data);
        self.sub_data = Some(sub_data);
        self.mks_source = None;
        self.loaded_from_idx = loaded_from_idx;
    }

    /// Calculate the end time for a subtitle at the given index.
    fn calculate_end_time(&mut self, index: usize, start_time: u32) -> u32 {
        // Maximum duration for the last subtitle (no next subtitle to clamp to)
        const MAX_LAST_DURATION_MS: u32 = 5000;

        // For MKS containers, use BlockDuration (0x9B) directly without inflating the cue.
        let explicit_duration = if let Some(dur) = self
            .mks_source
            .as_ref()
            .and_then(|mks| mks.cues.get(index))
            .and_then(|cue| cue.duration_ms)
            .filter(|&d| d > 0)
        {
            Some(dur)
        } else {
            // Fall back to explicit duration from SPU control sequence
            self.ensure_packet_cached(index);
            self.cached_packet(index)
                .filter(|p| p.duration_ms > 0 && p.duration_ms != 5000)
                .map(|p| p.duration_ms)
        };

        // Check if we have a next subtitle
        if index + 1 < self.timestamps_ms.len() {
            let next_start = self.timestamps_ms[index + 1];

            if let Some(duration) = explicit_duration {
                let explicit_end = start_time.saturating_add(duration);
                return explicit_end.min(next_start);
            }

            next_start
        } else {
            // Last subtitle - use explicit duration if valid, otherwise default
            if let Some(duration) = explicit_duration {
                return start_time.saturating_add(duration);
            }
            // Default duration for last subtitle
            start_time.saturating_add(MAX_LAST_DURATION_MS)
        }
    }

    fn cache_key(&self, index: usize) -> Option<u64> {
        if let Some(mks) = self.mks_source.as_ref() {
            return mks.cues.get(index).map(|cue| cue.range.start as u64);
        }
        self.idx_data
            .as_ref()?
            .timestamps
            .get(index)
            .map(|ts| ts.file_position)
    }

    fn ensure_packet_cached(&mut self, index: usize) -> Option<()> {
        let key = self.cache_key(index)?;

        if self.packet_cache.contains_key(&key) {
            return Some(());
        }

        let packet = if let Some(mks) = self.mks_source.as_ref() {
            let cue = mks.cues.get(index)?;
            decode_mks_cue_packet(&mks.data, &mks.compression, cue)
        } else {
            let idx_data = self.idx_data.as_ref()?;
            let sub_data = self.sub_data.as_ref()?;
            parse_subtitle_packet(sub_data, key as usize, &idx_data.palette).map(|(p, _)| p)
        };

        let packet_bytes = size_of::<Option<SubtitlePacket>>()
            + match &packet {
                Some(SubtitlePacket {
                    packet_data: SubtitlePacketData::Owned(data),
                    ..
                }) => data.len(),
                Some(SubtitlePacket {
                    packet_data: SubtitlePacketData::OwnedWithColcon { data, colcon },
                    ..
                }) => data.len() + colcon.len() * size_of::<VobSubColconBand>(),
                Some(SubtitlePacket {
                    packet_data: SubtitlePacketData::SharedRangeWithColcon { colcon, .. },
                    ..
                }) => colcon.len() * size_of::<VobSubColconBand>(),
                _ => 0,
            };
        if self.packet_cache_bytes + packet_bytes > MAX_PACKET_CACHE_BYTES {
            self.clear_cache();
        }
        self.packet_cache_bytes += packet_bytes;
        self.packet_cache.insert(key, packet);
        Some(())
    }

    fn cached_packet(&self, index: usize) -> Option<&SubtitlePacket> {
        let key = self.cache_key(index)?;
        self.packet_cache
            .get(&key)
            .and_then(|packet| packet.as_ref())
    }

    /// Render subtitle at the given index and return RGBA data.
    pub fn render_at_index(&mut self, index: usize) -> Option<VobSubFrame> {
        self.last_render_issue = None;

        if index >= self.timestamps_ms.len() {
            self.last_render_issue = Some("INDEX_OUT_OF_RANGE".to_string());
            return None;
        }

        if self.ensure_packet_cached(index).is_none() {
            self.last_render_issue = Some("NO_DATA".to_string());
            return None;
        }

        let Some(idx_data) = self.idx_data.as_ref() else {
            self.last_render_issue = Some("NO_DATA".to_string());
            return None;
        };
        let Some(backing_data) = self
            .sub_data
            .as_deref()
            .or_else(|| self.mks_source.as_ref().map(|mks| mks.data.as_slice()))
        else {
            self.last_render_issue = Some("NO_DATA".to_string());
            return None;
        };
        let Some(packet) = self.cached_packet(index) else {
            self.last_render_issue = Some("INVALID_PACKET".to_string());
            return None;
        };

        Some(self.render_packet(packet, backing_data, &idx_data.palette, &idx_data.metadata))
    }

    /// Render a VobSub cue as a 4-color pre-indexed region when debanding is disabled and the
    /// packet has no `CHG_COLCON` overrides; returns `None` to signal RGBA fallback otherwise.
    #[cfg(feature = "encode")]
    pub(crate) fn render_indexed_at_index(
        &mut self,
        index: usize,
    ) -> Option<crate::encode::EncodeRegion> {
        if self.deband_config.enabled || index >= self.timestamps_ms.len() {
            return None;
        }
        self.ensure_packet_cached(index)?;
        let idx_data = self.idx_data.as_ref()?;
        let backing_data = self
            .sub_data
            .as_deref()
            .or_else(|| self.mks_source.as_ref().map(|mks| mks.data.as_slice()))?;
        let packet = self.cached_packet(index)?;
        if !packet.colcon_bands().is_empty() || packet.width == 0 || packet.height == 0 {
            return None;
        }

        let indices = super::rle::decode_vobsub_rle_indexed(packet, backing_data);
        if indices.is_empty() {
            return None;
        }
        let lut = build_vobsub_lut4(packet.color_indices, packet.alpha_values, &idx_data.palette);
        Some(crate::encode::EncodeRegion::from_indexed(
            packet.x,
            packet.y,
            packet.width,
            packet.height,
            indices,
            lut.to_vec(),
        ))
    }

    /// Render subtitle at the given index with tight transparent-margin cropping
    /// directly from 2-bit RLE (and bit-exact cropped debanding when enabled).
    ///
    /// For valid packets whose pixels are all transparent, returns a `VobSubFrame`
    /// with `width = 0`, `height = 0`, and empty `rgba`.
    pub fn render_cropped_at_index(&mut self, index: usize) -> Option<VobSubFrame> {
        self.last_render_issue = None;

        if index >= self.timestamps_ms.len() {
            self.last_render_issue = Some("INDEX_OUT_OF_RANGE".to_string());
            return None;
        }

        if self.ensure_packet_cached(index).is_none() {
            self.last_render_issue = Some("NO_DATA".to_string());
            return None;
        }

        let Some(idx_data) = self.idx_data.as_ref() else {
            self.last_render_issue = Some("NO_DATA".to_string());
            return None;
        };
        let Some(backing_data) = self
            .sub_data
            .as_deref()
            .or_else(|| self.mks_source.as_ref().map(|mks| mks.data.as_slice()))
        else {
            self.last_render_issue = Some("NO_DATA".to_string());
            return None;
        };
        let Some(packet) = self.cached_packet(index) else {
            self.last_render_issue = Some("INVALID_PACKET".to_string());
            return None;
        };

        Some(self.render_packet_cropped(
            packet,
            backing_data,
            &idx_data.palette,
            &idx_data.metadata,
        ))
    }

    /// Render a packet with tight transparent-margin cropping.
    fn render_packet_cropped(
        &self,
        packet: &SubtitlePacket,
        sub_data: &[u8],
        palette: &VobSubPalette,
        metadata: &super::VobSubMetadata,
    ) -> VobSubFrame {
        let full_w = packet.width as usize;
        let full_h = packet.height as usize;
        let full_pixels = full_w.saturating_mul(full_h);
        let deband_active = self.deband_config.enabled && full_pixels <= MAX_DEBAND_PIXELS;

        // Fast 2-pass RLE tight-crop path for standard packets without CHG_COLCON.
        if packet.colcon_bands().is_empty() {
            let Some(cropped) = decode_vobsub_rle_cropped(packet, sub_data, palette) else {
                return VobSubFrame {
                    screen_width: metadata.width,
                    screen_height: metadata.height,
                    x: packet.x,
                    y: packet.y,
                    width: 0,
                    height: 0,
                    rgba: Vec::new(),
                };
            };

            let deband_needed = if deband_active {
                let (mut opaque_mask, mut used_mask) = (0u16, 0u16);
                for i in 0..4 {
                    let bit = 1u16 << (packet.color_indices[i] & 0x0F);
                    used_mask |= bit;
                    if packet.alpha_values[i] != 0 {
                        opaque_mask |= bit;
                    }
                }
                palette_needs_deband(
                    opaque_mask,
                    used_mask,
                    palette,
                    self.deband_config.threshold,
                )
            } else {
                false
            };

            if !deband_needed {
                return VobSubFrame {
                    screen_width: metadata.width,
                    screen_height: metadata.height,
                    x: packet.x.saturating_add(cropped.x_offset),
                    y: packet.y.saturating_add(cropped.y_offset),
                    width: cropped.width,
                    height: cropped.height,
                    rgba: cropped.rgba,
                };
            }

            if let Some(outside_color) = cropped.uniform_transparent_color {
                let rgba = apply_deband_cropped(
                    &cropped.rgba,
                    cropped.width as usize,
                    cropped.height as usize,
                    full_w,
                    full_h,
                    cropped.x_offset as usize,
                    cropped.y_offset as usize,
                    outside_color,
                    &self.deband_config,
                );
                return VobSubFrame {
                    screen_width: metadata.width,
                    screen_height: metadata.height,
                    x: packet.x.saturating_add(cropped.x_offset),
                    y: packet.y.saturating_add(cropped.y_offset),
                    width: cropped.width,
                    height: cropped.height,
                    rgba,
                };
            }
        }

        // Exact fallback for CHG_COLCON or multi-RGB transparent palettes under deband:
        // render full frame, deband if active, then tight-crop the RGBA buffer.
        let full = self.render_packet(packet, sub_data, palette, metadata);
        let Some((cx, cy, cw, ch)) =
            scan_rgba_opaque_bounds(&full.rgba, full.width as usize, full.height as usize)
        else {
            return VobSubFrame {
                screen_width: metadata.width,
                screen_height: metadata.height,
                x: packet.x,
                y: packet.y,
                width: 0,
                height: 0,
                rgba: Vec::new(),
            };
        };

        let rgba = if cx == 0 && cy == 0 && cw == full.width && ch == full.height {
            full.rgba
        } else {
            crop_rgba_rect(
                &full.rgba,
                full.width as usize,
                cx as usize,
                cy as usize,
                cw as usize,
                ch as usize,
            )
        };

        VobSubFrame {
            screen_width: metadata.width,
            screen_height: metadata.height,
            x: packet.x.saturating_add(cx),
            y: packet.y.saturating_add(cy),
            width: cw,
            height: ch,
            rgba,
        }
    }

    /// Render a packet to a frame.
    fn render_packet(
        &self,
        packet: &SubtitlePacket,
        sub_data: &[u8],
        palette: &VobSubPalette,
        metadata: &super::VobSubMetadata,
    ) -> VobSubFrame {
        let mut rgba = if packet.colcon_bands().is_empty() {
            decode_vobsub_rle(packet, sub_data, palette)
        } else {
            decode_vobsub_rle_with_colcon(packet, sub_data, palette)
        };

        // Apply debanding if enabled, skipping via Tier 1 O(1) exact no-op proof
        // whenever no (opaque, used) palette pair is closer than threshold.
        let pixel_count = packet.width as usize * packet.height as usize;
        if self.deband_config.enabled && pixel_count <= MAX_DEBAND_PIXELS {
            let (mut opaque_mask, mut used_mask) = (0u16, 0u16);
            for i in 0..4 {
                let bit = 1u16 << (packet.color_indices[i] & 0x0F);
                used_mask |= bit;
                if packet.alpha_values[i] != 0 {
                    opaque_mask |= bit;
                }
            }
            for band in packet.colcon_bands() {
                for seg in &band.segments {
                    for i in 0..4 {
                        let bit = 1u16 << (seg.color_indices[i] & 0x0F);
                        used_mask |= bit;
                        if seg.alpha_values[i] != 0 {
                            opaque_mask |= bit;
                        }
                    }
                }
            }

            if palette_needs_deband(
                opaque_mask,
                used_mask,
                palette,
                self.deband_config.threshold,
            ) {
                rgba = apply_deband(
                    &rgba,
                    packet.width as usize,
                    packet.height as usize,
                    &self.deband_config,
                );
            }
        }

        VobSubFrame {
            screen_width: metadata.width,
            screen_height: metadata.height,
            x: packet.x,
            y: packet.y,
            width: packet.width,
            height: packet.height,
            rgba,
        }
    }

    /// Clear the internal cache.
    pub fn clear_cache(&mut self) {
        self.packet_cache.clear();
        self.packet_cache_bytes = 0;
    }

    /// Enable or disable debanding.
    pub fn set_deband_enabled(&mut self, enabled: bool) {
        self.deband_config.enabled = enabled;
    }

    /// Set the deband threshold (0.0-255.0, default: 64.0).
    pub fn set_deband_threshold(&mut self, threshold: f32) {
        self.deband_config.threshold = threshold.clamp(0.0, 255.0);
    }

    /// Set the deband sample range in pixels (default: 15).
    pub fn set_deband_range(&mut self, range: u32) {
        self.deband_config.range = range.clamp(1, 64);
    }

    /// Check if debanding is enabled.
    pub fn deband_enabled(&self) -> bool {
        self.deband_config.enabled
    }
}

impl Default for VobSubParser {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn build_vobsub_lut4(
    color_indices: [u8; 4],
    alpha_values: [u8; 4],
    palette: &VobSubPalette,
) -> [[u8; 4]; 4] {
    let mut colors = [[0u8; 4]; 4];
    for i in 0..4 {
        let palette_color = palette.rgba[(color_indices[i] & 0x0F) as usize];
        let alpha = ((alpha_values[i] as u32 * 255) / 15) as u8;
        let bytes = palette_color.to_le_bytes();
        colors[i] = [bytes[0], bytes[1], bytes[2], alpha];
    }
    colors
}

struct PreparedColconBand {
    start_line: u16,
    end_line: u16,
    /// Strictly ascending relative X start offsets (`0..width`) with their 4-color LUT.
    segments: Vec<(usize, [[u8; 4]; 4])>,
}

/// Decode VobSub 2-bit interlaced RLE applying DVD `CHG_COLCON` (`0x07`) per-(row, col) overrides.
fn decode_vobsub_rle_with_colcon(
    packet: &SubtitlePacket,
    sub_data: &[u8],
    palette: &VobSubPalette,
) -> Vec<u8> {
    let width = packet.width as usize;
    let height = packet.height as usize;

    if width == 0 || height == 0 {
        return Vec::new();
    }

    let Some(pixel_count) = width.checked_mul(height) else {
        return Vec::new();
    };
    if pixel_count > MAX_VOBSUB_IMAGE_PIXELS {
        return Vec::new();
    }
    let Some(rgba_len) = pixel_count.checked_mul(4) else {
        return Vec::new();
    };

    let mut rgba = vec![0u8; rgba_len];
    let base_lut = build_vobsub_lut4(packet.color_indices, packet.alpha_values, palette);

    let prepared_bands: Vec<PreparedColconBand> = packet
        .colcon_bands()
        .iter()
        .map(|band| {
            // Convert absolute start_col to relative X (`0..width`) and coalesce
            // duplicate relative starts keeping the last segment (matches `.rev().find`).
            let mut segments: Vec<(usize, [[u8; 4]; 4])> = Vec::with_capacity(band.segments.len());
            for seg in &band.segments {
                let rel_x = seg.start_col.saturating_sub(packet.x) as usize;
                if rel_x >= width {
                    continue;
                }
                let lut = build_vobsub_lut4(seg.color_indices, seg.alpha_values, palette);
                if let Some(last) = segments.last_mut()
                    && last.0 == rel_x
                {
                    last.1 = lut;
                } else {
                    segments.push((rel_x, lut));
                }
            }
            PreparedColconBand {
                start_line: band.start_line,
                end_line: band.end_line,
                segments,
            }
        })
        .collect();

    decode_field_with_colcon(
        packet.even_field_data(sub_data),
        &mut rgba,
        width,
        height,
        0,
        packet.y,
        &base_lut,
        &prepared_bands,
    );
    decode_field_with_colcon(
        packet.odd_field_data(sub_data),
        &mut rgba,
        width,
        height,
        1,
        packet.y,
        &base_lut,
        &prepared_bands,
    );

    rgba
}

#[allow(clippy::too_many_arguments)]
fn decode_field_with_colcon(
    field_data: &[u8],
    rgba: &mut [u8],
    width: usize,
    height: usize,
    start_line: usize,
    packet_y: u16,
    base_lut: &[[u8; 4]; 4],
    bands: &[PreparedColconBand],
) {
    let mut byte_pos = 0usize;
    let mut nibble_pos = 0usize;
    let row_bytes_len = width * 4;
    let mut y = start_line;

    while y < height {
        let mut x = 0usize;
        if nibble_pos != 0 {
            byte_pos += 1;
            nibble_pos = 0;
        }

        let row_start = y * row_bytes_len;
        let Some(row) = rgba.get_mut(row_start..row_start + row_bytes_len) else {
            break;
        };

        let abs_y = packet_y.saturating_add(y as u16);
        let active_band = bands
            .iter()
            .rev()
            .find(|b| b.start_line <= abs_y && abs_y <= b.end_line);
        let mut seg_cursor = 0usize;

        if byte_pos >= field_data.len() {
            fill_colcon_span(row, 0, width, 0, base_lut, active_band, &mut seg_cursor);
            y += 2;
            continue;
        }

        while x < width && byte_pos < field_data.len() {
            let prev_byte_pos = byte_pos;
            let prev_nibble_pos = nibble_pos;

            let (color_idx, run_length, new_byte_pos, new_nibble_pos) =
                read_rle_code(field_data, byte_pos, nibble_pos);
            byte_pos = new_byte_pos;
            nibble_pos = new_nibble_pos;

            if byte_pos == prev_byte_pos && nibble_pos == prev_nibble_pos {
                byte_pos += 1;
                nibble_pos = 0;
                fill_colcon_span(row, x, width, 0, base_lut, active_band, &mut seg_cursor);
                x = width;
                break;
            }

            if run_length == 0 {
                fill_colcon_span(
                    row,
                    x,
                    width,
                    color_idx,
                    base_lut,
                    active_band,
                    &mut seg_cursor,
                );
                x = width;
                break;
            }

            let end_x = (x + run_length).min(width);
            fill_colcon_span(
                row,
                x,
                end_x,
                color_idx,
                base_lut,
                active_band,
                &mut seg_cursor,
            );
            x = end_x;
        }

        if x < width {
            fill_colcon_span(row, x, width, 0, base_lut, active_band, &mut seg_cursor);
        }

        y += 2;
    }
}

/// Fill an RLE span `[x_start..x_end]` by splitting at sorted `CHG_COLCON`
/// segment boundaries once per run rather than searching per pixel.
#[inline]
fn fill_colcon_span(
    row: &mut [u8],
    x_start: usize,
    x_end: usize,
    color_idx: usize,
    base_lut: &[[u8; 4]; 4],
    active_band: Option<&PreparedColconBand>,
    seg_cursor: &mut usize,
) {
    if x_start >= x_end {
        return;
    }
    match active_band {
        None => {
            fill_rgba_span(row, x_start, x_end, base_lut[color_idx]);
        }
        Some(band) if band.segments.is_empty() => {
            fill_rgba_span(row, x_start, x_end, base_lut[color_idx]);
        }
        Some(band) if band.segments.len() == 1 && band.segments[0].0 == 0 => {
            fill_rgba_span(row, x_start, x_end, band.segments[0].1[color_idx]);
        }
        Some(band) => {
            let segments = &band.segments;
            let mut cur_x = x_start;
            let mut idx = *seg_cursor;
            while idx < segments.len() && segments[idx].0 <= cur_x {
                idx += 1;
            }

            while cur_x < x_end {
                let next_boundary = if idx < segments.len() {
                    segments[idx].0
                } else {
                    x_end
                };
                let sub_end = x_end.min(next_boundary);
                let color = if idx == 0 {
                    base_lut[color_idx]
                } else {
                    segments[idx - 1].1[color_idx]
                };
                fill_rgba_span(row, cur_x, sub_end, color);
                cur_x = sub_end;
                if idx < segments.len() && cur_x >= segments[idx].0 {
                    idx += 1;
                }
            }
            *seg_cursor = idx;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispose_restores_default_deband_config() {
        let mut parser = VobSubParser::new();

        parser.set_deband_enabled(false);
        parser.set_deband_threshold(12.0);
        parser.set_deband_range(3);

        parser.dispose();

        assert!(parser.deband_enabled());
        assert_eq!(
            parser.deband_config.threshold,
            DebandConfig::default().threshold
        );
        assert_eq!(parser.deband_config.range, DebandConfig::default().range);
    }

    #[test]
    fn sub_only_indexing_matches_idx_for_fixture() {
        let idx = parse_idx(include_str!("../testfiles/vobsub.idx"));
        let mut parser = VobSubParser::new();
        parser.load_from_sub_only(include_bytes!("../testfiles/vobsub.sub").to_vec());

        let positions: Vec<f64> = (0..parser.count())
            .map(|index| parser.get_cue_file_position(index))
            .collect();
        let expected: Vec<f64> = idx
            .timestamps
            .iter()
            .map(|timestamp| timestamp.file_position as f64)
            .collect();
        assert_eq!(positions, expected);
    }

    #[test]
    fn sub_only_indexing_scans_dense_pack_headers_once() {
        // MPEG-2 pack headers with no subtitle stream. Rescanning a 256 KiB
        // window from every header would take billions of steps.
        let pack = [
            0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04, 0x00, 0x04, 0x01, 0x01, 0x89, 0xC3, 0xF8,
        ];
        let sub_data = pack.repeat((4 * 1024 * 1024) / pack.len());

        let started = std::time::Instant::now();
        let mut parser = VobSubParser::new();
        parser.load_from_sub_only(sub_data);

        assert_eq!(parser.count(), 0);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn repeated_idx_positions_share_one_cached_packet() {
        let idx_text = include_str!("../testfiles/vobsub.idx");
        let first = idx_text
            .lines()
            .find(|line| line.starts_with("timestamp:"))
            .expect("fixture timestamp");
        let filepos = first.split("filepos:").nth(1).expect("filepos").trim();
        let mut idx = idx_text
            .lines()
            .filter(|line| !line.starts_with("timestamp:"))
            .collect::<Vec<_>>()
            .join("\n");
        for second in 0..1000 {
            idx.push_str(&format!(
                "\ntimestamp: 00:{:02}:{:02}:000, filepos: {filepos}",
                second / 60,
                second % 60
            ));
        }

        let mut parser = VobSubParser::new();
        parser.load_from_data(&idx, include_bytes!("../testfiles/vobsub.sub").to_vec());
        assert_eq!(parser.count(), 1000);
        for index in 0..parser.count() {
            parser.get_cue_end_time(index);
        }

        assert_eq!(parser.packet_cache.len(), 1);
        assert!(parser.render_at_index(999).is_some());
    }

    #[test]
    fn load_from_idx_indexes_before_sub_bytes_arrive() {
        let idx = "\
size: 720x480
palette: 000000, ffffff, 000000, 808080, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000
timestamp: 00:00:01:000, filepos: 00000000
timestamp: 00:00:05:500, filepos: 00001000
";

        let mut parser = VobSubParser::new();
        parser.load_from_idx(idx);

        assert!(parser.has_idx_metadata());
        assert!(!parser.has_sub_data());
        assert_eq!(parser.count(), 2);
        assert_eq!(parser.get_timestamps(), vec![1000.0, 5500.0]);
        assert_eq!(parser.get_cue_file_position(1), 4096.0);
        assert!(parser.render_at_index(0).is_none());

        parser.attach_sub_data(vec![0u8; 32]);
        assert!(parser.has_sub_data());
    }

    #[test]
    fn vobsub_render_cropped_is_bit_exact_on_all_294_real_cues() {
        let idx = include_str!("../testfiles/vobsub.idx");
        let sub = include_bytes!("../testfiles/vobsub.sub");

        let composite = |frame: &VobSubFrame| -> Vec<u8> {
            let sw = frame.screen_width as usize;
            let sh = frame.screen_height as usize;
            let mut screen = vec![0u8; sw * sh * 4];
            let fw = frame.width as usize;
            let fh = frame.height as usize;
            for py in 0..fh {
                let sy = frame.y as usize + py;
                if sy >= sh {
                    continue;
                }
                for px in 0..fw {
                    let sx = frame.x as usize + px;
                    if sx >= sw {
                        continue;
                    }
                    let s = (py * fw + px) * 4;
                    if frame.rgba[s + 3] == 0 {
                        continue;
                    }
                    let d = (sy * sw + sx) * 4;
                    screen[d..d + 4].copy_from_slice(&frame.rgba[s..s + 4]);
                }
            }
            screen
        };

        for deband in [false, true] {
            let mut parser = VobSubParser::new();
            parser.load_from_data(idx, sub.to_vec());
            parser.set_deband_enabled(deband);
            let count = parser.count();
            assert_eq!(count, 294);

            let mut total_full_bytes = 0usize;
            let mut total_cropped_bytes = 0usize;
            for i in 0..count {
                let full = parser.render_at_index(i).expect("full frame");
                let cropped = parser.render_cropped_at_index(i).expect("cropped frame");
                total_full_bytes += full.rgba.len();
                total_cropped_bytes += cropped.rgba.len();
                assert_eq!(
                    composite(&cropped),
                    composite(&full),
                    "VobSub cue {i} (deband={deband}) cropped vs full mismatch"
                );
            }
            assert!(
                total_cropped_bytes < total_full_bytes,
                "expected cropping to shrink total RGBA bytes (deband={deband})"
            );
        }
    }

    #[test]
    fn vobsub_render_cropped_handles_transparent_and_corner_packets() {
        let mut palette = VobSubPalette::default();
        palette.rgba[0] = crate::utils::rgb_to_rgba(10, 20, 30, 255);
        palette.rgba[1] = crate::utils::rgb_to_rgba(240, 230, 220, 255);
        palette.rgba[2] = crate::utils::rgb_to_rgba(50, 60, 70, 255);
        let metadata = super::super::VobSubMetadata {
            width: 32,
            height: 16,
            ..Default::default()
        };

        let parser = VobSubParser::new();

        // 1. Fully transparent packet
        let empty_pkt = SubtitlePacket {
            timestamp_ms: 0,
            duration_ms: 1000,
            x: 4,
            y: 4,
            width: 8,
            height: 4,
            color_indices: [0, 1, 2, 3],
            alpha_values: [0, 0, 0, 0],
            packet_data: SubtitlePacketData::Owned(vec![0x00, 0x00]),
            even_field_range: 0..2,
            odd_field_range: 0..2,
        };
        let empty_frame = parser.render_packet_cropped(&empty_pkt, &[], &palette, &metadata);
        assert_eq!((empty_frame.width, empty_frame.height), (0, 0));
        assert!(empty_frame.rgba.is_empty());

        // 2. Single 1x1 pixel at (0,0) and multi-RGB transparent palette under deband=true
        // Even field line 0: 1px color 1 (nibble 0x5), then EOL color 2 (0x00, 0x02) -> nibbles 5, 0, 0, 0, 2, 0 -> bytes 0x50, 0x00, 0x20
        // Odd field: empty (fills color 0, which has different RGB from color 2 while both have alpha=0!)
        let corner_pkt = SubtitlePacket {
            timestamp_ms: 0,
            duration_ms: 1000,
            x: 2,
            y: 3,
            width: 8,
            height: 4,
            color_indices: [0, 1, 2, 3],
            alpha_values: [0, 15, 0, 15],
            packet_data: SubtitlePacketData::Owned(vec![0x50, 0x00, 0x20]),
            even_field_range: 0..3,
            odd_field_range: 0..0,
        };
        let full = parser.render_packet(&corner_pkt, &[], &palette, &metadata);
        let cropped = parser.render_packet_cropped(&corner_pkt, &[], &palette, &metadata);
        assert_eq!(
            (cropped.x, cropped.y, cropped.width, cropped.height),
            (2, 3, 1, 1)
        );
        assert_eq!(&cropped.rgba[0..4], &full.rgba[0..4]);
    }

    #[test]
    fn bulk_get_cue_end_times_matches_singular_without_bloating_packet_cache() {
        let idx_str = include_str!("../testfiles/vobsub.idx");
        let sub_bytes = include_bytes!("../testfiles/vobsub.sub");

        let mut bulk_parser = VobSubParser::new();
        bulk_parser.load_from_data(idx_str, sub_bytes.to_vec());
        let bulk_ends = bulk_parser.get_cue_end_times();
        assert_eq!(
            bulk_parser.packet_cache.len(),
            0,
            "bulk get_cue_end_times should not bloat packet_cache"
        );

        let mut singular_parser = VobSubParser::new();
        singular_parser.load_from_data(idx_str, sub_bytes.to_vec());
        let singular_ends: Vec<f64> = (0..singular_parser.count())
            .map(|i| singular_parser.get_cue_end_time(i))
            .collect();

        assert_eq!(bulk_ends, singular_ends);
    }

    #[test]
    fn colcon_span_splitting_matches_per_pixel_reference_including_edge_cases() {
        use super::super::VobSubColconSegment;
        use crate::utils::rgb_to_rgba;

        let mut palette = VobSubPalette::default();
        for i in 0..16u8 {
            palette.rgba[i as usize] = rgb_to_rgba(
                i.wrapping_mul(17),
                255 - i.wrapping_mul(15),
                i.wrapping_mul(37),
                255,
            );
        }

        let width = 40u16;
        let height = 8u16;
        let packet_x = 10u16;
        let packet_y = 20u16;
        // 4 lines per field: runs that span multiple segment boundaries (run=13, 13, 14).
        // 13 -> 8-bit (13<<2)|color, 14 -> 8-bit (14<<2)|color.
        let mut even_field = Vec::new();
        let mut odd_field = Vec::new();
        for row in 0..4u8 {
            let line = [
                ((13 << 2) | (row & 3)),
                ((13 << 2) | ((row + 1) & 3)),
                ((14 << 2) | ((row + 2) & 3)),
            ];
            even_field.extend_from_slice(&line);
            odd_field.extend_from_slice(&line);
        }
        let even_len = even_field.len();
        let mut data = even_field;
        data.extend_from_slice(&odd_field);

        // Edge cases:
        // - segment starting before packet_x (col 4) and duplicate col 10 (later wins)
        // - segment starting mid-run (col 18, col 25, duplicate col 25)
        // - segment starting past right edge (col 60, ignored)
        // - gap band without colcon (lines 24..=25)
        let colcon = vec![
            VobSubColconBand {
                start_line: 20,
                end_line: 23,
                segments: vec![
                    VobSubColconSegment {
                        start_col: 4,
                        color_indices: [0, 1, 2, 3],
                        alpha_values: [0, 15, 15, 15],
                    },
                    VobSubColconSegment {
                        start_col: 10,
                        color_indices: [4, 5, 6, 7],
                        alpha_values: [15, 15, 15, 15],
                    },
                    VobSubColconSegment {
                        start_col: 18,
                        color_indices: [8, 9, 10, 11],
                        alpha_values: [0, 12, 15, 8],
                    },
                    VobSubColconSegment {
                        start_col: 25,
                        color_indices: [1, 2, 3, 4],
                        alpha_values: [15, 15, 15, 15],
                    },
                    VobSubColconSegment {
                        start_col: 25,
                        color_indices: [12, 13, 14, 15],
                        alpha_values: [15, 10, 5, 15],
                    },
                    VobSubColconSegment {
                        start_col: 60,
                        color_indices: [0, 0, 0, 0],
                        alpha_values: [0, 0, 0, 0],
                    },
                ],
            },
            VobSubColconBand {
                start_line: 26,
                end_line: 27,
                segments: vec![VobSubColconSegment {
                    start_col: 20,
                    color_indices: [2, 4, 6, 8],
                    alpha_values: [0, 15, 15, 15],
                }],
            },
        ];

        let packet = SubtitlePacket {
            timestamp_ms: 0,
            duration_ms: 1000,
            x: packet_x,
            y: packet_y,
            width,
            height,
            color_indices: [0, 1, 2, 3],
            alpha_values: [0, 15, 15, 15],
            packet_data: SubtitlePacketData::OwnedWithColcon {
                data,
                colcon: Box::new(colcon.clone()),
            },
            even_field_range: 0..even_len,
            odd_field_range: even_len..even_len * 2,
        };

        let fast = decode_vobsub_rle_with_colcon(&packet, &[], &palette);

        // Reference per-pixel evaluation matching the original `.rev().find(...)` semantics.
        let base_lut = build_vobsub_lut4(packet.color_indices, packet.alpha_values, &palette);
        let mut expected = vec![0u8; width as usize * height as usize * 4];
        for y in 0..height as usize {
            let field_row = (y / 2) as u8;
            let abs_y = packet_y + y as u16;
            let active_band = colcon
                .iter()
                .rev()
                .find(|b| b.start_line <= abs_y && abs_y <= b.end_line);
            for x in 0..width as usize {
                let cidx = if x < 13 {
                    (field_row & 3) as usize
                } else if x < 26 {
                    ((field_row + 1) & 3) as usize
                } else {
                    ((field_row + 2) & 3) as usize
                };
                let abs_x = packet_x + x as u16;
                let lut = active_band
                    .and_then(|b| b.segments.iter().rev().find(|s| s.start_col <= abs_x))
                    .map(|s| build_vobsub_lut4(s.color_indices, s.alpha_values, &palette))
                    .unwrap_or(base_lut);
                let off = (y * width as usize + x) * 4;
                expected[off..off + 4].copy_from_slice(&lut[cidx]);
            }
        }

        assert_eq!(fast, expected);
    }

    #[test]
    fn chg_colcon_close_colors_with_distant_base_palette_does_not_skip_deband() {
        use super::super::VobSubColconSegment;
        use super::super::deband::apply_deband_reference;
        use crate::utils::rgb_to_rgba;

        // Base palette indices 0..=3 are maximally distant (>= 128 apart -> would be no-op alone).
        // Palette indices 4..=6 are close shades (diff 8 < 64) used ONLY inside CHG_COLCON!
        let mut palette = VobSubPalette::default();
        palette.rgba[0] = rgb_to_rgba(0, 0, 0, 255);
        palette.rgba[1] = rgb_to_rgba(255, 255, 255, 255);
        palette.rgba[2] = rgb_to_rgba(0, 0, 255, 255);
        palette.rgba[3] = rgb_to_rgba(255, 0, 0, 255);
        palette.rgba[4] = rgb_to_rgba(112, 112, 112, 255);
        palette.rgba[5] = rgb_to_rgba(120, 120, 120, 255);
        palette.rgba[6] = rgb_to_rgba(128, 128, 128, 255);

        let width = 32u16;
        let height = 16u16;
        // 8 lines per field: alternating runs of 8 pixels across colors 1, 2, 3, 1
        let mut even_field = Vec::new();
        let mut odd_field = Vec::new();
        for _ in 0..8 {
            let line = [(8 << 2) | 1, (8 << 2) | 2, (8 << 2) | 3, (8 << 2) | 1];
            even_field.extend_from_slice(&line);
            odd_field.extend_from_slice(&line);
        }
        let even_len = even_field.len();
        let mut data = even_field;
        data.extend_from_slice(&odd_field);

        let colcon = vec![VobSubColconBand {
            start_line: 8,
            end_line: 15,
            segments: vec![VobSubColconSegment {
                start_col: 0,
                color_indices: [0, 4, 5, 6],
                alpha_values: [0, 15, 15, 15],
            }],
        }];

        let packet = SubtitlePacket {
            timestamp_ms: 0,
            duration_ms: 1000,
            x: 0,
            y: 0,
            width,
            height,
            color_indices: [0, 1, 2, 3],
            alpha_values: [0, 15, 15, 15],
            packet_data: SubtitlePacketData::OwnedWithColcon {
                data,
                colcon: Box::new(colcon),
            },
            even_field_range: 0..even_len,
            odd_field_range: even_len..even_len * 2,
        };

        let metadata = super::super::VobSubMetadata::default();
        let mut parser = VobSubParser::new();

        parser.set_deband_enabled(false);
        let raw = parser.render_packet(&packet, &[], &palette, &metadata);

        parser.set_deband_enabled(true);
        let debanded = parser.render_packet(&packet, &[], &palette, &metadata);
        let reference = apply_deband_reference(
            &raw.rgba,
            width as usize,
            height as usize,
            &DebandConfig::default(),
        );

        assert_ne!(
            debanded.rgba, raw.rgba,
            "Tier 1 must NOT falsely skip deband when a CHG_COLCON band has close colors"
        );
        assert_eq!(
            debanded.rgba, reference,
            "Debanded CHG_COLCON frame must be 100% bit-exact with reference"
        );

        // Also verify threshold == 0.0 through render_packet matches reference bit-for-bit.
        parser.set_deband_threshold(0.0);
        let debanded_zero = parser.render_packet(&packet, &[], &palette, &metadata);
        let ref_zero = apply_deband_reference(
            &raw.rgba,
            width as usize,
            height as usize,
            &DebandConfig {
                enabled: true,
                threshold: 0.0,
                ..Default::default()
            },
        );
        assert_eq!(debanded_zero.rgba, ref_zero);
    }

    #[test]
    fn vobsub_mks_render_cropped_matches_full_render() {
        let mks = include_bytes!("../testfiles/vobsub.mks");
        let mut parser = VobSubParser::new();
        parser.load_from_mks(mks).expect("load mks");
        assert!(parser.count() > 0);

        for index in [0, parser.count() / 2, parser.count() - 1] {
            let full = parser.render_at_index(index).expect("full mks frame");
            let cropped = parser
                .render_cropped_at_index(index)
                .expect("cropped mks frame");
            assert_eq!(
                (cropped.screen_width, cropped.screen_height),
                (full.screen_width, full.screen_height)
            );
            assert!(cropped.width <= full.width && cropped.height <= full.height);
            assert!(cropped.x >= full.x && cropped.y >= full.y);
            let ox = (cropped.x - full.x) as usize;
            let oy = (cropped.y - full.y) as usize;
            for py in 0..cropped.height as usize {
                let src = ((oy + py) * full.width as usize + ox) * 4;
                let dst = py * cropped.width as usize * 4;
                let row_len = cropped.width as usize * 4;
                assert_eq!(
                    &cropped.rgba[dst..dst + row_len],
                    &full.rgba[src..src + row_len],
                    "mks cue {index} row {py} mismatch"
                );
            }
        }
    }
}

/// A VobSub subtitle frame.
pub struct VobSubFrame {
    pub screen_width: u16,
    pub screen_height: u16,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

impl VobSubFrame {
    pub fn screen_width(&self) -> u16 {
        self.screen_width
    }
    pub fn screen_height(&self) -> u16 {
        self.screen_height
    }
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
