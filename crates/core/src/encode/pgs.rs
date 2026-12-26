//! Blu-ray PGS (`.sup` / HDMV Presentation Graphic Stream) graphical subtitle encoder.
//!
//! Produces primary-source spec-compliant `.sup` streams compatible with hardware Blu-ray
//! decoders, FFmpeg (`supdec`/`pgssubdec`), VLC, mpv, MKVToolNix, BDSup2Sub, and
//! `libbitsub`'s own `PgsParser`.

use std::borrow::Cow;
use std::collections::HashMap;

use super::{
    ColorMatrix, DitherMode, EncodeCue, EncodeError, EncodeRegion, FadeSpec, PixelBuffer,
    TimelineMode, composite_region_refs_to_rgba, flatten_timeline_cow, flatten_timeline_owned,
    map_rgba_to_palette, quantize_rgba,
};

const PGS_MAGIC: [u8; 2] = *b"PG";

const SEG_PDS: u8 = 0x14;
const SEG_ODS: u8 = 0x15;
const SEG_PCS: u8 = 0x16;
const SEG_WDS: u8 = 0x17;
const SEG_END: u8 = 0x80;

const COMP_STATE_NORMAL: u8 = 0x00;
const COMP_STATE_EPOCH_START: u8 = 0x80;

const PALETTE_UPDATE_NORMAL: u8 = 0x00;
const PALETTE_UPDATE_ONLY: u8 = 0x80;

const OBJ_FLAG_FORCED: u8 = 0x40;

const SEQ_FLAG_FIRST_AND_LAST: u8 = 0xC0;
const SEQ_FLAG_FIRST: u8 = 0x80;
const SEQ_FLAG_MIDDLE: u8 = 0x00;
const SEQ_FLAG_LAST: u8 = 0x40;

/// BD-ROM M2TS PES-safe max RLE payload in the first ODS segment (`0xFFEF - 11`).
const MAX_FIRST_ODS_RLE: usize = 0xFFE4;
/// BD-ROM M2TS PES-safe max RLE payload in continuation ODS segments (`0xFFEF - 4`).
const MAX_CONT_ODS_RLE: usize = 0xFFEB;
/// Maximum 24-bit `object_data_length` (`4 + rle.len()`).
const MAX_ODS_DATA_LEN: usize = 0x00FF_FFFF;
/// BD-ROM coded object buffer ceiling (`1 MiB - 144 B`).
const BDROM_MAX_CODED_OBJECT_BYTES: usize = (1 << 20) - 16 * 9;
/// Maximum PGS palette entries emitted (`0` = transparent, `1..=254` visible; `255` left omitted).
const MAX_PGS_PALETTE_ENTRIES: usize = 255;
/// Maximum bitmap pixels accepted by `libbitsub` PGS decoder.
const MAX_PGS_BITMAP_PIXELS: usize = 16_777_216;
/// Maximum run length representable by a single 14-bit PGS RLE command.
const MAX_RLE_RUN: usize = 16_383;
/// Maximum 90 kHz timestamp representable in milliseconds without 32-bit overflow.
const MAX_PTS_MS: u32 = u32::MAX / 90;
/// Maximum simultaneous non-overlapping windows/objects allowed by strict BD-ROM PGS spec.
const MAX_BLURAY_WINDOWS: usize = 2;
/// Maximum cached encoded cues retained in `PgsEncoder`'s bounded dedup cache.
const PGS_CACHE_MAX_ENTRIES: usize = 64;
/// Maximum total memory (source pixels + palette + RLE) retained by `PgsEncoder`'s dedup cache.
const PGS_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Maximum consecutive Normal palette-only updates before emitting a fresh EpochStart
/// to keep random-access seek latency bounded.
const MAX_NORMAL_UPDATES_PER_EPOCH: u8 = 24;

/// Blu-ray PGS video descriptor frame rate byte (`PCS` offset 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PgsFrameRate {
    /// 23.976 fps (`24000 / 1001`, code `0x10`, Blu-ray film default).
    #[default]
    Fps23_976,
    /// 24.000 fps (code `0x20`).
    Fps24,
    /// 25.000 fps (code `0x30`, PAL).
    Fps25,
    /// 29.970 fps (`30000 / 1001`, code `0x40`, NTSC).
    Fps29_97,
    /// 50.000 fps (code `0x60`).
    Fps50,
    /// 59.940 fps (`60000 / 1001`, code `0x70`).
    Fps59_94,
    /// 60.000 fps (code `0x80`, UHD-BD).
    Fps60,
}

impl PgsFrameRate {
    /// Wire byte written into the Presentation Composition Segment `frame_rate` field.
    #[inline]
    pub fn code(self) -> u8 {
        match self {
            Self::Fps23_976 => 0x10,
            Self::Fps24 => 0x20,
            Self::Fps25 => 0x30,
            Self::Fps29_97 => 0x40,
            Self::Fps50 => 0x60,
            Self::Fps59_94 => 0x70,
            Self::Fps60 => 0x80,
        }
    }

    /// Numeric frames per second.
    #[inline]
    pub fn fps(self) -> f32 {
        match self {
            Self::Fps23_976 => 24_000.0 / 1001.0,
            Self::Fps24 => 24.0,
            Self::Fps25 => 25.0,
            Self::Fps29_97 => 30_000.0 / 1001.0,
            Self::Fps50 => 50.0,
            Self::Fps59_94 => 60_000.0 / 1001.0,
            Self::Fps60 => 60.0,
        }
    }
}

/// Configuration options for Blu-ray PGS (`.sup`) encoding.
#[derive(Debug, Clone, PartialEq)]
pub struct PgsEncodeOptions {
    /// Video presentation width in pixels (e.g. `1920`).
    pub screen_width: u16,
    /// Video presentation height in pixels (e.g. `1080`).
    pub screen_height: u16,
    /// Video frame rate code written into PCS headers.
    pub frame_rate: PgsFrameRate,
    /// YCbCr matrix for PDS palette encoding (`Auto` selects BT.709 limited for height > 576,
    /// BT.601 limited for height <= 576).
    pub color_matrix: ColorMatrix,
    /// Quantization dithering mode (`None` by default for crisp text and compact RLE).
    pub dither: DitherMode,
    /// Strategy for overlapping cues in multi-cue encoding.
    pub timeline_mode: TimelineMode,
    /// Enforce strict Blu-ray BD-ROM compliance (default `true`): auto-composite >2 or
    /// overlapping regions into <=2 non-overlapping windows/objects and enforce the 1 MiB
    /// coded object buffer limit.
    pub strict_bluray: bool,
    /// Step rate (in Hz) for lightweight palette-only fade updates (`palette_update_flag = 0x80`)
    /// when a cue specifies `FadeSpec`. Defaults to `frame_rate.fps()` when `None`.
    pub palette_fade_fps: Option<f32>,
}

impl Default for PgsEncodeOptions {
    fn default() -> Self {
        Self {
            screen_width: 1920,
            screen_height: 1080,
            frame_rate: PgsFrameRate::Fps23_976,
            color_matrix: ColorMatrix::Auto,
            dither: DitherMode::None,
            timeline_mode: TimelineMode::FlattenOverlaps,
            strict_bluray: true,
            palette_fade_fps: None,
        }
    }
}

impl PgsEncodeOptions {
    /// Construct default PGS options for the given video resolution.
    pub fn new(screen_width: u16, screen_height: u16) -> Self {
        Self {
            screen_width,
            screen_height,
            ..Self::default()
        }
    }
}

/// Prepared indexed bitmap for a single PGS object/window inside a cue.
#[derive(Clone, PartialEq, Eq)]
struct PreparedObject {
    object_id: u16,
    window_id: u8,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    rle: Vec<u8>,
}

/// Prepared cue ready for binary serialization.
struct PreparedCue {
    start_ms: u32,
    end_ms: u32,
    forced: bool,
    fade: Option<FadeSpec>,
    palette: Vec<[u8; 4]>,
    objects: Vec<PreparedObject>,
}

/// Snapshot of the currently active epoch when emitting contiguous Display Sets in `finish()`.
struct ActiveEpochState {
    objects: Vec<PreparedObject>,
    forced: bool,
    palette: Vec<[u8; 4]>,
    palette_version: u8,
    normal_updates: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedRegionSource {
    width: u16,
    height: u16,
    pixels: PixelBuffer,
}

impl CachedRegionSource {
    fn byte_len(&self) -> usize {
        match &self.pixels {
            PixelBuffer::Rgba(buf) => buf.len(),
            PixelBuffer::Indexed { indices, palette } => indices.len() + palette.len() * 4,
        }
    }
}

#[derive(Debug, Clone)]
struct PgsCacheEntry {
    hash: u64,
    dither: DitherMode,
    sources: Vec<CachedRegionSource>,
    palette: Vec<[u8; 4]>,
    rles: Vec<Vec<u8>>,
    byte_size: usize,
    last_used: u64,
}

/// Bounded, collision-proof LRU cache mapping `(dither, region pixel contents)` to encoded
/// `(palette, per-region RLE)` outputs. Position `(x, y)` is excluded from the key so moved or
/// repeated bitmaps reuse quantized palettes and RLE directly.
#[derive(Debug, Clone, Default)]
struct PgsRegionCache {
    entries: Vec<PgsCacheEntry>,
    total_bytes: usize,
    tick: u64,
}

impl PgsRegionCache {
    fn hash_regions(regions: &[&EncodeRegion], dither: DitherMode) -> u64 {
        // Fast 64-bit FNV-1a over geometry, dither mode, and raw pixel/palette bytes.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix_u64 = |h: &mut u64, v: u64| {
            *h ^= v;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        let mix_bytes = |h: &mut u64, bytes: &[u8]| {
            let mut chunks = bytes.chunks_exact(8);
            for chunk in &mut chunks {
                let word = u64::from_le_bytes(chunk.try_into().unwrap());
                mix_u64(h, word);
            }
            for &b in chunks.remainder() {
                mix_u64(h, b as u64);
            }
        };

        mix_u64(&mut h, regions.len() as u64);
        mix_u64(
            &mut h,
            match dither {
                DitherMode::None => 0,
                DitherMode::FloydSteinberg => 1,
            },
        );
        for r in regions {
            mix_u64(&mut h, ((r.width as u64) << 16) | (r.height as u64));
            match &r.pixels {
                PixelBuffer::Rgba(buf) => {
                    mix_u64(&mut h, 1);
                    mix_u64(&mut h, buf.len() as u64);
                    mix_bytes(&mut h, buf);
                }
                PixelBuffer::Indexed { indices, palette } => {
                    mix_u64(&mut h, 2);
                    mix_u64(&mut h, indices.len() as u64);
                    mix_bytes(&mut h, indices);
                    mix_u64(&mut h, palette.len() as u64);
                    for c in palette {
                        mix_u64(&mut h, u32::from_le_bytes(*c) as u64);
                    }
                }
            }
        }
        h
    }

    fn get(
        &mut self,
        hash: u64,
        regions: &[&EncodeRegion],
        dither: DitherMode,
    ) -> Option<(Vec<[u8; 4]>, Vec<Vec<u8>>)> {
        for entry in &mut self.entries {
            if entry.hash != hash
                || entry.dither != dither
                || entry.sources.len() != regions.len()
            {
                continue;
            }
            let exact_match = entry.sources.iter().zip(regions.iter()).all(|(src, reg)| {
                src.width == reg.width && src.height == reg.height && src.pixels == reg.pixels
            });
            if exact_match {
                self.tick = self.tick.wrapping_add(1);
                entry.last_used = self.tick;
                return Some((entry.palette.clone(), entry.rles.clone()));
            }
        }
        None
    }

    fn insert(
        &mut self,
        hash: u64,
        regions: &[&EncodeRegion],
        dither: DitherMode,
        palette: &[[u8; 4]],
        rles: &[Vec<u8>],
    ) {
        let mut byte_size = palette.len() * 4;
        for rle in rles {
            byte_size = byte_size.saturating_add(rle.len());
        }
        for r in regions {
            let src_bytes = match &r.pixels {
                PixelBuffer::Rgba(buf) => buf.len(),
                PixelBuffer::Indexed { indices, palette } => indices.len() + palette.len() * 4,
            };
            byte_size = byte_size.saturating_add(src_bytes);
        }

        // Skip caching single entries that would consume more than half the cache budget.
        if byte_size > PGS_CACHE_MAX_BYTES / 2 {
            return;
        }

        // Evict least-recently-used entries until within entry-count and byte budgets.
        while self.entries.len() >= PGS_CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(byte_size) > PGS_CACHE_MAX_BYTES
        {
            let Some((victim_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_used)
            else {
                break;
            };
            let removed = self.entries.swap_remove(victim_idx);
            self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
        }

        let sources: Vec<CachedRegionSource> = regions
            .iter()
            .map(|r| CachedRegionSource {
                width: r.width,
                height: r.height,
                pixels: r.pixels.clone(),
            })
            .collect();
        debug_assert_eq!(
            byte_size,
            palette.len() * 4
                + rles.iter().map(Vec::len).sum::<usize>()
                + sources.iter().map(CachedRegionSource::byte_len).sum::<usize>()
        );

        self.tick = self.tick.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(byte_size);
        self.entries.push(PgsCacheEntry {
            hash,
            dither,
            sources,
            palette: palette.to_vec(),
            rles: rles.to_vec(),
            byte_size,
            last_used: self.tick,
        });
    }
}

/// Stateful and incremental Blu-ray PGS (`.sup`) subtitle encoder.
#[derive(Debug, Clone)]
pub struct PgsEncoder {
    options: PgsEncodeOptions,
    cues: Vec<EncodeCue>,
    composition_number: u16,
    region_cache: PgsRegionCache,
}

impl PgsEncoder {
    /// Create a new PGS encoder with validated options.
    pub fn new(options: PgsEncodeOptions) -> Result<Self, EncodeError> {
        if options.screen_width == 0 || options.screen_height == 0 {
            return Err(EncodeError::InvalidDimensions {
                width: options.screen_width,
                height: options.screen_height,
                reason: "PGS screen dimensions must be > 0".to_string(),
            });
        }
        if let Some(fps) = options.palette_fade_fps {
            if !fps.is_finite() || fps <= 0.0 {
                return Err(EncodeError::InvalidConfig(format!(
                    "palette_fade_fps must be finite and > 0, got {fps}"
                )));
            }
        }
        Ok(Self {
            options,
            cues: Vec::new(),
            composition_number: 0,
            region_cache: PgsRegionCache::default(),
        })
    }

    /// Queue a cue for timeline flattening and batch emission via [`Self::finish`].
    pub fn add_cue(&mut self, cue: EncodeCue) -> Result<(), EncodeError> {
        cue.validate(self.options.screen_width, self.options.screen_height)?;
        ms_to_pts90k(cue.start_ms)?;
        ms_to_pts90k(cue.end_ms)?;
        self.cues.push(cue);
        Ok(())
    }

    /// Immediately encode a single cue into complete PGS `.sup` bytes (EpochStart Display Set,
    /// optional palette-only fade Display Sets, and trailing clear Display Set at `cue.end_ms`),
    /// advancing the encoder's `composition_number`.
    pub fn encode_cue_bytes(&mut self, cue: &EncodeCue) -> Result<Vec<u8>, EncodeError> {
        cue.validate(self.options.screen_width, self.options.screen_height)?;
        ms_to_pts90k(cue.start_ms)?;
        ms_to_pts90k(cue.end_ms)?;

        let Some(prepared) = self.prepare_cue(cue)? else {
            return Ok(Vec::new());
        };

        let mut out = Vec::new();
        let mut epoch = None;
        self.emit_prepared_cue(&prepared, true, &mut epoch, &mut out)?;
        Ok(out)
    }

    /// Flatten all queued cues via `flatten_timeline_owned` and emit the complete `.sup` byte stream.
    pub fn finish(mut self) -> Result<Vec<u8>, EncodeError> {
        let cues = std::mem::take(&mut self.cues);
        let flattened = flatten_timeline_owned(
            cues,
            self.options.screen_width,
            self.options.screen_height,
            self.options.timeline_mode,
        )?;
        self.encode_flattened_cues(flattened.iter())
    }

    fn encode_flattened_cues<'a>(
        &mut self,
        cues: impl Iterator<Item = &'a EncodeCue>,
    ) -> Result<Vec<u8>, EncodeError> {
        let mut prepared_cues = Vec::new();
        for cue in cues {
            ms_to_pts90k(cue.start_ms)?;
            ms_to_pts90k(cue.end_ms)?;
            if let Some(prepared) = self.prepare_cue(cue)? {
                prepared_cues.push(prepared);
            }
        }

        let mut out = Vec::new();
        let mut epoch: Option<ActiveEpochState> = None;
        for i in 0..prepared_cues.len() {
            let emit_clear = match prepared_cues.get(i + 1) {
                Some(next) => next.start_ms != prepared_cues[i].end_ms,
                None => true,
            };
            self.emit_prepared_cue(&prepared_cues[i], emit_clear, &mut epoch, &mut out)?;
        }

        Ok(out)
    }

    fn next_composition_number(&mut self) -> u16 {
        let current = self.composition_number;
        self.composition_number = self.composition_number.wrapping_add(1);
        current
    }

    fn prepare_cue(&mut self, cue: &EncodeCue) -> Result<Option<PreparedCue>, EncodeError> {
        let visible_refs: Vec<&EncodeRegion> = cue
            .regions
            .iter()
            .filter(|r| !r.pixels.is_fully_transparent())
            .collect();

        if visible_refs.is_empty() {
            return Ok(None);
        }

        let merged_owned: Vec<Cow<'_, EncodeRegion>> = if self.options.strict_bluray {
            let merged = merge_regions_to_bluray_windows(
                &visible_refs,
                self.options.screen_width,
                self.options.screen_height,
            );
            if merged.is_empty() {
                return Ok(None);
            }
            merged
        } else {
            if visible_refs.len() > u8::MAX as usize {
                return Err(EncodeError::InvalidRegion(format!(
                    "cue has {} regions, exceeding PGS PCS limit of 255",
                    visible_refs.len()
                )));
            }
            visible_refs.into_iter().map(Cow::Borrowed).collect()
        };

        let region_refs: Vec<&EncodeRegion> = merged_owned.iter().map(Cow::as_ref).collect();

        let mut total_pixels = 0usize;
        for r in &region_refs {
            let px = (r.width as usize)
                .checked_mul(r.height as usize)
                .ok_or_else(|| EncodeError::InvalidRegion("region pixel count overflow".into()))?;
            total_pixels = total_pixels
                .checked_add(px)
                .filter(|&sum| sum <= MAX_PGS_BITMAP_PIXELS)
                .ok_or_else(|| EncodeError::PayloadTooLarge {
                    format: "PGS",
                    size: total_pixels.saturating_add(px),
                    limit: MAX_PGS_BITMAP_PIXELS,
                })?;
        }

        let cache_hash = PgsRegionCache::hash_regions(&region_refs, self.options.dither);
        let (palette, rles) = if let Some(hit) =
            self.region_cache
                .get(cache_hash, &region_refs, self.options.dither)
        {
            hit
        } else {
            let (pal, indexed_regions) =
                build_pgs_palette_and_indices(&region_refs, self.options.dither);
            let mut encoded_rles = Vec::with_capacity(region_refs.len());
            for (region, indexed) in region_refs.iter().zip(indexed_regions.into_iter()) {
                encoded_rles.push(encode_pgs_rle(&indexed, region.width, region.height));
            }
            self.region_cache.insert(
                cache_hash,
                &region_refs,
                self.options.dither,
                &pal,
                &encoded_rles,
            );
            (pal, encoded_rles)
        };

        let mut objects = Vec::with_capacity(region_refs.len());
        for (idx, (region, rle)) in region_refs.iter().zip(rles.into_iter()).enumerate() {
            let object_data_len = 4usize.checked_add(rle.len()).ok_or_else(|| {
                EncodeError::PayloadTooLarge {
                    format: "PGS",
                    size: usize::MAX,
                    limit: MAX_ODS_DATA_LEN,
                }
            })?;
            if object_data_len > MAX_ODS_DATA_LEN {
                return Err(EncodeError::PayloadTooLarge {
                    format: "PGS",
                    size: object_data_len,
                    limit: MAX_ODS_DATA_LEN,
                });
            }
            if self.options.strict_bluray && object_data_len > BDROM_MAX_CODED_OBJECT_BYTES {
                return Err(EncodeError::PayloadTooLarge {
                    format: "PGS (BD-ROM coded object buffer)",
                    size: object_data_len,
                    limit: BDROM_MAX_CODED_OBJECT_BYTES,
                });
            }

            objects.push(PreparedObject {
                object_id: idx as u16,
                window_id: idx as u8,
                x: region.x,
                y: region.y,
                width: region.width,
                height: region.height,
                rle,
            });
        }

        Ok(Some(PreparedCue {
            start_ms: cue.start_ms,
            end_ms: cue.end_ms,
            forced: cue.forced,
            fade: cue.fade,
            palette,
            objects,
        }))
    }

    fn emit_prepared_cue(
        &mut self,
        cue: &PreparedCue,
        emit_clear: bool,
        epoch_state: &mut Option<ActiveEpochState>,
        out: &mut Vec<u8>,
    ) -> Result<(), EncodeError> {
        let matrix = self.options.color_matrix.resolve_pgs(self.options.screen_height);
        let start_pts = ms_to_pts90k(cue.start_ms)?;
        let end_pts = ms_to_pts90k(cue.end_ms)?;
        let duration_ms = cue.end_ms - cue.start_ms;

        let active_fade = cue
            .fade
            .filter(|f| f.fade_in_ms > 0 || f.fade_out_ms > 0);

        // Check if we can emit a BD-ROM compliant Normal palette-only (PDS) update instead of
        // re-transmitting identical ODS bitmaps & WDS windows in a new EpochStart.
        // Preconditions guarantee identical windows, positions, RLE bitmaps, and bounded seek distance.
        if active_fade.is_none() {
            if let Some(epoch) = epoch_state.as_mut() {
                let can_reuse_epoch = epoch.normal_updates < MAX_NORMAL_UPDATES_PER_EPOCH
                    && epoch.forced == cue.forced
                    && epoch.objects == cue.objects;
                if can_reuse_epoch {
                    epoch.palette_version = epoch.palette_version.wrapping_add(1);
                    epoch.normal_updates += 1;
                    epoch.palette = cue.palette.clone();

                    let comp_num = self.next_composition_number();
                    write_pcs(
                        out,
                        start_pts,
                        &self.options,
                        comp_num,
                        COMP_STATE_NORMAL,
                        PALETTE_UPDATE_ONLY,
                        0,
                        &cue.objects,
                        cue.forced,
                    );
                    write_pds(out, start_pts, 0, epoch.palette_version, &cue.palette, matrix);
                    write_end(out, start_pts);

                    if emit_clear {
                        let clear_comp_num = self.next_composition_number();
                        write_pcs(
                            out,
                            end_pts,
                            &self.options,
                            clear_comp_num,
                            COMP_STATE_NORMAL,
                            PALETTE_UPDATE_NORMAL,
                            0,
                            &[],
                            false,
                        );
                        write_wds(out, end_pts, &cue.objects);
                        write_end(out, end_pts);
                        *epoch_state = None;
                    }
                    return Ok(());
                }
            }
        }

        let initial_scale = match active_fade {
            Some(f) if f.fade_in_ms > 0 => 0.0f64,
            _ => 1.0f64,
        };

        let mut last_palette = scale_palette_alpha(&cue.palette, initial_scale);
        let mut palette_version: u8 = 0;

        // 1. Initial Epoch Start Display Set: PCS -> WDS -> PDS -> ODS... -> END
        let comp_num = self.next_composition_number();
        write_pcs(
            out,
            start_pts,
            &self.options,
            comp_num,
            COMP_STATE_EPOCH_START,
            PALETTE_UPDATE_NORMAL,
            0,
            &cue.objects,
            cue.forced,
        );
        write_wds(out, start_pts, &cue.objects);
        write_pds(out, start_pts, 0, palette_version, &last_palette, matrix);
        for obj in &cue.objects {
            write_ods_segments(out, start_pts, obj);
        }
        write_end(out, start_pts);

        // 2. Optional lightweight palette-only fade updates (palette_update_flag = 0x80)
        if let Some(fade) = active_fade {
            let fade_fps = self
                .options
                .palette_fade_fps
                .unwrap_or_else(|| self.options.frame_rate.fps()) as f64;
            let steps = compute_fade_steps(duration_ms, fade, fade_fps);
            for (rel_ms, scale) in steps {
                let step_ms = cue.start_ms + rel_ms;
                if step_ms <= cue.start_ms || step_ms >= cue.end_ms {
                    continue;
                }
                let scaled = scale_palette_alpha(&cue.palette, scale);
                if scaled == last_palette {
                    continue;
                }
                palette_version = palette_version.wrapping_add(1);
                let step_pts = ms_to_pts90k(step_ms)?;
                let fade_comp_num = self.next_composition_number();

                // Palette-only update: Normal PCS with palette_update_flag = 0x80,
                // identical composition objects, NO WDS/ODS, updated PDS, END.
                write_pcs(
                    out,
                    step_pts,
                    &self.options,
                    fade_comp_num,
                    COMP_STATE_NORMAL,
                    PALETTE_UPDATE_ONLY,
                    0,
                    &cue.objects,
                    cue.forced,
                );
                write_pds(out, step_pts, 0, palette_version, &scaled, matrix);
                write_end(out, step_pts);

                last_palette = scaled;
            }
        }

        // 3. Trailing Normal empty-PCS clear Display Set at end_ms (unless seamlessly replaced)
        if emit_clear {
            let clear_comp_num = self.next_composition_number();
            write_pcs(
                out,
                end_pts,
                &self.options,
                clear_comp_num,
                COMP_STATE_NORMAL,
                PALETTE_UPDATE_NORMAL,
                0,
                &[],
                false,
            );
            write_wds(out, end_pts, &cue.objects);
            write_end(out, end_pts);
            *epoch_state = None;
        } else if active_fade.is_none() {
            *epoch_state = Some(ActiveEpochState {
                objects: cue.objects.clone(),
                forced: cue.forced,
                palette: last_palette,
                palette_version,
                normal_updates: 0,
            });
        } else {
            *epoch_state = None;
        }

        Ok(())
    }
}

/// Smart greedy reduction of `visible_regions` to at most `MAX_BLURAY_WINDOWS` (2) strictly
/// non-overlapping BD-ROM windows while preserving exact composited z-order.
///
/// 1. Any initially overlapping regions are first merged into disjoint bounding-box groups.
/// 2. While more than 2 groups remain, greedily merge the pair `(i, j)` (plus any third group
///    overlapped by their union bounding box, iteratively to fixed point) that adds the minimum
///    extra transparent area (`union_area - sum(member_bbox_areas)`), with deterministic
///    tie-breaking `(extra_area, union_area, i, j)`.
/// 3. Each resulting group is composited in exact ascending original z-order (or taken untouched
///    if it contains a single region).
fn merge_regions_to_bluray_windows<'a>(
    visible_regions: &[&'a EncodeRegion],
    screen_width: u16,
    screen_height: u16,
) -> Vec<Cow<'a, EncodeRegion>> {
    if visible_regions.len() <= 1 {
        return visible_regions.iter().map(|r| Cow::Borrowed(*r)).collect();
    }
    if visible_regions.len() == MAX_BLURAY_WINDOWS
        && !visible_regions[0].overlaps(visible_regions[1])
    {
        return visible_regions.iter().map(|r| Cow::Borrowed(*r)).collect();
    }

    #[derive(Clone)]
    struct WindowGroup {
        indices: Vec<usize>,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
    }

    impl WindowGroup {
        #[inline]
        fn area(&self) -> u64 {
            (self.x2 - self.x1) as u64 * (self.y2 - self.y1) as u64
        }

        #[inline]
        fn overlaps_rect(&self, x1: u32, y1: u32, x2: u32, y2: u32) -> bool {
            self.x1 < x2 && x1 < self.x2 && self.y1 < y2 && y1 < self.y2
        }
    }

    let mut groups: Vec<WindowGroup> = visible_regions
        .iter()
        .enumerate()
        .map(|(idx, r)| WindowGroup {
            indices: vec![idx],
            x1: r.x as u32,
            y1: r.y as u32,
            x2: r.x as u32 + r.width as u32,
            y2: r.y as u32 + r.height as u32,
        })
        .collect();

    // Phase 1: merge all overlapping bounding boxes to a strictly disjoint fixed point.
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0usize;
        while i < groups.len() {
            let mut j = i + 1;
            while j < groups.len() {
                if groups[i].overlaps_rect(groups[j].x1, groups[j].y1, groups[j].x2, groups[j].y2) {
                    let other = groups.remove(j);
                    groups[i].x1 = groups[i].x1.min(other.x1);
                    groups[i].y1 = groups[i].y1.min(other.y1);
                    groups[i].x2 = groups[i].x2.max(other.x2);
                    groups[i].y2 = groups[i].y2.max(other.y2);
                    groups[i].indices.extend(other.indices);
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }

    // Phase 2: while >2 disjoint groups remain, greedily merge the pair (+ forced overlap closure)
    // adding minimum extra transparent area.
    while groups.len() > MAX_BLURAY_WINDOWS {
        let n = groups.len();
        let mut best_key: Option<(u64, u64, usize, usize)> = None;
        let mut best_absorbed: Vec<bool> = Vec::new();
        let mut best_rect = (0u32, 0u32, 0u32, 0u32);
        let mut absorbed = vec![false; n];

        for i in 0..n {
            for j in (i + 1)..n {
                absorbed.fill(false);
                absorbed[i] = true;
                absorbed[j] = true;

                let mut ux1 = groups[i].x1.min(groups[j].x1);
                let mut uy1 = groups[i].y1.min(groups[j].y1);
                let mut ux2 = groups[i].x2.max(groups[j].x2);
                let mut uy2 = groups[i].y2.max(groups[j].y2);
                let mut member_area = groups[i].area() + groups[j].area();

                // Absorb any additional group whose bounding box overlaps the merged union bbox.
                loop {
                    let mut expanded = false;
                    for k in 0..n {
                        if !absorbed[k] && groups[k].overlaps_rect(ux1, uy1, ux2, uy2) {
                            absorbed[k] = true;
                            ux1 = ux1.min(groups[k].x1);
                            uy1 = uy1.min(groups[k].y1);
                            ux2 = ux2.max(groups[k].x2);
                            uy2 = uy2.max(groups[k].y2);
                            member_area += groups[k].area();
                            expanded = true;
                        }
                    }
                    if !expanded {
                        break;
                    }
                }

                let union_area = (ux2 - ux1) as u64 * (uy2 - uy1) as u64;
                let extra_area = union_area.saturating_sub(member_area);
                let cand_key = (extra_area, union_area, i, j);

                if best_key.is_none_or(|cur| cand_key < cur) {
                    best_key = Some(cand_key);
                    best_absorbed = absorbed.clone();
                    best_rect = (ux1, uy1, ux2, uy2);
                }
            }
        }

        // Commit the winning closure into its lowest-indexed group.
        let base = best_absorbed
            .iter()
            .position(|&a| a)
            .expect("at least two groups are merged");
        groups[base].x1 = best_rect.0;
        groups[base].y1 = best_rect.1;
        groups[base].x2 = best_rect.2;
        groups[base].y2 = best_rect.3;

        for idx in (base + 1..n).rev() {
            if best_absorbed[idx] {
                let removed = groups.remove(idx);
                groups[base].indices.extend(removed.indices);
            }
        }
    }

    for g in &mut groups {
        g.indices.sort_unstable();
    }
    groups.sort_unstable_by_key(|g| g.indices[0]);

    let mut out = Vec::with_capacity(groups.len());

    for g in groups {
        if g.indices.len() == 1 {
            out.push(Cow::Borrowed(visible_regions[g.indices[0]]));
        } else {
            let refs: Vec<&EncodeRegion> =
                g.indices.iter().map(|&idx| visible_regions[idx]).collect();
            if let Some(merged) = composite_region_refs_to_rgba(&refs, screen_width, screen_height)
            {
                out.push(Cow::Owned(merged));
            }
        }
    }

    out
}

/// Encode a slice of cues into a complete Blu-ray PGS (`.sup`) byte stream.
pub fn encode_pgs(cues: &[EncodeCue], options: PgsEncodeOptions) -> Result<Vec<u8>, EncodeError> {
    let mut encoder = PgsEncoder::new(options)?;
    let flattened = flatten_timeline_cow(
        cues,
        encoder.options.screen_width,
        encoder.options.screen_height,
        encoder.options.timeline_mode,
    )?;
    encoder.encode_flattened_cues(flattened.iter().map(|c| c.as_ref()))
}

/// Encode an indexed pixel buffer (`width * height` bytes) into a PGS RLE stream.
///
/// Guarantees:
/// - Always encodes exact `width` pixels per row followed by `0x00 0x00` EOL.
/// - Never emits zero-length runs.
/// - Uses 1–2 literal bytes for non-zero runs of length `1..=2`.
/// - Splits runs exceeding `16383` (`0x3FFF`) pixels.
pub fn encode_pgs_rle(indexed: &[u8], width: u16, height: u16) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity((w * h / 4).max(h * 4));
    let full_rows = indexed.len() >= w.saturating_mul(h);

    for y in 0..h {
        let row_start = y * w;
        if full_rows {
            let row = &indexed[row_start..row_start + w];
            let mut x = 0usize;
            while x < w {
                let color = row[x];
                let mut run = 1usize;
                while x + run < w && row[x + run] == color {
                    run += 1;
                }
                x += run;
                emit_pgs_rle_run(&mut out, color, run);
            }
        } else {
            let mut x = 0usize;
            while x < w {
                let color = indexed.get(row_start + x).copied().unwrap_or(0);
                let mut run = 1usize;
                while x + run < w && indexed.get(row_start + x + run).copied().unwrap_or(0) == color
                {
                    run += 1;
                }
                x += run;
                emit_pgs_rle_run(&mut out, color, run);
            }
        }

        // End of line marker after exact `width` pixels.
        out.push(0x00);
        out.push(0x00);
    }

    out
}

#[inline]
fn emit_pgs_rle_run(out: &mut Vec<u8>, color: u8, mut run: usize) {
    while run > 0 {
        let chunk = run.min(MAX_RLE_RUN);
        run -= chunk;

        if color == 0 {
            if chunk <= 63 {
                out.push(0x00);
                out.push(chunk as u8);
            } else {
                out.push(0x00);
                out.push(0x40 | ((chunk >> 8) as u8));
                out.push((chunk & 0xFF) as u8);
            }
        } else if chunk == 1 {
            out.push(color);
        } else if chunk == 2 {
            out.push(color);
            out.push(color);
        } else if chunk <= 63 {
            out.push(0x00);
            out.push(0x80 | (chunk as u8));
            out.push(color);
        } else {
            out.push(0x00);
            out.push(0xC0 | ((chunk >> 8) as u8));
            out.push((chunk & 0xFF) as u8);
            out.push(color);
        }
    }
}

#[inline]
fn ms_to_pts90k(ms: u32) -> Result<u32, EncodeError> {
    if ms > MAX_PTS_MS {
        return Err(EncodeError::InvalidTiming(format!(
            "timestamp {ms}ms exceeds 32-bit 90kHz PGS PTS limit ({MAX_PTS_MS}ms)"
        )));
    }
    Ok(ms * 90)
}

/// Build a shared PGS palette (index 0 = transparent `[0, 0, 0, 0]`, max 254 visible colors at
/// `1..=254`, index `0xFF` omitted) and per-region indexed pixel buffers.
fn build_pgs_palette_and_indices<'a>(
    regions: &[&'a EncodeRegion],
    dither: DitherMode,
) -> (Vec<[u8; 4]>, Vec<Cow<'a, [u8]>>) {
    // Fast lossless path for a single pre-indexed region.
    if regions.len() == 1 {
        match &regions[0].pixels {
            PixelBuffer::Indexed { indices, palette } => {
                if let Some((out_pal, out_idx)) = try_remap_single_indexed(indices, palette) {
                    return (out_pal, vec![out_idx]);
                }
                let rgba = regions[0].pixels.to_rgba();
                let q = quantize_rgba(
                    &rgba,
                    regions[0].width,
                    regions[0].height,
                    MAX_PGS_PALETTE_ENTRIES,
                    dither,
                );
                return (q.palette, vec![Cow::Owned(q.indices)]);
            }
            PixelBuffer::Rgba(rgba) => {
                let q = quantize_rgba(
                    rgba,
                    regions[0].width,
                    regions[0].height,
                    MAX_PGS_PALETTE_ENTRIES,
                    dither,
                );
                return (q.palette, vec![Cow::Owned(q.indices)]);
            }
        }
    }

    // Multi-region lossless path if all regions are pre-indexed and combined unique visible
    // colors fit within 254 slots.
    if regions
        .iter()
        .all(|r| matches!(r.pixels, PixelBuffer::Indexed { .. }))
    {
        if let Some((pal, mapped)) = try_merge_indexed_regions(regions) {
            return (pal, mapped.into_iter().map(Cow::Owned).collect());
        }
    }

    // General multi-region path: quantize a shared <=255-color palette from all regions' RGBA
    // pixels. When `dither == DitherMode::None`, `quantize_rgba` already produces the exact
    // point-mapped indices for every pixel, so we slice `shared.indices` directly instead of
    // running a redundant `map_rgba_to_palette` pass.
    let total_pixels: usize = regions
        .iter()
        .map(|r| r.width as usize * r.height as usize)
        .sum();

    // Pack into a 2D strip of width <= 4096 padded with transparent pixels (ignored by quantizer).
    let strip_w: usize = total_pixels.clamp(1, 4096);
    let strip_h: usize = total_pixels.div_ceil(strip_w);
    let mut combined = Vec::with_capacity(strip_w * strip_h * 4);
    for r in regions {
        let rgba = r.pixels.as_rgba_cow();
        combined.extend_from_slice(&rgba);
    }
    combined.resize(strip_w * strip_h * 4, 0);

    let shared = quantize_rgba(
        &combined,
        strip_w as u16,
        strip_h as u16,
        MAX_PGS_PALETTE_ENTRIES,
        DitherMode::None,
    );

    if dither == DitherMode::None {
        let mut mapped = Vec::with_capacity(regions.len());
        let mut offset = 0usize;
        for r in regions {
            let len = r.width as usize * r.height as usize;
            mapped.push(Cow::Owned(shared.indices[offset..offset + len].to_vec()));
            offset += len;
        }
        return (shared.palette, mapped);
    }

    // Dithering enabled: map each region independently so error diffusion never bleeds across
    // distinct regions.
    let mapped: Vec<Cow<'a, [u8]>> = regions
        .iter()
        .map(|r| {
            let rgba = r.pixels.as_rgba_cow();
            Cow::Owned(map_rgba_to_palette(
                &rgba,
                r.width as usize,
                r.height as usize,
                &shared.palette,
                dither,
            ))
        })
        .collect();

    (shared.palette, mapped)
}

/// Losslessly normalize a single `PixelBuffer::Indexed` region to PGS palette rules:
/// - index `0` is transparent `[0, 0, 0, 0]`
/// - all transparent pixels map to `0`
/// - visible colors live in `1..=254` (index `0xFF` never used)
///
/// Returns `None` if more than 254 distinct visible colors are actually referenced, signaling
/// the caller to fall back to RGBA quantization.
fn try_remap_single_indexed<'a>(
    indices: &'a [u8],
    palette: &[[u8; 4]],
) -> Option<(Vec<[u8; 4]>, Cow<'a, [u8]>)> {
    // Check if the caller's palette already satisfies PGS layout (palette.len() <= 255 and
    // index 0 is transparent) so we can preserve original visible indices directly.
    let direct_compatible = palette.len() <= MAX_PGS_PALETTE_ENTRIES
        && palette.first().is_some_and(|c| c[3] == 0);

    if direct_compatible {
        let mut out_pal = palette.to_vec();
        out_pal[0] = [0, 0, 0, 0];

        let mut identity = true;
        let mut remap = [0u8; 256];
        for (i, c) in palette.iter().enumerate() {
            let target = if c[3] == 0 { 0 } else { i as u8 };
            remap[i] = target;
            if target != i as u8 {
                identity = false;
            }
        }
        if identity && palette.len() == MAX_PGS_PALETTE_ENTRIES {
            // Only safe to borrow directly if no pixel >= palette.len() exists.
            if indices.iter().all(|&i| (i as usize) < palette.len()) {
                return Some((out_pal, Cow::Borrowed(indices)));
            }
        } else if identity && indices.iter().all(|&i| (i as usize) < palette.len()) {
            return Some((out_pal, Cow::Borrowed(indices)));
        }
        let out_indices: Vec<u8> = indices.iter().map(|&i| remap[i as usize]).collect();
        return Some((out_pal, Cow::Owned(out_indices)));
    }

    // General lossless compaction: assign unique used visible colors to slots 1..=254.
    let mut out_pal = vec![[0u8; 4]];
    let mut color_to_slot: HashMap<[u8; 4], u8> = HashMap::new();
    let mut remap = [0u8; 256];
    let mut seen = [false; 256];

    for &idx in indices {
        if seen[idx as usize] {
            continue;
        }
        seen[idx as usize] = true;
        let color = palette.get(idx as usize).copied().unwrap_or([0, 0, 0, 0]);
        if color[3] == 0 {
            remap[idx as usize] = 0;
            continue;
        }
        if let Some(&slot) = color_to_slot.get(&color) {
            remap[idx as usize] = slot;
        } else {
            if out_pal.len() >= MAX_PGS_PALETTE_ENTRIES {
                return None;
            }
            let slot = out_pal.len() as u8;
            out_pal.push(color);
            color_to_slot.insert(color, slot);
            remap[idx as usize] = slot;
        }
    }

    let out_indices: Vec<u8> = indices.iter().map(|&i| remap[i as usize]).collect();
    Some((out_pal, Cow::Owned(out_indices)))
}

fn try_merge_indexed_regions(regions: &[&EncodeRegion]) -> Option<(Vec<[u8; 4]>, Vec<Vec<u8>>)> {
    let mut out_pal = vec![[0u8; 4]];
    let mut color_to_slot: HashMap<[u8; 4], u8> = HashMap::new();
    let mut out_regions = Vec::with_capacity(regions.len());

    for region in regions {
        let PixelBuffer::Indexed { indices, palette } = &region.pixels else {
            return None;
        };
        let mut remap = [0u8; 256];
        let mut seen = [false; 256];
        for &idx in indices {
            if seen[idx as usize] {
                continue;
            }
            seen[idx as usize] = true;
            let color = palette.get(idx as usize).copied().unwrap_or([0, 0, 0, 0]);
            if color[3] == 0 {
                remap[idx as usize] = 0;
                continue;
            }
            if let Some(&slot) = color_to_slot.get(&color) {
                remap[idx as usize] = slot;
            } else {
                if out_pal.len() >= MAX_PGS_PALETTE_ENTRIES {
                    return None;
                }
                let slot = out_pal.len() as u8;
                out_pal.push(color);
                color_to_slot.insert(color, slot);
                remap[idx as usize] = slot;
            }
        }
        let mapped: Vec<u8> = indices.iter().map(|&i| remap[i as usize]).collect();
        out_regions.push(mapped);
    }

    Some((out_pal, out_regions))
}

fn scale_palette_alpha(palette: &[[u8; 4]], scale: f64) -> Vec<[u8; 4]> {
    let clamped = scale.clamp(0.0, 1.0);
    palette
        .iter()
        .enumerate()
        .map(|(i, &[r, g, b, a])| {
            if i == 0 || a == 0 {
                [r, g, b, 0]
            } else {
                let scaled_a = ((a as f64) * clamped).round().clamp(0.0, 255.0) as u8;
                [r, g, b, scaled_a]
            }
        })
        .collect()
}

/// Compute strictly increasing `(relative_ms, alpha_scale)` pairs for intermediate palette-only
/// fade updates strictly inside `(0, duration_ms)`.
fn compute_fade_steps(duration_ms: u32, fade: FadeSpec, fade_fps: f64) -> Vec<(u32, f64)> {
    if duration_ms <= 1 {
        return Vec::new();
    }

    let step_ms = (1000.0 / fade_fps).max(1.0);
    let fade_in = fade.fade_in_ms.min(duration_ms);
    let fade_out = fade.fade_out_ms.min(duration_ms);
    let fade_out_start = duration_ms.saturating_sub(fade_out);

    let scale_at = |t: u32| -> f64 {
        let in_s = if fade_in == 0 {
            1.0
        } else {
            (t as f64 / fade_in as f64).clamp(0.0, 1.0)
        };
        let out_s = if fade_out == 0 {
            1.0
        } else {
            ((duration_ms.saturating_sub(t)) as f64 / fade_out as f64).clamp(0.0, 1.0)
        };
        in_s.min(out_s)
    };

    let mut timestamps = Vec::new();

    // Fade-in ramp: step from 0 up to fade_in (inclusive if < duration_ms).
    if fade_in > 0 {
        let mut k = 1u64;
        loop {
            let t = (k as f64 * step_ms).round() as u64;
            if t >= fade_in as u64 || t >= duration_ms as u64 {
                break;
            }
            timestamps.push(t as u32);
            k += 1;
        }
        if fade_in < duration_ms {
            timestamps.push(fade_in);
        }
    }

    // Fade-out ramp: step from fade_out_start up to duration_ms (exclusive).
    if fade_out > 0 {
        let mut k = 1u64;
        loop {
            let t = fade_out_start as u64 + (k as f64 * step_ms).round() as u64;
            if t >= duration_ms as u64 {
                break;
            }
            timestamps.push(t as u32);
            k += 1;
        }
    }

    timestamps.sort_unstable();
    timestamps.dedup();
    timestamps
        .into_iter()
        .filter(|&t| t > 0 && t < duration_ms)
        .map(|t| (t, scale_at(t)))
        .collect()
}

fn write_segment_header(out: &mut Vec<u8>, pts_90k: u32, dts_90k: u32, seg_type: u8, len: u16) {
    out.extend_from_slice(&PGS_MAGIC);
    out.extend_from_slice(&pts_90k.to_be_bytes());
    out.extend_from_slice(&dts_90k.to_be_bytes());
    out.push(seg_type);
    out.extend_from_slice(&len.to_be_bytes());
}

#[allow(clippy::too_many_arguments)]
fn write_pcs(
    out: &mut Vec<u8>,
    pts_90k: u32,
    options: &PgsEncodeOptions,
    composition_number: u16,
    composition_state: u8,
    palette_update_flag: u8,
    palette_id: u8,
    objects: &[PreparedObject],
    forced: bool,
) {
    let payload_len = (11 + objects.len() * 8) as u16;
    write_segment_header(out, pts_90k, 0, SEG_PCS, payload_len);
    out.extend_from_slice(&options.screen_width.to_be_bytes());
    out.extend_from_slice(&options.screen_height.to_be_bytes());
    out.push(options.frame_rate.code());
    out.extend_from_slice(&composition_number.to_be_bytes());
    out.push(composition_state);
    out.push(palette_update_flag);
    out.push(palette_id);
    out.push(objects.len() as u8);

    let obj_flags = if forced { OBJ_FLAG_FORCED } else { 0x00 };
    for obj in objects {
        out.extend_from_slice(&obj.object_id.to_be_bytes());
        out.push(obj.window_id);
        out.push(obj_flags);
        out.extend_from_slice(&obj.x.to_be_bytes());
        out.extend_from_slice(&obj.y.to_be_bytes());
    }
}

fn write_wds(out: &mut Vec<u8>, pts_90k: u32, objects: &[PreparedObject]) {
    let payload_len = (1 + objects.len() * 9) as u16;
    write_segment_header(out, pts_90k, 0, SEG_WDS, payload_len);
    out.push(objects.len() as u8);
    for obj in objects {
        out.push(obj.window_id);
        out.extend_from_slice(&obj.x.to_be_bytes());
        out.extend_from_slice(&obj.y.to_be_bytes());
        out.extend_from_slice(&obj.width.to_be_bytes());
        out.extend_from_slice(&obj.height.to_be_bytes());
    }
}

fn write_pds(
    out: &mut Vec<u8>,
    pts_90k: u32,
    palette_id: u8,
    palette_version: u8,
    palette: &[[u8; 4]],
    matrix: ColorMatrix,
) {
    let entry_count = palette.len().min(MAX_PGS_PALETTE_ENTRIES);
    let payload_len = (2 + entry_count * 5) as u16;
    write_segment_header(out, pts_90k, 0, SEG_PDS, payload_len);
    out.push(palette_id);
    out.push(palette_version);

    for (entry_id, &[r, g, b, a]) in palette.iter().take(entry_count).enumerate() {
        let (y, cb, cr) = if a == 0 {
            super::rgb_to_ycbcr(0, 0, 0, matrix)
        } else {
            super::rgb_to_ycbcr(r, g, b, matrix)
        };
        // PGS PDS entry byte order: [entry_id, Y, Cr, Cb, A] (Cr before Cb).
        out.push(entry_id as u8);
        out.push(y);
        out.push(cr);
        out.push(cb);
        out.push(a);
    }
}

fn write_ods_segments(out: &mut Vec<u8>, pts_90k: u32, obj: &PreparedObject) {
    let total_data_len = (4 + obj.rle.len()) as u32;
    let first_chunk_len = obj.rle.len().min(MAX_FIRST_ODS_RLE);
    let has_continuations = obj.rle.len() > MAX_FIRST_ODS_RLE;
    let first_seq_flag = if has_continuations {
        SEQ_FLAG_FIRST
    } else {
        SEQ_FLAG_FIRST_AND_LAST
    };

    let first_payload_len = (11 + first_chunk_len) as u16;
    write_segment_header(out, pts_90k, 0, SEG_ODS, first_payload_len);
    out.extend_from_slice(&obj.object_id.to_be_bytes());
    out.push(0); // object_version
    out.push(first_seq_flag);
    out.push(((total_data_len >> 16) & 0xFF) as u8);
    out.push(((total_data_len >> 8) & 0xFF) as u8);
    out.push((total_data_len & 0xFF) as u8);
    out.extend_from_slice(&obj.width.to_be_bytes());
    out.extend_from_slice(&obj.height.to_be_bytes());
    out.extend_from_slice(&obj.rle[..first_chunk_len]);

    if !has_continuations {
        return;
    }

    let rest = &obj.rle[first_chunk_len..];
    let chunks: Vec<&[u8]> = rest.chunks(MAX_CONT_ODS_RLE).collect();
    let last_idx = chunks.len() - 1;

    for (idx, chunk) in chunks.into_iter().enumerate() {
        let seq_flag = if idx == last_idx {
            SEQ_FLAG_LAST
        } else {
            SEQ_FLAG_MIDDLE
        };
        let payload_len = (4 + chunk.len()) as u16;
        write_segment_header(out, pts_90k, 0, SEG_ODS, payload_len);
        out.extend_from_slice(&obj.object_id.to_be_bytes());
        out.push(0); // object_version
        out.push(seq_flag);
        out.extend_from_slice(chunk);
    }
}

fn write_end(out: &mut Vec<u8>, pts_90k: u32) {
    write_segment_header(out, pts_90k, 0, SEG_END, 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pgs::{DisplaySet, PgsParser, decode_rle_to_indexed};

    fn parse_all_display_sets(data: &[u8]) -> Vec<DisplaySet> {
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < data.len() {
            let (ds, consumed) = DisplaySet::parse(&data[offset..], true)
                .expect("every encoded display set must parse cleanly");
            out.push(ds);
            offset += consumed;
        }
        assert_eq!(offset, data.len(), "no trailing unparsed bytes");
        out
    }

    fn make_solid_rgba(width: u16, height: u16, color: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..(width as usize * height as usize) {
            out.extend_from_slice(&color);
        }
        out
    }

    #[test]
    fn frame_rate_codes_and_values() {
        assert_eq!(PgsFrameRate::default(), PgsFrameRate::Fps23_976);
        assert_eq!(PgsFrameRate::Fps23_976.code(), 0x10);
        assert_eq!(PgsFrameRate::Fps24.code(), 0x20);
        assert_eq!(PgsFrameRate::Fps25.code(), 0x30);
        assert_eq!(PgsFrameRate::Fps29_97.code(), 0x40);
        assert_eq!(PgsFrameRate::Fps50.code(), 0x60);
        assert_eq!(PgsFrameRate::Fps59_94.code(), 0x70);
        assert_eq!(PgsFrameRate::Fps60.code(), 0x80);

        assert!((PgsFrameRate::Fps23_976.fps() - 23.976).abs() < 0.001);
        assert_eq!(PgsFrameRate::Fps24.fps(), 24.0);
        assert_eq!(PgsFrameRate::Fps25.fps(), 25.0);
        assert!((PgsFrameRate::Fps29_97.fps() - 29.97).abs() < 0.001);
        assert_eq!(PgsFrameRate::Fps50.fps(), 50.0);
        assert!((PgsFrameRate::Fps59_94.fps() - 59.94).abs() < 0.001);
        assert_eq!(PgsFrameRate::Fps60.fps(), 60.0);
    }

    #[test]
    fn rle_round_trip_edge_cases() {
        // Test short/long zero runs, literal 1/2 runs, short/long non-zero runs,
        // and runs > 16383 (split across commands).
        let width: u16 = 20_000;
        let height: u16 = 3;
        let mut indexed = vec![0u8; width as usize * height as usize];

        // Row 0: 17000 zeros + 1 literal + 2 literals + 5 color-7 + 100 color-9 + rest zeros
        let r0 = &mut indexed[0..width as usize];
        r0[17_000] = 3;
        r0[17_001] = 4;
        r0[17_002] = 4;
        for px in &mut r0[17_003..17_008] {
            *px = 7;
        }
        for px in &mut r0[17_008..17_108] {
            *px = 9;
        }

        // Row 1: entire 20,000-pixel solid non-zero run (> 16383 split)
        for px in &mut indexed[width as usize..2 * width as usize] {
            *px = 42;
        }

        // Row 2: alternating 0, 1, 2, 0, ...
        for x in 0..width as usize {
            indexed[2 * width as usize + x] = (x % 3) as u8;
        }

        let rle = encode_pgs_rle(&indexed, width, height);
        let mut decoded = vec![0xFFu8; indexed.len()];
        let count = decode_rle_to_indexed(&rle, &mut decoded);
        assert_eq!(count, indexed.len());
        assert_eq!(decoded, indexed);

        // Verify literal optimization: non-zero run of 1 or 2 encodes directly as bytes,
        // never using 0x00 0x81 CC or 0x00 0x82 CC.
        let small = encode_pgs_rle(&[5, 6, 6, 0, 7, 7, 7], 7, 1);
        assert_eq!(small, vec![5, 6, 6, 0x00, 0x01, 0x00, 0x83, 7, 0x00, 0x00]);
    }

    #[test]
    fn single_and_multi_cue_round_trip_and_clear_ds_timing() {
        let mut opts = PgsEncodeOptions::new(1920, 1080);
        opts.color_matrix = ColorMatrix::Bt601Full; // exact match for libbitsub decoder

        let cue1 = EncodeCue::new(
            1000,
            2500,
            vec![EncodeRegion::from_rgba(
                100,
                900,
                16,
                8,
                make_solid_rgba(16, 8, [255, 255, 255, 255]),
            )],
        );
        // Cue 2 starts after a gap (3000 > 2500) -> cue1 MUST emit a clear DS at 2500ms.
        let cue2 = EncodeCue::new(
            3000,
            4000,
            vec![EncodeRegion::from_rgba(
                200,
                850,
                12,
                10,
                make_solid_rgba(12, 10, [255, 0, 0, 255]),
            )],
        );
        // Cue 3 starts at EXACT cue2.end_ms (4000) -> NO duplicate-timestamp clear DS between 2 & 3!
        let cue3 = EncodeCue::new(
            4000,
            5500,
            vec![EncodeRegion::from_rgba(
                300,
                800,
                20,
                10,
                make_solid_rgba(20, 10, [0, 255, 0, 200]),
            )],
        );

        let sup = encode_pgs(&[cue1, cue2, cue3], opts).expect("encode_pgs should succeed");
        let dsets = parse_all_display_sets(&sup);

        // Expected Display Sets:
        // 0: cue1 @ 1000ms (EpochStart)
        // 1: clear @ 2500ms (Normal, 0 objs)
        // 2: cue2 @ 3000ms (EpochStart)
        // 3: cue3 @ 4000ms (EpochStart — seamlessly replaces cue2!)
        // 4: clear @ 5500ms (Normal, 0 objs)
        assert_eq!(dsets.len(), 5);
        let pts_list: Vec<u32> = dsets.iter().map(|ds| ds.pts_ms()).collect();
        assert_eq!(pts_list, vec![1000, 2500, 3000, 4000, 5500]);

        // Composition numbers strictly increment 0, 1, 2, 3, 4.
        for (i, ds) in dsets.iter().enumerate() {
            let pcs = ds.composition.as_ref().unwrap();
            assert_eq!(pcs.composition_number, i as u16);
            assert_eq!(pcs.width, 1920);
            assert_eq!(pcs.height, 1080);
            assert_eq!(pcs.frame_rate, 0x10);
        }

        // Verify via PgsParser round-trip.
        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&sup), 5);
        assert_eq!(parser.screen_width(), 1920);
        assert_eq!(parser.screen_height(), 1080);
        assert_eq!(parser.get_cue_start_time(0), 1000.0);
        assert_eq!(parser.get_cue_end_time(0), 2500.0);
        assert_eq!(parser.get_cue_start_time(2), 3000.0);
        assert_eq!(parser.get_cue_end_time(2), 4000.0);
        assert_eq!(parser.get_cue_start_time(3), 4000.0);
        assert_eq!(parser.get_cue_end_time(3), 5500.0);

        let f0 = parser.render_at_index(0).expect("cue 1 renders");
        assert_eq!(f0.compositions.len(), 1);
        assert_eq!(f0.compositions[0].x, 100);
        assert_eq!(f0.compositions[0].y, 900);
        assert_eq!(f0.compositions[0].width, 16);
        assert_eq!(f0.compositions[0].height, 8);
        // White pixel round-trip (allow <= 2 rounding delta from YCbCr conversion).
        let px0 = &f0.compositions[0].rgba[0..4];
        assert!(px0[0] >= 253 && px0[1] >= 253 && px0[2] >= 253 && px0[3] == 255);

        // Clear DS returns None.
        assert!(parser.render_at_index(1).is_none());
        assert!(parser.render_at_index(4).is_none());

        // Cue 3 alpha round-trip.
        let f3 = parser.render_at_index(3).expect("cue 3 renders");
        assert_eq!(f3.compositions[0].rgba[3], 200);
    }

    #[test]
    fn pre_indexed_lossless_and_index_255_remapping() {
        let mut opts = PgsEncodeOptions::new(720, 480);
        opts.color_matrix = ColorMatrix::Bt601Full;

        // Deliberately put an opaque color at index 0 AND index 255, and a transparent entry at 5.
        let mut palette = vec![[0, 0, 0, 0]; 256];
        palette[0] = [255, 0, 0, 255]; // opaque red at index 0 (must move off 0)
        palette[5] = [10, 20, 30, 0]; // transparent at 5 (must remap to 0)
        palette[255] = [0, 0, 255, 255]; // opaque blue at 255 (must NOT stay at 0xFF)

        let indices = vec![0, 5, 255, 0, 255, 5, 0, 255];
        let cue = EncodeCue::new(
            500,
            1500,
            vec![EncodeRegion::from_indexed(10, 20, 4, 2, indices, palette)],
        );

        let sup = encode_pgs(&[cue], opts).expect("indexed encode should succeed");
        let dsets = parse_all_display_sets(&sup);
        assert_eq!(dsets.len(), 2);

        // Verify raw PDS has no entry 0xFF and entry 0 is transparent.
        let pds = &dsets[0].palettes[0];
        assert_eq!(pds.rgba[0] >> 24, 0);
        assert_eq!(pds.rgba[255] >> 24, 0);

        let mut parser = PgsParser::new();
        parser.parse(&sup);
        let frame = parser.render_at_index(0).expect("should render");
        let rgba = &frame.compositions[0].rgba;

        // Pixel 0: opaque red
        assert!(rgba[0] >= 250 && rgba[1] <= 5 && rgba[2] <= 5 && rgba[3] == 255);
        // Pixel 1: transparent
        assert_eq!(rgba[7], 0);
        // Pixel 2: opaque blue
        assert!(rgba[8] <= 5 && rgba[9] <= 5 && rgba[10] >= 250 && rgba[11] == 255);
    }

    #[test]
    fn multi_ods_fragmentation_over_70kb() {
        // Create a noisy 400x400 indexed bitmap whose RLE exceeds 140 KB (3 ODS fragments:
        // 0x80 -> 0x00 -> 0x40) to test both 2-fragment and 3+-fragment paths.
        let width: u16 = 400;
        let height: u16 = 400;
        let mut palette = vec![[0, 0, 0, 0]];
        for i in 1u8..=200 {
            palette.push([i, i.wrapping_mul(3), i.wrapping_mul(7), 255]);
        }

        // Pseudo-random non-repeating neighbor pattern so RLE emits literals (~160 KB > 2 * 65 KB).
        let mut indices = Vec::with_capacity(width as usize * height as usize);
        let mut state: u32 = 0x1234_5678;
        let mut prev = 0u8;
        for _ in 0..(width as usize * height as usize) {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let mut val = ((state >> 16) % 200) as u8 + 1;
            if val == prev {
                val = (val % 200) + 1;
            }
            prev = val;
            indices.push(val);
        }

        let rle_check = encode_pgs_rle(&indices, width, height);
        assert!(
            rle_check.len() > MAX_FIRST_ODS_RLE + MAX_CONT_ODS_RLE,
            "expected >= 3 ODS fragments, RLE len = {}",
            rle_check.len()
        );

        let cue = EncodeCue::new(
            1000,
            2000,
            vec![EncodeRegion::from_indexed(
                50,
                50,
                width,
                height,
                indices.clone(),
                palette,
            )],
        );

        let opts = PgsEncodeOptions::new(1920, 1080);
        let sup = encode_pgs(&[cue], opts).expect("multi-ODS encode should succeed");
        let dsets = parse_all_display_sets(&sup);
        let ods_list = &dsets[0].objects;
        assert_eq!(ods_list.len(), 3, "should split into 3 ODS fragments");
        assert_eq!(ods_list[0].sequence_flag, 0x80);
        assert_eq!(ods_list[1].sequence_flag, 0x00);
        assert_eq!(ods_list[2].sequence_flag, 0x40);
        assert_eq!(ods_list[0].data_length as usize, 4 + rle_check.len());
        assert_eq!(ods_list[0].data.len(), MAX_FIRST_ODS_RLE);
        assert_eq!(ods_list[1].data.len(), MAX_CONT_ODS_RLE);

        // Verify full assembly & render through PgsParser!
        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&sup), 2);
        let frame = parser.render_at_index(0).expect("multi-ODS frame should render");
        assert_eq!(frame.compositions.len(), 1);
        assert_eq!(frame.compositions[0].width, width);
        assert_eq!(frame.compositions[0].height, height);
        assert_eq!(
            frame.compositions[0].rgba.len(),
            width as usize * height as usize * 4
        );
    }

    #[test]
    fn two_non_overlapping_windows_vs_overlapping_auto_composite() {
        let top = EncodeRegion::from_rgba(
            100,
            50,
            40,
            20,
            make_solid_rgba(40, 20, [255, 255, 0, 255]),
        );
        let bottom = EncodeRegion::from_rgba(
            100,
            900,
            40,
            20,
            make_solid_rgba(40, 20, [0, 255, 255, 255]),
        );

        // Case 1: 2 non-overlapping regions -> 2 separate windows + 2 objects, shared palette.
        let cue_non_overlap = EncodeCue::new(1000, 3000, vec![top.clone(), bottom.clone()]);
        let sup1 = encode_pgs(&[cue_non_overlap], PgsEncodeOptions::new(1920, 1080))
            .expect("2 non-overlapping regions should encode");
        let ds1 = parse_all_display_sets(&sup1);
        let pcs1 = ds1[0].composition.as_ref().unwrap();
        assert_eq!(pcs1.composition_objects.len(), 2);
        assert_eq!(ds1[0].windows[0].windows.len(), 2);
        assert_eq!(ds1[0].palettes.len(), 1);
        assert_eq!(ds1[0].objects.len(), 2);
        assert_eq!(pcs1.composition_objects[0].window_id, 0);
        assert_eq!(pcs1.composition_objects[1].window_id, 1);

        let mut parser = PgsParser::new();
        parser.parse(&sup1);
        let frame1 = parser.render_at_index(0).expect("2-window frame renders");
        assert_eq!(frame1.compositions.len(), 2);
        assert_eq!(frame1.compositions[0].y, 50);
        assert_eq!(frame1.compositions[1].y, 900);

        // Case 2: 2 overlapping regions with strict_bluray=true -> auto-composited into 1 window/object.
        let overlap_a = EncodeRegion::from_rgba(
            100,
            100,
            40,
            20,
            make_solid_rgba(40, 20, [255, 0, 0, 255]),
        );
        let overlap_b = EncodeRegion::from_rgba(
            120,
            110,
            40,
            20,
            make_solid_rgba(40, 20, [0, 0, 255, 255]),
        );
        let cue_overlap = EncodeCue::new(1000, 3000, vec![overlap_a, overlap_b]);
        let sup2 = encode_pgs(&[cue_overlap], PgsEncodeOptions::new(1920, 1080))
            .expect("overlapping regions should auto-composite");
        let ds2 = parse_all_display_sets(&sup2);
        let pcs2 = ds2[0].composition.as_ref().unwrap();
        assert_eq!(pcs2.composition_objects.len(), 1);
        assert_eq!(ds2[0].windows[0].windows.len(), 1);
        assert_eq!(ds2[0].objects.len(), 1);
        assert_eq!(ds2[0].windows[0].windows[0].x, 100);
        assert_eq!(ds2[0].windows[0].windows[0].y, 100);
        assert_eq!(ds2[0].windows[0].windows[0].width, 60);
        assert_eq!(ds2[0].windows[0].windows[0].height, 30);

        // Case 3: 3 non-overlapping regions with strict_bluray=true -> smart greedy 2-window merge
        // reduces to 2 compact non-overlapping BD-ROM windows (top stays separate, mid+bottom merge).
        let mid = EncodeRegion::from_rgba(
            100,
            500,
            40,
            20,
            make_solid_rgba(40, 20, [255, 255, 255, 255]),
        );
        let cue_three = EncodeCue::new(1000, 3000, vec![top, mid, bottom]);
        let sup3 = encode_pgs(&[cue_three], PgsEncodeOptions::new(1920, 1080))
            .expect("3 regions should smart-merge under strict_bluray");
        let ds3 = parse_all_display_sets(&sup3);
        assert_eq!(ds3[0].composition.as_ref().unwrap().composition_objects.len(), 2);
        assert_eq!(ds3[0].windows[0].windows.len(), 2);
        assert_eq!(ds3[0].windows[0].windows[0].y, 50);
        assert_eq!(ds3[0].windows[0].windows[0].height, 20);
        assert_eq!(ds3[0].windows[0].windows[1].y, 500);
        assert_eq!(ds3[0].windows[0].windows[1].height, 420);
    }

    #[test]
    fn palette_only_fades_emit_0x80_updates_without_reencoding_ods() {
        let mut opts = PgsEncodeOptions::new(1920, 1080);
        opts.palette_fade_fps = Some(10.0); // 100ms step

        let mut cue = EncodeCue::new(
            1000,
            3000,
            vec![EncodeRegion::from_rgba(
                100,
                900,
                32,
                16,
                make_solid_rgba(32, 16, [255, 255, 255, 255]),
            )],
        );
        cue.fade = Some(FadeSpec {
            fade_in_ms: 500,
            fade_out_ms: 500,
        });

        let sup = encode_pgs(&[cue], opts).expect("fade encode should succeed");
        let dsets = parse_all_display_sets(&sup);

        // EpochStart (1000) + 5 fade-in steps (1100..=1500) + 4 fade-out steps (2600..=2900) + clear (3000) = 11 DS
        assert_eq!(dsets.len(), 11);

        // DS 0: EpochStart with WDS + PDS v0 + ODS
        assert_eq!(dsets[0].pts_ms(), 1000);
        assert!(dsets[0].composition.as_ref().unwrap().is_epoch_start());
        assert!(!dsets[0].composition.as_ref().unwrap().is_palette_update_only());
        assert_eq!(dsets[0].objects.len(), 1);
        assert_eq!(dsets[0].windows.len(), 1);
        assert_eq!(dsets[0].palettes[0].version, 0);

        // Intermediate DS 1..=9: Normal PCS with palette_update_flag = 0x80, NO WDS, NO ODS, incrementing palette_version.
        for (idx, ds) in dsets[1..=9].iter().enumerate() {
            let pcs = ds.composition.as_ref().unwrap();
            assert_eq!(pcs.composition_state, 0x00);
            assert!(pcs.is_palette_update_only());
            assert_eq!(pcs.composition_objects.len(), 1);
            assert!(ds.windows.is_empty(), "palette-only update must omit WDS");
            assert!(ds.objects.is_empty(), "palette-only update must omit ODS");
            assert_eq!(ds.palettes.len(), 1);
            assert_eq!(ds.palettes[0].version, (idx + 1) as u8);
        }

        // Verify alpha ramps up during fade-in, peaks at 255 at 1500ms, and ramps down during fade-out.
        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&sup), 11);
        let alphas: Vec<u8> = (0..=9)
            .map(|i| parser.render_at_index(i).unwrap().compositions[0].rgba[3])
            .collect();
        assert_eq!(alphas[0], 0);
        assert!(alphas[1] > 0 && alphas[1] < alphas[2]);
        assert!(alphas[2] < alphas[3] && alphas[3] < alphas[4]);
        assert_eq!(alphas[5], 255); // full opacity at t = 500ms (1500ms)
        assert!(alphas[6] < 255 && alphas[6] > alphas[7]);
        assert!(alphas[7] > alphas[8] && alphas[8] > alphas[9] && alphas[9] > 0);
        assert!(parser.render_at_index(10).is_none()); // clear DS at 3000ms
    }

    #[test]
    fn forced_flag_and_incremental_streaming_encoder() {
        let mut encoder = PgsEncoder::new(PgsEncodeOptions::new(1280, 720)).unwrap();

        let mut cue1 = EncodeCue::new(
            1000,
            2000,
            vec![EncodeRegion::from_rgba(
                10,
                10,
                8,
                8,
                make_solid_rgba(8, 8, [255, 255, 255, 255]),
            )],
        );
        cue1.forced = true;

        let cue2 = EncodeCue::new(
            3000,
            4000,
            vec![EncodeRegion::from_rgba(
                20,
                20,
                8,
                8,
                make_solid_rgba(8, 8, [0, 255, 0, 255]),
            )],
        );

        let b1 = encoder.encode_cue_bytes(&cue1).unwrap();
        let b2 = encoder.encode_cue_bytes(&cue2).unwrap();

        let mut combined = Vec::new();
        combined.extend_from_slice(&b1);
        combined.extend_from_slice(&b2);

        let dsets = parse_all_display_sets(&combined);
        assert_eq!(dsets.len(), 4);

        // Verify composition_number incremented continuously across incremental calls: 0, 1, 2, 3.
        for (i, ds) in dsets.iter().enumerate() {
            assert_eq!(ds.composition.as_ref().unwrap().composition_number, i as u16);
        }

        // Forced flag set on cue1 (0x40), cropped bit (0x80) NEVER set.
        let obj1 = dsets[0].composition.as_ref().unwrap().composition_objects[0];
        assert_eq!(obj1.cropped_flag, 0x40);
        assert!(!obj1.has_cropping());

        // Forced flag clear on cue2 (0x00).
        let obj2 = dsets[2].composition.as_ref().unwrap().composition_objects[0];
        assert_eq!(obj2.cropped_flag, 0x00);

        // Incremental feed into PgsParser works cleanly.
        let mut parser = PgsParser::new();
        assert_eq!(parser.feed(&b1), 2);
        assert_eq!(parser.feed(&b2), 2);
        assert_eq!(parser.finish_feed(), 4);
    }

    #[test]
    fn validation_and_timeline_modes() {
        assert!(matches!(
            PgsEncoder::new(PgsEncodeOptions::new(0, 1080)),
            Err(EncodeError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            PgsEncoder::new(PgsEncodeOptions::new(1920, 0)),
            Err(EncodeError::InvalidDimensions { .. })
        ));

        let mut bad_fps = PgsEncodeOptions::new(1920, 1080);
        bad_fps.palette_fade_fps = Some(0.0);
        assert!(matches!(
            PgsEncoder::new(bad_fps),
            Err(EncodeError::InvalidConfig(_))
        ));

        let mut nan_fps = PgsEncodeOptions::new(1920, 1080);
        nan_fps.palette_fade_fps = Some(f32::NAN);
        assert!(matches!(
            PgsEncoder::new(nan_fps),
            Err(EncodeError::InvalidConfig(_))
        ));

        // PTS overflow check (> u32::MAX / 90 ms)
        let overflow_cue = EncodeCue::new(
            MAX_PTS_MS,
            MAX_PTS_MS + 100,
            vec![EncodeRegion::from_rgba(
                0,
                0,
                4,
                4,
                make_solid_rgba(4, 4, [255, 255, 255, 255]),
            )],
        );
        assert!(matches!(
            encode_pgs(&[overflow_cue], PgsEncodeOptions::new(1920, 1080)),
            Err(EncodeError::InvalidTiming(_))
        ));

        // Overlapping cues: RejectOverlaps vs FlattenOverlaps
        let c1 = EncodeCue::new(
            1000,
            3000,
            vec![EncodeRegion::from_rgba(
                10,
                10,
                16,
                16,
                make_solid_rgba(16, 16, [255, 0, 0, 255]),
            )],
        );
        let c2 = EncodeCue::new(
            2000,
            4000,
            vec![EncodeRegion::from_rgba(
                10,
                900,
                16,
                16,
                make_solid_rgba(16, 16, [0, 255, 0, 255]),
            )],
        );

        let mut reject_opts = PgsEncodeOptions::new(1920, 1080);
        reject_opts.timeline_mode = TimelineMode::RejectOverlaps;
        assert!(matches!(
            encode_pgs(&[c1.clone(), c2.clone()], reject_opts),
            Err(EncodeError::OverlappingCues { .. })
        ));

        let flattened_sup =
            encode_pgs(&[c1, c2], PgsEncodeOptions::new(1920, 1080)).expect("flatten works");
        let dsets = parse_all_display_sets(&flattened_sup);
        // [1000..2000) -> [2000..3000) (2 objects!) -> [3000..4000) -> clear @ 4000
        assert_eq!(dsets.len(), 4);
        assert_eq!(dsets[0].pts_ms(), 1000);
        assert_eq!(dsets[0].composition.as_ref().unwrap().composition_objects.len(), 1);
        assert_eq!(dsets[1].pts_ms(), 2000);
        assert_eq!(dsets[1].composition.as_ref().unwrap().composition_objects.len(), 2);
        assert_eq!(dsets[2].pts_ms(), 3000);
        assert_eq!(dsets[2].composition.as_ref().unwrap().composition_objects.len(), 1);
        assert_eq!(dsets[3].pts_ms(), 4000);
        assert!(dsets[3].composition.as_ref().unwrap().composition_objects.is_empty());
    }

    #[test]
    fn color_matrix_auto_and_pre_indexed_requantization() {
        // Pure green [0, 255, 0, 255] differs measurably between BT.709 limited (Y=173)
        // and BT.601 limited (Y=145).
        let cue = EncodeCue::new(
            1000,
            2000,
            vec![EncodeRegion::from_rgba(
                0,
                0,
                4,
                4,
                make_solid_rgba(4, 4, [0, 255, 0, 255]),
            )],
        );

        let sup_hd = encode_pgs(&[cue.clone()], PgsEncodeOptions::new(1920, 1080)).unwrap();
        let sup_sd = encode_pgs(&[cue], PgsEncodeOptions::new(720, 576)).unwrap();

        // Locate PDS segment bytes (type 0x14) and inspect entry 1's Y byte.
        let find_pds_entry1_y = |sup: &[u8]| -> u8 {
            let mut off = 0;
            while off + 13 <= sup.len() {
                let seg_type = sup[off + 10];
                let seg_len = u16::from_be_bytes([sup[off + 11], sup[off + 12]]) as usize;
                if seg_type == SEG_PDS {
                    // payload: [pal_id, pal_ver, (id, Y, Cr, Cb, A)...]
                    let payload = &sup[off + 13..off + 13 + seg_len];
                    // entry 0 is at payload[2..7], entry 1 is at payload[7..12]
                    assert_eq!(payload[7], 1);
                    return payload[8];
                }
                off += 13 + seg_len;
            }
            panic!("PDS not found");
        };

        assert_eq!(find_pds_entry1_y(&sup_hd), 173); // BT.709 limited green Y
        assert_eq!(find_pds_entry1_y(&sup_sd), 145); // BT.601 limited green Y

        // Pre-indexed image with 256 distinct opaque colors (>254 visible) falls back cleanly
        // to RGBA quantization and omits index 0xFF.
        let mut pal256 = Vec::with_capacity(256);
        let mut idx256 = Vec::with_capacity(256);
        for i in 0u16..256 {
            pal256.push([i as u8, ((i * 3) & 0xFF) as u8, ((i * 7) & 0xFF) as u8, 255]);
            idx256.push(i as u8);
        }
        let cue256 = EncodeCue::new(
            1000,
            2000,
            vec![EncodeRegion::from_indexed(0, 0, 16, 16, idx256, pal256)],
        );
        let sup256 = encode_pgs(&[cue256], PgsEncodeOptions::new(720, 480))
            .expect("256-color indexed cue should re-quantize cleanly");
        let ds256 = parse_all_display_sets(&sup256);
        assert_eq!(ds256[0].palettes[0].rgba[0] >> 24, 0);
        assert_eq!(ds256[0].palettes[0].rgba[255] >> 24, 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn ffmpeg_ffprobe_verifies_encoded_sup() {
        use std::process::Command;

        // Check if ffprobe is available; skip gracefully if absent.
        let probe_check = Command::new("ffprobe").arg("-version").output();
        if probe_check.is_err() {
            return;
        }

        let mut cue1 = EncodeCue::new(
            1000,
            3000,
            vec![
                EncodeRegion::from_rgba(
                    100,
                    100,
                    64,
                    32,
                    make_solid_rgba(64, 32, [255, 255, 255, 255]),
                ),
                EncodeRegion::from_rgba(
                    100,
                    900,
                    64,
                    32,
                    make_solid_rgba(64, 32, [255, 220, 0, 255]),
                ),
            ],
        );
        cue1.forced = true;
        cue1.fade = Some(FadeSpec {
            fade_in_ms: 300,
            fade_out_ms: 300,
        });

        let mut opts = PgsEncodeOptions::new(1920, 1080);
        opts.palette_fade_fps = Some(10.0);
        let sup = encode_pgs(&[cue1], opts).expect("encode_pgs failed");

        let tmp_path = std::env::temp_dir().join(format!(
            "libbitsub_pgs_verify_{}.sup",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &sup).expect("failed to write temp .sup");

        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&tmp_path)
            .output()
            .expect("ffprobe invocation failed");

        // Exercise FFmpeg's full supdec + pgssubdec decoder by overlaying the PGS stream
        // onto a synthetic black frame stream into the null sink.
        let ffmpeg_res = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=1920x1080:d=3.5:r=10",
                "-i",
            ])
            .arg(&tmp_path)
            .args(["-filter_complex", "[0:v][1:s]overlay", "-f", "null", "-"])
            .output();

        let _ = std::fs::remove_file(&tmp_path);

        assert!(
            probe.status.success(),
            "ffprobe failed: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let stdout = String::from_utf8_lossy(&probe.stdout);
        assert!(
            stdout.contains("hdmv_pgs_subtitle"),
            "expected hdmv_pgs_subtitle stream, got: {stdout}"
        );

        if let Ok(ff) = ffmpeg_res {
            assert!(
                ff.status.success(),
                "ffmpeg pgssubdec decode failed: {}",
                String::from_utf8_lossy(&ff.stderr)
            );
        }
    }

    #[test]
    fn strict_bluray_smart_two_window_merge_and_roundtrip() {
        // 2 close top signs + 1 distant bottom dialogue -> merges only the 2 close top signs,
        // keeping 2 compact non-overlapping BD-ROM windows instead of 1 giant 1080p canvas.
        let sign1 = EncodeRegion::from_rgba(
            660,
            20,
            200,
            30,
            make_solid_rgba(200, 30, [255, 255, 0, 255]),
        );
        let sign2 = EncodeRegion::from_rgba(
            660,
            60,
            200,
            30,
            make_solid_rgba(200, 30, [0, 255, 255, 255]),
        );
        let dialogue = EncodeRegion::from_rgba(
            460,
            960,
            800,
            50,
            make_solid_rgba(800, 50, [255, 255, 255, 255]),
        );

        let cue = EncodeCue::new(1000, 3000, vec![sign1, sign2, dialogue]);
        let mut opts = PgsEncodeOptions::new(1920, 1080);
        opts.color_matrix = ColorMatrix::Bt601Full;
        let sup = encode_pgs(&[cue], opts).expect("encode_pgs smart 2-window");
        let dsets = parse_all_display_sets(&sup);
        let wds = &dsets[0].windows[0].windows;
        assert_eq!(wds.len(), 2, "must emit 2 compact BD-ROM windows");
        // Window 0: merged top signs (660, 20, 200x70)
        assert_eq!((wds[0].x, wds[0].y, wds[0].width, wds[0].height), (660, 20, 200, 70));
        // Window 1: untouched bottom dialogue (460, 960, 800x50)
        assert_eq!((wds[1].x, wds[1].y, wds[1].width, wds[1].height), (460, 960, 800, 50));

        // Round-trip through PgsParser and verify decoded pixels in all 3 regions.
        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&sup), 2);
        let frame = parser.render_at_index(0).expect("renders");
        assert_eq!(frame.compositions.len(), 2);
        // Top sign 1 pixel at (0, 0) of window 0 is yellow
        let p_top1 = &frame.compositions[0].rgba[0..4];
        assert!(p_top1[0] > 245 && p_top1[1] > 245 && p_top1[2] < 10 && p_top1[3] == 255);
        // Gap row y=35 of window 0 is transparent
        let p_gap = &frame.compositions[0].rgba[(35 * 200) * 4..(35 * 200) * 4 + 4];
        assert_eq!(p_gap[3], 0);
        // Top sign 2 pixel at (0, 45) of window 0 is cyan
        let p_top2 = &frame.compositions[0].rgba[(45 * 200) * 4..(45 * 200) * 4 + 4];
        assert!(p_top2[0] < 10 && p_top2[1] > 245 && p_top2[2] > 245 && p_top2[3] == 255);
        // Bottom dialogue pixel in window 1 is white
        let p_bot = &frame.compositions[1].rgba[0..4];
        assert!(p_bot[0] > 250 && p_bot[1] > 250 && p_bot[2] > 250 && p_bot[3] == 255);
    }

    #[test]
    fn strict_bluray_cascading_overlap_merge_guarantees_disjoint_windows() {
        // Bad condition: 3 disjoint regions where a tall bar sits between left and right,
        // PLUS a 4th region overlapping the left region. Merging left+right would overlap the bar!
        let left = EncodeRegion::from_rgba(100, 100, 40, 40, make_solid_rgba(40, 40, [255, 0, 0, 255]));
        let bar = EncodeRegion::from_rgba(145, 90, 10, 120, make_solid_rgba(10, 120, [0, 255, 0, 255]));
        let right = EncodeRegion::from_rgba(160, 160, 40, 40, make_solid_rgba(40, 40, [0, 0, 255, 255]));
        let overlap_left = EncodeRegion::from_rgba(110, 110, 20, 20, make_solid_rgba(20, 20, [255, 255, 0, 180]));

        let cue = EncodeCue::new(1000, 2500, vec![left, bar, right, overlap_left]);
        let mut opts = PgsEncodeOptions::new(640, 480);
        opts.color_matrix = ColorMatrix::Bt601Full;
        let sup = encode_pgs(&[cue], opts).expect("cascading merge should succeed");
        let dsets = parse_all_display_sets(&sup);
        let wds = &dsets[0].windows[0].windows;
        assert!(wds.len() <= 2 && !wds.is_empty());
        if wds.len() == 2 {
            let a = &wds[0];
            let b = &wds[1];
            let overlaps = (a.x as u32) < (b.x as u32 + b.width as u32)
                && (b.x as u32) < (a.x as u32 + a.width as u32)
                && (a.y as u32) < (b.y as u32 + b.height as u32)
                && (b.y as u32) < (a.y as u32 + a.height as u32);
            assert!(!overlaps, "BD-ROM windows must never overlap: {a:?} vs {b:?}");
        }

        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&sup), 2);
        let frame = parser.render_at_index(0).expect("cascading frame renders");
        assert!(!frame.compositions.is_empty());
    }

    #[test]
    fn build_pgs_palette_and_indices_no_dither_matches_map_rgba_exact() {
        // Construct 2 regions whose combined unique RGBA colors exceed 254 (triggers median-cut).
        let make_gradient = |offset: u8| -> Vec<u8> {
            let mut out = Vec::with_capacity(32 * 16 * 4);
            for y in 0..16u8 {
                for x in 0..32u8 {
                    if x == 0 || y == 0 {
                        out.extend_from_slice(&[0, 0, 0, 0]);
                    } else {
                        out.extend_from_slice(&[
                            x.wrapping_mul(7).wrapping_add(offset),
                            y.wrapping_mul(15).wrapping_add(offset),
                            x.wrapping_add(y).wrapping_mul(5),
                            255,
                        ]);
                    }
                }
            }
            out
        };
        let r1 = EncodeRegion::from_rgba(10, 10, 32, 16, make_gradient(0));
        let r2 = EncodeRegion::from_rgba(10, 200, 32, 16, make_gradient(100));
        let refs = [&r1, &r2];

        let (palette, mapped) = build_pgs_palette_and_indices(&refs, DitherMode::None);
        assert_eq!(mapped.len(), 2);
        assert!(palette.len() <= MAX_PGS_PALETTE_ENTRIES);

        // Independently map each region via map_rgba_to_palette and verify bit-for-bit equality.
        let ref1 = map_rgba_to_palette(&r1.pixels.to_rgba(), 32, 16, &palette, DitherMode::None);
        let ref2 = map_rgba_to_palette(&r2.pixels.to_rgba(), 32, 16, &palette, DitherMode::None);
        assert_eq!(mapped[0].as_ref(), ref1.as_slice());
        assert_eq!(mapped[1].as_ref(), ref2.as_slice());
    }

    #[test]
    fn pgs_region_cache_hits_eviction_and_hash_collision_safety() {
        // 1. Repeated \move bitmap hits cache and produces exact identical bytes to fresh encoders.
        let bmp = make_solid_rgba(48, 24, [240, 180, 40, 255]);
        let cues: Vec<EncodeCue> = (0..10u32)
            .map(|i| {
                EncodeCue::new(
                    i * 100,
                    i * 100 + 80,
                    vec![EncodeRegion::from_rgba(
                        (10 + i * 20) as u16,
                        (20 + i * 10) as u16,
                        48,
                        24,
                        bmp.clone(),
                    )],
                )
            })
            .collect();

        let sup_cached = encode_pgs(&cues, PgsEncodeOptions::new(1920, 1080)).unwrap();
        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&sup_cached), 20);
        for i in 0..10 {
            let f = parser.render_at_index(i * 2).expect("move frame renders");
            assert_eq!(f.compositions[0].x, (10 + i * 20) as u16);
            assert_eq!(f.compositions[0].y, (20 + i * 10) as u16);
        }

        // 2. Bounded eviction: inserting > PGS_CACHE_MAX_ENTRIES keeps both entry & byte counts bounded.
        let mut cache = PgsRegionCache::default();
        for i in 0..(PGS_CACHE_MAX_ENTRIES + 30) {
            let reg = EncodeRegion::from_rgba(
                0,
                0,
                16,
                16,
                make_solid_rgba(16, 16, [(i & 0xFF) as u8, ((i * 3) & 0xFF) as u8, 128, 255]),
            );
            let refs = [&reg];
            let h = PgsRegionCache::hash_regions(&refs, DitherMode::None);
            cache.insert(h, &refs, DitherMode::None, &[[0, 0, 0, 0]], &[vec![1, 2, 3]]);
            assert!(cache.entries.len() <= PGS_CACHE_MAX_ENTRIES);
            assert!(cache.total_bytes <= PGS_CACHE_MAX_BYTES);
        }

        // 3. Hash collision safety: forced identical hash with different pixels must NEVER false-hit.
        let r_a = EncodeRegion::from_rgba(0, 0, 8, 8, make_solid_rgba(8, 8, [255, 0, 0, 255]));
        let r_b = EncodeRegion::from_rgba(0, 0, 8, 8, make_solid_rgba(8, 8, [0, 0, 255, 255]));
        let mut collision_cache = PgsRegionCache::default();
        collision_cache.insert(
            0xDEAD_BEEF,
            &[&r_a],
            DitherMode::None,
            &[[0, 0, 0, 0], [255, 0, 0, 255]],
            &[vec![0xAA]],
        );
        assert!(collision_cache.get(0xDEAD_BEEF, &[&r_a], DitherMode::None).is_some());
        assert!(
            collision_cache.get(0xDEAD_BEEF, &[&r_b], DitherMode::None).is_none(),
            "hash collision with different pixel bytes must never return a cache hit"
        );
    }

    #[test]
    fn contiguous_identical_bitmap_palette_change_emits_normal_pds_update() {
        // 30 contiguous pre-indexed cues with identical geometry & bitmap, changing alpha/color.
        // Should emit Normal palette-only (0x80) updates without repeating ODS/WDS, and insert a
        // fresh EpochStart after MAX_NORMAL_UPDATES_PER_EPOCH to keep seeks bounded.
        let indices = vec![1u8; 32 * 16];
        let mut cues = Vec::new();
        for i in 0..30u32 {
            let alpha = (40 + i * 7).min(255) as u8;
            let pal = vec![[0, 0, 0, 0], [255, 255, 255, alpha]];
            cues.push(EncodeCue::new(
                1000 + i * 100,
                1000 + (i + 1) * 100,
                vec![EncodeRegion::from_indexed(
                    100,
                    900,
                    32,
                    16,
                    indices.clone(),
                    pal,
                )],
            ));
        }

        let mut opts = PgsEncodeOptions::new(1920, 1080);
        opts.color_matrix = ColorMatrix::Bt601Full;
        let sup = encode_pgs(&cues, opts).expect("encode contiguous palette-only updates");
        let dsets = parse_all_display_sets(&sup);
        // 30 cues + 1 trailing clear DS = 31 display sets
        assert_eq!(dsets.len(), 31);

        // DS 0 is EpochStart with ODS+WDS.
        assert!(dsets[0].composition.as_ref().unwrap().is_epoch_start());
        assert_eq!(dsets[0].objects.len(), 1);
        assert_eq!(dsets[0].windows.len(), 1);

        // DS 1..=24 are Normal palette-only updates (NO ODS, NO WDS!).
        for ds in &dsets[1..=MAX_NORMAL_UPDATES_PER_EPOCH as usize] {
            let pcs = ds.composition.as_ref().unwrap();
            assert_eq!(pcs.composition_state, COMP_STATE_NORMAL);
            assert!(pcs.is_palette_update_only());
            assert!(ds.objects.is_empty());
            assert!(ds.windows.is_empty());
            assert_eq!(ds.palettes.len(), 1);
        }

        // DS 25 starts a fresh EpochStart so seek distance stays bounded!
        assert!(
            dsets[MAX_NORMAL_UPDATES_PER_EPOCH as usize + 1]
                .composition
                .as_ref()
                .unwrap()
                .is_epoch_start()
        );

        // Round-trip through PgsParser including reverse/random-access seeks!
        let mut parser = PgsParser::new();
        assert_eq!(parser.parse(&sup), 31);
        for i in [0usize, 12, 24, 25, 29, 5, 28, 1] {
            let expected_alpha = (40 + i as u32 * 7).min(255) as u8;
            let frame = parser.render_at_index(i).expect("frame renders on seek");
            assert_eq!(frame.compositions.len(), 1);
            assert_eq!(frame.compositions[0].rgba[3], expected_alpha);
        }
        assert!(parser.render_at_index(30).is_none());
    }
}
